//! App-side canvas book + rail integration: workspace canvas loading is wired
//! through `load_workspace_bundle`, while this module owns canvas lifecycle,
//! safe tab switching, pin/unpin persistence, and rail event dispatch.

use std::path::PathBuf;
use std::time::Instant;

use gpui::*;
use gpui_component::ActiveTheme as _;
use uuid::Uuid;

use crate::graph::{Graph, NodeId};
use crate::icons::{UiIcon, icon};
use crate::rail::{Rail, RailDialogRequest, RailEvent};
use crate::skin::{self, Tone};
use aero::canvases::{Canvas, CanvasBook};
use aero::design as d;

use super::AeroApp;
use super::canvas_ops::{
    CanvasMutationResult, CanvasOpGuard, CanvasOpPhase, CanvasOpRequest, CanvasState,
    CanvasWorkContext, CreateOutcome, CreateResult, DeleteOutcome, DeleteResult, DuplicateOutcome,
    DuplicateResult, GraphSaveOutcome, PendingCanvasOp, PendingGraphSave, PinResult, RenameResult,
    RenameSuccess, SelectOutcome, SelectResult, UnpinResult, execute_canvas_mutation,
    needs_graph_flush, perform_graph_save, stale_canvas_completion,
};
use super::state::{GraphDoc, MainView};
use super::ui::{self, AeroStyled as _};

/// Result of applying the background graph-save phase to the app state.
enum GraphSaveStatus {
    Clean,
    Retry,
    Failed(String),
}

/// Owned rail intent so the entity callback can defer onto a Window safely.
enum RailCommand {
    Select(Uuid),
    Create(String),
    Rename(Uuid, String),
    Duplicate(Uuid, String),
    Delete(Uuid),
    Pin {
        name: String,
        node_id: Option<NodeId>,
        build: bool,
    },
    Unpin(Uuid),
    Run(Uuid),
    Dialog(RailDialogRequest),
}

impl AeroApp {
    // -- Rail installation & sync -----------------------------------------

    /// (Re)create the rail entity for the currently loaded workspace book.
    pub(super) fn install_rail_for_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rail_sub = None;
        self.rail = None;
        self.rail_dialog_open_state = false;
        let Some(book) = self.canvas_book.clone() else {
            cx.notify();
            return;
        };
        let graph = self.editor.read(cx).graph().clone();
        let rail = cx.new(|cx| Rail::new(&book, &graph, window, cx));
        let sub = cx.subscribe(&rail, |this, _rail, event: &RailEvent, cx| {
            this.on_rail_event(event, cx);
        });
        self.rail = Some(rail);
        self.rail_sub = Some(sub);
        self.rail_dialog_open_state = false;
        cx.notify();
    }

    /// Push the authoritative book and active graph into the rail after every
    /// parent change (including graph edits, CRUD, pin/unpin, and run start).
    pub(super) fn sync_rail(&mut self, cx: &mut Context<Self>) {
        let (Some(book), Some(rail)) = (self.canvas_book.clone(), self.rail.clone()) else {
            return;
        };
        let graph = self.editor.read(cx).graph().clone();
        self.rail_dialog_open_state = rail.update(cx, |rail, cx| {
            rail.sync(&book, &graph, cx);
            rail.dialog_open()
        });
    }

    /// Rail surface for the graph tab: the workspace rail when one exists, or
    /// a compact choose-folder placeholder when aero has no workspace yet.
    pub(super) fn render_rail_area(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(rail) = self.rail.as_ref() {
            return rail.clone().into_any_element();
        }
        // Empty-workspace placeholder: same 184px matte panel footprint as
        // the real expanded rail so opening a workspace does not shift the
        // canvas stage horizontally.
        let ui_font = cx.theme().font_family.clone();
        skin::panel()
            .flex_none()
            .w(px(crate::rail::EXPANDED_WIDTH))
            .h_full()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(icon(UiIcon::Folder, 14., rgb(d::TERTIARY)))
                    .child(
                        div()
                            .font_family(ui_font.clone())
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(px(16.))
                            .text_color(rgb(d::SECONDARY))
                            .child("Canvases & actions"),
                    ),
            )
            .child(
                div()
                    .font_family(ui_font.clone())
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(rgb(d::SECONDARY))
                    .child(
                        "Choose a workspace folder to create named canvases and pin reusable actions.",
                    ),
            )
            .child(div().flex_1().min_h(px(0.)))
            .child(
                skin::button("rail-choose-folder", "Choose folder…", Tone::Primary)
                    .w_full()
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.choose_workspace_folder(window, cx);
                    })),
            )
            .child(
                div()
                    .font_family(ui_font)
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(rgb(d::TERTIARY))
                    .child("Edits remain a local draft until you choose a folder."),
            )
            .into_any_element()
    }

    // -- Rail events -------------------------------------------------------

    fn on_rail_event(&mut self, event: &RailEvent, cx: &mut Context<Self>) {
        if let RailEvent::DialogChanged(open) = event {
            // Updated synchronously and without reading the Rail entity: this
            // callback can run while that entity is leased by its own update.
            self.rail_dialog_open_state = *open;
            if !*open {
                self.refocus_active_panel(cx);
            }
            cx.notify();
            return;
        }
        let command = match event {
            RailEvent::Select(id) => RailCommand::Select(*id),
            RailEvent::Create(name) => RailCommand::Create(name.clone()),
            RailEvent::Rename(id, name) => RailCommand::Rename(*id, name.clone()),
            RailEvent::Duplicate(id, name) => RailCommand::Duplicate(*id, name.clone()),
            RailEvent::Delete(id) => RailCommand::Delete(*id),
            RailEvent::Pin {
                name,
                node_id,
                build,
            } => RailCommand::Pin {
                name: name.clone(),
                node_id: *node_id,
                build: *build,
            },
            RailEvent::Unpin(id) => RailCommand::Unpin(*id),
            RailEvent::Run(id) => RailCommand::Run(*id),
            RailEvent::DialogRequest(request) => RailCommand::Dialog(*request),
            RailEvent::DialogChanged(_) => unreachable!("handled above"),
        };
        self.defer_to_window(cx, move |app, window, cx| {
            app.handle_rail_command(command, window, cx);
            app.sync_rail(cx);
        });
    }

    fn open_rail_dialog(
        &mut self,
        request: RailDialogRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Re-check the authoritative busy locks at the moment the deferred
        // request runs, not when the click was first emitted.
        if self.rail_dialog_open(cx) {
            return;
        }
        if let Some(reason) = self.rail_locked_reason(cx) {
            self.info(reason, cx);
            self.focus_active_panel_in(window, cx);
            return;
        }
        let Some(rail) = self.rail.clone() else {
            return;
        };
        self.rail_dialog_open_state = rail.update(cx, |rail, cx| {
            rail.open_requested(request, window, cx);
            rail.dialog_open()
        });
        cx.notify();
    }

    fn handle_rail_command(
        &mut self,
        command: RailCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            RailCommand::Select(id) => self.select_canvas(id, window, cx),
            RailCommand::Create(name) => self.create_canvas(name, window, cx),
            RailCommand::Rename(id, name) => self.rename_canvas(id, name, window, cx),
            RailCommand::Duplicate(id, name) => self.duplicate_canvas(id, name, window, cx),
            RailCommand::Delete(id) => self.delete_canvas(id, window, cx),
            RailCommand::Pin {
                name,
                node_id,
                build,
            } => self.pin_action(name, node_id, build, window, cx),
            RailCommand::Unpin(id) => self.unpin_action(id, window, cx),
            RailCommand::Run(id) => self.begin_run_action(id, window, cx),
            RailCommand::Dialog(request) => self.open_rail_dialog(request, window, cx),
        }
    }

    /// Why canvas/action rail mutations are refused right now, or `None`.
    fn rail_locked_reason(&self, cx: &App) -> Option<&'static str> {
        if self.modal.is_some() {
            return Some("Close the open dialog before changing canvases or actions.");
        }
        if self.is_canvas_op_busy() {
            return Some(
                "Wait for the current canvas operation to finish before changing canvases or actions.",
            );
        }
        if self.rail_dialog_open(cx) {
            return Some(
                "Finish the open canvas or action dialog before changing canvases or actions.",
            );
        }
        if self.is_dictating() {
            return Some("Close Dictate before changing canvases or actions.");
        }
        if self.is_selecting() {
            return Some("Close the captured region before changing canvases or actions.");
        }
        if self.is_running() {
            return Some("Stop the current reply before changing canvases or actions.");
        }
        if self.is_action_busy() {
            return Some("Close the action before changing canvases or actions.");
        }
        if self.picker.is_some() || self.view == MainView::Picker {
            return Some("Finish choosing a model before changing canvases or actions.");
        }
        if self.build_preview_pending {
            return Some(
                "Wait for the build preview to finish before changing canvases or actions.",
            );
        }
        None
    }

    fn lock_or_report(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(reason) = self.rail_locked_reason(cx) {
            self.info(reason, cx);
            self.focus_handle.focus(window);
            return true;
        }
        false
    }

    // -- Canvas CRUD -------------------------------------------------------

    fn select_canvas(&mut self, canvas_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_or_report(window, cx) {
            return;
        }
        let Some(book) = self.canvas_book.as_ref() else {
            self.info("Choose a workspace folder to use named canvases.", cx);
            self.focus_handle.focus(window);
            return;
        };
        if book.active_id() == canvas_id {
            self.focus_handle.focus(window);
            return;
        }
        if !book.canvases().iter().any(|canvas| canvas.id == canvas_id) {
            self.error(
                "That canvas no longer exists. The active canvas was left unchanged.",
                cx,
            );
            self.focus_handle.focus(window);
            return;
        }
        self.begin_canvas_op(CanvasOpRequest::Select { canvas_id }, false, window, cx);
    }

    fn create_canvas(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_or_report(window, cx) {
            return;
        }
        if self.workspace.is_none() || self.canvas_book.is_none() {
            self.info("Choose a workspace folder before creating a canvas.", cx);
            self.focus_handle.focus(window);
            return;
        }
        self.begin_canvas_op(CanvasOpRequest::Create { name }, false, window, cx);
    }

    fn rename_canvas(
        &mut self,
        canvas_id: Uuid,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.lock_or_report(window, cx) {
            return;
        }
        self.begin_canvas_op(
            CanvasOpRequest::Rename { canvas_id, name },
            false,
            window,
            cx,
        );
    }

    fn duplicate_canvas(
        &mut self,
        source_id: Uuid,
        requested_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.lock_or_report(window, cx) {
            return;
        }
        let Some(book) = self.canvas_book.as_ref() else {
            self.info("Choose a workspace folder to duplicate a canvas.", cx);
            self.focus_handle.focus(window);
            return;
        };
        if !book.canvases().iter().any(|canvas| canvas.id == source_id) {
            self.error(
                "That canvas no longer exists, so it couldn't be duplicated.",
                cx,
            );
            self.focus_handle.focus(window);
            return;
        }
        let materialize = book.active_id() == source_id;
        self.begin_canvas_op(
            CanvasOpRequest::Duplicate {
                source_id,
                requested_name,
            },
            materialize,
            window,
            cx,
        );
    }

    fn delete_canvas(&mut self, canvas_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_or_report(window, cx) {
            return;
        }
        let Some(book) = self.canvas_book.as_ref() else {
            return;
        };
        let Some(target) = book.canvases().iter().find(|c| c.id == canvas_id).cloned() else {
            self.error("That canvas no longer exists.", cx);
            self.focus_handle.focus(window);
            return;
        };
        if book.canvases().len() <= 1 {
            self.error(
                format!(
                    "Cannot delete the last canvas “{}”; create another canvas first.",
                    target.name
                ),
                cx,
            );
            self.focus_handle.focus(window);
            return;
        }
        self.begin_canvas_op(CanvasOpRequest::Delete { canvas_id }, false, window, cx);
    }

    // -- Pinned action CRUD ------------------------------------------------

    fn pin_action(
        &mut self,
        name: String,
        node_id: Option<NodeId>,
        build: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.lock_or_report(window, cx) {
            return;
        }
        if self.workspace.is_none() || self.canvas_book.is_none() {
            self.info("Choose a workspace folder before pinning an action.", cx);
            self.focus_handle.focus(window);
            return;
        }
        self.begin_canvas_op(
            CanvasOpRequest::PinAction {
                name,
                node_id,
                build,
            },
            true,
            window,
            cx,
        );
    }

    fn unpin_action(&mut self, action_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if self.lock_or_report(window, cx) {
            return;
        }
        self.begin_canvas_op(
            CanvasOpRequest::UnpinAction { action_id },
            false,
            window,
            cx,
        );
    }

    fn canvas_doc(&self, name: &str, graph: &Graph, dirty: bool) -> GraphDoc {
        let mut doc = GraphDoc::starter();
        doc.title = name.to_string();
        doc.pristine = super::graph_tab::graph_is_pristine(graph);
        if dirty {
            doc.pristine = false;
            doc.dirty = true;
        }
        doc
    }

    // -- Guarded asynchronous canvas operations -----------------------------

    /// True while a canvas create/select/rename/duplicate/delete/pin/unpin
    /// operation is in flight. Guards in app.rs/rail lock out overlapping
    /// actions until the operation completes or fails.
    pub(super) fn is_canvas_op_busy(&self) -> bool {
        self.canvas_op.is_some() || self.is_transition_busy()
    }

    fn canvas_state(&self) -> CanvasState {
        CanvasState {
            workspace: self.workspace.as_ref().map(|ws| ws.path.clone()),
            active_canvas_id: self.canvas_book.as_ref().map(|book| book.active_id()),
            editor_id: self.editor.entity_id().as_u64(),
            change_seq: self.graph_doc.change_seq,
            dirty: self.graph_doc.dirty,
            writing: self.graph_doc.write_seq.is_some(),
        }
    }

    /// Full-window mouse/keyboard shield while a background canvas operation
    /// runs, so edits cannot race the captured graph snapshot or book state.
    pub(super) fn render_canvas_busy_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.canvas_op.as_ref()?;
        let detail = pending.request.busy_detail(pending.phase);
        Some(
            div()
                .id("canvas-op-busy")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .occlude()
                .bg(ui::color_a(d::ROOT, 0.38))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .child(
                    skin::panel()
                        .px(px(18.))
                        .py(px(14.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(skin::led(d::ACCENT))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .ui_font(cx)
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ui::color(d::TEXT))
                                        .child(detail),
                                )
                                .child(
                                    div()
                                        .ui_font(cx)
                                        .text_size(px(11.))
                                        .text_color(ui::color(d::SECONDARY))
                                        .child("Canvas changes are guarded until this finishes."),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Same target selection as graph-tab autosave: active canvas slot,
    /// legacy workspace graph, or the pre-workspace local draft file.
    fn canvas_graph_save_target(&self) -> Result<PathBuf, String> {
        let Some(store) = self.store.as_ref() else {
            return Err("local storage is unavailable".to_string());
        };
        if let Some(ws) = self.workspace.as_ref() {
            if let Some(book) = self.canvas_book.as_ref() {
                return Ok(book.active_path());
            }
            store.graph_path(&ws.path).map_err(|err| format!("{err:#}"))
        } else {
            self.local_draft_path()
                .ok_or_else(|| "local storage is unavailable".to_string())
        }
    }

    /// Prepare the background save phase for an operation. Mirroring
    /// `flush_graph` / `materialize_current_graph`, a clean graph needs no
    /// write unless `materialize` requires the starter file to exist.
    fn begin_canvas_graph_save(
        &mut self,
        materialize: bool,
        cx: &mut Context<Self>,
    ) -> Result<Option<PendingGraphSave>, String> {
        let dirty = self.graph_doc.dirty;
        let writing = self.graph_doc.write_seq.is_some();
        let has_error = self.graph_doc.error.is_some();
        if materialize {
            let target = self.canvas_graph_save_target()?;
            if !needs_graph_flush(dirty, writing, has_error, true, target.exists()) {
                return Ok(None);
            }
            Ok(Some(self.start_canvas_save_job(target, cx)))
        } else if needs_graph_flush(dirty, writing, has_error, false, false) {
            let target = self.canvas_graph_save_target()?;
            Ok(Some(self.start_canvas_save_job(target, cx)))
        } else {
            Ok(None)
        }
    }

    fn start_canvas_save_job(&mut self, path: PathBuf, cx: &mut Context<Self>) -> PendingGraphSave {
        // Register a fresh gate sequence; any in-flight autosave becomes
        // stale and its completion is ignored by `finish_autosave`.
        let save_seq = self.autosave_gate.begin();
        let change_seq = self.graph_doc.change_seq;
        let graph = self.editor.read(cx).graph().clone();
        self.graph_doc.write_seq = Some(save_seq);
        self.graph_doc.dirty = true;
        self.graph_doc.error = None;
        cx.notify();
        PendingGraphSave {
            save_seq,
            change_seq,
            path,
            graph,
        }
    }

    fn begin_canvas_op(
        &mut self,
        request: CanvasOpRequest,
        materialize: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = self.flush_pending(cx) {
            let message = request.chat_save_failure(&err);
            self.show_message(window, request.window_title(), message, cx);
            return;
        }
        let save_job = match self.begin_canvas_graph_save(materialize, cx) {
            Ok(job) => job,
            Err(message) => {
                let text = request.graph_save_failure(&message);
                self.show_message(window, request.window_title(), text, cx);
                return;
            }
        };
        let phase = if save_job.is_some() {
            CanvasOpPhase::Saving
        } else {
            CanvasOpPhase::Applying
        };
        self.canvas_op_seq = self.canvas_op_seq.wrapping_add(1);
        let seq = self.canvas_op_seq;
        let guard = CanvasOpGuard {
            workspace: self.workspace.as_ref().map(|ws| ws.path.clone()),
            active_canvas_id: self.canvas_book.as_ref().map(|book| book.active_id()),
            editor_id: self.editor.entity_id().as_u64(),
            change_seq: self.graph_doc.change_seq,
        };
        self.canvas_op = Some(PendingCanvasOp {
            seq,
            request: request.clone(),
            phase,
            materialize_graph: materialize,
            guard,
        });
        self.workspace_menu_open = false;
        // Move keyboard focus off the editor while the shield is up.
        self.focus_handle.focus(window);
        self.info(request.busy_detail(phase), cx);
        match save_job {
            Some(job) => self.spawn_canvas_graph_save(seq, job, window, cx),
            None => self.spawn_canvas_mutation(seq, window, cx),
        }
        cx.notify();
    }

    fn spawn_canvas_graph_save(
        &mut self,
        seq: u64,
        job: PendingGraphSave,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let gate = self.autosave_gate.clone();
        let save_seq = job.save_seq;
        let saved_change_seq = job.change_seq;
        let path = job.path;
        let graph = job.graph;
        cx.spawn_in(window, async move |weak, cx| {
            let outcome = cx
                .background_spawn(async move {
                    perform_graph_save(gate.as_ref(), save_seq, &path, &graph)
                })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.on_canvas_graph_saved(seq, save_seq, saved_change_seq, outcome, window, cx);
            });
        })
        .detach();
    }

    fn on_canvas_graph_saved(
        &mut self,
        seq: u64,
        save_seq: u64,
        saved_change_seq: u64,
        outcome: GraphSaveOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .canvas_op
            .as_ref()
            .is_some_and(|pending| pending.seq == seq && pending.phase == CanvasOpPhase::Saving);
        if !matches {
            // Cancelled (for example by close) or superseded: never continue
            // the canvas mutation, but settle this document's own outstanding
            // save so autosave/canvas ops cannot wedge.
            self.settle_cancelled_transition_save(save_seq, saved_change_seq, outcome, cx);
            return;
        }
        match self.apply_canvas_graph_save(save_seq, saved_change_seq, outcome, cx) {
            GraphSaveStatus::Clean => {
                if let Some(pending) = self.canvas_op.as_mut()
                    && pending.seq == seq
                {
                    pending.phase = CanvasOpPhase::Applying;
                    pending.guard.change_seq = self.graph_doc.change_seq;
                }
                self.spawn_canvas_mutation(seq, window, cx);
                cx.notify();
            }
            GraphSaveStatus::Retry => {
                let materialize = self
                    .canvas_op
                    .as_ref()
                    .is_some_and(|pending| pending.seq == seq && pending.materialize_graph);
                match self.begin_canvas_graph_save(materialize, cx) {
                    Ok(Some(job)) => {
                        if let Some(pending) = self.canvas_op.as_mut()
                            && pending.seq == seq
                        {
                            pending.phase = CanvasOpPhase::Saving;
                        }
                        self.spawn_canvas_graph_save(seq, job, window, cx);
                        cx.notify();
                    }
                    Ok(None) => {
                        if let Some(pending) = self.canvas_op.as_mut()
                            && pending.seq == seq
                        {
                            pending.phase = CanvasOpPhase::Applying;
                            pending.guard.change_seq = self.graph_doc.change_seq;
                        }
                        self.spawn_canvas_mutation(seq, window, cx);
                        cx.notify();
                    }
                    Err(message) => self.fail_canvas_op_save(seq, &message, window, cx),
                }
            }
            GraphSaveStatus::Failed(message) => {
                self.fail_canvas_op_save(seq, &message, window, cx);
            }
        }
    }

    fn fail_canvas_op_save(
        &mut self,
        seq: u64,
        message: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .canvas_op
            .as_ref()
            .is_some_and(|pending| pending.seq == seq)
        {
            return;
        }
        if let Some(pending) = self.canvas_op.take() {
            let text = pending.request.graph_save_failure(message);
            self.show_message(window, pending.request.window_title(), text, cx);
        }
        self.focus_handle.focus(window);
        cx.notify();
    }

    fn apply_canvas_graph_save(
        &mut self,
        save_seq: u64,
        saved_change_seq: u64,
        outcome: GraphSaveOutcome,
        cx: &mut Context<Self>,
    ) -> GraphSaveStatus {
        if self.graph_doc.write_seq != Some(save_seq) {
            // Another save/flush replaced us. Proceed only if the graph is
            // already clean for the current revision.
            if !self.graph_doc.dirty
                && self.graph_doc.write_seq.is_none()
                && self.graph_doc.error.is_none()
            {
                return GraphSaveStatus::Clean;
            }
            if let Some(err) = self.graph_doc.error.clone() {
                return GraphSaveStatus::Failed(err);
            }
            return GraphSaveStatus::Retry;
        }
        match outcome {
            GraphSaveOutcome::Committed => {
                self.graph_doc.last_saved = Some(Instant::now());
                if self.graph_doc.change_seq == saved_change_seq {
                    self.graph_doc.saved_seq = saved_change_seq;
                    self.graph_doc.dirty = false;
                    self.graph_doc.write_seq = None;
                    self.graph_doc.error = None;
                    self.clear_carried_draft();
                    cx.notify();
                    GraphSaveStatus::Clean
                } else {
                    // An edit landed after the commit; keep the newer graph
                    // dirty and flush it before any swap.
                    self.graph_doc.write_seq = None;
                    self.graph_doc.dirty = true;
                    cx.notify();
                    GraphSaveStatus::Retry
                }
            }
            GraphSaveOutcome::CommittedWithWarning(warning) => {
                let message = format!(
                    "Saved with a durability warning: {warning}. Your edits are on disk, but the save may not survive a crash or power loss; try saving again."
                );
                self.graph_doc.last_saved = Some(Instant::now());
                self.graph_doc.error = Some(message.clone());
                self.graph_doc.dirty = true;
                self.graph_doc.write_seq = None;
                cx.notify();
                GraphSaveStatus::Failed(message)
            }
            GraphSaveOutcome::Conflict(message) => {
                let message = format!("Save conflict: {message}");
                self.graph_doc.error = Some(message.clone());
                self.graph_doc.dirty = true;
                self.graph_doc.write_seq = None;
                cx.notify();
                GraphSaveStatus::Failed(message)
            }
            GraphSaveOutcome::Superseded => {
                self.graph_doc.write_seq = None;
                if self.graph_doc.change_seq == saved_change_seq
                    && !self.graph_doc.dirty
                    && self.graph_doc.error.is_none()
                {
                    GraphSaveStatus::Clean
                } else {
                    self.graph_doc.dirty = true;
                    cx.notify();
                    GraphSaveStatus::Retry
                }
            }
            GraphSaveOutcome::Failed(err) => {
                self.graph_doc.write_seq = None;
                self.graph_doc.dirty = true;
                self.graph_doc.error = Some(err.clone());
                cx.notify();
                GraphSaveStatus::Failed(err)
            }
        }
    }

    fn spawn_canvas_mutation(&mut self, seq: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.canvas_op.as_ref() else {
            return;
        };
        if pending.seq != seq || pending.phase != CanvasOpPhase::Applying {
            return;
        }
        let request = pending.request.clone();
        let guard = pending.guard.clone();
        let Some(book) = self.canvas_book.clone() else {
            self.canvas_op = None;
            self.error(
                "Couldn't change canvases because no canvas list is open. Nothing was changed.",
                cx,
            );
            self.focus_handle.focus(window);
            cx.notify();
            return;
        };
        let context = CanvasWorkContext {
            store: self.store.clone(),
            workspace: self.workspace.as_ref().map(|ws| ws.path.clone()),
        };
        if matches!(request, CanvasOpRequest::Delete { .. }) {
            // Invalidate every older autosave timer/write before removing a
            // canvas file so a debounce can never resurrect it.
            let _ = self.autosave_gate.begin();
        }
        cx.spawn_in(window, async move |weak, cx| {
            let result = cx
                .background_spawn(async move { execute_canvas_mutation(&context, book, request) })
                .await;
            let _ = weak.update_in(cx, |app, window, cx| {
                app.on_canvas_mutation_finished(seq, guard, result, window, cx);
            });
        })
        .detach();
    }

    fn on_canvas_mutation_finished(
        &mut self,
        seq: u64,
        guard: CanvasOpGuard,
        result: CanvasMutationResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.canvas_op.as_ref() else {
            return;
        };
        if pending.seq != seq || pending.phase != CanvasOpPhase::Applying {
            return;
        }
        let current = self.canvas_state();
        let stale_reason = stale_canvas_completion(&guard, &current);
        let blocked = self.modal.is_some()
            || self.rail_dialog_open(cx)
            || self.is_dictating()
            || self.is_selecting()
            || self.is_running()
            || self.is_action_busy()
            || self.build_preview_pending
            || self.picker.is_some()
            || self.view == MainView::Picker;
        if stale_reason.is_some() || blocked {
            self.canvas_op = None;
            let reason = stale_reason.unwrap_or("another view became active");
            self.error(
                format!(
                    "The canvas operation finished after the state changed ({reason}), so its result was not applied. Nothing was lost; try again."
                ),
                cx,
            );
            self.focus_handle.focus(window);
            cx.notify();
            return;
        }
        let pending = self.canvas_op.take().expect("pending canvas op checked");
        self.apply_canvas_mutation_result(pending.request, result, window, cx);
        self.sync_rail(cx);
        cx.notify();
    }

    fn apply_canvas_mutation_result(
        &mut self,
        request: CanvasOpRequest,
        result: CanvasMutationResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (request, result) {
            (
                CanvasOpRequest::Select { .. },
                CanvasMutationResult::Select(SelectResult {
                    book,
                    outcome,
                    durability_warning,
                }),
            ) => {
                self.canvas_book = Some(book);
                match outcome {
                    SelectOutcome::Selected {
                        selected_name,
                        graph,
                        graph_handle,
                    } => {
                        let doc = self.canvas_doc(&selected_name, &graph, false);
                        self.autosave_gate.set_workspace_authority(*graph_handle);
                        self.install_editor(*graph, window, cx);
                        self.graph_doc = doc;
                        self.focus_handle.focus(window);
                        if let Some(warning) = durability_warning {
                            self.error(
                                format!(
                                    "Canvas “{selected_name}” is active, but saving the selection reported a durability warning: {warning}"
                                ),
                                cx,
                            );
                        } else {
                            self.info(format!("Canvas “{selected_name}” is active."), cx);
                        }
                    }
                    SelectOutcome::LoadFailed(err) => {
                        self.error(
                            format!(
                                "Couldn't switch canvas because its graph couldn't be loaded: {err}. The current canvas is still open."
                            ),
                            cx,
                        );
                        self.focus_handle.focus(window);
                    }
                    SelectOutcome::SelectFailed(err) => {
                        self.error(
                            format!(
                                "Couldn't select canvas: {err}. The current canvas is still open."
                            ),
                            cx,
                        );
                        self.focus_handle.focus(window);
                    }
                }
            }
            (
                CanvasOpRequest::Create { .. },
                CanvasMutationResult::Create(CreateResult {
                    book,
                    outcome,
                    durability_warning,
                }),
            ) => {
                self.canvas_book = Some(book);
                match outcome {
                    CreateOutcome::CreateFailed(err) => {
                        self.error(
                            format!("Couldn't create canvas: {err}. Nothing was changed."),
                            cx,
                        );
                        self.focus_handle.focus(window);
                    }
                    CreateOutcome::Created {
                        selected_name: Some(selected_name),
                        selected_graph: Some(graph),
                        selected_handle: Some(handle),
                        ..
                    } => {
                        let doc = self.canvas_doc(&selected_name, &graph, false);
                        self.autosave_gate.set_workspace_authority(*handle);
                        self.install_editor(*graph, window, cx);
                        self.graph_doc = doc;
                        self.focus_handle.focus(window);
                        let message = append_durability_warning(
                            format!("Created canvas “{selected_name}”."),
                            durability_warning.as_deref(),
                        );
                        if durability_warning.is_some() {
                            self.error(message, cx);
                        } else {
                            self.success(message, cx);
                        }
                    }
                    CreateOutcome::Created {
                        created,
                        select_error: Some(err),
                        ..
                    } => {
                        let message = append_durability_warning(
                            format!(
                                "Canvas “{}” was created, but couldn't be selected: {err}. Select it from the rail.",
                                created.name
                            ),
                            durability_warning.as_deref(),
                        );
                        self.error(message, cx);
                        self.focus_handle.focus(window);
                    }
                    CreateOutcome::Created { .. } => {}
                }
            }
            (
                CanvasOpRequest::Rename { .. },
                CanvasMutationResult::Rename(RenameResult {
                    book,
                    outcome,
                    durability_warning,
                }),
            ) => {
                self.canvas_book = Some(book);
                match outcome {
                    Ok(RenameSuccess {
                        active_renamed,
                        new_name,
                    }) => {
                        if active_renamed {
                            self.graph_doc.title = new_name.clone();
                        }
                        self.focus_handle.focus(window);
                        let message = append_durability_warning(
                            format!("Renamed canvas to “{new_name}”."),
                            durability_warning.as_deref(),
                        );
                        if durability_warning.is_some() {
                            self.error(message, cx);
                        } else {
                            self.success(message, cx);
                        }
                    }
                    Err(err) => {
                        self.error(
                            format!("Couldn't rename canvas: {err}. Nothing was changed."),
                            cx,
                        );
                        self.focus_handle.focus(window);
                    }
                }
            }
            (
                CanvasOpRequest::Duplicate { .. },
                CanvasMutationResult::Duplicate(DuplicateResult {
                    book,
                    outcome,
                    durability_warning,
                }),
            ) => {
                self.canvas_book = Some(book);
                match outcome {
                    DuplicateOutcome::SourcePrepFailed(message) => {
                        self.show_message(
                            window,
                            "Couldn't duplicate canvas",
                            format!(
                                "The source canvas graph couldn't be prepared for copying: {message}. Nothing was changed."
                            ),
                            cx,
                        );
                    }
                    DuplicateOutcome::DuplicateFailed(message) => {
                        self.error(message, cx);
                        self.focus_handle.focus(window);
                    }
                    DuplicateOutcome::SelectLoadFailed(err) => {
                        let message = append_durability_warning(
                            format!(
                                "The duplicate canvas was created, but couldn't be opened because its graph couldn't be loaded: {err}. The current canvas is still open and the duplicate remains in the rail."
                            ),
                            durability_warning.as_deref(),
                        );
                        self.error(message, cx);
                        self.focus_handle.focus(window);
                    }
                    DuplicateOutcome::SelectFailed {
                        final_name,
                        message,
                        active_matches,
                    } => {
                        let failure = append_durability_warning(
                            format!(
                                "Duplicated canvas as “{final_name}”, but couldn't select it: {message}. The current canvas is still open."
                            ),
                            durability_warning.as_deref(),
                        );
                        self.error(failure, cx);
                        self.focus_handle.focus(window);
                        if active_matches {
                            self.success(format!("Duplicated canvas as “{final_name}”."), cx);
                        }
                    }
                    DuplicateOutcome::ReadyToSwitch {
                        final_name,
                        selected_name,
                        graph,
                        graph_handle,
                    } => {
                        let doc = self.canvas_doc(&selected_name, &graph, false);
                        self.autosave_gate.set_workspace_authority(*graph_handle);
                        self.install_editor(*graph, window, cx);
                        self.graph_doc = doc;
                        self.focus_handle.focus(window);
                        let message = append_durability_warning(
                            format!("Duplicated canvas as “{final_name}”."),
                            durability_warning.as_deref(),
                        );
                        if durability_warning.is_some() {
                            self.error(message, cx);
                        } else {
                            self.success(message, cx);
                        }
                    }
                }
            }
            (
                CanvasOpRequest::Delete { .. },
                CanvasMutationResult::Delete(DeleteResult {
                    book,
                    canvas_id,
                    target_name,
                    pinned_removed,
                    active_before,
                    preflight_next,
                    outcome,
                }),
            ) => {
                self.canvas_book = Some(book);
                let still_listed = self
                    .canvas_book
                    .as_ref()
                    .is_some_and(|book| book.canvases().iter().any(|c| c.id == canvas_id));
                let active_after = self
                    .canvas_book
                    .as_ref()
                    .map(|book| book.active_id())
                    .unwrap_or(active_before);
                match outcome {
                    DeleteOutcome::PreflightLoadFailed(err) => {
                        self.error(
                            format!(
                                "Couldn't delete canvas “{target_name}” because the next canvas graph couldn't be loaded first ({err}). Nothing was changed."
                            ),
                            cx,
                        );
                        self.focus_handle.focus(window);
                    }
                    outcome @ (DeleteOutcome::Deleted | DeleteOutcome::DeletedWithWarning(_)) => {
                        let durability_warning = match &outcome {
                            DeleteOutcome::DeletedWithWarning(warning) => Some(warning.clone()),
                            _ => None,
                        };
                        if active_after != active_before {
                            let next = preflight_next
                                .as_deref()
                                .filter(|next| next.0 == active_after)
                                .map(|(_, graph, handle)| (graph.clone(), handle.clone()));
                            let next_name = self
                                .canvas_book
                                .as_ref()
                                .map(|book| book.active().name.clone())
                                .unwrap_or_else(|| "Canvas".to_string());
                            let (graph, handle) = match next {
                                Some((graph, handle)) => (graph, Some(handle)),
                                None => (Graph::starter(), None),
                            };
                            let doc = self.canvas_doc(&next_name, &graph, false);
                            if let Some(handle) = handle {
                                self.autosave_gate.set_workspace_authority(handle);
                            }
                            self.install_editor(graph, window, cx);
                            self.graph_doc = doc;
                        }
                        let pin_note = match pinned_removed.len() {
                            0 => String::new(),
                            1 => format!(" It also removed pinned action “{}”.", pinned_removed[0]),
                            count => format!(" It also removed {count} pinned actions."),
                        };
                        self.focus_handle.focus(window);
                        if let Some(warning) = durability_warning {
                            self.error(
                                format!(
                                    "Deleted canvas “{target_name}”.{pin_note} Durability warning: {warning}"
                                ),
                                cx,
                            );
                        } else {
                            self.success(format!("Deleted canvas “{target_name}”.{pin_note}"), cx);
                        }
                    }
                    DeleteOutcome::DeleteFailed(err) => {
                        self.error(
                            format!("Couldn't delete canvas “{target_name}”: {err}."),
                            cx,
                        );
                        if !still_listed && active_after != active_before {
                            let next = preflight_next
                                .as_deref()
                                .filter(|next| next.0 == active_after)
                                .map(|(_, graph, handle)| (graph.clone(), handle.clone()));
                            if let Some((graph, handle)) = next {
                                let next_name = self
                                    .canvas_book
                                    .as_ref()
                                    .map(|book| book.active().name.clone())
                                    .unwrap_or_else(|| "Canvas".to_string());
                                let doc = self.canvas_doc(&next_name, &graph, false);
                                self.autosave_gate.set_workspace_authority(handle);
                                self.install_editor(graph, window, cx);
                                self.graph_doc = doc;
                            }
                        }
                        self.focus_handle.focus(window);
                    }
                }
            }
            (
                CanvasOpRequest::PinAction { .. },
                CanvasMutationResult::Pin(PinResult {
                    book,
                    active_name,
                    outcome,
                    durability_warning,
                }),
            ) => {
                self.canvas_book = Some(book);
                match outcome {
                    Ok(action) => {
                        self.focus_handle.focus(window);
                        let message = append_durability_warning(
                            pin_action_success_message(&action.name, &active_name, action.build),
                            durability_warning.as_deref(),
                        );
                        if durability_warning.is_some() {
                            self.error(message, cx);
                        } else {
                            self.success(message, cx);
                        }
                    }
                    Err(err) => {
                        self.error(
                            format!("Couldn't pin action: {err}. Nothing was changed."),
                            cx,
                        );
                        self.focus_handle.focus(window);
                    }
                }
            }
            (
                CanvasOpRequest::UnpinAction { .. },
                CanvasMutationResult::Unpin(UnpinResult {
                    book,
                    name,
                    outcome,
                    durability_warning,
                }),
            ) => {
                self.canvas_book = Some(book);
                match outcome {
                    Ok(()) => {
                        self.focus_handle.focus(window);
                        let message = append_durability_warning(
                            format!("Unpinned action “{name}”."),
                            durability_warning.as_deref(),
                        );
                        if durability_warning.is_some() {
                            self.error(message, cx);
                        } else {
                            self.success(message, cx);
                        }
                    }
                    Err(err) => {
                        self.error(
                            format!("Couldn't unpin action “{name}”: {err}. Nothing was changed."),
                            cx,
                        );
                        self.focus_handle.focus(window);
                    }
                }
            }
            _ => {
                self.error(
                    "The canvas operation returned an unexpected result, so nothing was changed.",
                    cx,
                );
                self.focus_handle.focus(window);
            }
        }
    }
}

/// Append a post-commit durability warning to an otherwise successful action
/// message so the UI never reports the committed change as a failed rollback.
fn append_durability_warning(message: String, warning: Option<&str>) -> String {
    match warning {
        Some(warning) => format!("{message} Durability warning: {warning}"),
        None => message,
    }
}

/// Confirmation shown after a reusable action is pinned to the active canvas.
fn pin_action_success_message(action_name: &str, canvas_name: &str, build: bool) -> String {
    if build {
        format!(
            "Pinned “{action_name}” as a Build action from canvas “{canvas_name}”. Build actions still require explicit authorization for every run."
        )
    } else {
        format!("Pinned “{action_name}” as an Ask action from canvas “{canvas_name}”.")
    }
}

/// A completed named duplicate together with any post-commit durability
/// warning from creating or renaming its metadata.
pub(super) struct NamedDuplicate {
    pub canvas: Canvas,
    pub durability_warning: Option<String>,
}

fn combine_warnings(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Duplicate a canvas into a caller-requested name. `CanvasBook::duplicate_canvas`
/// always generates a unique placeholder name; when the rail supplied a
/// different name, rename the copy to it. A failed rename rolls the fresh
/// duplicate back so no partial canvas/file is left behind.
#[cfg(test)]
pub(super) fn duplicate_named_canvas(
    book: &mut CanvasBook,
    source_id: Uuid,
    requested: &str,
) -> Result<Canvas, String> {
    let duplicate = duplicate_named_canvas_with_report(book, source_id, requested)?;
    if let Some(warning) = duplicate.durability_warning {
        return Err(warning);
    }
    Ok(duplicate.canvas)
}

/// Duplicate a canvas into a caller-requested name, preserving any committed
/// durability warning instead of treating the already-created duplicate as a
/// failed/retryable operation.
pub(super) fn duplicate_named_canvas_with_report(
    book: &mut CanvasBook,
    source_id: Uuid,
    requested: &str,
) -> Result<NamedDuplicate, String> {
    let report = book
        .duplicate_canvas_with_report(source_id)
        .map_err(|err| format!("Couldn't duplicate canvas: {err:#}. Nothing was changed."))?;
    let created = report.canvas;
    let mut warning = report.durability_warning;
    let requested = requested.trim();
    if !requested.is_empty() && requested != created.name {
        match book.rename_canvas_with_report(created.id, requested) {
            Ok(rename_report) => {
                warning = combine_warnings(warning, rename_report.durability_warning);
            }
            Err(err) => {
                let rename_error = format!("{err:#}");
                return match book.delete_canvas_with_report(created.id) {
                    Ok(delete_report) => {
                        let rollback_warning = delete_report
                            .durability_warning
                            .map(|warning| format!(" (rollback durability warning: {warning})"))
                            .unwrap_or_default();
                        Err(format!(
                            "Couldn't duplicate canvas as “{requested}”: {rename_error}. No new canvas was kept.{rollback_warning}"
                        ))
                    }
                    Err(rollback_error) => Err(format!(
                        "Couldn't duplicate canvas as “{requested}”: {rename_error}. The incomplete duplicate also couldn't be removed: {rollback_error:#}. Review the rail before continuing."
                    )),
                };
            }
        }
    }
    let canvas = book
        .canvases()
        .iter()
        .find(|canvas| canvas.id == created.id)
        .cloned()
        .unwrap_or(created);
    Ok(NamedDuplicate {
        canvas,
        durability_warning: warning,
    })
}

#[cfg(test)]
mod tests {
    use super::{duplicate_named_canvas, pin_action_success_message};
    use crate::store::Store;
    use aero::canvases::CanvasBook;
    use aero::graph::Graph;

    fn setup() -> (tempfile::TempDir, tempfile::TempDir, Store, CanvasBook) {
        let data = tempfile::tempdir().expect("temp data");
        let workspace = tempfile::tempdir().expect("temp workspace");
        std::fs::create_dir_all(workspace.path().join("project")).expect("workspace dir");
        let store = Store::open_at(data.path().join("aero")).expect("open store");
        let book = CanvasBook::open(&store, workspace.path()).expect("open book");
        (data, workspace, store, book)
    }

    #[test]
    fn duplicate_signal_name_renames_duplicate_and_collision_rolls_back_cleanly() {
        let (_data, _workspace, _store, mut book) = setup();
        let source = book.active_id();
        // Materialize the legacy canvas source (fresh workspace has no graph.json).
        crate::graph::Graph::new()
            .save_to_path(book.canvas_path(source).expect("legacy path"))
            .expect("materialize source");
        let copied =
            duplicate_named_canvas(&mut book, source, "Landing page").expect("named duplicate");
        assert_eq!(copied.name, "Landing page");
        assert!(
            book.canvases()
                .iter()
                .any(|canvas| canvas.name == "Landing page")
        );
        let copy_path = book.canvas_path(copied.id).expect("copy path");
        assert!(copy_path.exists());

        let before: Vec<_> = book.canvases().to_vec();
        let error = duplicate_named_canvas(&mut book, source, "Landing page")
            .expect_err("duplicate name must fail");
        assert!(error.contains("already exists"));
        assert!(error.contains("No new canvas was kept"));
        assert_eq!(book.canvases(), before.as_slice());
        assert_eq!(book.active_id(), source);
        // No orphan duplicate file remains in the immutable canvas folder:
        // only the kept "Landing page" copy is left (the legacy canvas keeps
        // its graph.json in the parent workspace directory).
        let files: Vec<_> = std::fs::read_dir(copy_path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.extension().and_then(|v| v.to_str()) == Some("json"))
            .collect();
        assert_eq!(files.len(), 1, "files: {files:?}");
        assert!(copy_path.exists());
    }

    fn setup_workspace_root() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Store,
        std::path::PathBuf,
    ) {
        let data = tempfile::tempdir().expect("temp data");
        let workspace = tempfile::tempdir().expect("temp workspace");
        let store = Store::open_at(data.path().join("aero")).expect("open store");
        let workspace_path = workspace.path().to_path_buf();
        (data, workspace, store, workspace_path)
    }

    #[test]
    fn workspace_bundle_fresh_workspace_keeps_starter_and_missing_legacy_graph() {
        let (_data, _workspace, store, workspace) = setup_workspace_root();
        let bundle = super::super::chat::load_workspace_bundle(&store, &workspace)
            .expect("fresh workspace bundle");
        assert!(!bundle.graph_loaded);
        assert_eq!(bundle.graph, crate::graph::Graph::starter());
        assert_eq!(bundle.book.canvases().len(), 1);
        assert_eq!(bundle.book.active().name, "Canvas 1");
        let metadata = store
            .graph_path(&workspace)
            .expect("legacy path")
            .parent()
            .expect("workspace dir")
            .join("canvases.json");
        assert!(metadata.exists(), "canvas metadata initialized");
        assert!(
            !store.graph_path(&workspace).unwrap().exists(),
            "fresh starter graph.json remains absent until materialized"
        );
    }

    #[test]
    fn workspace_bundle_loads_persisted_active_canvas_selection() {
        let (_data, _workspace, store, workspace) = setup_workspace_root();
        let mut book = CanvasBook::open(&store, &workspace).expect("open book");
        let legacy_id = book.active_id();
        let legacy_path = book.canvas_path(legacy_id).unwrap();
        crate::graph::Graph::new()
            .save_to_path(&legacy_path)
            .expect("save legacy graph");
        let second = book.create_canvas("Second canvas").expect("create canvas");
        let second_path = book.canvas_path(second.id).unwrap();
        crate::graph::Graph::starter()
            .save_to_path(&second_path)
            .expect("save second graph");
        book.select_canvas(second.id)
            .expect("persist active canvas");
        drop(book);

        let bundle = super::super::chat::load_workspace_bundle(&store, &workspace)
            .expect("workspace bundle");
        assert_eq!(bundle.book.active_id(), second.id);
        assert_eq!(bundle.book.active().name, "Second canvas");
        assert!(bundle.graph_loaded);
        assert_eq!(bundle.graph, crate::graph::Graph::starter());
    }

    #[test]
    fn workspace_bundle_corrupt_active_graph_fails_without_changing_metadata() {
        let (_data, _workspace, store, workspace) = setup_workspace_root();
        let mut book = CanvasBook::open(&store, &workspace).expect("open book");
        let legacy_id = book.active_id();
        crate::graph::Graph::new()
            .save_to_path(book.canvas_path(legacy_id).unwrap())
            .expect("save legacy graph");
        let second = book.create_canvas("Broken canvas").expect("create canvas");
        let second_path = book.canvas_path(second.id).unwrap();
        std::fs::write(&second_path, "{ definitely not valid graph json").expect("corrupt graph");
        book.select_canvas(second.id)
            .expect("persist active canvas");
        let metadata_path = store
            .graph_path(&workspace)
            .unwrap()
            .parent()
            .unwrap()
            .join("canvases.json");
        let before_metadata = std::fs::read(&metadata_path).expect("metadata bytes");
        let before_graph = std::fs::read(&second_path).expect("graph bytes");
        drop(book);

        let error = super::super::chat::load_workspace_bundle(&store, &workspace)
            .err()
            .expect("corrupt active graph must fail the load");
        assert!(error.contains("Broken canvas"), "error: {error}");
        assert_eq!(
            std::fs::read(&metadata_path).expect("metadata bytes"),
            before_metadata
        );
        assert_eq!(
            std::fs::read(&second_path).expect("graph bytes"),
            before_graph
        );
    }

    #[test]
    fn workspace_bundle_fresh_workspace_is_eligible_for_draft_carry() {
        let (_data, _workspace, store, workspace) = setup_workspace_root();
        let bundle = super::super::chat::load_workspace_bundle(&store, &workspace)
            .expect("fresh workspace bundle");
        assert!(!bundle.graph_loaded);
        assert!(bundle.draft_carry_eligible);
        assert_eq!(bundle.book.canvases().len(), 1);
        assert!(bundle.book.actions().is_empty());
    }

    #[test]
    fn workspace_bundle_multi_canvas_missing_legacy_graph_is_not_eligible_for_draft_carry() {
        let (_data, _workspace, store, workspace) = setup_workspace_root();
        let mut book = CanvasBook::open(&store, &workspace).expect("open book");
        let legacy_id = book.active_id();
        book.create_canvas("Second canvas").expect("create second");
        assert_eq!(book.active_id(), legacy_id);
        assert!(
            !book.canvas_path(legacy_id).unwrap().exists(),
            "fresh legacy graph stays absent"
        );

        let bundle = super::super::chat::load_workspace_bundle(&store, &workspace)
            .expect("multi-canvas bundle");
        assert!(!bundle.graph_loaded);
        assert_eq!(bundle.book.canvases().len(), 2);
        assert!(
            !bundle.draft_carry_eligible,
            "a multi-canvas workspace must not adopt a pre-workspace local draft"
        );
    }

    #[test]
    fn workspace_bundle_used_single_canvas_without_graph_is_not_eligible_for_draft_carry() {
        let (_data, _workspace, store, workspace) = setup_workspace_root();
        let mut book = CanvasBook::open(&store, &workspace).expect("open book");
        let legacy_id = book.active_id();
        let legacy_path = book.canvas_path(legacy_id).unwrap();
        Graph::new()
            .save_to_path(&legacy_path)
            .expect("materialize legacy graph");
        book.pin_action_with_access(legacy_id, None, "Release notes", false)
            .expect("pin action");
        std::fs::remove_file(&legacy_path).expect("remove legacy graph");
        drop(book);

        let bundle = super::super::chat::load_workspace_bundle(&store, &workspace)
            .expect("workspace bundle");
        assert!(!bundle.graph_loaded);
        assert_eq!(bundle.book.canvases().len(), 1);
        assert!(!bundle.book.actions().is_empty());
        assert!(!bundle.draft_carry_eligible);

        let (_data, _workspace, store, workspace) = setup_workspace_root();
        store
            .save_memory(&workspace, "Notes for this workspace.")
            .expect("save memory");
        let bundle = super::super::chat::load_workspace_bundle(&store, &workspace)
            .expect("workspace with memory bundle");
        assert!(!bundle.graph_loaded);
        assert!(!bundle.draft_carry_eligible);

        let (_data, _workspace, store, workspace) = setup_workspace_root();
        store
            .create_conversation(&workspace, "Earlier chat")
            .expect("create conversation");
        let bundle = super::super::chat::load_workspace_bundle(&store, &workspace)
            .expect("workspace with chat bundle");
        assert!(!bundle.graph_loaded);
        assert!(!bundle.draft_carry_eligible);
    }

    #[test]
    fn workspace_bundle_saved_legacy_graph_is_not_eligible_for_draft_carry() {
        let (_data, _workspace, store, workspace) = setup_workspace_root();
        let book = CanvasBook::open(&store, &workspace).expect("open book");
        let legacy_id = book.active_id();
        Graph::new()
            .save_to_path(book.canvas_path(legacy_id).unwrap())
            .expect("save legacy graph");
        drop(book);

        let bundle = super::super::chat::load_workspace_bundle(&store, &workspace)
            .expect("workspace bundle");
        assert!(bundle.graph_loaded);
        assert!(!bundle.draft_carry_eligible);
    }

    #[test]
    fn pin_toast_uses_correct_article_for_ask_and_build() {
        let ask = pin_action_success_message("Release notes", "Canvas 1", false);
        assert_eq!(
            ask,
            "Pinned “Release notes” as an Ask action from canvas “Canvas 1”."
        );
        assert!(!ask.contains("as a Ask"));

        let build = pin_action_success_message("Release notes", "Canvas 1", true);
        assert_eq!(
            build,
            "Pinned “Release notes” as a Build action from canvas “Canvas 1”. Build actions still require explicit authorization for every run."
        );
    }

    #[test]
    fn duplicate_generated_name_is_kept_when_request_matches_or_is_blank() {
        let (_data, _workspace, _store, mut book) = setup();
        let source = book.active_id();
        crate::graph::Graph::new()
            .save_to_path(book.canvas_path(source).expect("legacy path"))
            .expect("materialize source");
        let generated = book
            .canvases()
            .iter()
            .find(|canvas| canvas.id == source)
            .unwrap()
            .name
            .clone();
        let copy = duplicate_named_canvas(&mut book, source, "   ").expect("blank keeps generated");
        assert!(copy.name.contains("copy"));
        assert_ne!(copy.name, generated);
        let copy2 = duplicate_named_canvas(&mut book, source, &copy.name)
            .expect_err("existing duplicate name must roll back");
        assert!(copy2.contains("already exists"));
        assert_eq!(book.canvases().len(), 2);
    }
}
