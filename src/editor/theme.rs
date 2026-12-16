//! Editor-local palette derived from the shared [`crate::skin`] constants.
//!
//! The skin module owns the chrome (toolbar, panels, buttons). The graph
//! surface needs a few extra tints for glossy node headers and wire colors;
//! they are all derived from the shared palette so the editor stays coherent
//! with the rest of the application.

use gpui::{Background, Hsla, linear_color_stop, linear_gradient, rgb};

use crate::editor::geometry::VisualKind;
use crate::skin;

/// Signal colour for invalid wires / destructive feedback.
pub const DANGER: u32 = 0xFF5D6C;
/// Positive confirmation colour (used for "saved"/"connected" indicators).
pub const OK: u32 = 0x7DFFB2;

/// Translucent version of a hex colour.
pub fn alpha(hex: u32, a: f32) -> Hsla {
    Hsla::from(rgb(hex)).opacity(a)
}

/// Secondary ink on silver chrome (dark enough for small labels).
pub fn ink_soft() -> u32 {
    mix(skin::INK, skin::PAPER, 0.26)
}

/// Tertiary ink on silver chrome (counters, hints).
pub fn ink_muted() -> u32 {
    mix(skin::INK, skin::PAPER, 0.40)
}

/// Linear mix of two sRGB hex colours (`t = 0` → `a`, `t = 1` → `b`).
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

/// Mix a hex colour with white.
pub fn tint(hex: u32, t: f32) -> u32 {
    mix(hex, 0xFFFFFF, t)
}

/// Mix a hex colour with black.
pub fn shade(hex: u32, t: f32) -> u32 {
    mix(hex, 0x000000, t)
}

/// Vertical glossy gradient (top → bottom).
pub fn vgrad(top: impl Into<Hsla>, bottom: impl Into<Hsla>) -> Background {
    linear_gradient(
        180.0,
        linear_color_stop(top.into(), 0.0),
        linear_color_stop(bottom.into(), 1.0),
    )
}

#[derive(Clone, Copy, Debug)]
pub struct KindPalette {
    /// Wire / LED / port ring colour.
    pub accent: u32,
    pub accent_soft: u32,
    /// Glossy header band.
    pub header_top: u32,
    pub header_bottom: u32,
    /// Card body surface.
    pub body_top: u32,
    pub body_bottom: u32,
    /// Resting card border.
    pub border: u32,
    /// Hovered card border.
    pub border_hover: u32,
    /// Ink used on the bright header band.
    pub header_ink: Hsla,
}

pub fn kind_palette(kind: VisualKind) -> KindPalette {
    match kind {
        VisualKind::Function => {
            let acc = skin::AQUA;
            KindPalette {
                accent: acc,
                accent_soft: tint(acc, 0.35),
                header_top: mix(tint(acc, 0.42), acc, 0.35),
                header_bottom: mix(acc, skin::DEEP, 0.18),
                body_top: mix(skin::DEEP, acc, 0.22),
                body_bottom: mix(shade(skin::DEEP, 0.42), acc, 0.07),
                border: mix(acc, skin::DEEP, 0.25),
                border_hover: tint(acc, 0.28),
                header_ink: rgb(shade(skin::DEEP, 0.35)).into(),
            }
        }
        VisualKind::System => {
            let acc = skin::LIME;
            KindPalette {
                accent: acc,
                accent_soft: tint(acc, 0.4),
                header_top: mix(tint(acc, 0.5), acc, 0.4),
                header_bottom: mix(acc, skin::DEEP, 0.12),
                body_top: mix(skin::DEEP, acc, 0.18),
                body_bottom: mix(shade(skin::DEEP, 0.45), acc, 0.05),
                border: mix(acc, skin::DEEP, 0.3),
                border_hover: tint(acc, 0.3),
                header_ink: rgb(shade(skin::DEEP, 0.4)).into(),
            }
        }
        VisualKind::Note => {
            let acc = skin::VIOLET;
            KindPalette {
                accent: acc,
                accent_soft: tint(acc, 0.4),
                header_top: mix(tint(acc, 0.48), acc, 0.35),
                header_bottom: mix(acc, skin::DEEP, 0.2),
                body_top: mix(skin::DEEP, acc, 0.28),
                body_bottom: mix(shade(skin::DEEP, 0.36), acc, 0.08),
                border: mix(acc, skin::DEEP, 0.22),
                border_hover: tint(acc, 0.3),
                header_ink: rgb(shade(skin::DEEP, 0.42)).into(),
            }
        }
    }
}

/// Background at the top of the graph surface (slightly lighter petrol).
pub fn surface_top() -> u32 {
    mix(skin::DEEP, skin::AQUA, 0.07)
}

/// Background at the bottom of the graph surface (deeper petrol).
pub fn surface_bottom() -> u32 {
    shade(skin::DEEP, 0.36)
}

/// Title-bar style dark LCD readout colour.
pub fn lcd_bg() -> u32 {
    shade(skin::LCD, 0.35)
}

/// Text colour for readouts printed on the dark LCD.
pub fn lcd_text() -> u32 {
    tint(skin::AQUA, 0.35)
}
