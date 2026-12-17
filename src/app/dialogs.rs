//! Modal dialogs: build authorization, workspace memory editor, destructive
//! confirmations and blocking messages.

use aero::design as d;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::scroll::{Scrollbar, ScrollbarShow};

use crate::icons::{UiIcon, icon};
use crate::skin::{self, Tone};

use super::AeroApp;
use super::chrome::{
    self, AeroFont as _, button, col, dot, flat_input, hairline, modal_footer, modal_frame,
    modal_header, modal_note, with_focus,
};
use super::state::*;

// ---------------------------------------------------------------------------
// Shared dialog pieces
// ---------------------------------------------------------------------------

/// Label/value fact row (sentence-case label, wrapping value).
fn fact_row(label: &'static str, value: AnyElement) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(12.))
        .py(px(3.))
        .child(
            div()
                .flex_none()
                .w(px(124.))
                .text_size(px(11.))
                .line_height(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(col(d::TERTIARY))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(12.5))
                .line_height(px(17.))
                .text_color(col(d::TEXT))
                .child(value),
        )
}

fn ui_value(text: impl Into<SharedString>) -> AnyElement {
    div()
        .text_size(px(12.5))
        .line_height(px(17.))
        .text_color(col(d::TEXT))
        .child(text.into())
        .into_any_element()
}

fn mono_value(text: impl Into<SharedString>, cx: &App) -> AnyElement {
    div()
        .mono(cx)
        .text_size(px(11.5))
        .line_height(px(16.))
        .text_color(col(d::SECONDARY))
        .child(text.into())
        .into_any_element()
}

/// Sentence-case section heading used inside dialog bodies.
fn section_heading(title: &'static str, cx: &App) -> Div {
    div()
        .ui_font(cx)
        .text_size(px(12.))
        .line_height(px(17.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(col(d::SECONDARY))
        .child(title)
}

/// Amber capability/caution band: soft fill, 3px amber left rule, warning
/// icon, mono overline and readable body copy.
fn warning_band(overline: &'static str, note: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .rounded(px(8.))
        .border_l_3()
        .border_color(col(d::WARNING))
        .bg(col(d::WARNING_SOFT))
        .pl(px(12.))
        .pr(px(12.))
        .py(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(icon(UiIcon::Warning, 16., col(d::WARNING)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .mono(cx)
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(col(d::WARNING))
                        .child(overline),
                ),
        )
        .child(
            div()
                .ui_font(cx)
                .text_size(px(12.))
                .line_height(px(17.))
                .text_color(col(d::TEXT))
                .child(note.into()),
        )
}

fn error_row(text: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(8.))
        .child(icon(UiIcon::Warning, 14., col(d::DANGER)))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(col(d::DANGER))
                .child(text.into()),
        )
}

impl AeroApp {
    pub(super) fn render_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let modal = self.modal.as_ref()?;
        let viewport = window.viewport_size();
        let max_w = (viewport.width - px(24.)).max(px(320.));
        let max_h = (viewport.height - px(48.)).max(px(240.));
        let element = match modal {
            Modal::Build(dialog) => self.render_build_dialog(dialog, max_w, max_h, cx),
            Modal::Memory(dialog) => self.render_memory_dialog(dialog, max_w, max_h, cx),
            Modal::Confirm(confirm) => self.render_confirm_dialog(confirm, max_w, max_h, cx),
            Modal::Message(message) => self.render_message_dialog(message, max_w, max_h, cx),
        };
        Some(element)
    }

    /// Ordered keyboard focus scope for the active app modal. Textarea focus
    /// handles come from their real gpui-component InputState; all buttons use
    /// the finite app-owned handles. Only one modal is rendered at a time.
    pub(super) fn modal_focus_handles(&self, cx: &App) -> Vec<FocusHandle> {
        let Some(modal) = self.modal.as_ref() else {
            return Vec::new();
        };
        match modal {
            Modal::Build(dialog) => vec![
                self.focus_modal_close.clone(),
                dialog.instructions.focus_handle(cx),
                self.focus_modal_aux.clone(),
                self.focus_modal_cancel.clone(),
                self.focus_modal_primary.clone(),
            ],
            Modal::Memory(dialog) => {
                let mut handles = vec![self.focus_modal_close.clone()];
                if dialog.recovered_draft {
                    handles.push(self.focus_modal_aux.clone());
                }
                handles.push(dialog.input.focus_handle(cx));
                handles.push(self.focus_modal_cancel.clone());
                handles.push(self.focus_modal_primary.clone());
                handles
            }
            Modal::Confirm(_) => vec![
                self.focus_modal_close.clone(),
                self.focus_modal_cancel.clone(),
                self.focus_modal_primary.clone(),
            ],
            Modal::Message(_) => vec![
                self.focus_modal_close.clone(),
                self.focus_modal_primary.clone(),
            ],
        }
    }

    /// Safe default focus when a modal opens or focus would otherwise escape.
    /// Authorize/confirm/Replace/destructive controls are never the default.
    pub(super) fn modal_initial_focus(&self, cx: &App) -> Option<FocusHandle> {
        match self.modal.as_ref()? {
            Modal::Build(_) | Modal::Confirm(_) => Some(self.focus_modal_cancel.clone()),
            Modal::Memory(dialog) => Some(dialog.input.focus_handle(cx)),
            Modal::Message(_) => Some(self.focus_modal_primary.clone()),
        }
    }

    pub(super) fn dismiss_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preserve_recovered_memory_draft(cx);
        let build_ready = self.workspace.is_some()
            && !self.is_running()
            && !self.model.id.trim().is_empty()
            && !self.build_preview_pending
            && !self.is_action_busy();
        let return_handle = match self.modal.as_ref() {
            Some(Modal::Build(_)) if build_ready => Some(self.focus_doc_build.clone()),
            Some(Modal::Confirm(ConfirmDialog {
                kind: ConfirmKind::NewGraph { .. },
            })) => Some(self.focus_doc_new.clone()),
            Some(Modal::Confirm(ConfirmDialog {
                kind: ConfirmKind::OpenGraph { .. },
            })) => Some(self.focus_doc_open.clone()),
            _ => None,
        };
        self.modal = None;
        self.modal_sub = None;
        if matches!(self.view, MainView::Tab(Tab::Graph)) {
            let handle = return_handle.unwrap_or_else(|| self.focus_graph_tab.clone());
            handle.focus(window);
        } else {
            self.focus_active_panel_in(window, cx);
        }
        cx.notify();
    }

    // -- Build authorization ------------------------------------------------

    fn render_build_dialog(
        &self,
        dialog: &BuildDialog,
        max_w: Pixels,
        max_h: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let workspace_path = dialog.workspace.display().to_string();

        // The dialog stores the exact final prompt and character count computed
        // when instructions change; rendering clones only a cheap SharedString.
        let preview_prompt = dialog.preview.prompt.clone();
        let prompt_chars = dialog.preview.prompt_chars;
        let inclusion_note = dialog.preview.inclusion_note.clone();

        let scope_text = if dialog.image_infos.is_empty() {
            format!("{} · no image attachments to send", dialog.summary)
        } else {
            let has_drawing = dialog
                .image_infos
                .iter()
                .any(|info| info.source.is_drawing());
            let noun = if dialog.image_infos.len() == 1 {
                "attachment"
            } else {
                "attachments"
            };
            format!(
                "{} · {} image {} kept byte-for-byte in compiled order{}",
                dialog.summary,
                dialog.image_infos.len(),
                noun,
                if has_drawing {
                    " (including canvas drawing)"
                } else {
                    ""
                }
            )
        };

        let mut facts = div()
            .flex()
            .flex_col()
            .child(fact_row(
                "Trusted workspace",
                mono_value(workspace_path, cx),
            ))
            .child(hairline())
            .child(fact_row(
                "Model",
                ui_value(format!(
                    "{} · {} · Build · requests workspace edits",
                    dialog.source_label, dialog.model_label
                )),
            ))
            .child(hairline())
            .child(fact_row("Scope", ui_value(scope_text)));

        if !dialog.image_infos.is_empty() {
            let has_drawing = dialog
                .image_infos
                .iter()
                .any(|info| info.source.is_drawing());
            let mut image_rows: Vec<AnyElement> = Vec::new();
            for info in &dialog.image_infos {
                let mut row = div().flex().items_center().gap(px(10.)).h(px(34.));
                if let Some(thumbnail) = info.thumbnail.as_ref() {
                    row = row.child(
                        div()
                            .flex_none()
                            .w(px(48.))
                            .h(px(32.))
                            .rounded(px(4.))
                            .overflow_hidden()
                            .border_1()
                            .border_color(col(d::LINE_SUBTLE))
                            .bg(col(d::SUNKEN))
                            .child(
                                img(thumbnail.clone())
                                    .size_full()
                                    .object_fit(ObjectFit::Cover),
                            ),
                    );
                }
                let source = info.source.label();
                image_rows.push(
                    row.child(
                        div()
                            .flex_none()
                            .w(px(96.))
                            .whitespace_nowrap()
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(col(d::ACCENT))
                            .child(info.reference.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(170.))
                            .truncate()
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(col(d::TEXT))
                            .child(info.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(col(if info.source.is_drawing() {
                                d::ACCENT
                            } else {
                                d::TERTIARY
                            }))
                            .child(format!(
                                "{} · {} {}×{} · {}",
                                source,
                                info.media,
                                info.width,
                                info.height,
                                super::graph_tab::format_bytes(info.bytes)
                            )),
                    )
                    .into_any_element(),
                );
            }
            let caption = if has_drawing {
                format!(
                    "IMAGES & CANVAS DRAWING ATTACHED — ALL {} PRESERVED",
                    dialog.image_infos.len()
                )
            } else {
                format!(
                    "IMAGES ATTACHED — ALL {} PRESERVED",
                    dialog.image_infos.len()
                )
            };
            facts = facts.child(hairline()).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .pt(px(4.))
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(col(d::TERTIARY))
                            .child(caption),
                    )
                    .children(image_rows),
            );
        }

        let tools_panel = warning_band(
            "TOOL CAPABILITY · BUILD · REQUESTS WORKSPACE WRITES",
            dialog.tools_note.clone(),
            cx,
        );

        let instructions_focus = dialog.instructions.focus_handle(cx);
        let instructions_section = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(section_heading("Additional instructions", cx))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(col(d::TERTIARY))
                            .child("Optional"),
                    ),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(col(d::TERTIARY))
                    .child("Appended after the compiled brief; included in the preview and sent with this build only."),
            )
            .child(
                div()
                    .id("build-instructions-frame")
                    .h(px(54.))
                    .flex()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(col(d::LINE))
                    .bg(col(d::SUNKEN))
                    .px(px(10.))
                    .py(px(6.))
                    .track_focus(&instructions_focus)
                    .focus(|style| {
                        style
                            .border_color(col(d::FOCUS))
                            .shadow(skin::focus_ring())
                    })
                    .child(flat_input(&dialog.instructions).h(px(40.))),
            );

        let preview_well = div()
            .id("build-prompt-scroll")
            .max_h(px(260.))
            .overflow_y_scroll()
            .rounded(px(8.))
            .border_1()
            .border_color(col(d::LINE_SUBTLE))
            .bg(col(d::SUNKEN))
            .p(px(10.))
            .mono(cx)
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(col(d::TEXT))
            .child(preview_prompt.clone());

        let preview_block = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(section_heading("Prompt preview", cx))
                    .child(
                        div()
                            .flex_none()
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(col(d::TERTIARY))
                            .child(format!("{prompt_chars} characters")),
                    )
                    .child(div().flex_1())
                    .child(with_focus(
                        button(
                            "build-copy-prompt",
                            "Copy prompt",
                            Some((UiIcon::Copy, false)),
                            Tone::Secondary,
                            true,
                            28.,
                        )
                        .on_click(cx.listener({
                            let preview_prompt = preview_prompt.clone();
                            move |this, _: &ClickEvent, _w, cx| {
                                this.copy_text(preview_prompt.to_string(), cx);
                            }
                        })),
                        &self.focus_modal_aux,
                    )),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(col(d::TERTIARY))
                    .child(inclusion_note),
            )
            .child(preview_well);

        let scroll_area =
            div()
                .id("build-dialog-scroll")
                .relative()
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .track_scroll(&dialog.scroll)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .pl(px(12.))
                        // Keep the 16px overlay scrollbar clear of the right edge.
                        .pr(px(20.))
                        .py(px(8.))
                        .child(facts)
                        .child(tools_panel)
                        .child(instructions_section)
                        .child(preview_block),
                )
                .child(div().absolute().inset_0().child(
                    Scrollbar::vertical(&dialog.scroll).scrollbar_show(ScrollbarShow::Always),
                ));

        let close = with_focus(
            skin::icon_button("modal-close", UiIcon::Close, Tone::Quiet, true).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss_modal(window, cx)),
            ),
            &self.focus_modal_close,
        );

        let footer = modal_footer()
            .child(modal_note("Nothing is sent until you authorize. A new dedicated chat keeps this build isolated from other chats."))
            .child(with_focus(
                button("build-cancel", "Cancel", None, Tone::Secondary, true, 32.).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.dismiss_modal(window, cx)
                    }),
                ),
                &self.focus_modal_cancel,
            ))
            .child(with_focus(
                button(
                    "build-authorize",
                    "Authorize & build",
                    Some((UiIcon::ArrowRight, true)),
                    Tone::Primary,
                    true,
                    34.,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.authorize_build(window, cx)
                })),
                &self.focus_modal_primary,
            ));

        chrome::dialog_overlay("modal-build")
            .child(
                modal_frame(720., max_w, max_h)
                    .child(modal_header(
                        d::WARNING,
                        "Authorize graph build",
                        Some("NOT SENT YET"),
                        Some(close),
                        cx,
                    ))
                    .child(scroll_area)
                    .child(footer),
            )
            .into_any_element()
    }

    // -- Workspace memory ---------------------------------------------------

    fn render_memory_dialog(
        &self,
        dialog: &MemoryDialog,
        max_w: Pixels,
        max_h: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let close = with_focus(
            skin::icon_button("modal-close", UiIcon::Close, Tone::Quiet, true).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss_modal(window, cx)),
            ),
            &self.focus_modal_close,
        );

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(16.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_none()
                            .ui_font(cx)
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(col(d::TEXT))
                            .child(dialog.workspace_name.clone()),
                    )
                    .child(dot(0x3D4658, 3.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(col(d::TERTIARY))
                            .child(dialog.workspace.display().to_string()),
                    ),
            )
            .child(
                div()
                    .ui_font(cx)
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(col(d::SECONDARY))
                    .child("Memory is added to every chat and graph build in this workspace only. It never edits your workspace files and is not shared with other workspaces."),
            );

        if dialog.recovered_draft {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .rounded(px(8.))
                    .border_l_3()
                    .border_color(col(d::WARNING))
                    .bg(col(d::WARNING_SOFT))
                    .pl(px(12.))
                    .pr(px(12.))
                    .py(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(8.))
                            .child(icon(UiIcon::Warning, 16., col(d::WARNING)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .ui_font(cx)
                                            .text_size(px(12.))
                                            .line_height(px(17.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(col(d::WARNING))
                                            .child("Recovered draft"),
                                    )
                                    .child(
                                        div()
                                            .ui_font(cx)
                                            .text_size(px(12.))
                                            .line_height(px(18.))
                                            .text_color(col(d::SECONDARY))
                                            .child("Your unsaved edits were recovered after a save failed. Save memory to keep them, or discard the draft to reset to the last saved version."),
                                    ),
                            ),
                    )
                    .child(
                        div().flex().justify_end().child(with_focus(
                            button(
                                "memory-discard-draft",
                                "Discard draft",
                                None,
                                Tone::DangerOutline,
                                true,
                                28.,
                            )
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.discard_memory_draft(window, cx)
                            })),
                            &self.focus_modal_aux,
                        )),
                    ),
            );
        }

        let has_error = dialog.error.is_some();
        let textarea_border = if has_error {
            col(d::DANGER)
        } else {
            col(d::LINE)
        };
        let memory_focus = dialog.input.focus_handle(cx);
        body = body.child(
            div()
                .id("memory-input-frame")
                .h(px(286.))
                .flex()
                .flex_col()
                .rounded(px(8.))
                .border_1()
                .border_color(textarea_border)
                .bg(col(d::SUNKEN))
                .px(px(10.))
                .py(px(8.))
                .track_focus(&memory_focus)
                .focus(move |style| {
                    // Keep the rose error border legible while focused and
                    // add the same crisp 2px outer ring as other controls.
                    style
                        .border_color(if has_error {
                            col(d::DANGER)
                        } else {
                            col(d::FOCUS)
                        })
                        .shadow(skin::focus_ring())
                })
                .child(flat_input(&dialog.input).h(px(268.))),
        );

        if let Some(error) = dialog.error.as_ref() {
            body = body.child(error_row(error.clone()));
        }

        let scroll_area = div()
            .id("memory-dialog-scroll")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .child(body);

        let footer = modal_footer()
            .child(modal_note(
                "Stored privately by aero — not written into the workspace",
            ))
            .child(with_focus(
                button("memory-cancel", "Cancel", None, Tone::Secondary, true, 32.).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss_modal(window, cx)),
                ),
                &self.focus_modal_cancel,
            ))
            .child(with_focus(
                button("memory-save", "Save memory", None, Tone::Primary, true, 32.).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.save_memory_dialog(window, cx)
                    }),
                ),
                &self.focus_modal_primary,
            ));

        chrome::dialog_overlay("modal-memory")
            .child(
                modal_frame(600., max_w, max_h)
                    .child(modal_header(
                        d::ACCENT,
                        "Workspace memory",
                        None,
                        Some(close),
                        cx,
                    ))
                    .child(scroll_area)
                    .child(footer),
            )
            .into_any_element()
    }

    // -- Confirmation dialogs ----------------------------------------------

    fn render_confirm_dialog(
        &self,
        confirm: &ConfirmDialog,
        max_w: Pixels,
        max_h: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let ConfirmKind::BuildSend { .. } = &confirm.kind {
            return self.render_build_send_confirm(confirm, max_w, max_h, cx);
        }

        let (title, accent, headline, details, confirm_label): (
            &'static str,
            u32,
            String,
            Vec<String>,
            &'static str,
        ) = match &confirm.kind {
            ConfirmKind::DeleteChat { name, count, .. } => (
                "Delete this chat?",
                d::DANGER,
                format!("Delete “{name}” permanently?"),
                vec![
                    format!("Chat: {name}"),
                    format!(
                        "Transcript: {count} entr{}",
                        if *count == 1 { "y" } else { "ies" }
                    ),
                    "This cannot be undone. Other chats, workspace memory and the graph are not affected.".to_string(),
                ],
                "Delete chat",
            ),
            ConfirmKind::NewGraph { current_title } => (
                "Start a new graph?",
                d::WARNING,
                format!("Replace “{current_title}” with a new empty graph?"),
                vec![
                    format!("Current graph: {current_title}"),
                    "Replacement: a new empty graph".to_string(),
                    "The workspace autosave will be overwritten. Use “Save As” first if you want to keep the current graph.".to_string(),
                ],
                "New graph",
            ),
            ConfirmKind::OpenGraph {
                name, current_title, ..
            } => (
                "Replace the workspace graph?",
                d::WARNING,
                format!("Open “{name}” and replace “{current_title}”?"),
                vec![
                    format!("File to open: {name}"),
                    format!("Current graph: {current_title}"),
                    "The opened graph will be autosaved into this workspace. Use “Save As” first to keep a copy of the current graph.".to_string(),
                ],
                "Open & replace",
            ),
            ConfirmKind::BuildSend { .. } => unreachable!("handled above"),
        };
        let destructive = matches!(confirm.kind, ConfirmKind::DeleteChat { .. });

        let mut detail_col = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .rounded(px(8.))
            .border_1()
            .border_color(col(d::LINE_SUBTLE))
            .bg(col(d::SUNKEN))
            .px(px(12.))
            .py(px(10.));
        for line in details {
            detail_col = detail_col.child(
                div()
                    .mono(cx)
                    .text_size(px(11.5))
                    .line_height(px(18.))
                    .text_color(col(d::SECONDARY))
                    .child(line),
            );
        }

        let headline_row = div()
            .flex()
            .items_start()
            .gap(px(8.))
            .when(!destructive, |this| {
                this.child(
                    div()
                        .mt(px(2.))
                        .child(icon(UiIcon::Warning, 16., col(d::WARNING))),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .ui_font(cx)
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_height(px(20.))
                    .text_color(col(d::TEXT))
                    .child(headline),
            );

        let scroll_area = div()
            .id("confirm-dialog-scroll")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(16.))
                    .child(headline_row)
                    .child(detail_col),
            );

        let close = with_focus(
            skin::icon_button("modal-close", UiIcon::Close, Tone::Quiet, true).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss_modal(window, cx)),
            ),
            &self.focus_modal_close,
        );

        let confirm_button = with_focus(
            button(
                "confirm-primary",
                confirm_label,
                None,
                if destructive {
                    Tone::Destructive
                } else {
                    Tone::Primary
                },
                true,
                32.,
            )
            .on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.confirm_modal(window, cx)),
            ),
            &self.focus_modal_primary,
        );

        chrome::dialog_overlay("modal-confirm")
            .child(
                modal_frame(480., max_w, max_h)
                    .child(modal_header(accent, title, None, Some(close), cx))
                    .child(scroll_area)
                    .child(
                        modal_footer()
                            .child(with_focus(
                                button(
                                    "confirm-cancel",
                                    "Cancel",
                                    None,
                                    Tone::Secondary,
                                    true,
                                    32.,
                                )
                                .on_click(cx.listener(
                                    |this, _: &ClickEvent, window, cx| {
                                        this.dismiss_modal(window, cx)
                                    },
                                )),
                                &self.focus_modal_cancel,
                            ))
                            .child(confirm_button),
                    ),
            )
            .into_any_element()
    }

    /// Confirmation shown before any chat message is sent in workspace Build
    /// mode. Read-only Ask messages never reach this dialog.
    fn render_build_send_confirm(
        &self,
        confirm: &ConfirmDialog,
        max_w: Pixels,
        max_h: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ConfirmKind::BuildSend {
            workspace,
            workspace_name,
            prompt,
            model_label,
            source_label,
            tools_note,
            ..
        } = &confirm.kind
        else {
            unreachable!("render_build_send_confirm requires a BuildSend confirmation");
        };

        let workspace_value = div()
            .flex()
            .flex_col()
            .gap(px(1.))
            .child(
                div()
                    .text_size(px(12.5))
                    .line_height(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(col(d::TEXT))
                    .child(workspace_name.to_string()),
            )
            .child(
                div()
                    .mono(cx)
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .text_color(col(d::SECONDARY))
                    .child(workspace.display().to_string()),
            )
            .into_any_element();

        let facts = div()
            .flex()
            .flex_col()
            .child(fact_row("Workspace", workspace_value))
            .child(hairline())
            .child(fact_row(
                "Model",
                ui_value(format!(
                    "{source_label} · {model_label} · Build · requests workspace edits"
                )),
            ))
            .child(hairline())
            .child(fact_row(
                "Access",
                ui_value("May run commands and create, edit or delete files in this folder — not read-only."),
            ));

        let tools_panel = warning_band(
            "TOOL CAPABILITY · BUILD · NO PER-TOOL APPROVAL",
            tools_note.clone(),
            cx,
        );

        let message_panel = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(section_heading("Message to send", cx))
            .child(
                div()
                    .id("confirm-build-message-scroll")
                    .max_h(px(110.))
                    .overflow_y_scroll()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(col(d::LINE_SUBTLE))
                    .bg(col(d::SUNKEN))
                    .p(px(12.))
                    .ui_font(cx)
                    .text_size(px(12.5))
                    .line_height(px(19.))
                    .text_color(col(d::TEXT))
                    .child(prompt.to_string()),
            );

        let scroll_area = div()
            .id("confirm-build-send-scroll")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .p(px(16.))
                    .child(facts)
                    .child(tools_panel)
                    .child(message_panel),
            );

        let close = with_focus(
            skin::icon_button("modal-close", UiIcon::Close, Tone::Quiet, true).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss_modal(window, cx)),
            ),
            &self.focus_modal_close,
        );

        chrome::dialog_overlay("modal-confirm-build-send")
            .child(
                modal_frame(620., max_w, max_h)
                    .child(modal_header(
                        d::WARNING,
                        "Authorize workspace build",
                        Some("NOT SENT YET"),
                        Some(close),
                        cx,
                    ))
                    .child(scroll_area)
                    .child(
                        modal_footer()
                            .child(modal_note("Nothing is sent until you authorize. Cancel keeps your message in the composer."))
                            .child(with_focus(
                                button(
                                    "build-send-cancel",
                                    "Cancel",
                                    None,
                                    Tone::Secondary,
                                    true,
                                    32.,
                                )
                                .on_click(cx.listener(
                                    |this, _: &ClickEvent, window, cx| {
                                        this.dismiss_modal(window, cx)
                                    },
                                )),
                                &self.focus_modal_cancel,
                            ))
                            .child(with_focus(
                                button(
                                    "build-send-authorize",
                                    "Authorize & send",
                                    Some((UiIcon::ArrowRight, true)),
                                    Tone::Primary,
                                    true,
                                    34.,
                                )
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.confirm_modal(window, cx)
                                })),
                                &self.focus_modal_primary,
                            )),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn confirm_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.modal.take() else {
            return;
        };
        self.modal_sub = None;
        match modal {
            Modal::Confirm(ConfirmDialog {
                kind: ConfirmKind::DeleteChat { id, .. },
            }) => {
                self.perform_delete_chat(id, window, cx);
            }
            Modal::Confirm(ConfirmDialog {
                kind: ConfirmKind::NewGraph { .. },
            }) => {
                self.start_new_graph(window, cx);
            }
            Modal::Confirm(ConfirmDialog {
                kind: ConfirmKind::OpenGraph { path, graph, .. },
            }) => {
                self.apply_opened_graph(path, *graph, window, cx);
            }
            Modal::Confirm(ConfirmDialog {
                kind:
                    ConfirmKind::BuildSend {
                        workspace,
                        conversation,
                        prompt,
                        ..
                    },
            }) => {
                self.dispatch_prompt(
                    workspace,
                    conversation,
                    prompt,
                    ComposerMode::Build,
                    window,
                    cx,
                );
            }
            other => {
                // Not a confirmation; put it back untouched.
                self.modal = Some(other);
            }
        }
    }

    // -- Blocking messages --------------------------------------------------

    fn render_message_dialog(
        &self,
        message: &MessageDialog,
        max_w: Pixels,
        max_h: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lowered = message.title.to_ascii_lowercase();
        let accent = if lowered.contains("couldn't")
            || lowered.contains("isn't")
            || lowered.contains("unavailable")
        {
            d::DANGER
        } else {
            d::WARNING
        };
        let close = with_focus(
            skin::icon_button("modal-close", UiIcon::Close, Tone::Quiet, true).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss_modal(window, cx)),
            ),
            &self.focus_modal_close,
        );
        let scroll_area = div()
            .id("message-scroll")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .child(
                div().p(px(16.)).child(
                    div()
                        .ui_font(cx)
                        .text_size(px(12.5))
                        .line_height(px(19.))
                        .text_color(col(d::TEXT))
                        .child(message.message.clone()),
                ),
            );
        chrome::dialog_overlay("modal-message")
            .child(
                modal_frame(560., max_w, max_h)
                    .child(modal_header(
                        accent,
                        message.title.clone(),
                        None,
                        Some(close),
                        cx,
                    ))
                    .child(scroll_area)
                    .child(modal_footer().child(with_focus(
                        button("message-ok", "OK", None, Tone::Primary, true, 32.).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.dismiss_modal(window, cx)
                            }),
                        ),
                        &self.focus_modal_primary,
                    ))),
            )
            .into_any_element()
    }
}
