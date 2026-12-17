//! Top-level chrome: header, context strip, footer, workspace menu, banner
//! and the local-storage error screen.

use std::time::{SystemTime, UNIX_EPOCH};

use aero::design as d;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::ActiveTheme as _;
use gpui_component::input::{Input, InputState};

use crate::icons::{UiIcon, icon, inherited_icon};
use crate::skin::{self, Tone};

use super::AeroApp;
use super::persist;
use super::state::*;

/// Overlay border shared by menus, banners and dialogs.
pub(super) const OVERLAY_BORDER: u32 = 0x343B4A;

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Compact relative time such as `just now`, `4m ago`, `2h ago`.
pub(crate) fn relative_time(timestamp_ms: u64) -> String {
    let now = now_ms();
    if timestamp_ms == 0 || timestamp_ms >= now {
        return "just now".to_string();
    }
    let secs = (now - timestamp_ms) / 1000;
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

fn primary_modifier() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    }
}

/// Make a stable element a keyboard tab stop with the shared crisp focus ring.
/// Callers pass an explicit app-owned handle created with `.tab_stop(true)`.
/// GPUI's native focused-control Enter/Space click activation then applies to
/// the element's existing `on_click`, with no global key binding.
pub(super) fn with_focus(element: Stateful<Div>, handle: &FocusHandle) -> Stateful<Div> {
    with_focus_when(element, handle, true)
}

/// Keep an element focus-tracked so it stays in the dispatch tree, but when
/// `enabled` is false remove it from the Tab order and omit the focus ring.
/// This keeps disabled header chips from trapping keyboard focus while leaving
/// enabled controls as ordinary tab stops.
fn with_focus_when(element: Stateful<Div>, handle: &FocusHandle, enabled: bool) -> Stateful<Div> {
    let tracked = handle.clone().tab_stop(enabled);
    let element = element.track_focus(&tracked);
    if enabled {
        element.focus(|style| style.border_color(col(d::FOCUS)).shadow(skin::focus_ring()))
    } else {
        element
    }
}

// ---------------------------------------------------------------------------
// Shared presentation primitives (flat Graphite Desk language)
// ---------------------------------------------------------------------------

/// Opaque color from an `0xRRGGBB` design token.
pub(super) fn col(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// Translucent color from an `0xRRGGBB` literal.
pub(super) fn cola(hex: u32, alpha: f32) -> Hsla {
    let mut color: Hsla = rgb(hex).into();
    color.a = alpha.clamp(0.0, 1.0);
    color
}

/// Flat 6px-style status dot: solid fill, no glow, no rim.
pub(super) fn dot(hex: u32, size: f32) -> Div {
    div().flex_none().size(px(size)).rounded_full().bg(col(hex))
}

/// 1px horizontal hairline.
pub(super) fn hairline() -> Div {
    div().flex_none().h(px(1.)).w_full().bg(col(d::LINE_SUBTLE))
}

/// Font-family helpers matching the platform UI and mono families.
pub(super) trait AeroFont: Styled + Sized {
    fn mono(self, cx: &App) -> Self {
        self.font_family(cx.theme().mono_font_family.clone())
    }

    fn ui_font(self, cx: &App) -> Self {
        self.font_family(cx.theme().font_family.clone())
    }
}

impl<T: Styled> AeroFont for T {}

/// Measure one line of text in the actual UI or mono font.
pub(super) fn measure_text(
    window: &Window,
    cx: &App,
    text: &str,
    size: f32,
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
        .layout_line(text, px(size), &[run], None)
        .width
}

/// Shorten `text` with a real ellipsis when its measured width exceeds
/// `max_width`, using the actual UI or mono font.
pub(super) fn elide(
    window: &Window,
    cx: &App,
    text: &str,
    max_width: Pixels,
    size: f32,
    weight: FontWeight,
    mono: bool,
) -> String {
    let measure = |s: &str| -> Pixels { measure_text(window, cx, s, size, weight, mono) };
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

struct FlatPalette {
    bg: Option<Hsla>,
    hover_bg: Option<Hsla>,
    press_bg: Option<Hsla>,
    border: Hsla,
    hover_border: Hsla,
    press_border: Hsla,
    fg: Hsla,
    hover_fg: Hsla,
    press_fg: Hsla,
    weight: FontWeight,
}

fn flat_palette(tone: Tone, enabled: bool) -> FlatPalette {
    if !enabled {
        return FlatPalette {
            bg: Some(col(d::DISABLED_FILL)),
            hover_bg: None,
            press_bg: None,
            border: col(d::DISABLED_BORDER),
            hover_border: col(d::DISABLED_BORDER),
            press_border: col(d::DISABLED_BORDER),
            fg: col(d::DISABLED),
            hover_fg: col(d::DISABLED),
            press_fg: col(d::DISABLED),
            weight: FontWeight::MEDIUM,
        };
    }
    // Resolve every canonical role through skin's single tone recipe so
    // chrome buttons, skin buttons, and icon buttons cannot drift apart.
    let spec = skin::tone_spec(tone);
    let border = |value: Option<u32>| value.map(col).unwrap_or_else(|| cola(0x000000, 0.0));
    FlatPalette {
        bg: spec.rest_bg.map(col),
        hover_bg: spec.hover_bg.map(col),
        press_bg: spec.press_bg.map(col),
        border: border(spec.rest_border),
        hover_border: border(spec.hover_border),
        press_border: border(spec.press_border),
        fg: col(spec.rest_text),
        hover_fg: col(spec.hover_text),
        press_fg: col(spec.press_text),
        weight: spec.weight,
    }
}

/// Flat text button with explicit enabled/disabled styling and an optional
/// leading or trailing line icon. Height is caller-controlled (28–34px).
pub(super) fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    glyph: Option<(UiIcon, bool)>,
    tone: Tone,
    enabled: bool,
    height: f32,
) -> Stateful<Div> {
    let palette = flat_palette(tone, enabled);
    let label: SharedString = label.into();
    let mut element = div()
        .id(id)
        .flex_none()
        .h(px(height))
        .px(px(12.))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .rounded(px(6.))
        .border_1()
        .border_color(palette.border)
        .text_color(palette.fg)
        .text_size(px(12.))
        .font_weight(palette.weight)
        .line_height(px(16.))
        .whitespace_nowrap();
    if let Some(bg) = palette.bg {
        element = element.bg(bg);
    }
    if enabled {
        let FlatPalette {
            hover_bg,
            press_bg,
            hover_border,
            press_border,
            hover_fg,
            press_fg,
            ..
        } = palette;
        element = element.cursor_pointer().hover(move |style| {
            let mut style = style.border_color(hover_border).text_color(hover_fg);
            if let Some(bg) = hover_bg {
                style = style.bg(bg);
            }
            style
        });
        element = element
            .active(move |style| {
                let mut style = style.border_color(press_border).text_color(press_fg);
                if let Some(bg) = press_bg {
                    style = style.bg(bg);
                }
                style
            })
            .focus(|style| style.border_color(col(d::FOCUS)).shadow(skin::focus_ring()));
    }
    match glyph {
        Some((glyph, true)) => element.child(label).child(inherited_icon(glyph, 14.)),
        Some((glyph, false)) => element.child(inherited_icon(glyph, 14.)).child(label),
        None => element.child(label),
    }
}

/// Styled gpui-component input bound to `state` without the component's own
/// chrome or inner padding; callers place it inside their own sunken field
/// frame that owns padding, border, and the focus ring.
pub(super) fn flat_input(state: &Entity<InputState>) -> Input {
    Input::new(state)
        .appearance(false)
        .bordered(false)
        .focus_bordered(false)
        .cleanable(false)
        .px(px(0.))
        .py(px(0.))
}

/// Card treatment shared by dialogs (overlay fill, overlay border, one shadow).
pub(super) fn modal_frame(width: f32, max_w: Pixels, max_h: Pixels) -> Div {
    div()
        .relative()
        .flex()
        .flex_col()
        .w(px(width))
        .max_w(max_w)
        .max_h(max_h)
        .rounded(px(12.))
        .border_1()
        .border_color(col(OVERLAY_BORDER))
        .bg(col(d::OVERLAY))
        .overflow_hidden()
        .text_color(col(d::TEXT))
        .shadow(vec![BoxShadow {
            color: cola(0x000000, 0.48),
            offset: point(px(0.), px(18.)),
            blur_radius: px(48.),
            spread_radius: px(0.),
        }])
}

/// Full-window scrim that centers a dialog and swallows clicks aimed behind it.
pub(super) fn dialog_overlay(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p(px(12.))
        .bg(cola(0x040608, 0.72))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
}

/// 48px dialog header: status dot, 14px Semibold title, optional mono tag,
/// optional 28px close button; hairline below.
pub(super) fn modal_header(
    accent: u32,
    title: impl Into<SharedString>,
    tag: Option<&'static str>,
    close: Option<Stateful<Div>>,
    cx: &App,
) -> Div {
    div()
        .flex_none()
        .h(px(48.))
        .px(px(16.))
        .flex()
        .items_center()
        .gap(px(10.))
        .border_b_1()
        .border_color(col(d::LINE_SUBTLE))
        .child(dot(accent, 6.))
        .child(
            div()
                .ui_font(cx)
                .text_size(px(14.))
                .line_height(px(19.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(col(d::TEXT))
                .truncate()
                .child(title.into()),
        )
        .when_some(tag, |this, tag| {
            this.child(
                div()
                    .flex_none()
                    .mono(cx)
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(col(d::TERTIARY))
                    .child(tag),
            )
        })
        .child(div().flex_1())
        .children(close)
}

/// 56px dialog footer: `#14171E`, top hairline, right-aligned buttons.
pub(super) fn modal_footer() -> Div {
    div()
        .flex_none()
        .h(px(56.))
        .px(px(16.))
        .flex()
        .items_center()
        .justify_end()
        .gap(px(8.))
        .border_t_1()
        .border_color(col(d::LINE_SUBTLE))
        .bg(col(0x14171E))
}

/// Footer note that fills remaining footer space and wraps on two lines.
pub(super) fn modal_note(text: impl Into<SharedString>) -> Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .text_size(px(11.))
        .line_height(px(15.))
        .text_color(col(d::SECONDARY))
        .child(text.into())
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

pub(super) struct StatusReadout {
    dot: u32,
    word: &'static str,
    detail: String,
    running: bool,
}

const WORKSPACE_MENU_TOP: f32 = 54.;
const WORKSPACE_MENU_WIDTH: f32 = 400.;
const WORKSPACE_MENU_HEADER_H: f32 = 36.;
const WORKSPACE_MENU_FOOTER_H: f32 = 80.;
const WORKSPACE_MENU_ROW_H: f32 = 52.;
const WORKSPACE_MENU_ROW_GAP: f32 = 2.;
const WORKSPACE_MENU_PAD_B: f32 = 6.;
const WORKSPACE_MENU_EMPTY_H: f32 = 42.;
const WORKSPACE_MENU_WARNING_H: f32 = 22.;
const WORKSPACE_MENU_BUTTON_H: f32 = 32.;
const WORKSPACE_MENU_FOOTER_PAD: f32 = 12.;
const WORKSPACE_MENU_NOTE_H: f32 = 16.;
const WORKSPACE_MENU_FOOTER_GAP: f32 = 8.;

fn workspace_menu_card_bounds(
    viewport: Size<Pixels>,
    right_offset: f32,
    recents_len: usize,
    running: bool,
) -> Bounds<Pixels> {
    let menu_max_h = (viewport.height - px(150.)).min(px(430.)).max(px(220.));
    let menu_max_w = (viewport.width - px(24.)).max(px(260.));
    let width = px(WORKSPACE_MENU_WIDTH).min(menu_max_w);
    let gap = px(WORKSPACE_MENU_ROW_GAP);
    let scroll_content = if recents_len == 0 {
        px(WORKSPACE_MENU_EMPTY_H + WORKSPACE_MENU_PAD_B)
            + if running {
                gap + px(WORKSPACE_MENU_WARNING_H)
            } else {
                px(0.)
            }
    } else {
        px(recents_len as f32 * WORKSPACE_MENU_ROW_H
            + (recents_len - 1) as f32 * WORKSPACE_MENU_ROW_GAP
            + WORKSPACE_MENU_PAD_B)
            + if running {
                gap + px(WORKSPACE_MENU_WARNING_H)
            } else {
                px(0.)
            }
    };
    let natural = px(WORKSPACE_MENU_HEADER_H + 1. + WORKSPACE_MENU_FOOTER_H) + scroll_content;
    let height = natural.min(menu_max_h);
    Bounds {
        origin: point(
            viewport.width - px(right_offset) - width,
            px(WORKSPACE_MENU_TOP),
        ),
        size: size(width, height),
    }
}

fn workspace_menu_controls_contain(bounds: &Bounds<Pixels>, position: Point<Pixels>) -> bool {
    if !bounds.contains(&position) {
        return false;
    }
    let rows_top = bounds.origin.y + px(WORKSPACE_MENU_HEADER_H);
    let rows_bottom = bounds.bottom() - px(1. + WORKSPACE_MENU_FOOTER_H);
    if position.y >= rows_top && position.y <= rows_bottom {
        return true;
    }
    let button_bottom = bounds.bottom()
        - px(WORKSPACE_MENU_FOOTER_PAD + WORKSPACE_MENU_NOTE_H + WORKSPACE_MENU_FOOTER_GAP);
    let button_top = button_bottom - px(WORKSPACE_MENU_BUTTON_H);
    let button_left = bounds.origin.x + px(WORKSPACE_MENU_FOOTER_PAD);
    let button_right = bounds.right() - px(WORKSPACE_MENU_FOOTER_PAD);
    position.y >= button_top
        && position.y <= button_bottom
        && position.x >= button_left
        && position.x <= button_right
}

impl AeroApp {
    fn status_readout(&self) -> StatusReadout {
        if let Some(run) = self.run.as_ref() {
            return StatusReadout {
                dot: d::ACCENT,
                word: "RUNNING",
                detail: run.pending_label(),
                running: true,
            };
        }
        if self.model_discovering && self.model.id.trim().is_empty() {
            return StatusReadout {
                dot: d::ACCENT,
                word: "DISCOVERING",
                detail: "Looking for your Pi models…".to_string(),
                running: false,
            };
        }
        if let Some(err) = self.graph_doc.error.as_ref() {
            return StatusReadout {
                dot: d::DANGER,
                word: "SAVE FAILED",
                detail: if self.workspace.is_some() {
                    format!("Graph autosave failed: {err}")
                } else {
                    format!("Local draft save failed: {err}")
                },
                running: false,
            };
        }
        let Some(_ws) = self.workspace.as_ref() else {
            let draft = self.graph_doc.title == "Local draft"
                || self.local_draft_loaded
                || !self.graph_doc.pristine;
            let save = if self.graph_doc.write_seq.is_some() {
                "Saving local draft…"
            } else if self.graph_doc.dirty {
                "Unsaved draft changes"
            } else if draft {
                "Local draft autosaved"
            } else {
                "Starter preview"
            };
            return StatusReadout {
                dot: if self.graph_doc.dirty || self.graph_doc.write_seq.is_some() {
                    d::WARNING
                } else {
                    d::SUCCESS
                },
                word: "READY",
                detail: if draft {
                    format!("{save} · choose a workspace to build")
                } else {
                    format!(
                        "{save} · choose a workspace folder — edits made now are kept as a local draft"
                    )
                },
                running: false,
            };
        };
        if self.model.id.trim().is_empty() {
            return StatusReadout {
                dot: d::WARNING,
                word: "NO MODEL",
                detail: "Click the model chip to choose one".to_string(),
                running: false,
            };
        }
        match self.view {
            // The document bar and transcript toolbar directly below already
            // own the title, saved state and chat name; keep the context strip
            // for unique global state (running, errors, missing model, panels).
            MainView::Tab(Tab::Graph) => StatusReadout {
                dot: if self.graph_doc.dirty || self.graph_doc.write_seq.is_some() {
                    d::WARNING
                } else {
                    d::SUCCESS
                },
                word: "READY",
                detail: String::new(),
                running: false,
            },
            MainView::Tab(Tab::Chat) => StatusReadout {
                dot: d::SUCCESS,
                word: "READY",
                detail: String::new(),
                running: false,
            },
            MainView::Picker => StatusReadout {
                dot: d::ACCENT,
                word: "MODEL",
                detail: "Choosing a model and its settings".to_string(),
                running: false,
            },
            MainView::Dictate => StatusReadout {
                dot: d::ACCENT,
                word: "DICTATE",
                detail: "Dictation open — apply or close it to edit or run".to_string(),
                running: false,
            },
            MainView::Selection => StatusReadout {
                dot: d::ACCENT,
                word: "SELECTION",
                detail: "Captured region open — send, apply or close it to edit or run".to_string(),
                running: false,
            },
            MainView::ActionPanel => StatusReadout {
                dot: if self
                    .action_panel_guard
                    .as_ref()
                    .is_some_and(|guard| guard.action.build)
                {
                    d::WARNING
                } else {
                    d::ACCENT
                },
                word: "ACTION",
                detail: "Action panel open — run or close it to edit or switch".to_string(),
                running: false,
            },
        }
    }

    // -- Header -------------------------------------------------------------

    pub(super) fn render_header(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let compact = window.viewport_size().width < px(d::COMPACT_WIDTH);
        let gutter = if compact { 12. } else { 16. };
        let active_tab = match self.view {
            MainView::Tab(tab) => Some(tab),
            MainView::Picker => Some(self.return_tab),
            MainView::Dictate => Some(self.return_tab),
            MainView::Selection => Some(self.return_tab),
            MainView::ActionPanel => Some(self.return_tab),
        };

        let graph_tab = with_focus(
            tab_button(
                "tab-graph",
                "Graph",
                UiIcon::Graph,
                active_tab == Some(Tab::Graph),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.request_tab(Tab::Graph, window, cx);
            })),
            &self.focus_graph_tab,
        );

        let chat_tab = with_focus(
            tab_button(
                "tab-chat",
                "Chat",
                UiIcon::Chat,
                active_tab == Some(Tab::Chat),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.request_tab(Tab::Chat, window, cx);
            })),
            &self.focus_chat_tab,
        );

        // -- Workspace selector ---------------------------------------------
        let workspace_name = self
            .workspace
            .as_ref()
            .map(|ws| ws.name.clone())
            .unwrap_or_else(|| "Choose folder…".to_string());
        let workspace_has_value = self.workspace.is_some();
        let ws_menu_open = self.workspace_menu_open;
        let ws_locked = self.is_running()
            || self.is_dictating()
            || self.is_selecting()
            || self.is_action_busy();

        let ws_over = "WORKSPACE".to_string();
        let ws_min = if compact { 132. } else { 136. };
        let ws_max = if compact { 196. } else { 220. };
        let ws_dot = !workspace_has_value;
        let ws_fixed = 20. + 8. + 14. + if ws_dot { 12. } else { 0. };
        let ws_value = elide(
            window,
            cx,
            &workspace_name,
            px(ws_max - ws_fixed),
            12.,
            FontWeight::MEDIUM,
            false,
        );
        let ws_value_w = measure_text(window, cx, &ws_value, 12., FontWeight::MEDIUM, false);
        let ws_over_w = measure_text(window, cx, &ws_over, 11., FontWeight::SEMIBOLD, true);
        let ws_w = (ws_value_w.max(ws_over_w) + px(ws_fixed)).clamp(px(ws_min), px(ws_max));
        let ws_fg = if ws_locked {
            d::DISABLED
        } else if ws_menu_open {
            d::ACCENT_TEXT
        } else if !workspace_has_value {
            d::SECONDARY
        } else {
            d::TEXT
        };
        let ws_over_fg = if ws_locked {
            d::DISABLED
        } else if ws_menu_open {
            d::ACCENT_TEXT
        } else {
            d::TERTIARY
        };
        let ws_chevron_fg = if ws_locked {
            d::DISABLED
        } else if ws_menu_open {
            d::ACCENT_TEXT
        } else {
            d::TERTIARY
        };

        let workspace_chip = with_focus_when(
            div()
                .id("workspace-chip")
                .flex_none()
                .h(px(34.))
                .w(ws_w)
                .px(px(10.))
                .flex()
                .items_center()
                .gap(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(col(d::LINE))
                .bg(col(d::PANEL))
                .when(ws_locked, |this| {
                    this.bg(col(d::DISABLED_FILL))
                        .border_color(col(d::DISABLED_BORDER))
                })
                .when(!ws_locked && ws_menu_open, |this| {
                    this.bg(col(d::SELECTED))
                        .border_color(col(d::ACCENT_BORDER))
                        .cursor_pointer()
                        .hover(|style| style.border_color(col(d::ACCENT)))
                })
                .when(!ws_locked && !ws_menu_open, |this| {
                    let missing = !workspace_has_value;
                    this.cursor_pointer().hover(move |style| {
                        let style = style.bg(col(d::HOVER));
                        if missing {
                            style.border_color(col(d::WARNING))
                        } else {
                            style.border_color(col(d::LINE_STRONG))
                        }
                    })
                })
                .when(
                    !ws_locked && !ws_menu_open && !workspace_has_value,
                    |this| this.border_color(cola(d::WARNING, 0.6)),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.toggle_workspace_menu(cx);
                }))
                .when(ws_dot, |this| {
                    this.child(dot(if ws_locked { d::DISABLED } else { d::WARNING }, 6.))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .mono(cx)
                                .text_size(px(11.))
                                .line_height(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(col(ws_over_fg))
                                .truncate()
                                .child(ws_over),
                        )
                        .child(
                            div()
                                .ui_font(cx)
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .font_weight(if ws_menu_open && !ws_locked {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(col(ws_fg))
                                .truncate()
                                .child(ws_value),
                        ),
                )
                .child(icon(UiIcon::ChevronDown, 14., col(ws_chevron_fg))),
            &self.focus_workspace_chip,
            !ws_locked,
        );

        // -- Model selector -------------------------------------------------
        let model_label = if self.model_discovering && self.model.id.trim().is_empty() {
            "Finding models…".to_string()
        } else if self.model.id.trim().is_empty() {
            "Choose model…".to_string()
        } else {
            model_display_label(&self.model)
        };
        let model_missing = self.model.id.trim().is_empty();
        let model_attention = self.model_attention || model_missing;
        let picker_open = self.view == MainView::Picker;
        let model_locked = self.is_running() || self.is_dictating() || self.is_action_busy();

        let model_over = format!(
            "MODEL · {}",
            source_title(&self.model.source).to_uppercase()
        );
        let model_min = if compact { 156. } else { 168. };
        let model_max = if compact { 236. } else { 260. };
        let model_fixed = 20. + 8. + 14. + if model_attention { 12. } else { 0. };
        let model_value = elide(
            window,
            cx,
            &model_label,
            px(model_max - model_fixed),
            12.,
            FontWeight::MEDIUM,
            false,
        );
        let model_value_w = measure_text(window, cx, &model_value, 12., FontWeight::MEDIUM, false);
        let model_over_w = measure_text(window, cx, &model_over, 11., FontWeight::SEMIBOLD, true);
        let model_w =
            (model_value_w.max(model_over_w) + px(model_fixed)).clamp(px(model_min), px(model_max));
        let model_fg = if model_locked {
            d::DISABLED
        } else if picker_open {
            d::ACCENT_TEXT
        } else if model_missing {
            d::SECONDARY
        } else {
            d::TEXT
        };
        let model_over_fg = if model_locked {
            d::DISABLED
        } else if picker_open {
            d::ACCENT_TEXT
        } else {
            d::TERTIARY
        };
        let model_chevron_fg = if model_locked {
            d::DISABLED
        } else if picker_open {
            d::ACCENT_TEXT
        } else {
            d::TERTIARY
        };

        let model_chip = with_focus_when(
            div()
                .id("model-chip")
                .flex_none()
                .h(px(34.))
                .w(model_w)
                .px(px(10.))
                .flex()
                .items_center()
                .gap(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(col(d::LINE))
                .bg(col(d::PANEL))
                .when(model_locked, |this| {
                    this.bg(col(d::DISABLED_FILL))
                        .border_color(col(d::DISABLED_BORDER))
                })
                .when(!model_locked && picker_open, |this| {
                    this.bg(col(d::SELECTED))
                        .border_color(col(d::ACCENT_BORDER))
                        .cursor_pointer()
                        .hover(|style| style.border_color(col(d::ACCENT)))
                })
                .when(!model_locked && !picker_open, |this| {
                    this.cursor_pointer().hover(move |style| {
                        let style = style.bg(col(d::HOVER));
                        if model_attention {
                            style.border_color(col(d::WARNING))
                        } else {
                            style.border_color(col(d::LINE_STRONG))
                        }
                    })
                })
                .when(!model_locked && !picker_open && model_attention, |this| {
                    this.border_color(cola(d::WARNING, 0.6))
                })
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.activate_model_chip(window, cx);
                }))
                .when(model_attention, |this| {
                    this.child(dot(
                        if model_locked {
                            d::DISABLED
                        } else {
                            d::WARNING
                        },
                        6.,
                    ))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .mono(cx)
                                .text_size(px(11.))
                                .line_height(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(col(model_over_fg))
                                .truncate()
                                .child(model_over),
                        )
                        .child(
                            div()
                                .ui_font(cx)
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .font_weight(if picker_open && !model_locked {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(col(model_fg))
                                .truncate()
                                .child(model_value),
                        ),
                )
                .child(icon(UiIcon::ChevronDown, 14., col(model_chevron_fg))),
            &self.focus_model_chip,
            !model_locked,
        );

        div()
            .flex_none()
            .h(px(48.))
            .px(px(gutter))
            .flex()
            .items_center()
            .gap(px(8.))
            .bg(col(d::SHELL))
            .border_b_1()
            .border_color(col(d::LINE_SUBTLE))
            // Capture-phase guard registered during header paint, before the
            // editor's window mouse listener. It dismisses outside presses and
            // consumes presses over non-control card areas so the canvas or
            // toolbar underneath can never receive them while the popover is
            // open (including Draw mode's global capture handler).
            .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                if !this.workspace_menu_open || this.modal.is_some() || this.rail_dialog_open(cx) {
                    return;
                }
                let viewport = window.viewport_size();
                let compact = viewport.width < px(d::COMPACT_WIDTH);
                let gutter = if compact { 12. } else { 16. };
                let right_offset =
                    gutter + this.model_chip_estimated_width(window, &*cx, compact) + 8.;
                let bounds = workspace_menu_card_bounds(
                    viewport,
                    right_offset,
                    this.recents.len(),
                    this.is_running(),
                );
                if !bounds.contains(&event.position) {
                    cx.stop_propagation();
                    this.workspace_menu_open = false;
                    this.focus_active_panel_in(window, cx);
                    cx.notify();
                    return;
                }
                if event.button == MouseButton::Left
                    && workspace_menu_controls_contain(&bounds, event.position)
                {
                    return;
                }
                cx.stop_propagation();
            }))
            .child(brand_mark(cx).mr(px(4.)))
            .child(
                div()
                    .flex_none()
                    .h(px(32.))
                    .p(px(2.))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .rounded(px(8.))
                    .bg(col(d::SUNKEN))
                    .border_1()
                    .border_color(col(d::LINE_SUBTLE))
                    .child(graph_tab)
                    .child(chat_tab),
            )
            .child(div().flex_1().min_w(px(8.)))
            .child(workspace_chip)
            .child(model_chip)
    }

    pub(super) fn activate_model_chip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_dictating() {
            self.open_picker(window, cx);
        } else if self.view == MainView::Picker {
            self.close_picker(cx);
            self.restore_focus_after_picker(window, cx);
            cx.notify();
        } else {
            self.open_picker(window, cx);
        }
    }

    /// Ordered keyboard scope for the open workspace menu: visible recents
    /// (bounded by the fixed handle array) followed by Choose folder.
    pub(super) fn workspace_menu_focus_handles(&self) -> Vec<FocusHandle> {
        let mut handles =
            Vec::with_capacity(self.recents.len().min(self.focus_workspace_rows.len()) + 1);
        for handle in self
            .focus_workspace_rows
            .iter()
            .take(self.recents.len().min(self.focus_workspace_rows.len()))
        {
            handles.push(handle.clone());
        }
        handles.push(self.focus_workspace_choose.clone());
        handles
    }

    pub(super) fn close_workspace_menu_with_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.workspace_menu_open {
            return;
        }
        self.workspace_menu_open = false;
        if self.modal.is_some() || self.rail_dialog_open(cx) {
            cx.notify();
            return;
        }
        if self.view == MainView::Tab(Tab::Graph) {
            self.focus_workspace_chip.focus(window);
        } else {
            // Keep Chat composer continuation intact after pointer-opened menus.
            self.focus_active_panel_in(window, cx);
        }
        cx.notify();
    }

    // -- Context strip ------------------------------------------------------

    pub(super) fn render_status_strip(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let readout = self.status_readout();
        let running = readout.running;
        let compact = window.viewport_size().width < px(d::COMPACT_WIDTH);
        let gutter = if compact { 12. } else { 16. };

        let marker: AnyElement = if running {
            div()
                .flex_none()
                .child(dot(readout.dot, 6.))
                .with_animation(
                    "status-running-dot",
                    Animation::new(std::time::Duration::from_millis(900)).repeat(),
                    |element, delta| {
                        let pulse = (delta * std::f32::consts::PI).sin().abs();
                        element.opacity(0.55 + 0.45 * pulse)
                    },
                )
                .into_any_element()
        } else {
            dot(readout.dot, 6.).into_any_element()
        };

        let word_width = measure_text(window, cx, readout.word, 11., FontWeight::SEMIBOLD, true);
        let inner_width = window.viewport_size().width - px(gutter * 2.);
        let detail_budget = (inner_width - px(6. + 8. + 8.) - word_width).max(px(80.));
        let detail = if readout.detail.is_empty() {
            String::new()
        } else {
            elide(
                window,
                cx,
                &readout.detail,
                detail_budget,
                11.5,
                FontWeight::NORMAL,
                false,
            )
        };

        div()
            .flex_none()
            .h(px(30.))
            .px(px(gutter))
            .flex()
            .items_center()
            .gap(px(8.))
            .bg(col(d::GRAPH))
            .border_b_1()
            .border_color(col(d::LINE_SUBTLE))
            .child(marker)
            .child(
                div()
                    .flex_none()
                    .mono(cx)
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(col(readout.dot))
                    .child(readout.word),
            )
            .when(!detail.is_empty(), |this| {
                this.child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .ui_font(cx)
                        .text_size(px(11.5))
                        .line_height(px(16.))
                        .text_color(col(d::SECONDARY))
                        .child(detail),
                )
            })
    }

    // -- Footer -------------------------------------------------------------

    pub(super) fn render_footer(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let modifier = primary_modifier();
        let gutter = if window.viewport_size().width < px(d::COMPACT_WIDTH) {
            12.
        } else {
            16.
        };
        let hints = format!(
            "{modifier}+1 Graph · {modifier}+2 Chat · {modifier}+B Build graph · {modifier}+N New chat · {modifier}+O Open · {modifier}+S Save As"
        );
        div()
            .flex_none()
            .h(px(24.))
            .px(px(gutter))
            .flex()
            .items_center()
            .gap(px(10.))
            .bg(col(d::GRAPH))
            .border_t_1()
            .border_color(col(d::LINE_SUBTLE))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .mono(cx)
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(col(d::TERTIARY))
                    .child(hints),
            )
            .child(
                div()
                    .flex_none()
                    .mono(cx)
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(col(d::TERTIARY))
                    .child("aero 0.1 · local-first agent + graph studio"),
            )
    }

    // -- Workspace menu -----------------------------------------------------

    pub(super) fn render_workspace_menu(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let running = self.is_running();
        let modifier = primary_modifier();
        let current_path = self.workspace.as_ref().map(|ws| ws.path.clone());
        let viewport = window.viewport_size();
        let compact = viewport.width < px(d::COMPACT_WIDTH);
        let gutter = if compact { 12. } else { 16. };
        let menu_max_h = (viewport.height - px(150.)).min(px(430.)).max(px(220.));
        let menu_max_w = (viewport.width - px(24.)).max(px(260.));
        // Anchor under the workspace selector: offset from the right edge by
        // the model selector width plus its gap and the header gutter.
        let model_chip_w = self.model_chip_estimated_width(window, cx, compact);
        let right_offset = gutter + model_chip_w + 8.;

        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, path) in self.recents.iter().enumerate() {
            let is_current = current_path.as_ref() == Some(path);
            let exists = std::fs::canonicalize(path)
                .map(|p| p.is_dir())
                .unwrap_or(false);
            let name = persist::workspace_display_name(path);
            let full = path.display().to_string();
            let path_for_click = path.clone();
            let missing = !exists;

            let name_fg = if is_current && !missing {
                d::ACCENT_TEXT
            } else if missing {
                d::DISABLED
            } else {
                d::TEXT
            };
            let meta_fg = if is_current && !missing {
                d::SECONDARY
            } else if missing {
                d::DISABLED
            } else {
                d::TERTIARY
            };

            let row = div()
                .id(("ws-recent", index))
                .relative()
                .flex_none()
                .w_full()
                .h(px(52.))
                .pl(px(12.))
                .pr(px(10.))
                .flex()
                .items_center()
                .gap(px(10.))
                .rounded(px(6.))
                // A full in-bounds border keeps the focus ring visible inside
                // the clipped scroll region, including on the first and last
                // rows. The current-row accent bar is drawn as an overlay so
                // the resting layout matches the former left-only border.
                .border_2()
                .border_color(cola(0x000000, 0.0))
                .when(is_current && !missing, |this| {
                    this.bg(col(d::SELECTED)).child(
                        div()
                            .absolute()
                            .left(px(0.))
                            .top(px(0.))
                            .bottom(px(0.))
                            .w(px(2.))
                            .rounded_l(px(6.))
                            .bg(col(d::ACCENT)),
                    )
                })
                .when(!is_current && !missing, |this| {
                    this.cursor_pointer().hover(|style| style.bg(col(d::HOVER)))
                })
                .when(missing, |this| this.cursor_default())
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.choose_recent_workspace(path_for_click.clone(), window, cx);
                }))
                .child(dot(
                    if missing {
                        d::DANGER
                    } else if is_current {
                        d::ACCENT
                    } else {
                        d::SECONDARY
                    },
                    6.,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .ui_font(cx)
                                        .text_size(px(12.5))
                                        .line_height(px(17.))
                                        .font_weight(if is_current {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(col(name_fg))
                                        .truncate()
                                        .child(name),
                                )
                                .when(!exists, |this| {
                                    this.child(
                                        div()
                                            .flex_none()
                                            .mono(cx)
                                            .text_size(px(11.))
                                            .line_height(px(16.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(col(d::DANGER))
                                            .child("MISSING"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .mono(cx)
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .text_color(col(meta_fg))
                                .truncate()
                                .child(full),
                        ),
                );
            let row = if let Some(handle) = self.focus_workspace_rows.get(index) {
                with_focus(row, handle)
            } else {
                row
            };
            rows.push(row.into_any_element());
        }

        if rows.is_empty() {
            rows.push(
                div()
                    .flex_none()
                    .h(px(WORKSPACE_MENU_EMPTY_H))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .ui_font(cx)
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(col(d::SECONDARY))
                    .whitespace_nowrap()
                    .truncate()
                    .child("No recent folders yet — choose a folder below.")
                    .into_any_element(),
            );
        }

        let has_workspace = self.workspace.is_some();
        let choose_icon = has_workspace.then_some((UiIcon::Folder, false));
        let choose_tone = if has_workspace {
            Tone::Secondary
        } else {
            Tone::Primary
        };
        let card = div()
            .id("ws-menu-card")
            .occlude()
            .absolute()
            .top(px(54.))
            .right(px(right_offset))
            .w(px(400.))
            .max_w(px(menu_max_w.into()))
            .max_h(px(menu_max_h.into()))
            .flex()
            .flex_col()
            .rounded(px(12.))
            .border_1()
            .border_color(col(OVERLAY_BORDER))
            .bg(col(d::OVERLAY))
            .overflow_hidden()
            .text_color(col(d::TEXT))
            .shadow(vec![BoxShadow {
                color: cola(0x000000, 0.48),
                offset: point(px(0.), px(18.)),
                blur_radius: px(48.),
                spread_radius: px(0.),
            }])
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(14.))
                    .pt(px(12.))
                    .pb(px(8.))
                    .child(
                        div()
                            .flex_none()
                            .mono(cx)
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(col(d::TERTIARY))
                            .child("WORKSPACE"),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(col(d::TERTIARY))
                            .child("trusted folder for this session"),
                    ),
            )
            .child(
                div()
                    .id("ws-menu-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .track_scroll(&self.workspace_menu_scroll)
                    .px(px(6.))
                    .pb(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(rows)
                    .when(running, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .h(px(WORKSPACE_MENU_WARNING_H))
                                .px(px(8.))
                                .flex()
                                .items_center()
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .text_color(col(d::WARNING))
                                .whitespace_nowrap()
                                .truncate()
                                .child("Stop the current reply before switching workspaces."),
                        )
                    }),
            )
            .child(hairline())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(12.))
                    .child(with_focus(
                        button(
                            "ws-choose-folder",
                            "Choose folder…",
                            choose_icon,
                            choose_tone,
                            true,
                            32.,
                        )
                        .w_full()
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.choose_workspace_folder(window, cx);
                        })),
                        &self.focus_workspace_choose,
                    ))
                    .child(
                        div()
                            .flex_none()
                            .h(px(WORKSPACE_MENU_NOTE_H))
                            .truncate()
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(col(d::TERTIARY))
                            .child(format!(
                                "Saves graph, chats & memory privately · {modifier}+O opens graph files"
                            )),
                    ),
            );

        div()
            .id("workspace-menu-layer")
            .occlude()
            .absolute()
            .inset_0()
            .child(
                div()
                    .id("workspace-menu-backdrop")
                    .occlude()
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if this.workspace_menu_open {
                                this.workspace_menu_open = false;
                                this.focus_active_panel_in(window, cx);
                                cx.notify();
                            }
                        }),
                    )
                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation()),
            )
            .child(card)
    }

    /// Estimated width of the model selector for anchoring the workspace menu.
    fn model_chip_estimated_width(&self, window: &Window, cx: &App, compact: bool) -> f32 {
        let model_label = if self.model_discovering && self.model.id.trim().is_empty() {
            "Finding models…".to_string()
        } else if self.model.id.trim().is_empty() {
            "Choose model…".to_string()
        } else {
            model_display_label(&self.model)
        };
        let model_attention = self.model_attention || self.model.id.trim().is_empty();
        let model_over = format!(
            "MODEL · {}",
            source_title(&self.model.source).to_uppercase()
        );
        let model_min = if compact { 156. } else { 168. };
        let model_max = if compact { 236. } else { 260. };
        let model_fixed = 20. + 8. + 14. + if model_attention { 12. } else { 0. };
        let model_value = elide(
            window,
            cx,
            &model_label,
            px(model_max - model_fixed),
            12.,
            FontWeight::MEDIUM,
            false,
        );
        let value_w = measure_text(window, cx, &model_value, 12., FontWeight::MEDIUM, false);
        let over_w = measure_text(window, cx, &model_over, 11., FontWeight::SEMIBOLD, true);
        (value_w.max(over_w) + px(model_fixed))
            .clamp(px(model_min), px(model_max))
            .into()
    }

    // -- Banner -------------------------------------------------------------

    pub(super) fn render_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let banner = self.banner.as_ref()?;
        let (accent, glyph) = match banner.kind {
            BannerKind::Info => (d::ACCENT, UiIcon::Info),
            BannerKind::Success => (d::SUCCESS, UiIcon::Check),
            BannerKind::Error => (d::DANGER, UiIcon::Warning),
        };
        let card = div()
            .id("aero-banner")
            .flex()
            .min_w(px(280.))
            .max_w(px(720.))
            .rounded(px(8.))
            .border_1()
            .border_color(col(OVERLAY_BORDER))
            .bg(col(d::OVERLAY))
            .overflow_hidden()
            .text_color(col(d::TEXT))
            .shadow(vec![BoxShadow {
                color: cola(0x000000, 0.42),
                offset: point(px(0.), px(8.)),
                blur_radius: px(24.),
                spread_radius: px(0.),
            }])
            .child(div().flex_none().w(px(3.)).bg(col(accent)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .pl(px(9.))
                    .pr(px(6.))
                    .py(px(6.))
                    .child(icon(glyph, 16., col(accent)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .ui_font(cx)
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .text_color(col(d::TEXT))
                            .child(banner.text.clone()),
                    )
                    .child(
                        skin::icon_button("banner-dismiss", UiIcon::Close, Tone::Quiet, true)
                            .on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| this.dismiss_banner(cx)),
                            ),
                    ),
            );

        Some(
            div()
                .id("aero-banner-layer")
                .absolute()
                .bottom(px(36.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px(px(24.))
                .child(card)
                .into_any_element(),
        )
    }

    // -- Store error screen -------------------------------------------------

    pub(super) fn render_store_error(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let message = self
            .store_error
            .clone()
            .unwrap_or_else(|| "Local storage is unavailable.".to_string());
        let viewport = window.viewport_size();
        let max_w = (viewport.width - px(24.)).max(px(320.));
        let max_h = (viewport.height - px(48.)).max(px(240.));
        let card = modal_frame(560., max_w, max_h)
            .child(modal_header(
                d::DANGER,
                "Local storage unavailable",
                None,
                None,
                cx,
            ))
            .child(
                div()
                    .id("store-error-body")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .p(px(16.))
                            .child(
                                div()
                                    .ui_font(cx)
                                    .text_size(px(12.5))
                                    .line_height(px(19.))
                                    .text_color(col(d::TEXT))
                                    .child("aero keeps its settings, chats, workspace memory and graphs in a private local data folder. It could not be opened, so nothing can be saved yet."),
                            )
                            .child(
                                div()
                                    .id("store-error-scroll")
                                    .max_h(px(220.))
                                    .overflow_y_scroll()
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(col(d::LINE_SUBTLE))
                                    .bg(col(d::SUNKEN))
                                    .p(px(12.))
                                    .mono(cx)
                                    .text_size(px(12.))
                                    .line_height(px(19.))
                                    .text_color(col(d::TERTIARY))
                                    .child(message),
                            )
                            .child(
                                div()
                                    .ui_font(cx)
                                    .text_size(px(11.5))
                                    .line_height(px(17.))
                                    .text_color(col(d::SECONDARY))
                                    .child("Check permissions for your local data folder, then choose Retry. Your workspace files are never modified by this."),
                            ),
                    ),
            )
            .child(
                modal_footer()
                    .child(with_focus(
                        button("store-quit", "Quit", None, Tone::Secondary, true, 32.).on_click(
                            |_: &ClickEvent, _: &mut Window, cx: &mut App| cx.quit(),
                        ),
                        &self.focus_store_quit,
                    ))
                    .child(with_focus(
                        button("store-retry", "Retry", None, Tone::Primary, true, 32.).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.on_retry_store(window, cx)
                            }),
                        ),
                        &self.focus_store_retry,
                    )),
            );
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p(px(12.))
            .bg(col(d::SHELL))
            .child(card)
    }
}

fn brand_mark(cx: &App) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.))
        .child(
            div()
                .ui_font(cx)
                .text_size(px(18.))
                .line_height(px(24.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(col(d::TEXT))
                .child("aero"),
        )
        .child(
            div()
                .flex_none()
                .size(px(5.))
                .mt(px(2.))
                .rounded_full()
                .bg(col(d::ACCENT)),
        )
}

fn tab_button(id: &'static str, label: &'static str, glyph: UiIcon, active: bool) -> Stateful<Div> {
    let (fg, icon_fg, weight) = if active {
        (d::ACCENT_TEXT, d::ACCENT, FontWeight::SEMIBOLD)
    } else {
        (d::SECONDARY, d::SECONDARY, FontWeight::MEDIUM)
    };
    div()
        .id(id)
        .flex_none()
        .h(px(28.))
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(6.))
        .rounded(px(6.))
        .border_1()
        .when(active, |this| {
            this.bg(col(d::SELECTED))
                .border_color(col(d::ACCENT_BORDER))
                .cursor_pointer()
        })
        .when(!active, |this| {
            this.border_color(cola(0x000000, 0.0))
                .cursor_pointer()
                .hover(|style| style.bg(col(d::HOVER)))
                .active(|style| style.bg(col(d::RAISED)))
        })
        .child(icon(glyph, 14., col(icon_fg)))
        .child(
            div()
                .text_size(px(12.))
                .line_height(px(16.))
                .font_weight(weight)
                .text_color(col(fg))
                .child(label),
        )
}

#[cfg(test)]
mod tests {
    use super::{flat_palette, workspace_menu_card_bounds, workspace_menu_controls_contain};
    use crate::skin::Tone;
    use aero::design as d;
    use gpui::{point, px, size};

    #[test]
    fn workspace_menu_bounds_and_controls_match_layout() {
        let viewport = size(px(1320.), px(860.));
        let bounds = workspace_menu_card_bounds(viewport, 100., 1, false);
        assert_eq!(bounds.origin, point(px(820.), px(54.)));
        assert_eq!(bounds.size, size(px(400.), px(175.)));

        // Recent row and Choose folder button remain interactive.
        assert!(workspace_menu_controls_contain(
            &bounds,
            point(px(900.), px(100.))
        ));
        assert!(workspace_menu_controls_contain(
            &bounds,
            point(px(900.), px(177.))
        ));
        // Header, lower helper note, card margins and the page behind consume or dismiss.
        assert!(!workspace_menu_controls_contain(
            &bounds,
            point(px(900.), px(70.))
        ));
        assert!(!workspace_menu_controls_contain(
            &bounds,
            point(px(900.), px(215.))
        ));
        assert!(!workspace_menu_controls_contain(
            &bounds,
            point(px(700.), px(100.))
        ));
    }

    #[test]
    fn workspace_menu_bounds_cover_empty_running_and_scrolled_rows() {
        let viewport = size(px(1320.), px(860.));
        // Single-line empty copy is exactly WORKSPACE_MENU_EMPTY_H high.
        let empty = workspace_menu_card_bounds(viewport, 100., 0, false);
        assert_eq!(empty.size.height, px(165.));
        // Running warning adds one explicit 22px row plus the 2px gap.
        let empty_running = workspace_menu_card_bounds(viewport, 100., 0, true);
        assert_eq!(empty_running.size.height, px(189.));
        // Many recents hit the 430px cap and scroll inside the card.
        let many = workspace_menu_card_bounds(viewport, 100., 8, false);
        assert_eq!(many.size.height, px(430.));

        // Choose folder button region of the empty card matches the footer.
        assert!(workspace_menu_controls_contain(
            &empty,
            point(px(900.), px(165.))
        ));
        assert!(!workspace_menu_controls_contain(
            &empty,
            point(px(900.), px(200.))
        ));
        assert!(!workspace_menu_controls_contain(
            &empty,
            point(px(900.), px(70.))
        ));
        // Scrolled row viewport and pinned footer button stay interactive.
        assert!(workspace_menu_controls_contain(
            &many,
            point(px(900.), px(100.))
        ));
        assert!(workspace_menu_controls_contain(
            &many,
            point(px(900.), px(430.))
        ));
        assert!(!workspace_menu_controls_contain(
            &many,
            point(px(900.), px(410.))
        ));
    }

    #[test]
    fn chrome_active_tones_resolve_through_shared_skin_recipe() {
        for tone in [
            Tone::Primary,
            Tone::Secondary,
            Tone::Quiet,
            Tone::Selected,
            Tone::Destructive,
            Tone::DangerOutline,
        ] {
            let palette = flat_palette(tone, true);
            let spec = crate::skin::tone_spec(tone);
            let to_hsla = |hex: u32| -> gpui::Hsla { gpui::rgb(hex).into() };
            assert_eq!(palette.bg, spec.rest_bg.map(to_hsla));
            assert_eq!(palette.hover_bg, spec.hover_bg.map(to_hsla));
            assert_eq!(palette.press_bg, spec.press_bg.map(to_hsla));
            assert_eq!(palette.fg, to_hsla(spec.rest_text));
            assert_eq!(palette.hover_fg, to_hsla(spec.hover_text));
            assert_eq!(palette.press_fg, to_hsla(spec.press_text));
            assert_eq!(palette.weight, spec.weight);
        }
        let disabled = flat_palette(Tone::Primary, false);
        assert_eq!(disabled.fg, gpui::rgb(d::DISABLED).into());
        assert!(disabled.hover_bg.is_none());
        assert!(disabled.press_bg.is_none());
    }
}
