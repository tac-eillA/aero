//! Palette for the graph-only capture renderer.
//!
//! Mirrors the shared `design` tokens and the graph-surface palette in
//! `editor/theme.rs` without depending on the GPUI editor modules (the
//! library crate does not compile them). Function = iris, System = jade,
//! Note = sand everywhere.

use tiny_skia::Color;

use crate::design as d;
use crate::graph::NodeKind;

// Graph surface colours (all sourced from the shared tokens).
pub const GRAPH: u32 = d::GRAPH;
pub const NODE: u32 = d::NODE;
pub const SUNKEN: u32 = d::SUNKEN;
pub const LINE: u32 = d::LINE;
pub const LINE_SUBTLE: u32 = d::LINE_SUBTLE;
pub const TEXT: u32 = d::TEXT;
pub const SECONDARY: u32 = d::SECONDARY;
pub const TERTIARY: u32 = d::TERTIARY;

/// Resting node-card border shared with the native editor.
pub const CARD_BORDER: u32 = d::GRAPH_CARD_BORDER;

/// Colour from an opaque RGB hex plus an alpha multiplier.
pub fn rgba(hex: u32, alpha: f32) -> Color {
    Color::from_rgba8(
        ((hex >> 16) & 0xFF) as u8,
        ((hex >> 8) & 0xFF) as u8,
        (hex & 0xFF) as u8,
        (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

pub fn rgb(hex: u32) -> Color {
    rgba(hex, 1.0)
}

/// Kind palette mirrored from `editor::theme::kind_palette`.
#[derive(Clone, Copy, Debug)]
pub struct KindPalette {
    /// Kind marker / wire / port colour.
    pub accent: u32,
    /// Soft kind badge surface.
    pub soft: u32,
}

pub fn kind_palette(kind: NodeKind) -> KindPalette {
    match kind {
        NodeKind::Function => KindPalette {
            accent: d::FUNCTION,
            soft: d::FUNCTION_SOFT,
        },
        NodeKind::System => KindPalette {
            accent: d::SYSTEM,
            soft: d::SYSTEM_SOFT,
        },
        NodeKind::Note => KindPalette {
            accent: d::NOTE,
            soft: d::NOTE_SOFT,
        },
    }
}

/// Accent colour used for wires leaving a node of this kind.
pub fn wire_accent(kind: NodeKind) -> u32 {
    kind_palette(kind).accent
}
