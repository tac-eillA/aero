//! Model and provider picker for aero.
//!
//! [`Picker`] is a self-contained GPUI entity that can be dropped into any
//! container. It discovers models on GPUI's background executor (never on the
//! UI thread), keeps only the newest in-flight request, and emits exactly one
//! of two outcomes:
//!
//! * [`PickerEvent::Selected`] — the chosen model plus the validated local
//!   endpoint settings. The parent is responsible for closing the picker.
//! * [`PickerEvent::Close`] — Close or Cancel was pressed.
//!
//! Discovery is read-only: opening this panel never starts a chat turn or any
//! other inference.

use gpui::{
    AnyElement, App, AppContext as _, BoxShadow, ClickEvent, Context, Div, ElementId, Entity,
    EventEmitter, Focusable as _, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, point,
    prelude::FluentBuilder as _, px, rgb,
};
use gpui_component::{
    ActiveTheme as _, h_flex,
    input::{Escape as InputEscape, Input, InputEvent, InputState},
    scroll::{Scrollbar, ScrollbarShow},
    v_flex,
};

use aero::design as d;

use crate::agent::{self, LocalConfig, Model, Source};
use crate::icons::{UiIcon, icon};
use crate::skin::{self, Tone};

/// Mirrors `agent::validate_model`'s byte limit so the picker rejects the same
/// overlong custom IDs before Apply.
const MAX_MODEL_ID_BYTES: usize = 512;

/// Result of picking a model or closing the panel.
pub enum PickerEvent {
    /// Apply the chosen model and the validated local endpoint configuration.
    Selected(Model, LocalConfig),
    /// Close or Cancel was pressed.
    Close,
}

/// State of the asynchronous discovery request for the active source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing in flight: configuration is invalid, or settings changed and a
    /// Refresh is needed.
    Idle,
    /// A background discovery request is running for the active source.
    Loading,
    /// The latest request succeeded (the list may still be empty).
    Ready,
    /// The latest request failed; `error` holds the details.
    Failed,
}

/// The effective model that Apply would emit.
struct Target {
    model: Model,
    is_custom: bool,
}

/// Read-only per-source copy shown on the source cards, routing notes, and
/// contextual empty / failure states.
#[derive(Clone, Copy)]
struct SourceInfo {
    source: Source,
    kicker: &'static str,
    title: &'static str,
    route: &'static str,
    guidance: &'static str,
    empty: &'static str,
    failure: &'static str,
}

const SOURCE_COUNT: usize = 4;

/// Display order in the source rail: Local endpoint, configured Pi registry,
/// OpenCode, then ChatGPT through Codex.
const SOURCES: [SourceInfo; SOURCE_COUNT] = [
    SourceInfo {
        source: Source::Local,
        kicker: "LOCAL ENDPOINT",
        title: "Local via Pi",
        route: "OpenAI-compatible · /v1",
        guidance: "A separate OpenAI-compatible server routed through Pi. Point it at a base URL that includes /v1, for example Ollama, LM Studio, or llama.cpp. Its base URL and optional key-env name live in the Local endpoint panel.",
        empty: "The endpoint answered, but listed no models. Check that the server has models loaded, then press Refresh, or enter a custom model ID below.",
        failure: "Could not discover models from this endpoint. Check that the server is running and that the base URL includes /v1 when your server expects it, then press Refresh, or enter a custom model ID below.",
    },
    SourceInfo {
        source: Source::Pi,
        kicker: "PI REGISTRY",
        title: "Configured Pi models",
        route: "includes local Loom models",
        guidance: "Lists the models already configured in Pi, including your hosted Loom local models and any other Pi providers. Nothing needs to be added or re-entered here: pick a model and apply. This is separate from the local OpenAI-compatible endpoint.",
        empty: "Pi reported no configured models. Check your Pi configuration, then press Refresh, or enter a custom model ID below.",
        failure: "Pi could not list its configured models. Confirm Pi is installed and its configuration is valid, then press Refresh, or enter a custom model ID below.",
    },
    SourceInfo {
        source: Source::OpenCode,
        kicker: "OPENCODE",
        title: "OpenCode",
        route: "local CLI session",
        guidance: "Shows the models exposed by your local OpenCode setup. If the list is empty or unavailable, make sure OpenCode is installed, signed in, and has a provider configured, then press Refresh.",
        empty: "OpenCode returned no models. Check your OpenCode provider and login setup, then press Refresh, or enter a custom model ID below.",
        failure: "OpenCode could not list models. Check that it is installed and signed in, then press Refresh, or enter a custom model ID below.",
    },
    SourceInfo {
        source: Source::OpenAI,
        kicker: "CODEX / CHATGPT",
        title: "ChatGPT via Codex",
        route: "Codex default + catalog",
        guidance: "Reads the models available through your Codex sign-in. Codex discovery includes a default choice that lets Codex pick the account default; the remaining entries come from its model catalog. No chat request is sent from this picker.",
        empty: "Codex returned no models. Check your Codex setup and run codex login if needed, then press Refresh, or enter a custom model ID below.",
        failure: "Codex could not provide its model list. Check that the Codex CLI is installed and signed in with codex login, then press Refresh, or enter a custom model ID below.",
    },
];

fn source_index(source: Source) -> usize {
    match source {
        Source::Local => 0,
        Source::Pi => 1,
        Source::OpenCode => 2,
        Source::OpenAI => 3,
    }
}

fn info_for(source: Source) -> &'static SourceInfo {
    &SOURCES[source_index(source)]
}

// ---------------------------------------------------------------------------
// Pure validation / formatting helpers
// ---------------------------------------------------------------------------

fn solid(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

fn tint(hex: u32, alpha: f32) -> Hsla {
    solid(hex).opacity(alpha)
}

fn same_model(a: &Model, b: &Model) -> bool {
    a.source == b.source && a.id == b.id
}

/// The current model is only a valid target when it belongs to the active
/// source and names a concrete model. First-launch Pi placeholders have an
/// empty id and are never auto-selected.
fn selectable_current_for(current: &Model, source: Source) -> Option<Model> {
    (current.source == source && !current.id.trim().is_empty()).then(|| current.clone())
}

/// Reconcile a list selection against a fresh discovery result:
/// * present in the new list -> use the discovered row (fresh label),
/// * equal to the still-active current model -> keep it even if unlisted,
/// * otherwise -> clear it so a stale model can never be applied.
fn reconcile_selection(
    selected: Option<Model>,
    current: &Model,
    models: &[Model],
) -> Option<Model> {
    let selected = selected?;
    if let Some(found) = models
        .iter()
        .find(|model| same_model(model, &selected))
        .cloned()
    {
        return Some(found);
    }
    if same_model(&selected, current) {
        return Some(current.clone());
    }
    None
}

fn model_label(model: &Model) -> &str {
    let label = model.label.trim();
    if !label.is_empty() {
        &model.label
    } else if !model.id.trim().is_empty() {
        &model.id
    } else {
        // A first-launch Pi selection with an empty id means "Pi's own default".
        match model.source {
            Source::Local => "Local endpoint default",
            Source::Pi => "Pi default",
            Source::OpenCode => "OpenCode default",
            Source::OpenAI => "ChatGPT default",
        }
    }
}

/// Validation state of the two Local endpoint fields, recomputed from the
/// live input values on every render and before every discovery / apply.
struct LocalCheck {
    base_url: Result<String, &'static str>,
    key_env: Result<String, &'static str>,
}

/// Per-frame picker data that drives the right-hand display, endpoint and
/// browser sections.
struct RightPane<'a> {
    check: &'a LocalCheck,
    target: Option<&'a Target>,
    filtered: &'a [&'a Model],
    query: &'a str,
}

/// Right-pane layout decisions derived from the current viewport width.
#[derive(Clone, Copy)]
struct PaneLayout {
    compact: bool,
    stack_endpoint: bool,
}

impl LocalCheck {
    fn with_stored(base_raw: &str, key_raw: &str, stored_key_env: &str) -> Self {
        Self::with_lookup(base_raw, key_raw, stored_key_env, |name| {
            std::env::var_os(name)
        })
    }

    fn with_lookup<F>(base_raw: &str, key_raw: &str, stored_key_env: &str, lookup: F) -> Self
    where
        F: Fn(&str) -> Option<std::ffi::OsString>,
    {
        Self {
            base_url: validate_base_url(base_raw),
            key_env: validate_key_env_with(key_raw, stored_key_env, lookup),
        }
    }

    fn is_valid(&self) -> bool {
        self.base_url.is_ok() && self.key_env.is_ok()
    }

    fn config(&self) -> Option<LocalConfig> {
        match (&self.base_url, &self.key_env) {
            (Ok(base_url), Ok(key_env)) => Some(LocalConfig {
                base_url: base_url.clone(),
                key_env: key_env.clone(),
            }),
            _ => None,
        }
    }
}

/// Keep the most recent valid Local endpoint settings, ignoring any invalid
/// mid-edit input so a non-Local Apply can never emit or persist it.
fn preserve_valid_local(last_valid: &mut LocalConfig, check: &LocalCheck) {
    if let Some(valid) = check.config() {
        *last_valid = valid;
    }
}

/// Local models need the live, valid endpoint fields. Other sources are
/// independent of those fields and emit the last valid settings unchanged.
fn local_config_for_apply(
    source: Source,
    check: &LocalCheck,
    last_valid: &LocalConfig,
) -> Option<LocalConfig> {
    if source == Source::Local {
        check.config()
    } else {
        Some(check.config().unwrap_or_else(|| last_valid.clone()))
    }
}

/// Apply is gated by the Local endpoint fields only when a Local model is the
/// active source.
fn apply_is_enabled(source: Source, local_valid: bool, target_ready: bool) -> bool {
    target_ready && (source != Source::Local || local_valid)
}

/// Validation state of the custom model ID field for the active source.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CustomIdState {
    Empty,
    Valid(String),
    Invalid(&'static str),
}

/// Validate a custom model ID against the same common rules as
/// `agent::validate_model` plus the model reference shape each backend actually
/// accepts. Blank input means "no custom override", not an error.
fn custom_id_state(source: Source, raw: &str) -> CustomIdState {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return CustomIdState::Empty;
    }
    if trimmed.len() > MAX_MODEL_ID_BYTES {
        return CustomIdState::Invalid("Model ID is too long (maximum 512 bytes).");
    }
    if trimmed.starts_with('-') {
        return CustomIdState::Invalid("Model ID must not start with '-'.");
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return CustomIdState::Invalid(
            "Model ID must not contain whitespace or control characters.",
        );
    }
    match source {
        Source::Pi => {
            // Pi uses `default` for its configured default and otherwise
            // preserves provider/model verbatim, with only the first `/`
            // splitting provider from model (model IDs may contain `/`).
            if trimmed == "default" {
                return CustomIdState::Valid(trimmed.to_string());
            }
            match trimmed.split_once('/') {
                Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
                    CustomIdState::Valid(trimmed.to_string())
                }
                _ => CustomIdState::Invalid(
                    "Pi IDs need provider/model (for example loom/qwen), or 'default'.",
                ),
            }
        }
        Source::OpenCode => {
            if valid_opencode_custom_id(trimmed) {
                CustomIdState::Valid(trimmed.to_string())
            } else {
                CustomIdState::Invalid(
                    "OpenCode IDs need provider/model with an optional #variant.",
                )
            }
        }
        Source::Local | Source::OpenAI => CustomIdState::Valid(trimmed.to_string()),
    }
}

/// Match the OpenCode adapter's `provider/model[#variant]` reference shape.
fn valid_opencode_custom_id(id: &str) -> bool {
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

/// Validate an OpenAI-compatible base URL and return its trimmed, normalized
/// form (lowercase scheme).
///
/// Accepts `http://` and `https://` URLs with a host, optional port, and an
/// optional base path (usually `/v1`). Rejects embedded credentials, queries,
/// fragments, control characters, bad ports, malformed hosts, and endpoint
/// suffixes such as `/models` or `/chat/completions`, so a token or accidental
/// garbage cannot be saved as the endpoint.
fn validate_base_url(input: &str) -> Result<String, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Base URL is required.");
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("Remove spaces and control characters from the URL.");
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("Start with http:// or https://, e.g. http://localhost:11434/v1.");
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err("Start with http:// or https://, e.g. http://localhost:11434/v1.");
    }
    if rest.is_empty() {
        return Err("Add a host, e.g. http://localhost:11434/v1.");
    }
    if rest.contains('?') || rest.contains('#') {
        return Err("Remove query or fragment; use only the base path (e.g. /v1).");
    }
    if rest.contains('\\') {
        return Err("Use forward slashes in the URL, not backslashes.");
    }

    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    if authority.is_empty() {
        return Err("Add a host, e.g. http://localhost:11434/v1.");
    }
    if authority.contains('@') {
        return Err("Remove credentials from the URL; use KEY ENV for the name.");
    }
    if let Some(path) = path {
        if path.starts_with('/') || path.contains("//") {
            return Err("Remove repeated slashes from the URL path.");
        }
        let tail = path.trim_end_matches('/').to_ascii_lowercase();
        if tail == "models"
            || tail.ends_with("/models")
            || tail == "completions"
            || tail.ends_with("/completions")
            || tail.ends_with("/chat/completions")
        {
            return Err(
                "Use the API base (usually ending in /v1), not /models or /chat/completions.",
            );
        }
    }

    validate_authority(authority)?;
    // Normalize the (case-insensitive) scheme so the emitted config always
    // starts with lowercase `http://` or `https://`, matching the store.
    Ok(format!("{}://{}", scheme.to_ascii_lowercase(), rest))
}

fn validate_authority(authority: &str) -> Result<(), &'static str> {
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((host, after_close)) = after_open.split_once(']') else {
            return Err("Close the IPv6 host with ], e.g. [::1].");
        };
        if host.is_empty() {
            return Err("Add a host, e.g. http://localhost:11434/v1.");
        }
        if !host
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() || ch == ':' || ch == '.')
        {
            return Err("Use a valid IPv6 host in brackets, e.g. [::1].");
        }
        if after_close.is_empty() {
            (host, None)
        } else if let Some(port) = after_close.strip_prefix(':') {
            (host, Some(port))
        } else {
            return Err("Put the port right after the bracketed host, e.g. [::1]:11434.");
        }
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err("Check the host brackets in the URL, e.g. [::1].");
        }
        match authority.rsplit_once(':') {
            Some((host, port)) => {
                if host.contains(':') {
                    return Err("Put IPv6 hosts in brackets, e.g. http://[::1]:11434/v1.");
                }
                (host, Some(port))
            }
            None => (authority, None),
        }
    };

    if host.is_empty() {
        return Err("Add a host, e.g. http://localhost:11434/v1.");
    }
    if host.len() > 253 {
        return Err("That host name is too long for a URL.");
    }
    if !host
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | ':'))
    {
        return Err("Use a valid host name or IP address; don't include a path here.");
    }
    if !host.contains(':') {
        if host.starts_with('.')
            || host.contains("..")
            || host.starts_with('-')
            || host.ends_with('-')
        {
            return Err("Use a valid host name or IP address, e.g. localhost or 127.0.0.1.");
        }
        if host
            .split('.')
            .any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-'))
        {
            return Err("Use a valid host name or IP address, e.g. localhost or 127.0.0.1.");
        }
    }

    if let Some(port) = port {
        if port.is_empty() {
            return Err("Add a port number after ':' or remove the ':'.");
        }
        if !port.chars().all(|ch| ch.is_ascii_digit()) {
            return Err("Port must be a number from 1 to 65535.");
        }
        match port.parse::<u16>() {
            Ok(1..=65535) => {}
            _ => return Err("Port must be a number from 1 to 65535."),
        }
    }
    Ok(())
}

/// Validate the optional key environment variable field. Only a NAME is
/// accepted, never a pasted token or credential. Uses the shared validator so
/// secret-shaped legacy values (long hex tokens, common prefixed secrets,
/// token-like base64 strings) are rejected even through the stored-name
/// exemption and are never echoed back in errors.
fn validate_key_env_syntax(input: &str) -> Result<String, &'static str> {
    agent::validate_key_env_name(input)
}

/// A new key environment variable name must name an actually defined,
/// non-blank variable before the picker will apply or persist it. An unchanged
/// previously stored name is preserved even if the variable is absent from the
/// current process environment (for example after a later launch), but only
/// after the shared name/secret-shape validation has accepted it. The
/// variable's value is never read into the picker or persisted, and errors
/// never echo the submitted text.
fn validate_key_env_with<F>(
    input: &str,
    stored_key_env: &str,
    lookup: F,
) -> Result<String, &'static str>
where
    F: Fn(&str) -> Option<std::ffi::OsString>,
{
    let name = validate_key_env_syntax(input)?;
    if name.is_empty() {
        return Ok(name);
    }
    let stored = stored_key_env.trim();
    if !stored.is_empty() && name == stored {
        return Ok(name);
    }
    if lookup(&name).is_some_and(|value| !value.to_string_lossy().trim().is_empty()) {
        return Ok(name);
    }
    Err(
        "That environment variable is not defined or is empty. Export a non-empty value, or leave the field blank for a server without authentication.",
    )
}

/// Normalize discovery output for display: trim IDs, drop empty IDs, remove
/// duplicates by `(source, id)`, fill blank labels with the ID, and pin the
/// source to the one that was requested.
fn normalize_models(models: Vec<Model>, source: Source) -> Vec<Model> {
    let mut normalized: Vec<Model> = Vec::with_capacity(models.len());
    for mut model in models {
        let id = model.id.trim().to_string();
        if id.is_empty() {
            continue;
        }
        model.id = id;
        model.source = source;
        if model.label.trim().is_empty() {
            model.label = model.id.clone();
        }
        if normalized
            .iter()
            .any(|existing| same_model(existing, &model))
        {
            continue;
        }
        normalized.push(model);
    }
    normalized
}

/// Case-insensitive, multi-term (AND) filter over model labels and IDs.
fn matching_models<'a>(models: &'a [Model], query: &str) -> Vec<&'a Model> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.to_lowercase())
        .collect();
    if terms.is_empty() {
        return models.iter().collect();
    }
    models
        .iter()
        .filter(|model| {
            let label = model.label.to_lowercase();
            let id = model.id.to_lowercase();
            terms
                .iter()
                .all(|term| label.contains(term.as_str()) || id.contains(term.as_str()))
        })
        .collect()
}

fn compact_error(message: &str) -> String {
    let compact = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return "No further details were returned.".to_string();
    }
    truncate_chars(&compact, 220)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max_chars).collect();
    cut.push('…');
    cut
}

// ---------------------------------------------------------------------------
// Picker entity
// ---------------------------------------------------------------------------

/// Async model picker panel.
pub struct Picker {
    current: Model,
    source: Source,
    search_input: Entity<InputState>,
    custom_input: Entity<InputState>,
    base_url_input: Entity<InputState>,
    key_env_input: Entity<InputState>,
    /// The key env name loaded from settings. Unchanged input may preserve this
    /// legitimate stored name even when the variable is not set in this launch.
    stored_key_env: String,
    /// Last valid Local endpoint settings. Never overwritten by invalid input;
    /// used when applying a non-Local model while those fields are mid-edit.
    last_valid_local: LocalConfig,
    models: Vec<Model>,
    /// Last model explicitly chosen from the discovered list (or the current
    /// model when its source is active). Custom text, when non-empty, takes
    /// precedence over this selection.
    selected: Option<Model>,
    phase: Phase,
    error: Option<String>,
    /// Monotonic request token; completions from older tokens are ignored.
    request_id: u64,
    /// Keeps the newest foreground waiter alive; replacing it cancels the old
    /// waiter, and `request_id` guards against any result that still arrives.
    _task: Option<Task<()>>,
    /// Owns cancellation of the active discovery probe/CLI child tree.
    discovery_cancel: Option<agent::CancellationHandle>,
    list_scroll: ScrollHandle,
    source_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PickerEvent> for Picker {}

impl Picker {
    /// Construct the picker for the currently active `current` model and the
    /// saved local endpoint settings. Discovery for `current.source` starts
    /// immediately on the background executor; no inference is started.
    pub fn new(
        current: Model,
        local: LocalConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search models by name or ID…"));
        let custom_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Type a model ID to use directly…"));
        let base_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("http://localhost:11434/v1")
                .default_value(local.base_url.clone())
        });
        let key_env_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("e.g. OPENAI_API_KEY")
                .default_value(local.key_env.clone())
        });

        let source = current.source;
        // An empty id (first-launch Pi placeholder) is not a runnable model, so
        // it is never preselected as an applicable target.
        let selected = selectable_current_for(&current, source);
        let stored_key_env = local.key_env.trim().to_string();
        let last_valid_local =
            LocalCheck::with_stored(&local.base_url, &local.key_env, &stored_key_env)
                .config()
                .unwrap_or_else(|| LocalConfig {
                    base_url: validate_base_url(&local.base_url)
                        .unwrap_or_else(|_| crate::store::DEFAULT_BASE_URL.to_string()),
                    key_env: validate_key_env_syntax(&local.key_env).unwrap_or_default(),
                });

        let mut this = Self {
            current,
            source,
            search_input: search_input.clone(),
            custom_input: custom_input.clone(),
            base_url_input: base_url_input.clone(),
            key_env_input: key_env_input.clone(),
            stored_key_env,
            last_valid_local,
            models: Vec::new(),
            selected,
            phase: Phase::Idle,
            error: None,
            request_id: 0,
            _task: None,
            discovery_cancel: None,
            list_scroll: ScrollHandle::new(),
            source_scroll: ScrollHandle::new(),
            _subscriptions: Vec::new(),
        };

        let search_sub = cx.subscribe(&search_input, |this, _input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                this.reset_list_scroll();
                cx.notify();
            }
        });
        let custom_sub = cx.subscribe(&custom_input, |_this, _input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                cx.notify();
            }
        });
        let base_sub = cx.subscribe(&base_url_input, |this, _input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                this.local_config_edited(cx);
            }
        });
        let key_sub = cx.subscribe(&key_env_input, |this, _input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                this.local_config_edited(cx);
            }
        });
        this._subscriptions = vec![search_sub, custom_sub, base_sub, key_sub];

        // Give the search field focus so typing filters immediately.
        search_input.update(cx, |input, cx| input.focus(window, cx));

        this.refresh(cx);
        this
    }

    fn reset_list_scroll(&mut self) {
        self.list_scroll.set_offset(point(px(0.), px(0.)));
    }

    fn cancel_discovery(&mut self) {
        if let Some(cancel) = self.discovery_cancel.take() {
            cancel.cancel();
        }
    }

    fn local_check(&self, cx: &App) -> LocalCheck {
        let base = self.base_url_input.read(cx).value().to_string();
        let key = self.key_env_input.read(cx).value().to_string();
        LocalCheck::with_stored(&base, &key, &self.stored_key_env)
    }

    fn selectable_current(&self) -> Option<Model> {
        selectable_current_for(&self.current, self.source)
    }

    fn custom_state(&self, cx: &App) -> CustomIdState {
        let raw = self.custom_input.read(cx).value();
        custom_id_state(self.source, raw.as_ref())
    }

    fn effective_target(&self, cx: &App) -> Option<Target> {
        match self.custom_state(cx) {
            CustomIdState::Valid(custom) => Some(Target {
                model: Model {
                    source: self.source,
                    id: custom.clone(),
                    label: custom,
                },
                is_custom: true,
            }),
            CustomIdState::Invalid(_) => None,
            CustomIdState::Empty => self
                .selected
                .as_ref()
                .filter(|model| model.source == self.source)
                .map(|model| Target {
                    model: model.clone(),
                    is_custom: false,
                }),
        }
    }

    /// Choose a new source: invalidate in-flight work, clear source-specific
    /// input and selection, then discover the new source in the background.
    fn choose_source(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        if source == self.source {
            return;
        }
        self.source = source;
        self.cancel_discovery();
        self.request_id = self.request_id.wrapping_add(1);
        self._task = None;
        self.models.clear();
        self.error = None;
        self.phase = Phase::Idle;
        self.selected = self.selectable_current();
        clear_input(&self.search_input, window, cx);
        clear_input(&self.custom_input, window, cx);
        self.reset_list_scroll();
        self.refresh(cx);
    }

    /// Select a discovered model. Choosing from the list always clears any
    /// custom override so the clicked row becomes the effective target.
    fn pick_model(&mut self, model: Model, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(model);
        clear_input(&self.custom_input, window, cx);
        cx.notify();
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        self.reset_list_scroll();
        cx.notify();
    }

    /// Editing endpoint settings invalidates Local results and any in-flight
    /// Local discovery. Other sources do not depend on these fields, but the
    /// edit still re-renders validation and Apply gating.
    fn local_config_edited(&mut self, cx: &mut Context<Self>) {
        let check = self.local_check(cx);
        preserve_valid_local(&mut self.last_valid_local, &check);
        if self.source == Source::Local {
            self.cancel_discovery();
            self.request_id = self.request_id.wrapping_add(1);
            self._task = None;
            self.models.clear();
            self.error = None;
            self.phase = Phase::Idle;
            self.selected = self.selectable_current();
            self.reset_list_scroll();
        }
        cx.notify();
    }

    /// Start (or restart) discovery for the active source. The blocking
    /// cancellable discovery call runs on the background executor while the
    /// picker owns its cancellation handle.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.cancel_discovery();
        self.request_id = self.request_id.wrapping_add(1);
        self._task = None;
        let request_id = self.request_id;
        let source = self.source;

        let check = self.local_check(cx);
        let local = if source == Source::Local {
            let Some(local) = check.config() else {
                // Invalid endpoint settings: stay idle, keep the validation
                // messages visible, and never run Local discovery with bad input.
                self.phase = Phase::Idle;
                self.models.clear();
                self.error = None;
                self.selected = self.selectable_current();
                self.reset_list_scroll();
                cx.notify();
                return;
            };
            local
        } else {
            // Other sources do not depend on the Local endpoint fields. Pass the
            // validated settings when available, otherwise the last valid ones
            // (never the invalid mid-edit input); adapters ignore `local` for
            // Pi, OpenCode, and Codex discovery.
            check
                .config()
                .unwrap_or_else(|| self.last_valid_local.clone())
        };

        self.phase = Phase::Loading;
        self.error = None;

        let cancel = agent::CancellationHandle::new();
        self.discovery_cancel = Some(cancel.clone());
        let executor = cx.background_executor().clone();
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .spawn(async move { agent::discover_cancellable(source, &local, &cancel) })
                .await;
            let _ = this.update(cx, |picker, cx| {
                picker.finish_discovery(request_id, source, result, cx);
            });
        });
        self._task = Some(task);
        cx.notify();
    }

    fn finish_discovery(
        &mut self,
        request_id: u64,
        source: Source,
        result: anyhow::Result<Vec<Model>>,
        cx: &mut Context<Self>,
    ) {
        // Ignore anything that is not the newest request for the active source.
        if request_id != self.request_id || source != self.source {
            return;
        }
        if self
            .discovery_cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return;
        }
        self.discovery_cancel = None;
        // A Local request must also still match valid, unchanged endpoint
        // settings. Input edits already bump `request_id`; this is a second
        // guard in case a completion races with an edit notification.
        if source == Source::Local && self.local_check(cx).config().is_none() {
            self.phase = Phase::Idle;
            self.models.clear();
            self.error = None;
            self.selected = self.selectable_current();
            self.reset_list_scroll();
            cx.notify();
            return;
        }

        match result {
            Ok(models) => {
                self.models = normalize_models(models, source);

                // Reconcile the prior selection with the fresh list: update its
                // label from discovery when present, keep the current model even
                // if not listed, and drop anything that is now stale.
                self.selected =
                    reconcile_selection(self.selected.clone(), &self.current, &self.models);
                self.phase = Phase::Ready;
                self.error = None;
                self.reset_list_scroll();
            }
            Err(error) => {
                self.models.clear();
                self.selected = self.selectable_current();
                self.phase = Phase::Failed;
                self.error = Some(format!("{error:#}"));
                self.reset_list_scroll();
            }
        }
        cx.notify();
    }

    fn emit_close(&mut self, cx: &mut Context<Self>) {
        self.cancel_discovery();
        cx.emit(PickerEvent::Close);
    }

    /// Emit the effective model and validated local configuration. Re-checks
    /// everything at click time so an invalid custom ID or token-like endpoint
    /// value can never be emitted. Non-Local models stay applicable while the
    /// Local fields are invalid and carry the last valid endpoint settings.
    fn apply(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let check = self.local_check(cx);
        preserve_valid_local(&mut self.last_valid_local, &check);
        let Some(target) = self.effective_target(cx) else {
            return;
        };
        let Some(local) = local_config_for_apply(self.source, &check, &self.last_valid_local)
        else {
            return;
        };
        self.cancel_discovery();
        cx.emit(PickerEvent::Selected(target.model, local));
    }

    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    fn render_header(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = cx.theme().mono_font_family.clone();
        let gutter = if compact { 12. } else { 16. };
        let current_name = if self.current.id.trim().is_empty() {
            "No model selected".to_string()
        } else {
            model_label(&self.current).to_string()
        };
        let current_dot = if self.current.id.trim().is_empty() {
            d::TERTIARY
        } else {
            d::SUCCESS
        };

        h_flex()
            .flex_shrink_0()
            .h(px(48.))
            .px(px(gutter))
            .justify_between()
            .items_center()
            .gap(px(12.))
            .border_b_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(0.))
                    .child(overline(&mono, "AERO // MODELS", solid(d::TERTIARY)))
                    .child(
                        div()
                            .text_size(px(18.))
                            .line_height(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .truncate()
                            .child("Choose a model"),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .h(px(30.))
                            .min_w(px(0.))
                            .max_w(px(if compact { 220. } else { 340. }))
                            .px(px(10.))
                            .gap(px(7.))
                            .items_center()
                            .rounded(px(d::RADIUS_CONTROL))
                            .border_1()
                            .border_color(solid(d::LINE))
                            .bg(solid(d::PANEL))
                            .child(skin::led(current_dot))
                            .child(overline(&mono, "CURRENT", solid(d::TERTIARY)))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(solid(d::TEXT))
                                    .truncate()
                                    .child(current_name),
                            ),
                    )
                    .child(
                        action_button("picker-close", "Close", Tone::Secondary, true)
                            .h(px(30.))
                            .px(px(12.))
                            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                                this.emit_close(cx);
                            })),
                    ),
            )
    }

    fn render_source_rail(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = cx.theme().mono_font_family.clone();
        let active_index = source_index(self.source);
        let active_info = info_for(self.source);
        let nav_w = if compact { 204. } else { 224. };

        let cards = SOURCES.iter().enumerate().map(|(index, info)| {
            let source = info.source;
            let is_selected = source == self.source;

            let base = div()
                .id(("picker-source", index))
                .relative()
                .w_full()
                .h(px(56.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .px(px(12.))
                .rounded(px(d::RADIUS_CONTROL))
                .border_1()
                .overflow_hidden();

            let row = if is_selected {
                base.bg(solid(d::SELECTED))
                    .border_color(solid(d::ACCENT_BORDER))
                    .cursor_default()
                    .child(
                        div()
                            .absolute()
                            .left(px(0.))
                            .top(px(8.))
                            .bottom(px(8.))
                            .w(px(2.))
                            .rounded_r(px(2.))
                            .bg(solid(d::ACCENT)),
                    )
            } else {
                base.bg(solid(d::PANEL))
                    .border_color(solid(d::PANEL))
                    .cursor_pointer()
                    .hover(|style| style.bg(solid(d::HOVER)).border_color(solid(d::LINE)))
            };

            row.on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.choose_source(source, window, cx);
            }))
            .child(skin::led(if is_selected { d::ACCENT } else { d::TERTIARY }))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(if is_selected { d::ACCENT_TEXT } else { d::TEXT }))
                            .truncate()
                            .child(info.title),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(if is_selected {
                                d::SECONDARY
                            } else {
                                d::TERTIARY
                            }))
                            .truncate()
                            .child(info.route),
                    ),
            )
        });

        skin::panel()
            .relative()
            .flex()
            .flex_col()
            .w(px(nav_w))
            .flex_shrink_0()
            .min_h_0()
            .overflow_hidden()
            .child(
                div()
                    .id("picker-source-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.source_scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .gap(px(4.))
                            .p(px(8.))
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .gap(px(8.))
                                    .px(px(6.))
                                    .pt(px(4.))
                                    .pb(px(4.))
                                    .child(overline(&mono, "SOURCES", solid(d::TERTIARY)))
                                    .child(
                                        div()
                                            .font_family(mono.clone())
                                            .text_size(px(11.))
                                            .line_height(px(15.))
                                            .text_color(solid(d::TERTIARY))
                                            .child(format!(
                                                "{:02} / {:02}",
                                                active_index + 1,
                                                SOURCE_COUNT
                                            )),
                                    ),
                            )
                            .children(cards)
                            .child(
                                div()
                                    .w_full()
                                    .h(px(1.))
                                    .my(px(6.))
                                    .mx(px(4.))
                                    .bg(solid(d::LINE_SUBTLE)),
                            )
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap(px(6.))
                                    .px(px(6.))
                                    .pb(px(6.))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .justify_between()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(overline(
                                                &mono,
                                                "ROUTING NOTES",
                                                solid(d::TERTIARY),
                                            ))
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .font_family(mono.clone())
                                                    .text_size(px(11.))
                                                    .line_height(px(15.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(solid(d::TERTIARY))
                                                    .child("LIST ONLY"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .text_size(px(12.5))
                                            .line_height(px(17.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(solid(d::TEXT))
                                            .child(active_info.title),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .text_size(px(11.5))
                                            .line_height(px(17.))
                                            .text_color(solid(d::SECONDARY))
                                            .child(active_info.guidance),
                                    ),
                            ),
                    ),
            )
            .child(div().absolute().inset_0().child(
                Scrollbar::vertical(&self.source_scroll).scrollbar_show(ScrollbarShow::Always),
            ))
    }

    fn render_right(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
        pane: &RightPane<'_>,
        layout: PaneLayout,
    ) -> Div {
        skin::panel()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(self.render_display(
                cx,
                pane.check,
                pane.target,
                pane.filtered.len(),
                layout.compact,
            ))
            .child(self.render_endpoint(
                window,
                cx,
                pane.check,
                layout.compact,
                layout.stack_endpoint,
            ))
            .child(self.render_browser(
                window,
                cx,
                pane.check,
                pane.filtered,
                pane.query,
                layout.compact,
            ))
    }

    fn render_display(
        &self,
        cx: &mut Context<Self>,
        check: &LocalCheck,
        target: Option<&Target>,
        filtered_count: usize,
        compact: bool,
    ) -> Div {
        let mono = cx.theme().mono_font_family.clone();
        let info = info_for(self.source);
        let status = self.status_view(check, filtered_count);
        let gutter = if compact { 12. } else { 16. };

        let (kicker, name, route, name_color) = match target {
            Some(target) => (
                if target.is_custom {
                    "TARGET // CUSTOM ID"
                } else {
                    "TARGET"
                },
                model_label(&target.model).to_string(),
                if target.model.id.trim().is_empty() {
                    format!("{} / configured default", info.kicker)
                } else {
                    format!("{} / {}", info.kicker, target.model.id)
                },
                d::TEXT,
            ),
            None => (
                "TARGET",
                "No model selected".to_string(),
                format!("Choose from {} or type an ID.", info.title),
                d::SECONDARY,
            ),
        };

        h_flex()
            .w_full()
            .flex_shrink_0()
            .h(px(56.))
            .px(px(gutter))
            .justify_between()
            .items_center()
            .gap(px(12.))
            .border_b_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(0.))
                    .child(overline(
                        &mono,
                        kicker,
                        if target.is_some() {
                            solid(d::ACCENT)
                        } else {
                            solid(d::TERTIARY)
                        },
                    ))
                    .child(
                        div()
                            .text_size(px(18.))
                            .line_height(px(21.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(name_color))
                            .truncate()
                            .child(name),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(14.))
                            .text_color(solid(d::TERTIARY))
                            .truncate()
                            .child(route),
                    ),
            )
            .child(
                v_flex()
                    .flex_shrink_0()
                    .items_end()
                    .gap(px(0.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(status.color))
                            .child(
                                div()
                                    .font_family(mono.clone())
                                    .text_size(px(11.))
                                    .line_height(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(solid(status.color))
                                    .child(status.label),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(d::TERTIARY))
                            .child(status.detail),
                    ),
            )
    }

    fn status_view(&self, check: &LocalCheck, filtered_count: usize) -> StatusView {
        match self.phase {
            Phase::Loading => StatusView {
                color: d::ACCENT,
                label: "DISCOVERING",
                detail: if self.models.is_empty() {
                    "asking provider…".to_string()
                } else {
                    format!("refreshing · {} shown", self.models.len())
                },
            },
            Phase::Ready => {
                if self.models.is_empty() {
                    StatusView {
                        color: d::WARNING,
                        label: "NO MODELS",
                        detail: "source returned none".to_string(),
                    }
                } else {
                    StatusView {
                        color: d::SUCCESS,
                        label: "READY",
                        detail: if filtered_count == self.models.len() {
                            format!("{} listed", self.models.len())
                        } else {
                            format!("{} of {} match", filtered_count, self.models.len())
                        },
                    }
                }
            }
            Phase::Failed => StatusView {
                color: d::DANGER,
                label: "FAULT",
                detail: "couldn't list models".to_string(),
            },
            Phase::Idle => {
                if self.source != Source::Local || check.is_valid() {
                    StatusView {
                        color: d::TERTIARY,
                        label: "STANDBY",
                        detail: "press Refresh".to_string(),
                    }
                } else {
                    StatusView {
                        color: d::DANGER,
                        label: "CONFIG",
                        detail: "check local endpoint".to_string(),
                    }
                }
            }
        }
    }

    fn render_endpoint(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
        check: &LocalCheck,
        compact: bool,
        stack: bool,
    ) -> Div {
        let mono = cx.theme().mono_font_family.clone();
        let gutter = if compact { 12. } else { 16. };
        let base_focused = self.base_url_input.focus_handle(cx).is_focused(window);
        let key_focused = self.key_env_input.focus_handle(cx).is_focused(window);
        let base_error = check.base_url.as_ref().err().copied();
        let key_error = check.key_env.as_ref().err().copied();
        let base_msg =
            base_error.unwrap_or("OpenAI-compatible root, e.g. http://localhost:11434/v1");
        let key_msg = key_error.unwrap_or("NAME only, e.g. OPENAI_API_KEY");

        let dot = if check.is_valid() {
            d::SUCCESS
        } else if self.source == Source::Local {
            d::DANGER
        } else {
            d::WARNING
        };
        let (note, note_color) = if self.source != Source::Local && !check.is_valid() {
            ("LAST VALID KEPT", d::WARNING)
        } else {
            ("NO INFERENCE", d::TERTIARY)
        };

        let base_field = EndpointField {
            label: "Base URL · include /v1",
            hint: "HTTP(S)",
            input: &self.base_url_input,
            focused: base_focused,
            error: base_error,
            message: base_msg,
        }
        .render(&mono, cx);
        let key_field = EndpointField {
            label: "Key env name",
            hint: "Optional",
            input: &self.key_env_input,
            focused: key_focused,
            error: key_error,
            message: key_msg,
        }
        .render(&mono, cx);
        let fields: AnyElement = if stack {
            v_flex()
                .w_full()
                .gap(px(10.))
                .child(base_field)
                .child(key_field)
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .items_start()
                .gap(px(12.))
                .child(div().flex_1().min_w_0().child(base_field))
                .child(div().flex_1().min_w_0().child(key_field))
                .into_any_element()
        };

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(10.))
            .px(px(gutter))
            .py(px(12.))
            .border_b_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(8.))
                    .child(skin::led(dot))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .child("Local endpoint"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(d::TERTIARY))
                            .truncate()
                            .child("OpenAI-compatible · routed via Pi"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(note_color))
                            .child(note),
                    ),
            )
            .child(fields)
    }

    fn render_browser(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
        check: &LocalCheck,
        filtered: &[&Model],
        query: &str,
        compact: bool,
    ) -> Div {
        let mono = cx.theme().mono_font_family.clone();
        let info = info_for(self.source);
        let gutter = if compact { 12. } else { 16. };
        let search_focused = self.search_input.focus_handle(cx).is_focused(window);
        let custom_focused = self.custom_input.focus_handle(cx).is_focused(window);
        let custom_state = self.custom_state(cx);
        let has_custom = !matches!(&custom_state, CustomIdState::Empty);
        let custom_error = match &custom_state {
            CustomIdState::Invalid(message) => Some(*message),
            _ => None,
        };

        let rule = || {
            div()
                .h(px(1.))
                .w_full()
                .flex_none()
                .bg(solid(d::LINE_SUBTLE))
        };

        let toolbar = h_flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.))
            .px(px(gutter))
            .py(px(10.))
            .child(div().flex_1().min_w_0().child(text_field(
                &self.search_input,
                search_focused,
                false,
                Some(UiIcon::Search),
                cx,
            )))
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(solid(d::TERTIARY))
                    .child(format!("{:02}/{:02}", filtered.len(), self.models.len())),
            )
            .child(
                action_button("picker-refresh", "", Tone::Secondary, true)
                    .h(px(30.))
                    .px(px(10.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(icon(UiIcon::Refresh, 14., solid(d::TEXT)))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .child("Refresh"),
                            ),
                    )
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.refresh(cx);
                    })),
            );

        let custom_active = has_custom;
        let state_pad = if compact { 12. } else { 16. };
        let body: AnyElement = if self.models.is_empty() {
            let (tone, title, message, detail) = match self.phase {
                Phase::Loading => (
                    d::ACCENT,
                    format!("DISCOVERING {}", info.kicker),
                    format!(
                        "Asking {} for its model list in the background. The picker stays responsive, no inference is sent, and a custom model ID below works immediately.",
                        info.title
                    ),
                    None,
                ),
                Phase::Failed => (
                    d::DANGER,
                    "COULD NOT LIST MODELS".to_string(),
                    info.failure.to_string(),
                    Some(
                        self.error
                            .as_deref()
                            .map(|error| format!("DETAIL // {}", compact_error(error)))
                            .unwrap_or_else(|| {
                                "DETAIL // No further details were returned.".to_string()
                            }),
                    ),
                ),
                Phase::Ready => (
                    d::WARNING,
                    "NO MODELS RETURNED".to_string(),
                    info.empty.to_string(),
                    None,
                ),
                Phase::Idle => {
                    if self.source != Source::Local || check.is_valid() {
                        (
                            d::ACCENT,
                            "READY TO DISCOVER".to_string(),
                            format!(
                                "{} Press Refresh to scan, or type a custom model ID below.",
                                info.guidance
                            ),
                            None,
                        )
                    } else {
                        (
                            d::DANGER,
                            "ENDPOINT NEEDS ATTENTION".to_string(),
                            "Fix the local endpoint settings above, then press Refresh. Discovery is paused until the configuration is valid; a custom model ID below still works.".to_string(),
                            None,
                        )
                    }
                }
            };
            div()
                .id("picker-browser-state")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .child(
                    div()
                        .w_full()
                        .p(px(state_pad))
                        .child(state_block(&mono, tone, title, message, detail, None)),
                )
                .into_any_element()
        } else if filtered.is_empty() {
            let clear_button =
                action_button("picker-clear-search", "Clear search", Tone::Secondary, true)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.clear_search(window, cx);
                    }))
                    .into_any_element();
            let shown_query = truncate_chars(query.trim(), 64);
            let plural = if self.models.len() == 1 { "" } else { "s" };
            div()
                .id("picker-browser-state")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .child(
                    div().w_full().p(px(state_pad)).child(state_block(
                        &mono,
                        d::ACCENT,
                        "NO MATCHES".to_string(),
                        format!(
                            "No {} model matches \"{}\". Clear the filter to see all {} result{}, or type a custom ID below.",
                            info.title,
                            shown_query,
                            self.models.len(),
                            plural
                        ),
                        None,
                        Some(clear_button),
                    )),
                )
                .into_any_element()
        } else {
            let rows = filtered
                .iter()
                .map(|model| self.render_model_row(model, custom_active, compact, cx));
            div()
                .id("picker-model-scroll")
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .track_scroll(&self.list_scroll)
                .child(
                    v_flex()
                        .w_full()
                        .gap(px(4.))
                        .p(px(8.))
                        .pr(px(10.))
                        .children(rows),
                )
                .child(
                    // Explicitly positioned overlay so the absolute scrollbar
                    // does not add its own height to the measured list extent.
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&self.list_scroll)
                            .scrollbar_show(ScrollbarShow::Always),
                    ),
                )
                .into_any_element()
        };

        let custom_dot = if custom_error.is_some() {
            d::DANGER
        } else if has_custom {
            d::SUCCESS
        } else {
            d::TERTIARY
        };
        let (custom_hint, custom_hint_color) = if custom_error.is_some() {
            ("fix ID to apply", d::DANGER)
        } else if has_custom {
            ("overrides list selection", d::SECONDARY)
        } else {
            ("works if discovery fails", d::TERTIARY)
        };

        let custom_strip = h_flex()
            .flex_shrink_0()
            .w_full()
            .items_start()
            .gap(px(10.))
            .px(px(gutter))
            .py(px(10.))
            .border_t_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                v_flex()
                    .flex_shrink_0()
                    .w(px(168.))
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(custom_dot))
                            .child(overline(&mono, "CUSTOM MODEL ID", solid(d::SECONDARY))),
                    )
                    .child(
                        div()
                            .pl(px(12.))
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(custom_hint_color))
                            .child(custom_hint),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.))
                    .child(text_field(
                        &self.custom_input,
                        custom_focused,
                        custom_error.is_some(),
                        None,
                        cx,
                    ))
                    .when_some(custom_error, |column, error| {
                        column.child(field_message(error, true))
                    }),
            );

        v_flex()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .child(toolbar)
            .child(rule())
            .child(body)
            .child(rule())
            .child(custom_strip)
    }

    fn render_model_row(
        &self,
        model: &Model,
        custom_active: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mono = cx.theme().mono_font_family.clone();
        let is_selected = !custom_active
            && self
                .selected
                .as_ref()
                .is_some_and(|selected| same_model(selected, model));
        let is_current = same_model(&self.current, model);
        let is_highlighted = is_selected || is_current;
        let label = model_label(model).to_string();
        let model_id = model.id.clone();
        let id = ElementId::Name(SharedString::from(format!(
            "picker-model:{}:{}",
            source_index(self.source),
            model.id
        )));
        let click_model = model.clone();

        let row_base = div()
            .id(id)
            .w_full()
            .h(px(if compact { 44. } else { 48. }))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .px(px(10.))
            .rounded(px(d::RADIUS_CONTROL))
            .border_1();

        let row = if is_highlighted {
            row_base
                .bg(solid(d::SELECTED))
                .border_color(solid(if is_selected {
                    d::ACCENT_BORDER
                } else {
                    d::LINE
                }))
                .cursor_pointer()
                .hover(|style| style.border_color(solid(d::ACCENT_BORDER)))
        } else {
            row_base
                .bg(solid(d::PANEL))
                .border_color(solid(d::PANEL))
                .cursor_pointer()
                .hover(|style| style.bg(solid(d::HOVER)).border_color(solid(d::LINE)))
        };

        let row = row
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.pick_model(click_model.clone(), window, cx);
            }))
            .child(
                div()
                    .flex_none()
                    .w(px(14.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(is_selected, |slot| {
                        slot.child(icon(UiIcon::Check, 14., solid(d::ACCENT_TEXT)))
                    }),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(0.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .line_height(px(17.))
                            .font_weight(if is_selected {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(solid(if is_selected { d::ACCENT_TEXT } else { d::TEXT }))
                            .truncate()
                            .child(label),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(if is_highlighted {
                                d::SECONDARY
                            } else {
                                d::TERTIARY
                            }))
                            .truncate()
                            .child(model_id),
                    ),
            );

        if is_current {
            row.child(plain_tag(&mono, "CURRENT", d::ACCENT_TEXT, d::SUNKEN))
        } else {
            row
        }
    }

    fn render_footer(
        &self,
        cx: &mut Context<Self>,
        check: &LocalCheck,
        target: Option<&Target>,
        compact: bool,
    ) -> Div {
        let info = info_for(self.source);
        let custom_state = self.custom_state(cx);
        let local_valid = check.is_valid();
        let local_required = self.source == Source::Local;
        let can_apply = apply_is_enabled(self.source, local_valid, target.is_some());
        let gutter = if compact { 12. } else { 16. };

        let (note_dot, note_color, note) = if local_required && !local_valid {
            (
                d::DANGER,
                d::DANGER,
                "Local endpoint settings need attention before applying.".to_string(),
            )
        } else if let CustomIdState::Invalid(message) = custom_state {
            (d::DANGER, d::DANGER, format!("Custom model ID: {message}"))
        } else if let Some(target) = target {
            if !local_valid {
                (
                    d::WARNING,
                    d::SECONDARY,
                    format!(
                        "Ready to apply {} · {}. Local edits not saved; last valid endpoint kept.",
                        model_label(&target.model),
                        info.title
                    ),
                )
            } else if target.is_custom {
                (
                    d::SUCCESS,
                    d::SECONDARY,
                    format!("Custom ID ready for {} · no discovery needed.", info.title),
                )
            } else {
                (
                    d::SUCCESS,
                    d::SECONDARY,
                    format!(
                        "Ready to apply {} · {}",
                        model_label(&target.model),
                        info.title
                    ),
                )
            }
        } else if self.phase == Phase::Loading {
            (
                d::ACCENT,
                d::SECONDARY,
                format!(
                    "Discovering {}; pick a model or type a custom ID.",
                    info.title
                ),
            )
        } else {
            (
                d::TERTIARY,
                d::SECONDARY,
                "Pick a listed model or type a custom model ID to enable Apply.".to_string(),
            )
        };

        let cancel = action_button("picker-cancel", "Cancel", Tone::Secondary, true)
            .px(px(14.))
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.emit_close(cx);
            }));

        let apply = action_button("picker-apply", "Apply", Tone::Primary, can_apply)
            .px(px(18.))
            .when(can_apply, |button| {
                button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.apply(window, cx);
                }))
            });

        h_flex()
            .flex_shrink_0()
            .min_h(px(44.))
            .px(px(gutter))
            .py(px(8.))
            .justify_between()
            .items_center()
            .gap(px(12.))
            .border_t_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_start()
                    .gap(px(8.))
                    .child(div().pt(px(5.)).child(skin::led(note_dot)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.5))
                            .line_height(px(16.))
                            .text_color(solid(note_color))
                            .whitespace_normal()
                            .child(note),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.))
                    .child(cancel)
                    .child(apply),
            )
    }
}

impl Render for Picker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let check = self.local_check(cx);
        let target = self.effective_target(cx);
        let query = self.search_input.read(cx).value().to_string();
        let filtered = matching_models(&self.models, &query);
        let viewport = window.viewport_size();
        let compact = viewport.width < px(d::COMPACT_WIDTH);
        let gutter = if compact { 12. } else { 16. };
        let nav_w = if compact { 204. } else { 224. };
        let gap = if compact { 12. } else { 16. };
        let stack_endpoint = viewport.width - px(2. * gutter + nav_w + gap) < px(700.);
        let pane = RightPane {
            check: &check,
            target: target.as_ref(),
            filtered: &filtered,
            query: &query,
        };
        let pane_layout = PaneLayout {
            compact,
            stack_endpoint,
        };

        skin::shell()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            // `Input` propagates Escape when it has nothing to dismiss; catch
            // that here so Escape closes the picker from any text field.
            .on_action(cx.listener(|this, _: &InputEscape, _window, cx| {
                this.emit_close(cx);
            }))
            .child(self.render_header(cx, compact))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .gap(px(gap))
                    .px(px(gutter))
                    .py(px(if compact { 10. } else { 12. }))
                    .child(self.render_source_rail(cx, compact))
                    .child(self.render_right(window, cx, &pane, pane_layout)),
            )
            .child(self.render_footer(cx, &check, target.as_ref(), compact))
    }
}

struct StatusView {
    color: u32,
    label: &'static str,
    detail: String,
}

// ---------------------------------------------------------------------------
// Small view helpers
// ---------------------------------------------------------------------------

fn action_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tone: Tone,
    enabled: bool,
) -> Stateful<Div> {
    if enabled {
        return skin::button(id, label, tone);
    }
    // Disabled controls never borrow skin::button's live hover/active
    // handlers; they keep their size and readable label with explicit
    // disabled tokens and the default cursor.
    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(d::BUTTON_HEIGHT))
        .px(px(d::SPACE_3))
        .rounded(px(d::RADIUS_CONTROL))
        .border_1()
        .border_color(solid(d::DISABLED_BORDER))
        .bg(solid(d::DISABLED_FILL))
        .text_color(solid(d::DISABLED))
        .font_weight(FontWeight::MEDIUM)
        .text_size(px(12.))
        .line_height(px(16.))
        .whitespace_nowrap()
        .cursor_default()
        .child(label.into())
}

fn overline(mono: &SharedString, text: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .font_family(mono.clone())
        .text_size(px(11.))
        .line_height(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .child(text.into())
}

fn plain_tag(mono: &SharedString, label: impl Into<SharedString>, color: u32, bg: u32) -> Div {
    div()
        .flex_none()
        .h(px(18.))
        .px(px(6.))
        .flex()
        .items_center()
        .rounded(px(d::RADIUS_TAG))
        .border_1()
        .border_color(solid(d::ACCENT_BORDER))
        .bg(solid(bg))
        .font_family(mono.clone())
        .text_size(px(11.))
        .line_height(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(solid(color))
        .whitespace_nowrap()
        .child(label.into())
}

fn focus_ring(hex: u32, alpha: f32) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: tint(hex, alpha),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(2.),
    }]
}

fn clear_input(input: &Entity<InputState>, window: &mut Window, cx: &mut Context<Picker>) {
    input.update(cx, |input, cx| {
        if !input.value().is_empty() {
            input.set_value("", window, cx);
        }
    });
}

/// Sunken text-field shell. The inner `Input` is borderless and transparent;
/// the shell draws the rest / focused (iris + ring) / invalid (danger) rim.
fn text_field(
    input: &Entity<InputState>,
    focused: bool,
    invalid: bool,
    prefix_icon: Option<UiIcon>,
    _cx: &App,
) -> Div {
    let border = if invalid {
        solid(d::DANGER)
    } else if focused {
        solid(d::ACCENT_FILL)
    } else {
        solid(d::LINE)
    };

    let mut editor = Input::new(input)
        .appearance(false)
        .bordered(false)
        .focus_bordered(false)
        .h(px(30.))
        .px(px(10.))
        .text_size(px(13.))
        .text_color(solid(d::TEXT));
    if let Some(prefix_icon) = prefix_icon {
        editor = editor.prefix(icon(
            prefix_icon,
            14.,
            solid(if focused { d::ACCENT } else { d::TERTIARY }),
        ));
    }

    let mut shell = skin::well()
        .h(px(32.))
        .w_full()
        .min_w(px(0.))
        .flex()
        .items_center()
        .overflow_hidden()
        .border_color(border)
        .child(editor);
    if invalid && focused {
        shell = shell.shadow(focus_ring(d::DANGER, 0.28));
    } else if focused {
        shell = shell.shadow(focus_ring(d::FOCUS, 0.28));
    }
    shell
}

/// Display state for one labeled endpoint text field.
struct EndpointField<'a> {
    label: &'static str,
    hint: &'static str,
    input: &'a Entity<InputState>,
    focused: bool,
    error: Option<&'static str>,
    message: &'static str,
}

impl EndpointField<'_> {
    fn render(&self, mono: &SharedString, cx: &App) -> Div {
        let invalid = self.error.is_some();
        v_flex()
            .w_full()
            .min_w(px(0.))
            .gap(px(4.))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::SECONDARY))
                            .child(self.label),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(d::TERTIARY))
                            .child(self.hint),
                    ),
            )
            .child(text_field(self.input, self.focused, invalid, None, cx))
            .child(field_message(self.message, invalid))
    }
}

fn field_message(text: &str, is_error: bool) -> Div {
    div()
        .text_size(px(if is_error { 11.5 } else { 11. }))
        .line_height(px(if is_error { 17. } else { 16. }))
        .text_color(solid(if is_error { d::DANGER } else { d::TERTIARY }))
        .whitespace_normal()
        .child(text.to_string())
}

fn state_block(
    mono: &SharedString,
    tone: u32,
    title: String,
    message: String,
    detail: Option<String>,
    extra: Option<AnyElement>,
) -> Div {
    v_flex()
        .w_full()
        .max_w(px(620.))
        .gap(px(8.))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap(px(8.))
                .child(skin::led(tone))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .whitespace_nowrap()
                        .font_family(mono.clone())
                        .text_size(px(11.))
                        .line_height(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(solid(if tone == d::DANGER {
                            d::DANGER
                        } else {
                            d::TEXT
                        }))
                        .child(title),
                ),
        )
        .child(
            div()
                .w_full()
                .text_size(px(12.5))
                .line_height(px(18.))
                .text_color(solid(d::SECONDARY))
                .child(message),
        )
        .when_some(detail, |this, detail| {
            this.child(
                div()
                    .w_full()
                    .p(px(10.))
                    .rounded(px(d::RADIUS_CONTROL))
                    .border_1()
                    .border_color(solid(d::LINE))
                    .bg(solid(d::SUNKEN))
                    .font_family(mono.clone())
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .text_color(solid(d::DANGER))
                    .whitespace_normal()
                    .child(detail),
            )
        })
        .when_some(extra, |this, extra| {
            this.child(h_flex().pt(px(2.)).child(extra))
        })
}

impl Drop for Picker {
    fn drop(&mut self) {
        self.cancel_discovery();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(source: Source, id: &str, label: &str) -> Model {
        Model {
            source,
            id: id.to_string(),
            label: label.to_string(),
        }
    }

    #[test]
    fn base_url_accepts_openai_compatible_v1_urls() {
        assert_eq!(
            validate_base_url("  http://localhost:11434/v1  "),
            Ok("http://localhost:11434/v1".to_string())
        );
        assert_eq!(
            validate_base_url("http://127.0.0.1:8080/v1/"),
            Ok("http://127.0.0.1:8080/v1/".to_string())
        );
        assert_eq!(
            validate_base_url("https://api.example.com/openai/v1"),
            Ok("https://api.example.com/openai/v1".to_string())
        );
        assert_eq!(
            validate_base_url("http://[::1]:11434/v1"),
            Ok("http://[::1]:11434/v1".to_string())
        );
        assert_eq!(
            validate_base_url("https://example.com/v1"),
            Ok("https://example.com/v1".to_string())
        );
        assert_eq!(
            validate_base_url("HTTP://LocalHost:11434/v1"),
            Ok("http://LocalHost:11434/v1".to_string())
        );
    }

    #[test]
    fn base_url_rejects_bad_urls_credentials_and_tokens() {
        for bad in [
            "",
            "   ",
            "localhost:11434/v1",
            "ftp://localhost:11434/v1",
            "http://",
            "http:///v1",
            "http://localhost:11434 /v1",
            "http://localhost:abc/v1",
            "http://localhost:0/v1",
            "http://localhost:70000/v1",
            "http://localhost:/v1",
            "http://user:sk-secret@localhost:11434/v1",
            "https://api.example.com/v1?api_key=sk-secret",
            "https://api.example.com/v1#frag",
            "http://localhost:11434/v1//chat",
            "http://[::1/v1",
            "http://::1/v1",
            "http://-bad.example/v1",
            "http://bad..example/v1",
            "http://localhost:11434/v1/models",
            "http://localhost:11434/v1/chat/completions",
            "http://localhost:11434/v1/completions",
        ] {
            assert!(
                validate_base_url(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
        assert!(
            validate_base_url("https://user:pass@example.com/v1")
                .unwrap_err()
                .contains("credentials")
        );
        assert!(
            validate_base_url("https://example.com/v1?key=x")
                .unwrap_err()
                .contains("query")
        );
    }

    fn synthetic_lookup(name: &str) -> Option<std::ffi::OsString> {
        match name {
            "AERO_TEST_DEFINED_KEY" | "OPENAI_API_KEY" | "NEW_KEY" | "API_KEY" => {
                Some(std::ffi::OsString::from("synthetic-nonblank-value"))
            }
            "AERO_TEST_BLANK_KEY" => Some(std::ffi::OsString::from("   ")),
            _ => None,
        }
    }

    #[test]
    fn key_env_accepts_blank_and_syntactically_valid_names() {
        assert_eq!(validate_key_env_syntax(""), Ok(String::new()));
        assert_eq!(validate_key_env_syntax("   "), Ok(String::new()));
        assert_eq!(
            validate_key_env_syntax("  OPENAI_API_KEY  "),
            Ok("OPENAI_API_KEY".to_string())
        );
        assert_eq!(
            validate_key_env_syntax("_LOCAL2"),
            Ok("_LOCAL2".to_string())
        );
        assert_eq!(validate_key_env_syntax("my_key"), Ok("my_key".to_string()));
        let long = format!("LOCAL_{}", "A".repeat(58));
        assert_eq!(long.len(), 64);
        assert_eq!(validate_key_env_syntax(&long), Ok(long));
    }

    #[test]
    fn key_env_rejects_tokens_and_invalid_names() {
        for bad in [
            "sk-proj-abc123",
            "sk_live_abc123",
            "Bearer sk-abc",
            "bearer abc",
            "ghp_abc123",
            "github_pat_abc",
            "xoxb-123",
            "hf_abcdef",
            "AIzaSyExample",
            "AKIAEXAMPLE",
            "OPENAI-KEY",
            "OPENAI KEY",
            "1TOKEN",
            "OPENAI_API_KEY=sk-abc",
            "OPENAI.KEY",
            "OPENAI/KEY",
            "\u{0007}KEY",
        ] {
            assert!(
                validate_key_env_syntax(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
        let too_long = "A".repeat(65);
        assert!(validate_key_env_syntax(&too_long).is_err());
        assert!(
            validate_key_env_syntax("sk-proj-abc123")
                .unwrap_err()
                .contains("never the key itself")
        );
    }

    #[test]
    fn key_env_rejects_secret_shaped_values_even_when_stored() {
        let hex32 = "abcdef0123456789abcdef0123456789";
        let hex40 = "0123456789abcdef0123456789abcdef01234567";
        let hex64 = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let base64 = "dGhpcyBpcyBhIHNlY3JldCB0b2tlbg==";
        let base64like = "QWxleGFuZGVyU3VwZXJTZWNyZXRLZXlUb2tlbg";
        for shape in [hex32, hex40, hex64, base64, base64like] {
            assert!(
                validate_key_env_syntax(shape).is_err(),
                "secret shape accepted: {shape}"
            );
            for stored in ["", shape] {
                let error = validate_key_env_with(shape, stored, synthetic_lookup)
                    .expect_err("secret-shaped value must fail even if previously stored");
                assert!(
                    error.contains("never the key itself"),
                    "unexpected error for {shape}: {error}"
                );
                assert!(!error.contains(shape), "error echoed input: {error}");
                assert!(!error.contains(&shape[..8]), "error leaked prefix: {error}");
            }
            let check = LocalCheck::with_lookup(
                "http://localhost:11434/v1",
                shape,
                shape,
                synthetic_lookup,
            );
            assert!(!check.is_valid());
            assert!(check.config().is_none());
        }
        assert!(
            validate_key_env_with("sk_live_secret", "sk_live_secret", synthetic_lookup).is_err()
        );
        assert!(
            validate_key_env_with("ghp_abcdef123456", "ghp_abcdef123456", synthetic_lookup)
                .is_err()
        );
    }

    #[test]
    fn key_env_requires_defined_nonblank_env_for_new_input_without_echo() {
        assert_eq!(
            validate_key_env_with("AERO_TEST_DEFINED_KEY", "", synthetic_lookup),
            Ok("AERO_TEST_DEFINED_KEY".to_string())
        );
        assert_eq!(
            validate_key_env_with("   ", "", synthetic_lookup),
            Ok(String::new())
        );

        for input in ["AERO_TEST_MISSING_KEY", "AERO_TEST_BLANK_KEY"] {
            let error = validate_key_env_with(input, "", synthetic_lookup)
                .expect_err("new input must name a defined nonblank env var");
            assert!(!error.contains(input), "error echoed input: {error}");
            assert!(!error.contains(&input[..8]), "error leaked prefix: {error}");
            assert!(error.contains("not defined or is empty"), "{error}");
        }

        // An unchanged stored name is preserved when the env is absent later.
        assert_eq!(
            validate_key_env_with(
                "AERO_TEST_STORED_KEY",
                "AERO_TEST_STORED_KEY",
                synthetic_lookup
            ),
            Ok("AERO_TEST_STORED_KEY".to_string())
        );
        assert_eq!(
            validate_key_env_with("OPENAI_API_KEY", "OPENAI_API_KEY", |_| None),
            Ok("OPENAI_API_KEY".to_string())
        );
    }

    #[test]
    fn local_check_requires_both_fields_and_trims() {
        let invalid = LocalCheck::with_lookup(
            "http://localhost:11434/v1",
            "sk-secret",
            "",
            synthetic_lookup,
        );
        assert!(!invalid.is_valid());
        assert!(invalid.config().is_none());

        let invalid_base =
            LocalCheck::with_lookup("localhost:11434/v1", "OPENAI_API_KEY", "", synthetic_lookup);
        assert!(!invalid_base.is_valid());
        assert!(invalid_base.config().is_none());

        let valid = LocalCheck::with_lookup(
            "  http://localhost:11434/v1 ",
            " OPENAI_API_KEY ",
            "",
            synthetic_lookup,
        );
        assert!(valid.is_valid());
        let config = valid.config().expect("valid config");
        assert_eq!(config.base_url, "http://localhost:11434/v1");
        assert_eq!(config.key_env, "OPENAI_API_KEY");

        let no_key = LocalCheck::with_lookup("http://localhost:11434/v1", "", "", synthetic_lookup);
        assert!(no_key.is_valid());
        assert_eq!(no_key.config().expect("valid config").key_env, "");

        // A saved legitimate name remains usable/preservable when its env is
        // absent in a later launch; a new undefined name is rejected.
        let stored = LocalCheck::with_lookup(
            "http://localhost:11434/v1",
            "AERO_TEST_STORED_KEY",
            "AERO_TEST_STORED_KEY",
            synthetic_lookup,
        );
        assert_eq!(
            stored.config().expect("stored name preserved").key_env,
            "AERO_TEST_STORED_KEY"
        );
        let pasted = LocalCheck::with_lookup(
            "http://localhost:11434/v1",
            "abcdef0123456789abcdef0123456789",
            "",
            synthetic_lookup,
        );
        assert!(!pasted.is_valid());
        assert!(pasted.config().is_none());
    }

    #[test]
    fn normalize_models_dedupes_and_repairs_metadata() {
        let input = vec![
            model(Source::Pi, " loom/70b ", ""),
            model(Source::OpenAI, "loom/70b", "Duplicate"),
            model(Source::Pi, "   ", "No ID"),
            model(Source::Pi, "default", "Default"),
        ];
        let normalized = normalize_models(input, Source::Pi);
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].source, Source::Pi);
        assert_eq!(normalized[0].id, "loom/70b");
        assert_eq!(normalized[0].label, "loom/70b");
        assert_eq!(normalized[1].id, "default");
        assert_eq!(normalized[1].label, "Default");
    }

    #[test]
    fn filtering_is_case_insensitive_and_multi_term() {
        let models = vec![
            model(Source::Pi, "loom/local-70b", "Loom Local 70B"),
            model(Source::Pi, "default", "Default"),
            model(Source::OpenAI, "gpt-5-codex", "GPT-5 Codex"),
        ];
        let ids = |query: &str| -> Vec<String> {
            matching_models(&models, query)
                .into_iter()
                .map(|model| model.id.clone())
                .collect()
        };
        assert_eq!(ids(""), vec!["loom/local-70b", "default", "gpt-5-codex"]);
        assert_eq!(ids("   "), vec!["loom/local-70b", "default", "gpt-5-codex"]);
        assert_eq!(ids("LOOM 70"), vec!["loom/local-70b"]);
        assert_eq!(ids("default"), vec!["default"]);
        assert_eq!(ids("CODEX gpt"), vec!["gpt-5-codex"]);
        assert_eq!(ids("local-70b"), vec!["loom/local-70b"]);
        assert!(ids("no-such-model").is_empty());
        assert_eq!(matching_models(&[], "anything").len(), 0);
    }

    #[test]
    fn model_identity_uses_source_and_id_not_label() {
        let a = model(Source::Pi, "same-id", "Label A");
        let b = model(Source::Pi, "same-id", "Label B");
        let c = model(Source::OpenAI, "same-id", "Label A");
        let d = model(Source::Pi, "other-id", "Label A");
        assert!(same_model(&a, &b));
        assert!(!same_model(&a, &c));
        assert!(!same_model(&a, &d));
    }

    #[test]
    fn current_selection_is_source_scoped_and_ignores_empty_placeholder() {
        let current = model(Source::Pi, "loom/local", "Loom Local");
        assert_eq!(
            selectable_current_for(&current, Source::Pi),
            Some(current.clone())
        );
        assert_eq!(selectable_current_for(&current, Source::Local), None);
        assert_eq!(selectable_current_for(&current, Source::OpenAI), None);
        assert_eq!(selectable_current_for(&current, Source::OpenCode), None);

        let placeholder = model(Source::Pi, "", "");
        assert_eq!(selectable_current_for(&placeholder, Source::Pi), None);
    }

    #[test]
    fn fresh_discovery_reconciles_or_clears_stale_selection() {
        let current = model(Source::Pi, "current", "Current");
        let listed = model(Source::Pi, "listed", "Fresh label");
        let other = model(Source::Pi, "other", "Other");

        // A listed selection is kept and refreshed from the discovered row.
        let stale_label = model(Source::Pi, "listed", "Stale label");
        let updated =
            reconcile_selection(Some(stale_label), &current, std::slice::from_ref(&listed))
                .expect("listed selection kept");
        assert_eq!(updated.label, "Fresh label");

        // The current model survives even when discovery does not list it.
        let kept = reconcile_selection(
            Some(current.clone()),
            &current,
            std::slice::from_ref(&other),
        )
        .expect("current model kept");
        assert!(same_model(&kept, &current));

        // Any other selection that vanished from the list is dropped.
        assert!(
            reconcile_selection(Some(listed), &current, std::slice::from_ref(&other)).is_none()
        );
        // No selection stays empty (source switch never auto-picks the first row).
        assert!(reconcile_selection(None, &current, &[other]).is_none());
    }

    #[test]
    fn model_label_falls_back_to_id_then_source_default() {
        assert_eq!(model_label(&model(Source::Pi, "id", "Pretty")), "Pretty");
        assert_eq!(model_label(&model(Source::Pi, "id", "  ")), "id");
        assert_eq!(model_label(&model(Source::Pi, "", "")), "Pi default");
        assert_eq!(
            model_label(&model(Source::OpenAI, "  ", "")),
            "ChatGPT default"
        );
    }

    #[test]
    fn compact_error_collapses_whitespace_and_truncates() {
        assert_eq!(
            compact_error("  codex failed\n\n  without a login\tstatus  "),
            "codex failed without a login status"
        );
        assert_eq!(compact_error(" \n\t "), "No further details were returned.");
        let long = "word ".repeat(100);
        let compact = compact_error(&long);
        assert!(compact.ends_with('…'));
        assert_eq!(compact.chars().count(), 221);
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("abcdef", 3), "abc…");
    }

    #[test]
    fn custom_model_ids_accept_backend_formats_and_preserve_slashes() {
        assert_eq!(
            custom_id_state(Source::Local, "  llama3.2:latest  "),
            CustomIdState::Valid("llama3.2:latest".to_string())
        );
        assert_eq!(
            custom_id_state(Source::Local, "Qwen/Qwen3"),
            CustomIdState::Valid("Qwen/Qwen3".to_string())
        );
        assert_eq!(
            custom_id_state(Source::Pi, "default"),
            CustomIdState::Valid("default".to_string())
        );
        assert_eq!(
            custom_id_state(Source::Pi, "  openrouter/anthropic/claude-3.5  "),
            CustomIdState::Valid("openrouter/anthropic/claude-3.5".to_string())
        );
        assert_eq!(
            custom_id_state(Source::OpenCode, "openai/gpt-5"),
            CustomIdState::Valid("openai/gpt-5".to_string())
        );
        assert_eq!(
            custom_id_state(Source::OpenCode, "openrouter/anthropic/claude#high"),
            CustomIdState::Valid("openrouter/anthropic/claude#high".to_string())
        );
        assert_eq!(
            custom_id_state(Source::OpenAI, "gpt-5-codex"),
            CustomIdState::Valid("gpt-5-codex".to_string())
        );
        assert_eq!(custom_id_state(Source::Local, "   "), CustomIdState::Empty);
    }

    #[test]
    fn custom_model_ids_reject_common_invalid_values_for_every_source() {
        for source in [Source::Local, Source::Pi, Source::OpenCode, Source::OpenAI] {
            for bad in ["-flag", "bad id", "bad\tid", "bad\nid", "\u{0007}bad"] {
                match custom_id_state(source, bad) {
                    CustomIdState::Invalid(message) => {
                        assert!(!message.is_empty(), "missing message for {bad:?}")
                    }
                    other => panic!("expected invalid for {source:?} {bad:?}, got {other:?}"),
                }
            }
            let too_long = "a".repeat(MAX_MODEL_ID_BYTES + 1);
            assert!(
                matches!(
                    custom_id_state(source, &too_long),
                    CustomIdState::Invalid(message) if message.contains("too long")
                ),
                "expected length error for {source:?}"
            );
        }
        assert_eq!(
            custom_id_state(Source::OpenAI, "-flag"),
            CustomIdState::Invalid("Model ID must not start with '-'.")
        );
        assert_eq!(
            custom_id_state(Source::OpenAI, "bad id"),
            CustomIdState::Invalid("Model ID must not contain whitespace or control characters.")
        );
        let max_len = "a".repeat(MAX_MODEL_ID_BYTES);
        assert_eq!(
            custom_id_state(Source::Local, &max_len),
            CustomIdState::Valid(max_len)
        );
    }

    #[test]
    fn custom_model_ids_require_backend_reference_formats() {
        for bad in ["gpt-5", "/qwen", "loom/"] {
            assert!(
                matches!(
                    custom_id_state(Source::Pi, bad),
                    CustomIdState::Invalid(message)
                        if message.contains("provider/model") && message.contains("default")
                ),
                "expected Pi format error for {bad:?}"
            );
        }
        for bad in [
            "gpt-5",
            "default",
            "openai/",
            "/gpt-5",
            "openai/gpt#",
            "openai/gpt#a#b",
        ] {
            assert!(
                matches!(
                    custom_id_state(Source::OpenCode, bad),
                    CustomIdState::Invalid(message) if message.contains("provider/model")
                ),
                "expected OpenCode format error for {bad:?}"
            );
        }
        assert_eq!(
            custom_id_state(Source::Pi, "loom/qwen/variant"),
            CustomIdState::Valid("loom/qwen/variant".to_string())
        );
    }

    #[test]
    fn invalid_local_edits_never_replace_last_valid_settings() {
        let mut last_valid = LocalConfig {
            base_url: "http://localhost:11434/v1".to_string(),
            key_env: "OPENAI_API_KEY".to_string(),
        };
        let original = last_valid.clone();

        let invalid = LocalCheck::with_lookup("not a url", "sk-secret", "", synthetic_lookup);
        preserve_valid_local(&mut last_valid, &invalid);
        assert_eq!(last_valid, original);

        let valid = LocalCheck::with_lookup(
            " https://example.com/v1/ ",
            " NEW_KEY ",
            "",
            synthetic_lookup,
        );
        preserve_valid_local(&mut last_valid, &valid);
        assert_eq!(
            last_valid,
            LocalConfig {
                base_url: "https://example.com/v1/".to_string(),
                key_env: "NEW_KEY".to_string(),
            }
        );
    }

    #[test]
    fn apply_local_config_is_source_scoped_and_independent_for_non_local() {
        let last_valid = LocalConfig {
            base_url: "http://localhost:11434/v1".to_string(),
            key_env: String::new(),
        };
        let invalid =
            LocalCheck::with_lookup("localhost:11434/v1", "sk-secret", "", synthetic_lookup);
        assert!(local_config_for_apply(Source::Local, &invalid, &last_valid).is_none());
        for source in [Source::Pi, Source::OpenCode, Source::OpenAI] {
            assert_eq!(
                local_config_for_apply(source, &invalid, &last_valid),
                Some(last_valid.clone())
            );
        }

        let valid =
            LocalCheck::with_lookup("https://example.com/v1", " API_KEY ", "", synthetic_lookup);
        let expected = valid.config().expect("valid local config");
        assert_eq!(
            local_config_for_apply(Source::Local, &valid, &last_valid),
            Some(expected.clone())
        );
        assert_eq!(
            local_config_for_apply(Source::Pi, &valid, &last_valid),
            Some(expected)
        );

        assert!(!apply_is_enabled(Source::Local, false, true));
        assert!(apply_is_enabled(Source::Local, true, true));
        assert!(!apply_is_enabled(Source::Local, true, false));
        for source in [Source::Pi, Source::OpenCode, Source::OpenAI] {
            assert!(apply_is_enabled(source, false, true));
            assert!(!apply_is_enabled(source, false, false));
        }
    }

    #[test]
    fn source_order_and_info_cover_every_source() {
        assert_eq!(
            SOURCES.map(|info| info.source),
            [Source::Local, Source::Pi, Source::OpenCode, Source::OpenAI]
        );
        for (index, source) in [Source::Local, Source::Pi, Source::OpenCode, Source::OpenAI]
            .into_iter()
            .enumerate()
        {
            assert_eq!(source_index(source), index);
            assert_eq!(info_for(source).source, source);
            let info = info_for(source);
            assert!(!info.title.is_empty());
            assert!(!info.guidance.is_empty());
            assert!(!info.empty.is_empty());
            assert!(!info.failure.is_empty());
        }
    }
}
