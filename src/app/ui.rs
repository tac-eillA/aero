//! Small visual building blocks for the aero shell.
//!
//! The heavy chrome (shell, panels, wells, standard buttons, LED, brand) comes
//! from `crate::skin`. This module adds the application-specific pieces: color
//! helpers, tab plates, badges and modal scaffolding.

use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::input::{Input, InputState};
use gpui_component::{ActiveTheme as _, Theme};

use crate::skin::{self, AQUA, DEEP, EDGE, INK, LCD, LIME, MUTED, PAPER, STEEL, VIOLET};

/// Opaque color from a `0xRRGGBB` literal.
pub fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// Translucent color from a `0xRRGGBB` literal.
pub fn color_a(hex: u32, alpha: f32) -> Hsla {
    let mut hsla: Hsla = rgb(hex).into();
    hsla.a = alpha.clamp(0.0, 1.0);
    hsla
}

/// Multiply an RGB color's brightness (1.0 keeps it unchanged).
pub fn shade(hex: u32, factor: f32) -> Hsla {
    let c = rgb(hex);
    let rgba = Rgba {
        r: (c.r * factor).clamp(0.0, 1.0),
        g: (c.g * factor).clamp(0.0, 1.0),
        b: (c.b * factor).clamp(0.0, 1.0),
        a: 1.0,
    };
    rgba.into()
}

/// Linear blend between two RGB literals.
pub fn mix(a: u32, b: u32, t: f32) -> Hsla {
    let t = t.clamp(0.0, 1.0);
    let (ca, cb) = (rgb(a), rgb(b));
    let rgba = Rgba {
        r: ca.r + (cb.r - ca.r) * t,
        g: ca.g + (cb.g - ca.g) * t,
        b: ca.b + (cb.b - ca.b) * t,
        a: 1.0,
    };
    rgba.into()
}

/// Vertical two-stop gradient (top to bottom).
pub fn vgrad(top: Hsla, bottom: Hsla) -> Background {
    linear_gradient(
        180.,
        linear_color_stop(top, 0.0),
        linear_color_stop(bottom, 1.0),
    )
}

/// Horizontal two-stop gradient (left to right).
#[allow(dead_code)]
pub fn hgrad(left: Hsla, right: Hsla) -> Background {
    linear_gradient(
        90.,
        linear_color_stop(left, 0.0),
        linear_color_stop(right, 1.0),
    )
}

/// Extra style helpers shared by shell elements.
pub trait AeroStyled: Styled + Sized {
    /// Use the theme's monospace family (LCD readouts, labels, badges).
    fn mono(self, cx: &App) -> Self {
        self.font_family(cx.theme().mono_font_family.clone())
    }

    /// Use the theme's UI family.
    fn ui_font(self, cx: &App) -> Self {
        self.font_family(cx.theme().font_family.clone())
    }

    /// Dim an unavailable control without removing its layout.
    fn unavailable(self, unavailable: bool) -> Self {
        if unavailable {
            self.opacity(0.42)
        } else {
            self
        }
    }
}

impl<T: Styled> AeroStyled for T {}

/// Measure a single line of text in the actual UI or mono font.
pub fn text_width(
    window: &Window,
    cx: &App,
    text: &str,
    font_size: Pixels,
    weight: FontWeight,
    mono: bool,
) -> Pixels {
    if text.is_empty() {
        return px(0.);
    }
    let theme = cx.theme();
    let family = if mono {
        theme.mono_font_family.clone()
    } else {
        theme.font_family.clone()
    };
    let mut measured_font = font(family);
    measured_font.weight = weight;
    let run = TextRun {
        len: text.len(),
        font: measured_font,
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .layout_line(text, font_size, &[run], None)
        .width
}

/// Shorten `text` with a trailing ellipsis when its measured width exceeds
/// `max_width`. Uses the actual UI or mono font so flex children with
/// indefinite widths still end in a real ellipsis instead of hard clipping.
pub fn elide_text(
    window: &Window,
    cx: &App,
    text: &str,
    max_width: Pixels,
    font_size: Pixels,
    weight: FontWeight,
    mono: bool,
) -> String {
    let measure = |s: &str| -> Pixels { text_width(window, cx, s, font_size, weight, mono) };
    if measure(text) <= max_width {
        return text.to_string();
    }
    let ellipsis = "…";
    if measure(ellipsis) > max_width {
        return ellipsis.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let prefix: String = chars[..mid].iter().collect();
        let candidate = format!("{}…", prefix.trim_end());
        if measure(&candidate) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return ellipsis.to_string();
    }
    let prefix: String = chars[..lo].iter().collect();
    format!("{}…", prefix.trim_end())
}

/// Tiny illuminated jewel with an opaque fill.
pub fn dot(hex: u32, size: Pixels, glowing: bool) -> Div {
    jewel(
        color(hex),
        if glowing { Some(color(hex)) } else { None },
        size,
    )
}

/// Jewel with a custom fill and optional glow color.
pub fn jewel(fill: Hsla, glow: Option<Hsla>, size: Pixels) -> Div {
    let base = div()
        .flex_none()
        .w(size)
        .h(size)
        .rounded_full()
        .border_1()
        .border_color(color_a(0x000000, 0.45))
        .bg(fill);
    match glow {
        Some(glow) => base.shadow(vec![BoxShadow {
            color: glow.opacity(0.85),
            offset: point(px(0.), px(0.)),
            blur_radius: px(6.),
            spread_radius: px(1.),
        }]),
        None => base,
    }
}

/// Uppercase monospace micro-label, suitable for section headers.
pub fn caps(text: impl Into<SharedString>, hex: u32, cx: &App) -> Div {
    div()
        .mono(cx)
        .text_size(px(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color(hex))
        .child(text.into())
}

/// Small solid chip, e.g. role tags in the transcript.
pub fn chip(text: impl Into<SharedString>, fg: u32, bg: u32, cx: &App) -> Div {
    div()
        .flex_none()
        .h(px(18.))
        .px(px(6.))
        .flex()
        .items_center()
        .rounded(px(3.))
        .bg(color(bg))
        .text_color(color(fg))
        .mono(cx)
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .child(text.into())
}

/// Outlined chip for dark backgrounds.
pub fn ghost_chip(text: impl Into<SharedString>, fg: u32, border: u32, cx: &App) -> Div {
    div()
        .flex_none()
        .h(px(18.))
        .px(px(6.))
        .flex()
        .items_center()
        .rounded(px(3.))
        .border_1()
        .border_color(color_a(border, 0.75))
        .text_color(color(fg))
        .mono(cx)
        .text_size(px(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

/// Keyboard hint plate such as `Ctrl+Enter`.
pub fn kbd(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .flex_none()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(3.))
        .border_1()
        .border_color(color_a(PAPER, 0.22))
        .bg(color_a(PAPER, 0.06))
        .text_color(color(MUTED))
        .mono(cx)
        .text_size(px(10.))
        .font_weight(FontWeight::MEDIUM)
        .child(text.into())
}

/// A raised frosted-gel tab plate for switching the central view.
///
/// The selected plate is a luminous aqua gel key (the same top / low stops as
/// the shell's Aqua tone); quiet plates are frosted ocean-blue glass. Each
/// state is carried by its own body gradient, deep molded seam and outer
/// shadow, so nothing ever paints across the label.
///
/// Returns a `Stateful<Div>`; callers attach `.on_click(...)`.
pub fn tab_plate(
    id: &'static str,
    label: &'static str,
    active: bool,
    accent: u32,
    cx: &App,
) -> Stateful<Div> {
    let indicator = if active {
        dot(accent, px(7.), true)
    } else {
        jewel(shade(accent, 0.50), None, px(7.))
    };

    div()
        .id(id)
        .flex_none()
        .h(px(34.))
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(7.))
        .rounded(px(4.))
        .border_1()
        .cursor_pointer()
        .when(active, |this| {
            // Selected gel key: fused aqua top highlight, deeper cyan lower
            // stop, dark ocean seam, tight contact lip and an aqua halo.
            this.bg(vgrad(color(0x8CF1FF), color(0x0E9FD3)))
                .border_color(color(0x04516F))
                .text_color(color(0x03202C))
                .shadow(vec![
                    BoxShadow {
                        color: color_a(0x2FD2FF, 0.42),
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(10.),
                        spread_radius: px(0.),
                    },
                    BoxShadow {
                        color: color_a(0x062B47, 0.26),
                        offset: point(px(0.), px(3.)),
                        blur_radius: px(6.),
                        spread_radius: px(-1.),
                    },
                    BoxShadow {
                        color: color_a(0xE2F8FF, 0.62),
                        offset: point(px(0.), px(2.)),
                        blur_radius: px(0.),
                        spread_radius: px(0.),
                    },
                    BoxShadow {
                        color: color_a(0x02131F, 0.52),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(0.),
                        spread_radius: px(0.),
                    },
                ])
        })
        .when(!active, |this| {
            // Quiet frosted plate: pale aqua glass top falling to ocean blue,
            // darker molded seam, quiet drop and tight contact shadow.
            this.bg(vgrad(color(0xDAF2FE), color(0x98CBE7)))
                .border_color(color_a(0x0B3D66, 0.82))
                .text_color(color(INK))
                .shadow(vec![
                    BoxShadow {
                        color: color_a(0x052B47, 0.24),
                        offset: point(px(0.), px(3.)),
                        blur_radius: px(6.),
                        spread_radius: px(-1.),
                    },
                    BoxShadow {
                        color: color_a(0xE4F9FF, 0.45),
                        offset: point(px(0.), px(2.)),
                        blur_radius: px(0.),
                        spread_radius: px(0.),
                    },
                    BoxShadow {
                        color: color_a(0x02131F, 0.40),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(0.),
                        spread_radius: px(0.),
                    },
                ])
                .hover(|style| {
                    style
                        .bg(vgrad(color(0xEEF9FF), color(0xA8D7EF)))
                        .border_color(color(0x0B3D66))
                })
        })
        .child(indicator)
        .child(
            div()
                .mono(cx)
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .child(label),
        )
}

/// Thin horizontal separator line for dark surfaces.
pub fn rule_dark() -> Div {
    div()
        .h(px(1.))
        .w_full()
        .flex_none()
        .bg(color_a(PAPER, 0.08))
}

/// Thin vertical separator line for chrome bars: a molded deep-ocean seam
/// with a pale refracted highlight along its right lip.
pub fn vrule() -> Div {
    div()
        .w(px(1.))
        .h(px(22.))
        .flex_none()
        .bg(color_a(0x0B3D66, 0.42))
        .shadow(vec![BoxShadow {
            color: color_a(0xE8F9FF, 0.58),
            offset: point(px(1.), px(0.)),
            blur_radius: px(0.),
            spread_radius: px(0.),
        }])
}

/// Full-window scrim that centers a dialog and swallows clicks aimed behind it.
pub fn overlay(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p(px(20.))
        .bg(color_a(0x020a10, 0.68))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
}

/// Raised chrome dialog card with a fixed width and height cap.
pub fn card(width: Pixels) -> Div {
    skin::panel()
        .relative()
        .flex()
        .flex_col()
        .w(width)
        .max_w(relative(0.96))
        .max_h(relative(0.92))
        .rounded(px(6.))
        .border_1()
        .border_color(color_a(INK, 0.55))
        .overflow_hidden()
        .shadow(vec![BoxShadow {
            color: color_a(0x000000, 0.55),
            offset: point(px(0.), px(10.)),
            blur_radius: px(30.),
            spread_radius: px(2.),
        }])
}

/// Header band of a dialog card: a frosted aqua-lit title strip on the
/// backlit plate, closed below by a deep ocean seam.
pub fn dialog_header(title: impl Into<SharedString>, accent: u32, cx: &App) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .h(px(38.))
        .px(px(14.))
        .flex_none()
        .border_b_1()
        .border_color(color_a(0x0B3D66, 0.40))
        .bg(vgrad(color_a(0xEAFBFF, 0.56), color_a(0x8FD0EE, 0.22)))
        .child(dot(accent, px(8.), true))
        .child(
            div()
                .mono(cx)
                .text_size(px(13.))
                .font_weight(FontWeight::BOLD)
                .text_color(color(INK))
                .child(title.into()),
        )
}

/// Footer band of a dialog card (buttons align to the right): a lightly
/// shaded frosted gel strip that brightens toward the lower lip.
pub fn dialog_footer() -> Div {
    div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(8.))
        .px(px(14.))
        .py(px(10.))
        .flex_none()
        .border_t_1()
        .border_color(color_a(0x0B3D66, 0.40))
        .bg(vgrad(color_a(0x2A7BAE, 0.15), color_a(0xE4F8FF, 0.24)))
}

/// Dark recessed well for dialog bodies that contain inputs.
pub fn dark_body() -> Div {
    div()
        .flex()
        .flex_col()
        .bg(color(LCD))
        .text_color(color(PAPER))
}

/// Styled gpui-component input bound to `state` without the component's own
/// chrome; callers place it inside their own dark field frame.
pub fn lcd_input(state: &Entity<InputState>) -> Input {
    Input::new(state)
        .appearance(false)
        .bordered(false)
        .focus_bordered(false)
        .cleanable(false)
}

/// Apply the aero LCD palette to the gpui-component theme used by `Input`,
/// dialogs and notifications.
pub fn apply_component_theme(cx: &mut App) {
    let theme = Theme::global_mut(cx);
    theme.font_size = px(13.);
    theme.mono_font_size = px(12.);
    theme.radius = px(3.);
    theme.radius_lg = px(5.);
    theme.shadow = false;

    let c = &mut theme.colors;
    c.background = color(LCD);
    c.foreground = color(PAPER);
    c.input = color(EDGE);
    c.border = color(EDGE);
    c.ring = color(AQUA);
    c.caret = color(AQUA);
    c.muted = color(DEEP);
    c.muted_foreground = color(MUTED);
    c.selection = color_a(AQUA, 0.38);
    c.primary = color(AQUA);
    c.primary_hover = mix(AQUA, PAPER, 0.15);
    c.primary_active = mix(AQUA, DEEP, 0.2);
    c.primary_foreground = color(INK);
    c.secondary = color(STEEL);
    c.secondary_hover = shade(STEEL, 1.1);
    c.secondary_active = shade(STEEL, 0.9);
    c.secondary_foreground = color(INK);
    c.danger = color(0xc8413a);
    c.danger_hover = color(0xd9574f);
    c.danger_active = color(0xa9322c);
    c.danger_foreground = color(PAPER);
    c.success = color(LIME);
    c.warning = color(0xe8a33d);
    c.popover = color(LCD);
    c.popover_foreground = color(PAPER);
    c.overlay = color_a(0x020a10, 0.68);
    c.scrollbar = color_a(PAPER, 0.0);
    c.scrollbar_thumb = color_a(PAPER, 0.22);
    c.scrollbar_thumb_hover = color_a(PAPER, 0.38);
    c.accent = color(VIOLET);
    c.list = color(LCD);
    c.list_hover = color(DEEP);
    c.list_active = color(DEEP);
    c.list_active_border = color(AQUA);
    c.title_bar = color(DEEP);
    c.title_bar_border = color(EDGE);
    c.window_border = color_a(INK, 0.55);
}

/// Small cancel-style glyph button, used on chat rows and the banner.
/// Returns a `Stateful<Div>`; callers attach `.on_click(...)`.
pub fn glyph_button(
    id: impl Into<ElementId>,
    glyph: &'static str,
    hex: u32,
    hover: u32,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .size(px(22.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .text_color(color_a(hex, 0.85))
        .cursor_pointer()
        .hover(move |style| style.bg(color_a(hover, 0.22)).text_color(color(hover)))
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::BOLD)
                .child(glyph),
        )
}

/// Compact bordered text chip button; callers attach `.on_click(...)`.
pub fn glyph_chip_button(id: &'static str, label: &'static str, cx: &App) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .h(px(20.))
        .px(px(6.))
        .flex()
        .items_center()
        .rounded(px(3.))
        .border_1()
        .border_color(color_a(PAPER, 0.16))
        .text_color(color_a(MUTED, 0.95))
        .mono(cx)
        .text_size(px(9.))
        .font_weight(FontWeight::BOLD)
        .cursor_pointer()
        .hover(|style| style.bg(color_a(PAPER, 0.08)).text_color(color(PAPER)))
        .child(label)
}
