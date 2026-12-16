//! GPUI element rendering for node cards and their glossy jack ports.
//!
//! Cards are real GPUI elements (not painted pixels) so text stays crisp,
//! hover/press states are native and `img` can display decoded thumbnails of
//! the images embedded in the graph.

use std::sync::Arc;

use gpui::prelude::{FluentBuilder as _, *};
use gpui::{
    AnyElement, BoxShadow, Context, FontWeight, IntoElement, MouseButton, ObjectFit, RenderImage,
    div, img, point, px, rgb,
};

use crate::editor::Editor;
use crate::editor::geometry::{HEADER_H, PortSide, port_hit_radius, port_visual_radius};
use crate::editor::model;
use crate::editor::theme;
use crate::graph::{NodeId, NodeKind};
use crate::skin;

/// Everything needed to paint one node card for the current frame.
pub(super) struct CardSpec<'a> {
    pub index: usize,
    pub node_id: NodeId,
    pub kind: NodeKind,
    /// Already trimmed / placeholder-aware title.
    pub title: &'a str,
    pub title_empty: bool,
    /// Collapsed one-line body preview.
    pub preview: &'a str,
    pub body_lines: usize,
    pub body_chars: usize,
    pub image_count: usize,
    pub thumbnail: Option<Arc<RenderImage>>,
    /// `(x, y, w, h)` in canvas-local screen pixels.
    pub screen: (f32, f32, f32, f32),
    pub zoom: f32,
    pub selected: bool,
    pub dragging: bool,
    /// `false` in Draw mode: the card stays visible but registers no hitbox,
    /// hover style, grab cursor or press handler, so the pen draws straight
    /// across it without moving or selecting the node.
    pub interactive: bool,
}

fn kind_letter(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Function => "F",
        NodeKind::System => "S",
        NodeKind::Note => "N",
    }
}

pub(super) fn render_node_card(spec: CardSpec, cx: &mut Context<Editor>) -> AnyElement {
    let (x, y, w, h) = spec.screen;
    let z = spec.zoom;
    // Typography stops shrinking before the card itself does, so titles stay
    // readable even when the whole starter graph is fitted on screen.
    let fs = z.clamp(0.86, 1.28);
    let show_detail = z >= 0.72;
    let vkind = model::visual_kind(spec.kind);
    let palette = theme::kind_palette(vkind);
    let radius = (10.0 * z).max(7.0);
    let node_id = spec.node_id;

    // Outer drop shadow + accent halo when selected.
    let mut shadows = vec![BoxShadow {
        color: theme::alpha(0x000000, 0.46),
        offset: point(px(0.0), px((5.0 * z).max(2.5))),
        blur_radius: px((15.0 * z).max(7.0)),
        spread_radius: px(0.0),
    }];
    if spec.selected {
        shadows.push(BoxShadow {
            color: theme::alpha(palette.accent, 0.58),
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(15.0),
            spread_radius: px(1.5),
        });
        shadows.push(BoxShadow {
            color: theme::alpha(theme::tint(palette.accent, 0.45), 0.9),
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(3.0),
            spread_radius: px(0.5),
        });
    } else if spec.dragging {
        shadows.push(BoxShadow {
            color: theme::alpha(0x000000, 0.5),
            offset: point(px(0.0), px(4.0)),
            blur_radius: px(20.0),
            spread_radius: px(2.0),
        });
    }

    let resting_border = if spec.selected {
        theme::alpha(theme::tint(palette.accent, 0.52), 0.98)
    } else {
        theme::alpha(palette.border, 0.95)
    };

    // ---- Header band ------------------------------------------------------
    let header_h = (HEADER_H * z).max(19.0);
    let badge = div()
        .flex_none()
        .size(px((15.5 * fs).max(13.0)))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px((4.5 * z).max(3.0)))
        .bg(theme::alpha(theme::shade(skin::DEEP, 0.2), 0.86))
        .border_1()
        .border_color(theme::alpha(theme::tint(palette.accent, 0.5), 0.55))
        .text_color(rgb(palette.accent_soft))
        .text_size(px(9.5 * fs))
        .font_weight(FontWeight::BOLD)
        .child(kind_letter(spec.kind));

    let header = div()
        .flex_none()
        .w_full()
        .h(px(header_h))
        .flex()
        .flex_row()
        .items_center()
        .gap(px((6.0 * fs).max(4.0)))
        .px(px((8.0 * z).max(6.0)))
        .bg(theme::vgrad(
            rgb(palette.header_top),
            rgb(palette.header_bottom),
        ))
        .border_b(px(1.0))
        .border_color(theme::alpha(theme::shade(skin::DEEP, 0.45), 0.55))
        .child(badge)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(9.8 * fs))
                .font_weight(FontWeight::BOLD)
                .text_color(palette.header_ink)
                .whitespace_nowrap()
                .child(spec.kind.label().to_uppercase()),
        )
        .when(spec.image_count > 0, |row| {
            row.child(
                div()
                    .flex_none()
                    .px(px((5.0 * z).max(4.0)))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(theme::alpha(theme::shade(skin::DEEP, 0.3), 0.82))
                    .text_size(px((8.6 * fs).max(8.0)))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(palette.accent_soft))
                    .whitespace_nowrap()
                    .child(format!("{} IMG", spec.image_count)),
            )
        });

    // ---- Body -------------------------------------------------------------
    // GPUI/Taffy mis-measures percentage-width text nested in padded flex
    // columns, so every text block gets the exact pixel width available to it.
    let pad_x = (10.0 * z).max(7.0);
    let gap_x = (8.0 * z).max(5.0);
    let tsize = (46.0 * z).max(30.0);
    let has_thumb = spec.image_count > 0;
    let inner_w = (w - 2.0 - 2.0 * pad_x).max(40.0);
    let text_w = if has_thumb {
        (inner_w - tsize - gap_x).max(24.0)
    } else {
        inner_w
    };

    let title_color = if spec.title_empty {
        theme::alpha(skin::PAPER, 0.55)
    } else {
        theme::alpha(skin::PAPER, 0.98)
    };
    // Text is wrapped and ellipsized with character budgets rather than
    // GPUI's soft-wrap / `line_clamp`, which mis-measures wrapped text inside
    // nested flex cards. Every rendered line is a nowrap single-line div, so
    // nothing can ever be clipped mid-word.
    let title_font = 13.6 * fs;
    let title_budget = ((text_w / (title_font * 0.58)).floor() as usize).max(6);
    let title_lines: Vec<String> = if show_detail {
        vec![model::ellipsize(spec.title, title_budget)]
    } else {
        model::wrap_chars(spec.title, title_budget, 2)
    };
    let title_el = div()
        .w(px(text_w))
        .flex()
        .flex_col()
        .children(title_lines.into_iter().map(|line| {
            div()
                .w(px(text_w))
                .whitespace_nowrap()
                .text_size(px(title_font))
                .font_weight(FontWeight::BOLD)
                .line_height(px(title_font * 1.22))
                .text_color(title_color)
                .child(line)
        }));

    let preview_font = 10.8 * fs;
    let preview_budget = ((text_w / (preview_font * 0.52)).floor() as usize).max(8);
    let preview_empty = spec.preview.is_empty();
    let preview_source: &str = if preview_empty {
        "No description yet — add one in the inspector."
    } else {
        spec.preview
    };
    let preview_color = if preview_empty {
        theme::alpha(skin::MUTED, 0.62)
    } else {
        theme::alpha(skin::MUTED, 0.95)
    };
    let preview_el = div().w(px(text_w)).flex().flex_col().children(
        model::wrap_chars(preview_source, preview_budget, 2)
            .into_iter()
            .map(move |line| {
                div()
                    .w(px(text_w))
                    .whitespace_nowrap()
                    .text_size(px(preview_font))
                    .line_height(px(preview_font * 1.32))
                    .text_color(preview_color)
                    .child(line)
            }),
    );

    let meta_el = div()
        .mt_auto()
        .w(px(text_w))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .pt(px(2.0))
        .text_size(px((9.4 * fs).max(8.5)))
        .text_color(theme::alpha(skin::MUTED, 0.6))
        .whitespace_nowrap()
        .child(if spec.body_chars == 0 {
            String::new()
        } else {
            format!("{} ln · {} ch", spec.body_lines, spec.body_chars)
        })
        .child(if spec.image_count > 0 {
            model::plural_images(spec.image_count)
        } else {
            String::new()
        });

    let text_col = div()
        .flex_none()
        .w(px(text_w))
        .h_full()
        .flex()
        .flex_col()
        .gap(px((3.0 * z).max(2.0)))
        .child(title_el)
        .when(show_detail, |col| col.child(preview_el))
        .when(show_detail, |col| col.child(meta_el));

    let body = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_row()
        .gap(px(gap_x))
        .px(px(pad_x))
        .pt(px((7.0 * z).max(4.0)))
        .pb(px((6.0 * z).max(4.0)))
        .overflow_hidden()
        .child(text_col)
        .when(has_thumb, |row| {
            let thumb_box = div()
                .flex_none()
                .w(px(tsize))
                .h(px(tsize))
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .rounded(px((7.0 * z).max(4.0)))
                .border_1()
                .border_color(theme::alpha(theme::tint(palette.accent, 0.35), 0.75))
                .bg(theme::alpha(theme::shade(skin::DEEP, 0.1), 0.7))
                .shadow(vec![BoxShadow {
                    color: theme::alpha(0x000000, 0.45),
                    offset: point(px(0.0), px(1.5)),
                    blur_radius: px(4.0),
                    spread_radius: px(0.0),
                }]);
            let thumb_box = match spec.thumbnail {
                Some(thumb) => thumb_box.child(
                    img(thumb)
                        .size_full()
                        .object_fit(ObjectFit::Cover)
                        .rounded(px((6.0 * z).max(3.5))),
                ),
                None => thumb_box.child(
                    div()
                        .text_size(px((8.5 * fs).max(8.0)))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::alpha(skin::MUTED, 0.8))
                        .child("IMG"),
                ),
            };
            row.child(thumb_box)
        });

    let base = div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded(px(radius))
        .bg(theme::vgrad(
            rgb(palette.body_top),
            rgb(palette.body_bottom),
        ))
        .border_1()
        .border_color(resting_border)
        .shadow(shadows);

    let selected = spec.selected;
    let card = base.child(header).child(body);
    if spec.interactive {
        card.id(("node-card", spec.index))
            .when(spec.dragging, |c| c.cursor_grabbing())
            .when(!spec.dragging, |c| c.cursor_grab())
            .hover(move |style| {
                if selected {
                    style
                } else {
                    style
                        .border_color(theme::alpha(palette.border_hover, 0.98))
                        .shadow(vec![
                            BoxShadow {
                                color: theme::alpha(0x000000, 0.46),
                                offset: point(px(0.0), px((5.0 * z).max(2.5))),
                                blur_radius: px((15.0 * z).max(7.0)),
                                spread_radius: px(0.0),
                            },
                            BoxShadow {
                                color: theme::alpha(palette.accent, 0.30),
                                offset: point(px(0.0), px(0.0)),
                                blur_radius: px(12.0),
                                spread_radius: px(0.5),
                            },
                        ])
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev, window, cx| {
                    cx.stop_propagation();
                    this.begin_node_press(node_id, ev, window, cx);
                }),
            )
            .into_any_element()
    } else {
        card.into_any_element()
    }
}

/// Visual state flags for one jack.
#[derive(Clone, Copy, Default)]
pub(super) struct PortFlags {
    pub hovered: bool,
    pub source: bool,
    pub ready: bool,
    pub invalid: bool,
    pub dimmed: bool,
}

pub(super) struct PortSpec {
    pub index: usize,
    pub node_id: NodeId,
    pub side: PortSide,
    /// Canvas-local screen position of the jack centre.
    pub center: (f32, f32),
    pub zoom: f32,
    pub accent: u32,
    pub flags: PortFlags,
    /// `false` in Draw mode: ports stay visible but take no pointer hits.
    pub interactive: bool,
}

pub(super) fn render_port(spec: PortSpec, cx: &mut Context<Editor>) -> AnyElement {
    let z = spec.zoom;
    let base_vis = port_visual_radius(z);
    let highlighted =
        spec.flags.hovered || spec.flags.source || spec.flags.ready || spec.flags.invalid;
    let vis = if spec.flags.hovered || spec.flags.source {
        base_vis * 1.22
    } else if spec.flags.ready {
        base_vis * 1.12
    } else {
        base_vis
    };
    let hit = port_hit_radius(z).max(vis + 6.0);
    let (cx_pos, cy_pos) = spec.center;
    let danger = spec.flags.invalid;
    let accent = if danger { theme::DANGER } else { spec.accent };
    let ring = if danger {
        theme::tint(accent, 0.28)
    } else if highlighted {
        theme::tint(accent, 0.62)
    } else {
        theme::tint(accent, 0.26)
    };
    let is_input = spec.side == PortSide::Input;
    let node_id = spec.node_id;
    let side = spec.side;
    let id_name = match side {
        PortSide::Input => "port-in",
        PortSide::Output => "port-out",
    };

    // Inner contact: outputs are bright pins, inputs are dark sockets that
    // light up when they can accept the pending wire.
    let contact_color = if is_input {
        if danger {
            theme::alpha(theme::DANGER, 0.95)
        } else if spec.flags.ready || spec.flags.hovered {
            theme::alpha(theme::tint(accent, 0.35), 0.95)
        } else {
            theme::alpha(theme::shade(skin::DEEP, 0.55), 0.96)
        }
    } else if spec.flags.source {
        theme::alpha(0xFFFFFF, 0.98)
    } else {
        theme::alpha(theme::tint(skin::PAPER, 0.3), 0.95)
    };

    let contact_size = if is_input { vis * 0.66 } else { vis * 0.74 };
    let contact = div()
        .size(px(contact_size))
        .rounded_full()
        .bg(contact_color)
        .when(
            is_input && (spec.flags.ready || spec.flags.hovered) && !danger,
            |c| {
                c.shadow(vec![BoxShadow {
                    color: theme::alpha(accent, 0.9),
                    offset: point(px(0.0), px(0.0)),
                    blur_radius: px(5.0),
                    spread_radius: px(0.5),
                }])
            },
        );

    let glow = if highlighted {
        vec![
            BoxShadow {
                color: theme::alpha(accent, 0.85),
                offset: point(px(0.0), px(0.0)),
                blur_radius: px(if spec.flags.hovered { 11.0 } else { 8.0 }),
                spread_radius: px(if spec.flags.hovered { 1.6 } else { 0.8 }),
            },
            BoxShadow {
                color: theme::alpha(0x000000, 0.5),
                offset: point(px(0.0), px(1.2)),
                blur_radius: px(2.5),
                spread_radius: px(0.0),
            },
        ]
    } else {
        vec![BoxShadow {
            color: theme::alpha(0x000000, 0.5),
            offset: point(px(0.0), px(1.2)),
            blur_radius: px(2.5),
            spread_radius: px(0.0),
        }]
    };

    let jack = div()
        .size(px(vis * 2.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(theme::vgrad(
            rgb(theme::tint(accent, 0.58)),
            rgb(theme::shade(accent, 0.08)),
        ))
        .border_1()
        .border_color(rgb(ring))
        .shadow(glow)
        .child(contact);

    let base = div()
        .absolute()
        .left(px(cx_pos - hit))
        .top(px(cy_pos - hit))
        .size(px(hit * 2.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .when(spec.flags.dimmed, |d| d.opacity(0.5));

    let port = base.child(jack);
    if spec.interactive {
        port.id((id_name, spec.index))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev, window, cx| {
                    cx.stop_propagation();
                    window.focus(&this.focus_handle);
                    match side {
                        PortSide::Input => this.on_input_port_pressed(node_id, ev, window, cx),
                        PortSide::Output => this.on_output_port_pressed(node_id, ev, window, cx),
                    }
                }),
            )
            .into_any_element()
    } else {
        port.into_any_element()
    }
}
