//! Modal dialogs: build authorization, workspace memory editor, destructive
//! confirmations and blocking messages.

use gpui::prelude::FluentBuilder as _;
use gpui::*;

use crate::skin::{self, AQUA, DEEP, EDGE, INK, LIME, MUTED, PAPER, Tone, VIOLET};

use super::AeroApp;
use super::chrome::{AMBER, DANGER};
use super::state::*;
use super::ui::{self, AeroStyled as _};

impl AeroApp {
    pub(super) fn render_modal(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let modal = self.modal.as_ref()?;
        let element = match modal {
            Modal::Build(dialog) => self.render_build_dialog(dialog, cx),
            Modal::Memory(dialog) => self.render_memory_dialog(dialog, cx),
            Modal::Confirm(confirm) => self.render_confirm_dialog(confirm, cx),
            Modal::Message(message) => self.render_message_dialog(message, cx),
        };
        Some(element)
    }

    pub(super) fn dismiss_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preserve_recovered_memory_draft(cx);
        self.modal = None;
        self.modal_sub = None;
        self.focus_active_panel_in(window, cx);
        cx.notify();
    }

    // -- Build authorization ------------------------------------------------

    fn render_build_dialog(&self, dialog: &BuildDialog, cx: &mut Context<Self>) -> AnyElement {
        let workspace_path = dialog.workspace.display().to_string();

        // The dialog stores the exact final prompt and character count computed
        // when instructions change; rendering clones only a cheap SharedString.
        let preview_prompt = dialog.preview.prompt.clone();
        let prompt_chars = dialog.preview.prompt_chars;
        let inclusion_note = dialog.preview.inclusion_note.clone();

        let mut facts = div()
            .flex()
            .flex_col()
            .gap(px(7.))
            .rounded(px(5.))
            .border_1()
            .border_color(ui::color_a(AQUA, 0.35))
            .bg(ui::color_a(AQUA, 0.06))
            .px(px(10.))
            .py(px(9.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("TRUSTED WORKSPACE", INK, AQUA, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .mono(cx)
                            .text_size(px(11.5))
                            .text_color(ui::color(PAPER))
                            .child(workspace_path),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("MODEL", INK, VIOLET, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .ui_font(cx)
                            .text_size(px(12.))
                            .text_color(ui::color(PAPER))
                            .child(format!(
                                "{} · {} · Build · requests workspace edits",
                                dialog.source_label, dialog.model_label
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("SCOPE", INK, LIME, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .ui_font(cx)
                            .text_size(px(12.))
                            .text_color(ui::color(PAPER))
                            .child(if dialog.image_infos.is_empty() {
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
                            }),
                    ),
            );

        if !dialog.image_infos.is_empty() {
            let has_drawing = dialog
                .image_infos
                .iter()
                .any(|info| info.source.is_drawing());
            let mut image_rows: Vec<AnyElement> = Vec::new();
            for info in &dialog.image_infos {
                let mut row = div().flex().items_center().gap(px(7.));
                if let Some(thumbnail) = info.thumbnail.as_ref() {
                    row = row.child(
                        div()
                            .flex_none()
                            .w(px(48.))
                            .h(px(34.))
                            .rounded(px(4.))
                            .overflow_hidden()
                            .border_1()
                            .border_color(ui::color_a(PAPER, 0.18))
                            .bg(ui::color(DEEP))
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
                            .w(px(72.))
                            .mono(cx)
                            .text_size(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui::color(AQUA))
                            .child(info.reference.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(170.))
                            .truncate()
                            .mono(cx)
                            .text_size(px(10.5))
                            .text_color(ui::color(PAPER))
                            .child(info.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .mono(cx)
                            .text_size(px(10.))
                            .text_color(if info.source.is_drawing() {
                                ui::color(AQUA)
                            } else {
                                ui::color(MUTED)
                            })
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
            facts = facts.child(ui::rule_dark()).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(ui::caps(
                        if has_drawing {
                            format!(
                                "IMAGES & CANVAS DRAWING ATTACHED — ALL {} PRESERVED",
                                dialog.image_infos.len()
                            )
                        } else {
                            format!(
                                "IMAGES ATTACHED — ALL {} PRESERVED",
                                dialog.image_infos.len()
                            )
                        },
                        MUTED,
                        cx,
                    ))
                    .children(image_rows),
            );
        }

        let tools_panel = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .rounded(px(5.))
            .border_1()
            .border_color(ui::color_a(AMBER, 0.55))
            .bg(ui::color_a(AMBER, 0.07))
            .px(px(10.))
            .py(px(9.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("TOOL CAPABILITY", INK, AMBER, cx))
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui::color(AMBER))
                            .child("BUILD · REQUESTS WORKSPACE WRITES"),
                    ),
            )
            .child(
                div()
                    .ui_font(cx)
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(ui::color(PAPER))
                    .child(dialog.tools_note.clone()),
            );

        let instructions_section = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::caps("ADDITIONAL INSTRUCTIONS (OPTIONAL)", MUTED, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .ui_font(cx)
                            .text_size(px(10.5))
                            .text_color(ui::color(MUTED))
                            .child("Appended after the compiled brief; included in the preview and sent with this build only."),
                    ),
            )
            .child(
                div()
                    .rounded(px(5.))
                    .border_1()
                    .border_color(ui::color_a(EDGE, 0.9))
                    .bg(ui::color(DEEP))
                    .px(px(9.))
                    .py(px(7.))
                    .child(ui::lcd_input(&dialog.instructions)),
            );

        let preview_well = skin::well().p(px(10.)).child(
            div()
                .mono(cx)
                .text_size(px(11.))
                .line_height(px(16.5))
                .text_color(ui::color(PAPER).opacity(0.92))
                .child(preview_prompt.clone()),
        );
        let preview_title = format!(
            "PROMPT PREVIEW — EXACTLY AS SENT ({} characters)",
            prompt_chars
        );
        let preview_block = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::caps(preview_title, MUTED, cx))
                    .child(div().flex_1())
                    .child(
                        ui::glyph_chip_button("build-copy-prompt", "COPY PROMPT", cx).on_click(
                            cx.listener({
                                let preview_prompt = preview_prompt.clone();
                                move |this, _: &ClickEvent, _w, cx| {
                                    this.copy_text(preview_prompt.to_string(), cx);
                                }
                            }),
                        ),
                    ),
            )
            .child(
                div()
                    .ui_font(cx)
                    .text_size(px(10.5))
                    .line_height(px(15.))
                    .text_color(ui::color(MUTED))
                    .child(inclusion_note),
            )
            .child(preview_well);

        let scroll_area = div()
            .id("build-dialog-scroll")
            .flex_1()
            .min_h(px(90.))
            .overflow_y_scroll()
            .track_scroll(&dialog.scroll)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .p(px(14.))
                    .child(facts)
                    .child(tools_panel)
                    .child(instructions_section)
                    .child(preview_block),
            );

        let footer = ui::dialog_footer()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .mono(cx)
                    .text_size(px(10.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(ui::color(INK).opacity(0.86))
                    .child("Nothing is sent until you authorize. A new dedicated chat keeps this build isolated from other chats."),
            )
            .child(
                skin::button("build-cancel", "Cancel", Tone::Silver).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss_modal(window, cx)),
                ),
            )
            .child(
                skin::button("build-authorize", "Authorize & build ▸", Tone::Lime).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.authorize_build(window, cx)),
                ),
            );

        ui::overlay("modal-build")
            .child(
                ui::card(px(760.))
                    .child(
                        ui::dialog_header("Authorize graph build", LIME, cx)
                            .child(div().flex_1())
                            .child(ui::ghost_chip("NOT SENT YET", MUTED, MUTED, cx)),
                    )
                    .child(ui::dark_body().flex_1().min_h(px(0.)).child(scroll_area))
                    .child(footer),
            )
            .into_any_element()
    }

    // -- Workspace memory ---------------------------------------------------

    fn render_memory_dialog(&self, dialog: &MemoryDialog, cx: &mut Context<Self>) -> AnyElement {
        let mut body = ui::dark_body()
            .p(px(14.))
            .gap(px(9.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("WORKSPACE", INK, AQUA, cx))
                    .child(
                        div()
                            .ui_font(cx)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ui::color(PAPER))
                            .child(dialog.workspace_name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .mono(cx)
                            .text_size(px(10.))
                            .text_color(ui::color(MUTED))
                            .child(dialog.workspace.display().to_string()),
                    ),
            )
            .child(
                div()
                    .ui_font(cx)
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(ui::color(MUTED))
                    .child("Memory is added to every chat and graph build in this workspace only. It never edits your workspace files and is not shared with other workspaces."),
            )
            .child(
                div()
                    .h(px(286.))
                    .flex()
                    .flex_col()
                    .rounded(px(5.))
                    .border_1()
                    .border_color(ui::color_a(AQUA, 0.55))
                    .bg(ui::color(DEEP))
                    .px(px(9.))
                    .py(px(8.))
                    .child(ui::lcd_input(&dialog.input).h(px(268.))),
            );

        if let Some(error) = dialog.error.as_ref() {
            body = body.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(7.))
                    .child(ui::dot(DANGER, px(7.), true))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .ui_font(cx)
                            .text_size(px(12.))
                            .text_color(ui::color(DANGER))
                            .child(error.clone()),
                    ),
            );
        }

        ui::overlay("modal-memory")
            .child(
                ui::card(px(640.))
                    .child(ui::dialog_header("Workspace memory", VIOLET, cx))
                    .child(body)
                    .child(
                        ui::dialog_footer()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .mono(cx)
                                    .text_size(px(10.))
                                    .text_color(ui::color(INK).opacity(0.86))
                                    .child(
                                        "Stored privately by aero — not written into the workspace",
                                    ),
                            )
                            .when(dialog.recovered_draft, |footer| {
                                footer.child(
                                    skin::button(
                                        "memory-discard-draft",
                                        "Discard draft",
                                        Tone::Danger,
                                    )
                                    .on_click(cx.listener(
                                        |this, _: &ClickEvent, window, cx| {
                                            this.discard_memory_draft(window, cx)
                                        },
                                    )),
                                )
                            })
                            .child(
                                skin::button("memory-cancel", "Cancel", Tone::Silver).on_click(
                                    cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.dismiss_modal(window, cx)
                                    }),
                                ),
                            )
                            .child(
                                skin::button("memory-save", "Save memory", Tone::Aqua).on_click(
                                    cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.save_memory_dialog(window, cx)
                                    }),
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }

    // -- Confirmation dialogs ----------------------------------------------

    fn render_confirm_dialog(&self, confirm: &ConfirmDialog, cx: &mut Context<Self>) -> AnyElement {
        if let ConfirmKind::BuildSend { .. } = &confirm.kind {
            return self.render_build_send_confirm(confirm, cx);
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
                DANGER,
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
                AMBER,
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
                AMBER,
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

        let mut detail_col = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .rounded(px(5.))
            .border_1()
            .border_color(ui::color_a(PAPER, 0.12))
            .bg(ui::color(DEEP))
            .px(px(11.))
            .py(px(9.));
        for line in details {
            detail_col = detail_col.child(
                div()
                    .mono(cx)
                    .text_size(px(10.5))
                    .line_height(px(16.))
                    .text_color(ui::color(PAPER).opacity(0.9))
                    .child(line),
            );
        }

        ui::overlay("modal-confirm")
            .child(
                ui::card(px(520.))
                    .child(ui::dialog_header(title, accent, cx))
                    .child(
                        ui::dark_body()
                            .p(px(14.))
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex()
                                    .items_start()
                                    .gap(px(9.))
                                    .child(div().mt(px(5.)).child(ui::dot(accent, px(8.), true)))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .ui_font(cx)
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .line_height(px(20.))
                                            .text_color(ui::color(PAPER))
                                            .child(headline),
                                    ),
                            )
                            .child(detail_col),
                    )
                    .child(
                        ui::dialog_footer()
                            .child(
                                skin::button("confirm-cancel", "Cancel", Tone::Silver).on_click(
                                    cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.dismiss_modal(window, cx)
                                    }),
                                ),
                            )
                            .child(
                                skin::button("confirm-primary", confirm_label, Tone::Danger)
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.confirm_modal(window, cx)
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// Confirmation shown before any chat message is sent in workspace Build
    /// mode. Read-only Ask messages never reach this dialog.
    fn render_build_send_confirm(
        &self,
        confirm: &ConfirmDialog,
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
        let facts = div()
            .flex()
            .flex_col()
            .gap(px(7.))
            .rounded(px(5.))
            .border_1()
            .border_color(ui::color_a(AQUA, 0.35))
            .bg(ui::color_a(AQUA, 0.06))
            .px(px(10.))
            .py(px(9.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("WORKSPACE", INK, AQUA, cx))
                    .child(
                        div()
                            .flex_none()
                            .ui_font(cx)
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ui::color(PAPER))
                            .child(workspace_name.to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .mono(cx)
                            .text_size(px(11.))
                            .text_color(ui::color(PAPER).opacity(0.92))
                            .child(workspace.display().to_string()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("MODEL", INK, VIOLET, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .ui_font(cx)
                            .text_size(px(12.))
                            .text_color(ui::color(PAPER))
                            .child(format!(
                                "{source_label} · {model_label} · Build · requests workspace edits"
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("ACCESS", INK, LIME, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .ui_font(cx)
                            .text_size(px(12.))
                            .text_color(ui::color(PAPER))
                            .child("May run commands and create, edit or delete files in this folder — not read-only."),
                    ),
            );

        let tools_panel = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .rounded(px(5.))
            .border_1()
            .border_color(ui::color_a(AMBER, 0.55))
            .bg(ui::color_a(AMBER, 0.07))
            .px(px(10.))
            .py(px(9.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("TOOL CAPABILITY", INK, AMBER, cx))
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui::color(AMBER))
                            .child("NO PER-TOOL APPROVAL"),
                    ),
            )
            .child(
                div()
                    .ui_font(cx)
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(ui::color(PAPER))
                    .child(tools_note.to_string()),
            );

        let message_panel = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(ui::caps("MESSAGE TO SEND", MUTED, cx))
            .child(
                skin::well()
                    .id("confirm-build-message-scroll")
                    .p(px(10.))
                    .max_h(px(110.))
                    .overflow_y_scroll()
                    .child(
                        div()
                            .ui_font(cx)
                            .text_size(px(12.5))
                            .line_height(px(19.))
                            .text_color(ui::color(PAPER))
                            .child(prompt.to_string()),
                    ),
            );

        ui::overlay("modal-confirm-build-send")
            .child(
                ui::card(px(640.))
                    .child(
                        ui::dialog_header("Authorize workspace build", AMBER, cx)
                            .child(div().flex_1())
                            .child(ui::ghost_chip("NOT SENT YET", MUTED, MUTED, cx)),
                    )
                    .child(
                        ui::dark_body()
                            .min_h(px(0.))
                            .gap(px(10.))
                            .p(px(14.))
                            .child(facts)
                            .child(tools_panel)
                            .child(message_panel),
                    )
                    .child(
                        ui::dialog_footer()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .mono(cx)
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ui::color(INK).opacity(0.86))
                                    .child("Nothing is sent until you authorize. Cancel keeps your message in the composer."),
                            )
                            .child(
                                skin::button("build-send-cancel", "Cancel", Tone::Silver).on_click(
                                    cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.dismiss_modal(window, cx)
                                    }),
                                ),
                            )
                            .child(
                                skin::button("build-send-authorize", "Authorize & send ▸", Tone::Lime)
                                    .on_click(cx.listener(
                                        |this, _: &ClickEvent, window, cx| {
                                            this.confirm_modal(window, cx)
                                        },
                                    )),
                            ),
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

    fn render_message_dialog(&self, message: &MessageDialog, cx: &mut Context<Self>) -> AnyElement {
        let accent = if message.title.to_ascii_lowercase().contains("couldn't")
            || message.title.to_ascii_lowercase().contains("isn't")
            || message.title.to_ascii_lowercase().contains("unavailable")
        {
            DANGER
        } else {
            AMBER
        };
        let body = skin::well()
            .id("message-scroll")
            .p(px(11.))
            .max_h(px(320.))
            .overflow_y_scroll()
            .child(
                div()
                    .ui_font(cx)
                    .text_size(px(12.5))
                    .line_height(px(19.))
                    .text_color(ui::color(PAPER))
                    .child(message.message.clone()),
            );
        ui::overlay("modal-message")
            .child(
                ui::card(px(580.))
                    .child(ui::dialog_header(message.title.clone(), accent, cx))
                    .child(ui::dark_body().p(px(14.)).child(body))
                    .child(ui::dialog_footer().child(
                        skin::button("message-ok", "OK", Tone::Aqua).on_click(cx.listener(
                            |this, _: &ClickEvent, window, cx| this.dismiss_modal(window, cx),
                        )),
                    )),
            )
            .into_any_element()
    }
}
