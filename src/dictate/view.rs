//! Rendering for the Dictate panel: a restrained matte-graphite deck with
//! three panes — capture, transcript, and a clearly labelled preview — plus
//! a helper footer. Surfaces, buttons, and icons come from the shared
//! Graphite Desk primitives (`aero::design`, `crate::skin`, `crate::icons`);
//! the state machine lives in `dictate.rs` and these functions only read
//! state and wire clicks.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, BoxShadow, ClickEvent, Context, Div, ElementId, Focusable as _, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, point, px, relative, rgb,
};
use gpui_component::{
    ActiveTheme as _, h_flex,
    input::{Escape as InputEscape, Input},
    scroll::{Scrollbar, ScrollbarShow},
    v_flex,
};

use aero::design as d;
use aero::recording::MAX_SECONDS;

use crate::graph::NodeKind;
use crate::icons::{UiIcon, icon};
use crate::skin::{self, Tone};

use super::logic::{self, ApplyMode, Failure};
use super::{Dictate, ESCAPE_ARM_WINDOW, SpeechState, Stage};

/// Left capture pane width (wide) and compact width at the 980px layout.
const LEFT_W: f32 = 232.;
const LEFT_W_COMPACT: f32 = 204.;
/// Right preview pane width (wide) and compact width at the 980px layout.
const RIGHT_W: f32 = 420.;
const RIGHT_W_COMPACT: f32 = 320.;
/// Segments in the live input-level meter.
const METER_SEGMENTS: usize = 20;
/// Idle meter segment on the dark pane surface.
const METER_IDLE: u32 = 0x2A303D;

/// Kept short enough to show in full (no placeholder wrap) inside the
/// transcript box at the minimum supported 980x660 window.
pub(super) const TRANSCRIPT_PLACEHOLDER: &str = "Dictate, import a WAV, or type/paste here…";

// ---------------------------------------------------------------------------
// Small paint helpers
// ---------------------------------------------------------------------------

fn solid(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

fn tint(hex: u32, alpha: f32) -> Hsla {
    solid(hex).opacity(alpha)
}

fn mono(cx: &App) -> SharedString {
    cx.theme().mono_font_family.clone()
}

fn pad(compact: bool) -> f32 {
    if compact { 10. } else { 12. }
}

fn gutter(compact: bool) -> f32 {
    if compact { 12. } else { 16. }
}

/// Hint shown in the capture column when no held audio clip is present.
fn empty_audio_hint(stage: Stage, has_transcript: bool) -> &'static str {
    match stage {
        Stage::StartingMic => "Opening the microphone… recording starts in a moment.",
        Stage::Recording => "Recording on this device. Stop to transcribe.",
        Stage::StoppingMic => "Finishing the recording and preparing the WAV…",
        Stage::Importing => "Choose a compatible WAV to import.",
        Stage::ValidatingWav => "Checking that the WAV is 16 kHz, mono, 16-bit PCM…",
        Stage::Transcribing => "Transcribing locally on this device…",
        Stage::Editing | Stage::Reviewing | Stage::Generating => {
            if has_transcript {
                "Start a new recording or import a WAV."
            } else {
                "Use the mic, import a WAV, or type in Transcript."
            }
        }
    }
}

fn overline(mono: &SharedString, text: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .font_family(mono.clone())
        .text_size(px(11.))
        .line_height(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color)
        .child(text.into())
}

fn focus_ring(hex: u32, alpha: f32) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: tint(hex, alpha),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(2.),
    }]
}

/// Shared Graphite Desk button with explicit disabled tokens (never an
/// opacity wash, never a live hover handler while disabled).
fn action_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tone: Tone,
    enabled: bool,
) -> Stateful<Div> {
    if enabled {
        return skin::button(id, label, tone);
    }
    // Disabled controls never borrow skin::button's live hover/active
    // handlers; they keep their size and readable label with explicit
    // disabled tokens and the default cursor.
    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(d::BUTTON_HEIGHT))
        .px(px(d::SPACE_3))
        .rounded(px(d::RADIUS_CONTROL))
        .border_1()
        .border_color(solid(d::DISABLED_BORDER))
        .bg(solid(d::DISABLED_FILL))
        .text_color(solid(d::DISABLED))
        .font_weight(FontWeight::MEDIUM)
        .text_size(px(12.))
        .line_height(px(16.))
        .whitespace_nowrap()
        .cursor_default()
        .child(label.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagTone {
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

/// Compact 18px status tag: 6px dot + 11px mono word, never colour alone.
fn state_tag(mono: &SharedString, label: &'static str, tone: TagTone) -> Div {
    let (color, bg, border) = match tone {
        TagTone::Neutral => (d::TERTIARY, d::SUNKEN, solid(d::LINE_SUBTLE)),
        TagTone::Accent => (d::ACCENT_TEXT, d::SUNKEN, solid(d::LINE)),
        TagTone::Success => (d::SUCCESS, d::SUCCESS_SOFT, tint(d::SUCCESS, 0.50)),
        TagTone::Warning => (d::WARNING, d::WARNING_SOFT, tint(d::WARNING, 0.55)),
        TagTone::Danger => (d::DANGER, d::DANGER_SOFT, tint(d::DANGER, 0.55)),
    };
    let dot_color = match tone {
        TagTone::Accent => d::ACCENT,
        _ => color,
    };
    h_flex()
        .flex_none()
        .h(px(18.))
        .px(px(6.))
        .items_center()
        .gap(px(5.))
        .rounded(px(d::RADIUS_TAG))
        .border_1()
        .border_color(border)
        .bg(solid(bg))
        .child(skin::led(dot_color))
        .child(
            div()
                .font_family(mono.clone())
                .text_size(px(11.))
                .line_height(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(solid(color))
                .whitespace_nowrap()
                .child(label),
        )
}

/// Left-rule alert/info band: icon + colour + words, never colour alone.
fn callout(
    icon_name: UiIcon,
    color: u32,
    bg: u32,
    text_color: u32,
    text: impl Into<SharedString>,
) -> Div {
    div()
        .relative()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.))
        .py(px(8.))
        .pl(px(12.))
        .pr(px(9.))
        .rounded(px(d::RADIUS_CONTROL))
        .bg(solid(bg))
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .bottom(px(0.))
                .w(px(3.))
                .bg(solid(color)),
        )
        .child(
            div()
                .flex_none()
                .pt(px(1.))
                .child(icon(icon_name, 14., solid(color))),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(12.))
                .line_height(px(17.))
                .text_color(solid(text_color))
                .whitespace_normal()
                .child(text.into()),
        )
}

/// Block-flow alert/info band used inside the fixed preview footer. The text
/// block (not a flex row) determines the height, so narrow panes wrap cleanly
/// without inflating the footer's measured height.
fn band(
    icon_name: UiIcon,
    color: u32,
    bg: u32,
    text_color: u32,
    text: impl Into<SharedString>,
    compact: bool,
) -> Div {
    let text: SharedString = text.into();
    div()
        .relative()
        .w_full()
        .min_w(px(0.))
        .rounded(px(d::RADIUS_CONTROL))
        .bg(solid(bg))
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .bottom(px(0.))
                .w(px(3.))
                .bg(solid(color)),
        )
        .child(
            div()
                .absolute()
                .left(px(if compact { 10. } else { 11. }))
                .top(px(if compact { 8. } else { 9. }))
                .child(icon(icon_name, 14., solid(color))),
        )
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .py(px(if compact { 7. } else { 8. }))
                .pl(px(if compact { 31. } else { 33. }))
                .pr(px(if compact { 8. } else { 9. }))
                .text_size(px(12.))
                .line_height(px(if compact { 16. } else { 17. }))
                .text_color(solid(text_color))
                .whitespace_normal()
                .child(text),
        )
}

fn rule() -> Div {
    div()
        .h(px(1.))
        .w_full()
        .flex_none()
        .bg(solid(d::LINE_SUBTLE))
}

fn meter_color(index: usize) -> u32 {
    if index >= METER_SEGMENTS - 2 {
        d::WARNING
    } else {
        d::ACCENT
    }
}

/// Sliding activity bar for jobs with no measurable percentage (checking,
/// installing, transcribing, generating). Deterministic in `elapsed`, so each
/// ticker repaint animates it without extra state.
fn indeterminate_bar(elapsed: Duration, color: u32) -> Div {
    let phase = (elapsed.as_secs_f64() * 0.85).fract() as f32;
    let triangle = if phase < 0.5 {
        phase * 2.0
    } else {
        (1.0 - phase) * 2.0
    };
    let left = (triangle * 0.68).clamp(0.0, 1.0);
    div()
        .relative()
        .w_full()
        .h(px(4.))
        .rounded_full()
        .bg(solid(METER_IDLE))
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .top(px(0.))
                .bottom(px(0.))
                .left(relative(left))
                .w(relative(0.32))
                .rounded_full()
                .bg(solid(color)),
        )
}

fn detail_box(mono: &SharedString, text: &str) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .p(px(8.))
        .rounded(px(d::RADIUS_CONTROL))
        .border_1()
        .border_color(solid(d::LINE))
        .bg(solid(d::SUNKEN))
        .font_family(mono.clone())
        .text_size(px(11.5))
        .line_height(px(17.))
        .text_color(solid(d::DANGER))
        .whitespace_normal()
        .child(text.to_string())
}

/// Reusable failure block: warning icon + headline, guidance, raw detail,
/// optional reply excerpt, and action buttons. Used beside the transcript
/// (audio failures) and inside the preview pane (model failures).
fn failure_block(
    detail_id: &'static str,
    failure: &Failure,
    actions: Option<AnyElement>,
    mono: &SharedString,
) -> Div {
    let mut card = v_flex()
        .relative()
        .w_full()
        .min_w(px(0.))
        .flex_shrink_0()
        .gap(px(8.))
        .py(px(10.))
        .pl(px(12.))
        .pr(px(10.))
        .rounded(px(d::RADIUS_NODE))
        .border_1()
        .border_color(solid(d::LINE))
        .bg(solid(d::DANGER_SOFT))
        .overflow_hidden()
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .bottom(px(0.))
                .w(px(3.))
                .bg(solid(d::DANGER)),
        )
        .child(
            h_flex()
                .w_full()
                .gap(px(7.))
                .items_center()
                .child(icon(UiIcon::Warning, 14., solid(d::DANGER)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .font_family(mono.clone())
                        .text_size(px(11.))
                        .line_height(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(solid(d::DANGER))
                        .whitespace_normal()
                        .child(failure.title),
                ),
        )
        .child(
            div()
                .w_full()
                .text_size(px(12.))
                .line_height(px(17.))
                .text_color(solid(d::TEXT))
                .whitespace_normal()
                .child(failure.message.clone()),
        );
    if let Some(detail) = &failure.detail {
        card = card.child(
            div()
                .id(detail_id)
                .w_full()
                .max_h(px(76.))
                .overflow_y_scroll()
                .child(detail_box(mono, detail)),
        );
    }
    if let Some(excerpt) = &failure.excerpt {
        card = card.child(
            v_flex()
                .w_full()
                .min_w(px(0.))
                .gap(px(3.))
                .child(overline(mono, "REPLY EXCERPT", solid(d::TERTIARY)))
                .child(
                    div()
                        .w_full()
                        .font_family(mono.clone())
                        .text_size(px(11.5))
                        .line_height(px(17.))
                        .text_color(solid(d::SECONDARY))
                        .whitespace_normal()
                        .child(excerpt.clone()),
                ),
        );
    }
    if let Some(actions) = actions {
        card = card.child(actions);
    }
    card
}

fn keycap(mono: &SharedString, text: &str) -> Div {
    div()
        .flex_none()
        .h(px(20.))
        .px(px(6.))
        .flex()
        .items_center()
        .rounded(px(d::RADIUS_TAG))
        .border_1()
        .border_color(solid(d::LINE))
        .bg(solid(d::RAISED))
        .child(
            div()
                .font_family(mono.clone())
                .text_size(px(11.))
                .line_height(px(15.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(solid(d::SECONDARY))
                .child(text.to_string()),
        )
}

fn pane() -> Div {
    skin::panel()
        .flex()
        .flex_col()
        .min_h(px(0.))
        .min_w(px(0.))
        .overflow_hidden()
}

fn pane_header(mono: &SharedString, title: &'static str, right: AnyElement) -> Div {
    h_flex()
        .w_full()
        .flex_shrink_0()
        .h(px(36.))
        .px(px(12.))
        .justify_between()
        .items_center()
        .gap(px(8.))
        .border_b_1()
        .border_color(solid(d::LINE_SUBTLE))
        .child(overline(mono, title, solid(d::TEXT)))
        .child(right)
}

// ---------------------------------------------------------------------------
// Header / footer
// ---------------------------------------------------------------------------

impl Dictate {
    fn render_header(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let gutter = gutter(compact);
        let model = logic::model_label(&self.model);
        let model_dot = if self.model.id.trim().is_empty() {
            d::TERTIARY
        } else {
            d::SUCCESS
        };

        let close = action_button("dictate-close", "Close", Tone::Secondary, !self.applied)
            .debug_selector(|| "dictate-close".into())
            .h(px(30.))
            .px(px(12.))
            .when(!self.applied, |button| {
                button.on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.close_and_emit(cx);
                }))
            });

        h_flex()
            .w_full()
            .flex_shrink_0()
            .h(px(48.))
            .px(px(gutter))
            .justify_between()
            .items_center()
            .gap(px(12.))
            .border_b_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(0.))
                    .gap(px(0.))
                    .child(overline(&mono, "AERO // DICTATION", solid(d::TERTIARY)))
                    .child(
                        div()
                            .text_size(px(18.))
                            .line_height(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .truncate()
                            .child("Dictate a workflow"),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .h(px(30.))
                            .min_w(px(0.))
                            .max_w(px(if compact { 200. } else { 340. }))
                            .px(px(10.))
                            .gap(px(7.))
                            .items_center()
                            .rounded(px(d::RADIUS_CONTROL))
                            .border_1()
                            .border_color(solid(d::LINE))
                            .bg(solid(d::PANEL))
                            .child(skin::led(model_dot))
                            .child(overline(&mono, "TARGET MODEL", solid(d::TERTIARY)))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(solid(d::TEXT))
                                    .truncate()
                                    .child(model),
                            ),
                    )
                    .child(close),
            )
    }

    fn footer_status(&self, cx: &App) -> (u32, u32, String) {
        if self.applied {
            return (
                d::SUCCESS,
                d::TEXT,
                "Applied to the graph — closing…".to_string(),
            );
        }
        if let Some(armed) = self.escape_armed_at
            && armed.elapsed() <= ESCAPE_ARM_WINDOW
        {
            return (
                d::WARNING,
                d::DANGER,
                "Press Esc again to discard this dictation and close — nothing will be applied."
                    .to_string(),
            );
        }
        let model = logic::short_label(&logic::model_label(&self.model), 32);
        match self.stage {
            Stage::StartingMic => (
                d::ACCENT,
                d::SECONDARY,
                "Opening the microphone… audio is captured only after you pressed Start."
                    .to_string(),
            ),
            Stage::Recording => (
                d::DANGER,
                d::TEXT,
                format!(
                    "Recording live — speak now. Stops automatically at {}. Audio stays on this device.",
                    logic::fmt_clock(MAX_SECONDS as f64)
                ),
            ),
            Stage::StoppingMic => (
                d::ACCENT,
                d::SECONDARY,
                "Finishing the recording and preparing the WAV…".to_string(),
            ),
            Stage::Importing => (
                d::ACCENT,
                d::SECONDARY,
                "Choose a compatible WAV: 16 kHz, mono, 16-bit PCM.".to_string(),
            ),
            Stage::ValidatingWav => (
                d::ACCENT,
                d::SECONDARY,
                "Checking that the WAV is 16 kHz, mono, 16-bit PCM…".to_string(),
            ),
            Stage::Transcribing => (
                d::ACCENT,
                d::SECONDARY,
                format!(
                    "Transcribing locally on this device… {}. Audio never leaves this machine.",
                    logic::fmt_elapsed(self.stage_started.elapsed())
                ),
            ),
            Stage::Generating => (
                d::ACCENT,
                d::SECONDARY,
                format!(
                    "Generating a preview with {}… {}. Editing the transcript cancels this run so stale results can't be applied.",
                    logic::model_label(&self.model),
                    logic::fmt_elapsed(self.stage_started.elapsed())
                ),
            ),
            Stage::Reviewing => {
                if self.is_proposal_fresh(cx) {
                    let stats = self.proposal.as_ref().map(logic::proposal_stats).unwrap_or(
                        logic::ProposalStats {
                            total: 0,
                            functions: 0,
                            systems: 0,
                            notes: 0,
                            connections: 0,
                        },
                    );
                    match self.apply_mode {
                        ApplyMode::Append => (
                            d::SUCCESS,
                            d::TEXT,
                            format!(
                                "Preview ready — Append keeps your current graph and adds {} and {} ({} total). Nothing changes until you press Apply.",
                                logic::node_count_label(stats.total),
                                logic::connection_count_label(stats.connections),
                                logic::node_count_label(self.existing.node_count() + stats.total)
                            ),
                        ),
                        ApplyMode::Replace => {
                            if logic::graph_has_content(&self.existing) {
                                (
                                    d::WARNING,
                                    d::WARNING,
                                    "Preview ready — Replace discards the current graph. Nothing changes until you confirm.".to_string(),
                                )
                            } else {
                                (
                                    d::SUCCESS,
                                    d::TEXT,
                                    "Preview ready — the current graph is empty, so Apply simply adds the preview.".to_string(),
                                )
                            }
                        }
                    }
                } else {
                    (
                        d::WARNING,
                        d::WARNING,
                        "Transcript changed after this preview was generated — Apply is disabled. Regenerate to refresh it.".to_string(),
                    )
                }
            }
            Stage::Editing => {
                if let Some(notice) = &self.notice {
                    (d::ACCENT, d::TEXT, notice.clone())
                } else if self.audio_failure.is_some() {
                    if matches!(self.speech, SpeechState::NotReady(_)) {
                        (
                            d::WARNING,
                            d::WARNING,
                            format!(
                                "Local speech needs a one-time {} model download — or type the transcript below. Audio stays on this device.",
                                logic::MODEL_DOWNLOAD_SIZE
                            ),
                        )
                    } else {
                        (
                            d::WARNING,
                            d::WARNING,
                            "Couldn't finish that audio step — see the message beside the transcript, or type below.".to_string(),
                        )
                    }
                } else if self.transcript(cx).trim().is_empty() {
                    (
                        d::TERTIARY,
                        d::SECONDARY,
                        format!(
                            "Record, import a WAV, or type the workflow below — then generate a preview with {model}."
                        ),
                    )
                } else {
                    (
                        d::ACCENT,
                        d::SECONDARY,
                        format!(
                            "Transcript ready to review — press Generate graph to preview a proposal from {model}. Only the transcript is sent, and only after you press Generate."
                        ),
                    )
                }
            }
        }
    }

    fn render_footer(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let gutter = gutter(compact);
        let (dot, note_color, note) = self.footer_status(cx);
        let cancel = action_button("dictate-cancel", "Cancel", Tone::Secondary, !self.applied)
            .debug_selector(|| "dictate-cancel".into())
            .px(px(14.))
            .when(!self.applied, |button| {
                button.on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.close_and_emit(cx);
                }))
            });

        h_flex()
            .w_full()
            .flex_shrink_0()
            .min_h(px(44.))
            .px(px(gutter))
            .py(px(8.))
            .justify_between()
            .items_center()
            .gap(px(12.))
            .border_t_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                h_flex()
                    .flex_1()
                    .min_w(px(0.))
                    .items_start()
                    .gap(px(8.))
                    .child(div().pt(px(5.)).child(skin::led(dot)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(11.5))
                            .line_height(px(17.))
                            .text_color(solid(note_color))
                            .whitespace_normal()
                            .child(note),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.))
                    .child(keycap(&mono, "Esc"))
                    .child(cancel),
            )
    }

    // -----------------------------------------------------------------------
    // Left pane: capture + local speech
    // -----------------------------------------------------------------------

    fn render_capture(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let recording = self.stage == Stage::Recording;
        let has_transcript = !self.transcript(cx).trim().is_empty();
        let level = if recording {
            self.level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let peak = if recording {
            self.peak.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let lit_count = (level * METER_SEGMENTS as f32).round() as usize;
        let peak_index = ((peak * METER_SEGMENTS as f32).ceil() as usize)
            .saturating_sub(1)
            .min(METER_SEGMENTS - 1);
        let segments = (0..METER_SEGMENTS).map(|index| {
            let color = meter_color(index);
            let lit = recording && index < lit_count;
            let peak_only = recording && !lit && index == peak_index && peak > 0.03;
            let bg = if lit {
                solid(color)
            } else if peak_only {
                tint(color, 0.5)
            } else {
                solid(METER_IDLE)
            };
            div()
                .flex_1()
                .min_w(px(0.))
                .h(px(4.))
                .rounded(px(2.))
                .bg(bg)
        });

        let limit_secs = MAX_SECONDS as f64;
        let elapsed = if matches!(self.stage, Stage::Recording | Stage::StoppingMic) {
            self.last_elapsed
        } else {
            Duration::ZERO
        };
        let progress = (elapsed.as_secs_f64() / limit_secs.max(1.0)).clamp(0.0, 1.0) as f32;
        let progress_color = if progress > 0.85 {
            d::DANGER
        } else {
            d::ACCENT
        };
        let percent = if recording {
            format!("{}%", (level * 100.).round() as u32)
        } else {
            "—".to_string()
        };

        let meter = v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(if compact { 5. } else { 8. }))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .child(overline(&mono, "INPUT LEVEL", solid(d::SECONDARY)))
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(if recording { d::TEXT } else { d::TERTIARY }))
                            .child(percent),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(2.))
                    .children(segments),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .child(format!(
                                "{} / {}",
                                logic::fmt_elapsed(elapsed),
                                logic::fmt_clock(limit_secs)
                            )),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(d::TERTIARY))
                            .child("16 kHz · MONO"),
                    ),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(3.))
                    .rounded_full()
                    .bg(solid(METER_IDLE))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(progress))
                            .rounded_full()
                            .bg(solid(progress_color)),
                    ),
            );

        let (primary_label, primary_tone, primary_enabled) = match self.stage {
            Stage::Editing | Stage::Reviewing => {
                ("Start mic".to_string(), Tone::Primary, self.can_capture())
            }
            Stage::StartingMic => ("Starting…".to_string(), Tone::Primary, false),
            Stage::Recording => ("Stop & transcribe".to_string(), Tone::Destructive, true),
            Stage::StoppingMic => ("Finishing…".to_string(), Tone::Primary, false),
            Stage::Importing | Stage::ValidatingWav | Stage::Transcribing | Stage::Generating => {
                ("Start mic".to_string(), Tone::Primary, false)
            }
        };
        let primary_enabled = primary_enabled && !self.applied;
        let primary = if recording {
            action_button("dictate-capture-primary", "", primary_tone, primary_enabled).child(
                h_flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_none()
                            .size(px(6.))
                            .rounded_full()
                            .bg(solid(d::ON_DANGER)),
                    )
                    .child("Stop & transcribe"),
            )
        } else {
            action_button(
                "dictate-capture-primary",
                primary_label,
                primary_tone,
                primary_enabled,
            )
        };
        let primary = primary
            .debug_selector(|| "dictate-capture-primary".into())
            .px(px(10.))
            .when(primary_enabled, |button| {
                button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.on_primary_capture(window, cx);
                }))
            });

        let (secondary_label, secondary_enabled) = match self.stage {
            Stage::Editing | Stage::Reviewing => ("Import WAV…", self.can_capture()),
            Stage::StartingMic | Stage::Recording | Stage::StoppingMic | Stage::Importing => {
                ("Cancel", true)
            }
            Stage::ValidatingWav => ("Checking…", false),
            Stage::Transcribing | Stage::Generating => ("Import WAV…", false),
        };
        let secondary_enabled = secondary_enabled && !self.applied;
        let secondary = action_button(
            "dictate-capture-secondary",
            secondary_label,
            Tone::Secondary,
            secondary_enabled,
        )
        .debug_selector(|| "dictate-capture-secondary".into())
        .px(px(10.))
        .when(secondary_enabled, |button| {
            button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.on_secondary_capture(window, cx);
            }))
        });

        // At the 204px compact pane width, and while the longer recording
        // labels are shown, stack the two buttons so neither label is clipped.
        let buttons: AnyElement = if compact || recording {
            v_flex()
                .w_full()
                .gap(px(6.))
                .child(primary.w_full())
                .child(secondary.w_full())
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .items_center()
                .gap(px(8.))
                .child(primary.flex_1())
                .child(secondary)
                .into_any_element()
        };

        let audio_strip = match &self.audio {
            Some(audio) => {
                let dot = if self.stage == Stage::Transcribing {
                    d::ACCENT
                } else {
                    d::SUCCESS
                };
                h_flex()
                    .w_full()
                    .min_w(px(0.))
                    .items_start()
                    .gap(px(8.))
                    .child(div().pt(px(5.)).child(skin::led(dot)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(1.))
                            .child(
                                div()
                                    .w_full()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(solid(d::TEXT))
                                    .truncate()
                                    .child(audio.title()),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .font_family(mono.clone())
                                    .text_size(px(11.))
                                    .line_height(px(15.))
                                    .text_color(solid(d::TERTIARY))
                                    .truncate()
                                    .child(audio.detail()),
                            ),
                    )
            }
            None => h_flex()
                .w_full()
                .min_w(px(0.))
                .items_start()
                .gap(px(8.))
                .child(div().pt(px(5.)).child(skin::led(d::TERTIARY)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(11.5))
                        .line_height(px(17.))
                        .text_color(solid(d::SECONDARY))
                        .whitespace_normal()
                        .child(empty_audio_hint(self.stage, has_transcript)),
                ),
        };

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(if compact { 6. } else { 10. }))
            .child(buttons)
            .child(meter)
            .child(audio_strip)
    }

    fn speech_header_dot(&self) -> u32 {
        match &self.speech {
            SpeechState::Checking => d::ACCENT,
            SpeechState::Ready(_) => d::SUCCESS,
            SpeechState::NotReady(_) => {
                if self.speech_error.is_some() {
                    d::DANGER
                } else {
                    d::WARNING
                }
            }
        }
    }

    fn render_speech(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let model = logic::short_label(&logic::model_label(&self.model), 28);
        let body: AnyElement = match &self.speech {
            SpeechState::Checking => {
                let elapsed = self.status_started.map(|at| at.elapsed()).unwrap_or_default();
                v_flex()
                    .w_full()
                    .min_w(px(0.))
                    .flex_shrink_0()
                    .gap(px(8.))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .child("Checking local speech…"),
                    )
                    .child(indeterminate_bar(elapsed, d::ACCENT))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .text_size(px(11.5))
                            .line_height(px(17.))
                            .text_color(solid(d::SECONDARY))
                            .whitespace_normal()
                            .child(format!(
                                "Looking for the on-device transcription engine ({})… Audio never leaves this machine.",
                                logic::MODEL_DISPLAY_NAME
                            )),
                    )
                    .into_any_element()
            }
            SpeechState::Ready(backend) => v_flex()
                .w_full()
                .min_w(px(0.))
                .flex_shrink_0()
                .gap(px(6.))
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .text_size(px(12.5))
                        .line_height(px(17.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(solid(d::TEXT))
                        .whitespace_normal()
                        .child(backend.clone()),
                )
                .child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .text_size(px(11.5))
                        .line_height(px(17.))
                        .text_color(solid(d::SECONDARY))
                        .whitespace_normal()
                        .child(format!(
                            "Local transcription on this device. Recordings stay local; only the reviewed transcript goes to {model} after you press Generate."
                        )),
                )
                .child(
                    h_flex()
                        .w_full()
                        .min_w(px(0.))
                        .items_center()
                        .gap(px(6.))
                        .child(skin::led(d::SUCCESS))
                        .child(overline(&mono, "ON-DEVICE · READY", solid(d::SUCCESS))),
                )
                .into_any_element(),
            SpeechState::NotReady(detail) => {
                let issue = logic::speech_issue(detail);
                let routine = self.speech_error.is_none();
                let (heading, description) = match issue {
                    logic::SpeechIssue::EngineMissing if routine => (
                        "Local speech engine not found",
                        "whisper-cli is missing. Install whisper.cpp (or build with the project's Nix shell), then press Recheck.".to_string(),
                    ),
                    logic::SpeechIssue::ModelCorrupt if routine => (
                        "Speech model needs repair",
                        "The model file on disk is damaged or the wrong size. Delete it, then press Recheck to download a fresh copy — or set AERO_WHISPER_MODEL.".to_string(),
                    ),
                    _ => (
                        "Download the speech model",
                        format!(
                            "{} · {} one-time download. Transcribes locally — recordings stay on this device.",
                            logic::MODEL_DISPLAY_NAME,
                            logic::MODEL_DOWNLOAD_SIZE
                        ),
                    ),
                };
                let mut body = v_flex()
                    .w_full()
                    .min_w(px(0.))
                    .flex_shrink_0()
                    .gap(px(if compact { 4. } else { 8. }))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .text_size(px(12.5))
                            .line_height(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .whitespace_normal()
                            .child(heading),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .text_size(px(11.5))
                            .line_height(px(if compact { 16. } else { 17. }))
                            .text_color(solid(d::SECONDARY))
                            .whitespace_normal()
                            .child(description),
                    );

                // A damaged existing model cannot be replaced by the download
                // (speech refuses to overwrite it), so never offer Download in
                // that case; Recheck and the guidance above are the way out.
                let provision_blocked = logic::speech_model_corrupt(detail)
                    || self
                        .speech_error
                        .as_deref()
                        .is_some_and(logic::speech_model_corrupt);
                let can_download = !provision_blocked
                    && (matches!(
                        issue,
                        logic::SpeechIssue::ModelMissing | logic::SpeechIssue::Other
                    ) || self.speech_error.is_some());

                // Primary actions come before diagnostics so the setup button
                // stays above the fold in the shortest supported window.
                if self.provision_job.is_some() {
                    let elapsed = self
                        .provision_started
                        .map(|at| at.elapsed())
                        .unwrap_or_default();
                    let cancelling = self.provision_cancelling;
                    let accent = if cancelling { d::WARNING } else { d::ACCENT };
                    let label = if cancelling {
                        "CANCELLING DOWNLOAD"
                    } else {
                        "DOWNLOADING"
                    };
                    body = body
                        .child(indeterminate_bar(elapsed, accent))
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font_family(mono.clone())
                                        .text_size(px(11.))
                                        .line_height(px(15.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(solid(if cancelling {
                                            d::WARNING
                                        } else {
                                            d::SUCCESS
                                        }))
                                        .child(format!("{label} · {}", logic::fmt_elapsed(elapsed))),
                                )
                                .child(
                                    div()
                                        .font_family(mono.clone())
                                        .text_size(px(11.))
                                        .line_height(px(15.))
                                        .text_color(solid(d::TERTIARY))
                                        .child(logic::MODEL_DOWNLOAD_SIZE),
                                ),
                        );
                    // The job stays owned until its worker exits; the button
                    // is inert while cancelling so no second install can start.
                    let cancel_button = action_button(
                        "dictate-provision-cancel",
                        if cancelling {
                            "Cancelling…"
                        } else {
                            "Cancel download"
                        },
                        Tone::Secondary,
                        !cancelling,
                    )
                    .debug_selector(|| "dictate-provision-cancel".into())
                    .px(px(10.))
                    .when(!cancelling, |button| {
                        button.on_click(cx.listener(
                            |this, _: &ClickEvent, _window, cx| {
                                this.cancel_provision(cx);
                            },
                        ))
                    });
                    body = body.child(cancel_button);
                } else if self.status_job.is_some() {
                    body = body
                        .child(indeterminate_bar(Duration::ZERO, d::ACCENT))
                        .child(overline(
                            &mono,
                            "RECHECKING LOCAL SPEECH…",
                            solid(d::ACCENT),
                        ));
                } else {
                    if can_download {
                        body = body.child(
                            action_button(
                                "dictate-provision",
                                format!("Download model · {}", logic::MODEL_DOWNLOAD_SIZE),
                                Tone::Primary,
                                true,
                            )
                            .debug_selector(|| "dictate-provision".into())
                            .w_full()
                            .h(px(if compact { 28. } else { d::BUTTON_HEIGHT }))
                            .px(px(8.))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.provision_speech(window, cx);
                            })),
                        );
                    }
                    body = body.child(
                        h_flex().w_full().justify_end().child(
                            action_button(
                                "dictate-speech-recheck",
                                "Recheck",
                                Tone::Secondary,
                                true,
                            )
                            .debug_selector(|| "dictate-speech-recheck".into())
                            .h(px(if compact { 28. } else { d::BUTTON_HEIGHT }))
                            .px(px(10.))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.recheck_speech(window, cx);
                            })),
                        ),
                    );
                }

                // Raw diagnostics scroll with the pane below the actions. The
                // routine "model not installed" status adds nothing to the
                // compact summary above, so it is omitted.
                if let Some(error) = &self.speech_error {
                    body = body.child(detail_box(&mono, error));
                } else if !detail.trim().is_empty()
                    && self.provision_job.is_none()
                    && issue != logic::SpeechIssue::ModelMissing
                {
                    body = body.child(detail_box(&mono, detail));
                }
                body.into_any_element()
            }
        };

        v_flex().w_full().min_w(px(0.)).flex_shrink_0().child(body)
    }

    fn render_left(&self, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let width = if compact { LEFT_W_COMPACT } else { LEFT_W };
        let inset = pad(compact);
        let recording = self.stage == Stage::Recording;
        let (tag_label, tag_tone) = if recording {
            ("RECORDING", TagTone::Danger)
        } else if matches!(
            self.stage,
            Stage::StartingMic | Stage::StoppingMic | Stage::ValidatingWav | Stage::Transcribing
        ) {
            ("WORKING", TagTone::Accent)
        } else if self.audio.is_some() {
            ("AUDIO", TagTone::Success)
        } else {
            ("MIC OR WAV", TagTone::Neutral)
        };
        let speech_dot = self.speech_header_dot();

        pane()
            .w(px(width))
            .flex_shrink_0()
            .child(pane_header(
                &mono,
                "01 CAPTURE",
                state_tag(&mono, tag_label, tag_tone).into_any_element(),
            ))
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(px(inset))
                    .pt(px(inset))
                    .pb(px(if compact { 6. } else { inset }))
                    .child(self.render_capture(cx, compact)),
            )
            .child(rule())
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(inset))
                    .py(px(if compact { 5. } else { 9. }))
                    .child(
                        h_flex()
                            .min_w(px(0.))
                            .items_center()
                            .gap(px(7.))
                            .child(skin::led(speech_dot))
                            .child(overline(&mono, "LOCAL SPEECH", solid(d::SECONDARY))),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(solid(d::TERTIARY))
                            .child("ON-DEVICE"),
                    ),
            )
            .child(
                // A real flex column scroll viewport: the body is a non-
                // shrinking full-width flex item, so every text block wraps to
                // the pane width and the section scrolls vertically when the
                // setup/error guidance is taller than the shortest window.
                div()
                    .id("dictate-speech-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .w_full()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .w_full()
                            .px(px(inset))
                            .pb(px(if compact { 2. } else { inset }))
                            .child(self.render_speech(cx, compact)),
                    ),
            )
    }

    // -----------------------------------------------------------------------
    // Middle pane: transcript + failure + generate footer
    // -----------------------------------------------------------------------

    fn transcript_state(&self) -> (&'static str, TagTone) {
        match self.stage {
            Stage::Recording => ("LISTENING", TagTone::Danger),
            Stage::StartingMic => ("MIC…", TagTone::Accent),
            Stage::StoppingMic => ("FINISHING", TagTone::Accent),
            Stage::Transcribing => ("TRANSCRIBING", TagTone::Accent),
            Stage::Generating => ("GENERATING", TagTone::Accent),
            Stage::Reviewing => ("REVIEW", TagTone::Success),
            _ => ("EDITABLE", TagTone::Accent),
        }
    }

    fn render_transcript(&self, window: &Window, cx: &mut Context<Self>, compact: bool) -> Div {
        let inset = pad(compact);
        let transcript = self.transcript(cx);
        let focused = self.transcript_input.focus_handle(cx).is_focused(window);

        let (hint, hint_color, shimmer) = if self.stage == Stage::Transcribing {
            (
                format!(
                    "Transcribing on this device… {}",
                    logic::fmt_elapsed(self.stage_started.elapsed())
                ),
                d::ACCENT,
                true,
            )
        } else if self.stage == Stage::Editing
            && self.auto_transcribe
            && matches!(self.speech, SpeechState::Checking)
        {
            (
                "Waiting for the local speech engine…".to_string(),
                d::ACCENT,
                true,
            )
        } else if self.stage == Stage::Generating {
            (
                "Editing the transcript cancels this run — no stale results.".to_string(),
                d::ACCENT,
                false,
            )
        } else if self.stage == Stage::Reviewing {
            if self.is_proposal_fresh(cx) {
                (
                    "Preview ready. Edit here to refine, then regenerate.".to_string(),
                    d::TERTIARY,
                    false,
                )
            } else {
                (
                    "Transcript changed — regenerate to refresh the preview.".to_string(),
                    d::WARNING,
                    false,
                )
            }
        } else if transcript.trim().is_empty() {
            (
                "Always editable — type or paste here without a microphone.".to_string(),
                d::TERTIARY,
                false,
            )
        } else {
            (
                "Review the transcript — edits are never sent until you press Generate."
                    .to_string(),
                d::TERTIARY,
                false,
            )
        };

        let border = if focused {
            solid(d::ACCENT_FILL)
        } else {
            solid(d::LINE)
        };
        let mut field = skin::well()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_hidden()
            .border_color(border)
            .child(
                Input::new(&self.transcript_input)
                    .appearance(false)
                    .bordered(false)
                    .focus_bordered(false)
                    .cleanable(false)
                    .h_full()
                    .w_full()
                    .min_h(px(0.))
                    .px(px(12.))
                    .py(px(10.))
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .text_color(solid(d::TEXT)),
            );
        if focused {
            field = field.shadow(focus_ring(d::FOCUS, 0.28));
        }

        let (hint_bar_color, hint_text_color) = (d::ACCENT, hint_color);
        let footer = v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(8.))
            .px(px(inset))
            .py(px(10.))
            .border_t_1()
            .border_color(solid(d::LINE_SUBTLE))
            .child(
                h_flex()
                    .w_full()
                    .min_w(px(0.))
                    .items_center()
                    .gap(px(8.))
                    .when(shimmer, |row| {
                        row.child(div().w(px(28.)).flex_shrink_0().child(indeterminate_bar(
                            self.stage_started.elapsed(),
                            hint_bar_color,
                        )))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(11.5))
                            .line_height(px(17.))
                            .text_color(solid(hint_text_color))
                            .whitespace_normal()
                            .child(hint),
                    ),
            )
            .child(self.render_actions(cx, compact));

        let mut column = pane().flex_1().flex().flex_col().child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .w_full()
                .p(px(inset))
                .child(field),
        );
        if let Some(card) = self.render_audio_failure(cx) {
            column = column.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(px(inset))
                    .pb(px(inset))
                    .child(card),
            );
        }
        column.child(footer)
    }

    fn render_middle(&self, window: &Window, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let transcript = self.transcript(cx);
        let (chars, words) = logic::transcript_stats(&transcript);
        let (label, tone) = self.transcript_state();
        let header_right = h_flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.))
            .child(state_tag(&mono, label, tone))
            .child(
                div()
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .text_color(solid(d::TERTIARY))
                    .whitespace_nowrap()
                    .child(format!("{words} words · {chars} chars")),
            );
        pane()
            .flex_1()
            .child(pane_header(
                &mono,
                "02 TRANSCRIPT",
                header_right.into_any_element(),
            ))
            .child(self.render_transcript(window, cx, compact))
    }

    fn render_audio_failure(&self, cx: &mut Context<Self>) -> Option<Div> {
        let failure = self.audio_failure.as_ref()?;
        let mono = mono(cx);
        let speech_ready = matches!(self.speech, SpeechState::Ready(_));
        let repairable = failure.title != "Speech model needs repair"
            && failure.title != "Local speech engine not found";
        let can_retry = self.stage == Stage::Editing
            && self.audio.is_some()
            && speech_ready
            && repairable
            && !self.applied;
        let provision_blocked = match &self.speech {
            SpeechState::NotReady(detail) => logic::speech_model_corrupt(detail),
            _ => false,
        } || self
            .speech_error
            .as_deref()
            .is_some_and(logic::speech_model_corrupt);
        let can_install = match &self.speech {
            SpeechState::NotReady(detail) => {
                !provision_blocked
                    && (logic::speech_requires_download(detail) || self.speech_error.is_some())
            }
            _ => false,
        } && self.provision_job.is_none()
            && self.status_job.is_none()
            && !self.applied;
        let mut actions = h_flex().flex_wrap().gap(px(6.)).items_center();
        if can_retry {
            actions = actions.child(
                action_button(
                    "dictate-transcribe-retry",
                    "Retry transcription",
                    Tone::Secondary,
                    true,
                )
                .debug_selector(|| "dictate-transcribe-retry".into())
                .px(px(10.))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.retry_transcription(window, cx);
                })),
            );
        }
        if can_install {
            actions = actions.child(
                action_button(
                    "dictate-failure-install",
                    format!("Download model · {}", logic::MODEL_DOWNLOAD_SIZE),
                    Tone::Secondary,
                    true,
                )
                .debug_selector(|| "dictate-failure-install".into())
                .px(px(10.))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.provision_speech(window, cx);
                })),
            );
        }
        let actions = (can_retry || can_install).then(|| actions.into_any_element());
        Some(failure_block(
            "dictate-audio-detail",
            failure,
            actions,
            &mono,
        ))
    }

    fn render_actions(&self, cx: &mut Context<Self>, _compact: bool) -> Div {
        let mono = mono(cx);
        let transcript = self.transcript(cx);
        let has_text = !transcript.trim().is_empty();
        let model = logic::model_label(&self.model);
        let short = logic::short_label(&model, 16);

        let (label, tone, enabled) = if self.applied {
            ("Applied to graph".to_string(), Tone::Primary, false)
        } else {
            match self.stage {
                Stage::Generating => ("Stop generating".to_string(), Tone::Destructive, true),
                Stage::Transcribing => {
                    ("Cancel transcription".to_string(), Tone::Destructive, true)
                }
                Stage::Reviewing => (
                    format!("Regenerate graph · {short}"),
                    Tone::Primary,
                    has_text,
                ),
                Stage::Editing => (format!("Generate graph · {short}"), Tone::Primary, has_text),
                _ => (format!("Generate graph · {short}"), Tone::Primary, false),
            }
        };
        let button = action_button("dictate-primary-action", label, tone, enabled)
            .debug_selector(|| "dictate-primary-action".into())
            .w_full()
            .px(px(10.))
            .when(enabled, |button| {
                button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.on_primary_action(window, cx);
                }))
            });

        let dot = if self.applied {
            d::SUCCESS
        } else {
            match self.stage {
                Stage::Generating | Stage::Transcribing => d::ACCENT,
                _ if has_text => d::SUCCESS,
                _ => d::TERTIARY,
            }
        };

        let mut row = h_flex()
            .w_full()
            .min_w(px(0.))
            .items_center()
            .gap(px(7.))
            .child(skin::led(dot))
            .child(overline(&mono, "TARGET", solid(d::TERTIARY)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(solid(d::TEXT))
                    .truncate()
                    .child(model.clone()),
            );
        if self.stage == Stage::Generating && !self.applied {
            row = row.child(
                div()
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(solid(d::TEXT))
                    .child(logic::fmt_elapsed(self.stage_started.elapsed())),
            );
        } else if self.applied {
            row = row.child(overline(&mono, "APPLIED", solid(d::SUCCESS)));
        }

        v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(8.))
            .child(row)
            .child(button)
    }

    // -----------------------------------------------------------------------
    // Right pane: clearly labelled preview
    // -----------------------------------------------------------------------

    fn render_preview(&self, window: &Window, cx: &mut Context<Self>, compact: bool) -> Div {
        let mono = mono(cx);
        let width = if compact { RIGHT_W_COMPACT } else { RIGHT_W };
        let (badge, tone) = if self.applied {
            ("APPLIED", TagTone::Success)
        } else if self.proposal.is_some() {
            if self.is_proposal_fresh(cx) {
                ("READY TO APPLY", TagTone::Success)
            } else {
                ("STALE — REGENERATE", TagTone::Warning)
            }
        } else if self.stage == Stage::Generating {
            ("GENERATING", TagTone::Accent)
        } else if self.proposal_failure.is_some() {
            ("FAILED", TagTone::Danger)
        } else {
            ("NO PREVIEW YET", TagTone::Neutral)
        };

        let mut panel = pane()
            .w(px(width))
            .flex_shrink_0()
            .child(pane_header(
                &mono,
                "03 PREVIEW",
                state_tag(&mono, badge, tone).into_any_element(),
            ))
            .child(self.render_preview_body(window, cx, compact));

        if let Some(footer) = self.render_preview_footer(cx, compact) {
            panel = panel.child(rule()).child(footer);
        }
        panel
    }

    fn render_preview_body(
        &self,
        _window: &Window,
        cx: &mut Context<Self>,
        compact: bool,
    ) -> Stateful<Div> {
        let mono = mono(cx);
        let content: AnyElement = if self.proposal.is_some() {
            self.render_review_list(&mono, cx, compact)
        } else if self.stage == Stage::Generating {
            self.render_generating_body(&mono, compact)
        } else if let Some(failure) = &self.proposal_failure {
            self.render_proposal_failure(failure, &mono, cx, compact)
        } else {
            self.render_preview_empty(&mono, compact)
        };

        div()
            .id("dictate-preview-scroll")
            .relative()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.review_scroll)
            .child(content)
            .child(div().absolute().inset_0().child(
                Scrollbar::vertical(&self.review_scroll).scrollbar_show(ScrollbarShow::Always),
            ))
    }

    fn render_preview_empty(&self, mono: &SharedString, compact: bool) -> AnyElement {
        let inset = pad(compact);
        let step = |number: &'static str, text: String| {
            h_flex()
                .w_full()
                .items_start()
                .gap(px(8.))
                .child(
                    div()
                        .flex_none()
                        .w(px(20.))
                        .child(overline(mono, number, solid(d::ACCENT))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .text_color(solid(d::SECONDARY))
                        .whitespace_normal()
                        .child(text),
                )
        };
        let model = logic::short_label(&logic::model_label(&self.model), 34);

        v_flex()
            .w_full()
            .min_w(px(0.))
            .p(px(inset))
            .gap(px(10.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(7.))
                    .child(skin::led(d::TERTIARY))
                    .child(overline(
                        mono,
                        "NOTHING TO PREVIEW YET",
                        solid(d::TEXT),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(solid(d::SECONDARY))
                    .whitespace_normal()
                    .child("Generate a preview to see every proposed node — its type, title, and full body — plus every prerequisite connection before anything touches your graph."),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap(px(7.))
                    .child(step(
                        "01",
                        "Record with the mic, import a WAV, or type the transcript".to_string(),
                    ))
                    .child(step("02", "Review and edit the transcript".to_string()))
                    .child(step("03", format!("Generate a preview with {model}")))
                    .child(step(
                        "04",
                        "Choose Append or Replace, then Apply".to_string(),
                    )),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w(px(0.))
                    .gap(px(3.))
                    .p(px(10.))
                    .rounded(px(d::RADIUS_CONTROL))
                    .border_1()
                    .border_color(solid(d::LINE_SUBTLE))
                    .bg(solid(d::SUNKEN))
                    .child(overline(
                        mono,
                        "CURRENT GRAPH · PRESERVED BY APPEND",
                        solid(d::TERTIARY),
                    ))
                    .child(
                        div()
                            .w_full()
                            .font_family(mono.clone())
                            .text_size(px(11.5))
                            .line_height(px(17.))
                            .text_color(solid(d::TEXT))
                            .whitespace_normal()
                            .child(logic::graph_contents_summary(&self.existing)),
                    ),
            )
            .into_any_element()
    }

    fn render_generating_body(&self, mono: &SharedString, compact: bool) -> AnyElement {
        let inset = pad(compact);
        let elapsed = self.stage_started.elapsed();
        let (activity, chars) = match &self.proposal_job {
            Some(job) => (job.activity.clone(), job.text_chars),
            None => (String::new(), 0),
        };
        let activity_text = if !activity.is_empty() {
            activity
        } else if chars > 0 {
            "Receiving the graph reply…".to_string()
        } else {
            "Waiting for the model…".to_string()
        };
        let model = logic::model_label(&self.model);

        v_flex()
            .w_full()
            .min_w(px(0.))
            .p(px(inset))
            .gap(px(10.))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(7.))
                            .child(skin::led(d::ACCENT))
                            .child(overline(mono, "GENERATING PREVIEW", solid(d::TEXT))),
                    )
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::ACCENT))
                            .child(logic::fmt_elapsed(elapsed)),
                    ),
            )
            .child(indeterminate_bar(elapsed, d::ACCENT))
            .child(
                div()
                    .w_full()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(solid(d::SECONDARY))
                    .whitespace_normal()
                    .child(format!(
                        "Asking {model} to turn the reviewed transcript into proposed nodes and connections. The run is read-only and isolated; nothing is written to disk."
                    )),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w(px(0.))
                    .gap(px(3.))
                    .p(px(10.))
                    .rounded(px(d::RADIUS_CONTROL))
                    .border_1()
                    .border_color(solid(d::LINE_SUBTLE))
                    .bg(solid(d::SUNKEN))
                    .child(overline(mono, "LATEST ACTIVITY", solid(d::TERTIARY)))
                    .child(
                        div()
                            .w_full()
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .text_color(solid(d::TEXT))
                            .whitespace_normal()
                            .child(activity_text),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .child(overline(mono, "REPLY RECEIVED", solid(d::TERTIARY)))
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(d::TEXT))
                            .child(format!("{chars} chars")),
                    ),
            )
            .child(callout(
                UiIcon::Warning,
                d::WARNING,
                d::WARNING_SOFT,
                d::TEXT,
                "Editing the transcript now cancels this run immediately, so a stale reply can never be shown or applied.",
            ))
            .into_any_element()
    }

    fn render_proposal_failure(
        &self,
        failure: &Failure,
        mono: &SharedString,
        cx: &mut Context<Self>,
        compact: bool,
    ) -> AnyElement {
        let inset = pad(compact);
        let retry_enabled =
            self.stage == Stage::Editing && !self.applied && !self.transcript(cx).trim().is_empty();
        let retry = action_button(
            "dictate-proposal-retry",
            "Retry generation",
            Tone::Secondary,
            retry_enabled,
        )
        .debug_selector(|| "dictate-proposal-retry".into())
        .px(px(12.))
        .when(retry_enabled, |button| {
            button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.generate(window, cx);
            }))
        });
        let actions = h_flex().gap(px(6.)).items_center().child(retry);
        v_flex()
            .w_full()
            .min_w(px(0.))
            .p(px(inset))
            .gap(px(10.))
            .child(failure_block(
                "dictate-reply-detail",
                failure,
                Some(actions.into_any_element()),
                mono,
            ))
            .child(
                div()
                    .w_full()
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .text_color(solid(d::SECONDARY))
                    .whitespace_normal()
                    .child("Nothing was applied to your graph. Edit the transcript if needed, then retry."),
            )
            .into_any_element()
    }

    fn render_review_list(
        &self,
        mono: &SharedString,
        cx: &mut Context<Self>,
        compact: bool,
    ) -> AnyElement {
        let Some(proposed) = &self.proposal else {
            return self.render_preview_empty(mono, compact);
        };
        let inset = pad(compact);
        let stats = logic::proposal_stats(proposed);
        let fresh = self.is_proposal_fresh(cx);
        let nodes = logic::node_previews(proposed);
        let connections = logic::connection_previews(proposed);

        let kind_count = |kind: NodeKind, count: usize| {
            let accent = d::kind_color(kind);
            h_flex()
                .items_center()
                .gap(px(5.))
                .child(skin::led(accent))
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_size(px(11.))
                        .line_height(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(solid(accent))
                        .child(format!("{} · {count}", kind.label().to_uppercase())),
                )
        };

        let summary = v_flex()
            .w_full()
            .min_w(px(0.))
            .gap(px(4.))
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(12.))
                    .gap_y(px(4.))
                    .child(kind_count(NodeKind::Function, stats.functions))
                    .child(kind_count(NodeKind::System, stats.systems))
                    .child(kind_count(NodeKind::Note, stats.notes)),
            )
            .child(
                div()
                    .w_full()
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(solid(d::TERTIARY))
                    .whitespace_normal()
                    .child(format!(
                        "{} · {} · nothing applied yet",
                        logic::node_count_label(stats.total),
                        logic::connection_count_label(stats.connections)
                    )),
            );

        let mut list = v_flex()
            .w_full()
            .min_w(px(0.))
            .gap(px(10.))
            .p(px(inset))
            .pr(px(inset + 2.))
            .child(summary);

        if !fresh {
            list = list.child(callout(
                UiIcon::Warning,
                d::WARNING,
                d::WARNING_SOFT,
                d::TEXT,
                "Transcript edited — this preview is stale. Apply is disabled; regenerate to refresh it.",
            ));
        }

        list = list.child(overline(
            mono,
            format!("PROPOSED NODES · {}", stats.total),
            solid(d::TERTIARY),
        ));

        for (index, node) in nodes.iter().enumerate() {
            let accent = d::kind_color(node.kind);
            list = list.child(
                div()
                    .relative()
                    .w_full()
                    .min_w(px(0.))
                    .rounded(px(d::RADIUS_NODE))
                    .border_1()
                    .border_color(solid(d::LINE_SUBTLE))
                    .bg(solid(d::RAISED))
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .left(px(0.))
                            .top(px(0.))
                            .bottom(px(0.))
                            .w(px(3.))
                            .bg(solid(accent)),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .min_w(px(0.))
                            .gap(px(3.))
                            .py(px(9.))
                            .pl(px(13.))
                            .pr(px(10.))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(mono.clone())
                                            .text_size(px(11.))
                                            .line_height(px(15.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(solid(accent))
                                            .child(node.kind.label().to_uppercase()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(mono.clone())
                                            .text_size(px(11.))
                                            .line_height(px(15.))
                                            .text_color(solid(d::TERTIARY))
                                            .child(format!("#{:02}", index + 1)),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .text_size(px(12.5))
                                    .line_height(px(17.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(solid(d::TEXT))
                                    .whitespace_normal()
                                    .child(node.title.clone()),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .text_size(px(11.5))
                                    .line_height(px(17.))
                                    .text_color(solid(d::SECONDARY))
                                    .whitespace_normal()
                                    .child(node.body.clone()),
                            ),
                    ),
            );
        }

        list = list.child(overline(
            mono,
            format!("CONNECTIONS · {}", stats.connections),
            solid(d::TERTIARY),
        ));

        if connections.is_empty() {
            list = list.child(
                div()
                    .w_full()
                    .text_size(px(12.))
                    .line_height(px(17.))
                    .text_color(solid(d::SECONDARY))
                    .whitespace_normal()
                    .child("No dependencies — the proposed nodes stand alone."),
            );
        } else {
            for connection in &connections {
                list = list.child(
                    h_flex()
                        .w_full()
                        .min_w(px(0.))
                        .items_start()
                        .gap(px(8.))
                        .py(px(8.))
                        .border_b_1()
                        .border_color(solid(d::LINE_SUBTLE))
                        .child(div().pt(px(5.)).child(skin::led(d::ACCENT)))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w(px(0.))
                                .flex_wrap()
                                .items_center()
                                .gap_x(px(5.))
                                .gap_y(px(2.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .line_height(px(17.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(solid(d::TEXT))
                                        .whitespace_normal()
                                        .child(connection.from.clone()),
                                )
                                .child(icon(UiIcon::ArrowRight, 13., solid(d::TERTIARY)))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .line_height(px(17.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(solid(d::TEXT))
                                        .whitespace_normal()
                                        .child(connection.to.clone()),
                                ),
                        ),
                );
            }
        }

        list.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn mode_row(
        &self,
        id: &'static str,
        mode: ApplyMode,
        title: &'static str,
        detail: String,
        selected: bool,
        enabled: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let title_color = if selected { d::ACCENT_TEXT } else { d::TEXT };
        let detail_color = if selected { d::SECONDARY } else { d::TERTIARY };

        let base = div()
            .id(id)
            .debug_selector(move || id.to_string())
            .w_full()
            .min_h(px(48.))
            .flex()
            .when(compact, |card| card.flex_col().justify_center().gap(px(4.)))
            .when(!compact, |card| card.flex_row().items_center().gap(px(9.)))
            .px(px(if compact { 8. } else { 10. }))
            .py(px(if compact { 7. } else { 6. }))
            .rounded(px(d::RADIUS_NODE))
            .border_1();

        let row = if selected {
            base.bg(solid(d::SELECTED))
                .border_color(solid(d::ACCENT_BORDER))
                .when(enabled, |row| {
                    row.cursor_pointer()
                        .hover(|style| style.border_color(solid(d::ACCENT)))
                })
                .when(!enabled, |row| row.cursor_default())
        } else {
            base.bg(solid(d::RAISED))
                .border_color(solid(d::LINE_SUBTLE))
                .when(enabled, |row| {
                    row.cursor_pointer().hover(|style| {
                        style
                            .bg(solid(d::HOVER))
                            .border_color(solid(d::LINE_STRONG))
                    })
                })
                .when(!enabled, |row| row.cursor_default())
        };

        let indicator = div()
            .flex_none()
            .size(px(16.))
            .flex()
            .items_center()
            .justify_center()
            .when(selected, |slot| {
                slot.child(icon(UiIcon::Check, 14., solid(d::ACCENT_TEXT)))
            })
            .when(!selected, |slot| {
                slot.child(
                    div()
                        .size(px(14.))
                        .rounded_full()
                        .border_1()
                        .border_color(solid(d::LINE_STRONG)),
                )
            });
        let title_el = div()
            .flex_none()
            .text_size(px(12.))
            .line_height(px(16.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(solid(title_color))
            .child(title);

        let row = row.when(enabled, |row| {
            row.on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                this.choose_mode(mode, cx);
            }))
        });
        if compact {
            // Compact: two side-by-side radio cards with the detail beneath
            // the title, keeping the fixed preview footer short enough for
            // the proposed nodes to stay visible above it.
            row.child(
                h_flex()
                    .items_center()
                    .gap(px(6.))
                    .child(indicator)
                    .child(title_el),
            )
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .text_color(solid(detail_color))
                    .whitespace_normal()
                    .child(detail),
            )
        } else {
            row.child(indicator).child(title_el).child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .text_color(solid(detail_color))
                    .whitespace_normal()
                    .child(detail),
            )
        }
    }

    fn render_preview_footer(&self, cx: &mut Context<Self>, compact: bool) -> Option<Div> {
        let proposed = self.proposal.as_ref()?;
        let inset = pad(compact);
        let fresh = self.is_proposal_fresh(cx);
        let interactive = self.stage == Stage::Reviewing && !self.applied;
        let existing_has_content = logic::graph_has_content(&self.existing);

        // Definite inner width (pane width minus its 1px borders): wrapped
        // footer text keeps its measured height when the pane is flexed.
        let pane_inner = if compact {
            RIGHT_W_COMPACT - 2.
        } else {
            RIGHT_W - 2.
        };
        let footer_gap = if compact { 6. } else { 8. };
        let mut footer = v_flex()
            .w(px(pane_inner))
            .flex_shrink_0()
            .gap(px(footer_gap))
            .px(px(inset))
            .py(px(if compact { 8. } else { 10. }));
        let append = self.mode_row(
            "dictate-mode-append",
            ApplyMode::Append,
            "Append",
            logic::append_mode_detail(&self.existing, proposed),
            self.apply_mode == ApplyMode::Append,
            interactive,
            compact,
            cx,
        );
        let replace = self.mode_row(
            "dictate-mode-replace",
            ApplyMode::Replace,
            "Replace",
            logic::replace_mode_detail(&self.existing, proposed),
            self.apply_mode == ApplyMode::Replace,
            interactive,
            compact,
            cx,
        );
        footer = if compact {
            footer.child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap(px(8.))
                    .child(div().flex_1().min_w(px(0.)).child(append))
                    .child(div().flex_1().min_w(px(0.)).child(replace)),
            )
        } else {
            footer.child(append).child(replace)
        };

        let warning_band = match self.apply_mode {
            ApplyMode::Append => band(
                UiIcon::Info,
                d::ACCENT,
                d::SUNKEN,
                d::SECONDARY,
                logic::append_warning(&self.existing, proposed),
                compact,
            ),
            ApplyMode::Replace => {
                let (_led, warning) = logic::replace_warning(&self.existing);
                if existing_has_content {
                    band(
                        UiIcon::Warning,
                        d::DANGER,
                        d::DANGER_SOFT,
                        d::TEXT,
                        warning,
                        compact,
                    )
                } else {
                    band(
                        UiIcon::Warning,
                        d::WARNING,
                        d::WARNING_SOFT,
                        d::TEXT,
                        warning,
                        compact,
                    )
                }
            }
        };
        footer = footer.child(warning_band);

        if let Some(error) = &self.apply_error {
            footer = footer.child(band(
                UiIcon::Warning,
                d::DANGER,
                d::DANGER_SOFT,
                d::TEXT,
                error.clone(),
                compact,
            ));
        }

        let (apply_label, apply_tone) = if self.applied {
            ("Applied — closing…".to_string(), Tone::Primary)
        } else if self.apply_mode == ApplyMode::Replace {
            ("Replace graph".to_string(), Tone::Destructive)
        } else {
            ("Apply to graph".to_string(), Tone::Primary)
        };
        let can_apply = fresh && interactive;
        let apply = action_button("dictate-apply", apply_label, apply_tone, can_apply)
            .debug_selector(|| "dictate-apply".into())
            .px(px(14.))
            .when(can_apply, |button| {
                button.on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.apply(cx);
                }))
            });

        let edit_enabled = !self.applied;
        let edit = action_button(
            "dictate-edit-transcript",
            "Edit transcript",
            Tone::Secondary,
            edit_enabled,
        )
        .debug_selector(|| "dictate-edit-transcript".into())
        .px(px(10.))
        .when(edit_enabled, |button| {
            button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.focus_transcript(window, cx);
            }))
        });

        Some(
            footer.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .child(edit)
                    .child(apply),
            ),
        )
    }

    /// Entry point used by `Render for Dictate` in `dictate.rs`.
    pub(super) fn render_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let compact = window.viewport_size().width < px(d::COMPACT_WIDTH);
        let gap = if compact { 10. } else { 12. };
        let row_pad = if compact { 10. } else { 12. };
        skin::shell()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            // The focused transcript Input uses gpui-component's own Escape
            // action binding and propagates it when it has nothing to dismiss.
            // Catch it here and route through the same guarded state machine
            // as the app-level Escape shortcut; stop propagation so a single
            // keypress can never run the guard twice.
            .on_action(cx.listener(|this, _: &InputEscape, window, cx| {
                cx.stop_propagation();
                this.handle_escape(window, cx);
            }))
            .child(self.render_header(cx, compact))
            .child(
                // Stretch all three panes to the bounded row height. Using
                // the default item alignment (stretch) keeps each pane inside
                // the deck between the header and footer; every pane owns its
                // own min-height and vertical scrolling instead of centering
                // overflowing natural heights over the chrome.
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .gap(px(gap))
                    .px(px(gutter(compact)))
                    .py(px(row_pad))
                    .child(self.render_left(cx, compact))
                    .child(self.render_middle(window, cx, compact))
                    .child(self.render_preview(window, cx, compact)),
            )
            .child(self.render_footer(cx, compact))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_audio_hint_matches_capture_stage_and_transcript_state() {
        assert_eq!(
            empty_audio_hint(Stage::Recording, false),
            "Recording on this device. Stop to transcribe."
        );
        assert_eq!(
            empty_audio_hint(Stage::StartingMic, false),
            "Opening the microphone… recording starts in a moment."
        );
        assert_eq!(
            empty_audio_hint(Stage::StoppingMic, false),
            "Finishing the recording and preparing the WAV…"
        );
        assert_eq!(
            empty_audio_hint(Stage::Editing, true),
            "Start a new recording or import a WAV."
        );
        assert_eq!(
            empty_audio_hint(Stage::Reviewing, true),
            "Start a new recording or import a WAV."
        );
        assert_eq!(
            empty_audio_hint(Stage::Editing, false),
            "Use the mic, import a WAV, or type in Transcript."
        );
    }
}
