//! Context-sensitive inspector panel for the graph editor.
//!
//! Graphite Desk layout: a 248px docked panel at wide sizes and a 296px
//! overlay sheet in compact mode. It shows either the selected node (title,
//! multi-line description, image attachments), the selected wire (its
//! endpoints and a disconnect action), the graph overview with controls, or
//! the Draw palette with the new ink swatches.

use std::sync::Arc;

use aero::design as d;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, BoxShadow, Context, Div, FontWeight, IntoElement, ObjectFit, RenderImage,
    SharedString, Window, div, img, point, px, rgb,
};
use gpui_component::ActiveTheme as _;
use gpui_component::input::Input;

use super::{ControlKey, button_body, flat_button, focus_style, label_line, tip, tone_fg};
use crate::editor::ink::{self, EraseMode};
use crate::editor::model;
use crate::editor::{DrawTool, Editor, Selection, Tool, alpha};
use crate::graph::{EdgeId, ImageId, NodeId};
use crate::icons::{UiIcon, icon, inherited_icon};
use crate::skin::Tone;

const TITLE_INPUT_H: f32 = 30.0;
const BODY_INPUT_H: f32 = 124.0;
/// Horizontal and vertical padding inside the inspector body.
const BODY_PAD: f32 = 12.0;

impl Editor {
    /// Render the inspector column (docked `width = INSPECTOR_WIDTH`) or the
    /// compact overlay sheet (`sheet = true`, `width = 296`).
    pub(super) fn render_inspector(
        &mut self,
        width: f32,
        sheet: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Drop a selection that vanished (defensive; mutations already do this).
        self.selection = self.valid_selection();
        // Dynamic DetachImage focus handles must not accumulate across graph
        // changes; static controls keep their persistent handles.
        self.prune_control_focus();

        let in_draw = self.tool == Tool::Draw;
        let stroke_count = self.graph.strokes().len();
        let mono = cx.theme().mono_font_family.clone();
        let (accent, state, detail) = if in_draw {
            (
                self.pen_color,
                "INK",
                format!(
                    "{stroke_count} STROKE{}",
                    if stroke_count == 1 { "" } else { "S" }
                ),
            )
        } else {
            match self.selection {
                Selection::Node(id) => match self.graph.node(id) {
                    Some(node) => {
                        let idx = self
                            .graph
                            .nodes()
                            .iter()
                            .position(|n| n.id == id)
                            .unwrap_or(0);
                        (d::kind_color(node.kind), "NODE", format!("#{:02}", idx + 1))
                    }
                    None => (d::TERTIARY, "NODE", "—".to_string()),
                },
                Selection::Edge(_) => (d::ACCENT, "WIRE", "LINK".to_string()),
                Selection::None => (
                    d::ACCENT,
                    "GRAPH",
                    format!("{} NODES", self.graph.node_count()),
                ),
            }
        };

        // ---- 36px header: INSPECTOR / state + count (+ 30px close on sheet)
        let header_left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .font_family(mono.clone())
                    .text_size(px(d::FONT_MIN))
                    .line_height(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(d::TEXT))
                    .whitespace_nowrap()
                    .child("INSPECTOR"),
            )
            .child(
                div()
                    .font_family(mono.clone())
                    .text_size(px(d::FONT_MIN))
                    .line_height(px(15.0))
                    .text_color(rgb(d::TERTIARY))
                    .child("/"),
            )
            .child(
                div()
                    .font_family(mono.clone())
                    .text_size(px(d::FONT_MIN))
                    .line_height(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(accent))
                    .whitespace_nowrap()
                    .child(state),
            );

        let mut header_right = div().flex().flex_row().items_center().gap(px(6.0)).child(
            div()
                .font_family(mono.clone())
                .text_size(px(d::FONT_MIN))
                .line_height(px(15.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(d::TERTIARY))
                .whitespace_nowrap()
                .child(detail),
        );
        if sheet {
            let mut close = flat_button("aero-inspector-close", Tone::Quiet, true)
                .size(px(30.0))
                .p(px(0.0))
                .tooltip(tip("Close inspector (Esc)"))
                .child(inherited_icon(UiIcon::Close, 14.0));
            close = self.bind_control(close, ControlKey::SheetClose, true, cx);
            header_right = header_right.child(close);
        }
        let header = div()
            .flex_none()
            .h(px(36.0))
            .w_full()
            .px(px(BODY_PAD))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .border_b(px(1.0))
            .border_color(rgb(d::LINE_SUBTLE))
            .child(header_left)
            .child(header_right);

        let content_w = (width - 2.0 - 2.0 * BODY_PAD).max(120.0);

        // Draw mode shows the stylus palette; otherwise the selection decides.
        let (content, footer) = if in_draw {
            let (body, foot) = self.inspector_sketch(content_w, cx);
            (body, Some(foot))
        } else {
            match self.selection {
                Selection::Node(id) => {
                    let body = self.inspector_node(id, content_w, cx);
                    let foot = self.inspector_node_footer(content_w, cx);
                    (body, Some(foot))
                }
                Selection::Edge(id) => {
                    let body = self.inspector_edge(id, content_w, cx);
                    let foot = self.inspector_edge_footer(content_w, cx);
                    (body, Some(foot))
                }
                Selection::None => (self.inspector_overview(content_w, window, cx), None),
            }
        };

        let overflow = self.inspector_scroll_overflow;
        let scroll = self.inspector_scroll.clone();
        let measure_entity = cx.entity();
        let body = div()
            .on_children_prepainted(move |_bounds, window, cx| {
                let overflows = scroll.max_offset().height > px(0.5);
                let changed = measure_entity.update(cx, |this, cx| {
                    if this.inspector_scroll_overflow != overflows {
                        this.inspector_scroll_overflow = overflows;
                        cx.notify();
                        return true;
                    }
                    false
                });
                if changed {
                    // Entity notifications fired during prepaint are dropped;
                    // refresh after this frame so the scrollbar rail appears
                    // immediately when content overflows a resized panel.
                    window.defer(cx, |window, cx| {
                        window.refresh();
                        cx.refresh_windows();
                    });
                }
            })
            .id("aero-inspector-body")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.inspector_scroll)
            .child(content);
        // Keep the scrollbar overlay out of the measured scroll extent.
        let mut overlay = div().absolute().inset_0();
        if overflow {
            overlay = overlay.child(
                div()
                    .absolute()
                    .top(px(4.0))
                    .bottom(px(4.0))
                    .right(px(4.0))
                    .w(px(8.0))
                    .rounded_full()
                    .bg(alpha(d::LINE, 0.35)),
            );
        }
        overlay = overlay.child(
            gpui_component::scroll::Scrollbar::vertical(&self.inspector_scroll)
                .scrollbar_show(gpui_component::scroll::ScrollbarShow::Always),
        );
        let body = body.child(overlay);

        let mut panel = div()
            .flex_none()
            .w(px(width))
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(px(d::RADIUS_PANE))
            .border_1()
            .text_color(rgb(d::TEXT));
        if sheet {
            panel = panel
                .bg(rgb(d::OVERLAY))
                .border_color(rgb(0x343B4A))
                .shadow(vec![BoxShadow {
                    color: alpha(0x000000, 0.42),
                    offset: point(px(0.0), px(12.0)),
                    blur_radius: px(32.0),
                    spread_radius: px(0.0),
                }]);
        } else {
            panel = panel.bg(rgb(d::PANEL)).border_color(rgb(d::LINE_SUBTLE));
        }
        let mut panel = panel.child(header).child(body);
        if let Some(footer) = footer {
            panel = panel.child(footer);
        }
        panel.into_any_element()
    }

    // ---------------------------------------------------------------------
    // Node inspector
    // ---------------------------------------------------------------------

    fn inspector_node(
        &mut self,
        node_id: NodeId,
        content_w: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(node) = self.graph.node(node_id).cloned() else {
            return div().into_any_element();
        };
        let index = self
            .graph
            .nodes()
            .iter()
            .position(|n| n.id == node_id)
            .unwrap_or(0);
        let kind = node.kind;
        let kind_color = d::kind_color(kind);
        let kind_soft = d::kind_soft(kind);
        let prerequisites = self
            .graph
            .edges()
            .iter()
            .filter(|e| e.to == node_id)
            .count();
        let dependents = self
            .graph
            .edges()
            .iter()
            .filter(|e| e.from == node_id)
            .count();

        // Decode/fetch thumbnails while borrowing graph and cache separately;
        // keep only owned metadata + render handles (never clone image bytes).
        let image_rows: Vec<(ImageId, String, String, Option<Arc<RenderImage>>)> = {
            let Self {
                graph, thumbnails, ..
            } = self;
            graph
                .node(node_id)
                .map(|n| {
                    n.image_ids
                        .iter()
                        .filter_map(|id| graph.image(*id))
                        .map(|image| {
                            (
                                image.id,
                                model::image_name(image),
                                model::image_meta(image),
                                // Content-bound lookup: a same-id replacement
                                // or deleted image can never show old pixels.
                                thumbnails.peek_image(image),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let image_count = image_rows.len();
        let error = self.inspector_error.clone();

        let badge = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .flex_none()
                    .w(px(20.0))
                    .h(px(18.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(d::RADIUS_TAG))
                    .bg(rgb(kind_soft))
                    .text_size(px(11.0))
                    .line_height(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(kind_color))
                    .child(d::kind_letter(kind)),
            )
            .child(
                div()
                    .text_size(px(d::FONT_LABEL))
                    .line_height(px(16.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(kind_color))
                    .child(kind.label()),
            );

        let badge_row = div()
            .flex_none()
            .w(px(content_w))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(badge)
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(d::FONT_MIN))
                    .line_height(px(15.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(d::TERTIARY))
                    .whitespace_nowrap()
                    .child(format!("#{:02}", index + 1)),
            );

        let deps_text = format!(
            "{} prerequisite{} · {} dependent{}",
            prerequisites,
            if prerequisites == 1 { "" } else { "s" },
            dependents,
            if dependents == 1 { "" } else { "s" }
        );

        let title_field = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(5.0))
            .w(px(content_w))
            .child(field_label("Title"))
            .child(
                Input::new(&self.title_input)
                    .w_full()
                    .h(px(TITLE_INPUT_H))
                    .px(px(8.0))
                    .rounded(px(d::RADIUS_CONTROL))
                    .border_1()
                    .border_color(rgb(d::LINE))
                    .bg(rgb(d::SUNKEN)),
            );

        let body_chars = node.body.chars().count();
        let body_lines = node
            .body
            .lines()
            .count()
            .max(if node.body.is_empty() { 0 } else { 1 });
        let body_field = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(5.0))
            .w(px(content_w))
            .child(field_label("Description"))
            .child(
                Input::new(&self.body_input)
                    .w_full()
                    .h(px(BODY_INPUT_H))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(d::RADIUS_CONTROL))
                    .border_1()
                    .border_color(rgb(d::LINE))
                    .bg(rgb(d::SUNKEN)),
            )
            .child(
                div()
                    .text_size(px(d::FONT_MIN))
                    .line_height(px(15.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(d::TERTIARY))
                    .child(format!(
                        "{body_chars} characters · {body_lines} lines · edits save live"
                    )),
            );

        // ---- Images section -------------------------------------------------
        let mut images_section = div()
            .flex_none()
            .w(px(content_w))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(field_label("Images"))
                    .child(
                        div()
                            .text_size(px(d::FONT_MIN))
                            .line_height(px(15.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(d::TERTIARY))
                            .child(format!("{image_count} attached")),
                    ),
            );

        if image_rows.is_empty() {
            images_section = images_section.child(
                card()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(d::TEXT))
                            .child("No images yet"),
                    )
                    .child(
                        div()
                            .text_size(px(d::FONT_LABEL))
                            .line_height(px(17.0))
                            .text_color(rgb(d::SECONDARY))
                            .child("PNG, JPEG or WebP · up to 20 MB. Embedded in the graph."),
                    ),
            );
        } else {
            let row_inner = content_w - 2.0 * 8.0 - 2.0;
            let text_w = (row_inner - 34.0 - 28.0 - 16.0).max(48.0);
            let name_budget = ((text_w / 6.7).floor() as usize).max(6);
            let meta_budget = ((text_w / 6.0).floor() as usize).max(6);
            for (row_index, (image_id, name, meta, thumb)) in image_rows.into_iter().enumerate() {
                let thumb_box = div()
                    .flex_none()
                    .size(px(34.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .rounded(px(d::RADIUS_CONTROL))
                    .border_1()
                    .border_color(rgb(d::LINE))
                    .bg(rgb(d::SUNKEN));
                let thumb_box = match thumb {
                    Some(handle) => thumb_box.child(
                        img(handle)
                            .size_full()
                            .object_fit(ObjectFit::Cover)
                            .rounded(px(5.0)),
                    ),
                    None => thumb_box.child(icon(UiIcon::Image, 14.0, rgb(d::TERTIARY))),
                };
                let mut detach =
                    flat_button(("aero-detach-image", row_index), Tone::DangerOutline, true)
                        .size(px(28.0))
                        .p(px(0.0))
                        .tooltip(tip("Remove image"))
                        .child(inherited_icon(UiIcon::Trash, 14.0));
                detach = self.bind_control(detach, ControlKey::DetachImage(image_id), true, cx);
                images_section = images_section.child(
                    card()
                        .w(px(content_w))
                        .h(px(46.0))
                        .px(px(8.0))
                        .py(px(0.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .overflow_hidden()
                        .child(thumb_box)
                        // Definite text width: inside the scrolling panel a
                        // flex_1 column with siblings can over-measure.
                        .child(
                            div()
                                .flex_none()
                                .w(px(text_w))
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .w_full()
                                        .whitespace_nowrap()
                                        .text_size(px(12.0))
                                        .line_height(px(16.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(d::TEXT))
                                        .child(model::ellipsize(&name, name_budget)),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .whitespace_nowrap()
                                        .text_size(px(d::FONT_MIN))
                                        .line_height(px(15.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(d::TERTIARY))
                                        .child(model::ellipsize(&meta, meta_budget)),
                                ),
                        )
                        .child(detach),
                );
            }
        }

        let attach_label = if self.pending_pick.is_some() {
            "Picker open…"
        } else {
            "+ Attach image…"
        };
        let mut attach = flat_button("aero-attach-image", Tone::Secondary, true)
            .w_full()
            .h(px(32.0))
            .child(button_body(Tone::Secondary, true, None, attach_label));
        attach = self.bind_control(attach, ControlKey::AttachImage, true, cx);
        images_section = images_section.child(attach);

        let mut column = inspector_body(content_w, 12.0)
            .child(badge_row)
            .child(
                div()
                    .text_size(px(d::FONT_LABEL))
                    .line_height(px(17.0))
                    .text_color(rgb(d::SECONDARY))
                    .child(deps_text),
            )
            .child(title_field)
            .child(body_field);

        if let Some(error) = error {
            column = column.child(
                div()
                    .flex_none()
                    .w(px(content_w))
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .rounded(px(d::RADIUS_NODE))
                    .bg(rgb(d::DANGER_SOFT))
                    .child(div().flex_none().w(px(3.0)).bg(rgb(d::DANGER)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .px(px(10.0))
                            .py(px(8.0))
                            .child(
                                div()
                                    .w_full()
                                    .text_size(px(12.0))
                                    .line_height(px(17.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(d::DANGER))
                                    .child("That file couldn't be attached"),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .text_size(px(d::FONT_LABEL))
                                    .line_height(px(17.0))
                                    .text_color(rgb(d::TEXT))
                                    .child(error),
                            ),
                    ),
            );
        }

        column.child(images_section).into_any_element()
    }

    fn inspector_node_footer(&mut self, content_w: f32, cx: &mut Context<Self>) -> AnyElement {
        let mut delete = flat_button("aero-delete-node", Tone::DangerOutline, true)
            .w_full()
            .h(px(32.0))
            .tooltip(tip("Delete node"))
            .child(button_body(
                Tone::DangerOutline,
                true,
                Some(UiIcon::Trash),
                "Delete node",
            ));
        delete = self.bind_control(delete, ControlKey::DeleteNode, true, cx);
        footer_bar(content_w).child(delete).into_any_element()
    }

    // ---------------------------------------------------------------------
    // Edge inspector
    // ---------------------------------------------------------------------

    fn inspector_edge(
        &mut self,
        edge_id: EdgeId,
        content_w: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(edge) = self.graph.edge(edge_id).cloned() else {
            return div().into_any_element();
        };
        let from = self
            .graph
            .node(edge.from)
            .map(|n| (model::display_title(n), n.kind));
        let to = self
            .graph
            .node(edge.to)
            .map(|n| (model::display_title(n), n.kind));

        let (from_name, from_kind) =
            from.unwrap_or_else(|| ("Removed node".to_string(), crate::graph::NodeKind::Function));
        let (to_name, to_kind) =
            to.unwrap_or_else(|| ("Removed node".to_string(), crate::graph::NodeKind::Function));
        let from_accent = d::kind_color(from_kind);
        let to_accent = d::kind_color(to_kind);
        let short_id: String = edge.id.to_string().chars().take(8).collect();

        let endpoint = |caption: &'static str, name: String, accent: u32| {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex_none()
                                .size(px(6.0))
                                .rounded_full()
                                .bg(rgb(accent)),
                        )
                        .child(
                            div()
                                .text_size(px(d::FONT_MIN))
                                .line_height(px(15.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(d::TERTIARY))
                                .child(caption),
                        ),
                )
                .child(div().w_full().flex().flex_col().children(
                    model::wrap_chars(&name, 24, 2).into_iter().map(|line| {
                        div()
                            .w_full()
                            .whitespace_nowrap()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .line_height(px(18.0))
                            .text_color(rgb(d::TEXT))
                            .child(line)
                    }),
                ))
        };

        let wire_card = card()
            .w(px(content_w))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(endpoint(
                "Prerequisite · built first",
                from_name.clone(),
                from_accent,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(icon(UiIcon::ChevronDown, 12.0, rgb(d::ACCENT)))
                    .child(
                        div()
                            .text_size(px(d::FONT_LABEL))
                            .line_height(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(d::ACCENT))
                            .child("feeds"),
                    )
                    .child(div().flex_1().h(px(1.0)).bg(alpha(d::ACCENT, 0.3))),
            )
            .child(endpoint(
                "Dependent · built after",
                to_name.clone(),
                to_accent,
            ));

        let explanation = div()
            .flex_none()
            .w(px(content_w))
            .text_size(px(12.0))
            .line_height(px(18.0))
            .text_color(rgb(d::SECONDARY))
            .child(format!(
                "“{to_name}” is built after “{from_name}”. Disconnecting removes only this wire — both nodes and their images stay on the canvas."
            ));

        let meta = div()
            .flex_none()
            .w(px(content_w))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(field_label("Wire"))
            .child(
                div()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(d::FONT_MIN))
                    .line_height(px(15.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(d::TERTIARY))
                    .child(format!("id {short_id}")),
            );

        inspector_body(content_w, 12.0)
            .child(field_label("Connection"))
            .child(wire_card)
            .child(explanation)
            .child(meta)
            .into_any_element()
    }

    fn inspector_edge_footer(&mut self, content_w: f32, cx: &mut Context<Self>) -> AnyElement {
        let mut disconnect = flat_button("aero-disconnect-wire", Tone::DangerOutline, true)
            .w_full()
            .h(px(32.0))
            .tooltip(tip("Disconnect wire"))
            .child(button_body(
                Tone::DangerOutline,
                true,
                Some(UiIcon::Unlink),
                "Disconnect wire",
            ));
        disconnect = self.bind_control(disconnect, ControlKey::DisconnectWire, true, cx);
        footer_bar(content_w).child(disconnect).into_any_element()
    }

    // ---------------------------------------------------------------------
    // Overview (nothing selected)
    // ---------------------------------------------------------------------

    fn inspector_overview(
        &mut self,
        content_w: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let nodes = self.graph.node_count();
        let wires = self.graph.edge_count();
        let images = self.graph.image_count();
        let stroke_count = self.graph.strokes().len();
        let pen_color = self.pen_color;
        let instruction = self
            .graph
            .build_instruction()
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));

        // Three hairline-separated metrics (20px value, sentence-case label).
        let metric = |value: usize, label: &'static str, pad_left: bool| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .when(pad_left, |cell| cell.pl(px(10.0)))
                .child(
                    div()
                        .text_size(px(20.0))
                        .line_height(px(24.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(d::TEXT))
                        .child(value.to_string()),
                )
                .child(
                    div()
                        .text_size(px(d::FONT_LABEL))
                        .line_height(px(16.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(d::SECONDARY))
                        .child(label),
                )
        };
        let metric_rule = || {
            div()
                .flex_none()
                .w(px(1.0))
                .h(px(34.0))
                .bg(rgb(d::LINE_SUBTLE))
        };
        let stats = div()
            .flex_none()
            .w(px(content_w))
            .flex()
            .flex_row()
            .items_center()
            .child(metric(nodes, "Nodes", false))
            .child(metric_rule())
            .child(metric(wires, "Wires", true))
            .child(metric_rule())
            .child(metric(images, "Images", true));

        let (instr_dot, instr_title, instr_detail) = match instruction {
            Some(text) => (d::SUCCESS, "Build instruction attached".to_string(), text),
            None => (
                d::TERTIARY,
                "No build instruction".to_string(),
                "Optional — the graph still compiles without one.".to_string(),
            ),
        };
        // Flat text blocks as direct children keep wrapping exact in the
        // scrolling panel (nested percentage columns mis-measure).
        let instruction_card = card()
            .w(px(content_w))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_none()
                            .size(px(6.0))
                            .rounded_full()
                            .bg(rgb(instr_dot)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(d::TEXT))
                            .child(instr_title),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(d::FONT_LABEL))
                    .line_height(px(17.0))
                    .text_color(rgb(d::SECONDARY))
                    .child(instr_detail),
            );

        let sketch_card = (stroke_count > 0).then(|| {
            card()
                .w(px(content_w))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex_none()
                                .size(px(6.0))
                                .rounded_full()
                                .bg(rgb(pen_color)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .line_height(px(17.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(d::TEXT))
                                .child(format!(
                                    "Sketch · {stroke_count} stroke{}",
                                    if stroke_count == 1 { "" } else { "s" }
                                )),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .text_size(px(d::FONT_LABEL))
                        .line_height(px(17.0))
                        .text_color(rgb(d::SECONDARY))
                        .child(
                            "Joins the model brief as an image (drawing.png). Draw or B to edit.",
                        ),
                )
        });

        let controls_key = InspectorControlsKey::new(
            content_w,
            cx.theme().font_family.clone(),
            cx.theme().mono_font_family.clone(),
            window.scale_factor(),
            Arc::as_ptr(cx.text_system()) as usize,
        );
        let controls = self
            .inspector_controls
            .layout(controls_key, |text, mono, weight| {
                super::toolbar_text_width(
                    window,
                    cx,
                    text,
                    if mono { d::FONT_MIN } else { d::FONT_LABEL },
                    weight,
                    mono,
                )
            });
        let text_lines = |lines: &[String]| {
            div()
                .w_full()
                .flex()
                .flex_col()
                .children(lines.iter().cloned().map(|line| {
                    div()
                        .w_full()
                        .whitespace_nowrap()
                        .text_size(px(d::FONT_LABEL))
                        .line_height(px(17.0))
                        .text_color(rgb(d::SECONDARY))
                        .child(line)
                }))
        };
        let key_row = |row: &InspectorControlRow| {
            let mut key_cluster = div()
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0));
            for key in row.keys {
                key_cluster = key_cluster.child(kbd(*key, cx));
            }
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(8.0))
                .child(key_cluster)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(text_lines(&row.label_lines)),
                )
        };

        let mut guide = card()
            .w(px(content_w))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(text_lines(&controls.intro_lines));
        for row in &controls.rows {
            guide = guide.child(key_row(row));
        }
        // One concise pointer row covers wheel zoom and empty-canvas panning.
        guide = guide.child(text_lines(&controls.footer_lines));

        inspector_body(content_w, 12.0)
            .child(stats)
            .children(sketch_card)
            .child(instruction_card)
            .child(field_label("Controls"))
            .child(guide)
            .into_any_element()
    }

    // ---------------------------------------------------------------------
    // Draw mode palette (docked panel or compact sheet body)
    // ---------------------------------------------------------------------

    fn inspector_sketch(
        &mut self,
        content_w: f32,
        cx: &mut Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let stroke_count = self.graph.strokes().len();
        let draw_tool = self.draw_tool;
        let eraser_mode = self.eraser_mode;
        let pen_color = self.pen_color;
        let pen_width = self.pen_width;
        let pen_active = draw_tool == DrawTool::Pen;
        let eraser_active = draw_tool == DrawTool::Eraser;
        let capture_active = draw_tool == DrawTool::Capture;
        let mono = cx.theme().mono_font_family.clone();

        // ---- 36px tools: Pen / Eraser / Capture ----------------------------
        let mut tool_btn = |id: &'static str,
                            tone: Tone,
                            glyph: UiIcon,
                            label: &'static str,
                            tip_text: &'static str,
                            key: ControlKey,
                            cx: &mut Context<Self>| {
            let button = flat_button(id, tone, true)
                .h(px(36.0))
                .px(px(1.0))
                .flex_1()
                .min_w_0()
                .gap(px(4.0))
                .tooltip(tip(tip_text))
                .child(button_body(tone, true, Some(glyph), label));
            self.bind_control(button, key, true, cx)
        };
        let pen_tone = if pen_active {
            Tone::Selected
        } else {
            Tone::Secondary
        };
        let eraser_tone = if eraser_active {
            Tone::Selected
        } else {
            Tone::Secondary
        };
        let capture_tone = if capture_active {
            Tone::Selected
        } else {
            Tone::Secondary
        };
        let pen_btn = tool_btn(
            "aero-ink-pen",
            pen_tone,
            UiIcon::Pen,
            "Pen",
            "Pen (B)",
            ControlKey::InkPen,
            cx,
        );
        let eraser_btn = tool_btn(
            "aero-ink-eraser",
            eraser_tone,
            UiIcon::Eraser,
            "Eraser",
            "Eraser (E)",
            ControlKey::InkEraser,
            cx,
        );
        let capture_btn = tool_btn(
            "aero-ink-capture",
            capture_tone,
            UiIcon::Capture,
            "Capture",
            "Capture region (R)",
            ControlKey::InkCapture,
            cx,
        );
        let tool_row = div()
            .w_full()
            .flex()
            .flex_row()
            .gap(px(6.0))
            .child(pen_btn)
            .child(eraser_btn)
            .child(capture_btn);

        // ---- 32px eraser mode segmented control ---------------------------
        let mut mode_choice = |mode: EraseMode, key: ControlKey, cx: &mut Context<Self>| {
            let selected = eraser_mode == mode;
            let tone = if selected {
                Tone::Selected
            } else {
                Tone::Quiet
            };
            let id = (
                "aero-eraser-mode",
                match mode {
                    EraseMode::WholeStroke => 0usize,
                    EraseMode::Segment => 1usize,
                },
            );
            let button = flat_button(id, tone, true)
                .h(px(26.0))
                .px(px(6.0))
                .flex_1()
                .min_w_0()
                .rounded(px(6.0))
                .child(label_line(mode.label(), d::FONT_LABEL, tone_fg(tone, true)));
            self.bind_control(button, key, true, cx)
        };
        let whole_btn = mode_choice(EraseMode::WholeStroke, ControlKey::EraseWhole, cx);
        let segment_btn = mode_choice(EraseMode::Segment, ControlKey::EraseSegment, cx);
        let mode_segment = div()
            .w_full()
            .h(px(32.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .p(px(2.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(d::LINE_SUBTLE))
            .bg(rgb(d::SUNKEN))
            .child(whole_btn)
            .child(segment_btn);
        let eraser_hint = div()
            .w_full()
            .text_size(px(d::FONT_LABEL))
            .line_height(px(17.0))
            .text_color(rgb(d::SECONDARY))
            .child(if capture_active {
                "Drag a rectangle — no ink. Double-tap inside to send."
            } else {
                eraser_mode.hint()
            });
        let eraser_section = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(mode_segment)
            .child(eraser_hint);

        let heading = |title: &'static str, detail: String, mono: &SharedString| {
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(field_label(title))
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_size(px(d::FONT_MIN))
                        .line_height(px(15.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(d::TERTIARY))
                        .whitespace_nowrap()
                        .child(detail),
                )
        };

        // ---- 28px swatches: 2px iris ring + check + colour-name tooltip ----
        let selected_name = ink::SWATCHES
            .iter()
            .find(|(color, _)| *color == pen_color)
            .map(|(_, name)| (*name).to_string())
            .unwrap_or_else(|| format!("{pen_color:06X}"));
        let mut colour_row = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0));
        for (index, (color, name)) in ink::SWATCHES.iter().enumerate() {
            let color = *color;
            let selected = pen_color == color;
            let swatch = div()
                .id(("aero-swatch", index))
                .flex_none()
                .size(px(28.0))
                .rounded_full()
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .border_2()
                .border_color(if selected {
                    alpha(d::ACCENT, 1.0)
                } else {
                    gpui::transparent_black()
                })
                .hover(move |style| {
                    if selected {
                        style
                    } else {
                        style.border_color(rgb(d::LINE_STRONG))
                    }
                })
                .focus(focus_style)
                .tooltip(tip(*name))
                .child(
                    div()
                        .size(px(20.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(rgb(color))
                        .when(selected, |dot| {
                            // Non-colour cue: dark check inside the chosen dot.
                            dot.child(icon(UiIcon::Check, 12.0, rgb(d::ON_ACCENT)))
                        }),
                );
            let swatch = self.bind_control(swatch, ControlKey::Swatch(index), true, cx);
            colour_row = colour_row.child(swatch);
        }
        let colour_section = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(heading("Colour", selected_name, &mono))
            .child(colour_row);

        // ---- 32px width segmented control ----------------------------------
        let mut width_segment = div()
            .w_full()
            .h(px(32.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .p(px(2.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(d::LINE_SUBTLE))
            .bg(rgb(d::SUNKEN));
        for (index, (width, name)) in ink::WIDTHS.iter().enumerate() {
            let width = *width;
            let selected = (pen_width - width).abs() < 0.01;
            let tone = if selected {
                Tone::Selected
            } else {
                Tone::Quiet
            };
            let button = flat_button(("aero-ink-width", index), tone, true)
                .h(px(26.0))
                .px(px(6.0))
                .flex_1()
                .min_w_0()
                .rounded(px(6.0))
                .child(label_line(*name, d::FONT_LABEL, tone_fg(tone, true)));
            let button = self.bind_control(button, ControlKey::Width(index), true, cx);
            width_segment = width_segment.child(button);
        }
        let width_section = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(heading(
                "Width",
                format!("{} units", pen_width.round() as i32),
                &mono,
            ))
            .child(width_segment);

        // ---- Text-first sketch status card ---------------------------------
        let (status_dot, status_title, status_detail) = if stroke_count > 0 {
            (
                pen_color,
                format!(
                    "Sketch · {stroke_count} stroke{}",
                    if stroke_count == 1 { "" } else { "s" }
                ),
                "Joins the model brief as an image (drawing.png).",
            )
        } else {
            (
                d::TERTIARY,
                "Sketch · empty".to_string(),
                "Draw ink — it joins the model brief as an image (drawing.png).",
            )
        };
        let status = card()
            .id("aero-sketch-status")
            .w_full()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .px(px(10.0))
            .py(px(8.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_none()
                            .size(px(6.0))
                            .rounded_full()
                            .bg(rgb(status_dot)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(d::TEXT))
                            .child(status_title),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(d::FONT_LABEL))
                    .line_height(px(17.0))
                    .text_color(rgb(d::SECONDARY))
                    .child(status_detail),
            );

        let key_hint = div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(2.0))
            .child(
                div()
                    .text_size(px(d::FONT_LABEL))
                    .line_height(px(16.0))
                    .text_color(rgb(d::TERTIARY))
                    .whitespace_nowrap()
                    .child("B Pen · E Eraser · R Capture"),
            )
            .child(
                div()
                    .text_size(px(d::FONT_LABEL))
                    .line_height(px(16.0))
                    .text_color(rgb(d::TERTIARY))
                    .whitespace_nowrap()
                    .child("V Select · Esc exits · right-drag erases"),
            );

        // Body: 12px side padding, 12/8 vertical padding, 8px rhythm. The
        // compact sheet scrolls this body when the client is short; the footer
        // below is fixed so Clear ink / Done stay reachable at ~980x624.
        let body = div()
            .flex_none()
            .w(px(content_w + 2.0 * BODY_PAD))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .px(px(BODY_PAD))
            .pt(px(12.0))
            .pb(px(8.0))
            .child(tool_row)
            .child(eraser_section)
            .child(colour_section)
            .child(width_section)
            .child(status)
            .child(key_hint)
            .into_any_element();

        // Fixed footer: destructive-outline Clear ink + iris Done, both 32px.
        let clear_enabled = stroke_count > 0;
        let mut clear = flat_button("aero-ink-clear", Tone::DangerOutline, clear_enabled)
            .h(px(32.0))
            .px(px(8.0))
            .flex_1()
            .min_w_0()
            .when(clear_enabled, |button| {
                button
                    .tooltip(tip("Clear ink (undoable)"))
                    .child(button_body(
                        Tone::DangerOutline,
                        true,
                        Some(UiIcon::Trash),
                        "Clear ink",
                    ))
            })
            .when(!clear_enabled, |button| {
                button.child(button_body(
                    Tone::DangerOutline,
                    false,
                    Some(UiIcon::Trash),
                    "Clear ink",
                ))
            });
        clear = self.bind_control(clear, ControlKey::ClearInk, clear_enabled, cx);
        let mut done = flat_button("aero-ink-done", Tone::Primary, true)
            .h(px(32.0))
            .px(px(8.0))
            .flex_1()
            .min_w_0()
            .tooltip(tip("Done (V)"))
            .child(button_body(
                Tone::Primary,
                true,
                Some(UiIcon::Check),
                "Done",
            ));
        done = self.bind_control(done, ControlKey::InkDone, true, cx);
        let footer = footer_bar(content_w)
            .flex()
            .flex_row()
            .gap(px(8.0))
            .child(clear)
            .child(done)
            .into_any_element();

        (body, footer)
    }
}

// -------------------------------------------------------------------------
// Small inspector helpers
// -------------------------------------------------------------------------

/// Body column with 12px padding and 12px rhythm, using a definite width so
/// wrapping inside the scrolling panel is exact.
fn inspector_body(content_w: f32, gap: f32) -> Div {
    div()
        .flex_none()
        .w(px(content_w + 2.0 * BODY_PAD))
        .flex()
        .flex_col()
        .gap(px(gap))
        .px(px(BODY_PAD))
        .pt(px(12.0))
        .pb(px(12.0))
}

/// Sentence-case field/section label (12px medium secondary).
fn field_label(text: &'static str) -> Div {
    div()
        .text_size(px(12.0))
        .line_height(px(16.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(d::SECONDARY))
        .child(text)
}

/// Matte raised card: `bg.raised`, 1px subtle hairline, radius 8, 10px pad.
fn card() -> Div {
    div()
        .flex_none()
        .flex()
        .flex_col()
        .p(px(10.0))
        .rounded(px(d::RADIUS_NODE))
        .border_1()
        .border_color(rgb(d::LINE_SUBTLE))
        .bg(rgb(d::RAISED))
        .text_color(rgb(d::TEXT))
}

/// Fixed footer for node/edge/Draw actions: top hairline, 12px side padding.
fn footer_bar(content_w: f32) -> Div {
    div()
        .flex_none()
        .w(px(content_w + 2.0 * BODY_PAD))
        .px(px(BODY_PAD))
        .py(px(10.0))
        .border_t(px(1.0))
        .border_color(rgb(d::LINE_SUBTLE))
}

const CONTROLS_INTRO: &str = "Click a node or wire to edit.";
const CONTROLS_ROWS: [(&[&str], &str); 7] = [
    (&["B", "E", "R"], "Pen, eraser, capture"),
    (&["V"], "Select tool"),
    (&["F"], "Fit view"),
    (&["Esc"], "Cancel or close"),
    (&["Delete"], "Delete selection or wire"),
    (&["Ctrl+Z"], "Undo"),
    (&["Ctrl+Shift+Z"], "Redo"),
];
const CONTROLS_FOOTER: &str = "Wheel zooms · drag empty space to pan.";

/// Everything that can change measured widths in the fixed overview controls
/// guide. The guide strings, font sizes and weights are code constants, so the
/// content width, active font stacks, window scale and text system capture all
/// runtime measurement inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InspectorControlsKey {
    content_w_bits: u32,
    font_family: SharedString,
    mono_font_family: SharedString,
    scale_bits: u32,
    text_system: usize,
}

impl InspectorControlsKey {
    fn new(
        content_w: f32,
        font_family: SharedString,
        mono_font_family: SharedString,
        scale: f32,
        text_system: usize,
    ) -> Self {
        Self {
            content_w_bits: content_w.to_bits(),
            font_family,
            mono_font_family,
            scale_bits: scale.to_bits(),
            text_system,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct InspectorControlRow {
    keys: &'static [&'static str],
    label_lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct InspectorControlsLayout {
    intro_lines: Vec<String>,
    rows: Vec<InspectorControlRow>,
    footer_lines: Vec<String>,
}

impl InspectorControlsLayout {
    fn build(content_w: f32, mut measure: impl FnMut(&str, bool, FontWeight) -> f32) -> Self {
        let inner_w = (content_w - 22.0).max(80.0);
        let intro_lines = wrap_control_line(CONTROLS_INTRO, inner_w, &mut measure);
        let mut rows = Vec::with_capacity(CONTROLS_ROWS.len());
        for &(keys, label) in &CONTROLS_ROWS {
            let key_widths: Vec<f32> = keys
                .iter()
                .map(|key| measure(key, true, FontWeight::MEDIUM) + 12.0)
                .collect();
            let keys_w = key_widths.iter().sum::<f32>() + 4.0 * keys.len().saturating_sub(1) as f32;
            let label_w = (inner_w - keys_w - 8.0).max(48.0);
            let label_lines = wrap_control_line(label, label_w, &mut measure);
            rows.push(InspectorControlRow { keys, label_lines });
        }
        let footer_lines = wrap_control_line(CONTROLS_FOOTER, inner_w, &mut measure);
        Self {
            intro_lines,
            rows,
            footer_lines,
        }
    }
}

fn wrap_control_line(
    text: &str,
    width: f32,
    measure: &mut impl FnMut(&str, bool, FontWeight) -> f32,
) -> Vec<String> {
    wrap_measured(text, width, |line| measure(line, false, FontWeight::NORMAL))
}

/// Single-entry cache for the fixed overview controls guide. Repeated renders
/// at the same layout key skip all per-word shaping; any changed key rebuilds
/// and replaces the previous layout, so retained storage stays bounded.
#[derive(Default)]
pub(super) struct InspectorControlsCache {
    key: Option<InspectorControlsKey>,
    layout: Option<InspectorControlsLayout>,
    #[cfg(test)]
    rebuilds: usize,
}

impl InspectorControlsCache {
    fn layout(
        &mut self,
        key: InspectorControlsKey,
        measure: impl FnMut(&str, bool, FontWeight) -> f32,
    ) -> &InspectorControlsLayout {
        if self.key.as_ref() != Some(&key) || self.layout.is_none() {
            let layout =
                InspectorControlsLayout::build(f32::from_bits(key.content_w_bits), measure);
            self.key = Some(key);
            self.layout = Some(layout);
            #[cfg(test)]
            {
                self.rebuilds += 1;
            }
        }
        self.layout
            .as_ref()
            .expect("inspector controls layout is built on miss")
    }

    #[cfg(test)]
    fn rebuild_count(&self) -> usize {
        self.rebuilds
    }
}

/// Greedy word wrap using measured UI text widths. Every returned line is
/// guaranteed to fit `max_width`; a single over-long token is split on char
/// boundaries instead of clipping mid-word inside the card.
fn wrap_measured(text: &str, max_width: f32, mut measure: impl FnMut(&str) -> f32) -> Vec<String> {
    let max_width = max_width.max(24.0);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if measure(&candidate) <= max_width {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        if measure(word) <= max_width {
            current = word.to_string();
        } else {
            let mut chunk = String::new();
            for ch in word.chars() {
                let mut next = chunk.clone();
                next.push(ch);
                if !chunk.is_empty() && measure(&next) > max_width {
                    lines.push(std::mem::take(&mut chunk));
                }
                chunk.push(ch);
            }
            current = chunk;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// 11px mono keycap for control hints (matches the shared Graphite Desk kbd).
fn kbd(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .flex_none()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(d::RADIUS_TAG))
        .border_1()
        .border_color(rgb(d::LINE))
        .bg(rgb(d::SUNKEN))
        .font_family(cx.theme().mono_font_family.clone())
        .text_size(px(d::FONT_MIN))
        .line_height(px(15.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(d::SECONDARY))
        .whitespace_nowrap()
        .child(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic proportional-ish measure: 7px per char.
    fn measure(text: &str) -> f32 {
        text.chars().count() as f32 * 7.0
    }

    #[test]
    fn measured_wrap_fits_width_and_never_splits_whole_words() {
        let width = 140.0;
        for text in [
            "Pen, eraser, capture",
            "Delete selection or wire",
            "Cancel or close",
            "Wheel zooms · drag empty space to pan.",
            "Click a node or wire to edit.",
        ] {
            let lines = wrap_measured(text, width, measure);
            assert!(!lines.is_empty());
            for line in &lines {
                assert!(
                    measure(line) <= width + 0.01,
                    "line {line:?} exceeds {width}px: {}",
                    measure(line)
                );
                let normalized: Vec<&str> = line.split_whitespace().collect();
                for word in normalized {
                    assert!(
                        text.split_whitespace().any(|source| source == word),
                        "word {word:?} was split mid-word"
                    );
                }
            }
            let joined = lines.join(" ");
            assert_eq!(
                joined.split_whitespace().collect::<Vec<_>>(),
                text.split_whitespace().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn measured_wrap_breaks_overlong_tokens_by_measured_chars() {
        let lines = wrap_measured("abcdefghijklmnop", 49.0, measure);
        assert!(lines.len() > 1);
        for line in &lines {
            assert!(measure(line) <= 49.0 + 0.01, "{line:?}");
        }
        assert_eq!(lines.concat(), "abcdefghijklmnop");
    }

    fn controls_measure(text: &str, mono: bool, weight: FontWeight) -> f32 {
        let char_width = if mono { 6.0 } else { 7.0 };
        let weight_bonus = if weight >= FontWeight::MEDIUM {
            0.5
        } else {
            0.0
        };
        text.chars().count() as f32 * char_width + weight_bonus
    }

    fn controls_key(
        content_w: f32,
        font: &str,
        mono: &str,
        scale: f32,
        text_system: usize,
    ) -> InspectorControlsKey {
        InspectorControlsKey::new(
            content_w,
            SharedString::from(font.to_string()),
            SharedString::from(mono.to_string()),
            scale,
            text_system,
        )
    }

    #[test]
    fn controls_cache_skips_shaping_until_any_layout_input_changes() {
        let mut cache = InspectorControlsCache::default();
        let mut calls = 0usize;
        let key = controls_key(222.0, "Inter", "Mono", 1.0, 0x1000);
        let first = cache
            .layout(key.clone(), |text, mono, weight| {
                calls += 1;
                controls_measure(text, mono, weight)
            })
            .clone();
        let first_calls = calls;
        assert!(
            first_calls >= 30,
            "expected dozens of per-render measurements, got {first_calls}"
        );
        assert_eq!(cache.rebuild_count(), 1);
        assert_eq!(first.intro_lines.join(" "), CONTROLS_INTRO);
        assert_eq!(first.footer_lines.join(" "), CONTROLS_FOOTER);
        assert_eq!(first.rows.len(), CONTROLS_ROWS.len());
        for (row, &(keys, label)) in first.rows.iter().zip(CONTROLS_ROWS.iter()) {
            assert_eq!(row.keys, keys);
            assert_eq!(row.label_lines.join(" "), label);
        }

        // Repeated renders at the same layout key reuse the measured wrapping
        // with zero shaping calls.
        for _ in 0..100 {
            let again = cache.layout(key.clone(), |text, mono, weight| {
                calls += 1;
                controls_measure(text, mono, weight)
            });
            assert_eq!(again, &first);
        }
        assert_eq!(calls, first_calls);
        assert_eq!(cache.rebuild_count(), 1);

        // Every key component invalidates: content width, UI font, mono font,
        // window scale and text system.
        let changed_keys = [
            controls_key(120.0, "Inter", "Mono", 1.0, 0x1000),
            controls_key(120.0, "Other", "Mono", 1.0, 0x1000),
            controls_key(120.0, "Other", "Mono2", 1.0, 0x1000),
            controls_key(120.0, "Other", "Mono2", 1.5, 0x1000),
            controls_key(120.0, "Other", "Mono2", 1.5, 0x2000),
        ];
        for (index, changed) in changed_keys.iter().cloned().enumerate() {
            let before = calls;
            let layout = cache
                .layout(changed.clone(), |text, mono, weight| {
                    calls += 1;
                    controls_measure(text, mono, weight)
                })
                .clone();
            assert!(calls > before, "changed key {index} must reshape");
            assert_eq!(cache.rebuild_count(), index + 2);
            assert_eq!(layout.intro_lines.join(" "), CONTROLS_INTRO);
            assert_eq!(layout.rows.len(), CONTROLS_ROWS.len());
            if index == 0 {
                assert!(
                    layout.intro_lines.len() > first.intro_lines.len(),
                    "narrower width must preserve the tighter wrapping"
                );
            }
            // Repeating the changed key is hot.
            let after = calls;
            let repeat = cache.layout(changed, |text, mono, weight| {
                calls += 1;
                controls_measure(text, mono, weight)
            });
            assert_eq!(repeat, &layout);
            assert_eq!(calls, after);
            assert_eq!(cache.rebuild_count(), index + 2);
        }

        // The cache retains only the last layout: returning to the original
        // key rebuilds it rather than growing an unbounded key map.
        let before = calls;
        let original = cache
            .layout(key, |text, mono, weight| {
                calls += 1;
                controls_measure(text, mono, weight)
            })
            .clone();
        assert!(calls > before);
        assert_eq!(cache.rebuild_count(), changed_keys.len() + 2);
        assert_eq!(original, first);
    }

    #[test]
    fn controls_key_rows_fit_inside_docked_inspector_card() {
        // Docked 248px panel: content 222px, card inner 200px. The longest
        // key cluster is Ctrl+Shift+Z; its label column must retain room for
        // at least a wrapped word and never negative width.
        let inner_w = 200.0_f32;
        let key_widths = ["Ctrl", "Shift", "Z"]
            .iter()
            .map(|key| measure(key) + 12.0)
            .sum::<f32>()
            + 8.0;
        let label_w = (inner_w - key_widths - 8.0).max(48.0);
        assert!(label_w > 48.0, "key cluster leaves label room: {label_w}");
        let lines = wrap_measured("Redo", label_w, measure);
        assert_eq!(lines, vec!["Redo"]);
        // Every short control label wraps inside that column.
        for label in [
            "Pen, eraser, capture",
            "Select tool",
            "Fit view",
            "Cancel or close",
            "Delete selection or wire",
        ] {
            for line in wrap_measured(label, label_w, measure) {
                assert!(measure(&line) <= label_w + 0.01, "{line:?}");
            }
        }
    }
}
