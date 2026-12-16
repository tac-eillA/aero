//! Context-sensitive inspector panel for the graph editor.
//!
//! The inspector lives on the right-hand side of [`Editor`] and shows either
//! the selected node (title, multi-line description, image attachments), the
//! selected wire (its endpoints and a disconnect action), or a compact graph
//! overview with quick guidance.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, Background, BoxShadow, ClickEvent, Context, Div, FontWeight, Hsla, IntoElement,
    ObjectFit, RenderImage, div, img, linear_color_stop, linear_gradient, point, px, rgb,
};
use gpui_component::input::Input;

use crate::editor::ink::{self, EraseMode};
use crate::editor::model;
use crate::editor::theme;
use crate::editor::{DrawTool, Editor, INSPECTOR_WIDTH, Selection, Tool};
use crate::graph::{EdgeId, ImageId, NodeId};
use crate::skin::{self, Tone};

const TITLE_INPUT_H: f32 = 30.0;
const BODY_INPUT_H: f32 = 124.0;
/// Width available to the scrolling content column (panel border excluded).
const BODY_W: f32 = INSPECTOR_WIDTH - 2.0;
/// Inner width of the inspector content (left padding 10px, right padding
/// 14px reserving a lane for the always-visible scrollbar track).
const CONTENT_W: f32 = BODY_W - 24.0;
/// Inner width of an attached-image card (card border 2px + 6px padding each
/// side, minus the 52px thumb and 7px gap).
const IMAGE_TEXT_W: f32 = CONTENT_W - 14.0 - 52.0 - 7.0;

impl Editor {
    /// Render the full inspector column.
    pub(super) fn render_inspector(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // Drop a selection that vanished (defensive; mutations already do this).
        self.selection = self.valid_selection();

        let in_draw = self.tool == Tool::Draw;
        let stroke_count = self.graph.strokes().len();
        let (led_color, mode, detail) = if in_draw {
            // "INK" keeps the header short enough for its 238px rail at every
            // window size (SKETCH + "0 STROKES" collided).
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
                        (
                            model::kind_accent(node.kind),
                            "NODE",
                            format!("#{:02}", idx + 1),
                        )
                    }
                    None => (skin::STEEL, "NODE", "—".to_string()),
                },
                Selection::Edge(_) => (skin::AQUA, "WIRE", "LINK".to_string()),
                Selection::None => (
                    skin::LIME,
                    "GRAPH",
                    format!("{} NODES", self.graph.node_count()),
                ),
            }
        };

        let header = skin::well()
            .flex_none()
            .mx(px(8.0))
            .mt(px(8.0))
            .h(px(30.0))
            .px(px(9.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(skin::led(led_color))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::lcd_text()))
                            .child("INSPECTOR"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme::alpha(skin::MUTED, 0.75))
                            .child("//"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(skin::PAPER))
                            .child(mode),
                    ),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::alpha(skin::MUTED, 0.85))
                    .whitespace_nowrap()
                    .child(detail),
            );

        // Draw mode replaces the inspector with the stylus palette so the
        // canvas stays fully usable and the controls have room to be
        // finger/stylus-sized.
        let (content, footer) = if in_draw {
            (self.inspector_sketch(cx), None)
        } else {
            match self.selection {
                Selection::Node(id) => (
                    self.inspector_node(id, cx),
                    self.inspector_node_footer(id, cx),
                ),
                Selection::Edge(id) => (
                    self.inspector_edge(id, cx),
                    self.inspector_edge_footer(id, cx),
                ),
                Selection::None => (self.inspector_overview(cx), None),
            }
        };

        let overflow = self.inspector_scroll_overflow;
        let scroll = self.inspector_scroll.clone();
        let measure_entity = cx.entity();
        let mut body = div()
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
        // Keep the scrollbar (and its rail) in an explicitly positioned
        // overlay: as a direct block child its auto static position lands
        // below the content and inflates the measured scroll extent.
        let mut overlay = div().absolute().inset_0();
        if overflow {
            // Dark rail behind the scrollbar so the pale thumb stays legible
            // on the silver panel; it is a plain div and never takes hits.
            overlay = overlay.child(
                div()
                    .absolute()
                    .top(px(4.0))
                    .bottom(px(4.0))
                    .right(px(4.0))
                    .w(px(8.0))
                    .rounded_full()
                    .bg(theme::alpha(skin::DEEP, 0.16)),
            );
        }
        overlay = overlay.child(
            gpui_component::scroll::Scrollbar::vertical(&self.inspector_scroll)
                .scrollbar_show(gpui_component::scroll::ScrollbarShow::Always),
        );
        body = body.child(overlay);

        let mut panel = skin::panel()
            .flex_none()
            .w(px(INSPECTOR_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(header)
            .child(body);
        if let Some(footer) = footer {
            panel = panel.child(footer);
        }
        panel.into_any_element()
    }

    // ---------------------------------------------------------------------
    // Node inspector
    // ---------------------------------------------------------------------

    fn inspector_node(&mut self, node_id: NodeId, cx: &mut Context<Self>) -> AnyElement {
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
        let vkind = model::visual_kind(kind);
        let palette = theme::kind_palette(vkind);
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
            .h(px(24.0))
            .px(px(9.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme::alpha(theme::shade(skin::DEEP, 0.4), 0.55))
            .bg(theme::vgrad(
                rgb(palette.header_top),
                rgb(palette.header_bottom),
            ))
            .shadow(vec![BoxShadow {
                color: theme::alpha(theme::shade(skin::DEEP, 0.4), 0.4),
                offset: point(px(0.0), px(1.5)),
                blur_radius: px(3.0),
                spread_radius: px(0.0),
            }])
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(15.0))
                    .rounded(px(4.0))
                    .bg(theme::alpha(theme::shade(skin::DEEP, 0.2), 0.86))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(palette.accent_soft))
                    .child(kind_letter(kind)),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(palette.header_ink)
                    .child(kind.label().to_uppercase()),
            );

        let deps_text = format!(
            "{} prerequisite{} · {} dependent{}",
            prerequisites,
            if prerequisites == 1 { "" } else { "s" },
            dependents,
            if dependents == 1 { "" } else { "s" }
        );

        let badge_row = div()
            .flex_none()
            .w(px(CONTENT_W))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(badge)
            .child(
                div()
                    .text_size(px(10.2))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::ink_soft()))
                    .whitespace_nowrap()
                    .child(format!("#{:02}", index + 1)),
            );

        let title_field = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .w(px(CONTENT_W))
            .child(skin::label("Title"))
            .child(
                Input::new(&self.title_input)
                    .w_full()
                    .h(px(TITLE_INPUT_H))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(theme::alpha(skin::EDGE, 0.95)),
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
            .gap(px(3.0))
            .w(px(CONTENT_W))
            .child(skin::label("Description"))
            .child(
                Input::new(&self.body_input)
                    .w_full()
                    .h(px(BODY_INPUT_H))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(theme::alpha(skin::EDGE, 0.95)),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::ink_muted()))
                    .child(format!(
                        "{body_chars} characters · {body_lines} lines · edits save live"
                    )),
            );

        // ---- Images section -------------------------------------------------
        let mut images_section = div()
            .flex_none()
            .w(px(CONTENT_W))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(skin::label("Images"))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::ink_muted()))
                            .child(format!("{image_count} ATTACHED")),
                    ),
            );

        if image_rows.is_empty() {
            images_section = images_section.child(
                skin::well()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .px(px(9.0))
                    .py(px(7.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(skin::PAPER))
                            .child("No images yet"),
                    )
                    .child(
                        div()
                            .text_size(px(10.2))
                            .line_height(px(13.5))
                            .text_color(theme::alpha(skin::MUTED, 0.95))
                            .child("PNG, JPEG or WebP · up to 20 MB. Embedded in the graph."),
                    ),
            );
        } else {
            for (row_index, (image_id, name, meta, thumb)) in image_rows.into_iter().enumerate() {
                let thumb_box = div()
                    .flex_none()
                    .w(px(52.0))
                    .h(px(40.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(theme::alpha(skin::AQUA, 0.38))
                    .bg(theme::alpha(theme::shade(skin::DEEP, 0.15), 0.75));
                let thumb_box = match thumb {
                    Some(handle) => thumb_box.child(
                        img(handle)
                            .size_full()
                            .object_fit(ObjectFit::Cover)
                            .rounded(px(4.0)),
                    ),
                    None => thumb_box.child(
                        div()
                            .text_size(px(8.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::alpha(skin::MUTED, 0.85))
                            .child("PREVIEW"),
                    ),
                };

                images_section = images_section.child(
                    skin::well()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .p(px(6.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.0))
                                .overflow_hidden()
                                .child(thumb_box)
                                // Explicit width: inside the scrolling panel a
                                // flex_1 text column with siblings can over-measure,
                                // so the file name column gets a fixed 143px
                                // (202px inner − 52px thumb − 7px gap).
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(IMAGE_TEXT_W))
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .w_full()
                                                .whitespace_nowrap()
                                                .text_size(px(11.3))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(skin::PAPER))
                                                .child(model::ellipsize(&name, 22)),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .whitespace_nowrap()
                                                .text_size(px(9.8))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme::alpha(skin::MUTED, 0.95))
                                                .child(model::ellipsize(&meta, 27)),
                                        ),
                                ),
                        )
                        .child(
                            skin::button(
                                ("aero-detach-image", row_index),
                                "Remove image",
                                Tone::Danger,
                            )
                            .w_full()
                            .on_click(cx.listener(
                                move |this, _: &ClickEvent, window, cx| {
                                    this.detach_image(node_id, image_id, window, cx);
                                },
                            )),
                        ),
                );
            }
        }

        let attach_label = if self.pending_pick.is_some() {
            "Picker open…"
        } else {
            "+ Attach image…"
        };
        images_section = images_section.child(
            skin::button("aero-attach-image", attach_label, Tone::Silver)
                .w_full()
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.pick_and_attach_images(cx);
                })),
        );

        let mut column = div()
            .flex_none()
            .w(px(BODY_W))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .pl(px(10.0))
            .pr(px(14.0))
            .pt(px(9.0))
            .pb(px(10.0))
            .child(badge_row)
            .child(
                div()
                    .text_size(px(10.3))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::ink_soft()))
                    .child(deps_text),
            )
            .child(title_field)
            .child(body_field);

        if let Some(error) = error {
            column = column.child(
                skin::well()
                    .flex_none()
                    .w(px(CONTENT_W))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .px(px(9.0))
                    .py(px(7.0))
                    .border_1()
                    .border_color(theme::alpha(theme::DANGER, 0.85))
                    .child(
                        div()
                            .w_full()
                            .text_size(px(11.3))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::tint(theme::DANGER, 0.25)))
                            .child("That file couldn't be attached"),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_size(px(10.2))
                            .line_height(px(13.5))
                            .text_color(theme::alpha(skin::PAPER, 0.9))
                            .child(error),
                    ),
            );
        }

        column.child(images_section).into_any_element()
    }

    fn inspector_node_footer(
        &mut self,
        node_id: NodeId,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        Some(
            footer_bar()
                .child(
                    skin::button("aero-delete-node", "Delete node", Tone::Danger)
                        .w_full()
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.delete_node(node_id, window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    // ---------------------------------------------------------------------
    // Edge inspector
    // ---------------------------------------------------------------------

    fn inspector_edge(&mut self, edge_id: EdgeId, cx: &mut Context<Self>) -> AnyElement {
        let Some(edge) = self.graph.edge(edge_id).cloned() else {
            return div().into_any_element();
        };
        let from = self
            .graph
            .node(edge.from)
            .map(|n| (model::display_title(n), n.kind, n.title.trim().is_empty()));
        let to = self
            .graph
            .node(edge.to)
            .map(|n| (model::display_title(n), n.kind, n.title.trim().is_empty()));

        let (from_name, from_kind) = from
            .map(|(name, kind, _)| (name, kind))
            .unwrap_or_else(|| ("Removed node".to_string(), crate::graph::NodeKind::Function));
        let (to_name, to_kind) = to
            .map(|(name, kind, _)| (name, kind))
            .unwrap_or_else(|| ("Removed node".to_string(), crate::graph::NodeKind::Function));
        let from_accent = model::kind_accent(from_kind);
        let to_accent = model::kind_accent(to_kind);
        let short_id: String = edge.id.to_string().chars().take(8).collect();

        let endpoint = |caption: &'static str, name: String, accent: u32| {
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .child(skin::led(accent))
                        .child(
                            div()
                                .text_size(px(9.6))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme::alpha(skin::MUTED, 0.92))
                                .child(caption),
                        ),
                )
                .child(div().w_full().flex().flex_col().children(
                    model::wrap_chars(&name, 24, 2).into_iter().map(|line| {
                        div()
                            .w_full()
                            .whitespace_nowrap()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::BOLD)
                            .line_height(px(16.0))
                            .text_color(rgb(skin::PAPER))
                            .child(line)
                    }),
                ))
        };

        let wire_card = skin::well()
            .flex_none()
            .w(px(CONTENT_W))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(9.0))
            .child(endpoint(
                "PREREQUISITE · BUILT FIRST",
                from_name.clone(),
                from_accent,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(skin::AQUA))
                            .child("↓ feeds"),
                    )
                    .child(div().flex_1().h(px(1.0)).bg(theme::alpha(skin::AQUA, 0.28))),
            )
            .child(endpoint(
                "DEPENDENT · BUILT AFTER",
                to_name.clone(),
                to_accent,
            ));

        let explanation = div()
            .flex_none()
            .w(px(CONTENT_W))
            .text_size(px(11.3))
            .line_height(px(15.0))
            .text_color(rgb(theme::ink_soft()))
            .child(format!(
                "“{to_name}” is built after “{from_name}”. Disconnecting removes only this wire — both nodes and their images stay on the canvas."
            ));

        let meta = div()
            .flex_none()
            .w(px(CONTENT_W))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(skin::label("Wire"))
            .child(
                div()
                    .text_size(px(10.2))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme::ink_muted()))
                    .child(format!("id {short_id}")),
            );

        let _ = cx;
        div()
            .flex_none()
            .w(px(BODY_W))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pl(px(10.0))
            .pr(px(14.0))
            .pt(px(9.0))
            .pb(px(10.0))
            .child(skin::label("Connection"))
            .child(wire_card)
            .child(explanation)
            .child(meta)
            .into_any_element()
    }

    fn inspector_edge_footer(
        &mut self,
        edge_id: EdgeId,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        Some(
            footer_bar()
                .child(
                    skin::button("aero-disconnect-wire", "Disconnect wire", Tone::Danger)
                        .w_full()
                        .on_click(cx.listener(move |_this, _: &ClickEvent, window, cx| {
                            window.focus(&_this.focus_handle);
                            _this.disconnect_edge(edge_id, window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    // ---------------------------------------------------------------------
    // Overview (nothing selected)
    // ---------------------------------------------------------------------

    fn inspector_overview(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let nodes = self.graph.node_count();
        let wires = self.graph.edge_count();
        let images = self.graph.image_count();
        let stroke_count = self.graph.strokes().len();
        let pen_color = self.pen_color;
        let instruction = self
            .graph
            .build_instruction()
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));

        let stats = div()
            .flex_none()
            .w(px(CONTENT_W))
            .flex()
            .flex_row()
            .gap(px(6.0))
            .child(stat_tile(nodes, "NODES", skin::AQUA))
            .child(stat_tile(wires, "WIRES", skin::LIME))
            .child(stat_tile(images, "IMAGES", skin::VIOLET));

        let (instr_led, instr_title, instr_detail) = match instruction {
            Some(text) => (skin::LIME, "Build instruction attached".to_string(), text),
            None => (
                skin::STEEL,
                "No build instruction".to_string(),
                "Optional — the graph still compiles without one.".to_string(),
            ),
        };
        // Text blocks are direct `flex_1().min_w_0()` children of flex rows
        // (the same shape as the tip rows below). Nested percentage-width
        // columns inside the scrolling panel mis-measure their wrap width, so
        // this flatter structure keeps wrapping exact.
        let instruction_card = skin::well()
            .flex_none()
            .w(px(CONTENT_W))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(9.0))
            .py(px(7.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .child(skin::led(instr_led))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.3))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(skin::PAPER))
                            .child(instr_title),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_start()
                    .child(div().flex_none().w(px(15.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(10.0))
                            .line_height(px(13.0))
                            .text_color(theme::alpha(skin::MUTED, 0.95))
                            .child(instr_detail),
                    ),
            );

        let tip = |text: &'static str| {
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_none()
                        .mt(px(5.0))
                        .size(px(4.5))
                        .rounded_full()
                        .bg(rgb(skin::AQUA)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(10.8))
                        .line_height(px(14.8))
                        .text_color(theme::alpha(skin::PAPER, 0.88))
                        .child(text),
                )
        };

        let guide = skin::well()
            .flex_none()
            .w(px(CONTENT_W))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .px(px(9.0))
            .py(px(8.0))
            .child(tip("Click a node to edit its title, text and images."))
            .child(tip(
                "Drag nodes to rearrange them; drag empty space to pan.",
            ))
            .child(tip(
                "Wire: click an output jack (right) then an input jack (left).",
            ))
            .child(tip(
                "Cut a wire: click it, then × Cut wire or press Delete.",
            ))
            .child(tip(
                "Wheel zooms around the pointer · Fit recentres the view.",
            ))
            .child(tip("Undo / Redo cover every edit (Ctrl+Z, Ctrl+Shift+Z)."))
            // When a sketch exists its card below already explains Draw and
            // the brief image, so the extra tip only appears on a blank graph
            // (keeps the overview inside the default-height inspector).
            .when(stroke_count == 0, |guide| {
                guide.child(tip(
                    "Draw or B: sketch with pen or eraser; ink joins the brief as an image.",
                ))
            });

        // Inline sketch status in normal (Select) mode too, so the fact that a
        // sketch exists and travels to the model brief is never hidden behind
        // colour or Draw mode alone.
        let sketch_card = (stroke_count > 0).then(|| {
            skin::well()
                .flex_none()
                .w(px(CONTENT_W))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .px(px(9.0))
                .py(px(7.0))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .child(skin::led(pen_color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(11.3))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(skin::PAPER))
                                .child(format!(
                                    "Sketch · {stroke_count} stroke{}",
                                    if stroke_count == 1 { "" } else { "s" }
                                )),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_start()
                        .child(div().flex_none().w(px(15.0)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(10.0))
                                .line_height(px(13.5))
                                .text_color(theme::alpha(skin::MUTED, 0.95))
                                .child("Joins the model brief as an image (drawing.png). Draw or B to edit."),
                        ),
                )
        });

        let footer_hint = div()
            .flex_none()
            .w(px(CONTENT_W))
            .text_size(px(10.3))
            .line_height(px(14.0))
            .text_color(rgb(theme::ink_soft()))
            .text_center()
            .child("When the map is ready, press Build to compile it into a workspace brief.");

        let _ = cx;
        div()
            .flex_none()
            .w(px(BODY_W))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pl(px(10.0))
            .pr(px(14.0))
            .pt(px(9.0))
            .pb(px(10.0))
            .child(stats)
            .children(sketch_card)
            .child(instruction_card)
            .child(skin::label("How to use"))
            .child(guide)
            .child(footer_hint)
            .into_any_element()
    }

    // ---------------------------------------------------------------------
    // Draw mode palette (shown in the inspector rail)
    // ---------------------------------------------------------------------

    fn inspector_sketch(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let stroke_count = self.graph.strokes().len();
        let draw_tool = self.draw_tool;
        let eraser_mode = self.eraser_mode;
        let pen_color = self.pen_color;
        let pen_width = self.pen_width;
        let pen_active = draw_tool == DrawTool::Pen;
        let eraser_active = draw_tool == DrawTool::Eraser;
        let capture_active = draw_tool == DrawTool::Capture;

        let heading = |title: &'static str, detail: String| {
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(skin::label(title))
                .child(
                    div()
                        .text_size(px(9.8))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::ink_soft()))
                        .whitespace_nowrap()
                        .child(detail),
                )
        };

        // ---- Tool: Pen / Eraser / Capture --------------------------------
        let tool_row = div()
            .w_full()
            .flex()
            .flex_row()
            .gap(px(6.0))
            .child(
                skin::button(
                    "aero-ink-pen",
                    "Pen",
                    if pen_active {
                        Tone::Active
                    } else {
                        Tone::Silver
                    },
                )
                .h(px(36.0))
                .px(px(3.0))
                .flex_1()
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.set_draw_tool(DrawTool::Pen, window, cx);
                })),
            )
            .child(
                skin::button(
                    "aero-ink-eraser",
                    "Eraser",
                    if eraser_active {
                        Tone::Active
                    } else {
                        Tone::Silver
                    },
                )
                .h(px(36.0))
                .px(px(3.0))
                .flex_1()
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.set_draw_tool(DrawTool::Eraser, window, cx);
                })),
            )
            .child(
                skin::button(
                    "aero-ink-capture",
                    "Capture",
                    if capture_active {
                        Tone::Active
                    } else {
                        Tone::Silver
                    },
                )
                .h(px(36.0))
                .px(px(3.0))
                .flex_1()
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.set_draw_tool(DrawTool::Capture, window, cx);
                })),
            );

        // ---- Eraser behaviour, named exactly as it works ------------------
        let mode_choice = |mode: EraseMode| {
            let selected = eraser_active && eraser_mode == mode;
            skin::button(
                (
                    "aero-eraser-mode",
                    match mode {
                        EraseMode::WholeStroke => 0usize,
                        EraseMode::Segment => 1usize,
                    },
                ),
                mode.label(),
                if selected { Tone::Active } else { Tone::Silver },
            )
            .h(px(32.0))
            .px(px(4.0))
            .flex_1()
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.set_eraser_mode(mode, window, cx);
            }))
        };
        let mode_row = div()
            .w_full()
            .flex()
            .flex_row()
            .gap(px(6.0))
            .child(mode_choice(EraseMode::WholeStroke))
            .child(mode_choice(EraseMode::Segment));
        let eraser_hint = div()
            .w_full()
            .text_size(px(10.1))
            .line_height(px(13.5))
            .text_color(rgb(theme::ink_soft()))
            .child(if capture_active {
                "Drag a rectangle — no ink. Double-tap inside to send."
            } else {
                eraser_mode.hint()
            });

        // ---- Colour swatches ---------------------------------------------
        let selected_name = ink::SWATCHES
            .iter()
            .find(|(color, _)| *color == pen_color)
            .map(|(_, name)| (*name).to_string())
            .unwrap_or_else(|| format!("{pen_color:06X}"));
        let colour_row = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .children(
                ink::SWATCHES
                    .iter()
                    .enumerate()
                    .map(|(index, (color, _name))| {
                        let color = *color;
                        let selected = pen_color == color;
                        div()
                            .id(("aero-swatch", index))
                            .flex_none()
                            .size(px(36.0))
                            .rounded(px(9.0))
                            .bg(rgb(color))
                            .border_2()
                            .border_color(if selected {
                                theme::alpha(skin::PAPER, 0.96)
                            } else {
                                theme::alpha(theme::shade(skin::DEEP, 0.15), 0.75)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .shadow(vec![BoxShadow {
                                color: if selected {
                                    theme::alpha(color, 0.62)
                                } else {
                                    theme::alpha(0x000000, 0.28)
                                },
                                offset: point(px(0.0), px(1.5)),
                                blur_radius: px(if selected { 8.0 } else { 3.0 }),
                                spread_radius: px(if selected { 1.0 } else { 0.0 }),
                            }])
                            .when(selected, |swatch| {
                                // A dark centre pin marks the chosen swatch so the
                                // selection never relies on colour alone.
                                swatch.child(
                                    div()
                                        .size(px(9.0))
                                        .rounded_full()
                                        .bg(theme::alpha(skin::DEEP, 0.88))
                                        .border_1()
                                        .border_color(theme::alpha(skin::PAPER, 0.66)),
                                )
                            })
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.set_pen_color(color, window, cx);
                            }))
                            .into_any_element()
                    }),
            );

        // ---- Widths -------------------------------------------------------
        let width_row = div().w_full().flex().flex_row().gap(px(6.0)).children(
            ink::WIDTHS
                .iter()
                .enumerate()
                .map(|(index, (width, name))| {
                    let width = *width;
                    let selected = (pen_width - width).abs() < 0.01;
                    skin::button(
                        ("aero-ink-width", index),
                        *name,
                        if selected { Tone::Active } else { Tone::Silver },
                    )
                    .h(px(34.0))
                    .px(px(4.0))
                    .flex_1()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.set_pen_width(width, window, cx);
                    }))
                    .into_any_element()
                }),
        );

        // ---- Inline status: accessible, text-first sketch status ----------
        let (status_led, status_title, status_detail) = if stroke_count > 0 {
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
                skin::STEEL,
                "Sketch · empty".to_string(),
                "Draw ink — it joins the model brief as an image (drawing.png).",
            )
        };
        let status = skin::well()
            .id("aero-sketch-status")
            .flex_none()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(9.0))
            .py(px(6.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.0))
                    .child(skin::led(status_led))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.3))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(skin::PAPER))
                            .child(status_title),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_start()
                    .child(div().flex_none().w(px(15.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(10.0))
                            .line_height(px(13.5))
                            .text_color(theme::alpha(skin::MUTED, 0.95))
                            .child(status_detail),
                    ),
            );

        // ---- Actions: undoable Clear + Done -------------------------------
        let actions = div()
            .w_full()
            .flex()
            .flex_row()
            .gap(px(6.0))
            .child(
                skin::button("aero-ink-clear", "Clear ink", Tone::Danger)
                    .h(px(36.0))
                    .px(px(6.0))
                    .flex_1()
                    .opacity(if stroke_count > 0 { 1.0 } else { 0.5 })
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.clear_ink(window, cx);
                    })),
            )
            .child(
                skin::button("aero-ink-done", "Done", Tone::Aqua)
                    .h(px(36.0))
                    .px(px(6.0))
                    .flex_1()
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        window.focus(&this.focus_handle);
                        this.exit_draw(window, cx);
                    })),
            );

        let key_hint = div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(1.0))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(theme::ink_soft()))
                    .whitespace_nowrap()
                    .child("B Pen · E Eraser · R Capture"),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(theme::ink_muted()))
                    .whitespace_nowrap()
                    .child("V Select · Esc exits · right-drag erases"),
            );

        // Compact vertical rhythm (no separate "Tool" heading, 6px gaps) so
        // the whole palette including Clear ink, Done and the key hints fits
        // without scrolling or clipping at 980x660.
        div()
            .flex_none()
            .w(px(BODY_W))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .pl(px(10.0))
            .pr(px(14.0))
            .pt(px(7.0))
            .pb(px(7.0))
            .child(tool_row)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(mode_row)
                    .child(eraser_hint),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(heading("Colour", selected_name))
                    .child(colour_row),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(heading(
                        "Width",
                        format!("{} units", pen_width.round() as i32),
                    ))
                    .child(width_row),
            )
            .child(status)
            .child(actions)
            .child(key_hint)
            .into_any_element()
    }
}

fn kind_letter(kind: crate::graph::NodeKind) -> &'static str {
    match kind {
        crate::graph::NodeKind::Function => "F",
        crate::graph::NodeKind::System => "S",
        crate::graph::NodeKind::Note => "N",
    }
}

fn footer_bar() -> Div {
    div()
        .flex_none()
        .w_full()
        .px(px(10.0))
        .pt(px(8.0))
        .pb(px(10.0))
        .border_t(px(1.0))
        .border_color(theme::alpha(skin::EDGE, 0.4))
}

fn stat_tile(value: usize, label: &'static str, accent: u32) -> Div {
    let bg: Background = linear_gradient(
        180.0,
        linear_color_stop(Hsla::from(rgb(skin::DEEP)), 0.0),
        linear_color_stop(Hsla::from(rgb(theme::lcd_bg())), 1.0),
    );
    skin::well()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(1.0))
        .py(px(7.0))
        .px(px(4.0))
        .bg(bg)
        .child(
            div()
                .text_size(px(20.0))
                .font_weight(FontWeight::BOLD)
                .line_height(px(22.0))
                .text_color(rgb(theme::tint(accent, 0.35)))
                .child(value.to_string()),
        )
        .child(
            div()
                .text_size(px(8.8))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::alpha(skin::MUTED, 0.92))
                .child(label),
        )
}
