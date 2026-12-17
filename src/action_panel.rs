//! Self-contained function-run panel for saved workflows and functions.
//!
//! [`ActionPanel`] turns one immutable [`ActionSpec`] snapshot into a
//! reviewable run form. It lists the named parameters already resolved from
//! [`aero::workflow::parameters`] by the parent, validates their values
//! locally, resolves the exact prompt with [`aero::workflow::prepare`] on
//! GPUI's background executor (one coalesced job at a time),
//! and shows the resolved prompt (with the workspace guidance/memory prefix
//! prepended verbatim once), attachment names/count, and the source-specific
//! tool permissions before anything can run.
//!
//! The panel never starts an agent, never logs or persists input values in
//! the action chat transcript, and never reuses an authorization. The model's
//! reply may still quote input values or other content it sees; aero cannot
//! censor arbitrary model output. Emitting [`ActionPanelEvent::Run`] happens
//! only from the clearly labelled primary button after the newest preparation
//! matches the current inputs:
//!
//! * [`Access::Build`]: the button reads “Authorize & run Build” and grants
//!   authorization for this single run only. Editing any input invalidates the
//!   preview, the previous authorization, and any in-flight preparation.
//! * [`Access::Ask`]: the button reads “Run Ask (read-only)”.
//!
//! Cancel, Escape, and the panel's own Close event never emit a run. The
//! parent owns dispatch, model/workspace guards, persistence, and closing the
//! panel. Zero-input workflows are prepared immediately; one-tap Ask runs with
//! no inputs are dispatched by the parent without opening this panel.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AnyView, App, AppContext as _, BoxShadow, ClickEvent, Context, Div, Entity,
    EventEmitter, FocusHandle, Focusable as _, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, point, px, rgb,
};
use gpui_component::ActiveTheme as _;
use gpui_component::input::{Escape as InputEscape, Input, InputEvent, InputState};
use gpui_component::scroll::{Scrollbar, ScrollbarShow};
use gpui_component::tooltip::Tooltip;

use aero::design as d;
use aero::workflow::{self, Prepared};

use crate::agent::{Access, Model, Source};
use crate::app::EscapeShortcut;
use crate::graph::{Graph, NodeId, NodeKind};
use crate::icons::{UiIcon, icon};
use crate::skin::{self, Tone};

/// Width of the facts + inputs column at wide sizes.
const LEFT_COLUMN_W: f32 = 328.;
/// Width of the facts + inputs column at compact sizes (below 1120px).
const LEFT_COLUMN_W_COMPACT: f32 = 292.;
/// Maximum visible rows for one named parameter field before it scrolls.
const MAX_INPUT_ROWS: usize = 5;
/// Maximum visible height of the included-image list (one 44px row) before
/// it scrolls.
const IMAGE_LIST_MAX_H: f32 = 50.;

/// Immutable snapshot of everything one workflow or function run needs.
///
/// The parent captures this from the saved workflow and active workspace/model.
/// `context_prefix` is the exact workspace guidance/memory text that must be
/// prepended verbatim to [`Prepared::prompt`] (no chat history).
#[derive(Debug, Clone)]
pub struct ActionSpec {
    pub name: String,
    pub canvas_name: String,
    pub target: Option<crate::graph::NodeId>,
    pub graph: Arc<crate::graph::Graph>,
    /// Parameters already resolved off-thread for this exact snapshot.
    pub parameters: Vec<String>,
    pub access: crate::agent::Access,
    pub workspace: std::path::PathBuf,
    pub model: crate::agent::Model,
    pub context_prefix: String,
}

/// One-shot handoff for the authorized [`Prepared`] payload.
///
/// Cloning this handle only clones an `Arc`; the potentially 64 MiB payload is
/// moved out exactly once with [`Self::take`] when dispatch begins. This avoids
/// cloning `Prepared` at authorization, event delivery, or deferred dispatch.
#[derive(Debug, Clone)]
pub struct PreparedHandoff(Arc<Mutex<Option<Prepared>>>);

impl PreparedHandoff {
    fn new(prepared: Prepared) -> Self {
        Self(Arc::new(Mutex::new(Some(prepared))))
    }

    /// Move the prepared payload out, if it has not already been taken.
    pub fn take(&self) -> Option<Prepared> {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }
}

impl PartialEq for PreparedHandoff {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PreparedHandoff {}

/// Outcomes emitted by [`ActionPanel`]. The panel emits nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionPanelEvent {
    /// The user explicitly ran or authorized this exact prepared run.
    /// `generation` binds the event to the exact input generation that was
    /// authorized, and the handoff moves the payload without cloning it.
    Run {
        prepared: PreparedHandoff,
        generation: u64,
    },
    /// The user cancelled or pressed Escape.
    Close,
}

/// Where the off-thread preparation for the current inputs stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparePhase {
    /// Inputs are missing or invalid; preparation has not been started.
    Invalid,
    /// `workflow::prepare` is running off-thread for the current inputs.
    Preparing,
    /// `prepared` holds the final prompt for exactly `prepared_for`.
    Ready,
    /// The newest preparation for the current inputs failed.
    Failed,
}

/// Snapshot that identifies which inputs a background preparation resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrepareTicket {
    generation: u64,
    inputs: BTreeMap<String, String>,
}

/// A completed preparation is accepted only when it belongs to the newest
/// generation and the live input map is byte-for-byte the one it resolved.
fn accepts_prepare_result(
    ticket: &PrepareTicket,
    current_generation: u64,
    current_inputs: &BTreeMap<String, String>,
) -> bool {
    ticket.generation == current_generation && ticket.inputs == *current_inputs
}

/// Prepend the exact context prefix verbatim, with nothing inserted or
/// trimmed. Called exactly once per accepted preparation; preview and emitted
/// [`Prepared`] both read the stored result, so the prefix is never doubled.
fn finalize_prepared(mut prepared: Prepared, context_prefix: &str) -> Prepared {
    if !context_prefix.is_empty() {
        let mut prompt = String::with_capacity(context_prefix.len() + prepared.prompt.len());
        prompt.push_str(context_prefix);
        prompt.push_str(&prepared.prompt);
        prepared.prompt = prompt;
    }
    prepared
}

/// Local validation mirrors `workflow::prepare`: blank values and NUL
/// characters are rejected before a background preparation is started.
fn validate_field_value(value: &str) -> Result<(), &'static str> {
    if value.trim().is_empty() {
        return Err("Required — enter a non-blank value.");
    }
    if value.contains('\0') {
        return Err("Contains a NUL character, which cannot be sent to an agent.");
    }
    Ok(())
}

/// The exact `{name}`-free placeholder token shown for a parameter.
fn parameter_label(name: &str) -> String {
    format!("{}{}{}", "{{", name, "}}")
}

/// Placeholder text for a parameter's input field.
fn field_placeholder(name: &str) -> String {
    format!("Enter a value for {}…", parameter_label(name))
}

/// Literal `{{image:N}}` reference used by the compiled workflow prompt.
fn image_reference(index: usize) -> String {
    format!("{}{}{}", "{{image:", index, "}}")
}

/// Whether the primary button may emit a run right now. Build and Ask both
/// require a fresh, valid preparation for the current generation and inputs;
/// a handed-off/authorized panel cannot emit twice without an input edit.
fn run_is_enabled(
    schema_ok: bool,
    fields_valid: bool,
    phase: PreparePhase,
    prepared_generation: Option<u64>,
    current_generation: u64,
    handed_off: bool,
) -> bool {
    schema_ok
        && fields_valid
        && phase == PreparePhase::Ready
        && prepared_generation == Some(current_generation)
        && !handed_off
}

/// Whether a deferred `Run` event still matches the exact live authorization.
/// A cancelled panel, repeated event, edited input, or stale generation fails.
fn accepts_dispatch(
    closed: bool,
    handed_off: bool,
    dispatch_claimed: bool,
    prepared_generation: Option<u64>,
    current_generation: u64,
    event_generation: u64,
) -> bool {
    !closed
        && handed_off
        && !dispatch_claimed
        && prepared_generation == Some(event_generation)
        && event_generation == current_generation
}

/// Whether a background source re-check may still complete this exact
/// authorization. A cancelled panel, an edited input/generation, or a repeated
/// completion fails, so no work can be sent from a stale authorization.
fn accepts_dispatch_completion(
    closed: bool,
    handed_off: bool,
    dispatch_claimed: bool,
    prepared_generation: Option<u64>,
    current_generation: u64,
    generation: u64,
) -> bool {
    !closed
        && handed_off
        && dispatch_claimed
        && prepared_generation == Some(generation)
        && generation == current_generation
}

/// Cached metadata for one preview attachment so rendering never touches the
/// full `Prepared` payload after preparation finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewImage {
    name: String,
    mime: String,
    bytes: usize,
}

/// Short display name for a model's source, matching the rest of aero.
fn source_title(source: &Source) -> &'static str {
    match source {
        Source::Local => "Local endpoint",
        Source::OpenCode => "OpenCode",
        Source::OpenAI => "OpenAI",
        Source::Pi => "Pi",
    }
}

/// Display label for a model, falling back from label to id to source default.
fn model_display_label(model: &Model) -> String {
    let label = model.label.trim();
    if !label.is_empty() {
        label.to_string()
    } else if !model.id.trim().is_empty() {
        model.id.clone()
    } else {
        format!("{} default", source_title(&model.source))
    }
}

/// Human-readable target scope for the facts panel.
fn scope_label(graph: &Graph, target: Option<NodeId>) -> String {
    match target {
        None => "Entire saved canvas — every node, the workflow instruction and any drawing."
            .to_string(),
        Some(node_id) => match graph.node(node_id) {
            Some(node) if node.kind == NodeKind::Function => {
                let title = node.title.trim();
                let title = if title.is_empty() {
                    "(untitled)"
                } else {
                    title
                };
                format!(
                    "Function \"{title}\" — this node plus all transitive incoming prerequisites."
                )
            }
            Some(node) => {
                let title = node.title.trim();
                let title = if title.is_empty() {
                    "(untitled)"
                } else {
                    title
                };
                format!(
                    "{} \"{title}\" — not a Function target, so this snapshot cannot run.",
                    node.kind.label()
                )
            }
            None => format!("Function target {node_id} — not present in this workflow snapshot."),
        },
    }
}

/// Insert zero-width break opportunities after path separators so a long
/// workspace path wraps inside the narrow facts column without changing a
/// single visible character.
fn display_path(path: &Path) -> String {
    let raw = path.display().to_string();
    let mut out = String::with_capacity(raw.len() + raw.matches(['/', '\\']).count());
    for ch in raw.chars() {
        out.push(ch);
        if ch == '/' || ch == '\\' {
            out.push('\u{200b}');
        }
    }
    out
}

/// Exact description of what is prepended to the compiled workflow prompt.
fn inclusion_note(context_prefix: &str) -> String {
    if context_prefix.is_empty() {
        "Context: no workspace guidance/memory prefix · chat history: none.".to_string()
    } else {
        format!(
            "Context: workspace guidance/memory prefix prepended verbatim once ({} chars) · chat history: none.",
            context_prefix.chars().count()
        )
    }
}

/// Explicit disclosure about what the action transcript stores and what the
/// model reply may still contain. Never promises to censor arbitrary output.
fn transcript_note(has_inputs: bool) -> String {
    if has_inputs {
        "Transcript: input values are sent to the model for this run only and are not saved in this action chat's transcript or follow-up history. The model's reply may still quote your input values or other content it sees; aero cannot censor arbitrary model output.".to_string()
    } else {
        "Transcript: this action chat saves the action summary and literal workflow prompt. The model's reply may still quote workspace text, guidance or other content it sees; aero cannot censor arbitrary model output.".to_string()
    }
}

/// Source- and access-specific tool permission note.
///
/// Build notes match the adapters: Pi/Local and OpenCode run shell commands
/// with the user's privileges and no OS sandbox; Codex uses Codex's
/// `workspace-write` sandbox and never pauses for approval. Ask runs
/// read-only with no shell and no file writes.
fn tools_note(access: Access, source: Source, has_images: bool) -> String {
    match access {
        Access::Ask => match source {
            Source::Pi | Source::Local => {
                "Ask (read-only): only read-only Pi tools are available — no shell commands and no file writes. The workflow cannot create, edit or delete files or change state.".to_string()
            }
            Source::OpenCode => {
                "Ask (read-only): OpenCode's read-only agent denies shell and mutating tools — no shell commands and no file writes. Only read-only workspace inspection is allowed.".to_string()
            }
            Source::OpenAI => {
                "Ask (read-only): Codex runs with read-only sandboxing — no shell commands and no file writes. The workflow cannot create, edit or delete files or change state.".to_string()
            }
        },
        Access::Build => match source {
            Source::Pi | Source::Local => {
                let mut note = "Pi tools enabled: read, bash, edit, write, grep, find, ls. Commands run with your user privileges in the workspace working directory — NOT a sandbox. No per-tool approval is requested.".to_string();
                if has_images && source == Source::Pi {
                    note.push_str(
                        " Image note: attachments are included; Pi default cannot verify image input, so pick an explicit vision-capable Pi model (or a Local vision endpoint) if the run reports images are unsupported.",
                    );
                }
                note
            }
            Source::OpenCode => {
                "OpenCode Build agent enabled with auto-approve and full tool permissions. Commands run with your user privileges in the workspace working directory — NOT a sandbox. No per-tool approval is requested.".to_string()
            }
            Source::OpenAI => {
                "Codex runs with workspace-write sandboxing and never pauses for approval. It can still run commands and change files inside the trusted workspace — review the prompt before running.".to_string()
            }
        },
    }
}

fn format_bytes(bytes: usize) -> String {
    const KIB: f64 = 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{:.1} MiB", bytes as f64 / (KIB * KIB))
    }
}

/// Primary button label. Build always names the one-run authorization; the
/// trailing glyph is a line icon rendered by the button, never label text.
fn primary_label(access: Access, handed_off: bool) -> &'static str {
    match (access, handed_off) {
        (Access::Build, false) => "Authorize & run Build",
        (Access::Build, true) => "Authorized",
        (Access::Ask, false) => "Run Ask (read-only)",
        (Access::Ask, true) => "Handed off",
    }
}

// ---------------------------------------------------------------------------
// Small paint helpers (tokens from aero::design + skin primitives)
// ---------------------------------------------------------------------------

fn solid(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

fn tint(hex: u32, alpha: f32) -> Hsla {
    solid(hex).opacity(alpha)
}

fn mono(cx: &App) -> SharedString {
    cx.theme().mono_font_family.clone()
}

fn ui_font(cx: &App) -> SharedString {
    cx.theme().font_family.clone()
}

/// Rare uppercase mono overline: 11px/15 semibold mono.
fn caps(text: impl Into<SharedString>, color: Hsla, cx: &App) -> Div {
    div()
        .font_family(mono(cx))
        .text_size(px(d::FONT_MIN))
        .line_height(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .child(text.into())
}

/// Sentence-case section heading: 12px/16 semibold UI type.
fn section_heading(text: impl Into<SharedString>, cx: &App) -> Div {
    let text: SharedString = text.into();
    div()
        .min_w(px(0.))
        .truncate()
        .font_family(ui_font(cx))
        .text_size(px(12.))
        .line_height(px(16.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(solid(d::SECONDARY))
        .child(text)
}

fn rule_dark() -> Div {
    div()
        .h(px(1.))
        .w_full()
        .flex_none()
        .bg(solid(d::LINE_SUBTLE))
}

fn keycap(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .flex_none()
        .h(px(20.))
        .px(px(6.))
        .flex()
        .items_center()
        .rounded(px(d::RADIUS_TAG))
        .border_1()
        .border_color(solid(d::LINE))
        .bg(solid(d::RAISED))
        .text_color(solid(d::TERTIARY))
        .font_family(mono(cx))
        .text_size(px(d::FONT_MIN))
        .font_weight(FontWeight::SEMIBOLD)
        .line_height(px(15.))
        .child(text.into())
}

/// Crisp zero-blur outer ring (focus/field emphasis, never elevation).
fn ring_shadow(hex: u32, alpha: f32, spread: f32) -> BoxShadow {
    BoxShadow {
        color: tint(hex, alpha),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(spread),
    }
}

fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

/// 34px primary CTA: single iris fill with explicit disabled tokens and a
/// trailing line icon (ArrowRight, or Check once handed off).
fn cta_button(
    id: &'static str,
    label: &'static str,
    glyph: UiIcon,
    enabled: bool,
    focus_handle: &FocusHandle,
) -> Stateful<Div> {
    let base = div()
        .id(id)
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .h(px(34.))
        .px(px(14.))
        .rounded(px(d::RADIUS_CONTROL))
        .border_1()
        .text_size(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .line_height(px(16.))
        .whitespace_nowrap();
    if !enabled {
        return base
            .bg(solid(d::DISABLED_FILL))
            .border_color(solid(d::DISABLED_BORDER))
            .text_color(solid(d::DISABLED))
            .child(label)
            .child(icon(glyph, 14., solid(d::DISABLED)));
    }
    base.track_focus(focus_handle)
        .bg(solid(d::ACCENT_FILL))
        .border_color(solid(d::ACCENT_FILL))
        .text_color(solid(d::ON_ACCENT))
        .cursor_pointer()
        .hover(|style| {
            style
                .bg(solid(d::ACCENT_FILL_HOVER))
                .border_color(solid(d::ACCENT_FILL_HOVER))
        })
        .active(|style| {
            style
                .bg(solid(d::ACCENT_FILL_PRESSED))
                .border_color(solid(d::ACCENT_FILL_PRESSED))
        })
        .focus(|style| {
            style
                .border_color(solid(d::FOCUS))
                .shadow(vec![ring_shadow(d::FOCUS, 0.28, 2.)])
        })
        .child(label)
        .child(icon(glyph, 14., solid(d::ON_ACCENT)))
}

// ---------------------------------------------------------------------------
// Panel
// ---------------------------------------------------------------------------

/// GPUI function-run form for one saved workflow or function snapshot.
pub struct ActionPanel {
    name: String,
    canvas_name: String,
    target: Option<NodeId>,
    graph: Arc<Graph>,
    access: Access,
    workspace: PathBuf,
    model: Model,
    context_prefix: String,

    parameters: Vec<String>,
    schema_error: Option<String>,
    inputs: Vec<Entity<InputState>>,
    touched: Vec<bool>,
    focused_input: Option<usize>,
    _subscriptions: Vec<Subscription>,

    generation: u64,
    phase: PreparePhase,
    prepared: Option<Prepared>,
    prepared_for: Option<u64>,
    /// Cached prompt and count for the exact preview, computed once when a
    /// preparation finishes rather than cloned/counted every render.
    preview_prompt: SharedString,
    preview_chars: usize,
    preview_images: Vec<PreviewImage>,
    prepare_error: Option<String>,
    prepare_running: bool,
    _task: Option<Task<()>>,

    handed_off: bool,
    dispatch_claimed: bool,
    closed: bool,
    focus_handle: FocusHandle,
    /// Explicit focus handles (all tab stops): Close and Cancel bound the
    /// panel's own focus cycle, and Cancel owns initial focus when the
    /// workflow has no inputs. The primary handle is only rendered as a tab
    /// stop while the CTA is enabled.
    close_focus: FocusHandle,
    cancel_focus: FocusHandle,
    primary_focus: FocusHandle,
    inputs_scroll: ScrollHandle,
    preview_scroll: ScrollHandle,
    images_scroll: ScrollHandle,
}

impl EventEmitter<ActionPanelEvent> for ActionPanel {}

impl ActionPanel {
    /// Build the run form from an immutable snapshot.
    ///
    /// Parameters are read synchronously from the snapshot; the prompt itself
    /// is always resolved with `workflow::prepare` off the UI thread. The first
    /// named input receives focus, or Cancel when the workflow has no inputs.
    pub fn new(spec: ActionSpec, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ActionSpec {
            name,
            canvas_name,
            target,
            graph,
            parameters,
            access,
            workspace,
            model,
            context_prefix,
        } = spec;

        // Parameters were already resolved off-thread for this snapshot; do
        // not repeat the expensive synchronous `workflow::parameters` scan.
        let schema_error: Option<String> = None;

        let mut inputs = Vec::with_capacity(parameters.len());
        let mut subscriptions = Vec::with_capacity(parameters.len());
        for (index, parameter) in parameters.iter().enumerate() {
            let placeholder = field_placeholder(parameter);
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .multi_line(true)
                    .auto_grow(1, MAX_INPUT_ROWS)
                    .placeholder(placeholder)
            });
            let subscription = cx.subscribe(
                &input,
                move |this: &mut ActionPanel, _input, event: &InputEvent, cx| match event {
                    InputEvent::Change => this.input_changed(index, cx),
                    InputEvent::Focus => {
                        this.focused_input = Some(index);
                        cx.notify();
                    }
                    InputEvent::Blur if this.focused_input == Some(index) => {
                        this.focused_input = None;
                        cx.notify();
                    }
                    _ => {}
                },
            );
            inputs.push(input);
            subscriptions.push(subscription);
        }

        let focus_handle = cx.focus_handle();
        let close_focus = cx.focus_handle().tab_stop(true);
        let cancel_focus = cx.focus_handle().tab_stop(true);
        let primary_focus = cx.focus_handle().tab_stop(true);
        let touched = vec![false; parameters.len()];
        let mut panel = Self {
            name,
            canvas_name,
            target,
            graph,
            access,
            workspace,
            model,
            context_prefix,
            parameters,
            schema_error,
            inputs,
            touched,
            focused_input: None,
            _subscriptions: subscriptions,
            generation: 0,
            phase: PreparePhase::Invalid,
            prepared: None,
            prepared_for: None,
            preview_prompt: SharedString::default(),
            preview_chars: 0,
            preview_images: Vec::new(),
            prepare_error: None,
            prepare_running: false,
            _task: None,
            handed_off: false,
            dispatch_claimed: false,
            closed: false,
            focus_handle,
            close_focus,
            cancel_focus,
            primary_focus,
            inputs_scroll: ScrollHandle::new(),
            preview_scroll: ScrollHandle::new(),
            images_scroll: ScrollHandle::new(),
        };

        // Multi-line parameter fields use gpui-component's Input context,
        // where Tab normally indents. While focus is in one of this panel's
        // fields, route plain Tab / Shift+Tab through GPUI's native tab
        // traversal; at the enabled Close/primary boundaries, cycle back to
        // the other end so focus stays in the form instead of walking into the
        // app header. This is scoped to this panel entity, not a global hotkey.
        let weak = cx.weak_entity();
        let tab_scope = cx.intercept_keystrokes(move |event, window, cx| {
            if event.keystroke.key != "tab" {
                return;
            }
            let modifiers = &event.keystroke.modifiers;
            if modifiers.control || modifiers.alt || modifiers.platform {
                return;
            }
            let Some(entity) = weak.upgrade() else {
                return;
            };
            let focused = window.focused(cx);
            let Some(focused) = focused else {
                return;
            };
            enum TabAction {
                Native,
                Focus(FocusHandle),
            }
            let action = {
                let panel = entity.read(cx);
                if panel.closed {
                    return;
                }
                let in_panel_field = focused == panel.focus_handle
                    || panel
                        .inputs
                        .iter()
                        .any(|input| input.read(cx).focus_handle(cx) == focused);
                let ready = panel.can_run(cx);
                if in_panel_field {
                    // Stop the Input context's indent binding; use native
                    // focus traversal so captured fields still insert text.
                    TabAction::Native
                } else if focused == panel.close_focus {
                    if modifiers.shift {
                        TabAction::Focus(if ready {
                            panel.primary_focus.clone()
                        } else {
                            panel.cancel_focus.clone()
                        })
                    } else {
                        return;
                    }
                } else if focused == panel.cancel_focus {
                    if modifiers.shift {
                        return;
                    }
                    TabAction::Focus(if ready {
                        panel.primary_focus.clone()
                    } else {
                        panel.close_focus.clone()
                    })
                } else if focused == panel.primary_focus {
                    if modifiers.shift {
                        return;
                    }
                    TabAction::Focus(panel.close_focus.clone())
                } else {
                    return;
                }
            };
            cx.stop_propagation();
            match action {
                TabAction::Native => {
                    if modifiers.shift {
                        window.focus_prev();
                    } else {
                        window.focus_next();
                    }
                }
                TabAction::Focus(handle) => window.focus(&handle),
            }
        });
        panel._subscriptions.push(tab_scope);

        if let Some(first) = panel.inputs.first() {
            first.update(cx, |input, cx| input.focus(window, cx));
        } else {
            window.focus(&panel.cancel_focus);
        }

        if panel.schema_error.is_none() {
            panel.prepare_if_valid(cx);
        }
        panel
    }

    /// Give keyboard focus to the first named input, or to Cancel when the
    /// workflow has no inputs. Useful when the parent re-shows the panel after
    /// another panel closes.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(first) = self.inputs.first() {
            first.update(cx, |input, cx| input.focus(window, cx));
        } else {
            window.focus(&self.cancel_focus);
        }
    }

    // -- State transitions --------------------------------------------------

    fn current_inputs(&self, cx: &App) -> BTreeMap<String, String> {
        self.parameters
            .iter()
            .zip(self.inputs.iter())
            .map(|(name, input)| (name.clone(), input.read(cx).value().to_string()))
            .collect()
    }

    fn field_results(&self, cx: &App) -> Vec<Result<(), &'static str>> {
        self.inputs
            .iter()
            .map(|input| validate_field_value(input.read(cx).value().as_ref()))
            .collect()
    }

    fn fields_valid(&self, cx: &App) -> bool {
        self.field_results(cx).iter().all(Result::is_ok)
    }

    /// Drop the accepted preparation and every cached preview field.
    fn clear_preview(&mut self) {
        self.prepared = None;
        self.prepared_for = None;
        self.preview_prompt = SharedString::default();
        self.preview_chars = 0;
        self.preview_images.clear();
    }

    /// Bump the generation on every edit so any older off-thread result is
    /// rejected, drop the old preview/authorization, and either prepare the
    /// new valid inputs or show local validation.
    fn input_changed(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        if let Some(touched) = self.touched.get_mut(index) {
            *touched = true;
        }
        self.generation = self.generation.wrapping_add(1);
        self.clear_preview();
        self.prepare_error = None;
        self.handed_off = false;
        self.dispatch_claimed = false;
        self.phase = PreparePhase::Invalid;
        self.preview_scroll.set_offset(point(px(0.), px(0.)));
        self.prepare_if_valid(cx);
    }

    fn prepare_if_valid(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.schema_error.is_some() {
            cx.notify();
            return;
        }
        if !self.fields_valid(cx) {
            self.phase = PreparePhase::Invalid;
            self.clear_preview();
            cx.notify();
            return;
        }
        if self.prepare_running {
            // Coalesce edits while one background preparation is active; its
            // completion will start the latest generation exactly once.
            self.phase = PreparePhase::Preparing;
            cx.notify();
            return;
        }
        self.start_prepare(cx);
    }

    /// Resolve the prompt with `workflow::prepare` on the background executor.
    /// The UI thread only builds the input map and installs the completion.
    /// At most one preparation runs at a time, so rapid parameter edits cannot
    /// stack unbounded image-bearing jobs; the newest edits coalesce.
    fn start_prepare(&mut self, cx: &mut Context<Self>) {
        if self.closed
            || self.schema_error.is_some()
            || self.prepare_running
            || !self.fields_valid(cx)
        {
            return;
        }
        let ticket = PrepareTicket {
            generation: self.generation,
            inputs: self.current_inputs(cx),
        };
        let prepare_inputs = ticket.inputs.clone();
        let graph = Arc::clone(&self.graph);
        let target = self.target;
        let access = self.access;
        let executor = cx.background_executor().clone();

        self.clear_preview();
        self.prepare_error = None;
        self.handed_off = false;
        self.dispatch_claimed = false;
        self.phase = PreparePhase::Preparing;
        self.prepare_running = true;
        self.preview_scroll.set_offset(point(px(0.), px(0.)));

        let task = cx.spawn(async move |this, cx| {
            let result =
                executor
                    .spawn(async move {
                        workflow::prepare(graph.as_ref(), target, &prepare_inputs, access)
                    })
                    .await;
            let _ = this.update(cx, |panel, cx| {
                panel.finish_prepare(ticket, result, cx);
            });
        });
        self._task = Some(task);
        cx.notify();
    }

    fn finish_prepare(
        &mut self,
        ticket: PrepareTicket,
        result: anyhow::Result<Prepared>,
        cx: &mut Context<Self>,
    ) {
        self.prepare_running = false;
        if self.closed {
            return;
        }
        let current_inputs = self.current_inputs(cx);
        if !accepts_prepare_result(&ticket, self.generation, &current_inputs) {
            // The old job completed after edits; run one fresh preparation for
            // the latest valid inputs, or restore local validation.
            self.prepare_if_valid(cx);
            return;
        }
        if self.schema_error.is_some() || !self.fields_valid(cx) {
            self.prepare_if_valid(cx);
            return;
        }
        match result {
            Ok(prepared) => {
                let finalized = finalize_prepared(prepared, &self.context_prefix);
                self.preview_prompt = SharedString::new(finalized.prompt.as_str());
                self.preview_chars = finalized.prompt.chars().count();
                self.preview_images = finalized
                    .images
                    .iter()
                    .map(|image| PreviewImage {
                        name: image.name.clone(),
                        mime: image.mime.clone(),
                        bytes: image.bytes.len(),
                    })
                    .collect();
                self.prepared = Some(finalized);
                self.prepared_for = Some(ticket.generation);
                self.prepare_error = None;
                self.phase = PreparePhase::Ready;
                self.preview_scroll.set_offset(point(px(0.), px(0.)));
                self.images_scroll.set_offset(point(px(0.), px(0.)));
            }
            Err(err) => {
                self.clear_preview();
                self.prepare_error = Some(format!("{err:#}"));
                self.phase = PreparePhase::Failed;
            }
        }
        cx.notify();
    }

    fn can_run(&self, cx: &App) -> bool {
        !self.closed
            && !self.dispatch_claimed
            && self.prepared.is_some()
            && self.prepare_error.is_none()
            && self.schema_error.is_none()
            && run_is_enabled(
                self.schema_error.is_none(),
                self.fields_valid(cx),
                self.phase,
                self.prepared_for,
                self.generation,
                self.handed_off,
            )
    }

    /// Explicit per-run action. For Build this is reachable only from the
    /// “Authorize & run Build” button click; it re-checks every guard at
    /// click time and emits the already-finalized prepared run exactly once.
    /// The prepared payload moves into the event as an `Arc` (no 64 MiB clone).
    fn authorize_and_run(&mut self, cx: &mut Context<Self>) {
        if !self.can_run(cx) {
            return;
        }
        let Some(prepared) = self.prepared.take() else {
            return;
        };
        if self.prepared_for != Some(self.generation) {
            self.prepared = Some(prepared);
            return;
        }
        self.handed_off = true;
        self.dispatch_claimed = false;
        let generation = self.generation;
        cx.emit(ActionPanelEvent::Run {
            prepared: PreparedHandoff::new(prepared),
            generation,
        });
        cx.notify();
    }

    /// Consume the single deferred dispatch authorization for `generation`.
    /// Returns false for a stale edit, a repeated event, or a cancelled panel.
    pub fn claim_dispatch(&mut self, generation: u64) -> bool {
        if !accepts_dispatch(
            self.closed,
            self.handed_off,
            self.dispatch_claimed,
            self.prepared_for,
            self.generation,
            generation,
        ) {
            return false;
        }
        self.dispatch_claimed = true;
        true
    }

    /// Whether the deferred background source check for `generation` may
    /// still launch. Cancel/Escape/close, an input edit, or a repeated
    /// completion invalidates the authorization.
    pub fn dispatch_still_valid(&self, generation: u64) -> bool {
        accepts_dispatch_completion(
            self.closed,
            self.handed_off,
            self.dispatch_claimed,
            self.prepared_for,
            self.generation,
            generation,
        )
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.closed = true;
        self._task = None;
        self.prepare_running = false;
        self.handed_off = false;
        self.dispatch_claimed = false;
        self.clear_preview();
        cx.emit(ActionPanelEvent::Close);
        cx.notify();
    }

    fn on_input_escape(&mut self, _: &InputEscape, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.closed {
            cx.stop_propagation();
        }
        self.cancel(cx);
    }

    fn on_escape_shortcut(
        &mut self,
        _: &EscapeShortcut,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.closed {
            cx.stop_propagation();
        }
        self.cancel(cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key.eq_ignore_ascii_case("escape") {
            if !self.closed {
                cx.stop_propagation();
            }
            self.cancel(cx);
        }
    }

    // -- Rendering ----------------------------------------------------------

    fn header_status(&self, cx: &App) -> (u32, &'static str) {
        if self.schema_error.is_some()
            || self.phase == PreparePhase::Failed
            || self.prepare_error.is_some()
        {
            return (d::DANGER, "Not ready");
        }
        if self.handed_off {
            return match self.access {
                // Build is never shown as green, even after authorization.
                Access::Build => (d::WARNING, "Authorized"),
                Access::Ask => (d::SUCCESS, "Handed off"),
            };
        }
        if self.can_run(cx) {
            return match self.access {
                Access::Build => (d::WARNING, "Ready to authorize"),
                Access::Ask => (d::SUCCESS, "Ready"),
            };
        }
        if self.phase == PreparePhase::Preparing {
            return (d::ACCENT, "Preparing…");
        }
        if !self.fields_valid(cx) {
            return (d::WARNING, "Needs input");
        }
        (d::TERTIARY, "Not sent yet")
    }

    fn render_header(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let kind = if self.target.is_some() {
            "RUN SAVED FUNCTION"
        } else {
            "RUN SAVED WORKFLOW"
        };
        let (dot, status) = self.header_status(cx);
        div()
            .flex_none()
            .h(px(48.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .border_b_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(caps(kind, solid(d::TERTIARY), cx))
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .font_family(ui_font(cx))
                            .text_size(px(18.))
                            .line_height(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .child(self.name.clone()),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .when(compact, |this| this.gap(px(6.)))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(dot))
                            .child(
                                div()
                                    .font_family(mono(cx))
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .line_height(px(15.))
                                    .text_color(solid(d::SECONDARY))
                                    .whitespace_nowrap()
                                    .child(status),
                            ),
                    )
                    .child(
                        skin::icon_button("action-panel-close", UiIcon::Close, Tone::Quiet, true)
                            .track_focus(&self.close_focus)
                            .tooltip(tip("Close (Esc)"))
                            .on_click(
                                cx.listener(|this, _: &ClickEvent, _window, cx| this.cancel(cx)),
                            ),
                    ),
            )
    }

    fn render_fact_row(
        &self,
        label: &'static str,
        value: String,
        value_mono: bool,
        value_color: Hsla,
        cx: &App,
    ) -> Div {
        let mut text = div()
            .w_full()
            .min_w(px(0.))
            .text_size(px(12.5))
            .line_height(px(18.))
            .text_color(value_color)
            .child(value);
        text = if value_mono {
            text.font_family(mono(cx))
                .text_size(px(11.5))
                .line_height(px(17.))
        } else {
            text.font_family(ui_font(cx))
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.))
            .py(px(4.))
            .child(
                div()
                    .w_full()
                    .font_family(ui_font(cx))
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(px(15.))
                    .text_color(solid(d::TERTIARY))
                    .child(label),
            )
            .child(text)
    }

    fn render_facts(&self, cx: &App) -> Div {
        let model_line = format!(
            "{} · {}",
            source_title(&self.model.source),
            model_display_label(&self.model)
        );
        let scope = scope_label(&self.graph, self.target);
        div()
            .flex_none()
            .w_full()
            .flex()
            .flex_col()
            .px(px(12.))
            .pt(px(4.))
            .pb(px(6.))
            .child(self.render_fact_row(
                "Workspace",
                display_path(&self.workspace),
                true,
                solid(d::TEXT),
                cx,
            ))
            .child(rule_dark())
            .child(self.render_fact_row("Model", model_line, false, solid(d::TEXT), cx))
            .child(rule_dark())
            .child(self.render_fact_row(
                "Source canvas",
                self.canvas_name.clone(),
                false,
                solid(d::TEXT),
                cx,
            ))
            .child(rule_dark())
            .child(self.render_fact_row("Scope", scope, false, solid(d::TEXT), cx))
    }

    fn render_input_row(
        &self,
        index: usize,
        results: &[Result<(), &'static str>],
        cx: &App,
    ) -> AnyElement {
        let Some(input) = self.inputs.get(index) else {
            return div().into_any_element();
        };
        let Some(name) = self.parameters.get(index) else {
            return div().into_any_element();
        };
        let value = input.read(cx).value().to_string();
        let touched = self.touched.get(index).copied().unwrap_or(false);
        let error = results
            .get(index)
            .and_then(|result| result.err())
            .filter(|_| touched || !value.trim().is_empty());
        let invalid = error.is_some();
        let focused = self.focused_input == Some(index);
        let blank = value.trim().is_empty();

        let border = if invalid {
            d::DANGER
        } else if focused {
            d::ACCENT_FILL
        } else {
            d::LINE
        };
        let hover_border = if invalid {
            d::DANGER
        } else if focused {
            d::ACCENT_FILL
        } else {
            d::LINE_STRONG
        };
        let (status, status_color) = if invalid {
            ("Needs attention", d::DANGER)
        } else if blank {
            ("Required", d::TERTIARY)
        } else {
            ("Ready", d::SUCCESS)
        };

        let editor = Input::new(input)
            .appearance(false)
            .bordered(false)
            .focus_bordered(false)
            .cleanable(false)
            .text_size(px(13.))
            .line_height(px(18.))
            .text_color(solid(d::TEXT))
            .font_family(ui_font(cx));

        let mut field = div()
            .w_full()
            .min_h(px(32.))
            .flex()
            .flex_col()
            .justify_center()
            .rounded(px(d::RADIUS_CONTROL))
            .border_1()
            .border_color(solid(border))
            .bg(solid(d::SUNKEN))
            .px(px(10.))
            .py(px(5.))
            .hover(move |style| style.border_color(solid(hover_border)));
        if focused {
            field = field.shadow(vec![ring_shadow(d::FOCUS, 0.28, 2.)]);
        }

        let mut row = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .font_family(mono(cx))
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .child(parameter_label(name)),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex_none()
                            .font_family(mono(cx))
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(status_color))
                            .child(status),
                    ),
            )
            .child(field.child(editor));

        if let Some(message) = error {
            row = row.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(6.))
                    .child(div().flex_none().mt(px(1.5)).child(icon(
                        UiIcon::Warning,
                        14.,
                        solid(d::DANGER),
                    )))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .font_family(ui_font(cx))
                            .text_size(px(11.5))
                            .line_height(px(17.))
                            .text_color(solid(d::DANGER))
                            .child(message),
                    ),
            );
        }
        row.into_any_element()
    }

    fn render_input_list(&self, results: &[Result<(), &'static str>], cx: &App) -> Div {
        let rows: Vec<AnyElement> = (0..self.parameters.len())
            .map(|index| self.render_input_row(index, results, cx))
            .collect();
        div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_hidden()
            .child(
                div()
                    .id("action-panel-inputs-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.inputs_scroll)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .pr(px(10.))
                            .pb(px(2.))
                            .children(rows),
                    ),
            )
            .child(div().absolute().inset_0().child(
                Scrollbar::vertical(&self.inputs_scroll).scrollbar_show(ScrollbarShow::Always),
            ))
    }

    fn render_inputs(&self, results: &[Result<(), &'static str>], cx: &App) -> Div {
        let count = self.parameters.len();
        let header = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(section_heading("Inputs", cx))
            .child(
                div()
                    .font_family(mono(cx))
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(px(15.))
                    .text_color(solid(d::TERTIARY))
                    .child(format!(
                        "· {count} {}",
                        if count == 1 { "field" } else { "fields" }
                    )),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .font_family(mono(cx))
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(px(15.))
                    .text_color(solid(d::TERTIARY))
                    .child(if count == 0 {
                        "None required"
                    } else {
                        "All required"
                    }),
            );

        let body: AnyElement = if let Some(error) = &self.schema_error {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(caps("INPUTS UNAVAILABLE", solid(d::DANGER), cx))
                .child(
                    div()
                        .w_full()
                        .font_family(ui_font(cx))
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(solid(d::DANGER))
                        .child(error.clone()),
                )
                .into_any_element()
        } else if count == 0 {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .font_family(ui_font(cx))
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(solid(d::TEXT))
                        .child("No inputs needed."),
                )
                .child(
                    div()
                        .w_full()
                        .font_family(ui_font(cx))
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(solid(d::SECONDARY))
                        .child(
                            "This saved workflow has no {{name}} placeholders. Review the exact prompt and permissions, then run.",
                        ),
                )
                .into_any_element()
        } else {
            self.render_input_list(results, cx).into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .gap(px(8.))
            .px(px(12.))
            .pt(px(10.))
            .pb(px(10.))
            .child(header)
            .child(body)
    }

    fn render_left(&self, results: &[Result<(), &'static str>], compact: bool, cx: &App) -> Div {
        let width = if compact {
            LEFT_COLUMN_W_COMPACT
        } else {
            LEFT_COLUMN_W
        };
        skin::panel()
            .w(px(width))
            .flex_none()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.render_facts(cx))
            .child(rule_dark())
            .child(self.render_inputs(results, cx))
    }

    fn render_tools(&self, cx: &App) -> Div {
        let has_images = self.phase == PreparePhase::Ready && !self.preview_images.is_empty();
        let note = tools_note(self.access, self.model.source, has_images);
        let (band, rule, overline, overline_color, body_color, glyph) = match self.access {
            Access::Build => (
                d::WARNING_SOFT,
                d::WARNING,
                "TOOL PERMISSION · BUILD ACCESS · WORKSPACE WRITES",
                d::WARNING,
                d::TEXT,
                Some(icon(UiIcon::Warning, 16., solid(d::WARNING))),
            ),
            Access::Ask => (
                d::RAISED,
                d::ACCENT,
                "TOOL PERMISSION · ASK ACCESS · READ-ONLY",
                d::ACCENT_TEXT,
                d::SECONDARY,
                None,
            ),
        };
        div()
            .flex_none()
            .w_full()
            .flex()
            .flex_row()
            .rounded(px(8.))
            .bg(solid(band))
            .overflow_hidden()
            .child(div().flex_none().w(px(3.)).bg(solid(rule)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .px(px(12.))
                    .py(px(10.))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .when_some(glyph, |this, glyph| this.child(glyph))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .font_family(mono(cx))
                                    .text_size(px(11.))
                                    .line_height(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(solid(overline_color))
                                    .child(overline),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .font_family(ui_font(cx))
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(solid(body_color))
                            .child(note),
                    ),
            )
    }

    fn render_images(&self, cx: &App) -> Div {
        let (heading, detail, rows): (String, Option<&'static str>, Vec<AnyElement>) = if self.phase
            == PreparePhase::Ready
        {
            let rows: Vec<AnyElement> = self
                .preview_images
                .iter()
                .enumerate()
                .map(|(index, image)| {
                    div()
                        .w_full()
                        .h(px(44.))
                        .px(px(10.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .rounded(px(d::RADIUS_CONTROL))
                        .border_1()
                        .border_color(solid(d::LINE_SUBTLE))
                        .bg(solid(d::RAISED))
                        .child(
                            div()
                                .flex_none()
                                .font_family(mono(cx))
                                .text_size(px(11.))
                                .line_height(px(15.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(solid(d::ACCENT_TEXT))
                                .child(image_reference(index + 1)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .font_family(mono(cx))
                                .text_size(px(11.5))
                                .line_height(px(16.))
                                .text_color(solid(d::TEXT))
                                .child(image.name.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_family(mono(cx))
                                .text_size(px(11.))
                                .line_height(px(15.))
                                .text_color(solid(d::TERTIARY))
                                .whitespace_nowrap()
                                .child(format!("{} · {}", image.mime, format_bytes(image.bytes))),
                        )
                        .into_any_element()
                })
                .collect();
            if rows.is_empty() {
                ("Included images".to_string(), Some("None"), Vec::new())
            } else {
                (
                    format!("Included images · {}", rows.len()),
                    Some("Exact bytes · compiled order"),
                    rows,
                )
            }
        } else {
            ("Included images".to_string(), None, Vec::new())
        };

        let placeholder: Option<&'static str> = if self.phase == PreparePhase::Ready {
            None
        } else if self.schema_error.is_some() {
            Some("Not available until the workflow error is resolved.")
        } else {
            match self.phase {
                PreparePhase::Failed => Some("Not available — the workflow could not be prepared."),
                PreparePhase::Preparing => Some("Resolving attachments off-thread…"),
                PreparePhase::Invalid => Some("Listed once all required inputs are valid."),
                PreparePhase::Ready => None,
            }
        };
        let list: Option<AnyElement> = if let Some(message) = placeholder {
            Some(
                div()
                    .w_full()
                    .font_family(ui_font(cx))
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .text_color(solid(d::TERTIARY))
                    .child(message)
                    .into_any_element(),
            )
        } else if rows.is_empty() {
            None
        } else {
            Some(
                div()
                    .id("action-panel-images-scroll")
                    .relative()
                    .w_full()
                    .max_h(px(IMAGE_LIST_MAX_H))
                    .overflow_y_scroll()
                    .track_scroll(&self.images_scroll)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .pr(px(8.))
                            .children(rows),
                    )
                    .child(
                        div().absolute().inset_0().child(
                            Scrollbar::vertical(&self.images_scroll)
                                .scrollbar_show(ScrollbarShow::Always),
                        ),
                    )
                    .into_any_element(),
            )
        };

        div()
            .flex_none()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(section_heading(heading, cx))
                    .child(div().flex_1())
                    .when_some(detail, |this, detail| {
                        this.child(
                            div()
                                .flex_none()
                                .font_family(mono(cx))
                                .text_size(px(11.))
                                .line_height(px(15.))
                                .text_color(solid(d::TERTIARY))
                                .child(detail),
                        )
                    }),
            )
            .when_some(list, |this, list| this.child(list))
    }

    fn render_preview_body(&self, cx: &App) -> AnyElement {
        if let Some(error) = &self.schema_error {
            return div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(caps("WORKFLOW ERROR", solid(d::DANGER), cx))
                .child(
                    div()
                        .w_full()
                        .font_family(mono(cx))
                        .text_size(px(12.))
                        .line_height(px(19.))
                        .text_color(solid(d::DANGER))
                        .child(error.clone()),
                )
                .into_any_element();
        }
        match self.phase {
            PreparePhase::Ready => {
                if !self.preview_prompt.is_empty() {
                    div()
                        .w_full()
                        .font_family(mono(cx))
                        .text_size(px(12.))
                        .line_height(px(19.))
                        .text_color(solid(d::TEXT))
                        .child(self.preview_prompt.clone())
                        .into_any_element()
                } else {
                    placeholder_note("Waiting for the workflow preview…", cx)
                }
            }
            PreparePhase::Failed => {
                let error = self
                    .prepare_error
                    .as_deref()
                    .unwrap_or("The workflow could not be prepared.");
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(caps("WORKFLOW ERROR", solid(d::DANGER), cx))
                    .child(
                        div()
                            .w_full()
                            .font_family(mono(cx))
                            .text_size(px(12.))
                            .line_height(px(19.))
                            .text_color(solid(d::DANGER))
                            .child(error.to_string()),
                    )
                    .into_any_element()
            }
            PreparePhase::Preparing => placeholder_note(
                "Preparing the exact prompt preview off-thread…\n\nThe final prompt, workspace prefix and attachments will be shown exactly as they will be sent.",
                cx,
            ),
            PreparePhase::Invalid => {
                if self.parameters.is_empty() {
                    placeholder_note("Waiting for the workflow preview…", cx)
                } else {
                    placeholder_note(
                        "Complete every required input to prepare the exact prompt preview.",
                        cx,
                    )
                }
            }
        }
    }

    fn render_preview(&self, cx: &App) -> Div {
        let chars = (self.phase == PreparePhase::Ready).then_some(self.preview_chars);
        let (state_text, state_color) = match chars {
            Some(chars) => (format!("{chars} chars · scroll inside"), d::TERTIARY),
            None if self.schema_error.is_some() || self.phase == PreparePhase::Failed => {
                ("Not available".to_string(), d::DANGER)
            }
            None => match self.phase {
                PreparePhase::Preparing => ("Preparing…".to_string(), d::TERTIARY),
                _ => ("Waiting for inputs".to_string(), d::TERTIARY),
            },
        };

        let header = div()
            .flex_none()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(section_heading("Exact prompt preview — as sent", cx))
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .font_family(mono(cx))
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(solid(state_color))
                    .child(state_text),
            );

        let preview_well = skin::well()
            .flex_1()
            .min_h(px(48.))
            .w_full()
            .rounded(px(8.))
            .overflow_hidden()
            .child(
                div()
                    .relative()
                    .size_full()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .child(
                        div()
                            .id("action-panel-preview-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.preview_scroll)
                            .child(
                                div()
                                    .w_full()
                                    .p(px(10.))
                                    .pr(px(14.))
                                    .child(self.render_preview_body(cx)),
                            ),
                    )
                    .child(
                        div().absolute().inset_0().child(
                            Scrollbar::vertical(&self.preview_scroll)
                                .scrollbar_show(ScrollbarShow::Always),
                        ),
                    ),
            );

        div()
            .flex_1()
            .min_h(px(0.))
            .min_w(px(0.))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(header)
            .child(self.render_images(cx))
            .child(preview_well)
    }

    fn render_right(&self, cx: &App) -> Div {
        let inclusion = div()
            .w_full()
            .font_family(ui_font(cx))
            .text_size(px(11.5))
            .line_height(px(17.))
            .text_color(solid(d::SECONDARY))
            .child(inclusion_note(&self.context_prefix));
        let transcript = div()
            .w_full()
            .font_family(ui_font(cx))
            .text_size(px(11.5))
            .line_height(px(17.))
            .text_color(solid(d::SECONDARY))
            .child(transcript_note(!self.parameters.is_empty()));

        // Right pane matches the left: matte panel, 1px hairline, radius 10.
        // The pane keeps a definite height: the prompt well flexes and scrolls
        // internally with an always-visible scrollbar, while the capability
        // band/warnings and the disclosure notes stay laid out below it and
        // remain visible at 980x624 instead of being pushed past the panel.
        skin::panel()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .gap(px(8.))
                    .p(px(12.))
                    .child(self.render_tools(cx))
                    .child(self.render_preview(cx))
                    .child(
                        div()
                            .flex_none()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(inclusion)
                            .child(transcript),
                    ),
            )
    }

    fn footer_state(&self, results: &[Result<(), &'static str>], cx: &App) -> (u32, u32, String) {
        if self.schema_error.is_some() {
            return (
                d::DANGER,
                d::DANGER,
                "Not ready — this saved workflow snapshot has an error.".to_string(),
            );
        }
        if self.phase == PreparePhase::Failed || self.prepare_error.is_some() {
            return (
                d::DANGER,
                d::DANGER,
                "Not ready — the workflow could not be prepared.".to_string(),
            );
        }
        let invalid = results.iter().filter(|result| result.is_err()).count();
        if invalid > 0 {
            return (
                d::WARNING,
                d::WARNING,
                if invalid == 1 {
                    "1 input still needs a valid value.".to_string()
                } else {
                    format!("{invalid} inputs still need valid values.")
                },
            );
        }
        match self.phase {
            PreparePhase::Preparing => (
                d::ACCENT,
                d::SECONDARY,
                "Preparing the exact prompt preview off-thread…".to_string(),
            ),
            PreparePhase::Ready if self.handed_off => (
                // Build is never green: its authorization cue stays amber.
                if self.access == Access::Build {
                    d::WARNING
                } else {
                    d::SUCCESS
                },
                d::SECONDARY,
                match self.access {
                    Access::Build => "Authorized for this run — handing off to aero.".to_string(),
                    Access::Ask => "Handed off — starting read-only Ask.".to_string(),
                },
            ),
            PreparePhase::Ready if self.can_run(cx) => (
                if self.access == Access::Build {
                    d::WARNING
                } else {
                    d::SUCCESS
                },
                d::SECONDARY,
                match self.access {
                    Access::Build => {
                        "Ready — nothing runs until you press Authorize & run Build.".to_string()
                    }
                    Access::Ask => "Ready — nothing runs until you press Run Ask.".to_string(),
                },
            ),
            _ => (
                d::TERTIARY,
                d::SECONDARY,
                "Not ready to run yet.".to_string(),
            ),
        }
    }

    fn render_footer(
        &self,
        results: &[Result<(), &'static str>],
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let (dot, note_color, note) = self.footer_state(results, cx);
        let ready = self.can_run(cx);
        let label = primary_label(self.access, self.handed_off);
        let glyph = if self.handed_off {
            UiIcon::Check
        } else {
            UiIcon::ArrowRight
        };
        let primary_id = match self.access {
            Access::Build => "action-panel-authorize-build",
            Access::Ask => "action-panel-run-ask",
        };

        let cancel = skin::button("action-panel-cancel", "Cancel", Tone::Secondary)
            .track_focus(&self.cancel_focus)
            .h(px(32.))
            .px(px(14.))
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| this.cancel(cx)));

        let primary = cta_button(primary_id, label, glyph, ready, &self.primary_focus);
        let primary = if ready {
            primary.on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.authorize_and_run(cx);
            }))
        } else {
            primary
        };

        div()
            .flex_none()
            .h(px(if compact { 44. } else { 48. }))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .border_t_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.))
                    .child(skin::led(dot))
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .font_family(ui_font(cx))
                            .text_size(px(11.5))
                            .line_height(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(solid(note_color))
                            .child(note),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(keycap("Esc", cx))
                    .child(cancel)
                    .child(primary),
            )
    }
}

fn placeholder_note(text: &'static str, cx: &App) -> AnyElement {
    div()
        .w_full()
        .font_family(ui_font(cx))
        .text_size(px(12.))
        .line_height(px(18.))
        .text_color(solid(d::TERTIARY))
        .child(text)
        .into_any_element()
}

impl Render for ActionPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let results = self.field_results(cx);
        let compact = f32::from(window.viewport_size().width) < d::COMPACT_WIDTH;
        // Viewport gutters match the Graph tab (16/12px sides, 12/10px top,
        // 8px bottom). Header 48 + footer 48/44 + two 5/4px gaps leave the
        // body at 632px (1320x860) and 440px (980x660), shrinking with the
        // window while the footer stays pinned.
        let column_gap = if compact { 10. } else { 14. };
        let gutter_x = if compact { 12. } else { 16. };
        let gutter_top = if compact { 10. } else { 12. };
        let row_gap = if compact { 4. } else { 5. };

        skin::shell()
            .relative()
            .size_full()
            .min_h(px(0.))
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(px(row_gap))
            .px(px(gutter_x))
            .pt(px(gutter_top))
            .pb(px(8.))
            .font_family(ui_font(cx))
            .key_context("ActionPanel")
            .on_action(cx.listener(Self::on_input_escape))
            .on_action(cx.listener(Self::on_escape_shortcut))
            .on_key_down(cx.listener(Self::on_key_down))
            // Invisible focus anchor, like the app shell: lets Escape work
            // from the panel itself for zero-input workflows without an
            // ancestor focus target swallowing clicks aimed at inputs.
            .child(
                div()
                    .track_focus(&self.focus_handle)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .size(px(1.))
                    .opacity(0.),
            )
            .child(self.render_header(compact, cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .gap(px(column_gap))
                    .overflow_hidden()
                    .child(self.render_left(&results, compact, cx))
                    .child(self.render_right(cx)),
            )
            .child(self.render_footer(&results, compact, cx))
    }
}

// ---------------------------------------------------------------------------
// Focused tests for the pure run-form logic
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Graph;
    use aero::workflow::prepare;

    fn prepared_with_params() -> (Graph, NodeId, Prepared) {
        let mut graph = Graph::new();
        let target = graph
            .add_node(
                NodeKind::Function,
                "Write {{topic}}",
                "Produce a {{topic}} for {{audience}}.",
                0.0,
                0.0,
            )
            .unwrap();
        let mut inputs = BTreeMap::new();
        inputs.insert("topic".to_string(), "release note".to_string());
        inputs.insert("audience".to_string(), "the team".to_string());
        let prepared = prepare(&graph, Some(target), &inputs, Access::Build).unwrap();
        (graph, target, prepared)
    }

    fn input_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn context_prefix_is_prepended_verbatim_exactly_once() {
        let (graph, target, prepared) = prepared_with_params();
        let original_prompt = prepared.prompt.clone();
        assert!(original_prompt.starts_with("# Workflow run"));
        assert!(!original_prompt.contains("WORKSPACE GUIDANCE"));
        let _ = (graph, target);

        let prefix = "WORKSPACE GUIDANCE\nMemory: keep it short.\n";
        let finalized = finalize_prepared(prepared.clone(), prefix);
        assert_eq!(finalized.prompt, format!("{prefix}{original_prompt}"));
        assert!(finalized.prompt.starts_with(prefix));
        assert_eq!(finalized.prompt.matches(prefix).count(), 1);
        // Attachments and node count survive prefixing unchanged.
        assert_eq!(finalized.images, prepared.images);
        assert_eq!(finalized.node_count, prepared.node_count);

        // The Run event carries a one-shot handoff: cloning the event only
        // clones the handle, and taking the payload moves it without cloning.
        let prompt_ptr = finalized.prompt.as_ptr();
        let image_ptr = finalized.images.first().map(|image| image.bytes.as_ptr());
        let event = ActionPanelEvent::Run {
            prepared: PreparedHandoff::new(finalized),
            generation: 9,
        };
        let cloned_event = event.clone();
        assert_eq!(event, cloned_event);
        match event {
            ActionPanelEvent::Run {
                prepared: handoff,
                generation,
            } => {
                assert_eq!(generation, 9);
                let emitted = handoff.take().expect("take prepared once");
                assert_eq!(emitted.prompt.as_ptr(), prompt_ptr);
                assert_eq!(
                    emitted.images.first().map(|image| image.bytes.as_ptr()),
                    image_ptr
                );
                assert_eq!(emitted.prompt.matches(prefix).count(), 1);
                assert_eq!(emitted.prompt, format!("{prefix}{original_prompt}"));
                assert!(handoff.take().is_none(), "handoff is one-shot");
            }
            ActionPanelEvent::Close => panic!("expected Run"),
        }
        drop(cloned_event);

        // No separator or whitespace is inserted or trimmed.
        let exact = finalize_prepared(prepared.clone(), "  leading without newline");
        assert_eq!(
            exact.prompt,
            format!("  leading without newline{original_prompt}")
        );

        // An empty prefix leaves the compiled prompt byte-for-byte unchanged.
        let empty = finalize_prepared(prepared.clone(), "");
        assert_eq!(empty.prompt, original_prompt);
    }

    #[test]
    fn edited_inputs_reject_stale_off_thread_results() {
        let ticket = PrepareTicket {
            generation: 7,
            inputs: input_map(&[("topic", "release note"), ("audience", "team")]),
        };
        let same = input_map(&[("topic", "release note"), ("audience", "team")]);
        assert!(accepts_prepare_result(&ticket, 7, &same));

        // Any edit advances the generation, even if the text returns to the
        // old value; an older completion can never be shown or emitted.
        assert!(!accepts_prepare_result(&ticket, 8, &same));

        // A different live input map is rejected even if the generation
        // happened to match (for example a missed notification).
        let edited = input_map(&[("topic", "edited"), ("audience", "team")]);
        assert!(!accepts_prepare_result(&ticket, 7, &edited));
        let extra = input_map(&[("topic", "release note"), ("audience", "team"), ("x", "y")]);
        assert!(!accepts_prepare_result(&ticket, 7, &extra));
        let missing = input_map(&[("topic", "release note")]);
        assert!(!accepts_prepare_result(&ticket, 7, &missing));
    }

    #[test]
    fn field_validation_matches_workflow_prepare_rules() {
        assert_eq!(validate_field_value("concise"), Ok(()));
        assert_eq!(validate_field_value("  padded  "), Ok(()));
        assert_eq!(validate_field_value("line one\nline two"), Ok(()));

        let blank = validate_field_value("  \n\t").unwrap_err();
        assert!(blank.contains("non-blank"), "{blank}");
        let empty = validate_field_value("").unwrap_err();
        assert!(empty.contains("Required"), "{empty}");
        let nul = validate_field_value("a\0b").unwrap_err();
        assert!(nul.contains("NUL"), "{nul}");

        // The panel's labels and placeholders name the exact parameter token.
        assert_eq!(parameter_label("audience"), "{{audience}}");
        assert_eq!(
            field_placeholder("audience"),
            "Enter a value for {{audience}}…"
        );
        assert_eq!(image_reference(3), "{{image:3}}");
    }

    #[test]
    fn dispatch_requires_the_same_fresh_authorization_once() {
        assert!(accepts_dispatch(false, true, false, Some(4), 4, 4));
        // Repeated dispatch for the same authorization.
        assert!(!accepts_dispatch(true, true, false, Some(4), 4, 4));
        // Already claimed once.
        assert!(!accepts_dispatch(false, true, true, Some(4), 4, 4));
        // Cancelled or not yet authorized.
        assert!(!accepts_dispatch(true, true, false, Some(4), 4, 4));
        assert!(!accepts_dispatch(false, false, false, Some(4), 4, 4));
        // Input edited after authorization: generation moved on, and the old
        // generation is no longer prepared.
        assert!(!accepts_dispatch(false, true, false, Some(4), 5, 4));
        assert!(!accepts_dispatch(false, true, false, None, 4, 4));
        // Event from an older generation.
        assert!(!accepts_dispatch(false, true, false, Some(4), 4, 3));
    }

    #[test]
    fn dispatch_completion_requires_the_unchanged_claimed_authorization() {
        assert!(accepts_dispatch_completion(
            false,
            true,
            true,
            Some(4),
            4,
            4
        ));
        // Cancelled/closed or never handed off/claimed.
        assert!(!accepts_dispatch_completion(
            true,
            true,
            true,
            Some(4),
            4,
            4
        ));
        assert!(!accepts_dispatch_completion(
            false,
            false,
            true,
            Some(4),
            4,
            4
        ));
        assert!(!accepts_dispatch_completion(
            false,
            true,
            false,
            Some(4),
            4,
            4
        ));
        // Input edited after the click invalidates the authorization.
        assert!(!accepts_dispatch_completion(
            false,
            true,
            true,
            Some(4),
            5,
            4
        ));
        assert!(!accepts_dispatch_completion(false, true, true, None, 4, 4));
        // A stale/repeated completion for another generation is rejected.
        assert!(!accepts_dispatch_completion(
            false,
            true,
            true,
            Some(4),
            4,
            3
        ));
        assert!(!accepts_dispatch_completion(
            false,
            true,
            true,
            Some(5),
            5,
            4
        ));
    }

    #[test]
    fn transcript_note_discloses_possible_output_quoting_without_censorship_promise() {
        for has_inputs in [true, false] {
            let note = transcript_note(has_inputs);
            assert!(note.contains("Transcript:"), "{note}");
            assert!(note.contains("reply may still quote"), "{note}");
            assert!(
                note.contains("cannot censor arbitrary model output"),
                "{note}"
            );
            assert!(!note.contains("will be censored"), "{note}");
        }
        let with_inputs = transcript_note(true);
        assert!(with_inputs.contains("input values"), "{with_inputs}");
        assert!(with_inputs.contains("not saved"), "{with_inputs}");
        assert!(with_inputs.contains("follow-up history"), "{with_inputs}");
    }

    #[test]
    fn run_gate_requires_fresh_ready_preparation_and_no_handoff() {
        assert!(run_is_enabled(
            true,
            true,
            PreparePhase::Ready,
            Some(4),
            4,
            false
        ));
        // Missing schema, invalid fields, pending/failed prep, stale prepared
        // generation, or an already handed-off panel all disable the button.
        assert!(!run_is_enabled(
            false,
            true,
            PreparePhase::Ready,
            Some(4),
            4,
            false
        ));
        assert!(!run_is_enabled(
            true,
            false,
            PreparePhase::Ready,
            Some(4),
            4,
            false
        ));
        assert!(!run_is_enabled(
            true,
            true,
            PreparePhase::Preparing,
            Some(4),
            4,
            false
        ));
        assert!(!run_is_enabled(
            true,
            true,
            PreparePhase::Failed,
            Some(4),
            4,
            false
        ));
        assert!(!run_is_enabled(
            true,
            true,
            PreparePhase::Ready,
            Some(3),
            4,
            false
        ));
        assert!(!run_is_enabled(
            true,
            true,
            PreparePhase::Ready,
            None,
            4,
            false
        ));
        assert!(!run_is_enabled(
            true,
            true,
            PreparePhase::Ready,
            Some(4),
            4,
            true
        ));

        // Build's primary action explicitly names per-run authorization, and
        // Ask's names its read-only nature. Handed-off labels do not invite a
        // second click.
        assert!(primary_label(Access::Build, false).contains("Authorize"));
        assert!(primary_label(Access::Build, false).contains("Build"));
        assert!(primary_label(Access::Ask, false).contains("read-only"));
        assert_ne!(
            primary_label(Access::Build, false),
            primary_label(Access::Ask, false)
        );
        assert!(!primary_label(Access::Build, true).contains('▸'));
        assert!(!primary_label(Access::Ask, true).contains('▸'));
    }

    #[test]
    fn tool_notes_are_source_and_access_specific() {
        let opencode = tools_note(Access::Build, Source::OpenCode, false);
        assert!(opencode.contains("OpenCode"), "{opencode}");
        assert!(opencode.contains("auto-approve"), "{opencode}");
        assert!(opencode.contains("NOT a sandbox"), "{opencode}");
        assert!(opencode.contains("No per-tool approval"), "{opencode}");

        for source in [Source::Pi, Source::Local] {
            let pi = tools_note(Access::Build, source, false);
            assert!(pi.contains("Pi tools enabled"), "{pi}");
            assert!(pi.contains("bash"), "{pi}");
            assert!(pi.contains("NOT a sandbox"), "{pi}");
            assert!(pi.contains("No per-tool approval"), "{pi}");
            assert!(!pi.contains("Image note"), "{pi}");
        }

        let pi_with_images = tools_note(Access::Build, Source::Pi, true);
        assert!(pi_with_images.contains("Image note"), "{pi_with_images}");
        assert!(
            pi_with_images.contains("vision-capable"),
            "{pi_with_images}"
        );
        let opencode_with_images = tools_note(Access::Build, Source::OpenCode, true);
        assert!(!opencode_with_images.contains("Image note"));

        let codex = tools_note(Access::Build, Source::OpenAI, true);
        assert!(codex.contains("Codex"), "{codex}");
        assert!(codex.contains("workspace-write"), "{codex}");
        assert!(codex.contains("never pauses for approval"), "{codex}");
        assert!(codex.contains("inside the trusted workspace"), "{codex}");
        assert!(!codex.contains("NOT a sandbox"), "{codex}");
        assert!(!codex.contains("Image note"), "{codex}");

        for source in [Source::Pi, Source::Local, Source::OpenCode, Source::OpenAI] {
            let ask = tools_note(Access::Ask, source, true);
            assert!(ask.contains("read-only"), "{source:?}: {ask}");
            assert!(ask.contains("no shell"), "{source:?}: {ask}");
            assert!(ask.contains("no file writes"), "{source:?}: {ask}");
            assert!(!ask.contains("auto-approve"), "{source:?}: {ask}");
            assert!(!ask.contains("workspace-write"), "{source:?}: {ask}");
        }
    }

    #[test]
    fn facts_and_inclusion_notes_reflect_the_snapshot() {
        let (graph, target, prepared) = prepared_with_params();
        let function_scope = scope_label(&graph, Some(target));
        assert!(function_scope.contains("Function"), "{function_scope}");
        assert!(
            function_scope.contains("Write {{topic}}"),
            "{function_scope}"
        );
        assert!(
            function_scope.contains("transitive incoming prerequisites"),
            "{function_scope}"
        );

        let canvas_scope = scope_label(&graph, None);
        assert!(
            canvas_scope.contains("Entire saved canvas"),
            "{canvas_scope}"
        );

        let missing = uuid::Uuid::new_v4();
        let missing_scope = scope_label(&graph, Some(missing));
        assert!(missing_scope.contains("not present"), "{missing_scope}");

        let model = |source, id: &str, label: &str| Model {
            source,
            id: id.to_string(),
            label: label.to_string(),
        };
        assert_eq!(
            model_display_label(&model(Source::Pi, "id", "Pretty")),
            "Pretty"
        );
        assert_eq!(
            model_display_label(&model(Source::OpenCode, "id-only", "  ")),
            "id-only"
        );
        assert_eq!(
            model_display_label(&model(Source::Pi, "", "")),
            "Pi default"
        );
        assert_eq!(source_title(&Source::OpenAI), "OpenAI");
        assert_eq!(source_title(&Source::Local), "Local endpoint");

        let with_prefix = inclusion_note("abc");
        assert!(with_prefix.contains("3 chars"), "{with_prefix}");
        assert!(with_prefix.contains("chat history: none"), "{with_prefix}");
        let without_prefix = inclusion_note("");
        assert!(
            without_prefix.contains("no workspace guidance/memory prefix"),
            "{without_prefix}"
        );
        assert!(
            without_prefix.contains("chat history: none"),
            "{without_prefix}"
        );

        // The finalized preview is the exact text the Run event carries.
        let original_chars = prepared.prompt.chars().count();
        let finalized = finalize_prepared(prepared, "PREFIX\n");
        assert_eq!(
            finalized.prompt.chars().count(),
            "PREFIX\n".chars().count() + original_chars
        );
        assert_eq!(
            display_path(Path::new("/home/a b/project")),
            "/\u{200b}home/\u{200b}a b/\u{200b}project"
        );
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KiB");
    }
}
