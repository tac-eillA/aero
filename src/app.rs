//! Application shell for aero.
//!
//! `AeroApp` owns the window's top-level view: the chrome header, the LCD
//! status strip, the central Graph / Chat / model-picker panels, modal
//! dialogs, and all orchestration between `store`, `editor`, `agent` and the
//! UI. Panel rendering lives in sibling modules under `src/app/`.

mod actions;
mod canvas_ops;
mod canvases;
mod chat;
mod chrome;
mod dialogs;
mod graph_tab;
mod key_guard;
mod persist;
mod state;
mod ui;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gpui::*;
use gpui_component::ActiveTheme as _;
use gpui_component::input::{InputEvent, InputState};
use uuid::Uuid;

use aero::canvases::CanvasBook;
use aero::design as d;

use crate::action_panel::ActionPanel;
use crate::agent::{self, LocalConfig, Model, Source};
use crate::dictate::{Dictate, DictateEvent};
use crate::editor::{Editor, EditorEvent};
use crate::graph::Graph;
use crate::picker::{Picker, PickerEvent};
use crate::rail::Rail;
use crate::selection::{self, ModelReadiness, Selection, SelectionEvent};
use crate::store::{
    AppendTurnOutcome, ConversationId, Settings, Store, TranscriptEntry, TurnStorageLimitError,
};

use aero::gesture::Region;

use persist::AutosaveGate;
use state::*;

/// How long editor changes settle before the workspace graph is autosaved.
const AUTOSAVE_DEBOUNCE_MS: u64 = 650;

/// Result of one background or synchronous conversation append. A permanent
/// storage-limit turn is exported to a full recovery copy before this error is
/// returned so it is applied once and cannot wedge retries forever.
#[derive(Clone, Debug)]
enum AppendIoError {
    Retryable(String),
    StorageLimit {
        message: String,
        recovery_path: String,
        recovery_warning: Option<String>,
    },
}
type AppendIoResult = Result<AppendTurnOutcome, AppendIoError>;
type AppendOutcomeCell = Arc<(Mutex<Option<AppendIoResult>>, Condvar)>;
type MemorySaveOutcome = Arc<(Mutex<Option<Result<(), String>>>, Condvar)>;

fn store_append_turn(
    store: &Store,
    workspace: &std::path::Path,
    conversation: ConversationId,
    entries: &[TranscriptEntry],
    continuation_name: Option<String>,
) -> AppendIoResult {
    match store.append_turn_continuing_with_warning(
        workspace,
        conversation,
        entries,
        continuation_name.as_deref(),
    ) {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if let Some(limit) = err.downcast_ref::<TurnStorageLimitError>() {
                let message = limit.message.clone();
                match store.save_exceptional_tail_copy(conversation, entries) {
                    Ok((path, warning)) => Err(AppendIoError::StorageLimit {
                        message,
                        recovery_path: path.display().to_string(),
                        recovery_warning: warning,
                    }),
                    Err(export_err) => Err(AppendIoError::Retryable(format!(
                        "{message}; saving a recovery copy also failed ({export_err:#}), so the unsaved turn is still kept for retry"
                    ))),
                }
            } else {
                Err(AppendIoError::Retryable(format!("{err:#}")))
            }
        }
    }
}

/// One conversation append currently executing off the UI thread. The shared
/// outcome lets a synchronous flush (switch/close/quit) wait for the in-flight
/// write and apply it exactly once instead of issuing a duplicate append.
struct ChatWriteFlight {
    token: u64,
    workspace: PathBuf,
    conversation: ConversationId,
    outcome: AppendOutcomeCell,
}

/// One workspace-memory save executing off the UI thread. Kept separate from
/// conversation writes because memory is unrelated to the transcript order.
struct MemorySaveFlight {
    token: u64,
    workspace: PathBuf,
    workspace_name: String,
    text: String,
    outcome: MemorySaveOutcome,
}
/// How often the foreground task drains events from a running agent.
const RUN_POLL_MS: u64 = 24;
/// Maximum events applied from the agent queue per UI pump tick.
const RUN_PUMP_MAX_EVENTS: usize = 256;
/// Maximum agent payload bytes applied per UI pump tick (a single larger
/// event is still applied whole so it cannot stall the stream).
const RUN_PUMP_MAX_BYTES: usize = 128 * 1024;
/// Lifetime of transient (non-error) banners.
const BANNER_LIFETIME: Duration = Duration::from_secs(5);

/// What opening the model picker should do right now. Kept pure so mutual
/// exclusion with the build preview, rail dialogs and other busy views can be
/// regression-tested without a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerGate {
    Open,
    AlreadyOpen,
    CancelPreviewAndOpen,
    Refuse(Option<&'static str>),
}

#[allow(clippy::too_many_arguments)]
fn picker_gate(
    rail_dialog_open: bool,
    modal_open: bool,
    running: bool,
    dictating: bool,
    action_busy: bool,
    selection_running: bool,
    build_preview_pending: bool,
    picker_open: bool,
) -> PickerGate {
    if rail_dialog_open {
        return PickerGate::Refuse(Some(
            "Close the open canvas or action dialog before changing models.",
        ));
    }
    if modal_open {
        return PickerGate::Refuse(None);
    }
    if running {
        return PickerGate::Refuse(Some("Stop the current reply before changing models."));
    }
    if dictating {
        return PickerGate::Refuse(Some("Close Dictate before changing models."));
    }
    if action_busy {
        return PickerGate::Refuse(Some("Close the action before changing models."));
    }
    if selection_running {
        return PickerGate::Refuse(Some("Stop the capture job before changing models."));
    }
    if build_preview_pending {
        return PickerGate::CancelPreviewAndOpen;
    }
    if picker_open {
        return PickerGate::AlreadyOpen;
    }
    PickerGate::Open
}

/// What a completed background build preview may do with the modal now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewCompletionGate {
    /// Another app modal is open; silently drop the stale preview.
    ModalOpen,
    /// A mutually exclusive view/dialog owns the screen; drop it with a retry hint.
    Occupied,
    /// A reply is streaming; keep the running-specific retry hint.
    Running,
    /// Safe to open the build authorization dialog (after stale checks).
    Proceed,
}

#[allow(clippy::too_many_arguments)]
fn preview_completion_gate(
    modal_open: bool,
    rail_dialog_open: bool,
    picker_open: bool,
    view_is_picker: bool,
    dictating: bool,
    selecting: bool,
    action_busy: bool,
    running: bool,
) -> PreviewCompletionGate {
    if modal_open {
        return PreviewCompletionGate::ModalOpen;
    }
    if rail_dialog_open || picker_open || view_is_picker || dictating || selecting || action_busy {
        return PreviewCompletionGate::Occupied;
    }
    if running {
        return PreviewCompletionGate::Running;
    }
    PreviewCompletionGate::Proceed
}

/// Repair action for the Picker view / picker entity invariant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerRepair {
    Healthy,
    ClearStaleEntity,
    ResetPickerView,
}

fn picker_repair(view_is_picker: bool, has_picker: bool, has_picker_sub: bool) -> PickerRepair {
    if view_is_picker {
        if has_picker {
            PickerRepair::Healthy
        } else {
            PickerRepair::ResetPickerView
        }
    } else if has_picker || has_picker_sub {
        PickerRepair::ClearStaleEntity
    } else {
        PickerRepair::Healthy
    }
}

actions!(
    aero,
    [
        ShowGraph,
        ShowChat,
        NewChatShortcut,
        BuildGraphShortcut,
        OpenGraphShortcut,
        SaveGraphAsShortcut,
        EscapeShortcut
    ]
);

/// Install the aero palette into the gpui-component theme used by inputs and
/// any component dialogs.
pub fn init_theme(cx: &mut App) {
    ui::apply_component_theme(cx);
}

/// Global keyboard shortcuts. Inputs keep their own context bindings, so
/// Ctrl+Enter in the composer is routed through the input action instead.
pub fn register_key_bindings(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("secondary-1", ShowGraph, None),
        KeyBinding::new("secondary-2", ShowChat, None),
        KeyBinding::new("secondary-n", NewChatShortcut, None),
        KeyBinding::new("secondary-b", BuildGraphShortcut, None),
        KeyBinding::new("secondary-o", OpenGraphShortcut, None),
        KeyBinding::new("secondary-s", SaveGraphAsShortcut, None),
        KeyBinding::new("escape", EscapeShortcut, None),
    ]);
}

pub struct AeroApp {
    /// Local persistence handle; `None` when the data folder could not be
    /// opened (the error screen is shown and Retry is offered).
    store: Option<Store>,
    store_error: Option<String>,
    guidance: Option<String>,

    model: Model,
    local: LocalConfig,
    /// Pi model discovery is running in the background on first launch.
    model_discovering: bool,
    /// Cancellation handle for the active startup discovery probe.
    model_discovery_cancel: Option<agent::CancellationHandle>,
    /// Monotonic startup-discovery sequence; stale completions are ignored.
    model_discovery_seq: u64,
    /// No usable model is selected; the model chip glows for attention.
    model_attention: bool,

    workspace: Option<WorkspaceState>,
    /// Persisted canvas/action book for the active workspace.
    canvas_book: Option<CanvasBook>,
    /// Vertical canvas rail entity for the active workspace book.
    rail: Option<Entity<Rail>>,
    rail_sub: Option<Subscription>,
    /// Mirrors the rail's modal dialog overlay state explicitly. Kept in sync
    /// by rail events/sync and parent-initiated opens/closes so guards and
    /// file-completion callbacks never need to read a leased rail entity.
    rail_dialog_open_state: bool,
    recents: Vec<PathBuf>,
    workspace_menu_open: bool,
    /// Scroll position for the workspace menu's bounded recent list.
    workspace_menu_scroll: ScrollHandle,
    /// Monotonic id of the newest async workspace load; stale loads are ignored.
    workspace_load_seq: u64,
    /// Monotonic token for guarded background conversation appends.
    chat_write_seq: u64,
    /// The single in-flight background conversation append, if any.
    chat_write: Option<ChatWriteFlight>,
    /// Monotonic token for guarded new/switch/delete chat navigation.
    chat_nav_seq: u64,
    /// The single in-flight background chat navigation, if any.
    chat_nav_pending: Option<ChatNavPending>,
    /// Monotonic token for guarded background workspace-memory saves.
    memory_save_seq: u64,
    /// The single in-flight background workspace-memory save, if any.
    memory_save: Option<MemorySaveFlight>,
    /// Unsaved memory drafts from failed background saves, bound per workspace
    /// so recovery never leaks to another workspace or clobbers a newer save.
    failed_memory_drafts: FailedMemoryDrafts,
    /// Unsent composer text remembered per workspace while switching.
    composer_drafts: HashMap<PathBuf, String>,
    /// A pre-workspace local draft was restored and is waiting for a workspace
    /// without a graph; cleared once the workspace autosave has committed it.
    local_draft_loaded: bool,
    /// The carried local draft should be deleted once the workspace autosave commits.
    draft_to_clear_on_save: bool,

    view: MainView,
    return_tab: Tab,
    picker: Option<Entity<Picker>>,
    picker_sub: Option<Subscription>,
    /// The model picker was opened by Dictate when no model was selected;
    /// choosing a model proceeds to Dictate instead of staying on the tab.
    dictate_after_picker: bool,
    dictate: Option<Entity<Dictate>>,
    dictate_sub: Option<Subscription>,
    /// Exact graph snapshot the open Dictate entity started from. An Apply is
    /// rejected if the editor graph no longer matches it.
    dictate_base: Option<Graph>,

    /// App-side signature selection workflow. It owns its captured crop, one
    /// model job at a time, and the proposal result panel.
    selection: Option<Entity<Selection>>,
    selection_sub: Option<Subscription>,
    /// The model picker was opened to resolve a pending captured region (no
    /// model selected, or Pi default needing an explicit vision model);
    /// choosing a model resumes that capture automatically.
    selection_after_picker: bool,

    /// Interactive reusable-action run form (parameters / Build approval).
    action_panel: Option<Entity<ActionPanel>>,
    action_panel_sub: Option<Subscription>,
    action_panel_guard: Option<actions::ActionPanelGuard>,
    /// The model picker was opened to run this pinned action; choosing a model
    /// resumes action resolution automatically.
    action_after_picker: Option<Uuid>,
    /// A live-graph action resolution/preparation job in flight.
    action_pending: Option<actions::PendingAction>,
    action_seq: u64,

    editor: Entity<Editor>,
    editor_sub: Subscription,
    graph_doc: GraphDoc,
    autosave_gate: Arc<AutosaveGate>,
    /// Monotonic id of the newest asynchronous canvas operation.
    canvas_op_seq: u64,
    /// The single in-flight guarded canvas operation, if any.
    canvas_op: Option<canvas_ops::PendingCanvasOp>,
    /// Monotonic id of the newest interactive workspace/graph transition.
    transition_seq: u64,
    /// An interactive workspace switch waiting on its background save or
    /// draft-carry read, if any.
    workspace_transition: Option<chat::PendingWorkspaceSwitch>,
    /// An interactive New/Open graph replacement waiting on the background
    /// save of the current graph, if any.
    graph_replace_transition: Option<graph_tab::PendingGraphReplace>,
    /// Monotonic id of the newest background build-preview compile.
    build_preview_seq: u64,
    /// A background build-preview compile is in flight for graph/workspace.
    build_preview_pending: bool,
    /// The single background build-preview worker, if one is executing.
    build_preview_running: Option<graph_tab::BuildPreviewRun>,
    /// Latest request waiting for the active worker to cancel/finish.
    build_preview_queued: Option<graph_tab::BuildPreviewRequest>,

    composer_mode: ComposerMode,
    prompt_input: Entity<InputState>,
    _prompt_sub: Subscription,
    prompt_focused: bool,
    /// Virtualized transcript view and bounded rendering caches.
    chat_render: chat::ChatRenderState,
    /// Transcript entry indices whose long detail (compiled graph brief) is open.
    expanded: HashSet<usize>,

    run: Option<ActiveRun>,
    run_counter: u64,
    run_task: Option<Task<()>>,

    modal: Option<Modal>,
    /// Keeps the build-instructions input subscription alive while its dialog
    /// is open so the live prompt preview refreshes as the user types.
    modal_sub: Option<Subscription>,
    banner: Option<Banner>,
    banner_seq: u64,

    focus_handle: FocusHandle,
    /// Finite keyboard focus handles for the redesigned shell, workspace
    /// menu and app modals. Allocated once; controls opt in when rendered.
    focus_graph_tab: FocusHandle,
    focus_chat_tab: FocusHandle,
    focus_workspace_chip: FocusHandle,
    focus_model_chip: FocusHandle,
    focus_workspace_rows: [FocusHandle; 8],
    focus_workspace_choose: FocusHandle,
    focus_doc_save_status: FocusHandle,
    focus_doc_new: FocusHandle,
    focus_doc_open: FocusHandle,
    focus_doc_save_as: FocusHandle,
    focus_doc_dictate: FocusHandle,
    focus_doc_build: FocusHandle,
    focus_modal_close: FocusHandle,
    focus_modal_cancel: FocusHandle,
    focus_modal_primary: FocusHandle,
    focus_modal_aux: FocusHandle,
    focus_store_quit: FocusHandle,
    focus_store_retry: FocusHandle,
    /// Validates Enter/Space key-up activation at the app root so a held key
    /// released after focus, overlay or window changes cannot activate a
    /// different stateful control. Shared with the installed key closures.
    key_guard: Rc<RefCell<key_guard::KeyActivationGuard<FocusHandle>>>,
    /// Handle of the window this view renders into, refreshed every frame. It
    /// lets input-event callbacks (which receive no `Window`) defer work that
    /// needs one, such as sending the composer on Ctrl+Enter.
    window_handle: Option<AnyWindowHandle>,
    /// Native tablet pressure backend for this window. Linux Wayland owns the
    /// real implementation; X11/headless and other platforms hold `None`.
    /// Kept on the view so its proxies are destroyed while the display lives.
    tablet: Option<crate::tablet::TabletSession>,
}

/// Next index for Tab/Shift+Tab within a bounded overlay focus scope.
fn overlay_focus_step(len: usize, current: Option<usize>, backward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (current, backward) {
        (Some(index), false) => (index + 1) % len,
        (Some(index), true) => (index + len - 1) % len,
        (None, false) => 0,
        (None, true) => len - 1,
    })
}

impl AeroApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prompt_input =
            cx.new(|cx| InputState::new(window, cx).multi_line(true).auto_grow(2, 8));
        let prompt_sub = cx.subscribe(&prompt_input, |this, _input, event: &InputEvent, cx| {
            match event {
                // Re-render so Send enables as soon as the composer has text.
                InputEvent::Change => cx.notify(),
                InputEvent::Focus => {
                    this.prompt_focused = true;
                    cx.notify();
                }
                InputEvent::Blur => {
                    this.prompt_focused = false;
                    cx.notify();
                }
                // Ctrl/Cmd+Enter asks to send. InputState has already inserted
                // a newline (and owns the borrow of itself), so defer the send
                // until this input event has fully finished.
                InputEvent::PressEnter { secondary: true } => {
                    if let Some(handle) = this.window_handle {
                        let entity = cx.entity();
                        let _ = handle.update(cx, move |_root, window, cx| {
                            window.defer(cx, move |window, cx| {
                                entity.update(cx, |app, cx| app.send_prompt(window, cx));
                            });
                        });
                    }
                }
                InputEvent::PressEnter { secondary: false } => {}
            }
        });

        let starter = Graph::starter();
        let editor = cx.new(|cx| Editor::new(starter, window, cx));
        let editor_sub = cx.subscribe(&editor, |this, _editor, event: &EditorEvent, cx| {
            this.on_editor_event(event, cx);
        });

        let mut app = Self {
            store: None,
            store_error: None,
            guidance: None,
            model: persist::first_launch_model(),
            local: LocalConfig {
                base_url: crate::store::DEFAULT_BASE_URL.to_string(),
                key_env: String::new(),
            },
            model_discovering: false,
            model_discovery_cancel: None,
            model_discovery_seq: 0,
            model_attention: false,
            workspace: None,
            canvas_book: None,
            rail: None,
            rail_sub: None,
            rail_dialog_open_state: false,
            recents: Vec::new(),
            workspace_menu_open: false,
            workspace_menu_scroll: ScrollHandle::new(),
            workspace_load_seq: 0,
            chat_write_seq: 0,
            chat_write: None,
            chat_nav_seq: 0,
            chat_nav_pending: None,
            memory_save_seq: 0,
            memory_save: None,
            failed_memory_drafts: FailedMemoryDrafts::default(),
            composer_drafts: HashMap::new(),
            local_draft_loaded: false,
            draft_to_clear_on_save: false,
            view: MainView::Tab(Tab::Graph),
            return_tab: Tab::Graph,
            picker: None,
            picker_sub: None,
            dictate_after_picker: false,
            dictate: None,
            dictate_sub: None,
            dictate_base: None,
            selection: None,
            selection_sub: None,
            selection_after_picker: false,
            action_panel: None,
            action_panel_sub: None,
            action_panel_guard: None,
            action_after_picker: None,
            action_pending: None,
            action_seq: 0,
            editor,
            editor_sub,
            graph_doc: GraphDoc::starter(),
            autosave_gate: Arc::new(AutosaveGate::new()),
            canvas_op_seq: 0,
            canvas_op: None,
            transition_seq: 0,
            workspace_transition: None,
            graph_replace_transition: None,
            build_preview_seq: 0,
            build_preview_pending: false,
            build_preview_running: None,
            build_preview_queued: None,
            composer_mode: ComposerMode::Ask,
            prompt_input,
            _prompt_sub: prompt_sub,
            prompt_focused: false,
            chat_render: chat::ChatRenderState::new(),
            expanded: HashSet::new(),
            run: None,
            run_counter: 0,
            run_task: None,
            modal: None,
            modal_sub: None,
            banner: None,
            banner_seq: 0,
            focus_handle: cx.focus_handle(),
            focus_graph_tab: cx.focus_handle().tab_stop(true),
            focus_chat_tab: cx.focus_handle().tab_stop(true),
            focus_workspace_chip: cx.focus_handle().tab_stop(true),
            focus_model_chip: cx.focus_handle().tab_stop(true),
            focus_workspace_rows: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            focus_workspace_choose: cx.focus_handle().tab_stop(true),
            focus_doc_save_status: cx.focus_handle().tab_stop(true),
            focus_doc_new: cx.focus_handle().tab_stop(true),
            focus_doc_open: cx.focus_handle().tab_stop(true),
            focus_doc_save_as: cx.focus_handle().tab_stop(true),
            focus_doc_dictate: cx.focus_handle().tab_stop(true),
            focus_doc_build: cx.focus_handle().tab_stop(true),
            focus_modal_close: cx.focus_handle().tab_stop(true),
            focus_modal_cancel: cx.focus_handle().tab_stop(true),
            focus_modal_primary: cx.focus_handle().tab_stop(true),
            focus_modal_aux: cx.focus_handle().tab_stop(true),
            focus_store_quit: cx.focus_handle().tab_stop(true),
            focus_store_retry: cx.focus_handle().tab_stop(true),
            key_guard: Rc::new(RefCell::new(key_guard::KeyActivationGuard::new())),
            window_handle: Some(window.window_handle()),
            tablet: crate::tablet::TabletSession::start(window, cx),
        };

        app.load_from_store(window, cx);

        // Observe every key-down before bindings/actions can consume it. The
        // root capture key-up listener (installed in render) uses this state
        // to allow GPUI's native focused-control Enter/Space activation only
        // for a matching fresh press on the same focused control.
        let guard_weak = cx.weak_entity();
        cx.intercept_keystrokes(move |event, window, cx| {
            let Some(entity) = guard_weak.upgrade() else {
                return;
            };
            let (guard, overlay) = {
                let app = entity.read(cx);
                (Rc::clone(&app.key_guard), app.key_guard_overlay())
            };
            let focus = window.focused(cx);
            let active = window.is_window_active();
            guard.borrow_mut().on_key_down(
                &event.keystroke.key,
                event.keystroke.modifiers.modified(),
                focus,
                active,
                overlay,
            );
        })
        .detach();

        // A deactivated window can miss the key-up entirely; forget any
        // pending activation so release after reactivation cannot fire.
        cx.observe_window_activation(window, |this, window, _cx| {
            this.key_guard
                .borrow_mut()
                .on_window_activation(window.is_window_active());
        })
        .detach();

        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |app, cx| app.on_close_requested(window, cx))
                .unwrap_or(true)
        });

        // AppKit's Quit path (Cmd+Q / termination) can bypass
        // `on_window_should_close`. Flush synchronously here, before GPUI's
        // quit future is polled and before its short shutdown timeout.
        cx.on_app_quit(|app, cx| {
            app.on_app_quit_requested(cx);
            std::future::ready(())
        })
        .detach();

        // A rail dialog is a real modal overlay, but its focused gpui-component
        // Input claims the Escape action binding before window on_key_down
        // listeners can see it. Intercept Escape before action dispatch so
        // one Escape always cancels the open rail dialog from any focus.
        let escape_weak = cx.weak_entity();
        cx.intercept_keystrokes(move |event, window, cx| {
            if event.keystroke.key != "escape" {
                return;
            }
            let Some(entity) = escape_weak.upgrade() else {
                return;
            };
            let open = {
                let app = entity.read(cx);
                app.rail_dialog_open(cx)
            };
            if !open {
                return;
            }
            cx.stop_propagation();
            let weak = escape_weak.clone();
            window.defer(cx, move |window, cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |app, cx| app.cancel_rail_dialog(window, cx));
                }
            });
        })
        .detach();

        // App modals and the workspace menu are keyboard scopes: intercept
        // Tab/Shift+Tab and Escape before gpui-component Input actions (which
        // otherwise consume Tab) or the global shortcut bindings. This is
        // deliberately conditional on an active app overlay.
        let overlay_weak = cx.weak_entity();
        cx.intercept_keystrokes(move |event, window, cx| {
            let key = event.keystroke.key.as_str();
            let is_tab = key == "tab";
            let is_escape = key == "escape";
            if !is_tab && !is_escape {
                return;
            }
            let Some(entity) = overlay_weak.upgrade() else {
                return;
            };
            let (modal_open, menu_open, rail_open) = {
                let app = entity.read(cx);
                (
                    app.modal.is_some(),
                    app.workspace_menu_open,
                    app.rail_dialog_open(cx),
                )
            };
            if rail_open {
                return;
            }
            if is_tab && (modal_open || menu_open) {
                cx.stop_propagation();
                let backward = event.keystroke.modifiers.shift;
                let weak = overlay_weak.clone();
                window.defer(cx, move |window, cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |app, cx| app.move_overlay_focus(backward, window, cx));
                    }
                });
                return;
            }
            if is_escape && (modal_open || menu_open) {
                cx.stop_propagation();
                let weak = overlay_weak.clone();
                window.defer(cx, move |window, cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |app, cx| {
                            if app.modal.is_some() {
                                app.dismiss_modal(window, cx);
                            } else if app.workspace_menu_open {
                                app.close_workspace_menu_with_focus(window, cx);
                            }
                        });
                    }
                });
            }
        })
        .detach();

        app
    }

    /// True while one of the rail's modal canvas/action dialogs is open.
    /// Exposed for app-wide busy locks and asynchronous file-completion guards;
    /// reads explicitly mirrored state rather than re-entering the rail entity.
    pub(crate) fn rail_dialog_open(&self, cx: &App) -> bool {
        let _ = cx;
        self.rail_dialog_open_state
    }

    /// Current overlay signature observed by the root key-activation guard.
    fn key_guard_overlay(&self) -> key_guard::OverlayState {
        key_guard::OverlayState {
            modal_open: self.modal.is_some(),
            rail_dialog_open: self.rail_dialog_open_state,
            workspace_menu_open: self.workspace_menu_open,
            action_panel_open: self.action_panel.is_some() || self.view == MainView::ActionPanel,
        }
    }

    /// Close the open rail dialog (e.g. via Escape) and restore app focus.
    fn cancel_rail_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rail_dialog_open_state && self.rail.is_none() {
            return;
        }
        let still_open = if let Some(rail) = self.rail.clone() {
            rail.update(cx, |rail, cx| {
                rail.cancel_dialog_from_parent(window, cx);
                rail.dialog_open()
            })
        } else {
            false
        };
        self.rail_dialog_open_state = still_open;
        cx.stop_propagation();
        self.focus_active_panel_in(window, cx);
        cx.notify();
    }

    /// Drop any rail dialog during close/exit without needing to focus.
    fn close_rail_dialog_for_exit(&mut self, cx: &mut Context<Self>) {
        if !self.rail_dialog_open_state && self.rail.is_none() {
            return;
        }
        let still_open = if let Some(rail) = self.rail.clone() {
            rail.update(cx, |rail, cx| {
                rail.close_dialog_for_exit(cx);
                rail.dialog_open()
            })
        } else {
            false
        };
        self.rail_dialog_open_state = still_open;
    }

    // -- Startup -----------------------------------------------------------

    /// Open the private store, restore settings, the last workspace, and kick
    /// off first-launch model discovery when needed.
    fn load_from_store(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match Store::open() {
            Ok(store) => {
                self.autosave_gate.set_managed_root(store.root());
                match store.load_settings() {
                    Ok(settings) => {
                        self.store = Some(store.clone());
                        self.store_error = None;
                        self.apply_loaded_settings(&settings, window, cx);
                    }
                    Err(err) => {
                        self.store = None;
                        self.store_error = Some(format!(
                            "aero couldn't read its settings file. It was left untouched so nothing is lost.\n\n{err:#}"
                        ));
                    }
                }
            }
            Err(err) => {
                self.store = None;
                self.store_error = Some(format!(
                    "aero couldn't open its local data folder for settings, chats and memory.\n\n{err:#}"
                ));
            }
        }
        cx.notify();
    }

    fn apply_loaded_settings(
        &mut self,
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.guidance = settings.guidance.clone();
        self.local = persist::local_from_settings(settings);

        let persisted_model = persist::model_from_settings(settings);
        let has_model = persisted_model.is_some();
        self.model = persisted_model.unwrap_or_else(persist::first_launch_model);
        self.model_attention = false;

        if let Some(store) = self.store.clone() {
            self.recents = persist::load_recents(&store);
        }

        // Pre-workspace edits live in a local draft; restore it first so it is
        // visible when no workspace is open and can be carried into an empty one.
        self.restore_local_draft(window, cx);

        if let Some(last) = settings.last_workspace.clone() {
            let exists = std::fs::canonicalize(&last)
                .map(|path| path.is_dir())
                .unwrap_or(false);
            if exists {
                if let Err(message) = self.open_workspace_internal(&last, true, window, cx) {
                    self.show_message(
                        window,
                        "Couldn't reopen your last workspace",
                        format!(
                            "{message}\n\nYour work in that folder was not changed. Choose a workspace folder from the header to continue."
                        ),
                        cx,
                    );
                }
            } else {
                self.set_banner(
                    BannerKind::Info,
                    format!(
                        "The previous workspace “{}” is no longer available. Choose a folder to continue.",
                        last.display()
                    ),
                    cx,
                );
            }
        }

        if !has_model {
            self.start_model_discovery(cx);
        }
    }

    fn retry_store(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_from_store(window, cx);
    }

    // -- Banners -----------------------------------------------------------

    fn set_banner(&mut self, kind: BannerKind, text: impl Into<String>, cx: &mut Context<Self>) {
        self.banner_seq = self.banner_seq.wrapping_add(1);
        let seq = self.banner_seq;
        let text = text.into();
        self.banner = Some(Banner {
            kind,
            text: text.clone(),
            seq,
        });
        if kind != BannerKind::Error {
            cx.spawn(async move |weak, cx| {
                cx.background_executor().timer(BANNER_LIFETIME).await;
                let _ = weak.update(cx, |app, cx| {
                    if app.banner.as_ref().is_some_and(|banner| banner.seq == seq) {
                        app.banner = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn info(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.set_banner(BannerKind::Info, text, cx);
    }

    fn success(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.set_banner(BannerKind::Success, text, cx);
    }

    fn error(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.set_banner(BannerKind::Error, text, cx);
    }

    fn dismiss_banner(&mut self, cx: &mut Context<Self>) {
        self.banner = None;
        cx.notify();
    }

    fn show_message(
        &mut self,
        window: &mut Window,
        title: impl Into<String>,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        let title = title.into();
        let message = message.into();
        if self.rail_dialog_open(cx) {
            // Never paint a second full-window modal (or a stale close-time
            // message) over the rail dialog. Errors stay visible in the banner
            // until the dialog is dismissed.
            self.error(format!("{title}: {message}"), cx);
            return;
        }
        self.modal_sub = None;
        self.modal = Some(Modal::Message(MessageDialog { title, message }));
        // Focus the shell so keystrokes cannot reach an input hidden behind the dialog.
        self.focus_handle.focus(window);
        cx.notify();
    }

    // -- Model selection ---------------------------------------------------

    fn cancel_model_discovery(&mut self) {
        self.model_discovery_seq = self.model_discovery_seq.wrapping_add(1);
        if let Some(cancel) = self.model_discovery_cancel.take() {
            cancel.cancel();
        }
        self.model_discovering = false;
    }

    fn start_model_discovery(&mut self, cx: &mut Context<Self>) {
        if self.model_discovering {
            return;
        }
        self.cancel_model_discovery();
        self.model_discovering = true;
        let seq = self.model_discovery_seq;
        let cancel = agent::CancellationHandle::new();
        self.model_discovery_cancel = Some(cancel.clone());
        let source = Source::Pi;
        let local = self.local.clone();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_spawn(
                    async move { agent::discover_cancellable(source, &local, &cancel) },
                )
                .await;
            let _ = weak.update(cx, |app, cx| app.finish_model_discovery(seq, result, cx));
        })
        .detach();
        cx.notify();
    }

    fn finish_model_discovery(
        &mut self,
        seq: u64,
        result: anyhow::Result<Vec<Model>>,
        cx: &mut Context<Self>,
    ) {
        if seq != self.model_discovery_seq {
            return;
        }
        let cancel = self.model_discovery_cancel.take();
        self.model_discovering = false;
        if cancel.as_ref().is_some_and(|cancel| cancel.is_cancelled()) {
            cx.notify();
            return;
        }
        // A selection made while discovery was running always wins.
        if !self.model.id.trim().is_empty() {
            self.model_attention = false;
            cx.notify();
            return;
        }
        match result {
            Ok(models) if !models.is_empty() => {
                let count = models.len();
                self.model = models[0].clone();
                self.model_attention = false;
                if let Err(err) = self.persist_prefs(cx) {
                    self.error(
                        format!(
                            "Using {} for now, but the choice couldn't be saved: {err:#}",
                            model_display_label(&self.model)
                        ),
                        cx,
                    );
                } else if count > 1 {
                    self.info(
                        format!(
                            "Found {count} Pi models. Using {} — click the model chip to choose another.",
                            model_display_label(&self.model)
                        ),
                        cx,
                    );
                }
            }
            Ok(_) => {
                self.model_attention = true;
                self.error(
                    "No Pi models were found. Click the model chip to choose a model and source.",
                    cx,
                );
            }
            Err(err) => {
                self.model_attention = true;
                self.error(
                    format!("Couldn't discover Pi models: {err:#}. Click the model chip to choose a model."),
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// Persist the selected model, local endpoint, workspace and guidance.
    fn persist_prefs(&mut self, _cx: &mut Context<Self>) -> anyhow::Result<()> {
        let Some(store) = self.store.as_ref() else {
            anyhow::bail!("local storage is unavailable");
        };
        let workspace = self.workspace.as_ref().map(|ws| ws.path.as_path());
        persist::save_preferences(
            store,
            &self.model,
            &self.local,
            workspace,
            self.guidance.as_deref(),
        )
    }

    fn persist_prefs_best_effort(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = self.persist_prefs(cx) {
            self.error(format!("Couldn't save preferences: {err:#}"), cx);
        }
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Recover from any stale picker entity/subscription before checking
        // whether a picker can open, so the model chip can never wedge.
        self.repair_picker_state();
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before changing models.",
                cx,
            );
            return;
        }
        let selection_running = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.read(cx).is_running());
        match picker_gate(
            self.rail_dialog_open(cx),
            self.modal.is_some(),
            self.is_running(),
            self.is_dictating(),
            self.is_action_busy(),
            selection_running,
            self.build_preview_pending,
            self.picker.is_some(),
        ) {
            PickerGate::Refuse(Some(message)) => {
                self.info(message, cx);
                return;
            }
            PickerGate::Refuse(None) | PickerGate::AlreadyOpen => return,
            PickerGate::CancelPreviewAndOpen => {
                // Cancel the in-flight preview cleanly; its sequence check
                // rejects the late result. The user can retry Build after the
                // picker closes.
                self.invalidate_build_preview();
                cx.notify();
                if self.picker.is_some() {
                    return;
                }
            }
            PickerGate::Open => {}
        }
        self.dictate_after_picker = false;
        self.selection_after_picker = false;
        self.action_after_picker = None;
        self.workspace_menu_open = false;
        if let MainView::Tab(tab) = self.view {
            self.return_tab = tab;
        }
        // The picker performs its own cancellable discovery; abort any
        // still-running startup probe so it cannot linger as a second helper.
        self.cancel_model_discovery();
        let current = self.model.clone();
        let local = self.local.clone();
        let picker = cx.new(|cx| Picker::new(current, local, window, cx));
        let sub = cx.subscribe(&picker, |this, _picker, event: &PickerEvent, cx| {
            this.on_picker_event(event, cx);
        });
        self.picker = Some(picker);
        self.picker_sub = Some(sub);
        self.view = MainView::Picker;
        cx.notify();
    }

    fn on_picker_event(&mut self, event: &PickerEvent, cx: &mut Context<Self>) {
        match event {
            PickerEvent::Selected(model, local) => {
                let open_dictate = self.dictate_after_picker;
                let resume_selection = self.selection_after_picker;
                let selection_entity = self.selection.clone();
                let resume_action = self.action_after_picker.take();
                self.dictate_after_picker = false;
                self.selection_after_picker = false;
                self.model = model.clone();
                self.local = local.clone();
                self.model_attention = false;
                self.cancel_model_discovery();
                self.close_picker(cx);
                self.persist_prefs_best_effort(cx);
                self.success(
                    format!("Model set to {}", model_display_label(&self.model)),
                    cx,
                );
                if let Some(selection) = selection_entity {
                    selection.update(cx, |selection, cx| {
                        selection.set_model(model.clone(), local.clone(), cx);
                        if resume_selection {
                            selection.resume_with_model(model.clone(), local.clone(), cx);
                        }
                    });
                    self.refocus_active_panel(cx);
                } else if open_dictate {
                    self.open_dictate_deferred(cx);
                } else if let Some(action_id) = resume_action {
                    self.defer_to_window(cx, move |app, window, cx| {
                        app.begin_run_action(action_id, window, cx);
                    });
                } else {
                    self.refocus_after_picker_close(cx);
                }
            }
            PickerEvent::Close => {
                self.dictate_after_picker = false;
                let had_selection = self.selection.is_some();
                let was_resuming_selection = self.selection_after_picker;
                let had_pending_action = self.action_after_picker.take().is_some();
                self.selection_after_picker = false;
                self.close_picker(cx);
                if was_resuming_selection && had_selection {
                    self.info(
                        "The captured region is still waiting here. Choose a model when you're ready to send it.",
                        cx,
                    );
                } else if had_pending_action {
                    self.info(
                        "The action wasn't run. Choose a model when you're ready to run it.",
                        cx,
                    );
                }
                self.refocus_after_picker_close(cx);
                cx.notify();
            }
        }
    }

    /// Restore focus after the model picker closes: its header chip on the
    /// Graph tab (visible keyboard control), otherwise the active panel.
    fn restore_focus_after_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view == MainView::Tab(Tab::Graph) {
            self.focus_model_chip.focus(window);
        } else {
            self.focus_active_panel_in(window, cx);
        }
    }

    /// Re-focus the active panel after a callback that has no `Window` (for
    /// example the picker's events) by deferring the focus call onto the window.
    fn refocus_active_panel(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.window_handle {
            let entity = cx.entity();
            let _ = handle.update(cx, move |_root, window, cx| {
                window.defer(cx, move |window, cx| {
                    entity.update(cx, |app, cx| app.focus_active_panel_in(window, cx));
                });
            });
        }
    }

    fn refocus_after_picker_close(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.window_handle {
            let entity = cx.entity();
            let _ = handle.update(cx, move |_root, window, cx| {
                window.defer(cx, move |window, cx| {
                    entity.update(cx, |app, cx| app.restore_focus_after_picker(window, cx));
                });
            });
        }
    }

    /// Run a callback that needs a Window after an entity event, using the
    /// window handle captured during render.
    fn defer_to_window(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if let Some(handle) = self.window_handle {
            let entity = cx.entity();
            let _ = handle.update(cx, move |_root, window, cx| {
                window.defer(cx, move |window, cx| {
                    entity.update(cx, |app, cx| f(app, window, cx));
                });
            });
        }
    }

    /// Drop the picker entity/subscription and every pending continuation
    /// without touching `view` or focus.
    fn discard_picker(&mut self) {
        self.picker_sub = None;
        self.picker = None;
        self.dictate_after_picker = false;
        self.selection_after_picker = false;
        self.action_after_picker = None;
    }

    /// Repair the view/picker invariant: a Picker view must own an entity, and
    /// no other view may retain a picker entity or continuation.
    fn repair_picker_state(&mut self) {
        match picker_repair(
            self.view == MainView::Picker,
            self.picker.is_some(),
            self.picker_sub.is_some(),
        ) {
            PickerRepair::Healthy => {}
            PickerRepair::ClearStaleEntity => self.discard_picker(),
            PickerRepair::ResetPickerView => {
                self.view = if self.selection.is_some() {
                    MainView::Selection
                } else {
                    MainView::Tab(self.return_tab)
                };
                self.discard_picker();
            }
        }
    }

    fn close_picker(&mut self, cx: &mut Context<Self>) {
        self.selection_after_picker = false;
        self.action_after_picker = None;
        if self.view == MainView::Picker {
            self.view = if self.selection.is_some() {
                MainView::Selection
            } else {
                self.dictate_after_picker = false;
                MainView::Tab(self.return_tab)
            };
        }
        self.picker = None;
        self.picker_sub = None;
        self.dictate_after_picker = false;
        self.selection_after_picker = false;
        self.action_after_picker = None;
        self.focus_active_panel(cx);
    }

    // -- Dictation ---------------------------------------------------------

    fn is_dictating(&self) -> bool {
        self.dictate.is_some() || self.view == MainView::Dictate
    }

    /// Run an app-side action that needs a `Window` after the entity event
    /// callback that requested it has finished (picker entity callbacks
    /// receive no `Window`).
    fn open_dictate_deferred(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.window_handle {
            let entity = cx.entity();
            let _ = handle.update(cx, move |_root, window, cx| {
                window.defer(cx, move |window, cx| {
                    entity.update(cx, |app, cx| app.open_dictate(window, cx));
                });
            });
        }
    }

    /// Open the dedicated central Dictate entity. No workspace is required:
    /// the entity works on the current graph, including a pre-workspace local
    /// draft. Only one in-flight job is allowed, so it refuses to start while
    /// a reply/build or a build preview is running.
    fn open_dictate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.repair_picker_state();
        if self.modal.is_some() || self.dictate.is_some() || self.view == MainView::Dictate {
            return;
        }
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before starting Dictate.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Close the open canvas or action dialog before starting Dictate.",
                cx,
            );
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before starting Dictate.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before starting Dictate.", cx);
            return;
        }
        if self.is_running() {
            self.info(
                "A reply is already in progress. Stop it before starting Dictate.",
                cx,
            );
            return;
        }
        if self.build_preview_pending {
            self.info(
                "Wait for the build preview to finish before starting Dictate.",
                cx,
            );
            return;
        }
        if self.model.id.trim().is_empty() {
            self.model_attention = true;
            self.open_picker(window, cx);
            if self.view == MainView::Picker {
                self.dictate_after_picker = true;
                self.info(
                    "Choose a model for Dictate. Cancel returns to the graph without changing it.",
                    cx,
                );
            }
            return;
        }
        self.workspace_menu_open = false;
        if let MainView::Tab(tab) = self.view {
            self.return_tab = tab;
        }
        let base_graph = self.editor.read(cx).graph().clone();
        let model = self.model.clone();
        let local = self.local.clone();
        let source_graph = base_graph.clone();
        let dictate = cx.new(|cx| Dictate::new(model, local, source_graph, window, cx));
        let sub = cx.subscribe(&dictate, |this, _dictate, event: &DictateEvent, cx| {
            this.on_dictate_event(event, cx);
        });
        self.dictate = Some(dictate);
        self.dictate_sub = Some(sub);
        self.dictate_base = Some(base_graph);
        self.view = MainView::Dictate;
        cx.notify();
    }

    fn on_dictate_event(&mut self, event: &DictateEvent, cx: &mut Context<Self>) {
        match event {
            DictateEvent::Apply(graph) => {
                if self.view != MainView::Dictate || self.dictate.is_none() {
                    if let Some(dictate) = &self.dictate {
                        dictate.update(cx, |dictate, cx| {
                            dictate.reject_apply(
                                "Not applied — Dictate is no longer the active panel. Nothing changed in your graph.",
                                cx,
                            );
                        });
                    }
                    return;
                }
                let proposal = graph.clone();
                let Some(handle) = self.window_handle else {
                    let message = "Couldn't apply the dictation because the window is no longer available. The graph was not changed.";
                    self.error(message, cx);
                    if let Some(dictate) = &self.dictate {
                        dictate.update(cx, |dictate, cx| dictate.reject_apply(message, cx));
                    }
                    return;
                };
                let entity = cx.entity();
                let deferred = handle.update(cx, move |_root, window, cx| {
                    window.defer(cx, move |window, cx| {
                        entity.update(cx, |app, cx| {
                            app.apply_dictate_proposal(proposal, window, cx);
                        });
                    });
                });
                if deferred.is_err() {
                    // The window went away before the deferred apply could run;
                    // release Dictate's applied lock so it is never stuck.
                    let message = "Couldn't apply the dictation because the window is no longer available. The graph was not changed.";
                    self.error(message, cx);
                    if let Some(dictate) = &self.dictate {
                        dictate.update(cx, |dictate, cx| dictate.reject_apply(message, cx));
                    }
                }
            }
            DictateEvent::Close => {
                if self.view == MainView::Dictate || self.dictate.is_some() {
                    self.close_dictate(cx);
                    self.refocus_active_panel(cx);
                    self.info("Closed Dictate without changing the graph.", cx);
                }
            }
        }
    }

    /// Apply a proposal through the existing Editor so it is one undo step and
    /// goes through the normal EditorEvent::Changed autosave path. Refuses to
    /// overwrite a graph that changed after Dictate opened.
    fn apply_dictate_proposal(
        &mut self,
        proposal: Graph,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view != MainView::Dictate || self.dictate.is_none() {
            if let Some(dictate) = &self.dictate {
                dictate.update(cx, |dictate, cx| {
                    dictate.reject_apply(
                        "Not applied — Dictate is no longer the active panel. Nothing changed in your graph.",
                        cx,
                    );
                });
            }
            return;
        }
        let current = self.editor.read(cx).graph().clone();
        let unchanged = self
            .dictate_base
            .as_ref()
            .is_some_and(|base| base == &current);
        if !unchanged {
            self.error(
                "The graph changed while Dictate was open, so the proposal was not applied and your current graph was kept. Close Dictate and try again.",
                cx,
            );
            // Parent rejection: restore Dictate's controls instead of leaving
            // it locked on "Applied — closing…". The preview stays available
            // for review/regeneration/close.
            if let Some(dictate) = &self.dictate {
                dictate.update(cx, |dictate, cx| {
                    dictate.reject_apply(
                        "Not applied — the graph changed while Dictate was open, so nothing was changed. Regenerate to preview against the current graph, or close Dictate.",
                        cx,
                    );
                });
            }
            return;
        }
        let editor = self.editor.clone();
        editor.update(cx, |editor, cx| {
            editor.apply_proposal(proposal, window, cx);
        });
        self.close_dictate(cx);
        // `Editor::apply_proposal` focuses the canvas. Only move focus when
        // Dictate returns to another panel (for example Chat); when it returns
        // to the graph, keep the editor focused so Ctrl+Z / Ctrl+Shift+Z work
        // immediately without clicking the canvas first. Selection apply uses
        // the same keep-editor-focus rule through `close_selection`.
        if self.view != MainView::Tab(Tab::Graph) {
            self.focus_active_panel_in(window, cx);
        }
        self.success(
            "Applied the Dictate proposal to the graph as one undoable edit — autosaving. Build graph still requires separate authorization.",
            cx,
        );
    }

    fn close_dictate(&mut self, cx: &mut Context<Self>) {
        self.close_dictate_inner(cx);
    }

    /// Close Dictate on real exit without blocking on audio/worker joins.
    /// Dropping the entity immediately signals every tracked cancellation flag
    /// and the shared proposal handle (and schedules asynchronous recording
    /// cancellation). Tracked workers are then bounded-drained by
    /// `dictate::shutdown_for_exit` after all other UI cancellation signals.
    fn close_dictate_for_exit(&mut self, cx: &mut Context<Self>) {
        self.close_dictate_inner(cx);
    }

    fn close_dictate_inner(&mut self, cx: &mut Context<Self>) {
        // Dropping the entity cancels its local audio/model background work.
        self.dictate_sub = None;
        let dictate = self.dictate.take();
        drop(dictate);
        self.dictate_base = None;
        self.dictate_after_picker = false;
        if self.view == MainView::Dictate {
            self.view = MainView::Tab(self.return_tab);
            self.focus_active_panel(cx);
        }
        cx.notify();
    }

    // -- Selection (signature gesture) ------------------------------------

    fn is_selecting(&self) -> bool {
        self.selection.is_some() || self.view == MainView::Selection
    }

    /// Handle `EditorEvent::Capture`, which the editor emits only after a
    /// stylus double tap inside a recognized rectangle. This is the sole entry
    /// point that starts the selection workflow.
    fn on_editor_capture(&mut self, region: Region, zoom: f32, cx: &mut Context<Self>) {
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before sending a captured region.",
                cx,
            );
            return;
        }
        if self.modal.is_some() {
            self.info(
                "Finish the open dialog before sending a captured region.",
                cx,
            );
            return;
        }
        if self.rail_dialog_open(cx) {
            self.info(
                "Finish the open canvas or action dialog before sending a captured region.",
                cx,
            );
            return;
        }
        if self.build_preview_pending {
            self.info(
                "Wait for the build preview to finish before sending a captured region.",
                cx,
            );
            return;
        }
        if self.is_running() {
            self.info(
                "A reply is already in progress. Stop it before sending a captured region.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before sending a captured region.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "A captured region is already open. Close it before capturing another.",
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before sending a captured region.", cx);
            return;
        }
        if self.view == MainView::Picker {
            return;
        }
        let Some(handle) = self.window_handle else {
            self.error(
                "Couldn't open the captured region because the window is no longer available. Nothing was sent.",
                cx,
            );
            return;
        };
        let entity = cx.entity();
        let _ = handle.update(cx, move |_root, window, cx| {
            window.defer(cx, move |window, cx| {
                entity.update(cx, |app, cx| app.open_selection(region, zoom, window, cx));
            });
        });
    }

    fn open_selection(
        &mut self,
        region: Region,
        zoom: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal.is_some()
            || self.is_canvas_op_busy()
            || self.rail_dialog_open(cx)
            || self.build_preview_pending
            || self.is_running()
            || self.is_dictating()
            || self.is_selecting()
            || self.is_action_busy()
            || self.view == MainView::Picker
        {
            return;
        }
        self.workspace_menu_open = false;
        if let MainView::Tab(tab) = self.view {
            self.return_tab = tab;
        }
        let base_graph = self.editor.read(cx).graph().clone();
        let model = self.model.clone();
        let local = self.local.clone();
        let selection =
            cx.new(|cx| Selection::new(base_graph, region, zoom, model, local, window, cx));
        let sub = cx.subscribe(
            &selection,
            |this, _selection, event: &SelectionEvent, cx| {
                this.on_selection_event(event, cx);
            },
        );
        self.selection = Some(selection.clone());
        self.selection_sub = Some(sub);
        self.view = MainView::Selection;
        selection.update(cx, |selection, cx| {
            selection.begin_capture(cx);
            selection.focus(window, cx);
        });
        cx.notify();

        let readiness = selection::model_readiness(&self.model);
        if readiness != ModelReadiness::Ready {
            self.open_picker(window, cx);
            if self.view == MainView::Picker {
                self.selection_after_picker = true;
                let message = match readiness {
                    ModelReadiness::Missing => {
                        "Choose a model to send this captured region. Cancel keeps the crop open here."
                    }
                    ModelReadiness::NeedsVisionModel => {
                        "Pi default cannot receive images. Choose an explicit vision model to send this captured region. Cancel keeps the crop open here."
                    }
                    ModelReadiness::Ready => "",
                };
                self.info(message, cx);
            }
        }
    }

    fn on_selection_event(&mut self, event: &SelectionEvent, cx: &mut Context<Self>) {
        match event {
            SelectionEvent::Apply(graph) => {
                if self.selection.is_none() {
                    return;
                }
                let merged = graph.clone();
                let Some(handle) = self.window_handle else {
                    self.error(
                        "Couldn't apply the captured proposal because the window is no longer available. The graph was not changed.",
                        cx,
                    );
                    return;
                };
                let entity = cx.entity();
                let _ = handle.update(cx, move |_root, window, cx| {
                    window.defer(cx, move |window, cx| {
                        entity.update(cx, |app, cx| {
                            app.apply_selection_proposal(merged, window, cx);
                        });
                    });
                });
            }
            SelectionEvent::Close => {
                if self.is_selecting() {
                    self.close_selection(cx);
                    self.refocus_active_panel(cx);
                    self.info("Closed the captured region without changing the graph.", cx);
                }
            }
            SelectionEvent::ChooseModel => {
                if self.selection.is_none() {
                    return;
                }
                let Some(handle) = self.window_handle else {
                    return;
                };
                let entity = cx.entity();
                let _ = handle.update(cx, move |_root, window, cx| {
                    window.defer(cx, move |window, cx| {
                        entity.update(cx, |app, cx| app.open_selection_picker(window, cx));
                    });
                });
            }
        }
    }

    fn open_selection_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection.is_none()
            || self.modal.is_some()
            || self.rail_dialog_open(cx)
            || self.is_running()
            || self.is_dictating()
        {
            return;
        }
        self.open_picker(window, cx);
        if self.view == MainView::Picker {
            self.selection_after_picker = true;
            self.info(
                "Choose an explicit model that can receive images for this captured region. Cancel keeps the crop open here.",
                cx,
            );
        }
    }

    /// Explicitly append a captured proposal through the normal Editor path as
    /// one undoable action, only while the editor graph still equals the
    /// graph snapshot the region was captured from.
    fn apply_selection_proposal(
        &mut self,
        merged: Graph,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view != MainView::Selection {
            return;
        }
        let Some(selection) = self.selection.clone() else {
            return;
        };
        let current = self.editor.read(cx).graph().clone();
        let base_matches = selection.read(cx).base_graph() == &current;
        if !base_matches {
            let message = "The graph changed after this region was captured, so the proposal was not applied and your current graph was kept. Close this capture and try again.".to_string();
            self.error(message.clone(), cx);
            selection.update(cx, |selection, cx| selection.apply_error(message, cx));
            cx.notify();
            return;
        }
        let added_nodes = merged.node_count().saturating_sub(current.node_count());
        let added_wires = merged.edge_count().saturating_sub(current.edge_count());
        let editor = self.editor.clone();
        editor.update(cx, |editor, cx| {
            editor.apply_proposal(merged, window, cx);
        });
        self.close_selection(cx);
        // `Editor::apply_proposal` focuses the canvas; keep that focus so the
        // preserved graph remains immediately usable.
        self.success(
            format!(
                "Applied the captured proposal — {added_nodes} node{} and {added_wires} wire{} appended as one undoable edit and autosaving. Build graph still requires separate authorization.",
                if added_nodes == 1 { "" } else { "s" },
                if added_wires == 1 { "" } else { "s" }
            ),
            cx,
        );
    }

    fn close_selection(&mut self, cx: &mut Context<Self>) {
        let had_selection = self.selection.is_some();
        // Dropping the entity cancels crop rendering/model work and removes
        // its temporary workspace; the editor graph is untouched.
        self.selection_sub = None;
        self.selection = None;
        self.selection_after_picker = false;
        if self.view == MainView::Selection || (self.view == MainView::Picker && had_selection) {
            if self.view == MainView::Picker {
                self.picker = None;
                self.picker_sub = None;
            }
            self.view = MainView::Tab(self.return_tab);
            self.focus_active_panel(cx);
        }
        cx.notify();
    }

    fn selection_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = self.selection.clone() else {
            self.close_selection(cx);
            self.focus_active_panel_in(window, cx);
            return;
        };
        let was_running = selection.read(cx).is_running();
        let was_busy = selection.read(cx).is_busy();
        if was_busy {
            selection.update(cx, |selection, cx| {
                selection.cancel_active(cx);
            });
            if was_running {
                self.info(
                    "Stopped. Any partial response is kept in the selection panel.",
                    cx,
                );
            } else {
                self.info("Cancelled crop rendering. Nothing was sent.", cx);
            }
            self.focus_active_panel(cx);
        } else {
            self.close_selection(cx);
            self.focus_active_panel_in(window, cx);
            self.info("Closed the captured region without changing the graph.", cx);
        }
    }

    // -- Navigation --------------------------------------------------------

    fn is_running(&self) -> bool {
        self.run.is_some()
    }

    /// Move keyboard focus somewhere sensible for the current view. Callers
    /// that have a window should use this after dismissing overlays.
    fn focus_active_panel(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    /// Move focus within the active app modal or workspace menu. Scoped by
    /// the caller (key interception only runs while one of those overlays is
    /// open), so ordinary controls and Inputs keep GPUI's native Tab order.
    fn move_overlay_focus(&mut self, backward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let handles = if self.modal.is_some() {
            self.modal_focus_handles(cx)
        } else if self.workspace_menu_open {
            self.workspace_menu_focus_handles()
        } else {
            return;
        };
        if handles.is_empty() {
            return;
        }
        let current = window.focused(cx);
        let index = current
            .as_ref()
            .and_then(|focused| handles.iter().position(|handle| handle == focused));
        if let Some(next) = overlay_focus_step(handles.len(), index, backward) {
            if self.modal.is_none()
                && self.workspace_menu_open
                && next < self.recents.len().min(self.focus_workspace_rows.len())
            {
                self.workspace_menu_scroll.scroll_to_item(next);
            }
            handles[next].focus(window);
        }
    }

    /// Keep keyboard focus inside an active modal or open workspace menu.
    /// Opening an overlay moves focus to its safe initial control (Cancel for
    /// confirm/build dialogs, the textarea for memory, the first menu item).
    fn ensure_overlay_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.is_none() {
            let focused = window.focused(cx);
            if !focused.as_ref().is_some_and(|focused| {
                focused == &self.focus_store_quit || focused == &self.focus_store_retry
            }) {
                self.focus_store_retry.focus(window);
            }
            return;
        }
        let modal_open = self.modal.is_some();
        let menu_open = self.workspace_menu_open;
        let handles = if modal_open {
            self.modal_focus_handles(cx)
        } else if menu_open {
            self.workspace_menu_focus_handles()
        } else {
            return;
        };
        let focused = window.focused(cx);
        if focused
            .as_ref()
            .is_some_and(|focused| handles.iter().any(|handle| handle == focused))
        {
            return;
        }
        let target = if modal_open {
            self.modal_initial_focus(cx)
                .or_else(|| handles.first().cloned())
        } else {
            handles.first().cloned()
        };
        if let Some(handle) = target {
            if menu_open {
                self.workspace_menu_scroll.set_offset(point(px(0.), px(0.)));
            }
            handle.focus(window);
        }
    }

    fn focus_active_panel_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.view {
            MainView::Tab(Tab::Chat) if self.modal.is_none() && self.workspace.is_some() => {
                let input = self.prompt_input.clone();
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            MainView::Dictate if self.dictate.is_some() => {
                // Dictate owns keyboard focus while it is open.
            }
            MainView::Selection if self.selection.is_some() => {
                if let Some(selection) = self.selection.clone() {
                    selection.update(cx, |selection, cx| selection.focus(window, cx));
                }
            }
            MainView::ActionPanel if self.action_panel.is_some() => {
                if let Some(panel) = self.action_panel.clone() {
                    panel.update(cx, |panel, cx| panel.focus(window, cx));
                }
            }
            _ => {
                self.focus_handle.focus(window);
            }
        }
    }

    fn request_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.repair_picker_state();
        if self.modal.is_some() || self.rail_dialog_open(cx) {
            return;
        }
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before switching tabs.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info(
                "Close Dictate before switching tabs. Apply or close it first.",
                cx,
            );
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before switching tabs. Apply or close it first.",
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.info(
                "Close the action before switching tabs. Run or close it first.",
                cx,
            );
            return;
        }
        self.workspace_menu_open = false;
        self.discard_picker();
        self.view = MainView::Tab(tab);
        self.focus_active_panel_in(window, cx);
        cx.notify();
    }

    fn on_show_graph_action(&mut self, _: &ShowGraph, window: &mut Window, cx: &mut Context<Self>) {
        self.request_tab(Tab::Graph, window, cx);
    }

    fn on_show_chat_action(&mut self, _: &ShowChat, window: &mut Window, cx: &mut Context<Self>) {
        self.request_tab(Tab::Chat, window, cx);
    }

    fn on_new_chat_action(
        &mut self,
        _: &NewChatShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before starting a new chat.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before starting a new chat.", cx);
            return;
        }
        if self.is_selecting() {
            self.info("Close the captured region before starting a new chat.", cx);
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before starting a new chat.", cx);
            return;
        }
        if self.modal.is_some() || self.view == MainView::Picker || self.rail_dialog_open(cx) {
            return;
        }
        self.new_chat(window, cx);
    }

    fn on_build_shortcut(
        &mut self,
        _: &BuildGraphShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before starting a graph build.",
                cx,
            );
            return;
        }
        if self.is_dictating() {
            self.info("Close Dictate before starting a graph build.", cx);
            return;
        }
        if self.is_selecting() {
            self.info(
                "Close the captured region before starting a graph build.",
                cx,
            );
            return;
        }
        if self.is_action_busy() {
            self.info("Close the action before starting a graph build.", cx);
            return;
        }
        if self.modal.is_some() || self.view == MainView::Picker || self.rail_dialog_open(cx) {
            return;
        }
        self.open_build_dialog(window, cx);
    }

    fn on_open_graph_shortcut(
        &mut self,
        _: &OpenGraphShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before opening another graph.",
                cx,
            );
            return;
        }
        if self.modal.is_some()
            || self.rail_dialog_open(cx)
            || self.view != MainView::Tab(Tab::Graph)
        {
            return;
        }
        self.open_graph_file(window, cx);
    }

    fn on_save_graph_shortcut(
        &mut self,
        _: &SaveGraphAsShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_canvas_op_busy() {
            self.info(
                "Wait for the current canvas operation to finish before saving a copy of the graph.",
                cx,
            );
            return;
        }
        if self.modal.is_some()
            || self.rail_dialog_open(cx)
            || self.view != MainView::Tab(Tab::Graph)
        {
            return;
        }
        self.save_graph_as(window, cx);
    }

    fn on_escape_action(
        &mut self,
        _: &EscapeShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rail_dialog_open(cx) {
            self.cancel_rail_dialog(window, cx);
            return;
        }
        if self.is_canvas_op_busy() {
            return;
        }
        if self.workspace_menu_open {
            self.close_workspace_menu_with_focus(window, cx);
            return;
        }
        if self.modal.is_some() {
            self.dismiss_modal(window, cx);
            return;
        }
        if self.view == MainView::Picker {
            self.close_picker(cx);
            self.restore_focus_after_picker(window, cx);
            cx.notify();
            return;
        }
        if self.is_action_panel_open() {
            self.close_action_panel(cx);
            self.focus_active_panel_in(window, cx);
            self.info(
                "Closed the action without sending. The graph was not changed.",
                cx,
            );
            cx.notify();
            return;
        }
        if self.is_dictating() {
            // Route Escape through Dictate's own guard: cancel in-flight work
            // first, close immediately only when there is nothing to lose, and
            // otherwise require a second Escape so a draft is never discarded
            // by one keypress. Dictate emits Close when it actually closes.
            if let Some(dictate) = self.dictate.clone() {
                dictate.update(cx, |dictate, cx| dictate.handle_escape(window, cx));
            }
            cx.stop_propagation();
            return;
        }
        if self.is_selecting() {
            self.selection_escape(window, cx);
            cx.notify();
        }
    }

    // -- Run engine --------------------------------------------------------

    /// Launch an agent request and start draining its events without blocking
    /// the UI thread.
    #[allow(clippy::too_many_arguments)]
    fn launch_run(
        &mut self,
        request: agent::Request,
        conversation: ConversationId,
        user_entry: TranscriptEntry,
        mode: ComposerMode,
        graph_build: bool,
        action: Option<ActionRunMeta>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let limits = self
            .store
            .as_ref()
            .map(Store::conversation_limits)
            .unwrap_or_default();
        let Some((storage_budget_bytes, storage_cost_bytes)) =
            turn_storage_budget(&user_entry, limits)
        else {
            return Err(turn_entry_storage_refusal(limits, "message"));
        };
        let workspace = request.workspace.clone();
        self.workspace_menu_open = false;
        self.run_counter = self.run_counter.wrapping_add(1);
        let id = self.run_counter;
        let run = agent::start(request);
        self.run = Some(ActiveRun {
            id,
            run,
            workspace,
            conversation,
            user_entry,
            segments: Vec::new(),
            mode,
            graph_build,
            action,
            started: Instant::now(),
            last_tick_secs: 0,
            activity: String::new(),
            cancelled: false,
            storage_cost_bytes,
            storage_budget_bytes,
            storage_stopped: false,
        });
        let task = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(RUN_POLL_MS))
                    .await;
                let keep_going = weak
                    .update(cx, |app, cx| app.pump_run(id, cx))
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
        self.run_task = Some(task);
        self.chat_render.scroll_transcript_to_bottom();
        cx.notify();
        Ok(())
    }

    /// Drain currently available events. Returns `false` once the run ended.
    fn pump_run(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        let Some(run) = self.run.as_mut() else {
            return false;
        };
        if run.id != id {
            return false;
        }
        let drain = run.drain_events(RUN_PUMP_MAX_EVENTS, RUN_PUMP_MAX_BYTES);
        let mut changed = drain.changed;
        let finished = drain.finished;
        let disconnected_without_done = drain.disconnected_without_done;
        let storage_limited = drain.storage_limited;

        if storage_limited {
            run.storage_stopped = true;
            run.run.cancel();
            run.activity = "Storage limit reached".to_string();
            if self.finalize_run(cx) {
                self.info(
                    "Stopped early because this chat reached its storage limit. The partial reply is preserved, will be saved, and the rest of the reply was not received.",
                    cx,
                );
            }
            return false;
        }

        if disconnected_without_done && !run.cancelled {
            run.segments.push(LiveSegment::Error(
                "The agent stopped unexpectedly before reporting completion.".to_string(),
            ));
            changed = true;
        }

        // Keep the elapsed readout (and its animation) moving even while the
        // backend is silent, without repainting on every poll tick.
        let elapsed = run.elapsed_secs();
        if elapsed != run.last_tick_secs {
            run.last_tick_secs = elapsed;
            changed = true;
        }

        if changed {
            // Follow the stream when the reader is already near the bottom.
            if self.chat_render.transcript_is_near_bottom() {
                self.chat_render.scroll_transcript_to_bottom();
            }
        }

        if finished {
            self.finalize_run(cx);
            return false;
        }
        if changed {
            cx.notify();
        }
        true
    }

    /// Persist the finished (or cancelled) run and clear the active slot.
    /// Returns `false` when the workspace/storage identity is already invalid
    /// (the entries are kept as a pending tail and an error is shown); an
    /// accepted background write reports a later disk failure via banner while
    /// keeping the pending tail retryable.
    fn finalize_run(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(run) = self.run.take() else {
            return true;
        };
        self.run_task = None;
        let stopped = run.cancelled;
        let entries = run.transcript_entries(stopped);
        let workspace = run.workspace.clone();
        let conversation = run.conversation;
        let saved = match self.queue_append_entries(&workspace, conversation, entries, cx) {
            Ok(()) => true,
            Err(err) => {
                self.error(
                    format!(
                        "The reply finished but couldn't be saved to disk: {err}. It is still shown here and will be saved when possible."
                    ),
                    cx,
                );
                false
            }
        };
        cx.notify();
        saved
    }

    /// Number of transcript entries currently visible for the active chat,
    /// including unsaved pending entries and the live run.
    pub(super) fn displayed_entry_count(&self) -> usize {
        let Some(ws) = self.workspace.as_ref() else {
            return 0;
        };
        let mut count = ws
            .conversation
            .as_ref()
            .map(|conversation| conversation.entries.len())
            .unwrap_or(0)
            + ws.pending_for_active().len();
        if let Some(run) = self.run.as_ref()
            && ws.path == run.workspace
            && ws.active_conv == Some(run.conversation)
        {
            count += 1; // the user entry
            count += run
                .segments
                .iter()
                .filter(|segment| !matches!(segment, LiveSegment::Status(_)))
                .count();
        }
        count
    }

    /// Ask the current run to stop, fold every event already delivered to its
    /// queue into the live tail, and immediately finalize. The worker process
    /// group is killed by `cancel()`; the drain is non-blocking and does not
    /// wait for the worker or issue a new request.
    fn stop_run(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_mut() else {
            return;
        };
        let drain = run.cancel_and_drain_queued();
        let storage_limited = drain.storage_limited;
        if storage_limited {
            run.storage_stopped = true;
            run.activity = "Storage limit reached".to_string();
        }
        if self.finalize_run(cx) {
            if storage_limited {
                self.info(
                    "Stopped. The reply hit this chat's storage limit; partial output was kept, will be saved, and the remaining queued output was not added.",
                    cx,
                );
            } else {
                self.info("Stopped. Partial output was kept in the transcript.", cx);
            }
        }
    }

    /// Apply one append outcome to the open workspace. On a committed warning
    /// the pending tail is already cleared and the sidebar/active transcript
    /// are updated before surfacing the warning; on failure the pending tail is
    /// left intact for an idempotent retry. A completion for another workspace
    /// never mutates the active UI.
    fn record_append_outcome(
        &mut self,
        workspace: &PathBuf,
        conversation: ConversationId,
        result: AppendIoResult,
        show_failure_banner: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        match result {
            Err(AppendIoError::StorageLimit {
                message,
                recovery_path,
                recovery_warning,
            }) => {
                if let Some(ws) = self.workspace.as_mut()
                    && &ws.path == workspace
                {
                    ws.clear_pending_after_recovery(conversation);
                }
                let mut text = format!(
                    "This turn was too large for a chat's storage limit ({message}). A complete copy was saved to {recovery_path}; nothing was truncated, and the chat is no longer blocked by a retry."
                );
                if let Some(warning) = recovery_warning {
                    text.push_str(&format!(" Durability warning: {warning}"));
                }
                cx.notify();
                self.error(text, cx);
                Ok(())
            }
            result => {
                let Some(ws) = self.workspace.as_mut() else {
                    return match result {
                        Ok(_) => Ok(()),
                        Err(AppendIoError::Retryable(err)) => Err(err),
                        Err(AppendIoError::StorageLimit { .. }) => unreachable!(),
                    };
                };
                if &ws.path != workspace {
                    return match result {
                        Ok(_) => Ok(()),
                        Err(AppendIoError::Retryable(err)) => Err(err),
                        Err(AppendIoError::StorageLimit { .. }) => unreachable!(),
                    };
                }
                let applied = match result {
                    Ok(outcome) => apply_append_turn_outcome(ws, conversation, Ok(outcome)),
                    Err(AppendIoError::Retryable(err)) => {
                        apply_append_turn_outcome(ws, conversation, Err(err))
                    }
                    Err(AppendIoError::StorageLimit { .. }) => unreachable!(),
                };
                match applied {
                    Ok(notice) => {
                        cx.notify();
                        if let Some((info, new_name)) = notice.continuation {
                            self.expanded.clear();
                            self.chat_render.scroll_transcript_to_bottom();
                            let mut text = format!(
                                "“{}” reached its storage limit, so this turn was saved in a new continuation chat “{}” in the same workspace. The earlier chat was left unchanged.",
                                info.previous_name, new_name
                            );
                            if let Some(warning) = notice.warning {
                                text.push_str(&format!(
                                    " The folder couldn't be synced after saving: {warning}"
                                ));
                                self.error(text, cx);
                            } else {
                                self.info(text, cx);
                            }
                        } else if let Some(warning) = notice.warning {
                            self.error(
                                format!(
                                    "The reply was saved, but the folder couldn't be synced: {warning}"
                                ),
                                cx,
                            );
                        }
                        Ok(())
                    }
                    Err(err) => {
                        cx.notify();
                        if show_failure_banner {
                            self.error(
                                format!(
                                    "The reply finished but couldn't be saved to disk: {err}. It is still shown here and will be saved when possible."
                                ),
                                cx,
                            );
                        }
                        Err(err)
                    }
                }
            }
        }
    }

    /// Finish an accepted background append if it is still the current flight.
    fn finish_chat_write(&mut self, token: u64, result: AppendIoResult, cx: &mut Context<Self>) {
        if self.chat_write.as_ref().map(|flight| flight.token) != Some(token) {
            return;
        }
        let Some(flight) = self.chat_write.take() else {
            return;
        };
        let _ =
            self.record_append_outcome(&flight.workspace, flight.conversation, result, true, cx);
    }

    /// Wait for a background append to finish and apply its single outcome on
    /// the UI thread. Used at synchronous boundaries (send retry, switch,
    /// close, quit, delete/new) so those paths never start a duplicate write.
    fn settle_chat_write(&mut self, cx: &mut Context<Self>) {
        let Some(flight) = self.chat_write.take() else {
            return;
        };
        let outcome = {
            let (lock, ready) = &*flight.outcome;
            let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
            loop {
                if let Some(result) = guard.take() {
                    break result;
                }
                guard = ready
                    .wait(guard)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        };
        let _ =
            self.record_append_outcome(&flight.workspace, flight.conversation, outcome, false, cx);
    }

    /// Combine any retryable tail of `conversation` with `entries`, record the
    /// combined tail as pending, and start one guarded background append.
    fn queue_append_entries(
        &mut self,
        workspace: &PathBuf,
        conversation: ConversationId,
        entries: Vec<TranscriptEntry>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.settle_chat_write(cx);
        let (combined, continuation_name) = {
            let Some(ws) = self.workspace.as_mut() else {
                return Err("no workspace is open".to_string());
            };
            if &ws.path != workspace {
                return Err("the workspace changed before the reply could be saved".to_string());
            }
            if ws
                .pending_conv
                .is_some_and(|pending| pending != conversation)
                && !ws.pending_entries.is_empty()
            {
                return Err("another chat still has unsaved entries".to_string());
            }
            let mut combined = Vec::new();
            if ws.pending_conv == Some(conversation) {
                combined.append(&mut ws.pending_entries);
            }
            combined.extend(entries);
            if combined.is_empty() {
                return Ok(());
            }
            let continuation_name = continuation_chat_name(
                ws.conversation
                    .as_ref()
                    .filter(|current| current.id == conversation)
                    .map(|current| current.name.as_str())
                    .unwrap_or("Chat"),
                &ws.convs,
            );
            ws.remember_pending_tail(conversation, combined.clone());
            (combined, continuation_name)
        };
        let Some(store) = self.store.clone() else {
            cx.notify();
            return Err("local storage is unavailable".to_string());
        };
        let outcome: AppendOutcomeCell = Arc::new((Mutex::new(None), Condvar::new()));
        let slot = outcome.clone();
        let ws_path = workspace.clone();
        self.chat_write_seq = self.chat_write_seq.wrapping_add(1);
        let token = self.chat_write_seq;
        self.chat_write = Some(ChatWriteFlight {
            token,
            workspace: ws_path.clone(),
            conversation,
            outcome: outcome.clone(),
        });
        // Start the blocking store call immediately on the background executor
        // so a synchronous close/quit can always wait for its result even if
        // the foreground completion callback has not been polled yet.
        let background = cx.background_spawn(async move {
            let result = store_append_turn(
                &store,
                &ws_path,
                conversation,
                &combined,
                Some(continuation_name),
            );
            let (lock, ready) = &*slot;
            {
                let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
                *guard = Some(result.clone());
                ready.notify_all();
            }
            result
        });
        cx.spawn(async move |weak, cx| {
            let result = background.await;
            let _ = weak.update(cx, |app, cx| app.finish_chat_write(token, result, cx));
        })
        .detach();
        cx.notify();
        Ok(())
    }

    /// Append `entries` (after any unsaved tail of the same chat) in one atomic
    /// store write on the calling thread. Used by synchronous flush boundaries
    /// and retries. If the write fails the combined entries stay as the pending
    /// tail, replacing any previous tail, so retries are idempotent. A
    /// committed directory-sync warning is surfaced without clearing the tail
    /// twice or faking a failure.
    fn append_entries(
        &mut self,
        workspace: &PathBuf,
        conversation: ConversationId,
        entries: Vec<TranscriptEntry>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.settle_chat_write(cx);
        let (combined, continuation_name) = {
            let Some(ws) = self.workspace.as_mut() else {
                return Err("no workspace is open".to_string());
            };
            if &ws.path != workspace {
                return Err("the workspace changed before the reply could be saved".to_string());
            }
            if ws
                .pending_conv
                .is_some_and(|pending| pending != conversation)
                && !ws.pending_entries.is_empty()
            {
                return Err("another chat still has unsaved entries".to_string());
            }
            let mut combined = Vec::new();
            if ws.pending_conv == Some(conversation) {
                combined.append(&mut ws.pending_entries);
            }
            combined.extend(entries);
            if combined.is_empty() {
                return Ok(());
            }
            let continuation_name = continuation_chat_name(
                ws.conversation
                    .as_ref()
                    .filter(|current| current.id == conversation)
                    .map(|current| current.name.as_str())
                    .unwrap_or("Chat"),
                &ws.convs,
            );
            ws.remember_pending_tail(conversation, combined.clone());
            (combined, continuation_name)
        };
        let Some(store) = self.store.clone() else {
            cx.notify();
            return Err("local storage is unavailable".to_string());
        };
        let result = store_append_turn(
            &store,
            workspace,
            conversation,
            &combined,
            Some(continuation_name),
        );
        self.record_append_outcome(workspace, conversation, result, false, cx)
    }

    /// Retry persisting the unsaved tail of the active chat. The tail is never
    /// duplicated or dropped: on failure it stays exactly as it was. If a
    /// background append is still running, normal UI actions refuse to block
    /// waiting for it (they can be retried in a moment); close/quit settles it
    /// explicitly with `settle_chat_write`.
    fn flush_pending(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        if self.chat_nav_pending.is_some() {
            return Err("a chat change is still in progress; try again in a moment".to_string());
        }
        if self.chat_write.is_some() {
            return Err(
                "the previous reply is still being saved; try again in a moment".to_string(),
            );
        }
        let Some(ws) = self.workspace.as_ref() else {
            return Ok(());
        };
        let Some(conversation) = ws.pending_conv else {
            return Ok(());
        };
        if ws.pending_entries.is_empty() {
            return Ok(());
        }
        let workspace = ws.path.clone();
        self.append_entries(&workspace, conversation, Vec::new(), cx)
    }

    fn invalidate_chat_navigation(&mut self) {
        self.chat_nav_seq = self.chat_nav_seq.wrapping_add(1);
        self.chat_nav_pending = None;
    }

    fn begin_chat_navigation(
        &mut self,
        workspace: &std::path::Path,
        kind: ChatNavKind,
    ) -> (u64, ChatNavOutcomeCell) {
        self.chat_nav_seq = self.chat_nav_seq.wrapping_add(1);
        let seq = self.chat_nav_seq;
        let outcome: ChatNavOutcomeCell = Arc::new((Mutex::new(None), Condvar::new()));
        self.chat_nav_pending = Some(ChatNavPending {
            seq,
            workspace: workspace.to_path_buf(),
            kind,
            outcome: outcome.clone(),
        });
        (seq, outcome)
    }

    /// Wait for an in-flight memory save during close/quit and return its
    /// result so failure keeps the window open or is reported in forced quit.
    fn settle_memory_save_for_exit(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(flight) = self.memory_save.take() else {
            return Ok(());
        };
        let outcome = {
            let (lock, ready) = &*flight.outcome;
            let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
            loop {
                if let Some(result) = guard.take() {
                    break result;
                }
                guard = ready
                    .wait(guard)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        };
        match outcome {
            Ok(()) => {
                self.failed_memory_drafts.clear(&flight.workspace);
                if let Some(ws) = self.workspace.as_mut()
                    && ws.path == flight.workspace
                {
                    ws.memory = flight.text;
                    cx.notify();
                }
                Ok(())
            }
            Err(err) => {
                let message = format!("Couldn't save workspace memory: {err}");
                self.failed_memory_drafts.record(
                    &flight.workspace,
                    flight.text.clone(),
                    message.clone(),
                );
                if self
                    .workspace
                    .as_ref()
                    .is_some_and(|ws| ws.path == flight.workspace)
                {
                    Err(message)
                } else {
                    Err(format!(
                        "Workspace memory for “{}” could not be saved: {err}",
                        flight.workspace_name
                    ))
                }
            }
        }
    }

    // -- Window close ------------------------------------------------------

    /// Cancel active work and synchronously flush every pending change.
    ///
    /// Shared by normal window close (`forced = false`, where failure keeps
    /// the window open) and application quit (`forced = true`, where GPUI and
    /// AppKit cannot cancel termination, so every independent save is still
    /// attempted and any failures are returned for visible reporting). All
    /// state transitions consume the work they finalize, so a normal close
    /// followed by an app quit (or a retry after a failed close) cannot
    /// duplicate finalized transcript entries.
    fn finalize_for_exit(
        &mut self,
        forced: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), Vec<(String, String)>> {
        // Phase 1: issue every non-blocking cancellation before any drain,
        // join, or synchronous write below. This keeps quit/close responsive
        // and prevents a slow recording or speech drain from delaying stop of
        // the active chat/build, selection, picker, or proposal work.
        self.workspace_menu_open = false;
        self.modal_sub = None;
        self.close_rail_dialog_for_exit(cx);
        self.invalidate_build_preview();
        self.cancel_model_discovery();

        // Dropping Picker cancels its background model discovery task/child.
        if self.picker.is_some() || self.view == MainView::Picker {
            self.close_picker(cx);
        }
        // Dropping Dictate immediately cancels a live recording asynchronously
        // and synchronously signals its worker flags and proposal handle; any
        // proposal already received is not applied.
        if self.is_dictating() || self.dictate_after_picker {
            self.close_dictate_for_exit(cx);
        }
        // Dropping Selection cancels its crop renderer/model run and releases
        // its temporary workspace. A proposal not explicitly appended is
        // discarded.
        if self.is_selecting() || self.selection_after_picker {
            self.close_selection(cx);
        }
        // Dropping the ActionPanel cancels its background preparation; no run
        // is dispatched and the graph/proposal is left untouched.
        if self.is_action_panel_open() || self.action_after_picker.is_some() {
            self.close_action_panel(cx);
        }
        self.action_after_picker = None;
        self.cancel_pending_action(cx);
        self.cancel_pending_transitions();
        // If close later fails and a modal error replaces an open recovered
        // memory dialog, keep its latest edits in the workspace-bound draft.
        self.preserve_recovered_memory_draft(cx);

        // Cancel the active chat/build run immediately and fold already
        // delivered events into its live tail; finalization (and its possible
        // blocking disk write) happens only after all cancellation signals
        // above and the bounded speech/proposal cancellation drain below.
        if let Some(run) = self.run.as_mut() {
            run.cancelled = true;
            run.run.cancel();
            run.cancel_and_drain_queued();
        }

        // Phase 2: cancel every tracked Dictate worker (including dismissed
        // panels' speech/proposal jobs) synchronously, then bounded-drain them
        // before touching blocking chat/graph writes.
        let speech_drained = crate::dictate::shutdown_for_exit(Duration::from_secs(5), forced);
        if !speech_drained && forced {
            eprintln!(
                "aero: speech cleanup did not finish within the shutdown deadline; remaining workers were cancelled"
            );
        }

        // Phase 3: persist finalized partial chat/build output, then flush
        // unsaved graph/memory/settings. Normal close failures return while
        // keeping pending tails and editor state intact for recovery.
        if self.run.is_some() {
            if let Some(run) = self.run.as_mut() {
                // Fold any events delivered between the initial cancel and
                // the bounded worker drain; still non-blocking.
                run.cancel_and_drain_queued();
            }
            self.finalize_run(cx);
        }
        self.run_task = None;
        // Await any in-flight chat navigation before fallible saves. New/Delete
        // may already have mutated disk, so applying the real outcome exactly
        // once prevents a live app (when close later fails) from pointing at a
        // deleted chat and avoids losing a replacement completion on quit.
        self.settle_chat_navigation_for_exit(cx);
        // Close/quit is the one synchronous boundary that may wait for an
        // in-flight background append, so the write happens once before exit.
        self.settle_chat_write(cx);

        let mut failures = Vec::new();
        if let Err(err) = self.flush_pending(cx) {
            let message = if forced {
                format!(
                    "The latest reply could not be written to disk ({err}). aero is quitting anyway, so this unsaved reply may be lost. Free some disk space or fix the data folder, then close again."
                )
            } else {
                format!(
                    "The latest reply could not be written to disk ({err}), so aero stayed open to keep it. Free some disk space or fix the data folder, then close again."
                )
            };
            failures.push(("Couldn't save your conversation".to_string(), message));
            if !forced {
                return Err(failures);
            }
        }

        if let Err(err) = self.settle_memory_save_for_exit(cx) {
            let message = if forced {
                format!(
                    "Workspace memory could not be written before quitting ({err}). This change may be lost after aero exits."
                )
            } else {
                format!(
                    "Workspace memory could not be written ({err}), so aero stayed open to keep your edit. Free some disk space or fix the data folder, then close again."
                )
            };
            failures.push(("Couldn't save workspace memory".to_string(), message));
            if !forced {
                return Err(failures);
            }
        }

        if let Err(message) = self.flush_graph(cx) {
            // Only a successful Save As copy of the exact current graph that
            // is still intact on disk can let the window close while the
            // workspace slot remains unwritable.
            let mut rescue_problem = String::new();
            let rescued = if self.graph_doc.rescue.is_some() {
                match self.rescue_copy_is_intact(cx) {
                    Ok(()) => true,
                    Err(err) => {
                        rescue_problem = format!("\n\nThe saved copy can’t be used: {err}.");
                        false
                    }
                }
            } else {
                false
            };
            if !rescued {
                let target = if self.workspace.is_some() {
                    self.workspace
                        .as_ref()
                        .map(|ws| format!("the graph for {}", ws.path.display()))
                        .unwrap_or_else(|| "the current graph".to_string())
                } else {
                    "your local draft graph".to_string()
                };
                let message = if forced {
                    let rescue = if self.workspace.is_some() {
                        "This unsaved graph may be lost; save a copy with “Save As” before quitting next time."
                    } else {
                        "This unsaved local draft graph may be lost; save a copy with “Save As” before quitting next time."
                    };
                    format!(
                        "{target} could not be written before quitting.\n\n{message}\n\n{rescue}{rescue_problem}"
                    )
                } else {
                    let rescue = if self.workspace.is_some() {
                        "Use “Save As” to save a copy somewhere else, then close again. That saved copy must be reopened later because the original workspace autosave slot was not updated."
                    } else {
                        "Use “Save As” to save a copy somewhere else, then close again. That saved copy must be reopened later because the local draft file could not be updated."
                    };
                    format!(
                        "{target} could not be written, so aero stayed open to protect your work.\n\n{message}\n\n{rescue}{rescue_problem}"
                    )
                };
                failures.push(("Couldn't autosave your graph".to_string(), message));
                if !forced {
                    return Err(failures);
                }
            }
        }

        let _ = self.persist_prefs(cx);
        // Bounded cleanup wait for agent worker/reaper threads and retained
        // private workspaces after all active work has been cancelled and all
        // durable writes attempted. Skipped by the early normal-close veto
        // returns above so a recoverable window stays open without blocking.
        let agents_drained = agent::shutdown_workers_for_exit(Duration::from_millis(1500));
        if !agents_drained && (forced || failures.is_empty()) {
            eprintln!(
                "aero: agent cleanup did not finish within the shutdown deadline; remaining workers were cancelled"
            );
        }
        if failures.is_empty() {
            // Completion of an in-flight canvas operation must not apply after
            // the window closes; its synchronous save/flush above already made
            // the current graph durable. Detach background writers before the
            // document is gone.
            if self.canvas_op.take().is_some() {
                self.canvas_op_seq = self.canvas_op_seq.wrapping_add(1);
            }
            self.autosave_gate.clear_authority();
            Ok(())
        } else {
            Err(failures)
        }
    }

    /// Called by the platform when the window is asked to close. Returns
    /// `false` to keep the window open (only when work could not be saved).
    fn on_close_requested(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.finalize_for_exit(false, cx) {
            Ok(()) => true,
            Err(failures) => {
                if let Some((title, message)) = failures.into_iter().next() {
                    self.show_message(window, title, message, cx);
                }
                false
            }
        }
    }

    /// Called synchronously by GPUI's app-quit observer (Cmd+Q / AppKit
    /// termination / `cx.quit()`). GPUI cannot cancel an app quit, so try all
    /// independent saves and surface any failure instead of discarding data
    /// silently.
    fn on_app_quit_requested(&mut self, cx: &mut Context<Self>) {
        let result = self.finalize_for_exit(true, cx);
        // Release native tablet/input proxies while the display still exists.
        self.tablet = None;
        let Err(failures) = result else {
            return;
        };
        let mut description = String::from(
            "aero could not save all pending changes before quitting.\n\nThis quit cannot be cancelled by the application, so unsaved work may be lost after this dialog is dismissed.",
        );
        for (title, message) in failures {
            description.push_str("\n\n");
            description.push_str(&title);
            description.push_str(":\n");
            description.push_str(&message);
        }
        eprintln!("aero: {description}");
        let desktop = cfg!(any(target_os = "windows", target_os = "macos"))
            || ((std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty())
                || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty()))
                && std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
                    .is_some_and(|value| !value.is_empty()));
        if desktop {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Error)
                    .set_title("aero couldn't save all changes before quitting")
                    .set_description(description.as_str())
                    .show();
            }));
        }
    }

    // -- Store error screen ------------------------------------------------

    fn on_retry_store(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.retry_store(window, cx);
        if self.store.is_some() {
            self.info("Local storage is ready.", cx);
        }
    }
}

/// Shorten a tool/status line for the compact status-strip readout.
fn short_activity(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(64).collect();
    if line.chars().count() > 64 {
        out.push('…');
    }
    if out.is_empty() {
        "Working…".to_string()
    } else {
        out
    }
}

impl Render for AeroApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.window_handle = Some(window.window_handle());
        // Never leave a hidden workspace-menu backdrop/guard mounted behind a
        // modal or rail dialog: it would consume presses meant for the modal.
        if self.modal.is_some() || self.rail_dialog_open(cx) {
            self.workspace_menu_open = false;
        }
        self.ensure_overlay_focus(window, cx);
        let overlay = self.key_guard_overlay();
        self.key_guard.borrow_mut().observe_state(
            window.focused(cx),
            window.is_window_active(),
            overlay,
        );
        let root_weak = cx.weak_entity();
        // Note: the root itself must NOT use `track_focus`: an ancestor focusable
        // would claim every click (and prevent inner inputs from focusing).
        // Instead a tiny focus anchor registers `focus_handle` for programmatic
        // focus of dialogs/pickers, and key actions bubble from it to the root.
        let mut root = div()
            .id("aero-root")
            .key_context("Aero")
            .on_action(cx.listener(Self::on_show_graph_action))
            .on_action(cx.listener(Self::on_show_chat_action))
            .on_action(cx.listener(Self::on_new_chat_action))
            .on_action(cx.listener(Self::on_build_shortcut))
            .on_action(cx.listener(Self::on_open_graph_shortcut))
            .on_action(cx.listener(Self::on_save_graph_shortcut))
            .on_action(cx.listener(Self::on_escape_action))
            .capture_any_mouse_down({
                let guard = Rc::clone(&self.key_guard);
                move |_: &MouseDownEvent, _window, _cx| guard.borrow_mut().reset_pointer()
            })
            .capture_key_down({
                let guard = Rc::clone(&self.key_guard);
                move |event: &KeyDownEvent, _window, _cx| {
                    if event.is_held {
                        guard.borrow_mut().on_key_down_held(&event.keystroke.key);
                    }
                }
            })
            .capture_key_up({
                let guard = Rc::clone(&self.key_guard);
                let weak = root_weak;
                move |event: &KeyUpEvent, window, cx| {
                    let focus = window.focused(cx);
                    let active = window.is_window_active();
                    let overlay = weak
                        .upgrade()
                        .map_or_else(key_guard::OverlayState::default, |entity| {
                            entity.read(cx).key_guard_overlay()
                        });
                    let allowed = guard.borrow_mut().on_key_up(
                        &event.keystroke.key,
                        event.keystroke.modifiers.modified(),
                        focus,
                        active,
                        overlay,
                    );
                    if !allowed {
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }
            })
            .relative()
            .size_full()
            .bg(chrome::col(d::ROOT))
            .text_color(chrome::col(d::TEXT))
            .font_family(cx.theme().font_family.clone())
            .child(
                div()
                    .track_focus(&self.focus_handle)
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .w(px(1.))
                    .h(px(1.))
                    .opacity(0.0),
            );

        if self.store.is_none() {
            root = root.child(self.render_store_error(window, cx));
            return root;
        }

        let main = div()
            .flex_1()
            .min_h(px(0.))
            .relative()
            .overflow_hidden()
            .child(self.render_main(window, cx));

        let shell = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(chrome::col(d::SHELL))
            .text_color(chrome::col(d::TEXT))
            .overflow_hidden()
            .child(self.render_header(window, cx))
            .child(self.render_status_strip(window, cx))
            .child(main)
            .child(self.render_footer(window, cx));

        root = root.child(shell);
        if let Some(overlay) = self.render_canvas_busy_overlay(cx) {
            root = root.child(overlay);
        }
        if let Some(overlay) = self.render_transition_busy_overlay(cx) {
            root = root.child(overlay);
        }

        if self.workspace_menu_open {
            root = root.child(self.render_workspace_menu(window, cx));
        }
        if let Some(modal) = self.render_modal(window, cx) {
            root = root.child(modal);
        }
        // Toasts stay behind modals so they never cover dialog buttons.
        if self.modal.is_none()
            && let Some(banner) = self.render_banner(cx)
        {
            root = root.child(banner);
        }
        root
    }
}

impl AeroApp {
    fn render_main(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.view {
            MainView::Tab(Tab::Graph) => self.render_graph_tab(window, cx).into_any_element(),
            MainView::Tab(Tab::Chat) => self.render_chat_tab(window, cx).into_any_element(),
            MainView::Picker => match &self.picker {
                Some(picker) => div()
                    .size_full()
                    .min_h(px(0.))
                    .child(picker.clone())
                    .into_any_element(),
                None => self.render_graph_tab(window, cx).into_any_element(),
            },
            MainView::Dictate => match &self.dictate {
                Some(dictate) => div()
                    .size_full()
                    .min_h(px(0.))
                    .child(dictate.clone())
                    .into_any_element(),
                None => self.render_graph_tab(window, cx).into_any_element(),
            },
            MainView::Selection => match &self.selection {
                Some(selection) => div()
                    .size_full()
                    .min_h(px(0.))
                    .child(selection.clone())
                    .into_any_element(),
                None => self.render_graph_tab(window, cx).into_any_element(),
            },
            MainView::ActionPanel => match &self.action_panel {
                Some(panel) => div()
                    .size_full()
                    .min_h(px(0.))
                    .child(panel.clone())
                    .into_any_element(),
                None => self.render_graph_tab(window, cx).into_any_element(),
            },
        }
    }
}

impl Drop for AeroApp {
    fn drop(&mut self) {
        self.cancel_model_discovery();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PickerGate, PickerRepair, PreviewCompletionGate, overlay_focus_step, picker_gate,
        picker_repair, preview_completion_gate,
    };

    #[test]
    fn overlay_focus_cycles_and_wraps_within_its_scope_only() {
        // Modal/menu Tab order wraps at both ends and enters predictably.
        assert_eq!(overlay_focus_step(5, None, false), Some(0));
        assert_eq!(overlay_focus_step(5, None, true), Some(4));
        assert_eq!(overlay_focus_step(5, Some(0), false), Some(1));
        assert_eq!(overlay_focus_step(5, Some(4), false), Some(0));
        assert_eq!(overlay_focus_step(5, Some(0), true), Some(4));
        assert_eq!(overlay_focus_step(5, Some(3), true), Some(2));
        assert_eq!(overlay_focus_step(1, Some(0), false), Some(0));
        assert_eq!(overlay_focus_step(0, None, false), None);
    }

    #[test]
    fn picker_and_build_preview_are_mutually_exclusive_at_start_and_completion() {
        // While a preview is preparing, opening the picker cancels the preview
        // rather than allowing both to become active.
        assert_eq!(
            picker_gate(false, false, false, false, false, false, true, false),
            PickerGate::CancelPreviewAndOpen
        );
        // A preview never opens its dialog while the picker owns the view.
        assert_eq!(
            preview_completion_gate(false, false, true, true, false, false, false, false),
            PreviewCompletionGate::Occupied
        );
        assert_eq!(
            preview_completion_gate(false, false, false, true, false, false, false, false),
            PreviewCompletionGate::Occupied
        );
        // Once the picker is closed/released, the preview can be retried cleanly.
        assert_eq!(
            preview_completion_gate(false, false, false, false, false, false, false, false),
            PreviewCompletionGate::Proceed
        );
        // While a build is already in flight, a second Build request is refused.
        // (open_build_dialog checks build_preview_pending itself; the picker side
        // is verified above.)
        assert_eq!(
            picker_gate(false, false, false, false, false, false, false, true),
            PickerGate::AlreadyOpen
        );
    }

    #[test]
    fn rail_dialog_blocks_picker_preview_and_releases_when_closed() {
        assert_eq!(
            picker_gate(true, false, false, false, false, false, false, false),
            PickerGate::Refuse(Some(
                "Close the open canvas or action dialog before changing models."
            ))
        );
        assert_eq!(
            preview_completion_gate(false, true, false, false, false, false, false, false),
            PreviewCompletionGate::Occupied
        );
        // Closing the rail dialog restores both operations (no wedge).
        assert_eq!(
            picker_gate(false, false, false, false, false, false, false, false),
            PickerGate::Open
        );
        assert_eq!(
            preview_completion_gate(false, false, false, false, false, false, false, false),
            PreviewCompletionGate::Proceed
        );
    }

    #[test]
    fn stale_picker_state_is_repaired_and_released_not_wedged() {
        // Picker view with its entity is healthy.
        assert_eq!(picker_repair(true, true, true), PickerRepair::Healthy);
        // Entity leaked into another view: clear it so the next open works.
        assert_eq!(
            picker_repair(false, true, true),
            PickerRepair::ClearStaleEntity
        );
        // Subscription leftover also counts as stale.
        assert_eq!(
            picker_repair(false, false, true),
            PickerRepair::ClearStaleEntity
        );
        // Picker view without an entity must not stay stuck showing Picker.
        assert_eq!(
            picker_repair(true, false, false),
            PickerRepair::ResetPickerView
        );
        // Authorize-build-style view switch releases entity + continuation
        // flags; the repaired non-Picker state has no stale entity to clear.
        assert_eq!(picker_repair(false, false, false), PickerRepair::Healthy);
    }
}
