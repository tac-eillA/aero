//! Top-level chrome: header, LCD status strip, footer, workspace menu, banner
//! and the local-storage error screen.

use std::time::{SystemTime, UNIX_EPOCH};

use gpui::prelude::FluentBuilder as _;
use gpui::*;

use crate::skin::{self, AQUA, DEEP, EDGE, INK, LCD, LIME, MUTED, PAPER, STEEL, Tone, VIOLET};

use super::AeroApp;
use super::persist;
use super::state::*;
use super::ui::{self, AeroStyled as _};

/// Danger red used for errors and destructive accents outside the skin palette.
pub(crate) const DANGER: u32 = 0xff6b5e;
/// Warm amber used for "needs attention" hints.
pub(crate) const AMBER: u32 = 0xffc451;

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

pub(super) struct StatusReadout {
    led: u32,
    word: &'static str,
    detail: String,
    running: bool,
}

impl AeroApp {
    fn status_readout(&self) -> StatusReadout {
        if let Some(run) = self.run.as_ref() {
            return StatusReadout {
                led: LIME,
                word: "RUNNING",
                detail: run.pending_label(),
                running: true,
            };
        }
        if self.model_discovering && self.model.id.trim().is_empty() {
            return StatusReadout {
                led: AQUA,
                word: "DISCOVERING",
                detail: "Looking for your Pi models…".to_string(),
                running: false,
            };
        }
        if let Some(err) = self.graph_doc.error.as_ref() {
            return StatusReadout {
                led: DANGER,
                word: "SAVE FAILED",
                detail: if self.workspace.is_some() {
                    format!("Graph autosave failed: {err}")
                } else {
                    format!("Local draft save failed: {err}")
                },
                running: false,
            };
        }
        let Some(ws) = self.workspace.as_ref() else {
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
                led: if self.graph_doc.dirty || self.graph_doc.write_seq.is_some() {
                    AMBER
                } else {
                    AQUA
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
                led: VIOLET,
                word: "NO MODEL",
                detail: "Click the model chip to choose one".to_string(),
                running: false,
            };
        }
        match self.view {
            MainView::Tab(Tab::Graph) => {
                let save = if self.graph_doc.write_seq.is_some() {
                    "Saving…".to_string()
                } else if self.graph_doc.dirty {
                    "Unsaved changes".to_string()
                } else if self.graph_doc.last_saved.is_some() {
                    "Autosaved".to_string()
                } else {
                    "Saved in workspace".to_string()
                };
                StatusReadout {
                    led: if self.graph_doc.dirty { AMBER } else { AQUA },
                    word: "READY",
                    detail: format!("{} · {save}", self.graph_doc.title),
                    running: false,
                }
            }
            MainView::Tab(Tab::Chat) => {
                let chat = ws
                    .conversation
                    .as_ref()
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "No chat".to_string());
                StatusReadout {
                    led: AQUA,
                    word: "READY",
                    detail: chat,
                    running: false,
                }
            }
            MainView::Picker => StatusReadout {
                led: VIOLET,
                word: "MODEL",
                detail: "Choosing a model and its settings".to_string(),
                running: false,
            },
            MainView::Dictate => StatusReadout {
                led: AQUA,
                word: "DICTATE",
                detail: "Dictation open — apply or close it to edit or run".to_string(),
                running: false,
            },
            MainView::Selection => StatusReadout {
                led: AQUA,
                word: "SELECTION",
                detail: "Captured region open — send, apply or close it to edit or run".to_string(),
                running: false,
            },
            MainView::ActionPanel => StatusReadout {
                led: if self
                    .action_panel_guard
                    .as_ref()
                    .is_some_and(|guard| guard.action.build)
                {
                    LIME
                } else {
                    AQUA
                },
                word: "ACTION",
                detail: "Action panel open — run or close it to edit or switch".to_string(),
                running: false,
            },
        }
    }

    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active_tab = match self.view {
            MainView::Tab(tab) => Some(tab),
            MainView::Picker => Some(self.return_tab),
            MainView::Dictate => Some(self.return_tab),
            MainView::Selection => Some(self.return_tab),
            MainView::ActionPanel => Some(self.return_tab),
        };
        let running = self.is_running();
        let dictating = self.is_dictating();
        let selecting = self.is_selecting();

        let graph_tab = ui::tab_plate(
            "tab-graph",
            "GRAPH",
            active_tab == Some(Tab::Graph),
            AQUA,
            cx,
        )
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            this.request_tab(Tab::Graph, window, cx);
        }));

        let chat_tab = ui::tab_plate(
            "tab-chat",
            "CHAT",
            active_tab == Some(Tab::Chat),
            if running { LIME } else { VIOLET },
            cx,
        )
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            this.request_tab(Tab::Chat, window, cx);
        }));

        // -- Workspace chip -------------------------------------------------
        let workspace_name = self
            .workspace
            .as_ref()
            .map(|ws| ws.name.clone())
            .unwrap_or_else(|| "Choose folder…".to_string());
        let workspace_has_value = self.workspace.is_some();
        let ws_menu_open = self.workspace_menu_open;

        let workspace_chip = div()
            .id("workspace-chip")
            .flex_none()
            .h(px(34.))
            .min_w(px(148.))
            .max_w(px(248.))
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded(px(5.))
            .border_1()
            .border_color(if ws_menu_open {
                ui::color(AQUA)
            } else {
                ui::color(0x03151F)
            })
            .bg(ui::vgrad(ui::color(LCD), ui::color(DEEP)))
            .shadow(vec![
                BoxShadow {
                    color: ui::color_a(0x02131D, 0.50),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(4.),
                    spread_radius: px(0.),
                },
                BoxShadow {
                    color: ui::color_a(0xCFF4FF, 0.55),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                },
            ])
            .cursor_pointer()
            .hover(|style| style.border_color(ui::color_a(AQUA, 0.85)))
            .when(
                running || dictating || selecting || self.is_action_busy(),
                |this| this.opacity(0.62),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.toggle_workspace_menu(cx);
            }))
            .child(skin::led(if workspace_has_value { AQUA } else { AMBER }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(1.))
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(8.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui::color(MUTED))
                            .child("WORKSPACE"),
                    )
                    .child(
                        div()
                            .ui_font(cx)
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if workspace_has_value {
                                ui::color(PAPER)
                            } else {
                                ui::color(AQUA)
                            })
                            .truncate()
                            .child(workspace_name),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.))
                    .text_color(ui::color(MUTED))
                    .child(if ws_menu_open { "▴" } else { "▾" }),
            );

        // -- Model chip -----------------------------------------------------
        let model_label = if self.model_discovering && self.model.id.trim().is_empty() {
            "Finding models…".to_string()
        } else if self.model.id.trim().is_empty() {
            "Choose model…".to_string()
        } else {
            model_display_label(&self.model)
        };
        let model_missing = self.model.id.trim().is_empty();
        let picker_open = self.view == MainView::Picker;
        let model_chip = div()
            .id("model-chip")
            .flex_none()
            .h(px(34.))
            .max_w(px(268.))
            .px(px(7.))
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded(px(5.))
            .border_1()
            .border_color(if picker_open {
                ui::color(AQUA)
            } else if self.model_attention || model_missing {
                ui::color_a(AMBER, 0.9)
            } else {
                ui::color(EDGE)
            })
            .bg(ui::vgrad(ui::color(0xE2F6FF), ui::color(0x9DD0EC)))
            .shadow(vec![
                BoxShadow {
                    color: ui::color_a(0x45C8F5, 0.16),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(10.),
                    spread_radius: px(0.),
                },
                BoxShadow {
                    color: ui::color_a(0x062B47, 0.26),
                    offset: point(px(0.), px(3.)),
                    blur_radius: px(6.),
                    spread_radius: px(-1.),
                },
                BoxShadow {
                    color: ui::color_a(0xE4F9FF, 0.55),
                    offset: point(px(0.), px(2.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                },
                BoxShadow {
                    color: ui::color_a(0x02131F, 0.40),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                },
            ])
            .cursor_pointer()
            .hover(|style| style.border_color(ui::color(AQUA)))
            .when(running || dictating || self.is_action_busy(), |this| {
                this.opacity(0.62)
            })
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                if this.is_dictating() {
                    this.open_picker(window, cx);
                } else if this.view == MainView::Picker {
                    this.close_picker(cx);
                    this.focus_active_panel_in(window, cx);
                    cx.notify();
                } else {
                    this.open_picker(window, cx);
                }
            }))
            .child(
                div()
                    .flex_none()
                    .h(px(20.))
                    .px(px(5.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.))
                    .bg(ui::color(DEEP))
                    .text_color(ui::color(AQUA))
                    .mono(cx)
                    .text_size(px(10.))
                    .font_weight(FontWeight::BOLD)
                    .child(source_badge(&self.model.source)),
            )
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
                            .text_size(px(8.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(ui::color(INK).opacity(0.78))
                            .child(format!(
                                "MODEL · {}",
                                source_title(&self.model.source).to_uppercase()
                            )),
                    )
                    .child(
                        div()
                            .ui_font(cx)
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ui::color(INK))
                            .truncate()
                            .child(model_label),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(10.))
                    .text_color(ui::color(INK).opacity(0.82))
                    .child(if picker_open { "▴" } else { "▾" }),
            );

        div()
            .flex_none()
            .h(px(56.))
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(8.))
            .child(skin::brand())
            .child(ui::vrule())
            .child(graph_tab)
            .child(chat_tab)
            .child(div().flex_1().min_w(px(8.)))
            .child(workspace_chip)
            .child(model_chip)
    }

    pub(super) fn render_status_strip(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let readout = self.status_readout();
        let running = readout.running;

        let led: AnyElement = if running {
            div()
                .flex_none()
                .child(skin::led(readout.led))
                .with_animation(
                    "status-running-led",
                    Animation::new(std::time::Duration::from_millis(900)).repeat(),
                    |element, delta| {
                        let pulse = (delta * std::f32::consts::PI).sin().abs();
                        element.opacity(0.50 + 0.50 * pulse)
                    },
                )
                .into_any_element()
        } else {
            skin::led(readout.led).into_any_element()
        };

        let workspace_path = ui::elide_text(
            window,
            cx,
            &self
                .workspace
                .as_ref()
                .map(|ws| ws.path.display().to_string())
                .unwrap_or_else(|| "No workspace selected".to_string()),
            px(210.),
            px(10.5),
            FontWeight::NORMAL,
            true,
        );
        let model_strip = ui::elide_text(
            window,
            cx,
            &format!(
                "{} · {}",
                source_title(&self.model.source),
                model_display_label(&self.model)
            ),
            px(200.),
            px(10.5),
            FontWeight::NORMAL,
            true,
        );
        let workspace_width = ui::text_width(
            window,
            cx,
            &workspace_path,
            px(10.5),
            FontWeight::NORMAL,
            true,
        );
        let model_width =
            ui::text_width(window, cx, &model_strip, px(10.5), FontWeight::NORMAL, true);
        let word_width = ui::text_width(window, cx, readout.word, px(11.), FontWeight::BOLD, true);

        let mode_info: Option<(String, u32, bool)> = match self.view {
            MainView::Tab(Tab::Chat) => {
                let running_now = self.run.is_some();
                let (mode, color) = match self
                    .run
                    .as_ref()
                    .map(|run| run.mode)
                    .unwrap_or(self.composer_mode)
                {
                    ComposerMode::Ask => (ComposerMode::Ask, AQUA),
                    ComposerMode::Build => (ComposerMode::Build, LIME),
                };
                let label = match (mode, running_now) {
                    (ComposerMode::Ask, false) => "NEXT · ASK · READ-ONLY",
                    (ComposerMode::Ask, true) => "ASK · READ-ONLY",
                    (ComposerMode::Build, false) => "NEXT · BUILD · WORKSPACE",
                    (ComposerMode::Build, true) => "BUILD · WORKSPACE",
                };
                Some((label.to_string(), color, mode == ComposerMode::Build))
            }
            _ => None,
        };
        let mode_chip_width = mode_info
            .as_ref()
            .map(|(label, _, solid)| {
                ui::text_width(window, cx, label, px(10.), FontWeight::BOLD, true)
                    + if *solid { px(12.) } else { px(14.) }
            })
            .unwrap_or(px(0.));
        let mode_chip = mode_info.map(|(label, color, solid)| {
            if solid {
                ui::chip(label, INK, color, cx).into_any_element()
            } else {
                ui::ghost_chip(label, color, color, cx).into_any_element()
            }
        });

        // Fit the left detail into whatever remains after the measured fixed
        // segments instead of letting it hard-clip on the right.
        let inner_width = window.viewport_size().width - px(54.);
        let fixed_width = px(8.) // LED
            + px(56.) // seven 8px gaps
            + px(6.) // two 3px dots
            + word_width
            + workspace_width
            + model_width
            + mode_chip_width;
        let detail_budget = (inner_width - fixed_width - px(4.)).max(px(90.));
        let detail = ui::elide_text(
            window,
            cx,
            &readout.detail,
            detail_budget,
            px(11.5),
            FontWeight::NORMAL,
            false,
        );

        div().flex_none().px(px(8.)).pb(px(6.)).child(
            skin::well()
                .h(px(30.))
                .px(px(10.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(led)
                .child(
                    div()
                        .flex_none()
                        .mono(cx)
                        .text_size(px(11.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(ui::color(readout.led))
                        .child(readout.word),
                )
                .child(ui::dot(MUTED, px(3.), false))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .ui_font(cx)
                        .text_size(px(11.5))
                        .text_color(ui::color(PAPER).opacity(0.92))
                        .child(detail),
                )
                .child(
                    div()
                        .flex_none()
                        .max_w(px(210.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .mono(cx)
                        .text_size(px(10.5))
                        .text_color(ui::color(MUTED))
                        .child(workspace_path),
                )
                .child(ui::dot(MUTED, px(3.), false))
                .child(
                    div()
                        .flex_none()
                        .max_w(px(200.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .mono(cx)
                        .text_size(px(10.5))
                        .text_color(ui::color(PAPER).opacity(0.88))
                        .child(model_strip),
                )
                .when_some(mode_chip, |this, chip| this.child(chip)),
        )
    }

    pub(super) fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let modifier = primary_modifier();
        let hint_color = ui::color_a(INK, 0.80);
        let hints = format!(
            "{modifier}+1 Graph · {modifier}+2 Chat · {modifier}+B Build graph · {modifier}+N New chat · {modifier}+O Open · {modifier}+S Save As"
        );
        div()
            .flex_none()
            .h(px(24.))
            .px(px(14.))
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .mono(cx)
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hint_color)
                    .child(hints),
            )
            .child(
                div()
                    .flex_none()
                    .mono(cx)
                    .text_size(px(10.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(hint_color)
                    .child("aero 0.1 · local-first agent + graph studio"),
            )
    }

    pub(super) fn render_workspace_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.is_running();
        let modifier = primary_modifier();
        let current_path = self.workspace.as_ref().map(|ws| ws.path.clone());

        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, path) in self.recents.iter().enumerate() {
            let is_current = current_path.as_ref() == Some(path);
            let exists = std::fs::canonicalize(path)
                .map(|p| p.is_dir())
                .unwrap_or(false);
            let name = persist::workspace_display_name(path);
            let full = path.display().to_string();
            let path_for_click = path.clone();

            let row = div()
                .id(("ws-recent", index))
                .w_full()
                .px(px(9.))
                .py(px(6.))
                .flex()
                .items_center()
                .gap(px(8.))
                .rounded(px(4.))
                .cursor_pointer()
                .when(is_current, |this| {
                    this.bg(ui::color_a(AQUA, 0.10))
                        .border_1()
                        .border_color(ui::color_a(AQUA, 0.32))
                })
                .when(!is_current, |this| {
                    this.border_1()
                        .border_color(ui::color_a(PAPER, 0.0))
                        .hover(|style| style.bg(ui::color_a(PAPER, 0.06)))
                })
                .when(!exists, |this| this.opacity(0.55))
                .when(running, |this| this.opacity(0.55))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.choose_recent_workspace(path_for_click.clone(), window, cx);
                }))
                .child(ui::dot(
                    if is_current {
                        AQUA
                    } else if exists {
                        STEEL
                    } else {
                        DANGER
                    },
                    px(6.),
                    is_current,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .ui_font(cx)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ui::color(PAPER))
                                        .truncate()
                                        .child(name),
                                )
                                .when(is_current, |this| {
                                    this.child(ui::ghost_chip("CURRENT", LIME, LIME, cx))
                                })
                                .when(!exists, |this| {
                                    this.child(ui::ghost_chip("MISSING", DANGER, DANGER, cx))
                                }),
                        )
                        .child(
                            div()
                                .mono(cx)
                                .text_size(px(10.))
                                .text_color(ui::color(MUTED))
                                .truncate()
                                .child(full),
                        ),
                );
            rows.push(row.into_any_element());
        }

        if rows.is_empty() {
            rows.push(
                div()
                    .px(px(9.))
                    .py(px(10.))
                    .ui_font(cx)
                    .text_size(px(12.))
                    .text_color(ui::color(MUTED))
                    .child("No recent folders yet. Choose a folder to give aero a workspace to save, read, and build in.")
                    .into_any_element(),
            );
        }

        let card = skin::panel()
            .absolute()
            .top(px(64.))
            .right(px(16.))
            .w(px(430.))
            .max_w(relative(0.92))
            .flex()
            .flex_col()
            .rounded(px(9.))
            .overflow_hidden()
            .border_1()
            .border_color(ui::color_a(INK, 0.55))
            .shadow(vec![BoxShadow {
                color: ui::color_a(0x000000, 0.55),
                offset: point(px(0.), px(10.)),
                blur_radius: px(28.),
                spread_radius: px(2.),
            }])
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(12.))
                    .pt(px(10.))
                    .pb(px(6.))
                    .child(skin::label("Workspace"))
                    .child(
                        div()
                            .mono(cx)
                            .text_size(px(10.))
                            .text_color(ui::color(INK).opacity(0.78))
                            .child("trusted folder for this session"),
                    ),
            )
            .child(
                div().px(px(8.)).pb(px(8.)).child(
                    skin::well()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .p(px(5.))
                        .max_h(px(230.))
                        .id("ws-menu-scroll")
                        .overflow_y_scroll()
                        .children(rows)
                        .when(running, |this| {
                            this.child(
                                div()
                                    .px(px(9.))
                                    .pt(px(6.))
                                    .ui_font(cx)
                                    .text_size(px(11.))
                                    .text_color(ui::color(AMBER))
                                    .child("Stop the current reply before switching workspaces."),
                            )
                        }),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .px(px(12.))
                    .pb(px(12.))
                    .child(
                        skin::button("ws-choose-folder", "Choose folder…", Tone::Aqua)
                            .w_full()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.choose_workspace_folder(window, cx);
                            })),
                    )
                    .child(
                        div()
                            .truncate()
                            .mono(cx)
                            .text_size(px(9.5))
                            .text_color(ui::color(INK).opacity(0.78))
                            .child(format!(
                                "Saves graph, chats & memory privately · {modifier}+O opens graph files"
                            )),
                    ),
            );

        div()
            .id("workspace-menu-layer")
            .absolute()
            .inset_0()
            .child(
                div()
                    .id("workspace-menu-backdrop")
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            this.workspace_menu_open = false;
                            cx.notify();
                        }),
                    )
                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation()),
            )
            .child(card)
    }

    pub(super) fn render_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let banner = self.banner.as_ref()?;
        let (accent, bg_top, bg_bottom) = match banner.kind {
            BannerKind::Info => (AQUA, 0x123340, 0x0a1c26),
            BannerKind::Success => (LIME, 0x17382a, 0x0a1f19),
            BannerKind::Error => (DANGER, 0x3c1a1c, 0x220d12),
        };
        let card = div()
            .id("aero-banner")
            .flex()
            .items_center()
            .gap(px(9.))
            .min_w(px(280.))
            .max_w(px(760.))
            .pl(px(11.))
            .pr(px(5.))
            .py(px(8.))
            .rounded(px(7.))
            .border_1()
            .border_color(ui::color_a(accent, 0.75))
            .bg(ui::vgrad(ui::color(bg_top), ui::color(bg_bottom)))
            .shadow(vec![BoxShadow {
                color: ui::color_a(0x000000, 0.5),
                offset: point(px(0.), px(6.)),
                blur_radius: px(18.),
                spread_radius: px(0.),
            }])
            .child(ui::dot(accent, px(8.), true))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .ui_font(cx)
                    .text_size(px(12.))
                    .text_color(ui::color(PAPER))
                    .child(banner.text.clone()),
            )
            .child(
                ui::glyph_button("banner-dismiss", "×", MUTED, PAPER)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.dismiss_banner(cx))),
            );

        Some(
            div()
                .id("aero-banner-layer")
                .absolute()
                .bottom(px(38.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px(px(24.))
                .child(card)
                .into_any_element(),
        )
    }

    pub(super) fn render_store_error(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let message = self
            .store_error
            .clone()
            .unwrap_or_else(|| "Local storage is unavailable.".to_string());
        let card = ui::card(px(600.))
            .child(ui::dialog_header("Local storage unavailable", DANGER, cx))
            .child(
                ui::dark_body()
                    .flex_1()
                    .min_h(px(0.))
                    .p(px(16.))
                    .gap(px(10.))
                    .child(
                        div()
                            .ui_font(cx)
                            .text_size(px(13.))
                            .text_color(ui::color(PAPER))
                            .child("aero keeps its settings, chats, workspace memory and graphs in a private local data folder. It could not be opened, so nothing can be saved yet."),
                    )
                    .child(
                        skin::well()
                            .p(px(12.))
                            .max_h(px(220.))
                            .id("store-error-scroll")
                            .overflow_y_scroll()
                            .mono(cx)
                            .text_size(px(11.))
                            .text_color(ui::color(MUTED))
                            .child(message),
                    )
                    .child(
                        div()
                            .ui_font(cx)
                            .text_size(px(11.5))
                            .text_color(ui::color(MUTED))
                            .child("Check permissions for your local data folder, then choose Retry. Your workspace files are never modified by this."),
                    ),
            )
            .child(
                ui::dialog_footer()
                    .child(
                        skin::button("store-quit", "Quit", Tone::Silver)
                            .on_click(|_: &ClickEvent, _: &mut Window, cx: &mut App| cx.quit()),
                    )
                    .child(
                        skin::button("store-retry", "Retry", Tone::Aqua).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| this.on_retry_store(window, cx)),
                        ),
                    ),
            );
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(card)
    }
}
