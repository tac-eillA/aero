//! Palette for the graph-only capture renderer.
//!
//! Mirrors the shared `skin` constants and the graph-surface palettes in
//! `editor/theme.rs` without depending on the GPUI editor modules (the
//! library crate does not compile them).

use tiny_skia::Color;

use crate::graph::NodeKind;

// Shared skin constants (src/skin.rs).
pub const DEEP: u32 = 0x0006_131A;
pub const MUTED: u32 = 0x0086_A9B5;
pub const PAPER: u32 = 0x00EA_F6F4;
pub const AQUA: u32 = 0x0024_C4E4;
pub const LIME: u32 = 0x00A6_EE4F;
pub const VIOLET: u32 = 0x00B6_A4F0;

/// Mix two sRGB hex colours (`t = 0` -> `a`, `t = 1` -> `b`).
pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ar = ((a >> 16) & 0xFF) as f32;
    let ag = ((a >> 8) & 0xFF) as f32;
    let ab = (a & 0xFF) as f32;
    let br = ((b >> 16) & 0xFF) as f32;
    let bg = ((b >> 8) & 0xFF) as f32;
    let bb = (b & 0xFF) as f32;
    let r = (ar + (br - ar) * t).round() as u32;
    let g = (ag + (bg - ag) * t).round() as u32;
    let bl = (ab + (bb - ab) * t).round() as u32;
    (r << 16) | (g << 8) | bl
}

pub fn tint(hex: u32, t: f32) -> u32 {
    mix(hex, 0xFFFFFF, t)
}

pub fn shade(hex: u32, t: f32) -> u32 {
    mix(hex, 0x000000, t)
}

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

pub fn surface_top() -> u32 {
    mix(DEEP, AQUA, 0.07)
}

pub fn surface_bottom() -> u32 {
    shade(DEEP, 0.36)
}

/// Card palette derived exactly like `editor::theme::kind_palette`.
#[derive(Clone, Copy, Debug)]
pub struct KindPalette {
    pub accent: u32,
    pub accent_soft: u32,
    pub header_top: u32,
    pub header_bottom: u32,
    pub body_top: u32,
    pub body_bottom: u32,
    pub border: u32,
    pub header_ink: u32,
}

pub fn kind_palette(kind: NodeKind) -> KindPalette {
    match kind {
        NodeKind::Function => {
            let acc = AQUA;
            KindPalette {
                accent: acc,
                accent_soft: tint(acc, 0.35),
                header_top: mix(tint(acc, 0.42), acc, 0.35),
                header_bottom: mix(acc, DEEP, 0.18),
                body_top: mix(DEEP, acc, 0.22),
                body_bottom: mix(shade(DEEP, 0.42), acc, 0.07),
                border: mix(acc, DEEP, 0.25),
                header_ink: shade(DEEP, 0.35),
            }
        }
        NodeKind::System => {
            let acc = LIME;
            KindPalette {
                accent: acc,
                accent_soft: tint(acc, 0.4),
                header_top: mix(tint(acc, 0.5), acc, 0.4),
                header_bottom: mix(acc, DEEP, 0.12),
                body_top: mix(DEEP, acc, 0.18),
                body_bottom: mix(shade(DEEP, 0.45), acc, 0.05),
                border: mix(acc, DEEP, 0.3),
                header_ink: shade(DEEP, 0.4),
            }
        }
        NodeKind::Note => {
            let acc = VIOLET;
            KindPalette {
                accent: acc,
                accent_soft: tint(acc, 0.4),
                header_top: mix(tint(acc, 0.48), acc, 0.35),
                header_bottom: mix(acc, DEEP, 0.2),
                body_top: mix(DEEP, acc, 0.28),
                body_bottom: mix(shade(DEEP, 0.36), acc, 0.08),
                border: mix(acc, DEEP, 0.22),
                header_ink: shade(DEEP, 0.42),
            }
        }
    }
}

/// Accent colour used for wires leaving a node of this kind.
pub fn wire_accent(kind: NodeKind) -> u32 {
    match kind {
        NodeKind::Function => AQUA,
        NodeKind::System => LIME,
        NodeKind::Note => VIOLET,
    }
}
