//! Rendering for the Dictate panel: aero's translucent ocean-blue molded-plastic
//! instrument layout with three compact columns — capture, transcript, and a
//! clearly labelled preview — plus a status footer. Surfaces come from
//! `crate::skin` (shell, panels, dark LCD wells, buttons, LEDs) so the panel
//! follows the shared skin; only subtle accent tints are local to this file.
//! All state transitions live in `dictate.rs`; these functions only read state
//! and wire clicks.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Focusable as _, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, linear_color_stop, linear_gradient,
    px, relative, rgb,
};
use gpui_component::{
    ActiveTheme as _, h_flex,
    input::{Escape as InputEscape, Input},
    scroll::{Scrollbar, ScrollbarShow},
    v_flex,
};

use aero::recording::MAX_SECONDS;

use crate::graph::NodeKind;
use crate::skin::{self, Tone};

use super::logic::{self, ALERT_BORDER, ALERT_LED, ALERT_ON_DARK, AMBER_LED, ApplyMode, Failure};
use super::{Dictate, ESCAPE_ARM_WINDOW, SpeechState, Stage};

/// Error ink on shared molding/chrome surfaces.
const ALERT: u32 = 0xA31F27;
/// Width of the capture / speech rail.
const LEFT_W: f32 = 238.;
/// Inner content width of the speech card body: rail width minus the well's
/// 1px side borders and the scroll viewport's 10px horizontal padding. Giving
/// the scrolling body an explicit width prevents percentage widths inside the
/// scroll viewport from collapsing to a one-glyph column.
const SPEECH_BODY_W: f32 = LEFT_W - 22.;
/// Segments in the live input-level meter.
const METER_SEGMENTS: usize = 20;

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

fn mono_bold(mono: &SharedString, text: impl Into<SharedString>, color: Hsla, size: f32) -> Div {
    div()
        .font_family(mono.clone())
        .text_size(px(size))
        .line_height(px(size + 3.))
        .font_weight(FontWeight::BOLD)
        .text_color(color)
        .child(text.into())
}

fn rule() -> Div {
    div()
        .h(px(1.))
        .w_full()
        .flex_none()
        .bg(tint(skin::AQUA, 0.22))
}

fn well_rule() -> Div {
    div()
        .h(px(1.))
        .w_full()
        .flex_none()
        .bg(tint(skin::PAPER, 0.08))
}

fn kind_accent(kind: NodeKind) -> u32 {
    match kind {
        NodeKind::Function => skin::AQUA,
        NodeKind::System => skin::VIOLET,
        NodeKind::Note => skin::LIME,
    }
}

fn meter_color(index: usize) -> u32 {
    let frac = (index as f32 + 0.5) / METER_SEGMENTS as f32;
    if frac > 0.86 {
        0xFF6A5A
    } else if frac > 0.68 {
        AMBER_LED
    } else if frac > 0.45 {
        skin::LIME
    } else {
        skin::AQUA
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
        .bg(tint(skin::PAPER, 0.10))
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

fn detail_box(mono: &SharedString, text: &str, tint_color: u32) -> Div {
    div()
        .w_full()
        .p(px(7.))
        .rounded(px(5.))
        .border_1()
        .border_color(tint(tint_color, 0.36))
        .bg(tint(skin::DEEP, 0.6))
        .font_family(mono.clone())
        .text_size(px(9.5))
        .line_height(px(13.5))
        .text_color(solid(ALERT_ON_DARK))
        .child(text.to_string())
}

/// Reusable failure card: alert headline, guidance, raw detail, optional reply
/// excerpt, and action buttons. Used beside the transcript (audio failures)
/// and inside the preview column (model failures).
fn failure_block(
    detail_id: &'static str,
    failure: &Failure,
    actions: Option<AnyElement>,
    mono: &SharedString,
) -> Div {
    let mut card = skin::well()
        .w_full()
        .flex_shrink_0()
        .border_color(tint(ALERT_BORDER, 0.8))
        .flex()
        .flex_col()
        .gap(px(5.))
        .p(px(9.))
        .child(
            h_flex()
                .w_full()
                .gap(px(6.))
                .items_center()
                .child(skin::led(ALERT_LED))
                .child(mono_bold(mono, failure.title, solid(skin::PAPER), 9.5)),
        )
        .child(
            div()
                .w_full()
                .text_size(px(11.5))
                .line_height(px(15.5))
                .text_color(solid(skin::MUTED))
                .child(failure.message.clone()),
        );
    if let Some(detail) = &failure.detail {
        card = card.child(
            div()
                .id(detail_id)
                .w_full()
                .max_h(px(66.))
                .overflow_y_scroll()
                .child(detail_box(mono, detail, ALERT_LED)),
        );
    }
    if let Some(excerpt) = &failure.excerpt {
        card = card.child(
            v_flex()
                .w_full()
                .gap(px(2.))
                .child(mono_bold(
                    mono,
                    "REPLY EXCERPT",
                    tint(skin::MUTED, 0.95),
                    8.5,
                ))
                .child(
                    div()
                        .w_full()
                        .font_family(mono.clone())
                        .text_size(px(9.5))
                        .line_height(px(13.5))
                        .text_color(tint(skin::PAPER, 0.86))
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
        .px(px(5.))
        .py(px(1.))
        .rounded(px(3.))
        .border_1()
        .border_color(tint(skin::AQUA, 0.35))
        .bg(tint(skin::AQUA, 0.10))
        .child(mono_bold(
            mono,
            text.to_string(),
            tint(skin::INK, 0.72),
            8.5,
        ))
}

// ---------------------------------------------------------------------------
// Header / footer
// ---------------------------------------------------------------------------

impl Dictate {
    fn render_header(&self, cx: &mut Context<Self>) -> Div {
        let mono = mono(cx);
        let orb = div()
            .relative()
            .flex_shrink_0()
            .size(px(30.))
            .rounded_full()
            .border_1()
            .border_color(tint(skin::AQUA, 0.85))
            .bg(linear_gradient(
                155.,
                linear_color_stop(solid(0x8CEBFF), 0.0),
                linear_color_stop(solid(0x0A4BA6), 1.0),
            ))
            .child(
                div()
                    .absolute()
                    .top(px(3.))
                    .left(px(5.))
                    .w(px(11.))
                    .h(px(7.))
                    .rounded_full()
                    .bg(tint(skin::PAPER, 0.62)),
            );

        let model = logic::model_label(&self.model);
        let model_pill = h_flex()
            .flex_shrink_0()
            .h(px(32.))
            .px(px(10.))
            .gap(px(8.))
            .rounded(px(6.))
            .border_1()
            .border_color(tint(skin::EDGE, 0.9))
            .bg(solid(skin::DEEP))
            .child(skin::led(if self.model.id.trim().is_empty() {
                skin::STEEL
            } else {
                skin::LIME
            }))
            .child(
                v_flex()
                    .min_w_0()
                    .max_w(px(226.))
                    .gap(px(0.))
                    .child(mono_bold(&mono, "TARGET MODEL", solid(skin::MUTED), 8.5))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .line_height(px(14.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(solid(skin::PAPER))
                            .truncate()
                            .child(model),
                    ),
            );

        let close = skin::button("dictate-close", "Close", Tone::Silver)
            .debug_selector(|| "dictate-close".into())
            .px(px(14.));
        let close = if self.applied {
            close.opacity(0.45).cursor_default()
        } else {
            close.on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.close_and_emit(cx);
            }))
        };

        h_flex()
            .flex_shrink_0()
            .justify_between()
            .items_center()
            .gap(px(12.))
            .child(
                h_flex().flex_1().min_w_0().gap(px(10.)).child(orb).child(
                    v_flex()
                        .min_w_0()
                        .gap(px(0.))
                        .child(mono_bold(
                            &mono,
                            "AERO // DICTATE DECK",
                            tint(skin::INK, 0.68),
                            9.5,
                        ))
                        .child(
                            div()
                                .text_size(px(20.))
                                .line_height(px(24.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(solid(skin::INK))
                                .truncate()
                                .child("Dictate a workflow"),
                        ),
                ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap(px(8.))
                    .child(model_pill)
                    .child(close),
            )
    }

    fn footer_status(&self, cx: &App) -> (u32, Hsla, String) {
        let strong = tint(skin::INK, 0.84);
        let mid = tint(skin::INK, 0.76);
        let alert = solid(ALERT);
        if self.applied {
            return (
                skin::LIME,
                strong,
                "Applied to the graph — closing…".to_string(),
            );
        }
        if let Some(armed) = self.escape_armed_at
            && armed.elapsed() <= ESCAPE_ARM_WINDOW
        {
            return (
                AMBER_LED,
                alert,
                "Press Esc again to discard this dictation and close — nothing will be applied."
                    .to_string(),
            );
        }
        let model = logic::short_label(&logic::model_label(&self.model), 32);
        match self.stage {
            Stage::StartingMic => (
                skin::AQUA,
                mid,
                "Opening the microphone… audio is captured only after you pressed Start."
                    .to_string(),
            ),
            Stage::Recording => (
                ALERT_LED,
                strong,
                format!(
                    "Recording live — speak now. Stops automatically at {}. Audio stays on this device.",
                    logic::fmt_clock(MAX_SECONDS as f64)
                ),
            ),
            Stage::StoppingMic => (
                skin::AQUA,
                mid,
                "Finishing the recording and preparing the WAV…".to_string(),
            ),
            Stage::Importing => (
                skin::AQUA,
                mid,
                "Choose a compatible WAV: 16 kHz, mono, 16-bit PCM.".to_string(),
            ),
            Stage::ValidatingWav => (
                skin::AQUA,
                mid,
                "Checking that the WAV is 16 kHz, mono, 16-bit PCM…".to_string(),
            ),
            Stage::Transcribing => (
                skin::AQUA,
                mid,
                format!(
                    "Transcribing locally on this device… {}. Audio never leaves this machine.",
                    logic::fmt_elapsed(self.stage_started.elapsed())
                ),
            ),
            Stage::Generating => (
                skin::AQUA,
                mid,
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
                            skin::LIME,
                            strong,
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
                                    AMBER_LED,
                                    alert,
                                    "Preview ready — Replace discards the current graph. Nothing changes until you confirm.".to_string(),
                                )
                            } else {
                                (
                                    skin::LIME,
                                    strong,
                                    "Preview ready — the current graph is empty, so Apply simply adds the preview.".to_string(),
                                )
                            }
                        }
                    }
                } else {
                    (
                        AMBER_LED,
                        alert,
                        "Transcript changed after this preview was generated — Apply is disabled. Regenerate to refresh it.".to_string(),
                    )
                }
            }
            Stage::Editing => {
                if let Some(notice) = &self.notice {
                    (skin::AQUA, strong, notice.clone())
                } else if self.audio_failure.is_some() {
                    if matches!(self.speech, SpeechState::NotReady(_)) {
                        (
                            AMBER_LED,
                            alert,
                            format!(
                                "Local speech needs a one-time {} model download — or type the transcript below. Audio stays on this device.",
                                logic::MODEL_DOWNLOAD_SIZE
                            ),
                        )
                    } else {
                        (
                            AMBER_LED,
                            alert,
                            "Couldn't finish that audio step — see the message beside the transcript, or type below.".to_string(),
                        )
                    }
                } else if self.transcript(cx).trim().is_empty() {
                    (
                        skin::STEEL,
                        mid,
                        format!(
                            "Record, import a WAV, or type the workflow below — then generate a preview with {model}."
                        ),
                    )
                } else {
                    (
                        skin::AQUA,
                        mid,
                        format!(
                            "Transcript ready to review — press Generate graph to preview a proposal from {model}. Only the transcript is sent, and only after you press Generate."
                        ),
                    )
                }
            }
        }
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> Div {
        let mono = mono(cx);
        let (led, color, note) = self.footer_status(cx);
        let cancel = skin::button("dictate-cancel", "Cancel", Tone::Silver)
            .debug_selector(|| "dictate-cancel".into())
            .px(px(18.));
        let cancel = if self.applied {
            cancel.opacity(0.45).cursor_default()
        } else {
            cancel.on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.close_and_emit(cx);
            }))
        };
        h_flex()
            .flex_shrink_0()
            .justify_between()
            .items_center()
            .gap(px(10.))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(7.))
                    .child(skin::led(led))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(mono.clone())
                            .text_size(px(9.5))
                            .line_height(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(color)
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
    // Left rail: capture + local speech
    // -----------------------------------------------------------------------

    fn render_capture(&self, cx: &mut Context<Self>) -> Div {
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
                tint(skin::PAPER, 0.09)
            };
            div()
                .flex_1()
                .min_w(px(0.))
                .h(px(10.))
                .rounded(px(1.5))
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
            ALERT_LED
        } else {
            skin::AQUA
        };
        let percent = if recording {
            format!("{}%", (level * 100.).round() as u32)
        } else {
            "—".to_string()
        };

        let meter = skin::well()
            .w_full()
            .flex_shrink_0()
            .p(px(9.))
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(if recording { ALERT_LED } else { skin::STEEL }))
                            .child(mono_bold(&mono, "INPUT LEVEL", solid(skin::PAPER), 9.)),
                    )
                    .child(mono_bold(
                        &mono,
                        percent,
                        if recording {
                            solid(skin::LIME)
                        } else {
                            tint(skin::MUTED, 0.95)
                        },
                        10.5,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_end()
                    .gap(px(2.5))
                    .h(px(12.))
                    .children(segments),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .child(mono_bold(
                        &mono,
                        format!(
                            "{} / {}",
                            logic::fmt_elapsed(elapsed),
                            logic::fmt_clock(limit_secs)
                        ),
                        solid(skin::PAPER),
                        11.5,
                    ))
                    .child(mono_bold(
                        &mono,
                        "16 kHz · MONO",
                        tint(skin::MUTED, 0.92),
                        8.5,
                    )),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(3.))
                    .rounded_full()
                    .bg(tint(skin::PAPER, 0.09))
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
                ("Start mic".to_string(), Tone::Aqua, self.can_capture())
            }
            Stage::StartingMic => ("Starting…".to_string(), Tone::Aqua, false),
            Stage::Recording => ("Stop & transcribe".to_string(), Tone::Danger, true),
            Stage::StoppingMic => ("Finishing…".to_string(), Tone::Aqua, false),
            Stage::Importing | Stage::ValidatingWav | Stage::Transcribing | Stage::Generating => {
                ("Start mic".to_string(), Tone::Aqua, false)
            }
        };
        let primary = skin::button("dictate-capture-primary", primary_label, primary_tone)
            .debug_selector(|| "dictate-capture-primary".into())
            .flex_1()
            .px(px(8.));
        let primary = if primary_enabled && !self.applied {
            primary.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.on_primary_capture(window, cx);
            }))
        } else {
            primary.opacity(0.45).cursor_default()
        };

        let (secondary_label, secondary_enabled) = match self.stage {
            Stage::Editing | Stage::Reviewing => ("Import WAV…", self.can_capture()),
            Stage::StartingMic | Stage::Recording | Stage::StoppingMic | Stage::Importing => {
                ("Cancel", true)
            }
            Stage::ValidatingWav => ("Checking…", false),
            Stage::Transcribing | Stage::Generating => ("Import WAV…", false),
        };
        let secondary = skin::button("dictate-capture-secondary", secondary_label, Tone::Silver)
            .debug_selector(|| "dictate-capture-secondary".into())
            .flex_none()
            .px(px(8.));
        let secondary = if secondary_enabled && !self.applied {
            secondary.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.on_secondary_capture(window, cx);
            }))
        } else {
            secondary.opacity(0.45).cursor_default()
        };

        let audio_strip = match &self.audio {
            Some(audio) => {
                let led = if self.stage == Stage::Transcribing {
                    skin::AQUA
                } else {
                    skin::LIME
                };
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.))
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(tint(skin::AQUA, 0.30))
                    .bg(tint(skin::AQUA, 0.09))
                    .child(skin::led(led))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(0.))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .line_height(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(solid(skin::INK))
                                    .truncate()
                                    .child(audio.title()),
                            )
                            .child(
                                div()
                                    .font_family(mono.clone())
                                    .text_size(px(8.5))
                                    .line_height(px(11.))
                                    .text_color(tint(skin::INK, 0.66))
                                    .truncate()
                                    .child(audio.detail()),
                            ),
                    )
            }
            None => div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .px(px(8.))
                .py(px(6.))
                .rounded(px(5.))
                .border_1()
                .border_color(tint(skin::AQUA, 0.20))
                .bg(tint(skin::PAPER, 0.05))
                .child(skin::led(skin::STEEL))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(10.5))
                        .line_height(px(13.5))
                        .text_color(tint(skin::INK, 0.68))
                        .child(empty_audio_hint(self.stage, has_transcript)),
                ),
        };

        let header_led = if recording {
            ALERT_LED
        } else if matches!(
            self.stage,
            Stage::StartingMic | Stage::StoppingMic | Stage::ValidatingWav
        ) {
            skin::AQUA
        } else if self.audio.is_some() {
            skin::LIME
        } else {
            skin::STEEL
        };

        skin::panel()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(9.))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(header_led))
                            .child(skin::label("01 · Capture")),
                    )
                    .child(mono_bold(&mono, "MIC OR WAV", tint(skin::INK, 0.58), 8.5)),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(6.))
                    .child(primary)
                    .child(secondary),
            )
            .child(meter)
            .child(audio_strip)
    }

    fn render_speech(&self, cx: &mut Context<Self>) -> Div {
        let mono = mono(cx);
        let model = logic::short_label(&logic::model_label(&self.model), 28);
        let (led, body) = match &self.speech {
            SpeechState::Checking => {
                let elapsed = self.status_started.map(|at| at.elapsed()).unwrap_or_default();
                (
                    skin::AQUA,
                    v_flex()
                        .flex_none()
                        .w(px(SPEECH_BODY_W))
                        .min_w_0()
                        .gap(px(6.))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_size(px(12.5))
                                .line_height(px(16.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(solid(skin::PAPER))
                                .child("Checking local speech…"),
                        )
                        .child(indeterminate_bar(elapsed, skin::AQUA))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .line_height(px(14.5))
                                .text_color(solid(skin::MUTED))
                                .child(format!(
                                    "Looking for the on-device transcription engine ({})… Audio never leaves this machine.",
                                    logic::MODEL_DISPLAY_NAME
                                )),
                        ),
                )
            }
            SpeechState::Ready(backend) => (
                skin::LIME,
                v_flex()
                    .flex_none()
                    .w(px(SPEECH_BODY_W))
                    .min_w_0()
                    .gap(px(5.))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(12.5))
                            .line_height(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(skin::PAPER))
                            .whitespace_normal()
                            .child(backend.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(10.5))
                            .line_height(px(14.5))
                            .text_color(solid(skin::MUTED))
                            .whitespace_normal()
                            .child(format!(
                                "Local transcription on this device. Recordings stay local; only the reviewed transcript goes to {model} after you press Generate."
                            )),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(skin::LIME))
                            .child(mono_bold(&mono, "ON-DEVICE · READY", solid(skin::LIME), 9.)),
                    ),
            ),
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
                    .flex_none()
                    .w(px(SPEECH_BODY_W))
                    .min_w_0()
                    .gap(px(5.))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(12.5))
                            .line_height(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(skin::PAPER))
                            .whitespace_normal()
                            .child(heading),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(10.5))
                            .line_height(px(14.5))
                            .text_color(solid(skin::MUTED))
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
                    let accent = if cancelling { AMBER_LED } else { skin::AQUA };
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
                                .child(mono_bold(
                                    &mono,
                                    format!("{label} · {}", logic::fmt_elapsed(elapsed)),
                                    solid(if cancelling { AMBER_LED } else { skin::LIME }),
                                    9.5,
                                ))
                                .child(mono_bold(
                                    &mono,
                                    logic::MODEL_DOWNLOAD_SIZE,
                                    tint(skin::MUTED, 0.92),
                                    8.5,
                                )),
                        );
                    // The job stays owned until its worker exits; the button
                    // is inert while cancelling so no second install can start.
                    let cancel_button = skin::button(
                        "dictate-provision-cancel",
                        if cancelling {
                            "Cancelling…"
                        } else {
                            "Cancel download"
                        },
                        Tone::Silver,
                    )
                    .debug_selector(|| "dictate-provision-cancel".into())
                    .px(px(10.));
                    body = body.child(if cancelling {
                        cancel_button.opacity(0.6).cursor_default()
                    } else {
                        cancel_button.on_click(cx.listener(
                            |this, _: &ClickEvent, _window, cx| {
                                this.cancel_provision(cx);
                            },
                        ))
                    });
                } else if self.status_job.is_some() {
                    body = body
                        .child(indeterminate_bar(Duration::ZERO, skin::AQUA))
                        .child(mono_bold(
                            &mono,
                            "RECHECKING LOCAL SPEECH…",
                            solid(skin::AQUA),
                            9.,
                        ));
                } else {
                    if can_download {
                        body = body.child(
                            skin::button(
                                "dictate-provision",
                                format!("Download model · {}", logic::MODEL_DOWNLOAD_SIZE),
                                Tone::Aqua,
                            )
                            .debug_selector(|| "dictate-provision".into())
                            .px(px(10.))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.provision_speech(window, cx);
                            })),
                        );
                    }
                    body = body.child(
                        h_flex().w_full().justify_end().child(
                            skin::button("dictate-speech-recheck", "Recheck", Tone::Silver)
                                .debug_selector(|| "dictate-speech-recheck".into())
                                .px(px(9.))
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.recheck_speech(window, cx);
                                })),
                        ),
                    );
                }

                // Raw diagnostics scroll with the panel below the actions. The
                // routine "model not installed" status adds nothing to the
                // compact summary above, so it is omitted.
                if let Some(error) = &self.speech_error {
                    body = body.child(detail_box(&mono, error, ALERT_LED));
                } else if !detail.trim().is_empty()
                    && self.provision_job.is_none()
                    && issue != logic::SpeechIssue::ModelMissing
                {
                    body = body.child(detail_box(&mono, detail, ALERT_LED));
                }
                (ALERT_LED, body)
            }
        };

        skin::well()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .justify_between()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .pt(px(8.))
                    .pb(px(6.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(led))
                            .child(mono_bold(&mono, "LOCAL SPEECH", solid(skin::PAPER), 9.5)),
                    )
                    .child(mono_bold(&mono, "ON-DEVICE", tint(skin::MUTED, 0.9), 8.5)),
            )
            .child(well_rule())
            .child(
                // A real flex column scroll viewport: the body is a non-
                // shrinking full-width flex item, so every text block wraps to
                // the card width (never to a one-glyph column) and the card
                // scrolls vertically when the setup/error guidance is taller
                // than the shortest supported window.
                div()
                    .id("dictate-speech-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .overflow_y_scroll()
                    .px(px(10.))
                    .py(px(8.))
                    .child(body),
            )
    }

    fn render_left(&self, cx: &mut Context<Self>) -> Div {
        v_flex()
            .w(px(LEFT_W))
            .flex_shrink_0()
            .min_h_0()
            .gap(px(8.))
            .child(self.render_capture(cx))
            .child(self.render_speech(cx))
    }

    // -----------------------------------------------------------------------
    // Middle column: transcript + failure + generate button
    // -----------------------------------------------------------------------

    fn render_transcript(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let mono = mono(cx);
        let transcript = self.transcript(cx);
        let (chars, words) = logic::transcript_stats(&transcript);
        let focused = self.transcript_input.focus_handle(cx).is_focused(window);

        let (state_label, state_color) = match self.stage {
            Stage::Recording => ("LISTENING", ALERT_LED),
            Stage::StartingMic => ("MIC…", skin::AQUA),
            Stage::StoppingMic => ("FINISHING", skin::AQUA),
            Stage::Transcribing => ("TRANSCRIBING", skin::AQUA),
            Stage::Generating => ("GENERATING", skin::AQUA),
            Stage::Reviewing => ("REVIEW", skin::LIME),
            _ => ("EDITABLE", skin::AQUA),
        };

        let (hint, hint_color, shimmer) = if self.stage == Stage::Transcribing {
            (
                format!(
                    "Transcribing on this device… {}",
                    logic::fmt_elapsed(self.stage_started.elapsed())
                ),
                solid(skin::AQUA),
                true,
            )
        } else if self.stage == Stage::Editing
            && self.auto_transcribe
            && matches!(self.speech, SpeechState::Checking)
        {
            (
                "Waiting for the local speech engine…".to_string(),
                solid(skin::AQUA),
                true,
            )
        } else if self.stage == Stage::Generating {
            (
                "Editing the transcript cancels this run — no stale results.".to_string(),
                solid(skin::AQUA),
                false,
            )
        } else if self.stage == Stage::Reviewing {
            if self.is_proposal_fresh(cx) {
                (
                    "Preview ready. Edit here to refine, then regenerate.".to_string(),
                    tint(skin::MUTED, 0.96),
                    false,
                )
            } else {
                (
                    "Transcript changed — regenerate to refresh the preview.".to_string(),
                    solid(AMBER_LED),
                    false,
                )
            }
        } else if transcript.trim().is_empty() {
            (
                "Always editable — type or paste here without a microphone.".to_string(),
                tint(skin::MUTED, 0.95),
                false,
            )
        } else {
            (
                "Review the transcript — edits are never sent until you press Generate."
                    .to_string(),
                tint(skin::MUTED, 0.95),
                false,
            )
        };

        let footer = h_flex()
            .w_full()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.))
            .px(px(10.))
            .py(px(6.))
            .when(shimmer, |row| {
                row.child(
                    div()
                        .w(px(26.))
                        .flex_shrink_0()
                        .child(indeterminate_bar(self.stage_started.elapsed(), skin::AQUA)),
                )
            })
            .child(
                div()
                    .flex_auto()
                    .min_w_0()
                    .font_family(mono.clone())
                    .text_size(px(9.))
                    .line_height(px(12.))
                    .text_color(hint_color)
                    .whitespace_normal()
                    .child(hint),
            );

        skin::well()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(7.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .min_w_0()
                            .child(skin::led(match self.stage {
                                Stage::Recording => ALERT_LED,
                                Stage::Transcribing
                                | Stage::Generating
                                | Stage::StartingMic
                                | Stage::StoppingMic => skin::AQUA,
                                Stage::Reviewing => skin::LIME,
                                _ => skin::STEEL,
                            }))
                            .child(mono_bold(&mono, "02 · TRANSCRIPT", solid(skin::PAPER), 9.5))
                            .child(
                                div()
                                    .flex_none()
                                    .h(px(15.))
                                    .px(px(5.))
                                    .flex()
                                    .items_center()
                                    .rounded(px(3.))
                                    .border_1()
                                    .border_color(tint(state_color, 0.55))
                                    .bg(tint(state_color, 0.12))
                                    .child(mono_bold(&mono, state_label, solid(state_color), 8.)),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono.clone())
                            .text_size(px(9.))
                            .line_height(px(11.))
                            .text_color(tint(skin::MUTED, 0.95))
                            .child(format!("{words} words · {chars} chars")),
                    ),
            )
            .child(rule())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .p(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .flex()
                            .flex_col()
                            .rounded(px(5.))
                            .border_1()
                            .border_color(if focused {
                                solid(skin::AQUA)
                            } else {
                                tint(skin::PAPER, 0.10)
                            })
                            .bg(tint(skin::DEEP, 0.45))
                            .overflow_hidden()
                            .child(
                                Input::new(&self.transcript_input)
                                    .appearance(false)
                                    .bordered(false)
                                    .focus_bordered(false)
                                    .cleanable(false)
                                    .h_full()
                                    .w_full()
                                    .min_h_0()
                                    .px(px(9.))
                                    .py(px(7.))
                                    .text_size(px(13.5))
                                    .text_color(solid(skin::PAPER)),
                            ),
                    ),
            )
            .child(rule())
            .child(footer)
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
                skin::button(
                    "dictate-transcribe-retry",
                    "Retry transcription",
                    Tone::Aqua,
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
                skin::button(
                    "dictate-failure-install",
                    format!("Download model · {}", logic::MODEL_DOWNLOAD_SIZE),
                    Tone::Lime,
                )
                .debug_selector(|| "dictate-failure-install".into())
                .px(px(8.))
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

    fn render_actions(&self, cx: &mut Context<Self>) -> Div {
        let mono = mono(cx);
        let transcript = self.transcript(cx);
        let has_text = !transcript.trim().is_empty();
        let model = logic::model_label(&self.model);
        let short = logic::short_label(&model, 16);

        let (label, tone, enabled) = if self.applied {
            ("Applied to graph".to_string(), Tone::Lime, false)
        } else {
            match self.stage {
                Stage::Generating => ("Stop generating".to_string(), Tone::Danger, true),
                Stage::Transcribing => ("Cancel transcription".to_string(), Tone::Danger, true),
                Stage::Reviewing => (format!("Regenerate graph · {short}"), Tone::Aqua, has_text),
                Stage::Editing => (format!("Generate graph · {short}"), Tone::Aqua, has_text),
                _ => (format!("Generate graph · {short}"), Tone::Aqua, false),
            }
        };
        let button = skin::button("dictate-primary-action", label, tone)
            .debug_selector(|| "dictate-primary-action".into())
            .w_full()
            .px(px(12.));
        let button = if enabled {
            button.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.on_primary_action(window, cx);
            }))
        } else {
            button.opacity(0.45).cursor_default()
        };

        let led = if self.applied {
            skin::LIME
        } else {
            match self.stage {
                Stage::Generating | Stage::Transcribing => skin::AQUA,
                _ if has_text => skin::LIME,
                _ => skin::STEEL,
            }
        };

        let mut row = h_flex()
            .w_full()
            .items_center()
            .gap(px(6.))
            .child(skin::led(led))
            .child(skin::label("Target"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.5))
                    .line_height(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(solid(skin::INK))
                    .truncate()
                    .child(model.clone()),
            );
        if self.stage == Stage::Generating && !self.applied {
            row = row.child(mono_bold(
                &mono,
                logic::fmt_elapsed(self.stage_started.elapsed()),
                solid(skin::INK),
                9.5,
            ));
        } else if self.applied {
            row = row.child(mono_bold(&mono, "APPLIED", solid(ALERT), 8.5));
        }

        skin::panel()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(8.))
            .child(row)
            .child(button)
    }

    fn render_middle(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .gap(px(8.))
            .child(self.render_transcript(window, cx))
            .when_some(self.render_audio_failure(cx), |column, card| {
                column.child(card)
            })
            .child(self.render_actions(cx))
    }

    // -----------------------------------------------------------------------
    // Right column: clearly labelled preview
    // -----------------------------------------------------------------------

    fn render_preview(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let mono = mono(cx);
        let (led, badge, badge_color) = if self.applied {
            (skin::LIME, "APPLIED", skin::LIME)
        } else if self.proposal.is_some() {
            if self.is_proposal_fresh(cx) {
                (skin::LIME, "READY TO APPLY", skin::LIME)
            } else {
                (AMBER_LED, "STALE — REGENERATE", AMBER_LED)
            }
        } else if self.stage == Stage::Generating {
            (skin::AQUA, "GENERATING", skin::AQUA)
        } else if self.proposal_failure.is_some() {
            (ALERT_LED, "FAILED", ALERT_ON_DARK)
        } else {
            (skin::STEEL, "NO PREVIEW YET", skin::MUTED)
        };

        let mut well = skin::well()
            .flex_1()
            .min_w(px(280.))
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(7.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .min_w_0()
                            .child(skin::led(led))
                            .child(mono_bold(&mono, "03 · PREVIEW", solid(skin::PAPER), 9.5)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .h(px(16.))
                            .px(px(6.))
                            .flex()
                            .items_center()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(tint(badge_color, 0.55))
                            .bg(tint(badge_color, 0.12))
                            .child(mono_bold(&mono, badge, solid(badge_color), 8.)),
                    ),
            )
            .child(rule())
            .child(self.render_preview_body(window, cx));

        if let Some(footer) = self.render_preview_footer(cx) {
            well = well.child(well_rule()).child(footer);
        }
        well
    }

    fn render_preview_body(&self, _window: &Window, cx: &mut Context<Self>) -> Div {
        let mono = mono(cx);
        let content: AnyElement = if self.proposal.is_some() {
            self.render_review_list(&mono, cx)
        } else if self.stage == Stage::Generating {
            self.render_generating_body(&mono)
        } else if let Some(failure) = &self.proposal_failure {
            self.render_proposal_failure(failure, &mono, cx)
        } else {
            self.render_preview_empty(&mono)
        };

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(
                div()
                    .id("dictate-preview-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.review_scroll)
                    .child(content),
            )
            .child(div().absolute().inset_0().child(
                Scrollbar::vertical(&self.review_scroll).scrollbar_show(ScrollbarShow::Always),
            ))
    }

    fn render_preview_empty(&self, mono: &SharedString) -> AnyElement {
        let step = |number: &'static str, text: String| {
            h_flex()
                .w_full()
                .items_start()
                .gap(px(7.))
                .child(div().flex_none().w(px(18.)).child(mono_bold(
                    mono,
                    number,
                    solid(skin::AQUA),
                    9.,
                )))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(11.5))
                        .line_height(px(15.5))
                        .text_color(tint(skin::PAPER, 0.86))
                        .child(text),
                )
        };
        let model = logic::short_label(&logic::model_label(&self.model), 34);

        v_flex()
            .w_full()
            .p(px(12.))
            .gap(px(9.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(6.))
                    .child(skin::led(skin::STEEL))
                    .child(mono_bold(
                        mono,
                        "NOTHING TO PREVIEW YET",
                        solid(skin::PAPER),
                        9.5,
                    )),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(12.))
                    .line_height(px(16.5))
                    .text_color(solid(skin::MUTED))
                    .child("Generate a preview to see every proposed node — its type, title, and full body — plus every prerequisite connection before anything touches your graph."),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap(px(5.))
                    .child(step("01", "Record with the mic, import a WAV, or type the transcript".to_string()))
                    .child(step("02", "Review and edit the transcript".to_string()))
                    .child(step("03", format!("Generate a preview with {model}")))
                    .child(step("04", "Choose Append or Replace, then Apply".to_string())),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap(px(2.))
                    .p(px(8.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(tint(skin::PAPER, 0.09))
                    .bg(tint(skin::PAPER, 0.035))
                    .child(mono_bold(
                        mono,
                        "CURRENT GRAPH · PRESERVED BY APPEND",
                        tint(skin::MUTED, 0.95),
                        8.5,
                    ))
                    .child(
                        div()
                            .w_full()
                            .font_family(mono.clone())
                            .text_size(px(10.))
                            .line_height(px(14.))
                            .text_color(solid(skin::PAPER))
                            .child(logic::graph_contents_summary(&self.existing)),
                    ),
            )
            .into_any_element()
    }

    fn render_generating_body(&self, mono: &SharedString) -> AnyElement {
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
            .p(px(12.))
            .gap(px(8.))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
                            .child(skin::led(skin::AQUA))
                            .child(mono_bold(
                                mono,
                                "GENERATING PREVIEW",
                                solid(skin::PAPER),
                                9.5,
                            )),
                    )
                    .child(mono_bold(
                        mono,
                        logic::fmt_elapsed(elapsed),
                        solid(skin::AQUA),
                        10.5,
                    )),
            )
            .child(indeterminate_bar(elapsed, skin::AQUA))
            .child(
                div()
                    .w_full()
                    .text_size(px(12.))
                    .line_height(px(16.5))
                    .text_color(solid(skin::MUTED))
                    .child(format!(
                        "Asking {model} to turn the reviewed transcript into proposed nodes and connections. The run is read-only and isolated; nothing is written to disk."
                    )),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap(px(2.))
                    .p(px(8.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(tint(skin::PAPER, 0.10))
                    .bg(tint(skin::PAPER, 0.04))
                    .child(mono_bold(
                        mono,
                        "LATEST ACTIVITY",
                        tint(skin::MUTED, 0.92),
                        8.5,
                    ))
                    .child(
                        div()
                            .w_full()
                            .text_size(px(11.5))
                            .line_height(px(15.))
                            .text_color(solid(skin::PAPER))
                            .child(activity_text),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(px(8.))
                    .child(mono_bold(
                        mono,
                        "REPLY RECEIVED",
                        tint(skin::MUTED, 0.92),
                        8.5,
                    ))
                    .child(mono_bold(
                        mono,
                        format!("{chars} chars"),
                        solid(skin::PAPER),
                        9.5,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap(px(6.))
                    .child(div().pt(px(2.)).child(skin::led(AMBER_LED)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(10.5))
                            .line_height(px(14.))
                            .text_color(solid(skin::MUTED))
                            .child("Editing the transcript now cancels this run immediately, so a stale reply can never be shown or applied."),
                    ),
            )
            .into_any_element()
    }

    fn render_proposal_failure(
        &self,
        failure: &Failure,
        mono: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let retry_enabled =
            self.stage == Stage::Editing && !self.applied && !self.transcript(cx).trim().is_empty();
        let retry = skin::button("dictate-proposal-retry", "Retry generation", Tone::Aqua)
            .debug_selector(|| "dictate-proposal-retry".into())
            .px(px(12.));
        let retry = if retry_enabled {
            retry.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.generate(window, cx);
            }))
        } else {
            retry.opacity(0.45).cursor_default()
        };
        let actions = h_flex().gap(px(6.)).items_center().child(retry);
        v_flex()
            .w_full()
            .p(px(10.))
            .gap(px(8.))
            .child(failure_block(
                "dictate-reply-detail",
                failure,
                Some(actions.into_any_element()),
                mono,
            ))
            .child(
                div()
                    .w_full()
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .text_color(solid(skin::MUTED))
                    .child("Nothing was applied to your graph. Edit the transcript if needed, then retry."),
            )
            .into_any_element()
    }

    fn render_review_list(&self, mono: &SharedString, cx: &mut Context<Self>) -> AnyElement {
        let Some(proposed) = &self.proposal else {
            return self.render_preview_empty(mono);
        };
        let stats = logic::proposal_stats(proposed);
        let fresh = self.is_proposal_fresh(cx);
        let nodes = logic::node_previews(proposed);
        let connections = logic::connection_previews(proposed);

        let kind_chip = |kind: NodeKind, count: usize| {
            let accent = kind_accent(kind);
            h_flex()
                .items_center()
                .gap(px(4.))
                .h(px(18.))
                .px(px(6.))
                .rounded(px(4.))
                .border_1()
                .border_color(tint(accent, 0.6))
                .bg(tint(accent, 0.14))
                .child(
                    div()
                        .flex_none()
                        .size(px(5.))
                        .rounded_full()
                        .bg(solid(accent)),
                )
                .child(mono_bold(
                    mono,
                    format!("{} · {count}", kind.label().to_uppercase()),
                    solid(accent),
                    8.5,
                ))
        };

        let summary = v_flex()
            .w_full()
            .gap(px(4.))
            .p(px(8.))
            .rounded(px(5.))
            .border_1()
            .border_color(tint(skin::AQUA, 0.28))
            .bg(tint(skin::AQUA, 0.08))
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.))
                    .child(kind_chip(NodeKind::Function, stats.functions))
                    .child(kind_chip(NodeKind::System, stats.systems))
                    .child(kind_chip(NodeKind::Note, stats.notes)),
            )
            .child(
                div()
                    .w_full()
                    .font_family(mono.clone())
                    .text_size(px(9.))
                    .line_height(px(12.))
                    .text_color(tint(skin::MUTED, 0.98))
                    .child(format!(
                        "{} · {} · nothing applied yet",
                        logic::node_count_label(stats.total),
                        logic::connection_count_label(stats.connections)
                    )),
            );

        let mut list = v_flex()
            .w_full()
            .gap(px(8.))
            .p(px(10.))
            .pr(px(14.))
            .child(summary);

        if !fresh {
            list = list.child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap(px(7.))
                    .p(px(8.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(tint(AMBER_LED, 0.65))
                    .bg(tint(AMBER_LED, 0.10))
                    .child(div().pt(px(2.)).child(skin::led(AMBER_LED)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(11.))
                            .line_height(px(14.5))
                            .text_color(solid(skin::PAPER))
                            .child("Transcript edited — this preview is stale. Apply is disabled; regenerate to refresh it."),
                    ),
            );
        }

        list = list.child(
            div()
                .w_full()
                .font_family(mono.clone())
                .text_size(px(8.5))
                .line_height(px(11.))
                .font_weight(FontWeight::BOLD)
                .text_color(tint(skin::MUTED, 0.95))
                .child(format!("PROPOSED NODES · {}", stats.total)),
        );

        for (index, node) in nodes.iter().enumerate() {
            let accent = kind_accent(node.kind);
            list = list.child(
                v_flex()
                    .w_full()
                    .gap(px(4.))
                    .p(px(8.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(tint(accent, 0.35))
                    .bg(tint(skin::PAPER, 0.045))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex_none()
                                    .h(px(16.))
                                    .px(px(6.))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(tint(accent, 0.65))
                                    .bg(tint(accent, 0.16))
                                    .child(mono_bold(
                                        mono,
                                        node.kind.label().to_uppercase(),
                                        solid(accent),
                                        8.5,
                                    )),
                            )
                            .child(mono_bold(
                                mono,
                                format!("#{:02}", index + 1),
                                tint(skin::MUTED, 0.9),
                                8.5,
                            )),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_size(px(13.))
                            .line_height(px(17.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(solid(skin::PAPER))
                            .child(node.title.clone()),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_size(px(12.))
                            .line_height(px(16.5))
                            .text_color(solid(skin::MUTED))
                            .child(node.body.clone()),
                    ),
            );
        }

        list = list.child(
            div()
                .w_full()
                .font_family(mono.clone())
                .text_size(px(8.5))
                .line_height(px(11.))
                .font_weight(FontWeight::BOLD)
                .text_color(tint(skin::MUTED, 0.95))
                .child(format!("CONNECTIONS · {}", stats.connections)),
        );

        if connections.is_empty() {
            list = list.child(
                div()
                    .w_full()
                    .text_size(px(11.5))
                    .line_height(px(15.))
                    .text_color(solid(skin::MUTED))
                    .child("No dependencies — the proposed nodes stand alone."),
            );
        } else {
            for connection in &connections {
                list = list.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap(px(6.))
                        .p(px(7.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(tint(skin::PAPER, 0.07))
                        .bg(tint(skin::PAPER, 0.03))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(11.5))
                                .line_height(px(15.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(solid(skin::PAPER))
                                .child(connection.from.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_family(mono.clone())
                                .text_size(px(11.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(solid(skin::AQUA))
                                .child("→"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(11.5))
                                .line_height(px(15.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(solid(skin::PAPER))
                                .child(connection.to.clone()),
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
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mono = mono(cx);
        let replace = mode == ApplyMode::Replace;
        let dot_color = if replace { ALERT_LED } else { skin::LIME };
        let border = if selected && replace {
            solid(ALERT_BORDER)
        } else if selected {
            solid(skin::AQUA)
        } else {
            tint(skin::PAPER, 0.10)
        };
        let bg = if selected && replace {
            tint(ALERT_LED, 0.13)
        } else if selected {
            tint(skin::AQUA, 0.16)
        } else {
            tint(skin::PAPER, 0.035)
        };
        let hover_border = if replace {
            solid(ALERT_BORDER)
        } else {
            solid(skin::AQUA)
        };
        let hover_bg = if replace {
            tint(ALERT_LED, 0.18)
        } else {
            tint(skin::AQUA, 0.11)
        };
        let title_color = if selected && replace {
            solid(ALERT_ON_DARK)
        } else if selected {
            solid(skin::PAPER)
        } else {
            tint(skin::PAPER, 0.86)
        };

        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .w_full()
            .min_h(px(30.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.))
            .px(px(8.))
            .py(px(4.))
            .rounded(px(5.))
            .border_1()
            .border_color(border)
            .bg(bg)
            .when(enabled, |row| {
                row.cursor_pointer()
                    .hover(move |style| style.border_color(hover_border).bg(hover_bg))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        this.choose_mode(mode, cx);
                    }))
            })
            .when(!enabled, |row| row.cursor_default())
            .child(
                div()
                    .flex_none()
                    .size(px(12.))
                    .rounded_full()
                    .border_1()
                    .border_color(if selected {
                        solid(dot_color)
                    } else {
                        tint(skin::PAPER, 0.38)
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(selected, |radio| {
                        radio.child(div().size(px(6.)).rounded_full().bg(solid(dot_color)))
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .font_family(mono.clone())
                    .text_size(px(10.))
                    .line_height(px(13.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(title_color)
                    .child(title),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .font_family(mono.clone())
                    .text_size(px(9.))
                    .line_height(px(12.))
                    .text_color(solid(skin::MUTED))
                    .whitespace_normal()
                    .child(detail),
            )
    }

    fn render_preview_footer(&self, cx: &mut Context<Self>) -> Option<Div> {
        let proposed = self.proposal.as_ref()?;
        let fresh = self.is_proposal_fresh(cx);
        let interactive = self.stage == Stage::Reviewing && !self.applied;
        let existing_has_content = logic::graph_has_content(&self.existing);

        let mut footer = v_flex()
            .w_full()
            .flex_shrink_0()
            .gap(px(6.))
            .px(px(9.))
            .py(px(8.))
            .bg(tint(skin::DEEP, 0.42))
            .child(self.mode_row(
                "dictate-mode-append",
                ApplyMode::Append,
                "Append",
                logic::append_mode_detail(&self.existing, proposed),
                self.apply_mode == ApplyMode::Append,
                interactive,
                cx,
            ))
            .child(self.mode_row(
                "dictate-mode-replace",
                ApplyMode::Replace,
                "Replace",
                logic::replace_mode_detail(&self.existing, proposed),
                self.apply_mode == ApplyMode::Replace,
                interactive,
                cx,
            ));

        // Always show the full, explicit consequence of the selected mode —
        // both the safe Append default and the destructive Replace choice —
        // with wrapping text (never truncated) so the user reads exactly what
        // will be kept, added, or discarded before pressing Apply.
        let (led, warning, border_tint, bg_tint, text_color) = match self.apply_mode {
            ApplyMode::Append => (
                skin::LIME,
                logic::append_warning(&self.existing, proposed),
                skin::AQUA,
                skin::AQUA,
                solid(skin::PAPER),
            ),
            ApplyMode::Replace => {
                let (led, warning) = logic::replace_warning(&self.existing);
                let base = if existing_has_content {
                    ALERT_LED
                } else {
                    AMBER_LED
                };
                (
                    led,
                    warning,
                    if existing_has_content {
                        ALERT_BORDER
                    } else {
                        AMBER_LED
                    },
                    base,
                    if existing_has_content {
                        solid(ALERT_ON_DARK)
                    } else {
                        solid(skin::PAPER)
                    },
                )
            }
        };
        footer = footer.child(
            h_flex()
                .w_full()
                .items_start()
                .gap(px(6.))
                .p(px(7.))
                .rounded(px(5.))
                .border_1()
                .border_color(tint(border_tint, 0.7))
                .bg(tint(bg_tint, 0.10))
                .child(div().flex_none().pt(px(1.)).child(skin::led(led)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .whitespace_normal()
                        .text_size(px(10.5))
                        .line_height(px(14.))
                        .text_color(text_color)
                        .child(warning),
                ),
        );

        if let Some(error) = &self.apply_error {
            footer = footer.child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap(px(6.))
                    .child(div().pt(px(2.)).child(skin::led(ALERT_LED)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(10.5))
                            .line_height(px(14.))
                            .text_color(solid(ALERT_ON_DARK))
                            .child(error.clone()),
                    ),
            );
        }

        let (apply_label, apply_tone) = if self.applied {
            ("Applied — closing…".to_string(), Tone::Lime)
        } else if self.apply_mode == ApplyMode::Replace {
            ("Replace graph".to_string(), Tone::Danger)
        } else {
            ("Apply to graph".to_string(), Tone::Lime)
        };
        let can_apply = fresh && interactive;
        let apply = skin::button("dictate-apply", apply_label, apply_tone)
            .debug_selector(|| "dictate-apply".into())
            .px(px(14.));
        let apply = if can_apply {
            apply.on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.apply(cx);
            }))
        } else {
            apply.opacity(0.45).cursor_default()
        };

        let edit = skin::button("dictate-edit-transcript", "Edit transcript", Tone::Silver)
            .debug_selector(|| "dictate-edit-transcript".into())
            .px(px(10.));
        let edit = if self.applied {
            edit.opacity(0.45).cursor_default()
        } else {
            edit.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.focus_transcript(window, cx);
            }))
        };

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
        skin::shell()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            // The focused transcript Input uses gpui-component's own Escape
            // action binding and propagates it when it has nothing to dismiss.
            // Catch it here and route through the same guarded state machine
            // as the app-level Escape shortcut; stop propagation so a single
            // keypress can never run the guard twice.
            .on_action(cx.listener(|this, _: &InputEscape, window, cx| {
                cx.stop_propagation();
                this.handle_escape(window, cx);
            }))
            .child(self.render_header(cx))
            .child(
                // Stretch all three columns to the bounded row height. Using
                // the default item alignment (stretch) keeps each column
                // inside the deck between the header and footer; every column
                // then owns its own min-height and vertical scrolling instead
                // of centering overflowing natural heights over the chrome.
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .gap(px(10.))
                    .child(self.render_left(cx))
                    .child(self.render_middle(window, cx))
                    .child(self.render_preview(window, cx)),
            )
            .child(self.render_footer(cx))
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
