//! GPUI element rendering for node cards and their ring ports.
//!
//! Cards are real GPUI elements (not painted pixels) so text stays crisp,
//! hover/press states are native and `img` can display decoded thumbnails of
//! the images embedded in the graph. Graphite Desk cards are neutral flat
//! surfaces: a 3px kind strip, a soft F/S/N badge, a readable title/preview/meta
//! stack that is budgeted per card height, and no gradients, gloss or glow.

use std::cell::RefCell;
use std::sync::Arc;

use gpui::prelude::{FluentBuilder as _, *};
use gpui::{
    AnyElement, BoxShadow, Context, FontWeight, IntoElement, MouseButton, ObjectFit, RenderImage,
    div, img, point, px, rgb,
};
use gpui_component::ActiveTheme as _;

use aero::design as d;

use crate::editor::Editor;
use crate::editor::geometry::{HEADER_H, PortSide, port_hit_radius, port_visual_radius};
use crate::editor::model;
use crate::editor::theme;
use crate::graph::{NodeId, NodeKind};

/// Measure one short monospaced run from the real font advances. Used only
/// for fixed header columns (badge/kind/image tag), never for ellipsis
/// fitting: overflowing text is shaped and truncated natively by GPUI's own
/// element in O(n) with cached glyph widths.
fn measure_mono_run(
    cx: &Context<Editor>,
    text: &str,
    size: f32,
    family: &gpui::SharedString,
) -> f32 {
    let font = gpui::font(family.clone());
    let text_system = cx.text_system();
    let font_id = text_system.resolve_font(&font);
    let mut width = 0.0_f32;
    for ch in text.chars() {
        width += match text_system.advance(font_id, px(size), ch) {
            Ok(advance) => f32::from(advance.width),
            Err(_) => size * 0.6,
        };
    }
    width
}

const MAX_MONO_TAG_CACHE: usize = 64;

/// Cache key for one measured header image tag: text system instance, mono
/// font family, exact zoom-derived font size and image count.
#[derive(Clone, PartialEq, Eq)]
struct MonoTagKey {
    text_system: usize,
    family: gpui::SharedString,
    size_bits: u32,
    image_count: usize,
}

impl MonoTagKey {
    fn new(text_system: usize, family: gpui::SharedString, size: f32, image_count: usize) -> Self {
        Self {
            text_system,
            family,
            size_bits: size.to_bits(),
            image_count,
        }
    }
}

#[derive(Default)]
struct MonoTagWidthCache {
    entries: Vec<(MonoTagKey, f32)>,
}

impl MonoTagWidthCache {
    fn get_or_measure(&mut self, key: MonoTagKey, measure: impl FnOnce() -> f32) -> f32 {
        if let Some((_, width)) = self.entries.iter().find(|(cached, _)| *cached == key) {
            return *width;
        }
        let width = measure();
        if self.entries.len() >= MAX_MONO_TAG_CACHE {
            self.entries.remove(0);
        }
        self.entries.push((key, width));
        width
    }
}

thread_local! {
    static MONO_TAG_WIDTHS: RefCell<MonoTagWidthCache> = RefCell::new(MonoTagWidthCache::default());
}

/// Exact mono tag width with glyph/zoom/token reuse: repeated cards and
/// repaints at the same zoom share one measurement, and the cache is bounded.
fn measured_tag_width(
    cx: &Context<Editor>,
    image_count: usize,
    text: &str,
    size: f32,
    family: &gpui::SharedString,
) -> f32 {
    let text_system = cx.text_system() as *const _ as usize;
    let key = MonoTagKey::new(text_system, family.clone(), size, image_count);
    MONO_TAG_WIDTHS.with(|cache| {
        cache
            .borrow_mut()
            .get_or_measure(key, || measure_mono_run(cx, text, size, family))
    })
}

/// Split the header row after the badge into explicit kind and image-tag
/// columns. The tag keeps its measured width when it fits, otherwise it takes
/// the remaining column and the kind word is omitted rather than overlapping.
fn header_columns(inner_w: f32, badge_w: f32, gap: f32, tag_measured: Option<f32>) -> (f32, f32) {
    let after_badge = (inner_w - badge_w - gap).max(0.0);
    match tag_measured {
        None => (after_badge, 0.0),
        Some(measured) => {
            let tag_w = measured.clamp(0.0, after_badge);
            if tag_w + gap < after_badge {
                (after_badge - tag_w - gap, tag_w)
            } else {
                (0.0, after_badge)
            }
        }
    }
}

const PREVIEW_PLACEHOLDER: &str = "No description yet — add one in the inspector.";

/// Prepared single-line card text for one frame. Text is only prepared when
/// visible; every line comes from a strictly bounded UTF-8-safe prefix and is
/// still ellipsized by GPUI's measured layout.
struct PreparedCardText {
    title_lines: Vec<String>,
    preview_lines: Option<Vec<String>>,
    preview_empty: bool,
}

#[cfg(test)]
thread_local! {
    static CARD_PREVIEW_PREP_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_card_preview_prep_calls() {
    CARD_PREVIEW_PREP_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
fn card_preview_prep_calls() -> usize {
    CARD_PREVIEW_PREP_CALLS.with(|c| c.get())
}

/// Enough source characters for a measured single line at any glyph width;
/// still strictly bounded and far below the 8 KiB title limit.
fn detailed_line_char_cap(text_w: f32, font: f32) -> usize {
    let conservative = if text_w.is_finite() && font.is_finite() && font > 0.0 {
        (text_w / (font * 0.25)).ceil() as usize
    } else {
        0
    };
    conservative
        .saturating_add(16)
        .clamp(32, model::CARD_TITLE_MAX_CHARS)
}

/// Enough source characters to fill `lines` word-wrapped budgets plus the
/// next word, so wrap_chars still detects truncation and adds its ellipsis.
fn wrap_source_char_cap(budget: usize, lines: usize) -> usize {
    budget
        .saturating_mul(lines)
        .saturating_add(budget)
        .saturating_add(16)
        .clamp(24, model::CARD_TITLE_MAX_CHARS)
}

fn prepare_card_text(
    title: &str,
    preview: &str,
    plan: &CardTextPlan,
    show_detail: bool,
    text_w: f32,
) -> PreparedCardText {
    let title_budget = ((text_w / (plan.title_font * 0.58)).floor() as usize).max(6);
    let title_lines = if show_detail {
        let cap = detailed_line_char_cap(text_w, plan.title_font);
        vec![model::bounded_inline_prefix(
            title,
            cap,
            (cap * 4).min(model::CARD_TITLE_MAX_BYTES),
            true,
        )]
    } else {
        let cap = wrap_source_char_cap(title_budget, plan.title_max_lines);
        let source = model::bounded_inline_prefix(
            title,
            cap,
            (cap * 4).min(model::CARD_TITLE_MAX_BYTES),
            true,
        );
        model::wrap_chars(&source, title_budget, plan.title_max_lines)
    };

    let (preview_lines, preview_empty) = if plan.preview_lines > 0 {
        #[cfg(test)]
        CARD_PREVIEW_PREP_CALLS.with(|c| c.set(c.get().saturating_add(1)));
        let empty = preview.is_empty();
        let raw = if empty { PREVIEW_PLACEHOLDER } else { preview };
        let preview_budget = ((text_w / (plan.preview_font * 0.52)).floor() as usize).max(8);
        let cap = wrap_source_char_cap(preview_budget, plan.preview_lines);
        let source = model::bounded_inline_prefix(
            raw,
            cap,
            (cap * 4).min(model::CARD_PREVIEW_MAX_BYTES),
            false,
        );
        (
            Some(model::wrap_chars(
                &source,
                preview_budget,
                plan.preview_lines,
            )),
            empty,
        )
    } else {
        (None, false)
    };

    PreparedCardText {
        title_lines,
        preview_lines,
        preview_empty,
    }
}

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

/// Measured vertical type budget for one card at a given zoom. Mirrored by
/// the capture rasterizer (`capture/raster.rs`) so the model-facing crop
/// shows exactly the same lines as the live card.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CardTextPlan {
    pub title_font: f32,
    pub title_line_h: f32,
    pub title_max_lines: usize,
    /// `0..=2` preview lines; admitted only when the column can hold them.
    pub preview_lines: usize,
    pub preview_font: f32,
    pub preview_line_h: f32,
    pub show_meta: bool,
    pub meta_font: f32,
    pub meta_line_h: f32,
    pub gap: f32,
}

pub(super) fn card_text_plan(z: f32, card_height_world: f32) -> CardTextPlan {
    let header_h = (HEADER_H * z).max(19.0);
    let pad_top = (7.0 * z).max(4.0);
    let pad_bottom = (6.0 * z).max(4.0);
    let avail = (card_height_world * z - 2.0 - header_h - pad_top - pad_bottom).max(0.0);

    let title_font = (theme::TITLE_WORLD * z).max(theme::TITLE_MIN);
    let title_line_h = title_font * theme::TITLE_LINE;
    let preview_font = (theme::PREVIEW_WORLD * z).max(theme::PREVIEW_MIN);
    let preview_line_h = preview_font * theme::PREVIEW_LINE;
    let meta_font = (theme::META_WORLD * z).max(theme::META_MIN);
    let meta_line_h = meta_font * theme::META_LINE;
    let gap = (1.5 * z).max(1.0);

    if z < theme::DETAIL_ZOOM {
        let title_max_lines = if avail + 0.01 >= title_line_h * 2.0 {
            2
        } else {
            1
        };
        return CardTextPlan {
            title_font,
            title_line_h,
            title_max_lines,
            preview_lines: 0,
            preview_font,
            preview_line_h,
            show_meta: false,
            meta_font,
            meta_line_h,
            gap,
        };
    }

    // Detail mode: the title always gets one full line. Meta and up to two
    // preview lines are admitted only when the measured column can hold them,
    // so shorter kinds (System, 108 world units) drop secondary lines before
    // anything can overflow or collide.
    let mut remaining = avail - title_line_h;
    let mut show_meta = false;
    if z >= theme::META_ZOOM && remaining + 0.01 >= gap + meta_line_h {
        show_meta = true;
        remaining -= gap + meta_line_h;
    }
    let preview_lines = if remaining + 0.01 >= gap + preview_line_h {
        let extra = remaining - gap - preview_line_h;
        if extra + 0.01 >= preview_line_h { 2 } else { 1 }
    } else {
        0
    };
    CardTextPlan {
        title_font,
        title_line_h,
        title_max_lines: 1,
        preview_lines,
        preview_font,
        preview_line_h,
        show_meta,
        meta_font,
        meta_line_h,
        gap,
    }
}

pub(super) fn render_node_card(spec: CardSpec, cx: &mut Context<Editor>) -> AnyElement {
    let (x, y, w, h) = spec.screen;
    let z = spec.zoom;
    let vkind = model::visual_kind(spec.kind);
    let palette = theme::kind_palette(vkind);
    let card_h_world = vkind.card_height();
    let plan = card_text_plan(z, card_h_world);
    let show_detail = z >= theme::DETAIL_ZOOM;
    let radius = (theme::CARD_RADIUS_WORLD * z).max(theme::CARD_RADIUS_MIN);
    let node_id = spec.node_id;
    let mono_family = cx.theme().mono_font_family.clone();

    // No resting shadow. Selected cards get a crisp 2px iris spread ring (zero
    // blur, no glow); dragging adds only the elevation shadow.
    let mut shadows: Vec<BoxShadow> = Vec::new();
    if spec.selected {
        shadows.push(BoxShadow {
            color: theme::alpha(d::ACCENT, 1.0),
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(0.0),
            spread_radius: px(2.0),
        });
    }
    if spec.dragging {
        shadows.push(BoxShadow {
            color: theme::alpha(0x000000, 0.38),
            offset: point(px(0.0), px(8.0)),
            blur_radius: px(22.0),
            spread_radius: px(0.0),
        });
    }

    let resting_border = if spec.selected {
        rgb(d::ACCENT)
    } else {
        rgb(theme::CARD_BORDER)
    };

    // ---- Header band (flat neutral surface with a bottom hairline) ---------
    let header_h = (HEADER_H * z).max(19.0);
    let header_pad_x = (8.0 * z).max(6.0);
    let header_gap = (6.0 * z).max(4.0);
    let badge_w = (theme::BADGE_W_WORLD * z).max(theme::BADGE_W_MIN);
    let badge_h = (theme::BADGE_H_WORLD * z).max(theme::BADGE_H_MIN);
    let badge_r = (5.0 * z).max(4.0);
    let badge_font = (theme::BADGE_LETTER_WORLD * z).max(theme::BADGE_LETTER_MIN);
    let kind_font = (theme::KIND_WORD_WORLD * z).max(theme::KIND_WORD_MIN);
    let tag_font = (theme::IMAGE_TAG_WORLD * z).max(theme::IMAGE_TAG_MIN);

    let badge = div()
        .flex_none()
        .w(px(badge_w))
        .h(px(badge_h))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(badge_r))
        .bg(rgb(palette.soft))
        .text_size(px(badge_font))
        .font_weight(FontWeight::SEMIBOLD)
        .line_height(px(badge_font * 1.05))
        .text_color(rgb(palette.accent))
        .child(d::kind_letter(spec.kind));

    let header_inner_w = (w - 2.0 - 2.0 * header_pad_x).max(0.0);
    let tag_text = (spec.image_count > 0).then(|| format!("{} IMG", spec.image_count));
    let tag_measured = tag_text
        .as_ref()
        .map(|text| measured_tag_width(cx, spec.image_count, text, tag_font, &mono_family));
    let (kind_w, tag_w) = header_columns(header_inner_w, badge_w, header_gap, tag_measured);
    let mut header = div()
        .flex_none()
        .w_full()
        .h(px(header_h))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(header_gap))
        .px(px(header_pad_x))
        .bg(rgb(d::NODE))
        .border_b(px(1.0))
        .border_color(rgb(d::LINE_SUBTLE))
        .child(badge);
    if kind_w > 0.0 {
        header = header.child(
            div().flex_none().w(px(kind_w)).flex().flex_col().child(
                div()
                    .w(px(kind_w))
                    .truncate()
                    .text_size(px(kind_font))
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_height(px(kind_font * 1.2))
                    .text_color(rgb(d::SECONDARY))
                    .child(d::kind_word(spec.kind)),
            ),
        );
    }
    if let Some(tag) = tag_text
        && tag_w > 0.0
    {
        header = header.child(
            div().flex_none().w(px(tag_w)).flex().flex_col().child(
                div()
                    .w(px(tag_w))
                    .truncate()
                    .font_family(mono_family.clone())
                    .text_size(px(tag_font))
                    .font_weight(FontWeight::NORMAL)
                    .line_height(px(tag_font * 1.2))
                    .text_color(rgb(d::TERTIARY))
                    .child(tag),
            ),
        );
    }

    // ---- Body -------------------------------------------------------------
    // GPUI/Taffy mis-measures percentage-width text nested in padded flex
    // columns, so every text block gets the exact pixel width available to it.
    let pad_x = (10.0 * z).max(7.0);
    let pad_top = (7.0 * z).max(4.0);
    let pad_bottom = (6.0 * z).max(4.0);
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
        rgb(d::TERTIARY)
    } else {
        rgb(d::TEXT)
    };
    // Line budgets are planned per card height; each rendered line gets an
    // explicit column width and native GPUI shaped truncation, so wide or
    // exotic glyphs ellipsize inside their own column instead of painting over
    // the thumbnail or hard-clipping the tile. Text is only prepared when the
    // plan actually shows it, and every source is a strictly bounded prefix.
    let prepared = prepare_card_text(spec.title, spec.preview, &plan, show_detail, text_w);
    let title_el =
        div()
            .w(px(text_w))
            .flex()
            .flex_col()
            .children(prepared.title_lines.into_iter().map(|line| {
                div()
                    .w(px(text_w))
                    .truncate()
                    .text_size(px(plan.title_font))
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_height(px(plan.title_line_h))
                    .text_color(title_color)
                    .child(line)
            }));

    let preview_el = prepared.preview_lines.map(|lines| {
        let preview_color = if prepared.preview_empty {
            rgb(d::TERTIARY)
        } else {
            rgb(d::SECONDARY)
        };
        div()
            .w(px(text_w))
            .flex()
            .flex_col()
            .children(lines.into_iter().map(move |line| {
                div()
                    .w(px(text_w))
                    .truncate()
                    .text_size(px(plan.preview_font))
                    .line_height(px(plan.preview_line_h))
                    .text_color(preview_color)
                    .child(line)
            }))
    });

    let meta_left = if spec.body_chars == 0 {
        String::new()
    } else {
        format!("{} ln · {} ch", spec.body_lines, spec.body_chars)
    };
    let meta_right = if spec.image_count > 0 {
        model::plural_images(spec.image_count)
    } else {
        String::new()
    };
    let meta_el = div()
        .mt_auto()
        .w(px(text_w))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .font_family(mono_family.clone())
        .text_size(px(plan.meta_font))
        .font_weight(FontWeight::NORMAL)
        .line_height(px(plan.meta_line_h))
        .text_color(rgb(d::TERTIARY))
        .whitespace_nowrap()
        .child(div().flex_1().min_w_0().truncate().child(meta_left))
        .child(div().flex_none().whitespace_nowrap().child(meta_right));

    let mut text_col = div()
        .flex_none()
        .w(px(text_w))
        .h_full()
        .flex()
        .flex_col()
        .gap(px(plan.gap))
        .child(title_el);
    if let Some(preview_el) = preview_el {
        text_col = text_col.child(preview_el);
    }
    let text_col = text_col.when(plan.show_meta, |col| col.child(meta_el));

    let body = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_row()
        .gap(px(gap_x))
        .px(px(pad_x))
        .pt(px(pad_top))
        .pb(px(pad_bottom))
        .overflow_hidden()
        .child(text_col)
        .when(has_thumb, |row| {
            let thumb_r = (6.0 * z).max(4.0);
            let thumb_box = div()
                .flex_none()
                .w(px(tsize))
                .h(px(tsize))
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .rounded(px(thumb_r))
                .border_1()
                .border_color(rgb(d::LINE))
                .bg(rgb(d::SUNKEN));
            let thumb_box = match spec.thumbnail {
                Some(thumb) => thumb_box.child(
                    img(thumb)
                        .size_full()
                        .object_fit(ObjectFit::Cover)
                        .rounded(px(thumb_r)),
                ),
                None => thumb_box.child(
                    div()
                        .font_family(mono_family.clone())
                        .text_size(px(plan.meta_font))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(rgb(d::TERTIARY))
                        .child("IMG"),
                ),
            };
            row.child(thumb_box)
        });

    // 3px kind strip inside the card border, clipped by the rounded card.
    let strip_w = (theme::KIND_STRIP_WORLD * z).max(1.0);
    let kind_strip = div()
        .absolute()
        .left(px(1.0))
        .top(px(1.0))
        .bottom(px(1.0))
        .w(px(strip_w))
        .bg(rgb(palette.accent));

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
        .bg(rgb(d::NODE))
        .border_1()
        .border_color(resting_border)
        .shadow(shadows);

    let selected = spec.selected;
    let card = base.child(kind_strip).child(header).child(body);
    if spec.interactive {
        card.id(("node-card", spec.index))
            .when(spec.dragging, |c| c.cursor_grabbing())
            .when(!spec.dragging, |c| c.cursor_grab())
            .hover(move |style| {
                if selected {
                    style
                } else {
                    style.border_color(rgb(theme::CARD_BORDER_HOVER))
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

/// Visual state flags for one port.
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

/// Contact diameter for a port whose visual outer diameter is `base_vis * 2`.
/// At 1x zoom this yields exactly the shared 5px output / 4px input diameter.
fn port_contact_diameter(base_vis: f32, nominal_diameter: f32) -> f32 {
    base_vis * 2.0 * (nominal_diameter / theme::PORT_DIAMETER)
}

pub(super) fn render_port(spec: PortSpec, cx: &mut Context<Editor>) -> AnyElement {
    let z = spec.zoom;
    // 13px visual diameter at 1x (with the existing low-zoom floor).
    let base_vis = port_visual_radius(z);
    let highlighted =
        spec.flags.hovered || spec.flags.source || spec.flags.ready || spec.flags.invalid;
    // Hit target keeps the previous geometry; visuals no longer balloon on
    // hover because state is carried by ring weight/colour and the halo.
    let hit = port_hit_radius(z).max(base_vis * 1.22 + 6.0);
    let (cx_pos, cy_pos) = spec.center;
    let danger = spec.flags.invalid;
    let is_input = spec.side == PortSide::Input;
    let node_id = spec.node_id;
    let side = spec.side;
    let id_name = match side {
        PortSide::Input => "port-in",
        PortSide::Output => "port-out",
    };

    let ring_w = if highlighted {
        theme::PORT_ACTIVE_RING_W
    } else {
        theme::PORT_RING_W
    };
    let ring_color = if danger {
        d::DANGER
    } else if highlighted {
        d::ACCENT
    } else {
        spec.accent
    };
    let inner_d = ((base_vis - ring_w).max(1.0)) * 2.0;

    // Centre contact: outputs carry a 5px kind-coloured pin, inputs a 4px
    // graph-coloured socket; a wired source shows a 4px primary pin and an
    // invalid target a danger centre. Diameters are shared with the capture
    // rasterizer through design.rs and scale with the visual jack.
    let centre_diameter = if is_input || spec.flags.source || danger {
        theme::PORT_INPUT_DIAMETER
    } else {
        theme::PORT_OUTPUT_DIAMETER
    };
    let centre_d = port_contact_diameter(base_vis, centre_diameter);
    let contact_color = if danger {
        d::DANGER
    } else if is_input {
        d::GRAPH
    } else if spec.flags.source {
        d::TEXT
    } else {
        spec.accent
    };
    let contact = div()
        .size(px(centre_d))
        .rounded_full()
        .bg(rgb(contact_color));

    let inner = div()
        .size(px(inner_d))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(rgb(d::NODE))
        .child(contact);

    // Hover/ready ports add a flat 4px 20% iris halo around the 2px iris ring.
    let mut halo: Vec<BoxShadow> = Vec::new();
    if !danger && (spec.flags.hovered || spec.flags.ready) {
        halo.push(BoxShadow {
            color: theme::alpha(d::ACCENT, 0.20),
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(0.0),
            spread_radius: px(theme::PORT_HALO),
        });
    }

    let jack = div()
        .size(px(base_vis * 2.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(rgb(ring_color))
        .shadow(halo)
        .child(inner);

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::geometry::{FUNCTION_H, NOTE_H, SYSTEM_H};

    const HEIGHTS: [f32; 3] = [FUNCTION_H, SYSTEM_H, NOTE_H];

    fn stack_used(plan: &CardTextPlan) -> f32 {
        let mut used = plan.title_line_h * plan.title_max_lines as f32;
        if plan.preview_lines > 0 {
            used += plan.gap + plan.preview_lines as f32 * plan.preview_line_h;
        }
        if plan.show_meta {
            used += plan.gap + plan.meta_line_h;
        }
        used
    }

    fn available(z: f32, h_world: f32) -> f32 {
        let header_h = (HEADER_H * z).max(19.0);
        let pad_top = (7.0 * z).max(4.0);
        let pad_bottom = (6.0 * z).max(4.0);
        h_world * z - 2.0 - header_h - pad_top - pad_bottom
    }

    #[test]
    fn header_columns_never_overlap_or_overflow() {
        for inner_w in [40.0_f32, 80.0, 140.0, 300.0] {
            for badge_w in [18.0_f32, 36.0] {
                for gap in [4.0_f32, 10.8] {
                    for tag in [None, Some(0.0), Some(28.0), Some(80.0), Some(500.0)] {
                        let (kind_w, tag_w) = header_columns(inner_w, badge_w, gap, tag);
                        let children = 1 + usize::from(kind_w > 0.0) + usize::from(tag_w > 0.0);
                        let used =
                            badge_w + kind_w + tag_w + gap * (children.saturating_sub(1)) as f32;
                        assert!(
                            used <= inner_w + 0.01,
                            "header columns {kind_w}+{tag_w} with badge {badge_w} exceed {inner_w}"
                        );
                    }
                }
            }
        }
        assert_eq!(header_columns(120.0, 20.0, 4.0, None), (96.0, 0.0));
        let (kind_w, tag_w) = header_columns(120.0, 20.0, 4.0, Some(30.0));
        assert_eq!(tag_w, 30.0);
        assert_eq!(kind_w + tag_w + 20.0 + 8.0, 120.0);
    }

    #[test]
    fn port_contacts_match_design_diameters_and_keep_a_ring_gap() {
        let base = port_visual_radius(1.0);
        assert_eq!(base * 2.0, d::GRAPH_PORT_DIAMETER);
        assert_eq!(
            port_visual_radius(0.4),
            d::GRAPH_PORT_MIN_RADIUS,
            "overview min port radius must match shared design constant"
        );
        assert_eq!(
            port_contact_diameter(base, theme::PORT_OUTPUT_DIAMETER),
            d::GRAPH_PORT_OUTPUT_DIAMETER
        );
        assert_eq!(
            port_contact_diameter(base, theme::PORT_INPUT_DIAMETER),
            d::GRAPH_PORT_INPUT_DIAMETER
        );
        for z in [0.4_f32, 0.65, 0.9, 1.0, 1.8] {
            let vis = port_visual_radius(z);
            let inner_diameter = (vis - theme::PORT_RING_W).max(1.0) * 2.0;
            for nominal in [theme::PORT_OUTPUT_DIAMETER, theme::PORT_INPUT_DIAMETER] {
                let contact_d = port_contact_diameter(vis, nominal);
                assert!(
                    inner_diameter > contact_d + 0.5,
                    "zoom {z}: contact {contact_d} must leave a visible gap inside {inner_diameter}"
                );
            }
        }
    }

    #[test]
    fn overview_repaints_prepare_no_preview_and_bound_title() {
        let huge_title = "W".repeat(8 * 1024);
        let huge_preview = "word ".repeat(200_000);
        for h_world in HEIGHTS {
            for z in [0.4_f32, 0.5, 0.71] {
                let plan = card_text_plan(z, h_world);
                assert_eq!(plan.preview_lines, 0);
                reset_card_preview_prep_calls();
                model::reset_card_text_work();
                let prepared = prepare_card_text(&huge_title, &huge_preview, &plan, false, 300.0);
                assert!(prepared.preview_lines.is_none());
                assert_eq!(
                    card_preview_prep_calls(),
                    0,
                    "zoom {z} must not read preview"
                );
                let (inline_work, preview_work) = model::card_text_work();
                assert_eq!(preview_work, 0, "zoom {z}: preview body was scanned");
                assert!(
                    inline_work <= model::CARD_TITLE_MAX_CHARS * 2 + 4,
                    "zoom {z}: title scanned {inline_work} chars"
                );
                assert!(!prepared.title_lines.is_empty());
                for line in &prepared.title_lines {
                    assert!(line.chars().count() <= model::CARD_TITLE_MAX_CHARS);
                }
            }
        }
    }

    #[test]
    fn detailed_repaints_keep_prepared_text_bounded_and_repeatable() {
        let huge_title = "W".repeat(8 * 1024);
        let mut preview = String::from("First line · Second line ");
        preview.push_str(&"word ".repeat(200_000));
        for z in [0.72_f32, 0.88, 1.8] {
            for h_world in HEIGHTS {
                let plan = card_text_plan(z, h_world);
                assert!(plan.preview_lines > 0, "zoom {z} kind height {h_world}");
                reset_card_preview_prep_calls();
                let mut first = None;
                for repaint in 0..20 {
                    model::reset_card_text_work();
                    let prepared = prepare_card_text(&huge_title, &preview, &plan, true, 300.0);
                    let (inline_work, preview_work) = model::card_text_work();
                    assert!(
                        inline_work <= 128 + model::CARD_PREVIEW_MAX_CHARS + 2,
                        "zoom {z} repaint {repaint}: detailed text scanned {inline_work}"
                    );
                    assert!(
                        preview_work <= model::CARD_PREVIEW_MAX_CHARS * 2,
                        "zoom {z} repaint {repaint}: preview scanned {preview_work}"
                    );
                    assert_eq!(prepared.title_lines.len(), 1);
                    assert!(prepared.title_lines[0].starts_with("WWW"));
                    assert!(prepared.title_lines[0].ends_with('…'));
                    assert!(prepared.title_lines[0].chars().count() <= model::CARD_TITLE_MAX_CHARS);
                    assert!(!prepared.preview_empty);
                    let lines = prepared
                        .preview_lines
                        .clone()
                        .expect("preview visible in detail");
                    assert!(lines.len() <= plan.preview_lines);
                    assert!(lines[0].starts_with("First line"), "{lines:?}");
                    for line in &lines {
                        assert!(line.chars().count() <= model::CARD_PREVIEW_MAX_CHARS);
                    }
                    let snapshot = (prepared.title_lines, lines, prepared.preview_empty);
                    if let Some(previous) = &first {
                        assert_eq!(previous, &snapshot, "zoom {z} repaint {repaint} drifted");
                    } else {
                        first = Some(snapshot);
                    }
                }
                assert_eq!(card_preview_prep_calls(), 20, "zoom {z}");
            }
        }
    }

    #[test]
    fn mono_tag_width_cache_reuses_per_token_and_zoom_and_stays_bounded() {
        let family = gpui::SharedString::new_static("Mono");
        let mut cache = MonoTagWidthCache::default();
        let mut calls = 0usize;
        let key = MonoTagKey::new(1, family.clone(), 10.5, 1);
        for _ in 0..100 {
            let width = cache.get_or_measure(key.clone(), || {
                calls += 1;
                33.0
            });
            assert_eq!(width, 33.0);
        }
        assert_eq!(calls, 1, "same token/zoom/font must be measured once");

        let other_zoom = MonoTagKey::new(1, family.clone(), 11.0, 1);
        let _ = cache.get_or_measure(other_zoom, || {
            calls += 1;
            34.0
        });
        let other_count = MonoTagKey::new(1, family.clone(), 10.5, 12);
        let _ = cache.get_or_measure(other_count, || {
            calls += 1;
            51.0
        });
        let other_family = MonoTagKey::new(1, gpui::SharedString::new_static("Mono2"), 10.5, 1);
        let _ = cache.get_or_measure(other_family, || {
            calls += 1;
            36.0
        });
        assert_eq!(calls, 4);

        for i in 0..(MAX_MONO_TAG_CACHE * 2) {
            let key = MonoTagKey::new(2, family.clone(), 10.5 + i as f32, 1);
            let _ = cache.get_or_measure(key, || {
                calls += 1;
                30.0
            });
        }
        assert!(cache.entries.len() <= MAX_MONO_TAG_CACHE);
        let before = calls;
        let _ = cache.get_or_measure(
            MonoTagKey::new(
                2,
                family.clone(),
                10.5 + (MAX_MONO_TAG_CACHE * 2 - 1) as f32,
                1,
            ),
            || {
                calls += 1;
                30.0
            },
        );
        assert_eq!(calls, before, "newest entry remains cached");
    }

    #[test]
    fn text_plan_never_overflows_any_kind_at_any_zoom() {
        for step in 40..=180 {
            let z = step as f32 / 100.0;
            for h_world in HEIGHTS {
                let plan = card_text_plan(z, h_world);
                let used = stack_used(&plan);
                let avail = available(z, h_world);
                assert!(
                    used <= avail + 0.5,
                    "zoom {z:.2} height {h_world}: text stack {used:.2} exceeds {avail:.2} ({plan:?})"
                );
                assert!(plan.title_max_lines >= 1, "title always visible");
                assert!(plan.title_font >= theme::TITLE_MIN - f32::EPSILON);
                if plan.preview_lines > 0 {
                    assert!(plan.preview_font >= theme::PREVIEW_MIN - f32::EPSILON);
                }
                if plan.show_meta {
                    assert!(plan.meta_font >= theme::META_MIN - f32::EPSILON);
                }
            }
        }
    }

    #[test]
    fn thresholds_match_detail_and_meta_contracts() {
        for h_world in HEIGHTS {
            let below = card_text_plan(0.719, h_world);
            assert_eq!(below.preview_lines, 0);
            assert!(!below.show_meta);
            let detail = card_text_plan(0.72, h_world);
            assert!(detail.preview_lines >= 1, "preview visible at 0.72");
            assert!(!detail.show_meta, "meta hidden below 0.88");
            let near = card_text_plan(0.879, h_world);
            assert!(!near.show_meta);
            let meta = card_text_plan(0.88, h_world);
            assert!(meta.show_meta, "meta visible at 0.88");
            assert_eq!(meta.title_max_lines, 1);
        }
    }

    #[test]
    fn system_card_keeps_title_and_two_preview_lines_at_one_and_point_eight_eight() {
        for z in [0.88_f32, 1.0, 1.8] {
            let plan = card_text_plan(z, SYSTEM_H);
            assert_eq!(plan.title_max_lines, 1);
            assert_eq!(plan.preview_lines, 2, "zoom {z}: {plan:?}");
            assert!(plan.show_meta, "zoom {z}");
            assert!(stack_used(&plan) <= available(z, SYSTEM_H) + 0.01);
        }
        // Function and Note have room to spare at the same zoom levels.
        for z in [0.88_f32, 1.0, 1.8] {
            for h_world in [FUNCTION_H, NOTE_H] {
                let plan = card_text_plan(z, h_world);
                assert_eq!(plan.preview_lines, 2);
                assert!(plan.show_meta);
            }
        }
    }

    #[test]
    fn overview_titles_never_pretend_to_fit_two_lines_in_a_short_card() {
        let plan = card_text_plan(0.4, FUNCTION_H);
        assert_eq!(plan.title_max_lines, 1);
        assert_eq!(plan.preview_lines, 0);
        assert!(!plan.show_meta);
        let plan = card_text_plan(0.5, FUNCTION_H);
        assert_eq!(plan.title_max_lines, 2);
    }
}
