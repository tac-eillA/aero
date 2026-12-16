//! Workspace canvas rail: compact vertical tabs for named graph canvases and
//! a workspace-wide list of pinned, reusable actions.
//!
//! [`Rail`] is a self-contained GPUI entity that can be placed to the left of
//! the editor. It never persists anything and never owns the active graph, the
//! book, or a run: the parent hands it a [`CanvasBook`] and the active
//! [`Graph`] through [`Rail::new`] and [`Rail::sync`], and receives every user
//! intent as a [`RailEvent`]. The rail keeps only the small slice it renders
//! (canvas ids/names, action metadata, Function ids/titles and node counts)
//! plus its own UI state (collapsed flag, scroll handles, the open dialog and
//! its name field).
//!
//! Parent contract:
//!
//! * Handle every [`RailEvent`] (persist, switch canvas, run the action, show
//!   run results) and then call [`Rail::sync`] so the rail reflects the new
//!   state.
//! * [`RailEvent::Run`] and [`RailEvent::Unpin`] carry the `SavedAction::id`.
//! * [`RailEvent::Pin`] applies to the active canvas at the time it is
//!   emitted; `node_id: None` pins the whole workflow and `Some(id)` pins one
//!   Function node.
//! * Give the rail full height (`h_full()`) in a flex row; it sizes its own
//!   width (`178px` expanded, `42px` collapsed).
//!
//! Dialogs are real, focusable overlays (create/rename/duplicate canvas, pin
//! an action, confirm delete) rendered as deferred window-level surfaces, so
//! they are never clipped by the narrow rail or by ancestor overflow. The
//! name field is a gpui-component [`Input`].

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AnyView, App, AppContext as _, Background, BoxShadow, ClickEvent, Context, Div,
    ElementId, Entity, EventEmitter, Focusable as _, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Pixels, Render, ScrollHandle,
    SharedString, Size, Stateful, StatefulInteractiveElement as _, Styled, Subscription, Window,
    anchored, deferred, div, linear_color_stop, linear_gradient, point, px, relative, rgb,
};
use gpui_component::ActiveTheme as _;
use gpui_component::input::{Escape as InputEscape, Input, InputEvent, InputState};
use gpui_component::scroll::{Scrollbar, ScrollbarShow};
use gpui_component::tooltip::Tooltip;
use uuid::Uuid;

use crate::graph::{Graph, NodeId, NodeKind};
use crate::skin::{self, Tone};
use aero::canvases::CanvasBook;

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

/// Expanded rail width in logical pixels.
pub const EXPANDED_WIDTH: f32 = 178.0;
/// Collapsed rail width in logical pixels.
pub const COLLAPSED_WIDTH: f32 = 42.0;

/// Height of the chrome cap that holds the collapse / expand key.
const CAP_HEIGHT: f32 = 30.0;
/// Height of a bay's section header row (holds the `+ Add` / `+ Pin` key).
const BAY_HEADER_HEIGHT: f32 = 28.0;
/// Height of the active canvas tab.
const TAB_ACTIVE_HEIGHT: f32 = 40.0;
/// Height of an inactive canvas tab.
const TAB_IDLE_HEIGHT: f32 = 36.0;
/// Vertical gap between canvas tabs.
const TAB_GAP: f32 = 3.0;
/// Height of one pinned-action row.
const ACTION_ROW_HEIGHT: f32 = 44.0;
/// Vertical gap between pinned-action rows.
const ACTION_ROW_GAP: f32 = 4.0;
/// Height of the per-canvas manage keys (Rename / Duplicate / Delete).
const MANAGE_KEY_HEIGHT: f32 = 26.0;
/// Side length of a collapsed canvas tile.
const MINI_TAB_SIZE: f32 = 34.0;
/// Height of a collapsed action key.
const MINI_RUN_HEIGHT: f32 = 28.0;

// Expanded-width layout arithmetic. The rail owns its width, so the text
// columns have deterministic widths; giving the truncating text an explicit
// width is what makes GPUI truncate with an ellipsis reliably.
/// Horizontal padding inside the rail casing (expanded).
const BODY_PAD: f32 = 5.0;
/// Padding inside a dark bay well.
const BAY_PAD: f32 = 4.0;
/// Right padding on a scrolling list (leaves the overlay scrollbar room).
const LIST_PR: f32 = 3.0;
/// Inner width of a bay (inside casing, well border and bay padding).
const BAY_INNER_WIDTH: f32 = EXPANDED_WIDTH - 2.0 - 2.0 * BODY_PAD - 2.0 - 2.0 * BAY_PAD;
/// Width of a canvas tab / action row inside its scrolling list.
const ROW_WIDTH: f32 = BAY_INNER_WIDTH - LIST_PR;
/// Horizontal padding inside a canvas tab.
const TAB_PAD_X: f32 = 7.0;
/// Gap between a tab's pip and its text column.
const TAB_PIP_GAP: f32 = 6.0;
/// Width available to a tab's name and meta lines.
const TAB_TEXT_WIDTH: f32 = ROW_WIDTH - 2.0 - 2.0 * TAB_PAD_X - 8.0 - TAB_PIP_GAP;
/// Horizontal padding inside an action row.
const ACTION_PAD_X: f32 = 2.0;
/// Gap between an action row's run key, text and unpin key.
const ACTION_GAP: f32 = 4.0;
/// Width of an action row's square transport key.
const RUN_KEY_WIDTH: f32 = 28.0;
/// Width of the unpin key.
const UNPIN_WIDTH: f32 = 24.0;
/// Width available to an action's name and its meta line.
const ACTION_TEXT_WIDTH: f32 =
    ROW_WIDTH - 2.0 - 2.0 * ACTION_PAD_X - RUN_KEY_WIDTH - UNPIN_WIDTH - 2.0 * ACTION_GAP;
/// Fixed width of the ASK / BUILD chip so meta text truncates consistently.
const META_CHIP_WIDTH: f32 = 30.0;

// ---------------------------------------------------------------------------
// Local ink derived from the shared skin palette
// ---------------------------------------------------------------------------

/// Longest canvas or action name accepted by the canvas book. Validated here
/// too so over-long names produce an inline field error instead of a silently
/// rejected parent operation.
const MAX_NAME_CHARS: usize = 80;

/// Error text on dark LCD glass.
const ALERT_ON_DARK: u32 = 0xFFB4AA;
/// Error field rim and destructive hover accent.
const ALERT_BORDER: u32 = 0xFF8A80;
/// Destructive fill used by the delete confirmation and the delete key hover.
const DANGER_RED: u32 = 0xC9453B;
/// Destructive key lens for the delete confirmation header.
const DANGER_LED: u32 = 0xFF6A5A;
/// Amber "explicit authorization" ink for the Build permission warning.
const WARN: u32 = 0xF2B84B;
/// Warm text on dark glass for the Build warning.
const WARN_ON_DARK: u32 = 0xFFE2A8;

// ---------------------------------------------------------------------------
// Public events
// ---------------------------------------------------------------------------

/// A modal canvas/action dialog the rail is asking its parent to open.
///
/// The rail never opens these dialogs on its own: the parent is the
/// authority on whether the app is busy (picker, preview, run, modal, ...),
/// so a click on a rail action while busy can never create a dialog over an
/// active workflow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailDialogRequest {
    CreateCanvas,
    RenameCanvas,
    DuplicateCanvas,
    DeleteCanvas,
    PinAction,
}

/// Every user intent the rail can produce. The parent applies it (persist,
/// switch, run, report) and calls [`Rail::sync`] afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RailEvent {
    /// Switch the workspace to the canvas with this id.
    Select(Uuid),
    /// Create a new canvas with this (trimmed, non-empty) name.
    Create(String),
    /// Rename the canvas `id` to the new (trimmed, non-empty) name.
    Rename(Uuid, String),
    /// Duplicate the canvas `id` into a new canvas with this name.
    Duplicate(Uuid, String),
    /// Delete the canvas `id`. Never emitted when it is the last canvas.
    Delete(Uuid),
    /// Pin a reusable action on the currently active canvas. `node_id: None`
    /// pins the whole workflow; `Some(id)` pins one Function node.
    Pin {
        name: String,
        node_id: Option<NodeId>,
        build: bool,
    },
    /// Remove the pinned action with this `SavedAction::id`.
    Unpin(Uuid),
    /// Run the pinned action with this `SavedAction::id`.
    Run(Uuid),
    /// The user asked to open a modal canvas/action dialog. The parent checks
    /// its busy locks and opens it via [`Rail::open_requested`] if allowed.
    DialogRequest(RailDialogRequest),
    /// The rail's dialog overlay opened (`true`) or closed (`false`). The
    /// parent mirrors this explicit state without reading a leased rail entity.
    DialogChanged(bool),
}

// ---------------------------------------------------------------------------
// Snapshots (never the whole graph)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct CanvasSummary {
    id: Uuid,
    name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActionSummary {
    id: Uuid,
    canvas_id: Uuid,
    node_id: Option<NodeId>,
    name: String,
    build: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FunctionSummary {
    id: NodeId,
    title: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NodeCounts {
    functions: usize,
    systems: usize,
    notes: usize,
}

impl NodeCounts {
    fn total(self) -> usize {
        self.functions + self.systems + self.notes
    }
}

/// The minimal slice of `CanvasBook` + active `Graph` the rail renders.
struct Snapshot {
    canvases: Vec<CanvasSummary>,
    active_id: Uuid,
    actions: Vec<ActionSummary>,
    functions: Vec<FunctionSummary>,
    counts: NodeCounts,
}

impl Snapshot {
    fn take(book: &CanvasBook, graph: &Graph) -> Self {
        let active = book.active();
        let mut canvases: Vec<CanvasSummary> = book
            .canvases()
            .iter()
            .map(|canvas| CanvasSummary {
                id: canvas.id,
                name: canvas.name.clone(),
            })
            .collect();
        // Be defensive if a book ever reports an active canvas outside its
        // list: the active tab must always be renderable.
        if !canvases.iter().any(|canvas| canvas.id == active.id) {
            canvases.push(CanvasSummary {
                id: active.id,
                name: active.name.clone(),
            });
        }

        let actions = book
            .actions()
            .iter()
            .map(|action| ActionSummary {
                id: action.id,
                canvas_id: action.canvas_id,
                node_id: action.node_id,
                name: action.name.clone(),
                build: action.build,
            })
            .collect();

        let mut functions = Vec::new();
        let mut counts = NodeCounts::default();
        for node in graph.nodes() {
            match node.kind {
                NodeKind::Function => {
                    counts.functions += 1;
                    functions.push(FunctionSummary {
                        id: node.id,
                        title: node.title.clone(),
                    });
                }
                NodeKind::System => counts.systems += 1,
                NodeKind::Note => counts.notes += 1,
            }
        }

        Self {
            canvases,
            active_id: active.id,
            actions,
            functions,
            counts,
        }
    }
}

// ---------------------------------------------------------------------------
// Dialog state
// ---------------------------------------------------------------------------

/// Which graph slice a pinned action targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinScope {
    /// Whole active canvas (`node_id = None`).
    Whole,
    /// One Function node plus its prerequisites (`node_id = Some(id)`).
    Function(NodeId),
}

struct PinState {
    /// Active canvas the dialog was opened for. The dialog closes if the
    /// parent switches canvases while it is open.
    canvas_id: Uuid,
    scope: PinScope,
    build: bool,
    /// Once the user edits the action name, switching scope no longer
    /// overwrites it with the default suggestion.
    name_touched: bool,
    error: Option<String>,
}

enum Dialog {
    CreateCanvas {
        error: Option<String>,
    },
    RenameCanvas {
        canvas_id: Uuid,
        error: Option<String>,
    },
    DuplicateCanvas {
        canvas_id: Uuid,
        error: Option<String>,
    },
    PinAction(PinState),
    ConfirmDelete {
        canvas_id: Uuid,
        /// Latest name from the book, kept fresh by [`Rail::sync`].
        name: String,
        error: Option<String>,
    },
}

impl Dialog {
    fn is_text_form(&self) -> bool {
        !matches!(self, Dialog::ConfirmDelete { .. })
    }
}

// ---------------------------------------------------------------------------
// Rail entity
// ---------------------------------------------------------------------------

/// Vertical workspace rail: canvas tabs on top, pinned actions below.
pub struct Rail {
    // Snapshot of parent state.
    canvases: Vec<CanvasSummary>,
    active_id: Option<Uuid>,
    actions: Vec<ActionSummary>,
    functions: Vec<FunctionSummary>,
    counts: NodeCounts,

    // UI-only state.
    collapsed: bool,
    dialog: Option<Dialog>,
    dialog_input: Entity<InputState>,
    /// Text last written into the name field programmatically. GPUI delivers
    /// the resulting `InputEvent::Change` after the current update cycle, so
    /// the subscriber recognises (and ignores) that one echo instead of
    /// mistaking it for a user edit.
    programmatic_text: Option<String>,
    tabs_scroll: ScrollHandle,
    actions_scroll: ScrollHandle,
    collapsed_scroll: ScrollHandle,
    dialog_scroll: ScrollHandle,
    function_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<RailEvent> for Rail {}

impl Rail {
    /// Build a rail from the current book and active graph, expanded.
    pub fn new(
        book: &CanvasBook,
        graph: &Graph,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dialog_input = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));

        let mut this = Self {
            canvases: Vec::new(),
            active_id: None,
            actions: Vec::new(),
            functions: Vec::new(),
            counts: NodeCounts::default(),
            collapsed: false,
            dialog: None,
            dialog_input: dialog_input.clone(),
            programmatic_text: None,
            tabs_scroll: ScrollHandle::new(),
            actions_scroll: ScrollHandle::new(),
            collapsed_scroll: ScrollHandle::new(),
            dialog_scroll: ScrollHandle::new(),
            function_scroll: ScrollHandle::new(),
            _subscriptions: Vec::new(),
        };
        let snapshot = Snapshot::take(book, graph);
        this.apply_snapshot(snapshot);
        this.scroll_to_active();

        let subscription = cx.subscribe(&dialog_input, |this, _input, event: &InputEvent, cx| {
            this.on_dialog_input_event(event, cx);
        });
        this._subscriptions.push(subscription);
        this
    }

    /// Refresh the rail after the parent handled an event, graph edit, or
    /// external book change. Reconciles any open dialog with the new state.
    pub fn sync(&mut self, book: &CanvasBook, graph: &Graph, cx: &mut Context<Self>) {
        let snapshot = Snapshot::take(book, graph);
        let active_changed = self.active_id != Some(snapshot.active_id);
        self.apply_snapshot(snapshot);
        self.reconcile_dialog();
        if active_changed {
            self.scroll_to_active();
        }
        cx.notify();
    }

    // -- Snapshot helpers ---------------------------------------------------

    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        self.canvases = snapshot.canvases;
        self.active_id = Some(snapshot.active_id);
        self.actions = snapshot.actions;
        self.functions = snapshot.functions;
        self.counts = snapshot.counts;
    }

    fn active_index(&self) -> Option<usize> {
        let active = self.active_id?;
        self.canvases.iter().position(|canvas| canvas.id == active)
    }

    fn active_canvas(&self) -> Option<&CanvasSummary> {
        let active = self.active_id?;
        self.canvases.iter().find(|canvas| canvas.id == active)
    }

    fn canvas_name(&self, id: Uuid) -> Option<&str> {
        self.canvases
            .iter()
            .find(|canvas| canvas.id == id)
            .map(|canvas| canvas.name.as_str())
    }

    /// Display label for the canvas an action belongs to (also for actions
    /// pinned on other canvases).
    fn action_canvas_label(&self, canvas_id: Uuid) -> String {
        match self.canvas_name(canvas_id) {
            Some(name) => display_canvas_name(name),
            None => "Unknown canvas".to_string(),
        }
    }

    fn action_count_for(&self, canvas_id: Uuid) -> usize {
        self.actions
            .iter()
            .filter(|action| action.canvas_id == canvas_id)
            .count()
    }

    /// True when an action targets a Function that no longer exists on the
    /// active canvas (the active graph is the only graph snapshot we hold).
    fn action_target_missing(&self, action: &ActionSummary) -> bool {
        match action.node_id {
            Some(node_id) if Some(action.canvas_id) == self.active_id => {
                !self.functions.iter().any(|function| function.id == node_id)
            }
            _ => false,
        }
    }

    fn scroll_to_active(&mut self) {
        if let Some(index) = self.active_index() {
            self.tabs_scroll.scroll_to_item(index);
            self.collapsed_scroll.scroll_to_item(index);
        }
    }

    fn default_action_name_for(&self, scope: PinScope) -> String {
        match scope {
            PinScope::Whole => self
                .active_canvas()
                .map(|canvas| display_canvas_name(&canvas.name))
                .unwrap_or_else(|| "Workflow".to_string()),
            PinScope::Function(id) => self
                .functions
                .iter()
                .find(|function| function.id == id)
                .map(|function| display_function_title(&function.title))
                .unwrap_or_else(|| "Function".to_string()),
        }
    }

    /// Keep an open dialog consistent with the latest snapshot. Runs after
    /// every [`Rail::sync`].
    fn reconcile_dialog(&mut self) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let canvases = &self.canvases;
        let functions = &self.functions;
        let active_id = self.active_id;
        let mut close = false;

        match dialog {
            Dialog::CreateCanvas { .. } => {}
            Dialog::RenameCanvas { canvas_id, .. } | Dialog::DuplicateCanvas { canvas_id, .. } => {
                if !canvases.iter().any(|canvas| canvas.id == *canvas_id) {
                    close = true;
                }
            }
            Dialog::ConfirmDelete {
                canvas_id, name, ..
            } => {
                // Never leave a delete confirmation open when deleting would
                // wipe the last canvas or the target already vanished.
                if canvases.len() <= 1 {
                    close = true;
                } else if let Some(canvas) = canvases.iter().find(|c| c.id == *canvas_id) {
                    *name = canvas.name.clone();
                } else {
                    close = true;
                }
            }
            Dialog::PinAction(pin) => {
                if Some(pin.canvas_id) != active_id {
                    // Pin targets the active canvas; a switch makes the form
                    // stale, so drop it rather than pinning the wrong graph.
                    close = true;
                } else if let PinScope::Function(id) = pin.scope
                    && !functions.iter().any(|function| function.id == id)
                {
                    pin.scope = PinScope::Whole;
                    pin.error = None;
                }
            }
        }

        if close {
            self.dialog = None;
        }
    }

    // -- Dialog plumbing ----------------------------------------------------

    fn on_dialog_input_event(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        match event {
            InputEvent::Change => {
                let current = self.dialog_input.read(cx).value().to_string();
                if self.programmatic_text.as_deref() == Some(current.as_str()) {
                    self.programmatic_text = None;
                    return;
                }
                self.programmatic_text = None;
                match self.dialog.as_mut() {
                    Some(Dialog::PinAction(pin)) => {
                        pin.name_touched = true;
                        pin.error = None;
                    }
                    Some(Dialog::CreateCanvas { error })
                    | Some(Dialog::RenameCanvas { error, .. })
                    | Some(Dialog::DuplicateCanvas { error, .. })
                    | Some(Dialog::ConfirmDelete { error, .. }) => {
                        *error = None;
                    }
                    None => {}
                }
                cx.notify();
            }
            InputEvent::Focus | InputEvent::Blur => cx.notify(),
            InputEvent::PressEnter { .. } => {
                // Enter is handled by the dialog card's key listener, which
                // has access to the window needed to close the overlay.
            }
        }
    }

    fn set_input_text(
        &mut self,
        text: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.programmatic_text = Some(text.to_string());
        self.dialog_input.update(cx, |input, cx| {
            input.set_placeholder(placeholder.to_string(), window, cx);
            input.set_value(text.to_string(), window, cx);
        });
    }

    fn begin_dialog(
        &mut self,
        dialog: Dialog,
        value: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_input_text(value, placeholder, window, cx);
        self.dialog_scroll.set_offset(point(px(0.), px(0.)));
        self.function_scroll.set_offset(point(px(0.), px(0.)));
        self.dialog = Some(dialog);
        // Every dialog renders the name field (visually hidden for the delete
        // confirmation) and focuses it, so Enter/Escape keep working even
        // after clicking the non-focusable segmented keys.
        self.dialog_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// True while the rail's modal dialog overlay is open.
    pub fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    /// Open the requested dialog on behalf of the parent after the parent has
    /// checked its busy locks. Does not emit `DialogChanged`; the parent
    /// mirrors [`Rail::dialog_open`] directly to avoid re-entering a leased
    /// parent entity from inside this update.
    pub fn open_requested(
        &mut self,
        request: RailDialogRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match request {
            RailDialogRequest::CreateCanvas => self.open_create(window, cx),
            RailDialogRequest::RenameCanvas => self.open_rename(window, cx),
            RailDialogRequest::DuplicateCanvas => self.open_duplicate(window, cx),
            RailDialogRequest::DeleteCanvas => self.open_delete(window, cx),
            RailDialogRequest::PinAction => self.open_pin(window, cx),
        }
    }

    /// Close the dialog on behalf of the parent without emitting an event.
    pub fn cancel_dialog_from_parent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_none() {
            return;
        }
        self.finish_dialog(window, cx);
    }

    /// Drop the dialog during app exit/close without needing a Window.
    pub fn close_dialog_for_exit(&mut self, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.dialog_scroll.set_offset(point(px(0.), px(0.)));
            self.function_scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        }
    }

    /// Close the dialog, release focus, and reset its scroll offsets.
    fn finish_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = None;
        self.dialog_scroll.set_offset(point(px(0.), px(0.)));
        self.function_scroll.set_offset(point(px(0.), px(0.)));
        window.blur();
        cx.notify();
    }

    /// Close a dialog and notify the parent while handling a rail-local key
    /// or button event (the parent entity is not leased in that path).
    fn cancel_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_none() {
            return;
        }
        cx.stop_propagation();
        self.finish_dialog(window, cx);
        cx.emit(RailEvent::DialogChanged(false));
    }

    /// Close a dialog after a successful submit/no-op and tell the parent.
    fn finish_submitted_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_dialog(window, cx);
        cx.emit(RailEvent::DialogChanged(false));
    }

    fn request_dialog(&mut self, request: RailDialogRequest, cx: &mut Context<Self>) {
        cx.emit(RailEvent::DialogRequest(request));
    }

    fn refocus_after_error(&mut self, dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = Some(dialog);
        self.dialog_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn on_dialog_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog.is_none() {
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" => {
                cx.stop_propagation();
                self.cancel_dialog(window, cx);
            }
            "enter" => {
                cx.stop_propagation();
                self.submit_dialog(window, cx);
            }
            _ => {}
        }
    }

    // -- Opened from the rail surface ---------------------------------------

    fn select_canvas(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.active_id == Some(id) || !self.canvases.iter().any(|canvas| canvas.id == id) {
            return;
        }
        cx.emit(RailEvent::Select(id));
    }

    fn run_action(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if !self.actions.iter().any(|action| action.id == id) {
            return;
        }
        cx.emit(RailEvent::Run(id));
    }

    fn unpin_action(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if !self.actions.iter().any(|action| action.id == id) {
            return;
        }
        cx.emit(RailEvent::Unpin(id));
    }

    fn toggle_collapsed(&mut self, cx: &mut Context<Self>) {
        self.collapsed = !self.collapsed;
        self.scroll_to_active();
        cx.notify();
    }

    fn open_create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.begin_dialog(
            Dialog::CreateCanvas { error: None },
            "",
            "e.g. Landing page",
            window,
            cx,
        );
    }

    fn open_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(canvas) = self.active_canvas().cloned() else {
            return;
        };
        if !self.canvases.iter().any(|c| c.id == canvas.id) {
            return;
        }
        let value = display_canvas_name(&canvas.name);
        self.begin_dialog(
            Dialog::RenameCanvas {
                canvas_id: canvas.id,
                error: None,
            },
            &value,
            "Canvas name",
            window,
            cx,
        );
    }

    fn open_duplicate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(canvas) = self.active_canvas().cloned() else {
            return;
        };
        let suggested = duplicate_suggestion(&self.canvases, &canvas.name);
        self.begin_dialog(
            Dialog::DuplicateCanvas {
                canvas_id: canvas.id,
                error: None,
            },
            &suggested,
            "New canvas name",
            window,
            cx,
        );
    }

    fn open_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(canvas) = self.active_canvas().cloned() else {
            return;
        };
        // Never wipe the last canvas: with one canvas left the key is
        // disabled and this is a no-op even if reached.
        if self.canvases.len() <= 1 {
            return;
        }
        self.begin_dialog(
            Dialog::ConfirmDelete {
                canvas_id: canvas.id,
                name: canvas.name.clone(),
                error: None,
            },
            "",
            "",
            window,
            cx,
        );
    }

    fn open_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(canvas) = self.active_canvas().cloned() else {
            return;
        };
        let default_name = display_canvas_name(&canvas.name);
        let pin = PinState {
            canvas_id: canvas.id,
            scope: PinScope::Whole,
            build: false,
            name_touched: false,
            error: None,
        };
        self.begin_dialog(
            Dialog::PinAction(pin),
            &default_name,
            "Name this action",
            window,
            cx,
        );
    }

    // -- Pin dialog controls ------------------------------------------------

    fn set_pin_scope(&mut self, scope: PinScope, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.dialog, Some(Dialog::PinAction(_))) {
            return;
        }
        let default_name = self.default_action_name_for(scope);
        let Some(Dialog::PinAction(pin)) = self.dialog.as_mut() else {
            return;
        };
        if pin.scope == scope {
            return;
        }
        pin.scope = scope;
        pin.error = None;
        let rename = !pin.name_touched;
        if rename {
            self.programmatic_text = Some(default_name.clone());
            self.dialog_input.update(cx, |input, cx| {
                input.set_value(default_name, window, cx);
            });
        }
        cx.notify();
    }

    fn set_pin_build(&mut self, build: bool, cx: &mut Context<Self>) {
        if let Some(Dialog::PinAction(pin)) = self.dialog.as_mut()
            && pin.build != build
        {
            pin.build = build;
            pin.error = None;
            cx.notify();
        }
    }

    // -- Submit -------------------------------------------------------------

    fn submit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        let raw = self.dialog_input.read(cx).value().to_string();

        match dialog {
            Dialog::CreateCanvas { .. } => match clean_name(&raw) {
                Ok(name) => {
                    if canvas_name_taken(&self.canvases, &name, None) {
                        self.refocus_after_error(
                            Dialog::CreateCanvas {
                                error: Some(format!("A canvas named “{name}” already exists.")),
                            },
                            window,
                            cx,
                        );
                    } else {
                        self.finish_submitted_dialog(window, cx);
                        cx.emit(RailEvent::Create(name));
                    }
                }
                Err(message) => self.refocus_after_error(
                    Dialog::CreateCanvas {
                        error: Some(message),
                    },
                    window,
                    cx,
                ),
            },
            Dialog::RenameCanvas { canvas_id, .. } => {
                let Some(current) = self
                    .canvases
                    .iter()
                    .find(|canvas| canvas.id == canvas_id)
                    .cloned()
                else {
                    self.finish_submitted_dialog(window, cx);
                    return;
                };
                match clean_name(&raw) {
                    Ok(name) => {
                        // Submitting the unchanged name is a silent no-op.
                        if name == current.name.trim() {
                            self.finish_submitted_dialog(window, cx);
                        } else if canvas_name_taken(&self.canvases, &name, Some(canvas_id)) {
                            self.refocus_after_error(
                                Dialog::RenameCanvas {
                                    canvas_id,
                                    error: Some(format!(
                                        "Another canvas is already named “{name}”."
                                    )),
                                },
                                window,
                                cx,
                            );
                        } else {
                            self.finish_submitted_dialog(window, cx);
                            cx.emit(RailEvent::Rename(canvas_id, name));
                        }
                    }
                    Err(message) => self.refocus_after_error(
                        Dialog::RenameCanvas {
                            canvas_id,
                            error: Some(message),
                        },
                        window,
                        cx,
                    ),
                }
            }
            Dialog::DuplicateCanvas { canvas_id, .. } => {
                if !self.canvases.iter().any(|canvas| canvas.id == canvas_id) {
                    self.finish_submitted_dialog(window, cx);
                    return;
                }
                match clean_name(&raw) {
                    Ok(name) => {
                        if canvas_name_taken(&self.canvases, &name, None) {
                            self.refocus_after_error(
                                Dialog::DuplicateCanvas {
                                    canvas_id,
                                    error: Some(format!("A canvas named “{name}” already exists.")),
                                },
                                window,
                                cx,
                            );
                        } else {
                            self.finish_submitted_dialog(window, cx);
                            cx.emit(RailEvent::Duplicate(canvas_id, name));
                        }
                    }
                    Err(message) => self.refocus_after_error(
                        Dialog::DuplicateCanvas {
                            canvas_id,
                            error: Some(message),
                        },
                        window,
                        cx,
                    ),
                }
            }
            Dialog::PinAction(mut pin) => {
                if pin.scope == PinScope::Whole && self.counts.total() == 0 {
                    pin.error =
                        Some("This canvas has no nodes to pin yet. Add a node first.".to_string());
                    self.refocus_after_error(Dialog::PinAction(pin), window, cx);
                    return;
                }
                let node_id = match pin.scope {
                    PinScope::Whole => None,
                    PinScope::Function(id) => {
                        if self.functions.iter().any(|function| function.id == id) {
                            Some(id)
                        } else {
                            pin.scope = PinScope::Whole;
                            pin.error = Some(
                                "That Function is no longer on this canvas. Pick another, or pin the whole canvas."
                                    .to_string(),
                            );
                            self.refocus_after_error(Dialog::PinAction(pin), window, cx);
                            return;
                        }
                    }
                };
                match clean_name(&raw) {
                    Ok(name) => {
                        if action_name_taken(&self.actions, &name) {
                            pin.error = Some(format!(
                                "An action named “{name}” already exists. Unpin it or choose another name."
                            ));
                            self.refocus_after_error(Dialog::PinAction(pin), window, cx);
                        } else {
                            let build = pin.build;
                            self.finish_submitted_dialog(window, cx);
                            cx.emit(RailEvent::Pin {
                                name,
                                node_id,
                                build,
                            });
                        }
                    }
                    Err(message) => {
                        pin.error = Some(message);
                        self.refocus_after_error(Dialog::PinAction(pin), window, cx);
                    }
                }
            }
            Dialog::ConfirmDelete { canvas_id, .. } => {
                // Final guard: deleting is refused if it would remove the last
                // canvas or if the target already vanished.
                if self.canvases.len() <= 1
                    || !self.canvases.iter().any(|canvas| canvas.id == canvas_id)
                {
                    self.finish_submitted_dialog(window, cx);
                    return;
                }
                self.finish_submitted_dialog(window, cx);
                cx.emit(RailEvent::Delete(canvas_id));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Expanded rendering
    // -----------------------------------------------------------------------

    /// Dark glass cap strip: brand LED + title + the collapse/expand key.
    /// Self-contained on dark LCD ink so it stays legible on any casing.
    fn render_cap(&self, collapsed: bool, cx: &mut Context<Self>) -> Div {
        let cap = div()
            .flex_none()
            .h(px(CAP_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .rounded(px(6.))
            .border_1()
            .border_color(alpha(skin::AQUA, 0.30))
            .bg(vgrad(
                mix(skin::LCD, skin::AQUA, 0.26),
                mix(skin::DEEP, skin::AQUA, 0.08),
            ))
            .shadow(vec![
                shade(alpha(skin::DEEP, 0.45), 0., 1., 2., 0.),
                shade(alpha(skin::PAPER, 0.30), 0., 1., 0., 0.),
            ]);

        if collapsed {
            cap.flex().justify_center().child(
                skin::button("aero-rail-expand", "»", Tone::Dark)
                    .rail_tip(self.dialog.is_none(), tip("Expand the canvas rail"))
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, _window, cx| this.toggle_collapsed(cx)),
                    ),
            )
        } else {
            let mono = cx.theme().mono_font_family.clone();
            cap.flex()
                .flex_row()
                .px(px(7.))
                .child(skin::led(skin::AQUA))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .font_family(mono)
                        .text_size(px(9.5))
                        .font_weight(FontWeight::BOLD)
                        .line_height(px(12.))
                        .text_color(color(skin::PAPER))
                        .child("CANVAS RAIL"),
                )
                .child(
                    skin::button("aero-rail-collapse", "«", Tone::Dark)
                        .rail_tip(
                            self.dialog.is_none(),
                            tip("Collapse the rail for more canvas room"),
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.toggle_collapsed(cx)
                        })),
                )
        }
    }

    fn render_bay_header(
        &self,
        title: &'static str,
        count: usize,
        accent: u32,
        add_button: Stateful<Div>,
        cx: &App,
    ) -> Div {
        div()
            .flex_none()
            .h(px(BAY_HEADER_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.))
            .child(skin::led(accent))
            .child(
                div()
                    .flex_none()
                    .font_family(mono_family(cx))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .line_height(px(12.))
                    .text_color(mix(skin::PAPER, skin::AQUA, 0.25))
                    .child(title),
            )
            .child(count_pill(count, cx))
            .child(div().flex_1())
            .child(add_button)
    }

    fn render_canvas_bay(&self, cx: &mut Context<Self>) -> Div {
        let active_index = self.active_index();
        let mut list = div()
            .id("aero-rail-canvas-list")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(TAB_GAP))
            .pr(px(LIST_PR))
            .overflow_y_scroll()
            .track_scroll(&self.tabs_scroll);

        if self.canvases.is_empty() {
            list = list.child(
                div()
                    .flex_none()
                    .py(px(8.))
                    .text_size(px(11.))
                    .line_height(px(15.5))
                    .text_color(color(skin::MUTED))
                    .child("No canvases yet. Use + Add to create the first one."),
            );
        }
        for (index, canvas) in self.canvases.iter().enumerate() {
            list = list.child(self.render_tab(index, canvas, active_index == Some(index), cx));
        }
        // Overlay scrollbar: fades in while scrolling and stays out of the
        // way at rest, so the narrow rows keep their full width.
        list = list.child(scroll_overlay(&self.tabs_scroll, ScrollbarShow::Scrolling));

        let add = skin::button("aero-rail-add", "+ Add", Tone::Aqua)
            .rail_tip(self.dialog.is_none(), tip("Create a new canvas"))
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.request_dialog(RailDialogRequest::CreateCanvas, cx)
            }));

        skin::well()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(BAY_PAD))
            .pt(px(BAY_PAD))
            .pb(px(BAY_PAD))
            .child(self.render_bay_header("CANVASES", self.canvases.len(), skin::AQUA, add, cx))
            .child(list)
            .child(self.render_manage_strip(cx))
    }

    fn render_tab(
        &self,
        index: usize,
        canvas: &CanvasSummary,
        active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ui_font = cx.theme().font_family.clone();
        let mono = cx.theme().mono_font_family.clone();
        let action_count = self.action_count_for(canvas.id);
        let activity = action_count_text(action_count);
        let name = display_canvas_name(&canvas.name);
        let meta = if active {
            format!("Active · {activity}")
        } else {
            activity.clone()
        };
        let tooltip_text: SharedString = if active {
            format!("{name} — open canvas ({activity})").into()
        } else {
            format!("Open “{name}” — {activity}").into()
        };
        let id = canvas.id;

        let mut tab = div()
            .id(("aero-rail-tab", index))
            .relative()
            .flex_none()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(TAB_PIP_GAP))
            .px(px(TAB_PAD_X))
            .rounded(px(5.))
            .border_1()
            .cursor_pointer()
            .rail_tip(self.dialog.is_none(), tip(tooltip_text))
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _window, cx| this.select_canvas(id, cx)),
            )
            .when(active, |this| this.h(px(TAB_ACTIVE_HEIGHT)))
            .when(!active, |this| this.h(px(TAB_IDLE_HEIGHT)));

        if active {
            tab = tab
                .border_color(mix(skin::AQUA, skin::DEEP, 0.52))
                .bg(tab_glass_bg())
                .text_color(color(skin::INK))
                .shadow(vec![
                    shade(alpha(skin::AQUA, 0.38), 0., 0., 9., 0.),
                    shade(alpha(skin::DEEP, 0.55), 0., 2., 3., -1.),
                    shade(alpha(skin::PAPER, 0.50), 0., 1., 0., 0.),
                ])
                .child(
                    // Live indicator strip on the leading edge.
                    div()
                        .absolute()
                        .left(px(0.))
                        .top(px(6.))
                        .bottom(px(6.))
                        .w(px(3.))
                        .rounded_full()
                        .bg(vgrad(mix(skin::LIME, skin::PAPER, 0.45), color(skin::LIME)))
                        .shadow(vec![shade(alpha(skin::LIME, 0.65), 0., 0., 6., 0.)]),
                )
                .child(skin::led(skin::LIME))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .gap(px(1.))
                        .child(fixed_truncate_line(
                            name,
                            TAB_TEXT_WIDTH,
                            ui_font,
                            12.5,
                            FontWeight::BOLD,
                            15.,
                            color(skin::INK),
                        ))
                        .child(fixed_truncate_line(
                            meta.to_uppercase(),
                            TAB_TEXT_WIDTH,
                            mono,
                            8.5,
                            FontWeight::BOLD,
                            11.,
                            alpha(skin::INK, 0.74),
                        )),
                );
        } else {
            tab = tab
                .border_color(alpha(skin::AQUA, 0.24))
                .bg(vgrad(
                    mix(skin::LCD, skin::AQUA, 0.24),
                    mix(skin::DEEP, skin::AQUA, 0.08),
                ))
                .text_color(color(skin::PAPER))
                .hover(|style| {
                    style
                        .border_color(alpha(skin::AQUA, 0.72))
                        .bg(vgrad(
                            mix(skin::LCD, skin::AQUA, 0.40),
                            mix(skin::DEEP, skin::AQUA, 0.20),
                        ))
                        .shadow(vec![shade(alpha(skin::AQUA, 0.22), 0., 0., 8., 0.)])
                })
                .active(|style| {
                    style.bg(vgrad(
                        mix(skin::LCD, skin::DEEP, 0.20),
                        mix(skin::DEEP, skin::AQUA, 0.06),
                    ))
                })
                .child(recessed_pip())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .gap(px(1.))
                        .child(fixed_truncate_line(
                            name,
                            TAB_TEXT_WIDTH,
                            ui_font,
                            12.,
                            FontWeight::SEMIBOLD,
                            15.,
                            alpha(skin::PAPER, 0.95),
                        ))
                        .child(fixed_truncate_line(
                            meta.to_uppercase(),
                            TAB_TEXT_WIDTH,
                            mono,
                            8.5,
                            FontWeight::BOLD,
                            11.,
                            color(skin::MUTED),
                        )),
                );
        }

        tab.into_any_element()
    }

    fn render_manage_strip(&self, cx: &mut Context<Self>) -> Div {
        let active = self.active_canvas().cloned();
        let count = self.canvases.len();
        let name = active
            .as_ref()
            .map(|canvas| display_canvas_name(&canvas.name))
            .unwrap_or_else(|| "canvas".to_string());

        // Rename
        let mut rename = glass_key(
            "aero-rail-rename",
            "Rename",
            KeyTone::Glass,
            active.is_some(),
            cx,
        );
        if active.is_some() {
            rename = rename
                .rail_tip(self.dialog.is_none(), tip(format!("Rename “{name}”")))
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.request_dialog(RailDialogRequest::RenameCanvas, cx)
                }));
        } else {
            rename = rename.rail_tip(self.dialog.is_none(), tip("No canvas to rename"));
        }

        // Duplicate
        let mut duplicate = glass_key(
            "aero-rail-duplicate",
            "Duplicate",
            KeyTone::Glass,
            active.is_some(),
            cx,
        );
        if active.is_some() {
            duplicate = duplicate
                .rail_tip(
                    self.dialog.is_none(),
                    tip(format!("Duplicate “{name}” into a new canvas")),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.request_dialog(RailDialogRequest::DuplicateCanvas, cx)
                }));
        } else {
            duplicate = duplicate.rail_tip(self.dialog.is_none(), tip("No canvas to duplicate"));
        }

        // Delete: disabled while only one canvas exists so the last canvas
        // can never be wiped.
        let can_delete = active.is_some() && count > 1;
        let mut delete = glass_key(
            "aero-rail-delete",
            "Delete",
            KeyTone::Danger,
            can_delete,
            cx,
        );
        if can_delete {
            delete = delete
                .rail_tip(self.dialog.is_none(), tip(format!("Delete “{name}”…")))
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.request_dialog(RailDialogRequest::DeleteCanvas, cx)
                }));
        } else {
            delete = delete.rail_tip(
                self.dialog.is_none(),
                tip("Keep at least one canvas — the last canvas can't be deleted"),
            );
        }

        div()
            .flex_none()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.))
            .pt(px(4.))
            .border_t_1()
            .border_color(alpha(skin::AQUA, 0.16))
            .child(rename)
            .child(duplicate)
            .child(delete)
    }

    fn render_actions_bay(&self, cx: &mut Context<Self>) -> Div {
        let empty = self.actions.is_empty();
        let pin = skin::button("aero-rail-pin", "+ Pin", Tone::Lime)
            .rail_tip(
                self.dialog.is_none(),
                tip("Pin this workflow or one Function as a reusable action"),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.request_dialog(RailDialogRequest::PinAction, cx)
            }));

        let mut bay = skin::well()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(BAY_PAD))
            .pt(px(BAY_PAD))
            .pb(px(BAY_PAD))
            .when(empty, |this| this.flex_none())
            .when(!empty, |this| this.flex_1().min_h_0())
            .child(self.render_bay_header("ACTIONS", self.actions.len(), skin::LIME, pin, cx));

        if empty {
            bay = bay.child(
                div()
                    .flex_none()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .px(px(5.))
                    .pt(px(1.))
                    .pb(px(4.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(px(15.))
                            .text_color(alpha(skin::PAPER, 0.90))
                            .child("No pinned actions yet"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .line_height(px(14.5))
                            .text_color(color(skin::MUTED))
                            .child("Use + Pin to save this workflow or one Function for one-click runs."),
                    ),
            );
            return bay;
        }

        let mut list = div()
            .id("aero-rail-action-list")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(ACTION_ROW_GAP))
            .pr(px(LIST_PR))
            .overflow_y_scroll()
            .track_scroll(&self.actions_scroll);

        for (index, action) in self.actions.iter().enumerate() {
            list = list.child(self.render_action_row(index, action, cx));
        }
        list = list.child(scroll_overlay(
            &self.actions_scroll,
            ScrollbarShow::Scrolling,
        ));
        bay.child(list)
    }

    fn render_action_row(
        &self,
        index: usize,
        action: &ActionSummary,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ui_font = cx.theme().font_family.clone();
        let mono = cx.theme().mono_font_family.clone();
        let name = display_action_name(&action.name);
        let canvas_label = self.action_canvas_label(action.canvas_id);
        let on_active = Some(action.canvas_id) == self.active_id;
        let missing = self.action_target_missing(action);
        let scope = if action.node_id.is_some() {
            "Function + inputs"
        } else {
            "Whole canvas"
        };
        let mode = if action.build { "Build" } else { "Ask" };
        let tooltip_text: SharedString = if missing {
            format!(
                "{name} — pinned to a Function that no longer exists on this canvas. Unpin it or pin the Function again."
            )
            .into()
        } else {
            format!("Run “{name}” — {scope} on “{canvas_label}” · {mode}").into()
        };

        let run_id = action.id;
        let run_key = skin::button(("aero-rail-run", index), "▸", Tone::Aqua)
            .w(px(RUN_KEY_WIDTH))
            .px(px(0.))
            .rail_tip(self.dialog.is_none(), tip(format!("Run “{name}”")))
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _window, cx| this.run_action(run_id, cx)),
            );

        let unpin_id = action.id;
        let unpin =
            div()
                .id(("aero-rail-unpin", index))
                .flex_none()
                .w(px(UNPIN_WIDTH))
                .h(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .cursor_pointer()
                .font_family(mono.clone())
                .text_size(px(13.))
                .font_weight(FontWeight::BOLD)
                .text_color(alpha(skin::MUTED, 0.95))
                .hover(|style| {
                    style
                        .bg(alpha(DANGER_RED, 0.55))
                        .text_color(color(0xFFF2EF))
                })
                .active(|style| style.bg(alpha(DANGER_RED, 0.72)))
                .rail_tip(
                    self.dialog.is_none(),
                    tip(format!("Unpin “{name}” from the action list")),
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    this.unpin_action(unpin_id, cx)
                }))
                .child("×");

        let mode_color: (Hsla, Hsla, Hsla) = if action.build {
            (color(WARN_ON_DARK), alpha(WARN, 0.12), alpha(WARN, 0.52))
        } else {
            (
                mix(skin::AQUA, skin::PAPER, 0.30),
                alpha(skin::AQUA, 0.13),
                alpha(skin::AQUA, 0.44),
            )
        };

        div()
            .id(("aero-rail-action", index))
            .relative()
            .flex_none()
            .w_full()
            .h(px(ACTION_ROW_HEIGHT))
            .rail_tip(self.dialog.is_none(), tip(tooltip_text))
            .px(px(ACTION_PAD_X))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(ACTION_GAP))
            .rounded(px(5.))
            .border_1()
            .border_color(alpha(skin::AQUA, 0.16))
            .bg(vgrad(alpha(skin::PAPER, 0.075), alpha(skin::PAPER, 0.02)))
            .hover(|style| {
                style
                    .border_color(alpha(skin::AQUA, 0.52))
                    .bg(vgrad(alpha(skin::AQUA, 0.16), alpha(skin::AQUA, 0.04)))
            })
            .child(run_key)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(2.))
                    .child(fixed_truncate_line(
                        name,
                        ACTION_TEXT_WIDTH,
                        ui_font,
                        12.,
                        FontWeight::SEMIBOLD,
                        15.,
                        if missing {
                            color(ALERT_ON_DARK)
                        } else {
                            color(skin::PAPER)
                        },
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .w(px(ACTION_TEXT_WIDTH))
                            .child(fixed_truncate_line(
                                action_meta_label(missing, &canvas_label),
                                ACTION_TEXT_WIDTH - 4.0 - META_CHIP_WIDTH,
                                mono.clone(),
                                8.5,
                                FontWeight::BOLD,
                                11.,
                                if missing {
                                    color(ALERT_ON_DARK)
                                } else if on_active {
                                    alpha(skin::AQUA, 0.92)
                                } else {
                                    color(skin::MUTED)
                                },
                            ))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(META_CHIP_WIDTH))
                                    .h(px(14.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(3.))
                                    .border_1()
                                    .border_color(mode_color.2)
                                    .bg(mode_color.1)
                                    .font_family(mono)
                                    .text_size(px(8.))
                                    .font_weight(FontWeight::BOLD)
                                    .line_height(px(10.))
                                    .text_color(mode_color.0)
                                    .child(if action.build { "BUILD" } else { "ASK" }),
                            ),
                    ),
            )
            .child(unpin)
            .into_any_element()
    }

    fn render_expanded(&self, cx: &mut Context<Self>) -> Div {
        skin::panel()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap(px(5.))
                    .px(px(BODY_PAD))
                    .pt(px(BODY_PAD))
                    .pb(px(BODY_PAD))
                    .child(self.render_cap(false, cx))
                    .child(self.render_canvas_bay(cx))
                    .child(self.render_actions_bay(cx)),
            )
    }

    // -----------------------------------------------------------------------
    // Collapsed rendering
    // -----------------------------------------------------------------------

    fn render_collapsed(&self, cx: &mut Context<Self>) -> Div {
        let active_index = self.active_index();
        let mono = cx.theme().mono_font_family.clone();

        let mut list = div()
            .id("aero-rail-collapsed-list")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(4.))
            .pb(px(2.))
            .overflow_y_scroll()
            .track_scroll(&self.collapsed_scroll);

        for (index, canvas) in self.canvases.iter().enumerate() {
            list = list.child(self.render_mini_tab(index, canvas, active_index == Some(index), cx));
        }

        // Compact add key.
        list = list.child(
            mini_key("aero-rail-mini-add", "+", MiniTone::Add, &mono)
                .w(px(MINI_TAB_SIZE))
                .h(px(MINI_RUN_HEIGHT))
                .rail_tip(self.dialog.is_none(), tip("New canvas"))
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.request_dialog(RailDialogRequest::CreateCanvas, cx)
                })),
        );

        if !self.actions.is_empty() {
            list = list.child(
                div()
                    .flex_none()
                    .w(px(22.))
                    .h(px(1.))
                    .my(px(1.))
                    .bg(alpha(skin::PAPER, 0.20)),
            );
            for (index, action) in self.actions.iter().enumerate() {
                list = list.child(self.render_mini_action(index, action, &mono, cx));
            }
        }
        list = list.child(scroll_overlay(
            &self.collapsed_scroll,
            ScrollbarShow::Scrolling,
        ));

        skin::panel()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap(px(4.))
                    .px(px(3.))
                    .pt(px(4.))
                    .pb(px(3.))
                    .child(self.render_cap(true, cx))
                    .child(list),
            )
    }

    fn render_mini_tab(
        &self,
        index: usize,
        canvas: &CanvasSummary,
        active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        let name = display_canvas_name(&canvas.name);
        let activity = action_count_text(self.action_count_for(canvas.id));
        let tooltip_text: SharedString = format!(
            "{}. {name} — {} ({activity})",
            index + 1,
            if active {
                "open canvas"
            } else {
                "click to open"
            }
        )
        .into();
        let id = canvas.id;

        let mut tile = div()
            .id(("aero-rail-mini-tab", index))
            .relative()
            .flex_none()
            .size(px(MINI_TAB_SIZE))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .border_1()
            .font_family(mono)
            .text_size(px(12.))
            .font_weight(FontWeight::BOLD)
            .line_height(px(14.))
            .cursor_pointer()
            .rail_tip(self.dialog.is_none(), tip(tooltip_text))
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _window, cx| this.select_canvas(id, cx)),
            )
            .child(format!("{}", index + 1));

        if active {
            tile = tile
                .border_color(mix(skin::AQUA, skin::DEEP, 0.52))
                .bg(tab_glass_bg())
                .text_color(color(skin::INK))
                .shadow(vec![
                    shade(alpha(skin::AQUA, 0.38), 0., 0., 9., 0.),
                    shade(alpha(skin::DEEP, 0.55), 0., 2., 3., -1.),
                    shade(alpha(skin::PAPER, 0.50), 0., 1., 0., 0.),
                ])
                .child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .top(px(6.))
                        .bottom(px(6.))
                        .w(px(2.5))
                        .rounded_full()
                        .bg(vgrad(mix(skin::LIME, skin::PAPER, 0.45), color(skin::LIME)))
                        .shadow(vec![shade(alpha(skin::LIME, 0.65), 0., 0., 6., 0.)]),
                );
        } else {
            tile = tile
                .border_color(alpha(skin::AQUA, 0.24))
                .bg(vgrad(
                    mix(skin::LCD, skin::AQUA, 0.24),
                    mix(skin::DEEP, skin::AQUA, 0.08),
                ))
                .text_color(alpha(skin::PAPER, 0.95))
                .hover(|style| {
                    style.border_color(alpha(skin::AQUA, 0.72)).bg(vgrad(
                        mix(skin::LCD, skin::AQUA, 0.40),
                        mix(skin::DEEP, skin::AQUA, 0.20),
                    ))
                });
        }
        tile.into_any_element()
    }

    fn render_mini_action(
        &self,
        index: usize,
        action: &ActionSummary,
        mono: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = display_action_name(&action.name);
        let canvas_label = self.action_canvas_label(action.canvas_id);
        let missing = self.action_target_missing(action);
        let scope = if action.node_id.is_some() {
            "Function + inputs"
        } else {
            "Whole canvas"
        };
        let mode = if action.build {
            "Build (workspace edits)"
        } else {
            "Ask (read-only)"
        };
        let tooltip_text: SharedString = if missing {
            format!(
                "{name} — pinned to a Function that no longer exists. Expand the rail to unpin it."
            )
            .into()
        } else {
            format!("Run “{name}” — {scope} on “{canvas_label}” · {mode}").into()
        };
        let id = action.id;
        let tone = if action.build {
            MiniTone::Build
        } else {
            MiniTone::Run
        };

        mini_key(("aero-rail-mini-run", index), "▸", tone, mono)
            .w(px(MINI_TAB_SIZE))
            .h(px(MINI_RUN_HEIGHT))
            .rail_tip(self.dialog.is_none(), tip(tooltip_text))
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| this.run_action(id, cx)))
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Dialog overlay
    // -----------------------------------------------------------------------

    /// Explicit card height per dialog so the body viewport is definite and
    /// the action footer never overlaps scrolling content. Taller content
    /// (long names, many Functions, Build's longer warning) gets extra room;
    /// shorter windows clamp via `max_h` and the body scrolls.
    fn dialog_card_height(&self, dialog: &Dialog) -> f32 {
        // Chrome outside the body: panel frame (12) + header (36) + footer (48).
        const CHROME: f32 = 96.0;
        let body = match dialog {
            Dialog::CreateCanvas { .. } => 102.0,
            Dialog::RenameCanvas { .. } => 118.0,
            Dialog::DuplicateCanvas { .. } => 142.0,
            Dialog::ConfirmDelete { .. } => 224.0,
            Dialog::PinAction(pin) => {
                // Scope + name + access + {{name}} hint blocks, with a little
                // slack for wrapped notes and the longer Build warning.
                let mut body = if pin.build { 372.0 } else { 354.0 };
                if let PinScope::Function(_) = pin.scope {
                    let count = self.functions.len();
                    let rows = count.min(4) as f32;
                    let list_height = if count == 0 {
                        46.0
                    } else {
                        (rows * 30.0 + (rows - 1.0) * 3.0).min(122.0)
                    };
                    body += 6.0 + list_height;
                }
                body
            }
        };
        CHROME + body
    }

    fn render_dialog(
        &self,
        viewport: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(dialog) = self.dialog.as_ref() else {
            return div().into_any_element();
        };
        let (title, accent, width): (&'static str, u32, f32) = match dialog {
            Dialog::CreateCanvas { .. } => ("New canvas", skin::AQUA, 384.),
            Dialog::RenameCanvas { .. } => ("Rename canvas", skin::AQUA, 384.),
            Dialog::DuplicateCanvas { .. } => ("Duplicate canvas", skin::AQUA, 400.),
            Dialog::PinAction(_) => ("Pin action", skin::LIME, 440.),
            Dialog::ConfirmDelete { .. } => ("Delete canvas?", DANGER_LED, 420.),
        };
        let height = self.dialog_card_height(dialog);

        let scrim = div()
            .id("aero-rail-dialog-scrim")
            .occlude()
            .w(viewport.width)
            .h(viewport.height)
            .flex()
            .items_center()
            .justify_center()
            .p(px(16.))
            .bg(alpha(0x020A10, 0.68))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation());

        let card = skin::panel()
            .relative()
            .flex()
            .flex_col()
            .w(px(width))
            .h(px(height))
            .max_w(relative(0.96))
            .max_h(viewport.height - px(40.0))
            .p(px(5.))
            .rounded(px(10.))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_action(
                cx.listener(|this, _: &InputEscape, window, cx| this.cancel_dialog(window, cx)),
            )
            .on_key_down(cx.listener(Self::on_dialog_key_down))
            .child(
                skin::well()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(self.render_dialog_header(title, accent, cx))
                    .child(self.render_dialog_body(dialog, window, cx))
                    .child(self.render_dialog_footer(dialog, cx)),
            );

        scrim.child(card).into_any_element()
    }

    fn render_dialog_header(
        &self,
        title: &'static str,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> Div {
        let mono = cx.theme().mono_font_family.clone();
        div()
            .flex_none()
            .h(px(36.))
            .w_full()
            .px(px(10.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.))
            .border_b_1()
            .border_color(alpha(skin::AQUA, 0.18))
            .bg(vgrad(alpha(skin::AQUA, 0.16), alpha(skin::AQUA, 0.02)))
            .child(skin::led(accent))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .font_family(mono)
                    .text_size(px(11.))
                    .font_weight(FontWeight::BOLD)
                    .line_height(px(14.))
                    .text_color(color(skin::PAPER))
                    .child(title.to_uppercase()),
            )
            .child(
                div()
                    .id("aero-rail-dialog-close")
                    .flex_none()
                    .size(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(14.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(color(skin::MUTED))
                    .hover(|style| {
                        style
                            .bg(alpha(skin::PAPER, 0.12))
                            .text_color(color(skin::PAPER))
                    })
                    .active(|style| style.bg(alpha(skin::DEEP, 0.7)))
                    .rail_tip(self.dialog.is_none(), tip("Close (Esc)"))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.cancel_dialog(window, cx)
                    }))
                    .child("×"),
            )
    }

    fn render_dialog_body(
        &self,
        dialog: &Dialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inner: Div = match dialog {
            Dialog::CreateCanvas { error } => self.render_text_form(
                None,
                "Canvas name",
                "Creates a new blank canvas. Your other canvases stay as they are.",
                error.as_deref(),
                window,
                cx,
            ),
            Dialog::RenameCanvas { canvas_id, error } => {
                let name = self
                    .canvas_name(*canvas_id)
                    .map(display_canvas_name)
                    .unwrap_or_else(|| "Canvas".to_string());
                self.render_text_form(
                    Some(format!("Rename “{name}”.")),
                    "Canvas name",
                    "The canvas keeps its graph and its pinned actions.",
                    error.as_deref(),
                    window,
                    cx,
                )
            }
            Dialog::DuplicateCanvas { canvas_id, error } => {
                let name = self
                    .canvas_name(*canvas_id)
                    .map(display_canvas_name)
                    .unwrap_or_else(|| "Canvas".to_string());
                self.render_text_form(
                    Some(format!(
                        "Copy “{name}” into a new canvas. The original canvas stays as it is."
                    )),
                    "New canvas name",
                    "Pinned actions are not copied. You can rename or delete the copy later.",
                    error.as_deref(),
                    window,
                    cx,
                )
            }
            Dialog::PinAction(pin) => self.render_pin_form(pin, window, cx),
            Dialog::ConfirmDelete {
                canvas_id, name, ..
            } => self.render_delete_form(*canvas_id, name, cx),
        };

        let mut content = div().flex().flex_col().gap(px(9.)).p(px(12.)).child(inner);
        if !dialog.is_text_form() {
            // The delete confirmation has no visible text field, but keeping
            // the name input mounted (at 1px, transparent) gives the dialog a
            // real focused "Input" context: Escape propagates as InputEscape
            // and Enter bubbles through the card's key listener, while typed
            // characters land harmlessly in a field that is reset on every
            // open.
            content = content.child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w(px(1.))
                    .h(px(1.))
                    .overflow_hidden()
                    .opacity(0.0)
                    .child(
                        Input::new(&self.dialog_input)
                            .appearance(false)
                            .bordered(false)
                            .focus_bordered(false)
                            .cleanable(false)
                            .w(px(1.))
                            .h(px(1.))
                            .px(px(0.)),
                    ),
            );
        }

        div()
            .id("aero-rail-dialog-body")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.dialog_scroll)
            .child(content)
            .child(scroll_overlay(
                &self.dialog_scroll,
                ScrollbarShow::Scrolling,
            ))
            .into_any_element()
    }

    fn render_text_form(
        &self,
        intro: Option<String>,
        label: &'static str,
        hint: &'static str,
        error: Option<&str>,
        window: &Window,
        cx: &App,
    ) -> Div {
        let mut form = div().flex().flex_col().gap(px(6.)).w_full();
        if let Some(intro) = intro {
            form = form.child(
                div()
                    .text_size(px(12.))
                    .line_height(px(17.5))
                    .text_color(alpha(skin::PAPER, 0.90))
                    .child(intro),
            );
        }
        form = form
            .child(field_label(label, cx))
            .child(self.dialog_text_field(window, error.is_some(), cx));
        match error {
            Some(error) => form = form.child(error_line(error, cx)),
            None => form = form.child(hint_line(hint, cx)),
        }
        form
    }

    fn render_dialog_footer(&self, dialog: &Dialog, cx: &mut Context<Self>) -> Div {
        let (hint, hint_color, primary, tone): (String, Hsla, &'static str, Tone) = match dialog {
            Dialog::CreateCanvas { .. } => (
                "Enter creates · Esc cancels".to_string(),
                color(skin::MUTED),
                "Create canvas",
                Tone::Aqua,
            ),
            Dialog::RenameCanvas { .. } => (
                "Enter saves · Esc cancels".to_string(),
                color(skin::MUTED),
                "Save name",
                Tone::Aqua,
            ),
            Dialog::DuplicateCanvas { .. } => (
                "Enter duplicates · Esc cancels".to_string(),
                color(skin::MUTED),
                "Duplicate",
                Tone::Aqua,
            ),
            Dialog::PinAction(pin) => (
                if pin.build {
                    "Enter pins with Build · Esc cancels".to_string()
                } else {
                    "Enter pins with Ask · Esc cancels".to_string()
                },
                if pin.build {
                    color(WARN_ON_DARK)
                } else {
                    color(skin::MUTED)
                },
                "Pin action",
                Tone::Aqua,
            ),
            Dialog::ConfirmDelete { .. } => (
                "This can't be undone.".to_string(),
                color(ALERT_ON_DARK),
                "Delete canvas",
                Tone::Danger,
            ),
        };
        let mono = cx.theme().mono_font_family.clone();

        div()
            .flex_none()
            .w_full()
            .h(px(48.))
            .px(px(10.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .border_t_1()
            .border_color(alpha(skin::AQUA, 0.18))
            .bg(alpha(skin::DEEP, 0.45))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .font_family(mono)
                    .text_size(px(8.7))
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(px(11.))
                    .text_color(hint_color)
                    .child(hint),
            )
            .child(
                skin::button("aero-rail-dialog-cancel", "Cancel", Tone::Silver).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.cancel_dialog(window, cx)),
                ),
            )
            .child(
                skin::button("aero-rail-dialog-submit", primary, tone).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.submit_dialog(window, cx)),
                ),
            )
    }

    fn dialog_text_field(&self, window: &Window, invalid: bool, cx: &App) -> Div {
        let focused = self.dialog_input.focus_handle(cx).is_focused(window);
        let border = if invalid {
            color(ALERT_BORDER)
        } else if focused {
            color(skin::AQUA)
        } else {
            alpha(skin::EDGE, 0.95)
        };
        let ui_font = cx.theme().font_family.clone();

        div()
            .w_full()
            .h(px(32.))
            .flex()
            .items_center()
            .rounded(px(6.))
            .border_1()
            .border_color(border)
            .bg(color(skin::DEEP))
            .shadow(if focused {
                vec![shade(alpha(skin::AQUA, 0.30), 0., 0., 8., 0.)]
            } else {
                vec![]
            })
            .overflow_hidden()
            .child(
                Input::new(&self.dialog_input)
                    .appearance(false)
                    .bordered(false)
                    .focus_bordered(false)
                    .cleanable(false)
                    .w_full()
                    .h(px(30.))
                    .px(px(8.))
                    .text_size(px(13.))
                    .font_family(ui_font)
                    .text_color(color(skin::PAPER)),
            )
    }

    fn render_pin_form(&self, pin: &PinState, window: &Window, cx: &mut Context<Self>) -> Div {
        let canvas_label = self
            .canvas_name(pin.canvas_id)
            .map(display_canvas_name)
            .unwrap_or_else(|| "this canvas".to_string());
        let has_functions = !self.functions.is_empty();
        let whole_selected = pin.scope == PinScope::Whole;

        // ---- Scope ---------------------------------------------------------
        let scope_keys = div()
            .flex()
            .flex_row()
            .gap(px(6.))
            .w_full()
            .child(
                skin::button(
                    "aero-rail-pin-whole",
                    "Whole canvas",
                    if whole_selected {
                        Tone::Active
                    } else {
                        Tone::Dark
                    },
                )
                .flex_1()
                .rail_tip(
                    self.dialog.is_none(),
                    tip("Run every node on the active canvas"),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.set_pin_scope(PinScope::Whole, window, cx)
                })),
            )
            .child(
                skin::button(
                    "aero-rail-pin-function",
                    "One Function",
                    if whole_selected {
                        Tone::Dark
                    } else {
                        Tone::Active
                    },
                )
                .flex_1()
                .when(has_functions, |button| {
                    button
                        .rail_tip(
                            self.dialog.is_none(),
                            tip("Run one Function plus the nodes wired into it"),
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            let target = match this.dialog.as_ref() {
                                Some(Dialog::PinAction(current)) => match current.scope {
                                    PinScope::Function(id) => PinScope::Function(id),
                                    PinScope::Whole => match this.functions.first() {
                                        Some(function) => PinScope::Function(function.id),
                                        None => return,
                                    },
                                },
                                _ => return,
                            };
                            this.set_pin_scope(target, window, cx);
                        }))
                })
                .when(!has_functions, |button| {
                    button.opacity(0.42).rail_tip(
                        self.dialog.is_none(),
                        tip("No Function nodes on the active canvas yet"),
                    )
                }),
            );

        let scope_note: AnyElement = if whole_selected && self.counts.total() == 0 {
            div()
                .text_size(px(11.))
                .line_height(px(15.5))
                .text_color(color(WARN_ON_DARK))
                .child("This canvas has no nodes yet. Add a node on the canvas before pinning it.")
                .into_any_element()
        } else if whole_selected {
            div()
                .text_size(px(11.))
                .line_height(px(15.5))
                .text_color(alpha(skin::PAPER, 0.86))
                .child(format!(
                    "Runs the whole canvas — {}.",
                    counts_summary(self.counts)
                ))
                .into_any_element()
        } else {
            div()
                .text_size(px(11.))
                .line_height(px(15.5))
                .text_color(alpha(skin::PAPER, 0.86))
                .child("Runs the selected Function plus every prerequisite wired into it. Unrelated nodes stay out.")
                .into_any_element()
        };

        let mut scope_block = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .w_full()
            .child(field_label(
                format!("Pin from “{canvas_label}” · active canvas"),
                cx,
            ))
            .child(scope_keys)
            .child(scope_note);
        if let PinScope::Function(selected) = pin.scope {
            scope_block = scope_block.child(self.render_function_list(selected, cx));
        }

        // ---- Action name ---------------------------------------------------
        let mut name_block = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .w_full()
            .child(field_label("Action name", cx))
            .child(self.dialog_text_field(window, pin.error.is_some(), cx));
        match pin.error.as_deref() {
            Some(error) => name_block = name_block.child(error_line(error, cx)),
            None => {
                name_block = name_block.child(hint_line(
                    "Shown on the Actions list for this workspace.",
                    cx,
                ))
            }
        }

        // ---- Access --------------------------------------------------------
        let ask_selected = !pin.build;
        let access_block =
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .w_full()
                .child(field_label("Access when this action runs", cx))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.))
                        .w_full()
                        .child(
                            skin::button(
                                "aero-rail-pin-ask",
                                "Ask (default)",
                                if ask_selected {
                                    Tone::Active
                                } else {
                                    Tone::Dark
                                },
                            )
                            .flex_1()
                            .rail_tip(
                                self.dialog.is_none(),
                                tip("Read-only run: answer in chat, no workspace edits"),
                            )
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, _w, cx| this.set_pin_build(false, cx),
                            )),
                        )
                        .child(
                            skin::button(
                                "aero-rail-pin-build",
                                "Build",
                                if pin.build { Tone::Active } else { Tone::Dark },
                            )
                            .flex_1()
                            .rail_tip(
                                self.dialog.is_none(),
                                tip("Explicitly authorize workspace edits when this action runs"),
                            )
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, _w, cx| this.set_pin_build(true, cx),
                            )),
                        ),
                )
                .child(permission_panel(pin.build, cx));

        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .w_full()
            .child(scope_block)
            .child(name_block)
            .child(access_block)
            .child(inputs_hint(cx))
    }

    fn render_function_list(&self, selected: NodeId, cx: &mut Context<Self>) -> AnyElement {
        let ui_font = cx.theme().font_family.clone();
        let mono = cx.theme().mono_font_family.clone();

        let mut list = div()
            .id("aero-rail-function-list")
            .relative()
            .flex_none()
            .w_full()
            .max_h(px(122.))
            .flex()
            .flex_col()
            .gap(px(3.))
            .pr(px(6.))
            .overflow_y_scroll()
            .track_scroll(&self.function_scroll);

        if self.functions.is_empty() {
            list = list.child(
                div()
                    .flex_none()
                    .w_full()
                    .px(px(8.))
                    .py(px(7.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(alpha(skin::PAPER, 0.14))
                    .bg(alpha(skin::DEEP, 0.45))
                    .text_size(px(11.))
                    .line_height(px(15.5))
                    .text_color(alpha(skin::PAPER, 0.82))
                    .child(
                        "No Function nodes on this canvas yet. Add one, or pin the whole canvas.",
                    ),
            );
        }

        for (index, function) in self.functions.iter().enumerate() {
            let is_selected = function.id == selected;
            let title = display_function_title(&function.title);
            let id = function.id;
            let row = div()
                .id(("aero-rail-function", index))
                .flex_none()
                .w_full()
                .h(px(30.))
                .px(px(7.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .rounded(px(5.))
                .border_1()
                .cursor_pointer()
                .rail_tip(
                    self.dialog.is_none(),
                    tip(format!("Pin “{title}” and its prerequisites")),
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.set_pin_scope(PinScope::Function(id), window, cx)
                }))
                .when(is_selected, |this| {
                    this.border_color(alpha(skin::AQUA, 0.82))
                        .bg(alpha(skin::AQUA, 0.20))
                        .shadow(vec![shade(alpha(skin::AQUA, 0.22), 0., 0., 7., 0.)])
                })
                .when(!is_selected, |this| {
                    this.border_color(alpha(skin::PAPER, 0.13))
                        .bg(alpha(skin::PAPER, 0.045))
                        .hover(|style| {
                            style
                                .border_color(alpha(skin::AQUA, 0.60))
                                .bg(alpha(skin::AQUA, 0.10))
                        })
                })
                .child(if is_selected {
                    skin::led(skin::AQUA).into_any_element()
                } else {
                    recessed_pip().into_any_element()
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .font_family(ui_font.clone())
                        .text_size(px(11.5))
                        .font_weight(if is_selected {
                            FontWeight::BOLD
                        } else {
                            FontWeight::SEMIBOLD
                        })
                        .line_height(px(15.))
                        .text_color(if is_selected {
                            color(skin::PAPER)
                        } else {
                            alpha(skin::PAPER, 0.88)
                        })
                        .child(title),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(mono.clone())
                        .text_size(px(8.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(if is_selected {
                            mix(skin::AQUA, skin::PAPER, 0.35)
                        } else {
                            color(skin::MUTED)
                        })
                        .child(if is_selected { "SELECTED" } else { "FUNCTION" }),
                );
            list = list.child(row);
        }

        list.child(scroll_overlay(
            &self.function_scroll,
            ScrollbarShow::Scrolling,
        ))
        .into_any_element()
    }

    fn render_delete_form(&self, canvas_id: Uuid, name: &str, cx: &App) -> Div {
        let display = display_canvas_name(name);
        let action_count = self.action_count_for(canvas_id);
        let is_active = self.active_id == Some(canvas_id);
        let ui_font = cx.theme().font_family.clone();

        let mut facts = div().flex().flex_col().gap(px(5.)).w_full();
        facts = facts.child(permanent_fact(
            "Deletes the canvas graph: every node, wire, note, and drawing on it.",
            &ui_font,
        ));
        facts = facts.child(permanent_fact(
            &match action_count {
                0 => "No saved actions are pinned to this canvas.".to_string(),
                1 => "Also removes 1 pinned action saved on this canvas.".to_string(),
                n => format!("Also removes {n} pinned actions saved on this canvas."),
            },
            &ui_font,
        ));
        if is_active {
            facts = facts.child(permanent_fact(
                "This canvas is open right now; another canvas will take its place on the rail.",
                &ui_font,
            ));
        }

        div()
            .flex()
            .flex_col()
            .gap(px(9.))
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .w_full()
                    .px(px(10.))
                    .py(px(9.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(alpha(ALERT_BORDER, 0.50))
                    .bg(alpha(DANGER_RED, 0.18))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(DANGER_LED))
                            .child(
                                div()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_size(px(9.))
                                    .font_weight(FontWeight::BOLD)
                                    .line_height(px(12.))
                                    .text_color(color(ALERT_ON_DARK))
                                    .child("PERMANENT · CANNOT BE UNDONE"),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .font_family(ui_font.clone())
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(px(18.))
                            .text_color(color(skin::PAPER))
                            .child(format!("Delete “{display}”?")),
                    )
                    .child(
                        div()
                            .w_full()
                            .font_family(ui_font)
                            .text_size(px(11.5))
                            .line_height(px(16.5))
                            .text_color(alpha(skin::PAPER, 0.88))
                            .child("This removes the canvas from this workspace for good. Other canvases are not touched."),
                    ),
            )
            .child(facts)
    }
}

impl Render for Rail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = if self.collapsed {
            COLLAPSED_WIDTH
        } else {
            EXPANDED_WIDTH
        };
        let panel = if self.collapsed {
            self.render_collapsed(cx)
        } else {
            self.render_expanded(cx)
        };

        let mut root = div()
            .id("aero-rail-root")
            .relative()
            .flex_none()
            .w(px(width))
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(panel);

        if self.dialog.is_some() {
            let viewport = window.viewport_size();
            let overlay = self.render_dialog(viewport, window, cx);
            // Deferred + anchored to the window origin: the modal covers the
            // whole app and paints above sibling panes, never clipped by the
            // narrow rail column or an ancestor's overflow.
            root = root.child(deferred(
                anchored().position(point(px(0.), px(0.))).child(overlay),
            ));
        }
        root
    }
}

// ---------------------------------------------------------------------------
// Small pure helpers
// ---------------------------------------------------------------------------

fn color(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

fn alpha(hex: u32, a: f32) -> Hsla {
    Hsla::from(rgb(hex)).opacity(a.clamp(0.0, 1.0))
}

/// Linear sRGB mix (`t = 0` → `a`, `t = 1` → `b`), opaque.
fn mix(a: u32, b: u32, t: f32) -> Hsla {
    let t = t.clamp(0.0, 1.0);
    let (a, b) = (rgb(a), rgb(b));
    Hsla::from(rgb_from_rgba(
        a.r + (b.r - a.r) * t,
        a.g + (b.g - a.g) * t,
        a.b + (b.b - a.b) * t,
    ))
}

fn rgb_from_rgba(r: f32, g: f32, b: f32) -> gpui::Rgba {
    gpui::Rgba {
        r: r.clamp(0.0, 1.0),
        g: g.clamp(0.0, 1.0),
        b: b.clamp(0.0, 1.0),
        a: 1.0,
    }
}

fn vgrad(top: Hsla, bottom: Hsla) -> Background {
    linear_gradient(
        180.,
        linear_color_stop(top, 0.0),
        linear_color_stop(bottom, 1.0),
    )
}

fn shade(color: Hsla, x: f32, y: f32, blur: f32, spread: f32) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(x), px(y)),
        blur_radius: px(blur),
        spread_radius: px(spread),
    }
}

/// Glossy aqua glass used by the active canvas tab and the transport keys.
fn tab_glass_bg() -> Background {
    linear_gradient(
        105.,
        linear_color_stop(mix(skin::AQUA, skin::PAPER, 0.42), 0.0),
        linear_color_stop(mix(skin::AQUA, skin::DEEP, 0.08), 1.0),
    )
}

/// Recessed circular pip for unselected tabs and Function rows.
fn recessed_pip() -> Div {
    div()
        .flex_none()
        .size(px(8.))
        .rounded_full()
        .border_1()
        .border_color(alpha(skin::AQUA, 0.50))
        .bg(alpha(skin::DEEP, 0.65))
}

/// Short left meta label for a pinned action row. A stale target gets a
/// concise word that fits the narrow row (the row/run tooltips keep the full
/// explanation instead of truncating "Function missing" mid-word).
fn action_meta_label(missing: bool, canvas_label: &str) -> String {
    if missing {
        "Missing".to_string()
    } else {
        canvas_label.to_uppercase()
    }
}

/// Attach a tooltip only while no rail modal is open. Beyond avoiding
/// visual noise, omitting the builder while the dialog overlay is shown lets
/// GPUI drop any pending/visible tooltip on the underlying rail controls
/// instead of painting it over the modal scrim.
trait RailTooltipExt: Sized {
    fn rail_tip(
        self,
        enabled: bool,
        build: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) -> Self;
}

impl RailTooltipExt for Stateful<Div> {
    fn rail_tip(
        self,
        enabled: bool,
        build: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) -> Self {
        if enabled { self.tooltip(build) } else { self }
    }
}

fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

fn scroll_overlay(handle: &ScrollHandle, show: ScrollbarShow) -> AnyElement {
    div()
        .absolute()
        .inset_0()
        .child(Scrollbar::vertical(handle).scrollbar_show(show))
        .into_any_element()
}

fn field_label(text: impl Into<SharedString>, cx: &App) -> Div {
    let text: SharedString = text.into().to_uppercase().into();
    truncate_line(
        text,
        cx.theme().mono_font_family.clone(),
        9.,
        FontWeight::BOLD,
        12.,
        mix(skin::AQUA, skin::PAPER, 0.35),
    )
}

/// One truncated line with a definite pixel width. A `truncate()` div placed
/// straight into a flex column measures against an indefinite width in GPUI
/// 0.2.2 and clips (or collapses) instead of adding an ellipsis; an explicit
/// width keeps truncation deterministic on the fixed-width rail.
#[allow(clippy::too_many_arguments)]
fn fixed_truncate_line(
    text: impl Into<SharedString>,
    width: f32,
    font: SharedString,
    size: f32,
    weight: FontWeight,
    line_height: f32,
    text_color: Hsla,
) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .truncate()
        .font_family(font)
        .text_size(px(size))
        .font_weight(weight)
        .line_height(px(line_height))
        .text_color(text_color)
        .child(text.into())
}

/// Flexible-width truncated line for dialog labels: the truncating div is a
/// `flex_1` item inside a single-child flex row so it receives a definite
/// width from its parent row.
#[allow(clippy::too_many_arguments)]
fn truncate_line(
    text: impl Into<SharedString>,
    font: SharedString,
    size: f32,
    weight: FontWeight,
    line_height: f32,
    text_color: Hsla,
) -> Div {
    div().min_w(px(0.)).flex().flex_row().child(
        div()
            .flex_1()
            .min_w(px(0.))
            .truncate()
            .font_family(font)
            .text_size(px(size))
            .font_weight(weight)
            .line_height(px(line_height))
            .text_color(text_color)
            .child(text.into()),
    )
}

fn hint_line(text: &str, cx: &App) -> Div {
    div()
        .w_full()
        .font_family(cx.theme().font_family.clone())
        .text_size(px(10.5))
        .line_height(px(14.5))
        .text_color(alpha(skin::PAPER, 0.66))
        .child(text.to_string())
}

fn error_line(text: &str, cx: &App) -> Div {
    div()
        .w_full()
        .font_family(cx.theme().font_family.clone())
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .line_height(px(14.5))
        .text_color(color(ALERT_ON_DARK))
        .child(text.to_string())
}

fn permanent_fact(text: &str, ui_font: &SharedString) -> Div {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(5.))
        .w_full()
        .child(
            div()
                .flex_none()
                .pt(px(1.))
                .text_size(px(9.))
                .line_height(px(14.))
                .text_color(alpha(skin::AQUA, 0.9))
                .child("▸"),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .font_family(ui_font.clone())
                .text_size(px(11.))
                .line_height(px(16.))
                .text_color(alpha(skin::PAPER, 0.84))
                .child(text.to_string()),
        )
}

/// Read-only vs. workspace-authorized explanation in the pin dialog.
fn permission_panel(build: bool, cx: &App) -> Div {
    let ui_font = cx.theme().font_family.clone();
    if build {
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(7.))
            .px(px(9.))
            .py(px(7.))
            .rounded(px(5.))
            .border_1()
            .border_color(alpha(WARN, 0.55))
            .bg(alpha(WARN, 0.10))
            .child(div().flex_none().pt(px(3.)).child(skin::led(WARN)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .flex_1()
                    .min_w(px(0.))
                    .child(
                        div()
                            .font_family(ui_font.clone())
                            .text_size(px(11.))
                            .font_weight(FontWeight::BOLD)
                            .line_height(px(15.))
                            .text_color(color(WARN_ON_DARK))
                            .child("Build authorizes workspace edits."),
                    )
                    .child(
                        div()
                            .font_family(ui_font)
                            .text_size(px(10.5))
                            .line_height(px(15.))
                            .text_color(alpha(skin::PAPER, 0.90))
                            .child("When this action runs, the agent may create, edit, and delete files and run tools in the trusted workspace. Pin Build only for actions you trust."),
                    ),
            )
    } else {
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(7.))
            .px(px(9.))
            .py(px(7.))
            .rounded(px(5.))
            .border_1()
            .border_color(alpha(skin::AQUA, 0.28))
            .bg(alpha(skin::AQUA, 0.08))
            .child(div().flex_none().pt(px(3.)).child(skin::led(skin::AQUA)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .font_family(ui_font)
                    .text_size(px(10.5))
                    .line_height(px(15.))
                    .text_color(alpha(skin::PAPER, 0.90))
                    .child("Ask is the default and is read-only: the action answers in chat and does not edit workspace files."),
            )
    }
}

/// The `{{name}}` inputs hint shown at the bottom of the pin dialog.
fn inputs_hint(cx: &App) -> Div {
    let mono = cx.theme().mono_font_family.clone();
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.))
        .px(px(8.))
        .py(px(6.))
        .rounded(px(5.))
        .border_1()
        .border_color(alpha(skin::AQUA, 0.24))
        .bg(alpha(skin::DEEP, 0.42))
        .child(
            div()
                .flex_none()
                .h(px(17.))
                .px(px(5.))
                .flex()
                .items_center()
                .rounded(px(3.))
                .border_1()
                .border_color(alpha(skin::AQUA, 0.50))
                .bg(alpha(skin::AQUA, 0.14))
                .font_family(mono)
                .text_size(px(9.))
                .font_weight(FontWeight::BOLD)
                .line_height(px(11.))
                .text_color(mix(skin::AQUA, skin::PAPER, 0.35))
                .child("{{name}}"),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .font_family(cx.theme().font_family.clone())
                .text_size(px(10.5))
                .line_height(px(14.5))
                .text_color(alpha(skin::PAPER, 0.86))
                .child("Inputs: write {{name}} in node text to create a fill-in value that aero asks for each time the action runs."),
        )
}

fn mono_family(cx: &App) -> SharedString {
    cx.theme().mono_font_family.clone()
}

/// Helper kept separate so callers cannot accidentally pass a different
/// palette to the count pill.
fn count_pill(count: usize, cx: &App) -> Div {
    div()
        .flex_none()
        .h(px(15.))
        .px(px(4.))
        .flex()
        .items_center()
        .rounded(px(3.))
        .border_1()
        .border_color(alpha(skin::PAPER, 0.10))
        .bg(alpha(skin::PAPER, 0.10))
        .font_family(mono_family(cx))
        .text_size(px(8.5))
        .font_weight(FontWeight::BOLD)
        .line_height(px(11.))
        .text_color(alpha(skin::PAPER, 0.84))
        .child(count.to_string())
}

// ---------------------------------------------------------------------------
// Pure naming / validation helpers (unit-tested below)
// ---------------------------------------------------------------------------

/// Trim and validate a canvas or action name typed into a dialog. Mirrors the
/// canvas book's rules exactly (non-empty, at most 80 characters, no control
/// characters, no path separators) so inline errors match what persistence
/// would accept.
fn clean_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a name.".to_string());
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(format!("Names can be at most {MAX_NAME_CHARS} characters."));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Names can't contain line breaks or control characters.".to_string());
    }
    if trimmed.contains(['/', '\\']) {
        return Err("Names can't contain / or \\.".to_string());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("That name is reserved; pick another.".to_string());
    }
    Ok(trimmed.to_string())
}

/// True when another canvas already uses `name` (trimmed, case-insensitive).
fn canvas_name_taken(canvases: &[CanvasSummary], name: &str, except: Option<Uuid>) -> bool {
    canvases
        .iter()
        .any(|canvas| Some(canvas.id) != except && same_name(&canvas.name, name))
}

/// True when any pinned action already uses `name` (unique across the whole
/// workspace, regardless of canvas).
fn action_name_taken(actions: &[ActionSummary], name: &str) -> bool {
    actions.iter().any(|action| same_name(&action.name, name))
}

fn display_canvas_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "Untitled canvas".to_string()
    } else {
        trimmed.to_string()
    }
}

fn display_function_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        "Untitled function".to_string()
    } else {
        trimmed.to_string()
    }
}

fn display_action_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "Untitled action".to_string()
    } else {
        trimmed.to_string()
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Suggest a non-colliding name for a duplicate, mirroring the canvas book's
/// `… copy`, `… copy 2`, … scheme and its 80-character ceiling.
fn duplicate_suggestion(canvases: &[CanvasSummary], source_name: &str) -> String {
    let base: String = display_canvas_name(source_name)
        .chars()
        .take(MAX_NAME_CHARS.saturating_sub(32))
        .collect();
    let base = base.trim_end();
    for number in 1..=9999usize {
        let suffix = if number == 1 {
            " copy".to_string()
        } else {
            format!(" copy {number}")
        };
        let max_base = MAX_NAME_CHARS.saturating_sub(suffix.chars().count());
        let mut shortened: String = base.chars().take(max_base).collect();
        while shortened.ends_with(' ') {
            shortened.pop();
        }
        if shortened.is_empty() {
            shortened.push_str("Canvas");
        }
        let candidate = format!("{shortened}{suffix}");
        if !canvas_name_taken(canvases, &candidate, None) {
            return candidate;
        }
    }
    format!("Canvas copy {}", canvases.len() + 1)
}

/// `"1 action"`, `"2 actions"`, `"No actions"`.
fn action_count_text(count: usize) -> String {
    match count {
        0 => "No actions".to_string(),
        1 => "1 action".to_string(),
        n => format!("{n} actions"),
    }
}

fn count_of(count: usize, singular: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {singular}s")
    }
}

/// `"4 nodes: 2 Functions · 1 System · 1 Note"`.
fn counts_summary(counts: NodeCounts) -> String {
    let mut parts = Vec::with_capacity(3);
    if counts.functions > 0 {
        parts.push(count_of(counts.functions, "Function"));
    }
    if counts.systems > 0 {
        parts.push(count_of(counts.systems, "System"));
    }
    if counts.notes > 0 {
        parts.push(count_of(counts.notes, "Note"));
    }
    format!(
        "{}: {}",
        count_of(counts.total(), "node"),
        parts.join(" · ")
    )
}

// ---------------------------------------------------------------------------
// Small custom keys (glass keys and collapsed tiles)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyTone {
    Glass,
    Danger,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MiniTone {
    Run,
    Build,
    Add,
}

/// Compact key used by the canvas manage strip and the dialogs' small glyph
/// buttons. Full-size primary actions use [`skin::button`].
fn glass_key(
    id: impl Into<ElementId>,
    label: &'static str,
    tone: KeyTone,
    enabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let mono = cx.theme().mono_font_family.clone();
    let (
        top,
        low,
        border,
        text,
        hover_top,
        hover_low,
        hover_border,
        hover_text,
        press_top,
        press_low,
    ) = match tone {
        KeyTone::Glass => (
            alpha(skin::PAPER, 0.14),
            alpha(skin::PAPER, 0.04),
            alpha(skin::AQUA, 0.40),
            color(skin::PAPER),
            alpha(skin::AQUA, 0.34),
            alpha(skin::AQUA, 0.14),
            alpha(skin::AQUA, 0.90),
            color(skin::PAPER),
            alpha(skin::DEEP, 0.72),
            alpha(skin::DEEP, 0.42),
        ),
        KeyTone::Danger => (
            alpha(DANGER_RED, 0.46),
            alpha(0x8A1D26, 0.50),
            alpha(ALERT_BORDER, 0.42),
            color(0xFFD9D2),
            alpha(0xD9574F, 0.72),
            alpha(0x9A2029, 0.72),
            color(ALERT_BORDER),
            color(0xFFF6F1),
            alpha(0x7C1820, 0.82),
            alpha(0x8A1D26, 0.82),
        ),
    };

    div()
        .id(id)
        .flex_1()
        .h(px(MANAGE_KEY_HEIGHT))
        .px(px(3.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .border_1()
        .border_color(border)
        .bg(vgrad(top, low))
        .font_family(mono)
        .text_size(px(9.5))
        .font_weight(FontWeight::BOLD)
        .line_height(px(12.))
        .text_color(text)
        .whitespace_nowrap()
        .when(enabled, |key| {
            key.cursor_pointer()
                .hover(move |style| {
                    style
                        .bg(vgrad(hover_top, hover_low))
                        .border_color(hover_border)
                        .text_color(hover_text)
                })
                .active(move |style| style.bg(vgrad(press_top, press_low)))
        })
        .when(!enabled, |key| key.opacity(0.42))
        .child(label)
}

/// Compact tile used in the collapsed rail (index badges, add key, run keys).
fn mini_key(
    id: impl Into<ElementId>,
    label: &'static str,
    tone: MiniTone,
    mono: &SharedString,
) -> Stateful<Div> {
    let (top, low, border, text, hover_border) = match tone {
        MiniTone::Run => (
            mix(skin::AQUA, skin::PAPER, 0.42),
            mix(skin::AQUA, skin::DEEP, 0.08),
            mix(skin::AQUA, skin::DEEP, 0.52),
            color(skin::INK),
            alpha(skin::PAPER, 0.85),
        ),
        MiniTone::Build => (
            mix(skin::LIME, skin::PAPER, 0.38),
            mix(skin::LIME, skin::DEEP, 0.10),
            mix(skin::LIME, skin::DEEP, 0.58),
            color(skin::INK),
            alpha(skin::PAPER, 0.85),
        ),
        MiniTone::Add => (
            mix(skin::LCD, skin::AQUA, 0.30),
            mix(skin::DEEP, skin::AQUA, 0.10),
            alpha(skin::AQUA, 0.42),
            mix(skin::AQUA, skin::PAPER, 0.35),
            alpha(skin::AQUA, 0.88),
        ),
    };
    let hover_top = match tone {
        MiniTone::Add => mix(skin::LCD, skin::AQUA, 0.48),
        MiniTone::Run => mix(skin::AQUA, skin::PAPER, 0.55),
        MiniTone::Build => mix(skin::LIME, skin::PAPER, 0.52),
    };
    let hover_low = match tone {
        MiniTone::Add => mix(skin::DEEP, skin::AQUA, 0.22),
        MiniTone::Build => mix(skin::LIME, skin::DEEP, 0.02),
        MiniTone::Run => mix(skin::AQUA, skin::DEEP, 0.0),
    };

    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .border_1()
        .border_color(border)
        .bg(vgrad(top, low))
        .shadow(vec![
            shade(alpha(skin::DEEP, 0.50), 0., 2., 3., -1.),
            shade(alpha(skin::PAPER, 0.36), 0., 1., 0., 0.),
        ])
        .cursor_pointer()
        .font_family(mono.clone())
        .text_size(px(13.))
        .font_weight(FontWeight::BOLD)
        .line_height(px(15.))
        .text_color(text)
        .hover(move |style| {
            style
                .bg(vgrad(hover_top, hover_low))
                .border_color(hover_border)
        })
        .active(|style| style.bg(alpha(skin::DEEP, 0.85)))
        .child(label)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Graph, NodeKind};

    fn canvas(id: Uuid, name: &str) -> CanvasSummary {
        CanvasSummary {
            id,
            name: name.to_string(),
        }
    }

    fn action(id: Uuid, canvas_id: Uuid, name: &str) -> ActionSummary {
        ActionSummary {
            id,
            canvas_id,
            node_id: None,
            name: name.to_string(),
            build: false,
        }
    }

    #[test]
    fn clean_name_trims_and_accepts_unicode() {
        assert_eq!(
            clean_name("  Landing page  "),
            Ok("Landing page".to_string())
        );
        assert_eq!(
            clean_name("ünïcode — canvas"),
            Ok("ünïcode — canvas".to_string())
        );
        // Surrounding whitespace is trimmed before the length check.
        let padded = format!("  {}  ", "a".repeat(MAX_NAME_CHARS));
        assert_eq!(clean_name(&padded).unwrap().chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn clean_name_rejects_empty_overlong_and_unsafe_names() {
        assert!(clean_name("").is_err());
        assert!(clean_name("   \t  ").is_err());
        assert!(clean_name("line\nbreak").is_err());
        assert!(clean_name("tab\tname").is_err());

        // 80 characters pass, 81 fail (counted as characters, not bytes).
        assert!(clean_name(&"a".repeat(MAX_NAME_CHARS)).is_ok());
        let over = "é".repeat(MAX_NAME_CHARS + 1);
        assert!(clean_name(&over).is_err());

        assert!(clean_name("a/b").is_err());
        assert!(clean_name("a\\b").is_err());
        assert!(clean_name(".").is_err());
        assert!(clean_name("..").is_err());
        // Ordinary dots inside a name are fine.
        assert_eq!(clean_name("v1.2 notes"), Ok("v1.2 notes".to_string()));
    }

    #[test]
    fn display_names_have_readable_fallbacks() {
        assert_eq!(display_canvas_name("  "), "Untitled canvas");
        assert_eq!(display_canvas_name(" Main "), "Main");
        assert_eq!(display_function_title(""), "Untitled function");
        assert_eq!(display_function_title(" Slug "), "Slug");
        assert_eq!(display_action_name("   "), "Untitled action");
        assert_eq!(display_action_name(" Summarize "), "Summarize");
    }

    #[test]
    fn canvas_name_taken_is_case_insensitive_and_can_exclude_self() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let canvases = vec![canvas(a, "Main graph"), canvas(b, "Landing page")];

        assert!(canvas_name_taken(&canvases, "main graph", None));
        assert!(canvas_name_taken(&canvases, "  LANDING PAGE ", None));
        assert!(!canvas_name_taken(&canvases, "Pricing", None));
        // Renaming a canvas to its own name (different case) is not a clash
        // with itself, only with other canvases.
        assert!(!canvas_name_taken(&canvases, "MAIN GRAPH", Some(a)));
        assert!(canvas_name_taken(&canvases, "Landing page", Some(a)));
    }

    #[test]
    fn action_name_taken_is_global_and_case_insensitive() {
        let c1 = Uuid::new_v4();
        let c2 = Uuid::new_v4();
        let a1 = Uuid::new_v4();
        let a2 = Uuid::new_v4();
        let actions = vec![
            action(a1, c1, "Summarize the release"),
            action(a2, c2, "Write slug tests"),
        ];
        // Unique across canvases, not just within the source canvas.
        assert!(action_name_taken(&actions, "write slug tests"));
        assert!(action_name_taken(&actions, "  SUMMARIZE THE RELEASE "));
        assert!(!action_name_taken(&actions, "Draft release notes"));
        assert!(!action_name_taken(&[], "Anything"));
    }

    #[test]
    fn duplicate_suggestion_avoids_collisions() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        let empty: Vec<CanvasSummary> = Vec::new();
        assert_eq!(duplicate_suggestion(&empty, "Main"), "Main copy");

        let one = vec![canvas(a, "Main")];
        assert_eq!(duplicate_suggestion(&one, "Main"), "Main copy");

        let two = vec![canvas(a, "Main"), canvas(b, "Main copy")];
        assert_eq!(duplicate_suggestion(&two, "Main"), "Main copy 2");

        // Collision checks are trimmed and case-insensitive.
        let three = vec![
            canvas(a, "Main"),
            canvas(b, " main COPY "),
            canvas(c, "Main copy 2"),
        ];
        assert_eq!(duplicate_suggestion(&three, "Main"), "Main copy 3");

        // A blank source name falls back to the display name.
        let blank = vec![canvas(a, "")];
        assert_eq!(duplicate_suggestion(&blank, "  "), "Untitled canvas copy");
    }

    #[test]
    fn duplicate_suggestion_respects_the_name_ceiling() {
        let long = "A very long canvas name that keeps going and going to test the limit";
        assert!(long.chars().count() > 60);
        let canvases = vec![canvas(Uuid::new_v4(), long)];
        let suggestion = duplicate_suggestion(&canvases, long);
        assert!(suggestion.ends_with(" copy"));
        assert!(suggestion.chars().count() <= MAX_NAME_CHARS);
        assert!(clean_name(&suggestion).is_ok());

        let mut taken = canvases.clone();
        taken.push(canvas(Uuid::new_v4(), &suggestion));
        let second = duplicate_suggestion(&taken, long);
        assert!(second.ends_with(" copy 2"));
        assert!(second.chars().count() <= MAX_NAME_CHARS);
        assert!(!canvas_name_taken(&taken, &second, None));
        assert!(clean_name(&second).is_ok());
    }

    #[test]
    fn stale_action_meta_uses_concise_missing_label() {
        assert_eq!(action_meta_label(true, "Linkboard MVP"), "Missing");
        assert_eq!(action_meta_label(false, "Linkboard MVP"), "LINKBOARD MVP");
        assert!(
            action_meta_label(true, "Linkboard MVP").chars().count() <= "Missing".chars().count()
        );
    }

    #[test]
    fn action_and_node_count_labels() {
        assert_eq!(action_count_text(0), "No actions");
        assert_eq!(action_count_text(1), "1 action");
        assert_eq!(action_count_text(5), "5 actions");

        let counts = NodeCounts {
            functions: 2,
            systems: 1,
            notes: 0,
        };
        assert_eq!(counts.total(), 3);
        assert_eq!(counts_summary(counts), "3 nodes: 2 Functions · 1 System");
        assert_eq!(
            counts_summary(NodeCounts {
                functions: 1,
                systems: 0,
                notes: 0,
            }),
            "1 node: 1 Function"
        );
        assert_eq!(counts_summary(NodeCounts::default()), "0 nodes: ");
    }

    #[test]
    fn snapshot_keeps_only_function_ids_and_titles() {
        let mut graph = Graph::new();
        graph
            .add_node(NodeKind::Function, "Summarize notes", "Body one", 0.0, 0.0)
            .unwrap();
        graph
            .add_node(NodeKind::System, "Guardrails", "Rules", 10.0, 0.0)
            .unwrap();
        graph
            .add_node(NodeKind::Function, "  ", "Body two", 20.0, 0.0)
            .unwrap();
        graph
            .add_node(NodeKind::Note, "Remember", "Note body", 30.0, 0.0)
            .unwrap();

        let mut functions = Vec::new();
        let mut counts = NodeCounts::default();
        for node in graph.nodes() {
            match node.kind {
                NodeKind::Function => {
                    counts.functions += 1;
                    functions.push(FunctionSummary {
                        id: node.id,
                        title: node.title.clone(),
                    });
                }
                NodeKind::System => counts.systems += 1,
                NodeKind::Note => counts.notes += 1,
            }
        }

        assert_eq!(functions.len(), 2);
        assert_eq!(counts.total(), 4);
        assert_eq!(functions[0].title, "Summarize notes");
        assert_eq!(
            display_function_title(&functions[1].title),
            "Untitled function"
        );
        // Only non-Function kinds are missing from the function list.
        assert!(
            !functions
                .iter()
                .any(|function| function.title == "Guardrails")
        );
        assert!(
            !functions
                .iter()
                .any(|function| function.title == "Remember")
        );
        // FunctionSummary carries an id + title only, not the full node body.
        assert_eq!(
            std::mem::size_of::<FunctionSummary>(),
            std::mem::size_of::<(NodeId, String)>()
        );
    }
}
