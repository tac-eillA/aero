//! Shared Graphite Desk helpers for the aero shell.
//!
//! The palette lives in [`aero::design`]; [`crate::skin`] owns flat buttons,
//! surfaces, and icon controls. This module keeps the application-level
//! primitives used across chrome and panels: colour helpers, measured text
//! elision, theme font accessors, the real gpui-component input, and the
//! forced-dark Graphite Desk component theme used by inputs and tooltips.

use std::sync::Arc;

use gpui::*;
use gpui_component::highlighter::HighlightTheme;
use gpui_component::input::{Input, InputState};
use gpui_component::{ActiveTheme as _, Theme, ThemeMode, ThemeRegistry};

use aero::design as d;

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

/// Extra style helpers shared by shell elements.
pub trait AeroStyled: Styled + Sized {
    /// Use the theme's monospace family (readouts, overlines, metadata).
    fn mono(self, cx: &App) -> Self {
        self.font_family(cx.theme().mono_font_family.clone())
    }

    /// Use the theme's UI family.
    fn ui_font(self, cx: &App) -> Self {
        self.font_family(cx.theme().font_family.clone())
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

/// Real gpui-component input bound to `state` with no component background,
/// border, radius, or focus frame of its own.
///
/// The composer card owns the surface, border, radius, and outer focus ring,
/// and draws its own placeholder behind this transparent input. Callers still
/// set typography and spacing (`px`/`py`/`text_size`/`line_height`) so real
/// text, caret, selection, and IME input stay native while the placeholder,
/// card fill, and focus ring remain visible with no inner padding frame.
pub fn lcd_input(state: &Entity<InputState>) -> Input {
    Input::new(state)
        .appearance(false)
        .bordered(false)
        .focus_bordered(false)
        .cleanable(false)
}

/// Install the Graphite Desk dark theme into gpui-component so inputs,
/// tooltips, scrollbars, menus, and `Root` all share the same matte palette.
///
/// The OS appearance is deliberately not consulted: `Theme::change` is called
/// with [`ThemeMode::Dark`] before the custom palette is applied, then every
/// component colour (background, input, focus ring, caret, selection,
/// popover/tooltip, scrollbar, window border, highlight theme) is overwritten
/// in place. Calling this again keeps dark mode and never reverts to the
/// OS/light theme.
pub fn apply_component_theme(cx: &mut App) {
    if !cx.has_global::<ThemeRegistry>() {
        gpui_component::init(cx);
    }
    Theme::change(ThemeMode::Dark, None, cx);

    let theme = Theme::global_mut(cx);
    theme.mode = ThemeMode::Dark;
    theme.font_size = px(d::FONT_BODY);
    theme.mono_font_size = px(12.);
    theme.radius = px(d::RADIUS_CONTROL);
    theme.radius_lg = px(d::RADIUS_MODAL);
    theme.shadow = false;
    theme.transparent = transparent_black();

    let mut highlight = (*HighlightTheme::default_dark()).clone();
    highlight.name = "Graphite Desk".to_string();
    highlight.appearance = ThemeMode::Dark;
    highlight.style.editor_background = Some(color(d::SUNKEN));
    highlight.style.editor_foreground = Some(color(d::TEXT));
    highlight.style.editor_active_line = Some(color(d::PANEL));
    highlight.style.editor_line_number = Some(color(d::TERTIARY));
    highlight.style.editor_active_line_number = Some(color(d::SECONDARY));
    theme.highlight_theme = Arc::new(highlight);

    let c = &mut theme.colors;

    // Base surfaces and ink.
    c.background = color(d::SUNKEN);
    c.foreground = color(d::TEXT);
    c.border = color(d::LINE);
    c.input = color(d::LINE);
    c.ring = color(d::FOCUS);
    c.caret = color(d::ACCENT);
    c.selection = color_a(d::ACCENT, 0.32);
    c.muted = color(d::DISABLED_FILL);
    c.muted_foreground = color(d::PLACEHOLDER);
    c.overlay = color_a(0x040608, 0.72);
    c.window_border = color(d::LINE);
    c.title_bar = color(d::SHELL);
    c.title_bar_border = color(d::LINE_SUBTLE);

    // Primary/secondary/danger/status roles.
    c.primary = color(d::ACCENT_FILL);
    c.primary_hover = color(d::ACCENT_FILL_HOVER);
    c.primary_active = color(d::ACCENT_FILL_PRESSED);
    c.primary_foreground = color(d::ON_ACCENT);
    c.secondary = color(d::RAISED);
    c.secondary_hover = color(d::HOVER);
    c.secondary_active = color(d::SECONDARY_PRESSED);
    c.secondary_foreground = color(d::TEXT);
    c.danger = color(d::DANGER_FILL);
    c.danger_hover = color(d::DANGER_FILL_HOVER);
    c.danger_active = color(d::DANGER_FILL_PRESSED);
    c.danger_foreground = color(d::ON_DANGER);
    c.success = color(d::SUCCESS);
    c.success_hover = color(d::SUCCESS);
    c.success_active = color(d::SUCCESS);
    c.success_foreground = color(d::ROOT);
    c.warning = color(d::WARNING);
    c.warning_hover = color(d::WARNING);
    c.warning_active = color(d::WARNING);
    c.warning_foreground = color(d::ROOT);
    c.info = color(d::ACCENT);
    c.info_hover = color(d::ACCENT_HOVER);
    c.info_active = color(d::ACCENT_PRESSED);
    c.info_foreground = color(d::ON_ACCENT);

    // Popover/tooltip surface (gpui-component Tooltip uses these).
    c.popover = color(d::OVERLAY);
    c.popover_foreground = color(d::TEXT);

    // Scrollbars: transparent track, matte thumb, brighter hover.
    c.scrollbar = transparent_black();
    c.scrollbar_thumb = color_a(d::LINE_STRONG, 0.85);
    c.scrollbar_thumb_hover = color(d::SECONDARY);

    // Accent, links, and selection.
    c.accent = color(d::SELECTED);
    c.accent_foreground = color(d::ACCENT_TEXT);
    c.link = color(d::ACCENT);
    c.link_hover = color(d::ACCENT_HOVER);
    c.link_active = color(d::ACCENT_PRESSED);
    c.drag_border = color(d::ACCENT_BORDER);
    c.drop_target = color_a(d::ACCENT, 0.16);
    c.description_list_label = color(d::RAISED);
    c.description_list_label_foreground = color(d::SECONDARY);

    // Lists, menus, and tabs.
    c.list = color(d::PANEL);
    c.list_even = color(d::PANEL);
    c.list_head = color(d::PANEL);
    c.list_hover = color(d::HOVER);
    c.list_active = color(d::SELECTED);
    c.list_active_border = color(d::ACCENT_BORDER);
    c.tab = color(d::SUNKEN);
    c.tab_active = color(d::SELECTED);
    c.tab_active_foreground = color(d::ACCENT_TEXT);
    c.tab_bar = color(d::SHELL);
    c.tab_bar_segmented = color(d::SUNKEN);
    c.tab_foreground = color(d::SECONDARY);
    c.sidebar = color(d::PANEL);
    c.sidebar_accent = color(d::SELECTED);
    c.sidebar_accent_foreground = color(d::ACCENT_TEXT);
    c.sidebar_border = color(d::LINE_SUBTLE);
    c.sidebar_foreground = color(d::TEXT);
    c.sidebar_primary = color(d::ACCENT_FILL);
    c.sidebar_primary_foreground = color(d::ON_ACCENT);

    // Tables, fields, and remaining widget surfaces.
    c.table = color(d::PANEL);
    c.table_even = color(d::PANEL);
    c.table_head = color(d::PANEL);
    c.table_head_foreground = color(d::TERTIARY);
    c.table_hover = color(d::HOVER);
    c.table_active = color(d::SELECTED);
    c.table_active_border = color(d::ACCENT_BORDER);
    c.table_row_border = color(d::LINE_SUBTLE);
    c.group_box = color(d::PANEL);
    c.group_box_foreground = color(d::TEXT);
    c.accordion = color(d::PANEL);
    c.accordion_hover = color(d::HOVER);
    c.switch = color(d::LINE_STRONG);
    c.switch_thumb = color(d::TEXT);
    c.slider_bar = color(d::ACCENT_FILL);
    c.slider_thumb = color(d::TEXT);
    c.progress_bar = color(d::ACCENT_FILL);
    c.skeleton = color(d::RAISED);
    c.chart_1 = color(d::FUNCTION);
    c.chart_2 = color(d::SYSTEM);
    c.chart_3 = color(d::NOTE);
    c.chart_4 = color(d::ACCENT);
    c.chart_5 = color(d::WARNING);
}

#[cfg(test)]
mod tests {
    use aero::design as d;
    use gpui::Hsla;

    use super::{color, color_a};

    #[test]
    fn color_helpers_return_flat_opaque_and_clamped_alpha() {
        assert_eq!(color(d::ACCENT), Hsla::from(gpui::rgb(d::ACCENT)));
        assert_eq!(color(d::SUNKEN).a, 1.0);
        assert_eq!(color_a(d::ACCENT, 0.5).a, 0.5);
        assert_eq!(color_a(d::ACCENT, 2.0).a, 1.0);
        assert_eq!(color_a(d::ACCENT, -1.0).a, 0.0);
    }
}
