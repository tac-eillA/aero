//! Pi coding-agent and local OpenAI-compatible model adapter for Aero.
//!
//! `Source::Pi` discovers and runs the user's installed Pi CLI with its configured
//! auth/models. `Source::Local` discovers OpenAI-compatible `/v1/models` and feeds
//! any model ID (including custom IDs when discovery is unavailable) into Pi through
//! an isolated, session-only `PI_CODING_AGENT_DIR` containing a private `models.json`.
//!
//! Security notes:
//! - Pi credentials are never read, copied into arguments/config, or emitted.
//! - Local `models.json` files reference an API-key environment variable by name
//!   (`$NAME`) or use a dummy key; the value is only read for the HTTP `/models`
//!   probe header and for Pi's own environment lookup.
//! - Ask runs use read-only built-in tools and disable extensions, skills, prompt
//!   templates, themes, MCP, and project trust. Build explicitly passes `--approve`
//!   and the built-in coding tool allowlist.
//! - Configured Pi models declared text-only are never given images without a
//!   verified session-only upgrade (loopback endpoints only).
//! - Proposal runs are independent of Ask/Build: Pi receives `--no-tools`
//!   (plus an exclude-all pattern), `--no-context-files`, `--no-approve`,
//!   `--system-prompt` with a fixed minimal instruction and an empty
//!   `--append-system-prompt`, while extensions, MCP, skills, templates,
//!   themes, and sessions are disabled. Unavoidable CLI retention: Pi still
//!   appends its `<model>` identity and `<cwd>` sections (the empty temporary
//!   workspace path) to the system prompt, and reads configured provider auth
//!   and model metadata. Any reported tool execution is rejected at runtime.

use super::host;
use super::*;

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const PI_LIST_TIMEOUT: Duration = Duration::from_secs(30);
const PI_VERSION_TIMEOUT: Duration = Duration::from_secs(10);
const LOCAL_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HTTP_REDIRECTS: usize = 10;
/// How often the probe supervisor checks cancellation/deadline while waiting.
const LOCAL_PROBE_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// How long cancellation waits for ureq's shutdown to wake an in-flight I/O
/// worker before detaching a worker stuck in DNS/connect (bounded by timeout).
const LOCAL_PROBE_SHUTDOWN_GRACE: Duration = Duration::from_millis(50);
/// Strict ceiling on concurrently live local probe worker threads, including
/// workers temporarily detached while resolving/connecting.
const MAX_LOCAL_PROBE_WORKERS: usize = 4;

const LOCAL_PROVIDER_ID: &str = "aero-local";
const LOCAL_PROVIDER_NAME: &str = "Aero local model";
const PI_DEFAULT_MODEL_ID: &str = "default";

const ASK_TOOLS: &str = "read,grep,find,ls";
const BUILD_TOOLS: &str = "read,bash,edit,write,grep,find,ls";
const ASK_EXCLUDED_TOOLS: &str = "mcp__*,bash,edit,write,powershell";
const BUILD_EXCLUDED_TOOLS: &str = "mcp__*";

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Discover models for `Source::Pi` (real `pi --list-models`) and `Source::Local`
/// (OpenAI-compatible `GET {base}/models`). Other sources are handled by the parent.
#[cfg(test)]
pub(super) fn discover(source: Source, local: &LocalConfig) -> anyhow::Result<Vec<Model>> {
    discover_cancellable(source, local, None)
}

pub(super) fn discover_cancellable(
    source: Source,
    local: &LocalConfig,
    cancel: Option<&CancellationHandle>,
) -> anyhow::Result<Vec<Model>> {
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    match source {
        Source::Pi => discover_pi(cancel),
        Source::Local => discover_local(local, cancel),
        _ => bail!("This model source is not handled by the Pi adapter"),
    }
}

/// Whether a Pi launch uses ordinary Ask/Build semantics or the dedicated
/// structurally tool-free proposal path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PiRunMode {
    Access(Access),
    Proposal,
}

impl PiRunMode {
    fn is_proposal(self) -> bool {
        matches!(self, Self::Proposal)
    }
}

/// Run one prompt through the real Pi coding agent in JSON mode, streaming text,
/// tool, status and error events through `ctx`.
pub(super) fn run(request: &Request, ctx: &RunContext) -> anyhow::Result<()> {
    run_with_mode(request, ctx, PiRunMode::Access(request.access))
}

/// Run one structurally tool-free, context-minimal proposal request through Pi.
pub(super) fn run_proposal(request: &Request, ctx: &RunContext) -> anyhow::Result<()> {
    run_with_mode(request, ctx, PiRunMode::Proposal)
}

/// Fail closed before spawning for proposal requests Pi cannot safely route.
pub(super) fn validate_proposal(request: &Request) -> anyhow::Result<()> {
    match request.model.source {
        Source::Local => {
            normalize_local_base(&request.local.base_url).map_err(|err| anyhow!(err))?;
            validate_local_key_env(&request.local).map_err(|err| anyhow!(err))?;
        }
        Source::Pi => {
            if request.model.id == PI_DEFAULT_MODEL_ID {
                if !request.images.is_empty() {
                    bail!("{}", pi_default_image_guidance());
                }
            } else {
                split_pi_model_ref(&request.model.id)?;
            }
        }
        _ => bail!("The Pi adapter only runs Local and Pi models"),
    }
    Ok(())
}

fn run_with_mode(request: &Request, ctx: &RunContext, mode: PiRunMode) -> anyhow::Result<()> {
    if !request.workspace.is_dir() {
        bail!(
            "Workspace folder does not exist or is not a directory: {}",
            request.workspace.display()
        );
    }
    if request.model.id.trim().is_empty() {
        bail!("No model ID was selected. Choose a model before running.");
    }
    if request.prompt.trim().is_empty() {
        bail!("The prompt is empty. Enter a message before running.");
    }
    if ctx.cancelled() {
        return Err(anyhow!("Run cancelled"));
    }

    if mode.is_proposal() {
        validate_proposal(request)?;
    }
    let program = resolve_pi_program()?;
    if ctx.cancelled() {
        return Err(anyhow!("Run cancelled"));
    }
    if let Err(err) = ensure_pi_installed(&program, Some(ctx)) {
        if ctx.cancelled() {
            return Err(anyhow!("Run cancelled"));
        }
        return Err(err);
    }
    if ctx.cancelled() {
        return Err(anyhow!("Run cancelled"));
    }

    match &request.model.source {
        Source::Local => run_local(request, ctx, mode, &program),
        Source::Pi => run_pi_source(request, ctx, mode, &program),
        _ => bail!("The Pi adapter only runs Local and Pi models"),
    }
}

// ---------------------------------------------------------------------------
// Pi binary + discovery
// ---------------------------------------------------------------------------

fn resolve_pi_program() -> anyhow::Result<PathBuf> {
    host::resolve_cli(host::PI_CLI_ENV, "pi").map_err(|err| {
        anyhow!(
            "Pi CLI (`pi`) is not available: {err:#}\n\nInstall the Pi coding agent (for example `npm install -g @earendil-works/pi-coding-agent`) and make sure `pi --version` works on your PATH, or set AERO_PI_CLI to the executable. Aero uses your installed Pi for model discovery and coding-agent runs."
        )
    })
}

fn pi_missing_guidance(detail: &str) -> anyhow::Error {
    anyhow!(
        "Pi CLI (`pi`) is not available: {detail}\n\nInstall the Pi coding agent (for example `npm install -g @earendil-works/pi-coding-agent`) and make sure `pi --version` works on your PATH, or set AERO_PI_CLI to the executable. Aero uses your installed Pi for model discovery and coding-agent runs."
    )
}

fn ensure_pi_installed<C: CancellationSource + ?Sized>(
    program: &Path,
    cancel: Option<&C>,
) -> anyhow::Result<()> {
    let cancel = cancel.map(CancellationSource::cancellation_handle);
    if cancel
        .as_ref()
        .is_some_and(CancellationHandle::is_cancelled)
    {
        bail!("cancelled");
    }
    let cmd = host::command_with_args(program, ["--version"])?;
    let result = capture_with_cancel(cmd, PI_VERSION_TIMEOUT, cancel.as_ref());
    match result {
        Ok(version) if !version.trim().is_empty() => Ok(()),
        Ok(_) => bail!(
            "Pi CLI (`pi`) returned no version. Make sure `pi --version` works in your terminal."
        ),
        Err(err) => {
            if cancel
                .as_ref()
                .is_some_and(CancellationHandle::is_cancelled)
            {
                return Err(anyhow!("Run cancelled"));
            }
            Err(pi_missing_guidance(&format!("{err:#}")))
        }
    }
}

fn pi_list_models_command(program: &Path) -> anyhow::Result<Command> {
    host::command_with_args(
        program,
        [
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--list-models",
        ],
    )
}

fn discover_pi(cancel: Option<&CancellationHandle>) -> anyhow::Result<Vec<Model>> {
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    let program = resolve_pi_program()?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    ensure_pi_installed(&program, cancel)?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    let cmd = pi_list_models_command(&program)?;
    let output = capture_with_cancel(cmd, PI_LIST_TIMEOUT, cancel)
        .map_err(|err| anyhow!("Pi model discovery failed (`pi --list-models`): {err:#}"))?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    let models = parse_pi_models(&output);
    if models.is_empty() {
        if output.contains("No models available") {
            bail!("{}", no_pi_models_message());
        }
        let snippet = truncate_chars(&collapse_whitespace(&output), 300);
        if snippet.is_empty() {
            bail!("{}", no_pi_models_message());
        }
        bail!(
            "Could not read any models from `pi --list-models`. Run `pi --list-models` in a terminal to check your Pi installation. Output: {snippet}"
        );
    }
    Ok(pi_models_to_models(models))
}

fn no_pi_models_message() -> String {
    "Pi reported no available models. Configure a provider in Pi first (run `pi` and use `/login`, or add a provider to Pi's models.json), then confirm `pi --list-models` lists a model.".to_string()
}

fn pi_models_to_models(models: Vec<PiModel>) -> Vec<Model> {
    let mut out = Vec::with_capacity(models.len() + 1);
    out.push(Model {
        source: Source::Pi,
        id: PI_DEFAULT_MODEL_ID.to_string(),
        label: "Pi default".to_string(),
    });
    for model in models {
        // Preserve the provider and model ID verbatim. Model IDs may contain `/`
        // (for example `Qwen/Qwen4-35B-A3B`), so only the first slash is a separator.
        let reference = format!("{}/{}", model.provider, model.id);
        out.push(Model {
            source: Source::Pi,
            id: reference.clone(),
            label: reference,
        });
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PiModel {
    provider: String,
    id: String,
    images: bool,
}

fn parse_pi_models(output: &str) -> Vec<PiModel> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for raw_line in output.lines() {
        let cleaned = strip_ansi(raw_line);
        let line = cleaned.trim();
        if line.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 6 {
            continue;
        }
        if tokens[0] == "provider" && tokens[1] == "model" {
            continue;
        }
        let n = tokens.len();
        let thinking = tokens[n - 2];
        let images = tokens[n - 1];
        if !matches!(thinking, "yes" | "no") || !matches!(images, "yes" | "no") {
            continue;
        }
        let provider = tokens[0];
        // Columns: provider, model, context, max-out, thinking, images.
        // Join any middle tokens so unusual IDs containing spaces keep their shape.
        let model = tokens[1..n - 4].join(" ");
        if provider.is_empty() || model.is_empty() {
            continue;
        }
        let key = (provider.to_string(), model.clone());
        if seen.insert(key) {
            models.push(PiModel {
                provider: provider.to_string(),
                id: model,
                images: images == "yes",
            });
        }
    }
    models
}

fn pi_model_declared_images(
    program: &Path,
    provider: &str,
    model_id: &str,
    ctx: Option<&RunContext>,
) -> Option<bool> {
    if ctx.is_some_and(|ctx| ctx.cancelled()) {
        return None;
    }
    let models = list_pi_models(program, ctx).ok()?;
    models
        .iter()
        .find(|m| m.provider == provider && m.id == model_id)
        .or_else(|| {
            models.iter().find(|m| {
                m.provider.eq_ignore_ascii_case(provider) && m.id.eq_ignore_ascii_case(model_id)
            })
        })
        .map(|m| m.images)
}

fn list_pi_models<C: CancellationSource + ?Sized>(
    program: &Path,
    cancel: Option<&C>,
) -> anyhow::Result<Vec<PiModel>> {
    let cancel = cancel.map(CancellationSource::cancellation_handle);
    if cancel
        .as_ref()
        .is_some_and(CancellationHandle::is_cancelled)
    {
        bail!("cancelled");
    }
    let cmd = pi_list_models_command(program)?;
    let output = capture_with_cancel(cmd, PI_LIST_TIMEOUT, cancel.as_ref())
        .map_err(|err| anyhow!("Pi model discovery failed (`pi --list-models`): {err:#}"))?;
    if cancel
        .as_ref()
        .is_some_and(CancellationHandle::is_cancelled)
    {
        bail!("cancelled");
    }
    let models = parse_pi_models(&output);
    if models.is_empty() && !output.contains("No models available") {
        let snippet = truncate_chars(&collapse_whitespace(&output), 300);
        if !snippet.is_empty() {
            bail!("Could not read any models from `pi --list-models`: {snippet}");
        }
    }
    Ok(models)
}

fn split_pi_model_ref(model_ref: &str) -> anyhow::Result<(Option<&str>, &str)> {
    match model_ref.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            Ok((Some(provider), model))
        }
        Some(_) => bail!(
            "Invalid Pi model ID '{model_ref}'. Choose a model from Pi's model list (expected provider/model)."
        ),
        None => Ok((None, model_ref)),
    }
}

// ---------------------------------------------------------------------------
// Local OpenAI-compatible endpoint discovery
// ---------------------------------------------------------------------------

fn discover_local(
    local: &LocalConfig,
    cancel: Option<&CancellationHandle>,
) -> anyhow::Result<Vec<Model>> {
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    let base = normalize_local_base(&local.base_url).map_err(|err| anyhow!(err))?;
    let key_env = validate_local_key_env(local).map_err(|err| anyhow!(err))?;
    let models_url = format!("{base}/models");
    let cancel_for_fetch = cancel;
    let infos = fetch_local_models_with_ctx(
        &models_url,
        key_env.as_deref(),
        LOCAL_HTTP_TIMEOUT,
        cancel_for_fetch,
    )
    .map_err(|err| anyhow!(err))?;
    if cancel.is_some_and(CancellationHandle::is_cancelled) {
        bail!("cancelled");
    }
    if infos.is_empty() {
        bail!(
            "Local model server at {models_url} returned no models. Load a model on the server, or type a custom model ID manually (Aero registers custom IDs with Pi without discovery)."
        );
    }
    Ok(infos
        .into_iter()
        .map(|info| Model {
            source: Source::Local,
            label: info.id.clone(),
            id: info.id,
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalModelInfo {
    id: String,
    supports_image: Option<bool>,
    context_window: Option<u64>,
    max_tokens: Option<u64>,
}

fn normalize_local_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "The local base URL is empty. Enter the OpenAI-compatible server URL, for example http://127.0.0.1:8080/v1."
                .to_string(),
        );
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(
            "The local base URL must start with http:// or https:// (for example http://127.0.0.1:8080/v1)."
                .to_string(),
        );
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "The local base URL must not contain spaces or control characters.".to_string(),
        );
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(
            "The local base URL must not include a query string or fragment. Use the base URL only, for example http://127.0.0.1:8080/v1."
                .to_string(),
        );
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("The local base URL is missing a scheme (http:// or https://).".to_string());
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("The local base URL is missing a host name.".to_string());
    }
    if authority.contains('@') {
        return Err(
            "The local base URL must not contain embedded credentials; put API keys in the key environment variable instead."
                .to_string(),
        );
    }

    let mut base = format!("{scheme}://{rest}");
    while base.ends_with('/') {
        base.pop();
    }
    let after_scheme = &base[scheme.len() + 3..];
    let path = after_scheme.get(authority.len()..).unwrap_or("");
    if path.ends_with("/chat/completions")
        || path.ends_with("/completions")
        || path.ends_with("/models")
    {
        return Err(
            "The local base URL should be the API base ending in /v1, not a /chat/completions or /models endpoint."
                .to_string(),
        );
    }
    if !path.ends_with("/v1") {
        base.push_str("/v1");
    }
    Ok(base)
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn is_loopback_url(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    is_loopback_host(host)
}

#[derive(Debug, Clone)]
struct HttpUrl {
    scheme: String,
    authority: String,
    host: String,
    path_and_query: String,
}

impl HttpUrl {
    fn as_string(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme, self.authority, self.path_and_query
        )
    }

    fn path_only(&self) -> &str {
        self.path_and_query.split('?').next().unwrap_or("/")
    }

    fn is_loopback(&self) -> bool {
        is_loopback_host(&self.host)
    }
}

fn parse_http_url(raw: &str) -> Option<HttpUrl> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let (scheme_raw, rest) = raw.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return None;
    }
    let (host, port_text) = if let Some(after_open) = authority.strip_prefix('[') {
        let end = after_open.find(']')?;
        let host = &after_open[..end];
        let remainder = &after_open[end + 1..];
        let port_text = if remainder.is_empty() {
            None
        } else {
            Some(remainder.strip_prefix(':')?)
        };
        (host, port_text)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return None;
        }
        match authority.rsplit_once(':') {
            Some((host, port)) => {
                if host.contains(':') {
                    return None;
                }
                (host, Some(port))
            }
            None => (authority, None),
        }
    };
    if host.is_empty()
        || host.contains(['/', '?', '#', '@', '\\'])
        || host.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    if let Some(port) = port_text {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        port.parse::<u16>().ok()?;
    }
    let mut path_and_query = rest[authority_end..].to_string();
    if let Some(hash) = path_and_query.find('#') {
        path_and_query.truncate(hash);
    }
    if path_and_query.is_empty() {
        path_and_query.push('/');
    } else if path_and_query.starts_with('?') {
        path_and_query.insert(0, '/');
    }
    Some(HttpUrl {
        scheme,
        authority: authority.to_string(),
        host: host.to_ascii_lowercase(),
        path_and_query,
    })
}

fn normalize_url_path(path: &str) -> String {
    let trailing_slash = path.ends_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut out = String::from("/");
    out.push_str(&segments.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

fn looks_like_absolute_url(value: &str) -> bool {
    let Some((scheme, _)) = value.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn resolve_redirect_url(current: &HttpUrl, location: &str) -> Result<HttpUrl, String> {
    let location = location.trim();
    if location.is_empty()
        || location
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "the model server returned a redirect with an invalid Location header".to_string(),
        );
    }
    let candidate = if location.starts_with("//") {
        format!("{}:{}", current.scheme, location)
    } else if looks_like_absolute_url(location) {
        location.to_string()
    } else if location.starts_with('/') {
        format!("{}://{}{}", current.scheme, current.authority, location)
    } else if location.starts_with('?') {
        format!(
            "{}://{}{}{}",
            current.scheme,
            current.authority,
            current.path_only(),
            location
        )
    } else if location.starts_with('#') {
        return Err(
            "the model server returned a redirect with an empty Location header".to_string(),
        );
    } else {
        let current_path = current.path_only();
        let base = current_path
            .rsplit_once('/')
            .map(|(dir, _)| dir)
            .unwrap_or("");
        let merged = format!("{base}/{location}");
        let (path_part, query_suffix) = match merged.split_once('?') {
            Some((path, query)) => (path, format!("?{query}")),
            None => (merged.as_str(), String::new()),
        };
        let normalized = normalize_url_path(path_part);
        format!(
            "{}://{}{}{}",
            current.scheme, current.authority, normalized, query_suffix
        )
    };
    parse_http_url(&candidate).ok_or_else(|| {
        "the model server returned a redirect with an invalid Location header".to_string()
    })
}

fn validate_redirect(current: &HttpUrl, next: &HttpUrl) -> Result<(), String> {
    if current.scheme == "https" && next.scheme == "http" {
        return Err("Refusing to follow a redirect that downgrades HTTPS to HTTP".to_string());
    }
    if current.is_loopback() && !next.is_loopback() {
        return Err(
            "Refusing to follow a redirect from a loopback endpoint to a non-loopback endpoint"
                .to_string(),
        );
    }
    Ok(())
}

fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty() && super::validate_key_env_name(name).is_ok_and(|validated| validated == name)
}

/// A single `$NAME` / `${NAME}` reference (never a literal credential) as used by Pi's
/// `models.json` `apiKey` interpolation.
fn single_env_ref_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let name = if let Some(rest) = trimmed.strip_prefix("${") {
        rest.strip_suffix('}')?
    } else {
        trimmed.strip_prefix('$')?
    };
    if is_valid_env_name(name) {
        Some(name.to_string())
    } else {
        None
    }
}

fn validate_local_key_env(local: &LocalConfig) -> Result<Option<String>, String> {
    let raw = local.key_env.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let name = super::validate_key_env_name(raw).map_err(|err| {
        format!(
            "The local API key environment variable name is invalid: {err} Use a name such as LOCAL_API_KEY (letters, digits, underscores), or leave it empty if the server needs no key."
        )
    })?;
    match std::env::var(&name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(name)),
        _ => Err(
            "The local API key environment variable is not set (or is empty). Set it to the local server's API key, or clear the key environment variable field if the server does not require authentication."
                .to_string(),
        ),
    }
}

struct LocalProbeSlots {
    active: Mutex<usize>,
    available: Condvar,
}

fn local_probe_slots() -> &'static LocalProbeSlots {
    static SLOTS: OnceLock<LocalProbeSlots> = OnceLock::new();
    SLOTS.get_or_init(|| LocalProbeSlots {
        active: Mutex::new(0),
        available: Condvar::new(),
    })
}

struct LocalProbePermit;

impl Drop for LocalProbePermit {
    fn drop(&mut self) {
        let slots = local_probe_slots();
        let mut active = slots
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *active = active.saturating_sub(1);
        slots.available.notify_all();
    }
}

fn acquire_local_probe_permit(
    cancel: Option<&CancellationHandle>,
    deadline: Option<Instant>,
    timeout: Duration,
) -> Result<LocalProbePermit, String> {
    let slots = local_probe_slots();
    let mut active = slots
        .active
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        if cancel.is_some_and(CancellationHandle::is_cancelled) {
            return Err("cancelled".to_string());
        }
        let now = Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return Err(format!("local model request timed out after {timeout:?}"));
        }
        if *active < MAX_LOCAL_PROBE_WORKERS {
            *active += 1;
            return Ok(LocalProbePermit);
        }
        let wait = match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(now)
                .min(LOCAL_PROBE_POLL_INTERVAL),
            None => LOCAL_PROBE_POLL_INTERVAL,
        };
        if wait.is_zero() {
            continue;
        }
        let (guard, _) = slots
            .available
            .wait_timeout(active, wait)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active = guard;
    }
}

#[derive(Default)]
struct LocalProbeControl {
    state: Mutex<LocalProbeState>,
}

#[derive(Default)]
struct LocalProbeState {
    stopped: bool,
    agent: Option<ureq::Agent>,
}

impl LocalProbeControl {
    /// Register the agent for a request attempt. Returns false if cancellation
    /// or the deadline stopped the probe first.
    fn install(&self, agent: &ureq::Agent) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.stopped {
            drop(state);
            agent.clone().shutdown();
            return false;
        }
        state.agent = Some(agent.clone());
        true
    }

    fn is_stopped(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stopped
    }

    /// Close in-use and idle connections for the current attempt so blocked
    /// socket reads/writes return immediately.
    fn shutdown(&self) {
        let agent = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.stopped = true;
            state.agent.take()
        };
        if let Some(agent) = agent {
            agent.shutdown();
        }
    }
}

fn stop_and_join_probe(
    handle: std::thread::JoinHandle<()>,
    rx: &std::sync::mpsc::Receiver<Result<(u16, String), String>>,
) {
    match rx.recv_timeout(LOCAL_PROBE_SHUTDOWN_GRACE) {
        Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            // The only non-interruptible phases are DNS/TCP connect. Their
            // worker keeps a global permit until its configured deadline exits,
            // so repeated cancelled probes cannot accumulate unbounded threads.
            drop(handle);
        }
    }
}

fn http_get_text<C: CancellationSource + ?Sized>(
    url: &str,
    bearer: Option<&str>,
    timeout: Duration,
    cancel: Option<&C>,
) -> Result<(u16, String), String> {
    let cancel = cancel.map(CancellationSource::cancellation_handle);
    if cancel
        .as_ref()
        .is_some_and(CancellationHandle::is_cancelled)
    {
        return Err("cancelled".to_string());
    }
    let deadline = Instant::now().checked_add(timeout);
    let permit = acquire_local_probe_permit(cancel.as_ref(), deadline, timeout)?;
    let url = url.to_string();
    let bearer = bearer.map(str::to_string);
    let control = std::sync::Arc::new(LocalProbeControl::default());
    let worker_control = std::sync::Arc::clone(&control);
    let worker_cancel = cancel.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let handle = std::thread::Builder::new()
        .name("aero-local-probe".to_string())
        .spawn(move || {
            let _permit = permit;
            let result = http_get_text_with_control(
                &url,
                bearer.as_deref(),
                timeout,
                worker_cancel.as_ref(),
                Some(&worker_control),
            );
            let _ = tx.send(result);
        })
        .map_err(|err| format!("failed to start local model probe: {err}"))?;

    enum ProbeOutcome {
        Finished(Result<(u16, String), String>),
        Cancelled,
        TimedOut,
        Disconnected,
    }

    let outcome = loop {
        if cancel
            .as_ref()
            .is_some_and(CancellationHandle::is_cancelled)
        {
            break ProbeOutcome::Cancelled;
        }
        let now = Instant::now();
        if deadline.is_some_and(|deadline| now >= deadline) {
            break ProbeOutcome::TimedOut;
        }
        let wait = match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(now)
                .min(LOCAL_PROBE_POLL_INTERVAL),
            None => LOCAL_PROBE_POLL_INTERVAL,
        };
        if wait.is_zero() {
            continue;
        }
        match rx.recv_timeout(wait) {
            Ok(result) => break ProbeOutcome::Finished(result),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                break ProbeOutcome::Disconnected;
            }
        }
    };

    match outcome {
        ProbeOutcome::Finished(result) => {
            let _ = handle.join();
            if cancel
                .as_ref()
                .is_some_and(CancellationHandle::is_cancelled)
            {
                return Err("cancelled".to_string());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(format!("local model request timed out after {timeout:?}"));
            }
            result
        }
        ProbeOutcome::Cancelled => {
            control.shutdown();
            stop_and_join_probe(handle, &rx);
            Err("cancelled".to_string())
        }
        ProbeOutcome::TimedOut => {
            control.shutdown();
            stop_and_join_probe(handle, &rx);
            Err(format!("local model request timed out after {timeout:?}"))
        }
        ProbeOutcome::Disconnected => {
            let _ = handle.join();
            if cancel
                .as_ref()
                .is_some_and(CancellationHandle::is_cancelled)
            {
                Err("cancelled".to_string())
            } else {
                Err("local model probe stopped".to_string())
            }
        }
    }
}

#[cfg(test)]
#[allow(dead_code)]
fn http_get_text_blocking(
    url: &str,
    bearer: Option<&str>,
    timeout: Duration,
    cancel: Option<&CancellationHandle>,
) -> Result<(u16, String), String> {
    http_get_text_with_control(url, bearer, timeout, cancel, None)
}

fn http_get_text_with_control(
    url: &str,
    bearer: Option<&str>,
    timeout: Duration,
    cancel: Option<&CancellationHandle>,
    control: Option<&LocalProbeControl>,
) -> Result<(u16, String), String> {
    let mut current = parse_http_url(url)
        .ok_or_else(|| "the local model URL is not a valid HTTP(S) URL".to_string())?;
    let mut send_bearer = bearer;
    let deadline = Instant::now().checked_add(timeout);
    for redirect_count in 0..=MAX_HTTP_REDIRECTS {
        if cancel.is_some_and(CancellationHandle::is_cancelled)
            || control.is_some_and(LocalProbeControl::is_stopped)
        {
            return Err("cancelled".to_string());
        }
        let remaining = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(format!("local model request timed out after {timeout:?}"));
                }
                remaining
            }
            None => timeout,
        };
        let mut config = ureq::Agent::config_builder()
            .timeout_global(Some(remaining))
            .http_status_as_error(false)
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
            .max_redirects(0);
        if current.is_loopback() {
            // Loopback model endpoints must not be redirected through an ambient
            // proxy environment variable to a remote service.
            config = config.proxy(None);
        }
        let agent: ureq::Agent = config.build().into();
        if let Some(control) = control
            && !control.install(&agent)
        {
            return Err("cancelled".to_string());
        }
        let mut request = agent
            .get(&current.as_string())
            .header("Accept", "application/json");
        if let Some(token) = send_bearer {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let mut response = request.call().map_err(|err| {
            if cancel.is_some_and(CancellationHandle::is_cancelled)
                || control.is_some_and(LocalProbeControl::is_stopped)
            {
                "cancelled".to_string()
            } else if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                format!("local model request timed out after {timeout:?}")
            } else if let ureq::Error::Timeout(_) = err {
                format!("local model request timed out after {timeout:?}")
            } else {
                err.to_string()
            }
        })?;
        if cancel.is_some_and(CancellationHandle::is_cancelled)
            || control.is_some_and(LocalProbeControl::is_stopped)
        {
            return Err("cancelled".to_string());
        }
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(location_header) = response.headers().get("location")
        {
            let location = location_header.to_str().map_err(|_| {
                "the model server returned a redirect with an invalid Location header".to_string()
            })?;
            if redirect_count >= MAX_HTTP_REDIRECTS {
                return Err(
                    "too many redirects while requesting the local model server".to_string()
                );
            }
            let next = resolve_redirect_url(&current, location)?;
            validate_redirect(&current, &next)?;
            // Do not forward the API key across redirects (matching ureq's default
            // redirect auth policy and avoiding cross-host or downgrade leakage).
            send_bearer = None;
            current = next;
            continue;
        }
        let body = response.body_mut().read_to_string().map_err(|err| {
            if cancel.is_some_and(CancellationHandle::is_cancelled)
                || control.is_some_and(LocalProbeControl::is_stopped)
            {
                "cancelled".to_string()
            } else if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                format!("local model request timed out after {timeout:?}")
            } else {
                format!("failed to read the response body: {err}")
            }
        })?;
        if cancel.is_some_and(CancellationHandle::is_cancelled)
            || control.is_some_and(LocalProbeControl::is_stopped)
        {
            return Err("cancelled".to_string());
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(format!("local model request timed out after {timeout:?}"));
        }
        return Ok((status, body));
    }
    Err("too many redirects while requesting the local model server".to_string())
}

#[cfg(test)]
fn fetch_local_models(
    models_url: &str,
    key_env: Option<&str>,
    timeout: Duration,
) -> Result<Vec<LocalModelInfo>, String> {
    fetch_local_models_with_ctx(models_url, key_env, timeout, None::<&RunContext>)
}

fn fetch_local_models_with_ctx<C: CancellationSource + ?Sized>(
    models_url: &str,
    key_env: Option<&str>,
    timeout: Duration,
    ctx: Option<&C>,
) -> Result<Vec<LocalModelInfo>, String> {
    let cancel = ctx.map(CancellationSource::cancellation_handle);
    if cancel
        .as_ref()
        .is_some_and(CancellationHandle::is_cancelled)
    {
        return Err("cancelled".to_string());
    }
    let bearer = match key_env {
        Some(name) => match std::env::var_os(name) {
            Some(value) if !value.to_string_lossy().trim().is_empty() => {
                Some(value.to_string_lossy().into_owned())
            }
            _ => {
                return Err(
                    "The local API key environment variable is not set (or is empty). Set it to the local server's API key, or leave the key environment variable field empty if the server needs no key."
                        .to_string(),
                );
            }
        },
        None => None,
    };
    let (status, body) = http_get_text(models_url, bearer.as_deref(), timeout, cancel.as_ref())
        .map_err(|err| {
        format!(
            "Could not reach local model server at {models_url}: {err}. Start the server or check the base URL; an OpenAI-compatible base URL ends in /v1."
        )
    })?;
    let redact_body = |body: &str, limit: usize| {
        truncate_chars(
            &collapse_whitespace(&redact_secret(body, bearer.as_deref())),
            limit,
        )
    };
    if !(200..=299).contains(&status) {
        let snippet = redact_body(&body, 240);
        let mut message = match status {
            401 | 403 => {
                let hint = match key_env {
                    Some(_) => " Check the configured API key environment variable."
                        .to_string(),
                    None => " If the server requires authentication, set the API key environment variable field."
                        .to_string(),
                };
                format!(
                    "Local model server at {models_url} rejected authentication (HTTP {status}).{hint}"
                )
            }
            404 => format!(
                "Local model server at {models_url} returned HTTP 404 for GET /models. Check that base_url ends in /v1 and points to an OpenAI-compatible server."
            ),
            _ => format!(
                "Local model server at {models_url} returned HTTP {status} for GET /models."
            ),
        };
        if !snippet.is_empty() {
            message.push_str(&format!(" Server response: {snippet}"));
        }
        return Err(message);
    }
    parse_local_models(&body).map_err(|err| {
        let snippet = redact_body(&body, 200);
        if snippet.is_empty() {
            format!("Local model server at {models_url} returned invalid model-list JSON ({err}).")
        } else {
            format!(
                "Local model server at {models_url} returned invalid model-list JSON ({err}). Response: {snippet}"
            )
        }
    })
}

fn parse_local_models(body: &str) -> Result<Vec<LocalModelInfo>, String> {
    let trimmed = body.trim_start_matches('\u{feff}');
    let value: Value = serde_json::from_str(trimmed).map_err(|err| err.to_string())?;
    let entries: Vec<&Value> = match &value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => match map.get("data").or_else(|| map.get("models")) {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(_) => return Err("the 'data' field is not an array".to_string()),
            None => return Err("the response has no 'data' or 'models' list".to_string()),
        },
        _ => return Err("the response is not a JSON object or array".to_string()),
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let (id, object) = match entry {
            Value::String(id) => (id.trim().to_string(), None),
            Value::Object(object) => {
                let id = object
                    .get("id")
                    .or_else(|| object.get("model"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                (id, Some(object))
            }
            _ => continue,
        };
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        let info = match object {
            Some(object) => LocalModelInfo {
                id,
                supports_image: detect_image_support(object),
                context_window: extract_context_window(object),
                max_tokens: extract_max_tokens(object),
            },
            None => LocalModelInfo {
                id,
                supports_image: None,
                context_window: None,
                max_tokens: None,
            },
        };
        out.push(info);
    }
    Ok(out)
}

fn find_local_model<'a>(infos: &'a [LocalModelInfo], id: &str) -> Option<&'a LocalModelInfo> {
    infos
        .iter()
        .find(|model| model.id == id)
        .or_else(|| infos.iter().find(|model| model.id.eq_ignore_ascii_case(id)))
}

fn detect_image_support(object: &Map<String, Value>) -> Option<bool> {
    let capabilities = object.get("capabilities").and_then(Value::as_object);
    let architecture = object.get("architecture").and_then(Value::as_object);
    let modalities = object.get("modalities").and_then(Value::as_object);

    let array_fields = [
        object.get("input_modalities"),
        architecture.and_then(|a| a.get("input_modalities")),
        modalities.and_then(|m| m.get("input")),
        object.get("input"),
        capabilities.and_then(|c| c.get("input_modalities")),
        capabilities.and_then(|c| c.get("input")),
    ];
    for field in array_fields.into_iter().flatten() {
        if let Some(items) = field.as_array() {
            let has_image = items
                .iter()
                .filter_map(Value::as_str)
                .any(|value| value.eq_ignore_ascii_case("image"));
            return Some(has_image);
        }
    }

    let modality = architecture
        .and_then(|a| a.get("modality"))
        .and_then(Value::as_str)
        .or_else(|| object.get("modality").and_then(Value::as_str));
    if let Some(modality) = modality {
        let input = modality.split("->").next().unwrap_or(modality);
        return Some(input.to_ascii_lowercase().contains("image"));
    }

    let bool_fields = [
        capabilities.and_then(|c| c.get("vision")),
        capabilities.and_then(|c| c.get("images")),
        capabilities.and_then(|c| c.get("image_input")),
        object.get("vision"),
        object.get("supports_vision"),
        object.get("supports_images"),
        object.get("supports_image_input"),
        object.get("image_input"),
    ];
    let mut saw_false = false;
    for field in bool_fields.into_iter().flatten() {
        if let Some(value) = field.as_bool() {
            if value {
                return Some(true);
            }
            saw_false = true;
        }
    }
    if saw_false { Some(false) } else { None }
}

fn as_positive_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64().filter(|n| *n > 0).or_else(|| {
            number
                .as_f64()
                .filter(|f| f.is_finite() && *f >= 1.0)
                .map(|f| f as u64)
        }),
        Value::String(text) => text.trim().parse::<u64>().ok().filter(|n| *n > 0),
        _ => None,
    }
}

fn extract_context_window(object: &Map<String, Value>) -> Option<u64> {
    const KEYS: [&str; 7] = [
        "context_length",
        "context_window",
        "contextWindow",
        "max_context_length",
        "max_model_len",
        "max_context_tokens",
        "n_ctx",
    ];
    for key in KEYS {
        if let Some(value) = object.get(key).and_then(as_positive_u64) {
            return Some(value);
        }
    }
    let limits = object.get("limits").and_then(Value::as_object)?;
    for key in ["context_window", "context_length", "max_context_tokens"] {
        if let Some(value) = limits.get(key).and_then(as_positive_u64) {
            return Some(value);
        }
    }
    None
}

fn extract_max_tokens(object: &Map<String, Value>) -> Option<u64> {
    if let Some(limits) = object.get("limits").and_then(Value::as_object) {
        for key in ["max_output_tokens", "max_tokens", "max_completion_tokens"] {
            if let Some(value) = limits.get(key).and_then(as_positive_u64) {
                return Some(value);
            }
        }
    }
    for key in [
        "max_output_tokens",
        "max_completion_tokens",
        "max_tokens",
        "maxTokens",
    ] {
        if let Some(value) = object.get(key).and_then(as_positive_u64) {
            return Some(value);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Session-only Pi provider registration (isolated PI_CODING_AGENT_DIR)
// ---------------------------------------------------------------------------

/// Compatibility flags chosen for local OpenAI-compatible servers. They avoid
/// fields that strict local servers commonly reject (`store`, developer role,
/// `max_completion_tokens`, streaming usage options, `strict` tools) and tolerate
/// servers that end streams without a `finish_reason`. Verified user overrides
/// from an existing Pi `models.json` are merged on top for loopback upgrades.
fn local_compat(overrides: &[Option<&Value>]) -> Value {
    let mut compat = Map::new();
    compat.insert("supportsStore".to_string(), Value::Bool(false));
    compat.insert("supportsDeveloperRole".to_string(), Value::Bool(false));
    compat.insert("supportsReasoningEffort".to_string(), Value::Bool(false));
    compat.insert("supportsUsageInStreaming".to_string(), Value::Bool(false));
    compat.insert("supportsFinishReason".to_string(), Value::Bool(false));
    compat.insert(
        "maxTokensField".to_string(),
        Value::String("max_tokens".to_string()),
    );
    compat.insert(
        "requiresNonNullAssistantContent".to_string(),
        Value::Bool(true),
    );
    compat.insert("supportsStrictMode".to_string(), Value::Bool(false));
    compat.insert("supportsOpenAIGrammarTools".to_string(), Value::Bool(false));
    for override_value in overrides.iter().flatten() {
        if let Some(object) = override_value.as_object() {
            for (key, value) in object {
                compat.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(compat)
}

struct ProviderModelSpec<'a> {
    model_id: &'a str,
    display_name: &'a str,
    base_url: &'a str,
    api: &'a str,
    api_key: &'a str,
    compat: Value,
    images: bool,
    context_window: u64,
    max_tokens: u64,
    reasoning: bool,
    extra_fields: Option<&'a Map<String, Value>>,
}

fn build_session_models_json(spec: &ProviderModelSpec<'_>) -> Value {
    let mut model = Map::new();
    model.insert("id".to_string(), Value::String(spec.model_id.to_string()));
    model.insert(
        "name".to_string(),
        Value::String(spec.display_name.to_string()),
    );
    model.insert("reasoning".to_string(), Value::Bool(spec.reasoning));
    let input = if spec.images {
        vec![json!("text"), json!("image")]
    } else {
        vec![json!("text")]
    };
    model.insert("input".to_string(), Value::Array(input));
    model.insert(
        "contextWindow".to_string(),
        Value::Number(spec.context_window.into()),
    );
    model.insert(
        "maxTokens".to_string(),
        Value::Number(spec.max_tokens.into()),
    );
    if let Some(extra) = spec.extra_fields {
        // Copy only non-secret model behavior fields. Never copy headers, apiKey,
        // or any credential-bearing configuration.
        for key in [
            "thinkingLevelMap",
            "samplingParams",
            "samplingParamsByThinkingLevel",
            "cost",
            "promptCache",
        ] {
            if let Some(value) = extra.get(key) {
                model.insert(key.to_string(), value.clone());
            }
        }
    }

    let mut provider = Map::new();
    provider.insert(
        "name".to_string(),
        Value::String(LOCAL_PROVIDER_NAME.to_string()),
    );
    provider.insert(
        "baseUrl".to_string(),
        Value::String(spec.base_url.to_string()),
    );
    provider.insert("api".to_string(), Value::String(spec.api.to_string()));
    provider.insert(
        "apiKey".to_string(),
        Value::String(spec.api_key.to_string()),
    );
    provider.insert("compat".to_string(), spec.compat.clone());
    provider.insert(
        "models".to_string(),
        Value::Array(vec![Value::Object(model)]),
    );

    let mut providers = Map::new();
    providers.insert(LOCAL_PROVIDER_ID.to_string(), Value::Object(provider));
    let mut root = Map::new();
    root.insert("providers".to_string(), Value::Object(providers));
    Value::Object(root)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("Could not write {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("Could not write {}", path.display()))?;
    file.flush()
        .with_context(|| format!("Could not write {}", path.display()))?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Could not restrict permissions on {}", path.display()))?;
    }
    Ok(())
}

fn create_private_dir(path: &Path) -> anyhow::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .with_context(|| format!("Could not create {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("Could not restrict permissions on {}", path.display()))?;
    }
    Ok(())
}

fn create_private_tempdir(prefix: &str) -> std::io::Result<crate::private_temp::OwnedTempDir> {
    crate::private_temp::private_owned_tempdir(prefix)
}

fn write_session_agent_dir(root: &Path, models_json: &Value) -> anyhow::Result<PathBuf> {
    let agent_dir = root.join("agent");
    create_private_dir(&agent_dir)?;
    let bytes = serde_json::to_vec_pretty(models_json)?;
    write_private_file(&agent_dir.join("models.json"), &bytes)?;
    Ok(agent_dir)
}

// ---------------------------------------------------------------------------
// Image validation and safe temp files
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageSniff {
    Supported(&'static str),
    AnimatedPng,
    Unsupported,
}

fn sniff_image_extension(bytes: &[u8]) -> ImageSniff {
    // PNG signature + IHDR chunk, rejecting animated PNG (acTL before IDAT).
    if bytes.len() >= 16 && bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        if u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) != 13
            || &bytes[12..16] != b"IHDR"
        {
            return ImageSniff::Unsupported;
        }
        return if png_has_animation_control(bytes) {
            ImageSniff::AnimatedPng
        } else {
            ImageSniff::Supported("png")
        };
    }
    // JPEG (Pi rejects the JPEG-LS SOF55 marker 0xF7).
    if bytes.len() >= 4
        && bytes[0] == 0xff
        && bytes[1] == 0xd8
        && bytes[2] == 0xff
        && bytes[3] != 0xf7
    {
        return ImageSniff::Supported("jpg");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return ImageSniff::Supported("gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return ImageSniff::Supported("webp");
    }
    ImageSniff::Unsupported
}

fn png_has_animation_control(bytes: &[u8]) -> bool {
    let mut offset = 8usize;
    while offset + 8 <= bytes.len() {
        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        if chunk_type == b"acTL" {
            return true;
        }
        if chunk_type == b"IDAT" {
            return false;
        }
        let Some(next) = offset.checked_add(12).and_then(|v| v.checked_add(length)) else {
            return false;
        };
        if next <= offset || next > bytes.len() {
            return false;
        }
        offset = next;
    }
    false
}

/// Explicit decoded-allocation ceiling for Pi image validation. This matches
/// the `image` crate's default (and graph full-decode) 512 MiB bounded decode
/// policy; combined with the graph's 40 megapixel / 20 MiB limits, a Pi
/// attachment cannot request an unbounded pixel buffer before cancellation.
const PI_IMAGE_DECODE_ALLOC_LIMIT: u64 = 512 * 1024 * 1024;
/// Small bounded in-process cache of successful validation results. Entries
/// hold only content digests plus format/constraint identity, never image bytes
/// or filenames. Failed or cancelled validations are never cached.
const PI_IMAGE_VALIDATION_CACHE_CAPACITY: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PiImageValidationKey {
    format: &'static str,
    digest: [u8; 32],
    max_bytes: u64,
    max_pixels: u64,
    max_alloc_bytes: u64,
}

static PI_IMAGE_VALIDATION_CACHE: OnceLock<Mutex<VecDeque<PiImageValidationKey>>> = OnceLock::new();

fn image_validation_cache() -> &'static Mutex<VecDeque<PiImageValidationKey>> {
    PI_IMAGE_VALIDATION_CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn image_validation_cache_contains(key: &PiImageValidationKey) -> bool {
    let cache = image_validation_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.iter().any(|existing| existing == key)
}

fn image_validation_cache_insert(key: PiImageValidationKey) {
    let mut cache = image_validation_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.iter().any(|existing| *existing == key) {
        return;
    }
    if cache.len() >= PI_IMAGE_VALIDATION_CACHE_CAPACITY {
        cache.pop_front();
    }
    cache.push_back(key);
}

#[cfg(test)]
thread_local! {
    static PI_IMAGE_DECODE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_decode_attempts() {
    PI_IMAGE_DECODE_ATTEMPTS.with(|attempts| attempts.set(0));
}

#[cfg(test)]
fn decode_attempts() -> usize {
    PI_IMAGE_DECODE_ATTEMPTS.with(|attempts| attempts.get())
}

#[cfg(test)]
fn clear_image_validation_cache() {
    image_validation_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

#[cfg(test)]
fn image_validation_cache_len() -> usize {
    image_validation_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len()
}

fn pi_image_reader(
    bytes: &[u8],
    format: image::ImageFormat,
) -> image::ImageReader<std::io::Cursor<&[u8]>> {
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let max_axis = u32::try_from(crate::graph::MAX_IMAGE_PIXELS).unwrap_or(u32::MAX);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_axis);
    limits.max_image_height = Some(max_axis);
    limits.max_alloc = Some(PI_IMAGE_DECODE_ALLOC_LIMIT);
    reader.limits(limits);
    reader
}

fn check_pi_image_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("image has zero dimensions".to_string());
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > crate::graph::MAX_IMAGE_PIXELS {
        return Err(format!(
            "image is {width}x{height} ({pixels} pixels), exceeding the {} pixel limit",
            crate::graph::MAX_IMAGE_PIXELS
        ));
    }
    Ok(())
}

/// Pi silently omits prompt images whose bytes fail its own image processing, so
/// validate PNG/JPEG/WebP decodability here (using the manifest's existing `image`
/// crate with png/jpeg/webp features) instead of relying only on magic bytes.
/// Limits mirror the graph's 20 MiB / 40 megapixel validation and bounded
/// decode allocation so oversized attachments fail before a full pixel buffer
/// is allocated.
#[cfg(test)]
fn validate_image_decodes(extension: &str, bytes: &[u8]) -> Result<(), String> {
    validate_image_decodes_with_cancel(extension, bytes, &|| false)
}

fn validate_image_decodes_with_cancel(
    extension: &str,
    bytes: &[u8],
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    if cancelled() {
        return Err("cancelled".to_string());
    }
    if bytes.len() > crate::graph::MAX_IMAGE_BYTES {
        return Err(format!(
            "image is {} bytes, exceeding the {} byte (20 MiB) limit",
            bytes.len(),
            crate::graph::MAX_IMAGE_BYTES
        ));
    }
    let (format_name, format) = match extension {
        "png" => ("png", image::ImageFormat::Png),
        "jpg" => ("jpg", image::ImageFormat::Jpeg),
        "webp" => ("webp", image::ImageFormat::WebP),
        "gif" => {
            if bytes.len() < 14 {
                return Err("GIF data is truncated".to_string());
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    if cancelled() {
        return Err("cancelled".to_string());
    }
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let key = PiImageValidationKey {
        format: format_name,
        digest,
        max_bytes: crate::graph::MAX_IMAGE_BYTES as u64,
        max_pixels: crate::graph::MAX_IMAGE_PIXELS,
        max_alloc_bytes: PI_IMAGE_DECODE_ALLOC_LIMIT,
    };
    if cancelled() {
        return Err("cancelled".to_string());
    }
    if image_validation_cache_contains(&key) {
        if cancelled() {
            return Err("cancelled".to_string());
        }
        return Ok(());
    }
    let reader = pi_image_reader(bytes, format);
    let (width, height) = reader.into_dimensions().map_err(|err| err.to_string())?;
    if cancelled() {
        return Err("cancelled".to_string());
    }
    check_pi_image_dimensions(width, height)?;
    if cancelled() {
        return Err("cancelled".to_string());
    }
    #[cfg(test)]
    PI_IMAGE_DECODE_ATTEMPTS.with(|attempts| attempts.set(attempts.get() + 1));
    let decoded = pi_image_reader(bytes, format).decode().map_err(|err| {
        if cancelled() {
            "cancelled".to_string()
        } else {
            err.to_string()
        }
    })?;
    if cancelled() {
        return Err("cancelled".to_string());
    }
    check_pi_image_dimensions(decoded.width(), decoded.height())?;
    if cancelled() {
        return Err("cancelled".to_string());
    }
    image_validation_cache_insert(key);
    Ok(())
}

#[derive(Debug)]
struct PreparedImages {
    _temp: Option<crate::private_temp::OwnedTempDir>,
    paths: Vec<PathBuf>,
}

fn attachment_label(image: &Attachment, index: usize) -> String {
    let name = image.name.trim();
    if name.is_empty() {
        format!("image {}", index + 1)
    } else {
        truncate_chars(name, 80)
    }
}

#[cfg(test)]
fn prepare_images(images: &[Attachment]) -> anyhow::Result<PreparedImages> {
    prepare_images_with_cancel(images, &|| false)
}

fn prepare_images_with_ctx(
    images: &[Attachment],
    ctx: Option<&RunContext>,
) -> anyhow::Result<PreparedImages> {
    prepare_images_with_cancel(images, &|| ctx.is_some_and(RunContext::cancelled))
}

fn cancelled_image_preparation() -> anyhow::Error {
    anyhow!("Run cancelled")
}

fn prepare_images_with_cancel(
    images: &[Attachment],
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<PreparedImages> {
    if cancelled() {
        return Err(cancelled_image_preparation());
    }
    if images.is_empty() {
        return Ok(PreparedImages {
            _temp: None,
            paths: Vec::new(),
        });
    }
    let temp = create_private_tempdir("aero-pi-images-")
        .context("Could not create a private temporary directory for image attachments")?;
    if cancelled() {
        return Err(cancelled_image_preparation());
    }
    let mut paths = Vec::with_capacity(images.len());
    for (index, image) in images.iter().enumerate() {
        if cancelled() {
            return Err(cancelled_image_preparation());
        }
        let label = attachment_label(image, index);
        if image.bytes.is_empty() {
            bail!(
                "Attachment '{label}' is empty. Attach a non-empty PNG, JPEG, WebP, or GIF image."
            );
        }
        let extension = match sniff_image_extension(&image.bytes) {
            ImageSniff::Supported(extension) => {
                if let Err(reason) =
                    validate_image_decodes_with_cancel(extension, &image.bytes, cancelled)
                {
                    if cancelled() {
                        return Err(cancelled_image_preparation());
                    }
                    let format_name = match extension {
                        "png" => "PNG",
                        "jpg" => "JPEG",
                        "webp" => "WebP",
                        _ => "GIF",
                    };
                    bail!(
                        "Attachment '{label}' is not a valid {format_name} image ({reason}). Aero passes images to Pi unchanged, so convert it to a valid PNG, JPEG, WebP, or GIF and attach it again."
                    );
                }
                extension
            }
            ImageSniff::AnimatedPng => bail!(
                "Attachment '{label}' is an animated PNG, which Pi does not accept as an inline image. Attach a static PNG, JPEG, WebP, or GIF instead."
            ),
            ImageSniff::Unsupported => {
                let mime = image.mime.trim();
                let mime_text = if mime.is_empty() {
                    "no MIME type".to_string()
                } else {
                    truncate_chars(mime, 64)
                };
                bail!(
                    "Attachment '{label}' is not a supported image ({mime_text}). Aero passes images to Pi unchanged, so convert it to PNG, JPEG, WebP, or GIF and attach it again."
                );
            }
        };
        if cancelled() {
            return Err(cancelled_image_preparation());
        }
        let path = temp.path().join(format!("image-{index}.{extension}"));
        write_private_file(&path, &image.bytes)?;
        paths.push(path);
    }
    if cancelled() {
        return Err(cancelled_image_preparation());
    }
    Ok(PreparedImages {
        _temp: Some(temp),
        paths,
    })
}

#[cfg(test)]
mod image_validation_tests {
    use super::*;

    static PI_IMAGE_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn cache_test_guard() -> std::sync::MutexGuard<'static, ()> {
        PI_IMAGE_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn tiny_png_with_color(color: [u8; 4]) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(1, 1, image::Rgba(color));
        let mut png = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    fn tiny_png() -> Vec<u8> {
        tiny_png_with_color([255, 0, 0, 255])
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn png_with_declared_dimensions(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = tiny_png();
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        let checksum = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&checksum.to_be_bytes());
        bytes
    }

    #[test]
    fn pi_image_validation_matches_graph_pixel_and_byte_limits() {
        let huge_header = png_with_declared_dimensions(8_000, 8_000);
        let error = validate_image_decodes("png", &huge_header).unwrap_err();
        assert!(error.contains("8000x8000"), "{error}");
        assert!(error.contains("64000000 pixels"), "{error}");
        assert!(error.contains("40000000 pixel limit"), "{error}");

        assert!(check_pi_image_dimensions(4_000, 10_000).is_ok());
        let boundary = check_pi_image_dimensions(4_001, 10_000).unwrap_err();
        assert!(boundary.contains("40000000 pixel limit"), "{boundary}");

        let oversized = vec![0u8; crate::graph::MAX_IMAGE_BYTES + 1];
        let error = validate_image_decodes("png", &oversized).unwrap_err();
        assert!(error.contains("20 MiB"), "{error}");
        assert!(error.contains(&oversized.len().to_string()), "{error}");
    }

    #[test]
    fn pi_image_validation_checks_cancellation_between_header_and_decode() {
        let _guard = cache_test_guard();
        clear_image_validation_cache();
        reset_decode_attempts();
        let png = tiny_png_with_color([12, 34, 56, 255]);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let cancelled = || calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3;
        let error = validate_image_decodes_with_cancel("png", &png, &cancelled).unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "cancellation should be checked before starting the full decode"
        );
        assert_eq!(decode_attempts(), 0, "cancelled validation must not decode");
        assert_eq!(image_validation_cache_len(), 0);
    }

    #[test]
    fn pi_prepare_images_checks_cancellation_between_attachments() {
        let _guard = cache_test_guard();
        clear_image_validation_cache();
        let images = vec![
            Attachment {
                name: "first.png".to_string(),
                mime: "image/png".to_string(),
                bytes: tiny_png_with_color([12, 34, 56, 255]),
            },
            Attachment {
                name: "second.png".to_string(),
                mime: "image/png".to_string(),
                bytes: tiny_png_with_color([78, 90, 123, 255]),
            },
        ];
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let cancelled = || {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Let the first attachment pass validation and cancel before the
            // second one is read/decoded.
            call >= 11
        };
        let error = prepare_images_with_cancel(&images, &cancelled).unwrap_err();
        assert!(
            error.to_string().to_lowercase().contains("cancel"),
            "{error}"
        );
        assert!(
            calls.load(std::sync::atomic::Ordering::SeqCst) >= 12,
            "cancellation was not observed between attachments"
        );

        let (tx, _rx) = std::sync::mpsc::channel();
        let shared = std::sync::Arc::new(super::super::Shared::new(tx, Vec::new()));
        let ctx = RunContext {
            shared: shared.clone(),
        };
        shared.cancel();
        let error = prepare_images_with_ctx(&images, Some(&ctx)).unwrap_err();
        assert!(
            error.to_string().to_lowercase().contains("cancel"),
            "{error}"
        );
    }

    #[test]
    fn pi_image_validation_cache_hits_same_bytes_and_never_caches_modified_or_truncated() {
        let _guard = cache_test_guard();
        clear_image_validation_cache();
        reset_decode_attempts();

        let png = tiny_png_with_color([17, 203, 91, 255]);
        validate_image_decodes("png", &png).unwrap();
        assert_eq!(decode_attempts(), 1);
        assert_eq!(image_validation_cache_len(), 1);

        // Identical bytes repeat: successful validation is served from the
        // digest cache without a second full decode.
        validate_image_decodes("png", &png).unwrap();
        assert_eq!(decode_attempts(), 1);
        assert_eq!(image_validation_cache_len(), 1);

        // Truncated header-only data must not inherit the cached success and
        // failed validation is never inserted.
        let truncated = &png[..33];
        assert!(validate_image_decodes("png", truncated).is_err());
        assert!(validate_image_decodes("png", truncated).is_err());
        assert_eq!(image_validation_cache_len(), 1);

        // Modified valid bytes are a new digest and validated separately.
        let modified = tiny_png_with_color([200, 17, 33, 255]);
        let attempts_before_modified = decode_attempts();
        validate_image_decodes("png", &modified).unwrap();
        assert_eq!(decode_attempts(), attempts_before_modified + 1);
        assert_eq!(image_validation_cache_len(), 2);
        validate_image_decodes("png", &modified).unwrap();
        assert_eq!(decode_attempts(), attempts_before_modified + 1);

        // Corrupted bytes fail during full decode, are not cached, and fail
        // again on retry instead of inheriting a previous success.
        let mut corrupted = png.clone();
        let payload_index = 45.min(corrupted.len() - 1);
        corrupted[payload_index] ^= 0x01;
        let attempts_before_corrupted = decode_attempts();
        assert!(validate_image_decodes("png", &corrupted).is_err());
        assert_eq!(decode_attempts(), attempts_before_corrupted + 1);
        assert_eq!(image_validation_cache_len(), 2);
        assert!(validate_image_decodes("png", &corrupted).is_err());
        assert_eq!(decode_attempts(), attempts_before_corrupted + 2);
        validate_image_decodes("png", &png).unwrap();
        assert_eq!(decode_attempts(), attempts_before_corrupted + 2);

        // Cache growth is bounded; only successful digest keys are retained.
        for index in 0..(PI_IMAGE_VALIDATION_CACHE_CAPACITY + 8) {
            let distinct = tiny_png_with_color([index as u8, 41, 59, 255]);
            validate_image_decodes("png", &distinct).unwrap();
        }
        assert_eq!(
            image_validation_cache_len(),
            PI_IMAGE_VALIDATION_CACHE_CAPACITY
        );
    }
}

// ---------------------------------------------------------------------------
// Configured Pi loopback image-capability upgrade
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PiImageFailure {
    reason: String,
    base_url: Option<String>,
    key_env_name: Option<String>,
    live_text_only: bool,
}

impl PiImageFailure {
    fn plain(reason: String) -> Self {
        Self {
            reason,
            base_url: None,
            key_env_name: None,
            live_text_only: false,
        }
    }
}

fn pi_agent_dir(workspace: &Path) -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("PI_CODING_AGENT_DIR")
        && !raw.is_empty()
    {
        let text = raw.to_string_lossy();
        let expanded = if text == "~" {
            dirs::home_dir()?
        } else if let Some(rest) = text.strip_prefix("~/") {
            dirs::home_dir()?.join(rest)
        } else {
            PathBuf::from(&raw)
        };
        // Pi is launched with its current directory set to the workspace, so a
        // relative PI_CODING_AGENT_DIR resolves from there.
        let absolute = if expanded.is_absolute() {
            expanded
        } else {
            workspace.join(expanded)
        };
        return Some(absolute);
    }
    dirs::home_dir().map(|home| home.join(".pi").join("agent"))
}

fn parse_json_with_comments(raw: &str) -> Result<Value, String> {
    let cleaned = raw.trim_start_matches('\u{feff}');
    match serde_json::from_str(cleaned) {
        Ok(value) => Ok(value),
        Err(_) => {
            let stripped = strip_json_comments(cleaned);
            serde_json::from_str(&stripped).map_err(|err| err.to_string())
        }
    }
}

fn strip_json_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
            }
            '/' => match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if next == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    let mut previous = '\0';
                    for next in chars.by_ref() {
                        if previous == '*' && next == '/' {
                            break;
                        }
                        previous = next;
                    }
                }
                _ => out.push(ch),
            },
            _ => out.push(ch),
        }
    }
    out
}

/// Build a session-only provider registration equivalent to a configured Pi provider
/// for a loopback endpoint whose live `/models` response advertises image input.
/// Literal API keys, credential headers, and `!command` keys are never copied.
fn resolve_pi_loopback_for_images(
    workspace: &Path,
    provider: &str,
    model_id: &str,
    ctx: Option<&RunContext>,
) -> Result<Value, PiImageFailure> {
    let Some(agent_dir) = pi_agent_dir(workspace) else {
        return Err(PiImageFailure::plain(
            "Aero could not determine Pi's agent directory to inspect its models.json.".to_string(),
        ));
    };
    resolve_pi_loopback_for_images_in_with_ctx(&agent_dir, provider, model_id, ctx)
}

#[cfg(test)]
fn resolve_pi_loopback_for_images_in(
    agent_dir: &Path,
    provider: &str,
    model_id: &str,
) -> Result<Value, PiImageFailure> {
    resolve_pi_loopback_for_images_in_with_ctx(agent_dir, provider, model_id, None)
}

fn resolve_pi_loopback_for_images_in_with_ctx(
    agent_dir: &Path,
    provider: &str,
    model_id: &str,
    ctx: Option<&RunContext>,
) -> Result<Value, PiImageFailure> {
    let models_path = agent_dir.join("models.json");
    let raw = fs::read_to_string(&models_path).map_err(|err| {
        PiImageFailure::plain(format!(
            "Aero could not read Pi's models.json at {} ({err}). If this provider is defined by a Pi extension, Aero cannot inspect its endpoint for live image support.",
            models_path.display()
        ))
    })?;
    let root = parse_json_with_comments(&raw).map_err(|err| {
        PiImageFailure::plain(format!(
            "Aero could not parse Pi's models.json at {} ({err}).",
            models_path.display()
        ))
    })?;
    let Some(provider_object) = root
        .get("providers")
        .and_then(Value::as_object)
        .and_then(|providers| providers.get(provider))
        .and_then(Value::as_object)
    else {
        return Err(PiImageFailure::plain(format!(
            "Pi provider '{provider}' is not defined in {}; Aero cannot inspect its endpoint for live image support.",
            models_path.display()
        )));
    };
    let model_definition = provider_object
        .get("models")
        .and_then(Value::as_array)
        .and_then(|models| {
            models
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(model_id))
        })
        .and_then(Value::as_object);
    let key_env_name = provider_object
        .get("apiKey")
        .and_then(Value::as_str)
        .and_then(single_env_ref_name);
    let Some(base_raw) = model_definition
        .and_then(|model| model.get("baseUrl"))
        .and_then(Value::as_str)
        .or_else(|| provider_object.get("baseUrl").and_then(Value::as_str))
    else {
        return Err(PiImageFailure {
            reason: format!(
                "Pi provider '{provider}' has no baseUrl in {}; Aero cannot verify live image support. If the model accepts images, add \"image\" to its \"input\" list in Pi's models.json.",
                models_path.display()
            ),
            base_url: None,
            key_env_name,
            live_text_only: false,
        });
    };
    let base = match normalize_local_base(base_raw) {
        Ok(base) => base,
        Err(err) => {
            return Err(PiImageFailure {
                reason: format!(
                    "Aero could not use Pi provider '{provider}' baseUrl to verify live image support: {err}"
                ),
                base_url: None,
                key_env_name,
                live_text_only: false,
            });
        }
    };
    if !is_loopback_url(&base) {
        return Err(PiImageFailure {
            reason: format!(
                "Pi provider '{provider}' is configured for a non-loopback endpoint, so Aero will not probe it for live image capabilities."
            ),
            base_url: None,
            key_env_name,
            live_text_only: false,
        });
    }

    let base_failure = |reason: String, live_text_only: bool| PiImageFailure {
        reason,
        base_url: Some(base.clone()),
        key_env_name: key_env_name.clone(),
        live_text_only,
    };

    let models_url = format!("{base}/models");
    let infos = fetch_local_models_with_ctx(
        &models_url,
        key_env_name.as_deref(),
        LOCAL_PROBE_TIMEOUT,
        ctx,
    )
    .map_err(|err| {
        base_failure(
            format!("Aero could not read live capabilities from {models_url}: {err}"),
            false,
        )
    })?;
    let Some(info) = find_local_model(&infos, model_id) else {
        return Err(base_failure(
            format!(
                "The live endpoint {models_url} did not list model '{model_id}'. Load the model on the server or check the model ID."
            ),
            false,
        ));
    };
    match info.supports_image {
        Some(true) => {}
        Some(false) => {
            return Err(base_failure(
                format!(
                    "The live endpoint {models_url} reports that model '{model_id}' is text-only (GET /models lists no image input)."
                ),
                true,
            ));
        }
        None => {
            return Err(base_failure(
                format!(
                    "The live endpoint {models_url} did not report whether model '{model_id}' accepts images."
                ),
                false,
            ));
        }
    }

    let api = model_definition
        .and_then(|model| model.get("api"))
        .and_then(Value::as_str)
        .or_else(|| provider_object.get("api").and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("openai-completions");
    let provider_compat = provider_object.get("compat");
    let model_compat = model_definition.and_then(|model| model.get("compat"));
    let compat = local_compat(&[provider_compat, model_compat]);
    let configured_key = provider_object.get("apiKey").and_then(Value::as_str);
    let api_key = configured_key
        .and_then(single_env_ref_name)
        .map(|name| format!("${name}"))
        .unwrap_or_else(|| "local".to_string());
    let context_window = model_definition
        .and_then(|model| model.get("contextWindow"))
        .and_then(as_positive_u64)
        .or(info.context_window)
        .unwrap_or(32768)
        .clamp(1024, 100_000_000);
    let max_tokens = model_definition
        .and_then(|model| model.get("maxTokens"))
        .and_then(as_positive_u64)
        .unwrap_or_else(|| info.max_tokens.map(|value| value.min(8192)).unwrap_or(4096))
        .clamp(1, context_window);
    let reasoning = model_definition
        .and_then(|model| model.get("reasoning"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let display_name = model_definition
        .and_then(|model| model.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(model_id);

    let spec = ProviderModelSpec {
        model_id,
        display_name,
        base_url: &base,
        api,
        api_key: &api_key,
        compat,
        images: true,
        context_window,
        max_tokens,
        reasoning,
        extra_fields: model_definition,
    };
    Ok(build_session_models_json(&spec))
}

fn format_pi_image_failure(provider: &str, model_id: &str, failure: &PiImageFailure) -> String {
    let model_ref = format!("{provider}/{model_id}");
    let mut message = format!(
        "Pi model '{model_ref}' cannot be used with the attached image(s) without risking silently dropped images. {}",
        failure.reason
    );
    if failure.live_text_only {
        message.push_str("\n\nRemove the image attachments or choose a vision-capable model.");
    } else if let Some(base) = &failure.base_url {
        message.push_str(&format!(
            "\n\nTo send images to this local endpoint, add a Local model source in Aero with base URL {base}, select model '{model_id}', and attach the images again"
        ));
        if failure.key_env_name.is_some() {
            message.push_str(
                " (make sure the API key environment variable referenced by that Pi provider is set)",
            );
        }
        message.push_str(
            ". Alternatively, add \"image\" to that model's \"input\" list in Pi's models.json and refresh the Pi model list.",
        );
    } else {
        message.push_str(
            "\n\nChoose a vision-capable Pi model (listed with images=yes by `pi --list-models`), or add a Local model source in Aero pointing at the server's OpenAI-compatible base URL ending in /v1.",
        );
    }
    message
}

fn pi_default_image_guidance() -> String {
    "Pi's configured default model ('default') was selected with image attachments. Aero cannot verify whether Pi's default model accepts images, and Pi silently omits images for text-only models. Select an explicit vision-capable Pi model, or add and select a Local model source with the endpoint's base URL, then run again.".to_string()
}

// ---------------------------------------------------------------------------
// Command construction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PiInvocation {
    provider: Option<String>,
    /// `None` only for Pi's configured/default model (no --provider/--model flags).
    model: Option<String>,
    /// Set only for a session-only isolated provider (Local or loopback vision upgrade).
    agent_dir: Option<PathBuf>,
}

fn apply_access_flags(cmd: &mut Command, access: &Access) {
    // Disable package loading and resources that can execute code or add hidden tools.
    // These flags apply to both Ask and Build so user-installed Pi packages do not
    // start up or introduce side effects during an Aero run.
    cmd.arg("--no-extensions")
        .arg("--no-mcp")
        .arg("--no-skills")
        .arg("--no-prompt-templates")
        .arg("--no-themes");

    match access {
        Access::Ask => {
            // Genuinely read-only: only the read-only built-in tools, no project trust,
            // no extension/MCP tools (also denied explicitly), and no shell/edit tools.
            cmd.arg("--no-approve")
                .arg("--tools")
                .arg(ASK_TOOLS)
                .arg("--exclude-tools")
                .arg(ASK_EXCLUDED_TOOLS);
        }
        Access::Build => {
            // Build explicitly trusts the workspace and enables built-in coding tools.
            cmd.arg("--approve")
                .arg("--tools")
                .arg(BUILD_TOOLS)
                .arg("--exclude-tools")
                .arg(BUILD_EXCLUDED_TOOLS);
        }
    }
}

fn apply_proposal_flags(cmd: &mut Command) {
    // Pi 1.10 disables every built-in, extension, custom, and MCP tool with
    // --no-tools; --exclude-tools '*' is defence in depth. Context files
    // (AGENTS/CLAUDE), extensions, skills, templates, themes, project trust,
    // sessions, and the default/append system prompts are all disabled or
    // replaced so proposal requests carry only the fixed instruction and prompt.
    cmd.arg("--no-extensions")
        .arg("--no-mcp")
        .arg("--no-skills")
        .arg("--no-prompt-templates")
        .arg("--no-themes")
        .arg("--no-approve")
        .arg("--no-context-files")
        .arg("--no-tools")
        .arg("--exclude-tools")
        .arg("*")
        .arg("--system-prompt")
        .arg(PROPOSAL_SYSTEM_PROMPT)
        .arg("--append-system-prompt")
        .arg("");
}

#[cfg(test)]
fn build_run_command(
    workspace: &Path,
    access: &Access,
    invocation: &PiInvocation,
    image_paths: &[PathBuf],
) -> Command {
    build_run_command_with_mode(
        workspace,
        PiRunMode::Access(*access),
        invocation,
        image_paths,
    )
}

#[cfg(test)]
fn build_run_command_with_mode(
    workspace: &Path,
    mode: PiRunMode,
    invocation: &PiInvocation,
    image_paths: &[PathBuf],
) -> Command {
    build_run_command_for_program(Path::new("pi"), workspace, mode, invocation, image_paths)
        .expect("test command construction")
}

fn build_run_command_for_program(
    program: &Path,
    workspace: &Path,
    mode: PiRunMode,
    invocation: &PiInvocation,
    image_paths: &[PathBuf],
) -> anyhow::Result<Command> {
    // Collect arguments on a scratch Command so the existing access/proposal
    // flag builders stay argument-array based; the real Command uses the
    // resolved absolute executable (and a safe cmd.exe wrapper for Windows
    // npm .cmd/.bat shims).
    let mut arguments = Command::new("aero-argument-builder");
    arguments
        .arg("--mode")
        .arg("json")
        .arg("--print")
        .arg("--no-session")
        .arg("--offline");
    match mode {
        PiRunMode::Access(access) => apply_access_flags(&mut arguments, &access),
        PiRunMode::Proposal => apply_proposal_flags(&mut arguments),
    }
    if let Some(provider) = &invocation.provider {
        arguments.arg("--provider").arg(provider);
    }
    if let Some(model) = &invocation.model {
        arguments.arg("--model").arg(model);
    }
    for path in image_paths {
        let mut argument = OsString::from("@");
        argument.push(path.as_os_str());
        arguments.arg(argument);
    }
    let args: Vec<OsString> = arguments.get_args().map(|arg| arg.to_os_string()).collect();
    let mut cmd = host::command_with_args(program, args)?;
    cmd.current_dir(workspace);
    if let Some(agent_dir) = &invocation.agent_dir {
        cmd.env("PI_CODING_AGENT_DIR", agent_dir);
        cmd.env("PI_OFFLINE", "1");
    }
    Ok(cmd)
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

fn execute_pi_run(
    program: &Path,
    request: &Request,
    invocation: &PiInvocation,
    prepared_images: &PreparedImages,
    ctx: &RunContext,
    mode: PiRunMode,
) -> anyhow::Result<()> {
    if ctx.cancelled() {
        return Err(anyhow!("Run cancelled"));
    }
    let cmd = build_run_command_for_program(
        program,
        &request.workspace,
        mode,
        invocation,
        &prepared_images.paths,
    )?;
    let stdin = Some(request.prompt.as_bytes().to_vec());
    let had_images = !request.images.is_empty();
    let mut parser = if mode.is_proposal() {
        PiStreamParser::proposal()
    } else {
        PiStreamParser::default()
    };

    let stream_result = ctx.stream(cmd, stdin, |line| {
        if ctx.cancelled() {
            return Err(anyhow!("Run cancelled"));
        }
        parser.on_line(line, &mut |event| ctx.emit(event));
        if parser.proposal_tool_violation().is_some() {
            return Err(anyhow!(
                "{}",
                format_pi_failure(
                    &request.model.id,
                    parser
                        .terminal_failure()
                        .unwrap_or_else(|| PiStreamError::ToolBlocked("tool".to_string())),
                    had_images
                )
            ));
        }
        Ok(())
    });

    if ctx.cancelled() {
        return Err(anyhow!("Run cancelled"));
    }

    if let Err(stream_error) = stream_result {
        if let Some(failure) = parser.terminal_failure() {
            return Err(anyhow!(
                "{}",
                format_pi_failure(&request.model.id, failure, had_images)
            ));
        }
        let detail = format!("{stream_error:#}");
        return Err(anyhow!(
            "{}",
            classify_pi_error(&request.model.id, &detail, had_images)
        ));
    }

    if let Some(failure) = parser.terminal_failure() {
        return Err(anyhow!(
            "{}",
            format_pi_failure(&request.model.id, failure, had_images)
        ));
    }

    parser.finish().map_err(|failure| {
        anyhow!(
            "{}",
            format_pi_failure(&request.model.id, failure, had_images)
        )
    })
}

fn run_local(
    request: &Request,
    ctx: &RunContext,
    mode: PiRunMode,
    program: &Path,
) -> anyhow::Result<()> {
    let base = normalize_local_base(&request.local.base_url).map_err(|err| anyhow!(err))?;
    let key_env = validate_local_key_env(&request.local).map_err(|err| anyhow!(err))?;
    // Validate and stage attachments before any network probe or Pi launch.
    let prepared_images = prepare_images_with_ctx(&request.images, Some(ctx))?;
    if ctx.cancelled() {
        return Err(anyhow!("Run cancelled"));
    }
    let api_key = match &key_env {
        Some(name) => format!("${name}"),
        None => "local".to_string(),
    };

    // Live capability check is best-effort when images are attached. Custom model IDs
    // work even when /models is unavailable or does not list them, but an endpoint
    // that explicitly reports a model as text-only gets an actionable error up front.
    let mut live_info: Option<LocalModelInfo> = None;
    if !request.images.is_empty() {
        if ctx.cancelled() {
            return Err(anyhow!("Run cancelled"));
        }
        let models_url = format!("{base}/models");
        let probe = fetch_local_models_with_ctx(
            &models_url,
            key_env.as_deref(),
            LOCAL_PROBE_TIMEOUT,
            Some(ctx),
        );
        if ctx.cancelled() {
            return Err(anyhow!("Run cancelled"));
        }
        if let Ok(infos) = probe
            && let Some(info) = find_local_model(&infos, &request.model.id)
        {
            if info.supports_image == Some(false) {
                bail!(
                    "Local model '{}' at {base} reports text-only input at GET /models. Remove the image attachments or choose a vision-capable model.",
                    request.model.id
                );
            }
            live_info = Some(info.clone());
        }
    }
    if ctx.cancelled() {
        return Err(anyhow!("Run cancelled"));
    }

    let context_window = live_info
        .as_ref()
        .and_then(|info| info.context_window)
        .unwrap_or(32768)
        .clamp(1024, 100_000_000);
    let max_tokens = live_info
        .as_ref()
        .and_then(|info| info.max_tokens)
        .map(|value| value.min(8192))
        .unwrap_or(4096)
        .clamp(1, context_window);
    let compat = local_compat(&[]);
    let spec = ProviderModelSpec {
        model_id: &request.model.id,
        display_name: &request.model.id,
        base_url: &base,
        api: "openai-completions",
        api_key: &api_key,
        compat,
        images: true,
        context_window,
        max_tokens,
        reasoning: false,
        extra_fields: None,
    };
    let models_json = build_session_models_json(&spec);

    let temp = create_private_tempdir("aero-pi-")
        .context("Could not create a private temporary directory for Pi")?;
    let agent_dir = write_session_agent_dir(temp.path(), &models_json)?;
    let invocation = PiInvocation {
        provider: Some(LOCAL_PROVIDER_ID.to_string()),
        model: Some(request.model.id.clone()),
        agent_dir: Some(agent_dir),
    };
    let result = execute_pi_run(program, request, &invocation, &prepared_images, ctx, mode);
    drop(prepared_images);
    drop(temp);
    result
}

fn run_pi_source(
    request: &Request,
    ctx: &RunContext,
    mode: PiRunMode,
    program: &Path,
) -> anyhow::Result<()> {
    // Validate and stage attachments before resolving providers or launching Pi.
    let prepared_images = prepare_images_with_ctx(&request.images, Some(ctx))?;
    if ctx.cancelled() {
        return Err(anyhow!("Run cancelled"));
    }
    if request.model.id == PI_DEFAULT_MODEL_ID {
        if !request.images.is_empty() {
            bail!("{}", pi_default_image_guidance());
        }
        let invocation = PiInvocation {
            provider: None,
            model: None,
            agent_dir: None,
        };
        let result = execute_pi_run(program, request, &invocation, &prepared_images, ctx, mode);
        drop(prepared_images);
        return result;
    }

    let (provider, model_id) = split_pi_model_ref(&request.model.id)?;
    let mut invocation = PiInvocation {
        provider: provider.map(str::to_string),
        model: Some(model_id.to_string()),
        agent_dir: None,
    };
    let mut session_temp: Option<crate::private_temp::OwnedTempDir> = None;

    if !request.images.is_empty() {
        let declared_images =
            provider.and_then(|name| pi_model_declared_images(program, name, model_id, Some(ctx)));
        if ctx.cancelled() {
            return Err(anyhow!("Run cancelled"));
        }
        if declared_images != Some(true) {
            let Some(provider_name) = provider else {
                bail!(
                    "Model '{}' was selected with image attachments, but Aero could not tell whether it accepts images. Choose a vision-capable Pi model listed with images=yes by `pi --list-models`, or use a Local model source with the endpoint's base URL.",
                    request.model.id
                );
            };
            let models_json = match resolve_pi_loopback_for_images(
                &request.workspace,
                provider_name,
                model_id,
                Some(ctx),
            ) {
                Ok(value) => value,
                Err(_) if ctx.cancelled() => return Err(anyhow!("Run cancelled")),
                Err(failure) => {
                    bail!(
                        "{}",
                        format_pi_image_failure(provider_name, model_id, &failure)
                    );
                }
            };
            if ctx.cancelled() {
                return Err(anyhow!("Run cancelled"));
            }
            let temp = create_private_tempdir("aero-pi-")
                .context("Could not create a private temporary directory for Pi image support")?;
            let agent_dir = write_session_agent_dir(temp.path(), &models_json)?;
            invocation.provider = Some(LOCAL_PROVIDER_ID.to_string());
            invocation.model = Some(model_id.to_string());
            invocation.agent_dir = Some(agent_dir);
            session_temp = Some(temp);
        }
    }

    let result = execute_pi_run(program, request, &invocation, &prepared_images, ctx, mode);
    drop(prepared_images);
    drop(session_temp);
    result
}

// ---------------------------------------------------------------------------
// Pi JSONL event parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum PiStreamError {
    Provider(String),
    Aborted(String),
    Length(String),
    NoResponse(String),
    UnexpectedOutput(String),
    ToolBlocked(String),
}

/// Maximum content indices tracked per assistant message for delta/text_end
/// de-duplication (cleared whenever a new assistant message starts).
const MAX_TRACKED_CONTENT_INDICES: usize = 1_024;

#[derive(Default)]
struct PiStreamParser {
    forbid_tools: bool,
    saw_json: bool,
    assistant_message_ends: usize,
    assistant_text_delta_indices: HashSet<u64>,
    assistant_text_delta_order: VecDeque<u64>,
    assistant_emitted_text: bool,
    any_text_emitted: bool,
    fatal: Option<PiStreamError>,
    retry_final_error: Option<String>,
    unparsed: Vec<String>,
    unparsed_chars: usize,
}

impl PiStreamParser {
    fn proposal() -> Self {
        Self {
            forbid_tools: true,
            ..Self::default()
        }
    }

    fn block_tool(&mut self, name: &str) {
        let name = if name.trim().is_empty() {
            "tool".to_string()
        } else {
            name.trim().to_string()
        };
        if !matches!(self.fatal, Some(PiStreamError::ToolBlocked(_))) {
            self.fatal = Some(PiStreamError::ToolBlocked(name));
        }
    }

    fn proposal_tool_violation(&self) -> Option<&str> {
        match &self.fatal {
            Some(PiStreamError::ToolBlocked(name)) => Some(name.as_str()),
            _ => None,
        }
    }

    fn terminal_failure(&self) -> Option<PiStreamError> {
        if let Some(fatal) = &self.fatal {
            return Some(fatal.clone());
        }
        self.retry_final_error.clone().map(PiStreamError::Provider)
    }

    fn record_unparsed(&mut self, line: &str) {
        if self.unparsed.len() >= 8 || self.unparsed_chars >= 1200 {
            return;
        }
        let cleaned = truncate_chars(&collapse_whitespace(line), 300);
        if cleaned.is_empty() {
            return;
        }
        self.unparsed_chars += cleaned.chars().count();
        self.unparsed.push(cleaned);
    }

    fn unparsed_snippet(&self) -> String {
        self.unparsed.join(" | ")
    }

    fn remember_delta_index(&mut self, index: u64) {
        if !self.assistant_text_delta_indices.insert(index) {
            return;
        }
        self.assistant_text_delta_order.push_back(index);
        if self.assistant_text_delta_order.len() > MAX_TRACKED_CONTENT_INDICES
            && let Some(oldest) = self.assistant_text_delta_order.pop_front()
        {
            self.assistant_text_delta_indices.remove(&oldest);
        }
    }

    fn begin_assistant_message(&mut self) {
        self.assistant_text_delta_indices.clear();
        self.assistant_text_delta_order.clear();
        self.assistant_emitted_text = false;
        // A new assistant message (including one after an automatic retry) supersedes
        // the previous message's failure.
        self.fatal = None;
    }

    fn on_line(&mut self, raw_line: &str, emit: &mut dyn FnMut(Event)) {
        if self.forbid_tools && matches!(self.fatal, Some(PiStreamError::ToolBlocked(_))) {
            return;
        }
        let line = raw_line.trim();
        if line.is_empty() {
            return;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => {
                self.record_unparsed(line);
                return;
            }
        };
        let Some(object) = value.as_object() else {
            self.record_unparsed(line);
            return;
        };
        self.saw_json = true;

        let event_type = object.get("type").and_then(Value::as_str).unwrap_or("");
        if self.forbid_tools
            && (event_type.starts_with("tool_")
                || matches!(
                    event_type,
                    "tool" | "tool_call" | "tool_use" | "tool_start" | "tool_end"
                ))
        {
            let name = object
                .get("toolName")
                .or_else(|| object.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            self.block_tool(name);
            return;
        }

        match event_type {
            "message_start" => {
                if let Some(message) = object.get("message").and_then(Value::as_object)
                    && message.get("role").and_then(Value::as_str) == Some("assistant")
                {
                    self.begin_assistant_message();
                }
            }
            "message_update" => {
                let Some(event) = object
                    .get("assistantMessageEvent")
                    .and_then(Value::as_object)
                else {
                    return;
                };
                let update_type = event.get("type").and_then(Value::as_str).unwrap_or("");
                if self.forbid_tools
                    && (update_type.starts_with("toolcall") || update_type.starts_with("tool_call"))
                {
                    self.block_tool("tool call");
                    return;
                }
                match update_type {
                    "text_delta" => {
                        if let Some(delta) = event.get("delta").and_then(Value::as_str)
                            && !delta.is_empty()
                        {
                            if let Some(index) = event.get("contentIndex").and_then(Value::as_u64) {
                                self.remember_delta_index(index);
                            }
                            self.assistant_emitted_text = true;
                            self.any_text_emitted = true;
                            emit(Event::Text(delta.to_string()));
                        }
                    }
                    "text_end" => {
                        if let Some(content) = event.get("content").and_then(Value::as_str)
                            && !content.is_empty()
                        {
                            let index = event.get("contentIndex").and_then(Value::as_u64);
                            let already_streamed = index
                                .map(|i| self.assistant_text_delta_indices.contains(&i))
                                .unwrap_or(false);
                            if !already_streamed {
                                if let Some(i) = index {
                                    self.remember_delta_index(i);
                                } else {
                                    self.remember_delta_index(u64::MAX);
                                }
                                if index.is_some() || !self.assistant_emitted_text {
                                    self.assistant_emitted_text = true;
                                    self.any_text_emitted = true;
                                    emit(Event::Text(content.to_string()));
                                }
                            }
                        }
                    }
                    "error" => {
                        let reason = event
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("error");
                        let text = event
                            .get("error")
                            .and_then(assistant_error_text_from_value)
                            .unwrap_or_else(|| "Model request failed without details.".to_string());
                        self.fatal = Some(if reason == "aborted" {
                            PiStreamError::Aborted(text)
                        } else {
                            PiStreamError::Provider(text)
                        });
                    }
                    _ => {}
                }
            }
            "message_end" => {
                if let Some(message) = object.get("message").and_then(Value::as_object)
                    && message.get("role").and_then(Value::as_str) == Some("assistant")
                {
                    self.handle_assistant_end(message, emit);
                }
            }
            "tool_execution_start" => {
                let name = object
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                emit(Event::Tool(format_tool_activity(name, object.get("args"))));
            }
            "tool_execution_end" => {
                if object.get("isError").and_then(Value::as_bool) == Some(true) {
                    let name = object
                        .get("toolName")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let snippet = extract_tool_error_snippet(object.get("result"));
                    let message = if snippet.is_empty() {
                        format!("Tool {name} failed")
                    } else {
                        format!("Tool {name} failed: {snippet}")
                    };
                    emit(Event::Status(message));
                }
            }
            "auto_retry_start" => {
                let attempt = object.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                let max_attempts = object
                    .get("maxAttempts")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let error_text = object
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut message = if max_attempts > 0 {
                    format!("Model request failed; retrying (attempt {attempt}/{max_attempts})")
                } else {
                    format!("Model request failed; retrying (attempt {attempt})")
                };
                if !error_text.trim().is_empty() {
                    message.push_str(&format!(
                        ": {}",
                        truncate_chars(&collapse_whitespace(error_text), 160)
                    ));
                }
                emit(Event::Status(message));
            }
            "auto_retry_end" => {
                let success = object
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if success {
                    self.retry_final_error = None;
                } else {
                    let final_error = object
                        .get("finalError")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string)
                        .or_else(|| match &self.fatal {
                            Some(PiStreamError::Provider(text))
                            | Some(PiStreamError::Aborted(text)) => Some(text.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| {
                            "Model request failed after automatic retries.".to_string()
                        });
                    self.retry_final_error = Some(final_error);
                }
            }
            "agent_end" => {
                // Fallback only when Pi produced no assistant message_end at all
                // (for example a non-streaming or older event sequence).
                if self.assistant_message_ends == 0
                    && !self.any_text_emitted
                    && let Some(text) = last_successful_assistant_text(
                        object.get("messages").and_then(Value::as_array),
                    )
                    && !text.is_empty()
                {
                    emit(Event::Text(text));
                    self.any_text_emitted = true;
                    self.assistant_emitted_text = true;
                    self.assistant_message_ends += 1;
                }
            }
            "agent_settled" => {
                if object.get("aborted").and_then(Value::as_bool) == Some(true)
                    && self.fatal.is_none()
                {
                    self.fatal = Some(PiStreamError::Aborted("Pi run was aborted.".to_string()));
                }
            }
            "compaction_start" => {
                emit(Event::Status(
                    "Compacting conversation context...".to_string(),
                ));
            }
            "compaction_end" => {
                if let Some(error) = object
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    emit(Event::Status(format!(
                        "Context compaction failed: {}",
                        truncate_chars(&collapse_whitespace(error), 160)
                    )));
                }
            }
            _ => {}
        }
    }

    fn handle_assistant_end(&mut self, message: &Map<String, Value>, emit: &mut dyn FnMut(Event)) {
        self.assistant_message_ends += 1;
        if self.forbid_tools && assistant_message_attempts_tool(message) {
            self.block_tool("tool call");
            return;
        }
        let stop_reason = message
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("stop");
        let error_text = message
            .get("errorMessage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        match stop_reason {
            "error" => {
                self.fatal = Some(PiStreamError::Provider(error_text.unwrap_or_else(|| {
                    "The model provider returned an error without details.".to_string()
                })));
                return;
            }
            "aborted" => {
                self.fatal = Some(PiStreamError::Aborted(
                    error_text.unwrap_or_else(|| "Pi run was aborted.".to_string()),
                ));
                return;
            }
            "length" => {
                if !self.assistant_emitted_text
                    && let Some(text) = assistant_text_blocks(message)
                    && !text.is_empty()
                {
                    emit(Event::Text(text));
                    self.any_text_emitted = true;
                    self.assistant_emitted_text = true;
                }
                self.fatal = Some(PiStreamError::Length(error_text.unwrap_or_default()));
                return;
            }
            _ => {
                self.fatal = None;
            }
        }
        if !self.assistant_emitted_text {
            if let Some(text) = assistant_text_blocks(message)
                && !text.is_empty()
            {
                emit(Event::Text(text));
                self.any_text_emitted = true;
            }
            self.assistant_emitted_text = true;
        }
    }

    fn finish(self) -> Result<(), PiStreamError> {
        if let Some(failure) = self.terminal_failure() {
            return Err(failure);
        }
        if !self.saw_json {
            if !self.unparsed.is_empty() {
                return Err(PiStreamError::UnexpectedOutput(self.unparsed_snippet()));
            }
            return Err(PiStreamError::NoResponse(
                "Pi exited successfully but printed no output.".to_string(),
            ));
        }
        if self.assistant_message_ends == 0 {
            let detail = if self.unparsed.is_empty() {
                "Pi finished without an assistant message.".to_string()
            } else {
                format!(
                    "Pi finished without an assistant message. Unexpected output: {}",
                    self.unparsed_snippet()
                )
            };
            return Err(PiStreamError::NoResponse(detail));
        }
        Ok(())
    }
}

fn assistant_message_attempts_tool(message: &Map<String, Value>) -> bool {
    // A tool-use stop reason is itself a tool attempt even when the message has
    // no toolCall content block or only text (for example after a provider
    // returned tool calls while tools were structurally disabled).
    if message
        .get("stopReason")
        .and_then(Value::as_str)
        .is_some_and(assistant_stop_reason_attempts_tool)
    {
        return true;
    }
    if message
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty())
    {
        return true;
    }
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        matches!(
                            kind.to_ascii_lowercase().as_str(),
                            "toolcall" | "tool_call" | "tool_use" | "function_call"
                        )
                    })
            })
        })
}

fn assistant_stop_reason_attempts_tool(reason: &str) -> bool {
    let normalized: String = reason
        .chars()
        .filter(|ch| !matches!(ch, '_' | '-' | ' ') && !ch.is_control())
        .flat_map(char::to_lowercase)
        .collect();
    matches!(
        normalized.as_str(),
        "tooluse" | "toolcall" | "toolcalls" | "tool" | "functioncall" | "functioncalls"
    )
}

fn assistant_error_text_from_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Object(object) => object
            .get("errorMessage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .or_else(|| {
                object
                    .get("error")
                    .and_then(assistant_error_text_from_value)
            })
            .or_else(|| {
                object
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
            }),
        _ => None,
    }
}

fn assistant_text_blocks(message: &Map<String, Value>) -> Option<String> {
    match message.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = item.get("text").and_then(Value::as_str)
                {
                    out.push_str(text);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn last_successful_assistant_text(messages: Option<&Vec<Value>>) -> Option<String> {
    let messages = messages?;
    for item in messages.iter().rev() {
        let Some(object) = item.as_object() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let stop_reason = object
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("stop");
        if matches!(stop_reason, "error" | "aborted" | "pending") {
            continue;
        }
        if let Some(text) = assistant_text_blocks(object)
            && !text.is_empty()
        {
            return Some(text);
        }
    }
    None
}

fn extract_tool_error_snippet(result: Option<&Value>) -> String {
    let Some(value) = result else {
        return String::new();
    };
    let raw = match value {
        Value::String(text) => text.clone(),
        Value::Object(object) => {
            let joined = object
                .get("content")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            if item.get("type").and_then(Value::as_str) == Some("text") {
                                item.get("text").and_then(Value::as_str)
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            if !joined.trim().is_empty() {
                joined
            } else {
                object
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            }
        }
        _ => String::new(),
    };
    truncate_chars(&collapse_whitespace(&raw), 200)
}

fn format_tool_activity(name: &str, args: Option<&Value>) -> String {
    let Some(object) = args.and_then(Value::as_object) else {
        return if name.trim().is_empty() {
            "tool".to_string()
        } else {
            name.trim().to_string()
        };
    };
    let clean_name = if name.trim().is_empty() {
        "tool"
    } else {
        name.trim()
    };
    let text_arg = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let activity = match clean_name {
        "bash" | "shell" | "powershell" => text_arg("command").map(|command| {
            format!(
                "{clean_name}: {}",
                truncate_chars(&collapse_whitespace(command), 240)
            )
        }),
        "read" | "write" | "edit" => {
            text_arg("path")
                .or_else(|| text_arg("file_path"))
                .map(|path| {
                    format!(
                        "{clean_name}: {}",
                        truncate_chars(&collapse_whitespace(path), 200)
                    )
                })
        }
        "grep" => text_arg("pattern").map(|pattern| {
            let pattern = truncate_chars(&collapse_whitespace(pattern), 80);
            match text_arg("path") {
                Some(path) => format!("grep: {pattern} in {}", truncate_chars(path, 120)),
                None => format!("grep: {pattern}"),
            }
        }),
        "find" => text_arg("pattern").map(|pattern| {
            let pattern = truncate_chars(&collapse_whitespace(pattern), 80);
            match text_arg("path") {
                Some(path) => format!("find: {pattern} in {}", truncate_chars(path, 120)),
                None => format!("find: {pattern}"),
            }
        }),
        "ls" => Some(format!(
            "ls: {}",
            text_arg("path")
                .map(|path| truncate_chars(path, 160))
                .unwrap_or_else(|| ".".to_string())
        )),
        _ => None,
    };
    activity.unwrap_or_else(|| {
        let compact = serde_json::to_string(&Value::Object(object.clone())).unwrap_or_default();
        if compact.is_empty() || compact == "{}" {
            clean_name.to_string()
        } else {
            format!(
                "{clean_name}: {}",
                truncate_chars(&collapse_whitespace(&compact), 200)
            )
        }
    })
}

// ---------------------------------------------------------------------------
// Error formatting helpers
// ---------------------------------------------------------------------------

fn format_pi_failure(model: &str, failure: PiStreamError, had_images: bool) -> String {
    match failure {
        PiStreamError::Provider(text) => classify_pi_error(model, &text, had_images),
        PiStreamError::Aborted(text) => {
            format!("Pi run for model '{model}' was aborted: {text}")
        }
        PiStreamError::Length(detail) => {
            let mut message = format!(
                "Model '{model}' stopped at its output token limit, so the response is incomplete."
            );
            if !detail.is_empty() {
                message.push_str(&format!(
                    " Pi reported: {}",
                    truncate_chars(&collapse_whitespace(&detail), 300)
                ));
            }
            message.push_str(
                "\n\nIncrease the model's max output tokens or ask for a shorter answer.",
            );
            message
        }
        PiStreamError::NoResponse(detail) => format!(
            "Pi exited without returning a usable assistant response for model '{model}'. {detail}\n\nCheck the model and credentials with `pi --list-models` and `pi`, or run the prompt in Pi directly to diagnose."
        ),
        PiStreamError::UnexpectedOutput(snippet) => format!(
            "Pi produced unexpected non-JSON output for model '{model}': {snippet}\n\nRun `pi --version` to confirm your Pi installation supports `--mode json --print --no-session` (Aero is tested with Pi 1.10), and make sure no wrapper prints to stdout."
        ),
        PiStreamError::ToolBlocked(name) => format!(
            "Proposal request was stopped because Pi reported an attempted tool execution ({name}) for model '{model}'. Proposal requests are structurally tool-free; the attempted tool was rejected and the run did not complete."
        ),
    }
}

fn classify_pi_error(model: &str, error_text: &str, had_images: bool) -> String {
    let detail = error_text.trim();
    let detail = if detail.is_empty() {
        "No error details were provided."
    } else {
        detail
    };
    let lower = detail.to_ascii_lowercase();
    let has_any = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));

    if had_images
        && has_any(&[
            "image",
            "vision",
            "multimodal",
            "image_url",
            "unsupported content",
            "content type",
        ])
    {
        return format!(
            "Model '{model}' could not accept the attached image(s): {detail}\n\nUse a vision-capable model, or remove the image attachments. If the endpoint supports images, make sure it accepts OpenAI-compatible image_url content."
        );
    }
    if has_any(&[
        "unknown option",
        "unknown argument",
        "unexpected argument",
        "unknown flag",
    ]) {
        return format!(
            "Pi rejected the command-line flags Aero uses: {detail}\n\nUpdate Pi to a version that supports `--mode json`, `--print`, `--no-session`, `--tools`, `--no-tools`, `--no-context-files`, `--system-prompt`, `--append-system-prompt`, `--no-extensions`, `--no-mcp`, `--exclude-tools` and `--offline` (tested with Pi 1.10)."
        );
    }
    if has_any(&[
        "401",
        "403",
        "unauthorized",
        "invalid api key",
        "incorrect api key",
        "no api key",
        "api key",
        "authentication",
        "not logged in",
        "forbidden",
        "permission denied",
        "credentials",
    ]) {
        return format!(
            "Authentication failed for model '{model}' in Pi: {detail}\n\nCheck Pi's credentials for this provider (`pi auth check`, or run `pi` and use `/login`), or set the API key environment variable the provider expects. For Local models, check the key environment variable."
        );
    }
    if has_any(&[
        "429",
        "rate limit",
        "too many requests",
        "quota",
        "overloaded",
        "temporarily unavailable",
        "503",
        "502",
    ]) {
        return format!(
            "The provider for model '{model}' is unavailable or rate-limiting requests: {detail}\n\nWait and retry, or check the provider's quota and status."
        );
    }
    if has_any(&[
        "econnrefused",
        "connection refused",
        "fetch failed",
        "connection error",
        "connect error",
        "timed out",
        "timeout",
        "enotfound",
        "dns",
        "network error",
        "socket",
    ]) {
        return format!(
            "Could not reach the model server for '{model}': {detail}\n\nCheck that the server is running and that its base URL is correct (for Local models it must end in /v1)."
        );
    }
    if has_any(&[
        "context_length",
        "context window",
        "maximum context",
        "token limit",
        "too many tokens",
        "too long",
    ]) {
        return format!(
            "The request for model '{model}' exceeded the model's context window: {detail}\n\nShorten the prompt or attachments, start a new run, or use a model with a larger context window."
        );
    }
    if has_any(&["not found", "does not exist", "unknown model", "404"]) {
        return format!(
            "Model or endpoint for '{model}' was not found: {detail}\n\nCheck the model ID and, for Local models, that the base URL ends in /v1 and the model is loaded."
        );
    }
    format!("Pi reported an error for model '{model}': {detail}")
}

// ---------------------------------------------------------------------------
// Small text helpers
// ---------------------------------------------------------------------------

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn redact_secret(text: &str, secret: Option<&str>) -> String {
    let replaced = match secret {
        Some(secret) if !secret.is_empty() => text.replace(secret, "[redacted]"),
        _ => text.to_string(),
    };
    // Apply the shared diagnostic sanitizer so local HTTP error snippets also
    // scrub recognizable query params, credential JSON/header fields, scheme
    // tokens and URL passwords, not only the configured bearer value.
    super::sanitize_text(&replaced, &[])
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests;
