//! Pure helpers for the Dictate panel: reply budgeting, formatting, preview
//! statistics, and plain-language failure explanations. Nothing here touches
//! GPUI or performs I/O.

use std::collections::HashMap;
use std::time::Duration;

use crate::agent::{Model, Source};
use crate::graph::{Graph, NodeKind};

/// One-time download size of the local speech model, shown on the setup button.
pub const MODEL_DOWNLOAD_SIZE: &str = "574 MB";
/// Human name of the bundled local speech model.
pub const MODEL_DISPLAY_NAME: &str = "Whisper large-v3-turbo";
/// The WAV format aero records and imports.
pub const CANONICAL_FORMAT_LABEL: &str = "16 kHz · mono · 16-bit PCM";
/// Hard cap on streamed model reply bytes. Matches `proposal`'s own response
/// limit; the worker stops a runaway run the moment this is exceeded.
pub const MAX_REPLY_BYTES: usize = 512 * 1024;

// ---------------------------------------------------------------------------
// Streamed reply budget
// ---------------------------------------------------------------------------

/// Bounded accumulator for streamed model text. A chunk that would push the
/// reply past [`MAX_REPLY_BYTES`] is rejected whole and latches the buffer as
/// overflowed, so memory stays bounded and no partial chunk is retained.
#[derive(Debug, Default)]
pub struct ReplyBuffer {
    text: String,
    overflowed: bool,
}

impl ReplyBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append `chunk` when it fits. Returns `false` once the cap is exceeded
    /// (including on every later call).
    pub fn push(&mut self, chunk: &str) -> bool {
        if self.overflowed {
            return false;
        }
        if self.text.len().saturating_add(chunk.len()) > MAX_REPLY_BYTES {
            self.overflowed = true;
            return false;
        }
        self.text.push_str(chunk);
        true
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }
}

// ---------------------------------------------------------------------------
// Failure presentation
// ---------------------------------------------------------------------------

/// A user-facing failure with a stable headline, helpful guidance, and the
/// raw detail (plus an optional excerpt of the model reply) for diagnosis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub title: &'static str,
    pub message: String,
    pub detail: Option<String>,
    pub excerpt: Option<String>,
}

impl Failure {
    pub fn new(title: &'static str, message: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            title,
            message: message.into(),
            detail: detail.filter(|text| !text.trim().is_empty()),
            excerpt: None,
        }
    }
}

/// Collapse whitespace and shorten a raw model reply so it can be shown in a
/// failure card without flooding the panel.
pub fn reply_excerpt(text: &str) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(shorten(&collapsed, 420))
    }
}

fn lower_has(error: &str, needles: &[&str]) -> bool {
    let lower = error.to_ascii_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

/// Known local-speech readiness/transcription problems, used to pick the
/// right guidance and to avoid offering a download that cannot succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeechIssue {
    /// `whisper-cli` itself is missing; the model download cannot fix this.
    EngineMissing,
    /// An existing model file is damaged or the wrong size and aero refuses
    /// to overwrite it; downloading again would only repeat the same failure.
    ModelCorrupt,
    /// No speech model is installed yet; the one-time download will fix it.
    ModelMissing,
    /// Anything else, such as a transient engine check failure.
    Other,
}

/// Whether the speech engine binary (`whisper-cli`) is missing or its
/// explicit override is unusable. The model download cannot fix either case.
pub fn speech_engine_missing(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("whisper-cli was not found") || lower.contains("aero_whisper_cli is set to")
}

/// Whether an existing on-disk model is damaged or the wrong size. A corrupt
/// *download* (which speech discards automatically) is not included: that can
/// simply be retried.
pub fn speech_model_corrupt(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("temporary file discarded")
        || lower.contains("download")
        || lower.contains("aero_whisper_model is set")
    {
        return false;
    }
    // Only messages about the model file itself count; a WAV path that is
    // "not a regular file" is an audio problem, not a model problem.
    let about_model = lower.contains("speech model")
        || lower.contains("model at ")
        || lower.contains("model path");
    about_model
        && (lower.contains("refusing to overwrite")
            || lower.contains("refusing to modify")
            || lower.contains("failed integrity verification")
            || lower.contains("failed sha-256 verification")
            || lower.contains("not a regular file")
            || lower.contains("corrupt")
            || lower.contains("damaged")
            || lower.contains(" bytes, expected "))
}

/// Classify a `speech::status()` / `speech::transcribe()` error message.
pub fn speech_issue(detail: &str) -> SpeechIssue {
    if speech_engine_missing(detail) {
        SpeechIssue::EngineMissing
    } else if speech_model_corrupt(detail) {
        SpeechIssue::ModelCorrupt
    } else if looks_like_missing_model(detail) {
        SpeechIssue::ModelMissing
    } else {
        SpeechIssue::Other
    }
}

/// Whether the setup button should offer the model download for this status.
pub fn speech_requires_download(detail: &str) -> bool {
    matches!(
        speech_issue(detail),
        SpeechIssue::ModelMissing | SpeechIssue::Other
    )
}

/// Whether a speech error looks like the model simply is not installed yet.
pub fn looks_like_missing_model(error: &str) -> bool {
    lower_has(
        error,
        &[
            "speech model is not installed",
            "model is not installed",
            "missing model",
            "model missing",
            "no model",
            "model file",
            "not installed",
            "not downloaded",
            "model not found",
            "install it with provision",
        ],
    )
}

/// Explain a failed microphone start (no recorder, no device, permissions).
pub fn explain_mic_error(detail: &str) -> Failure {
    if lower_has(
        detail,
        &[
            "pw-record",
            "parec",
            "arecord",
            "recorder",
            "command not found",
            "no such file",
        ],
    ) {
        Failure::new(
            "No microphone recorder found",
            "aero could not find a system audio recorder (PipeWire, PulseAudio, or ALSA). Install the recorder tools, or import a WAV below — you can also type the transcript.",
            Some(detail.to_string()),
        )
    } else if lower_has(
        detail,
        &[
            "permission",
            "denied",
            "busy",
            "unavailable",
            "no device",
            "device",
        ],
    ) {
        Failure::new(
            "Microphone unavailable",
            "Check that a microphone is connected, allowed for aero, and not in use by another app. Then try again — or import a WAV, or type the transcript below.",
            Some(detail.to_string()),
        )
    } else {
        Failure::new(
            "Couldn't start the microphone",
            "Check your audio setup and try again. You can also import a 16 kHz mono 16-bit PCM WAV, or type the transcript below.",
            Some(detail.to_string()),
        )
    }
}

/// Explain why a recording could not be finalized into a WAV.
pub fn explain_recording_error(detail: &str) -> Failure {
    if lower_has(detail, &["silent", "silence"]) {
        Failure::new(
            "The recording was silent",
            "No sound reached the microphone. Check the input level while speaking, pick another input device, and record again — or import a WAV.",
            Some(detail.to_string()),
        )
    } else if lower_has(
        detail,
        &["too short", "short", "zero audio", "empty", "no audio"],
    ) {
        Failure::new(
            "The recording was too short",
            "Hold the recording a little longer (at least half a second), then stop and try again — or import a WAV.",
            Some(detail.to_string()),
        )
    } else {
        Failure::new(
            "Couldn't finish the recording",
            "The microphone capture failed before a WAV could be saved. Check your audio setup and record again — or import a WAV.",
            Some(detail.to_string()),
        )
    }
}

/// Explain why an imported file was rejected.
pub fn explain_wav_error(detail: &str) -> Failure {
    Failure::new(
        "This WAV can't be used",
        "Import a 16 kHz, mono, 16-bit PCM WAV file (the format aero records). Re-export or convert the audio and try again, or type the transcript below.",
        Some(detail.to_string()),
    )
}

fn engine_missing_failure(detail: &str) -> Failure {
    Failure::new(
        "Local speech engine not found",
        "aero could not find whisper.cpp's `whisper-cli` tool. Install whisper.cpp (or build with the project's Nix shell), then press Recheck — or type the transcript below.",
        Some(detail.to_string()),
    )
}

fn model_corrupt_failure(detail: &str) -> Failure {
    Failure::new(
        "Speech model needs repair",
        "The speech model on this device is damaged or the wrong size, so aero won't overwrite it. Delete the file and press Recheck to download a fresh copy, or point AERO_WHISPER_MODEL at a compatible model. You can also type the transcript below.",
        Some(detail.to_string()),
    )
}

/// Shown when local transcription is requested before the model is installed.
pub fn speech_not_ready_failure(detail: &str) -> Failure {
    match speech_issue(detail) {
        SpeechIssue::EngineMissing => engine_missing_failure(detail),
        SpeechIssue::ModelCorrupt => model_corrupt_failure(detail),
        SpeechIssue::ModelMissing | SpeechIssue::Other => Failure::new(
            "Download the local speech model",
            format!(
                "Local transcription needs a one-time {MODEL_DOWNLOAD_SIZE} {MODEL_DISPLAY_NAME} download. Recordings stay on this device — once the model is installed, this audio is transcribed automatically."
            ),
            Some(detail.to_string()),
        ),
    }
}

/// Explain a failed local transcription attempt.
pub fn explain_transcribe_error(error: &str) -> Failure {
    match speech_issue(error) {
        SpeechIssue::EngineMissing => return engine_missing_failure(error),
        SpeechIssue::ModelCorrupt => return model_corrupt_failure(error),
        SpeechIssue::ModelMissing => {
            return Failure::new(
                "Download the local speech model",
                format!(
                    "The speech model isn't ready on this device. Download it once ({MODEL_DOWNLOAD_SIZE}); transcription then runs locally and your audio stays on this device."
                ),
                Some(error.to_string()),
            );
        }
        SpeechIssue::Other => {}
    }
    if lower_has(
        error,
        &[
            "wav",
            "pcm",
            "16-bit",
            "16 bit",
            "16000",
            "16 khz",
            "16khz",
            "sample rate",
            "mono",
            "channels",
            "format",
            "unsupported",
            "codec",
            "riff",
            "encoding",
        ],
    ) {
        Failure::new(
            "This WAV can't be transcribed",
            "Use a 16 kHz, mono, 16-bit PCM WAV file (the format aero records and imports). Re-export or convert the audio, then try again — or type the transcript below.",
            Some(error.to_string()),
        )
    } else if lower_has(
        error,
        &[
            "too short",
            "short",
            "silent",
            "silence",
            "no speech",
            "empty",
            "no audio",
        ],
    ) {
        Failure::new(
            "No speech was found",
            "The audio was too short or silent. Check the microphone input level, record again, or import another WAV — you can also type the transcript below.",
            Some(error.to_string()),
        )
    } else if lower_has(error, &["timed out", "timeout"]) {
        Failure::new(
            "Local transcription timed out",
            "The recording may be too long for the available CPU, or another app is using the machine heavily. Try a shorter clip or close other apps, then retry — or type the transcript below.",
            Some(error.to_string()),
        )
    } else {
        Failure::new(
            "Local transcription failed",
            "The audio stayed on this device. Check that the speech model is installed and try again, or edit the transcript by hand below.",
            Some(error.to_string()),
        )
    }
}

// ---------------------------------------------------------------------------
// Transcript + model labels
// ---------------------------------------------------------------------------

/// `(characters, words)` in the current transcript.
pub fn transcript_stats(text: &str) -> (usize, usize) {
    (text.chars().count(), text.split_whitespace().count())
}

/// Whether the transcript still matches the exact text a preview was built for.
pub fn is_fresh(transcript: &str, proposed_for: &str) -> bool {
    !proposed_for.is_empty() && transcript.trim() == proposed_for
}

/// Display label for the target model, with the same fallbacks the picker uses.
pub fn model_label(model: &Model) -> String {
    let label = model.label.trim();
    if !label.is_empty() {
        return label.to_string();
    }
    let id = model.id.trim();
    if !id.is_empty() {
        return id.to_string();
    }
    match model.source {
        Source::Local => "Local endpoint default",
        Source::Pi => "Pi default",
        Source::OpenCode => "OpenCode default",
        Source::OpenAI => "ChatGPT default",
    }
    .to_string()
}

/// Short label helper for buttons and footer copy.
pub fn short_label(text: &str, max_chars: usize) -> String {
    shorten(text, max_chars)
}

/// Shorten to at most `max_chars` characters, adding an ellipsis when cut.
pub fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Clock formatting
// ---------------------------------------------------------------------------

/// `mm:ss`, clamped to zero.
pub fn fmt_clock(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds.floor() as u64
    } else {
        0
    };
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// `mm:ss` for a measured `Duration`.
pub fn fmt_elapsed(elapsed: Duration) -> String {
    fmt_clock(elapsed.as_secs_f64())
}

// ---------------------------------------------------------------------------
// Imported WAV metadata (validation is done by `speech::wav_duration`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct WavInfo {
    pub duration_secs: f64,
}

impl WavInfo {
    /// `00:07 · 16 kHz · mono · 16-bit PCM`
    pub fn summary(&self) -> String {
        format!(
            "{} · {CANONICAL_FORMAT_LABEL}",
            fmt_clock(self.duration_secs)
        )
    }
}

// ---------------------------------------------------------------------------
// Graph summaries and preview data
// ---------------------------------------------------------------------------

/// How a preview is applied to the existing graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ApplyMode {
    /// Safe default: keep the current graph and add the proposal beside it.
    #[default]
    Append,
    /// Explicit, clearly warned replacement of the whole graph.
    Replace,
}

pub fn node_count_label(n: usize) -> String {
    format!("{n} node{}", if n == 1 { "" } else { "s" })
}

pub fn connection_count_label(n: usize) -> String {
    format!("{n} connection{}", if n == 1 { "" } else { "s" })
}

pub fn image_count_label(n: usize) -> String {
    format!("{n} image{}", if n == 1 { "" } else { "s" })
}

/// Everything that makes up the current graph, e.g.
/// `3 nodes · 2 connections · 1 image · freehand ink · build instruction`.
pub fn graph_contents_summary(graph: &Graph) -> String {
    let mut parts = vec![
        node_count_label(graph.node_count()),
        connection_count_label(graph.edge_count()),
    ];
    if graph.image_count() > 0 {
        parts.push(image_count_label(graph.image_count()));
    }
    if !graph.strokes().is_empty() {
        parts.push("freehand ink".to_string());
    }
    if graph.build_instruction().is_some() {
        parts.push("build instruction".to_string());
    }
    parts.join(" · ")
}

/// Whether Replace would discard anything at all.
pub fn graph_has_content(graph: &Graph) -> bool {
    graph.node_count() > 0
        || graph.edge_count() > 0
        || graph.image_count() > 0
        || !graph.strokes().is_empty()
        || graph.build_instruction().is_some()
}

pub fn append_mode_detail(existing: &Graph, proposed: &Graph) -> String {
    let total = node_count_label(existing.node_count() + proposed.node_count());
    if graph_has_content(existing) {
        format!("keeps current graph · {total} after")
    } else {
        format!("adds to an empty graph · {total}")
    }
}

pub fn replace_mode_detail(existing: &Graph, proposed: &Graph) -> String {
    if graph_has_content(existing) {
        format!(
            "discards current graph · {} only",
            node_count_label(proposed.node_count())
        )
    } else {
        "current graph is empty · nothing lost".to_string()
    }
}

/// Warning shown when Replace is selected: `(led_color, text)`.
pub fn replace_warning(existing: &Graph) -> (u32, String) {
    if graph_has_content(existing) {
        (
            ALERT_LED,
            format!(
                "Replace discards the current graph ({}) and keeps only the preview's nodes and connections. It is applied as one undoable edit. Nothing changes until you press Replace graph.",
                graph_contents_summary(existing)
            ),
        )
    } else {
        (
            AMBER_LED,
            "The current graph is empty, so Replace has nothing to discard. It is applied as one undoable edit. Nothing changes until you press Replace graph.".to_string(),
        )
    }
}

/// Full confirmation shown when Append is selected. Append is the safe
/// default, but it still explains exactly what is kept, what is added, and
/// that nothing changes until Apply is pressed.
pub fn append_warning(existing: &Graph, proposed: &Graph) -> String {
    let stats = proposal_stats(proposed);
    if graph_has_content(existing) {
        format!(
            "Append keeps the current graph ({}) and adds {} and {} ({} total). It is applied as one undoable edit. Nothing changes until you press Apply to graph.",
            graph_contents_summary(existing),
            node_count_label(stats.total),
            connection_count_label(stats.connections),
            node_count_label(existing.node_count() + stats.total)
        )
    } else {
        format!(
            "Append adds {} and {} to the empty graph. It is applied as one undoable edit. Nothing changes until you press Apply to graph.",
            node_count_label(stats.total),
            connection_count_label(stats.connections)
        )
    }
}

/// Accent colors shared with the preview cards.
pub(super) const ALERT_LED: u32 = 0xFF6A5A;
pub(super) const AMBER_LED: u32 = 0xF2B24B;
pub(super) const ALERT_BORDER: u32 = 0xD1483D;
pub(super) const ALERT_ON_DARK: u32 = 0xFFB4AA;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProposalStats {
    pub total: usize,
    pub functions: usize,
    pub systems: usize,
    pub notes: usize,
    pub connections: usize,
}

pub fn proposal_stats(graph: &Graph) -> ProposalStats {
    let mut stats = ProposalStats {
        total: graph.node_count(),
        functions: 0,
        systems: 0,
        notes: 0,
        connections: graph.edge_count(),
    };
    for node in graph.nodes() {
        match node.kind {
            NodeKind::Function => stats.functions += 1,
            NodeKind::System => stats.systems += 1,
            NodeKind::Note => stats.notes += 1,
        }
    }
    stats
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePreview {
    pub kind: NodeKind,
    pub title: String,
    pub body: String,
}

fn node_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        "Untitled node".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn node_previews(graph: &Graph) -> Vec<NodePreview> {
    graph
        .nodes()
        .iter()
        .map(|node| NodePreview {
            kind: node.kind,
            title: node_title(&node.title),
            body: node.body.trim().to_string(),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionPreview {
    pub from: String,
    pub to: String,
}

pub fn connection_previews(graph: &Graph) -> Vec<ConnectionPreview> {
    let titles: HashMap<_, _> = graph
        .nodes()
        .iter()
        .map(|node| (node.id, node_title(&node.title)))
        .collect();
    graph
        .edges()
        .iter()
        .map(|edge| ConnectionPreview {
            from: titles
                .get(&edge.from)
                .cloned()
                .unwrap_or_else(|| "Unknown node".to_string()),
            to: titles
                .get(&edge.to)
                .cloned()
                .unwrap_or_else(|| "Unknown node".to_string()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Graph;

    #[test]
    fn reply_buffer_caps_at_512_kib_and_never_retains_overflow() {
        assert_eq!(MAX_REPLY_BYTES, 512 * 1024);
        let mut buffer = ReplyBuffer::new();
        let chunk = "a".repeat(64 * 1024);
        for _ in 0..8 {
            assert!(buffer.push(&chunk));
        }
        assert_eq!(buffer.len(), MAX_REPLY_BYTES);
        // An empty chunk still fits while the buffer is exactly at the cap.
        assert!(buffer.push(""));

        // One more byte is rejected whole; the retained reply is untouched.
        assert!(!buffer.push("b"));
        assert_eq!(buffer.len(), MAX_REPLY_BYTES);
        assert!(buffer.text().bytes().all(|byte| byte == b'a'));
        // Later calls (even empty ones) stay rejected and never grow the buffer.
        assert!(!buffer.push("c"));
        assert!(!buffer.push(""));
        assert_eq!(buffer.len(), MAX_REPLY_BYTES);
    }

    #[test]
    fn reply_buffer_rejects_a_single_oversized_chunk_without_partial_append() {
        let mut buffer = ReplyBuffer::new();
        assert!(buffer.push("hello "));
        let huge = "x".repeat(MAX_REPLY_BYTES);
        assert!(!buffer.push(&huge));
        assert_eq!(buffer.text(), "hello ");
        assert_eq!(buffer.len(), 6);
    }

    #[test]
    fn formatting_and_model_labels() {
        assert_eq!(fmt_clock(0.0), "00:00");
        assert_eq!(fmt_clock(-3.0), "00:00");
        assert_eq!(fmt_clock(f64::NAN), "00:00");
        assert_eq!(fmt_clock(180.0), "03:00");
        assert_eq!(fmt_clock(65.9), "01:05");
        assert_eq!(fmt_elapsed(Duration::from_millis(7_400)), "00:07");
        assert_eq!(transcript_stats("  one two\nthree  "), (17, 3));
        assert_eq!(shorten("hello", 5), "hello");
        assert_eq!(shorten("hello world", 8), "hello w…");

        let wav = WavInfo { duration_secs: 7.5 };
        assert_eq!(wav.summary(), "00:07 · 16 kHz · mono · 16-bit PCM");

        let model = Model {
            source: Source::Pi,
            id: "loom/qwen".into(),
            label: "  ".into(),
        };
        assert_eq!(model_label(&model), "loom/qwen");
        let default = Model {
            source: Source::OpenAI,
            id: String::new(),
            label: String::new(),
        };
        assert_eq!(model_label(&default), "ChatGPT default");
    }

    #[test]
    fn freshness_compares_trimmed_transcript_to_generated_text() {
        assert!(is_fresh("  add a login form  ", "add a login form"));
        assert!(!is_fresh("add a login form and tests", "add a login form"));
        assert!(!is_fresh("", ""));
        assert!(!is_fresh("anything", ""));
    }

    #[test]
    fn graph_summaries_and_previews() {
        let mut graph = Graph::new();
        assert!(!graph_has_content(&graph));
        assert_eq!(graph_contents_summary(&graph), "0 nodes · 0 connections");
        let a = graph
            .add_node(NodeKind::Function, "Parse input", "Read rows.", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Note, "Verify", "Run tests.", 10.0, 0.0)
            .unwrap();
        let sys = graph
            .add_node(NodeKind::System, "Keep local", "No network.", 20.0, 0.0)
            .unwrap();
        graph.connect(a, b).unwrap();
        graph.connect(sys, a).unwrap();
        graph
            .set_build_instruction(Some("Build it".into()))
            .unwrap();

        assert!(graph_has_content(&graph));
        assert_eq!(
            graph_contents_summary(&graph),
            "3 nodes · 2 connections · build instruction"
        );

        let mut proposed = Graph::new();
        proposed
            .add_node(NodeKind::Function, " Login ", "Form body.", 0.0, 0.0)
            .unwrap();
        proposed
            .add_node(NodeKind::Note, "", "Note body.", 0.0, 10.0)
            .unwrap();
        let stats = proposal_stats(&proposed);
        assert_eq!(
            stats,
            ProposalStats {
                total: 2,
                functions: 1,
                systems: 0,
                notes: 1,
                connections: 0
            }
        );
        let previews = node_previews(&proposed);
        assert_eq!(previews[0].title, "Login");
        assert_eq!(previews[0].kind, NodeKind::Function);
        assert_eq!(previews[0].body, "Form body.");
        assert_eq!(previews[1].title, "Untitled node");

        let connections = connection_previews(&graph);
        assert_eq!(
            connections,
            vec![
                ConnectionPreview {
                    from: "Parse input".into(),
                    to: "Verify".into()
                },
                ConnectionPreview {
                    from: "Keep local".into(),
                    to: "Parse input".into()
                }
            ]
        );
        assert_eq!(
            append_mode_detail(&graph, &proposed),
            "keeps current graph · 5 nodes after"
        );
        assert!(replace_mode_detail(&graph, &proposed).starts_with("discards current graph"));
        let (led, warning) = replace_warning(&graph);
        assert_eq!(led, ALERT_LED);
        assert!(warning.contains("3 nodes"));
        assert!(warning.contains("build instruction"));
        assert!(warning.contains("Nothing changes until you press Replace graph"));
        let append = append_warning(&graph, &proposed);
        assert!(append.contains("keeps the current graph (3 nodes"));
        assert!(append.contains("adds 2 nodes and 0 connections (5 nodes total)"));
        assert!(append.contains("Nothing changes until you press Apply to graph"));

        let empty = Graph::new();
        assert_eq!(
            append_mode_detail(&empty, &proposed),
            "adds to an empty graph · 2 nodes"
        );
        assert_eq!(
            replace_mode_detail(&empty, &proposed),
            "current graph is empty · nothing lost"
        );
        assert_eq!(replace_warning(&empty).0, AMBER_LED);
        let append_empty = append_warning(&empty, &proposed);
        assert!(append_empty.contains("adds 2 nodes and 0 connections to the empty graph"));
        assert!(append_empty.contains("Nothing changes until you press Apply to graph"));
    }

    #[test]
    fn failures_are_specific_and_helpful() {
        assert!(looks_like_missing_model(
            "speech model is not installed at /tmp/model"
        ));
        assert!(!looks_like_missing_model("invalid wav header"));

        let mic = explain_mic_error("failed to start `pw-record`: No such file or directory");
        assert!(mic.title.contains("No microphone recorder"));
        assert!(mic.message.contains("import a WAV"));

        let silent = explain_recording_error("capture is silent");
        assert!(silent.title.contains("silent"));
        let short = explain_recording_error("recording too short");
        assert!(short.title.contains("too short"));

        let format = explain_transcribe_error("WAV must be 16 kHz mono 16-bit PCM");
        assert!(format.title.contains("can't be transcribed"));
        let missing = explain_transcribe_error("model file not found; run provision");
        assert!(missing.title.contains("speech model"));
        assert!(missing.message.contains(MODEL_DOWNLOAD_SIZE));
        let other = explain_transcribe_error("backend crashed");
        assert!(other.title.contains("transcription failed"));
        let timeout = explain_transcribe_error("speech recognition timed out after 600 seconds");
        assert!(timeout.title.contains("timed out"));

        let not_ready = speech_not_ready_failure("not installed");
        assert!(not_ready.message.contains(MODEL_DOWNLOAD_SIZE));
        assert!(not_ready.message.contains("stay on this device"));

        let excerpt = reply_excerpt("  first line\n\nsecond   line  ");
        assert_eq!(excerpt.as_deref(), Some("first line second line"));
        assert!(reply_excerpt("   ").is_none());
    }

    #[test]
    fn speech_issues_distinguish_engine_missing_corrupt_model_and_missing_model() {
        // Real messages from the speech module.
        let cli_only = "Speech-to-text is not ready: whisper-cli was not found. Place whisper-cli next to the aero executable";
        assert_eq!(speech_issue(cli_only), SpeechIssue::EngineMissing);
        assert!(!speech_requires_download(cli_only));
        let engine = speech_not_ready_failure(cli_only);
        assert!(engine.title.contains("engine not found"));
        assert!(engine.message.contains("Recheck"));

        // An invalid AERO_WHISPER_CLI override is an engine problem too: a
        // model download cannot fix it, so never offer one.
        let bad_override = "Speech-to-text is not ready: AERO_WHISPER_CLI is set to /missing/whisper-cli but that is not an executable file";
        assert_eq!(speech_issue(bad_override), SpeechIssue::EngineMissing);
        assert!(!speech_requires_download(bad_override));
        let bad_override_engine = speech_not_ready_failure(bad_override);
        assert!(bad_override_engine.title.contains("engine not found"));
        assert!(bad_override_engine.message.contains("Recheck"));

        let missing = "Speech-to-text is not ready: speech model is not installed at /data/models/ggml-large-v3-turbo-q5_0.bin (Whisper large-v3-turbo Q5_0, 574041195 bytes) or next to the application executable. Install it with provision()";
        assert_eq!(speech_issue(missing), SpeechIssue::ModelMissing);
        assert!(speech_requires_download(missing));
        let missing_failure = speech_not_ready_failure(missing);
        assert!(missing_failure.title.contains("Download"));
        assert!(missing_failure.message.contains(MODEL_DOWNLOAD_SIZE));

        // Wrong-sized existing model: aero refuses to overwrite it, so a
        // download retry cannot succeed and must not be offered.
        let wrong_size = "Speech-to-text is not ready: speech model at /home/u/.local/share/aero/models/ggml-large-v3-turbo-q5_0.bin has 100 bytes, expected 574041195 bytes for Whisper large-v3-turbo Q5_0; refusing to overwrite it. Remove the file manually or set AERO_WHISPER_MODEL";
        assert_eq!(speech_issue(wrong_size), SpeechIssue::ModelCorrupt);
        assert!(!speech_requires_download(wrong_size));
        let repair = speech_not_ready_failure(wrong_size);
        assert!(repair.title.contains("repair"));
        assert!(repair.message.contains("won't overwrite"));
        assert!(repair.message.contains("Remove") || repair.message.contains("Delete"));

        // Same-size corrupt model passes status but fails integrity in transcribe.
        let bad_hash = "speech model at /home/u/.local/share/aero/models/ggml-large-v3-turbo-q5_0.bin is corrupt or failed integrity verification (/home/u/.local/share/aero/models/ggml-large-v3-turbo-q5_0.bin failed SHA-256 verification (expected 3942..., got 0000...)); refusing to overwrite it. Remove the corrupt file manually and reinstall the model with provision(), or set AERO_WHISPER_MODEL to a valid local model";
        assert_eq!(speech_issue(bad_hash), SpeechIssue::ModelCorrupt);
        assert!(!looks_like_missing_model(bad_hash));
        let bad_hash_failure = explain_transcribe_error(bad_hash);
        assert!(bad_hash_failure.title.contains("repair"));
        assert!(!bad_hash_failure.message.contains(MODEL_DOWNLOAD_SIZE));

        // A WAV that is not a regular file is not a corrupt speech model.
        let wav_not_file = "speech audio /tmp/notes.wav is not a regular file";
        assert!(!speech_model_corrupt(wav_not_file));
        assert_ne!(speech_issue(wav_not_file), SpeechIssue::ModelCorrupt);

        let not_regular = "speech model path /x already exists and is not a regular file; refusing to overwrite it";
        assert_eq!(speech_issue(not_regular), SpeechIssue::ModelCorrupt);
        let failed_integrity = "existing speech model at /x failed integrity verification (corrupt); refusing to overwrite it";
        assert_eq!(speech_issue(failed_integrity), SpeechIssue::ModelCorrupt);

        // A corrupt *download* is discarded by speech and can simply be retried.
        let corrupt_download = "downloaded speech model failed SHA-256 verification (expected aa, got bb); temporary file discarded";
        assert!(!speech_model_corrupt(corrupt_download));
        assert_eq!(speech_issue(corrupt_download), SpeechIssue::Other);

        // Missing CLI and missing model together: engine guidance comes first
        // until the CLI exists; the model download then becomes available.
        let both = "Speech-to-text is not ready: whisper-cli was not found. Place whisper-cli | speech model is not installed at /x (Whisper large-v3-turbo Q5_0, 574041195 bytes)";
        assert_eq!(speech_issue(both), SpeechIssue::EngineMissing);
        assert!(!speech_requires_download(both));
    }
}
