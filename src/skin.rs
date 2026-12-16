//! aero's shared visual language: a late-1990s optimistic-electronics shell
//! molded from translucent ocean-blue polycarbonate with cyan light piping,
//! clear gel keycaps, frosted backlit plates and deep petrol glass displays.
//!
//! Everything here is built from native GPUI 0.2.2 primitives (`div`, linear
//! gradients, borders, box shadows, text, `img` and native `canvas` paths).
//! GPUI paints one two-stop linear gradient per element and has no inset
//! shadows, so the clear-plastic look is built the way physical casings are:
//!
//! * a tinted translucent base with a soft directional gleam, fogged top
//!   sheen, a deeper mid band and a luminous bottom light pipe;
//! * inset hardware glimpsed through the casing, hand-painted on a native
//!   canvas (routed traces, solder pads, a small controller, a ribbed
//!   connector edge, a speaker vent and corner cap screws) — composed for the
//!   empty stretch of the wide header so text areas stay quiet;
//! * crisp refractive rims on a second canvas pass: bright top / left edge
//!   rails, a corner glint, a shaded lower lip and a glowing bottom edge,
//!   under a fine molded seam and pale inner rim;
//! * non-interactive, absolutely positioned overlay children that paint gel
//!   domes, inner glow, refractive edges and display lenses *underneath*
//!   whatever the caller adds with `.child(...)`. They take no layout space
//!   and never swallow clicks (plain divs create no hitbox);
//! * real interaction state on [`button`] through GPUI's `.hover(...)` and
//!   `.active(...)` style refinements, including a 1px pressed label shift.
//!
//! Layout contract: [`shell`], [`panel`] and [`well`] set no width, height,
//! padding or margin — the caller owns layout. They do set a default text
//! colour ([`INK`] on chrome, [`PAPER`] in wells), so plain `.child("text")`
//! calls stay readable.

// Explicit path: resolves to `src/skin/hardware.rs` both when this file is the
// crate's `mod skin;` and when a standalone probe includes it via `#[path]`.
#[path = "skin/hardware.rs"]
mod hardware;

use std::sync::{Arc, OnceLock};

use gpui::{
    Background, BoxShadow, Div, ElementId, FontWeight, Hsla, Image, ImageFormat,
    InteractiveElement, IntoElement, ObjectFit, ParentElement, Rgba, SharedString, Stateful,
    StatefulInteractiveElement, Styled, StyledImage, div, img, linear_color_stop, linear_gradient,
    point, px, rgb,
};

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// Dark petrol-blue ink: primary text on polycarbonate and frosted plates.
pub const INK: u32 = 0x0E222C;
/// Muted cyan-grey: secondary text on LCD wells (about 6:1 on [`LCD`]).
pub const MUTED: u32 = 0x86A9B5;
/// Soft near-white mint paper: primary text on LCD wells.
pub const PAPER: u32 = 0xEAF6F4;
/// Glossy aqua: the primary accent and transport colour.
pub const AQUA: u32 = 0x24C4E4;
/// Lime: status LEDs and live indicators.
pub const LIME: u32 = 0xA6EE4F;
/// Restrained lilac: secondary accent and latched / selected controls.
pub const VIOLET: u32 = 0xB6A4F0;
/// Dark petrol LCD / graph-pane surface.
pub const LCD: u32 = 0x0C1F28;
/// Deepest petrol: wells, recesses and vignettes.
pub const DEEP: u32 = 0x06131A;
/// Mid frosted ocean blue: neutral secondary casing tint (replaces the old
/// silver titanium). Used for quiet plates, neutral dots and node defaults.
pub const STEEL: u32 = 0x7DB9DC;
/// Bevel edge line: outlines and seams on blue polycarbonate.
pub const EDGE: u32 = 0x1E5F8A;

// Internal casing tints (kept private so the public palette stays the ten
// exported constants above).
//
// Shell: translucent ocean-blue polycarbonate. The top is lit sky-through-
// water blue, the low stop is deeper, and the light pipe layer lifts the
// bottom back toward luminous aqua so footer text stays legible.
const SHELL_TOP: u32 = 0x66BAE8;
const SHELL_LOW: u32 = 0x4C9FD6;
const SHELL_EDGE: u32 = 0x0B3D66;

// Frosted backlit plates: pale aqua glass, never plain white.
const PANEL_TOP: u32 = 0xCCEEFB;
const PANEL_LOW: u32 = 0xA4D3EE;
const PANEL_EDGE: u32 = 0x1A5E8C;

const LCD_LOW: u32 = 0x0F2A39;

/// Geometric sans for the lowercase wordmark (GPUI's platform UI font,
/// the same family gpui-component uses for its theme text).
const BRAND_FONT: &str = ".SystemUIFont";

// ---------------------------------------------------------------------------
// Tone
// ---------------------------------------------------------------------------

/// Visual intent for a [`button`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    /// Clear frosted-gel button; dark ink label. General secondary action.
    Silver,
    /// Luminous cyan gel button with a strong aqua halo; deep petrol label.
    /// Primary action / play / run.
    Aqua,
    /// Fresh lime gel button; dark forest label. Affirmative "go live" style action.
    Lime,
    /// Deep petrol gel button; paper label. Secondary dark transport control.
    Dark,
    /// Latched / selected state: deep indigo-violet gel with a lilac halo and
    /// inner violet light; pure white label.
    Active,
    /// Glossy red gel button; warm paper label. Destructive / stop / disconnect.
    Danger,
}

#[derive(Clone, Copy)]
struct ToneSpec {
    top: u32,
    low: u32,
    hover_top: u32,
    hover_low: u32,
    press_top: u32,
    press_low: u32,
    border: u32,
    hover_border: u32,
    press_border: u32,
    text: u32,
    gloss_top: f32,
    gloss_low: f32,
    /// Coloured bounce light rising from the bottom rim.
    bounce: Hsla,
    /// Light pooled inside the lower half of the clear gel.
    inner_glow: Hsla,
    /// Slim right-edge refraction line.
    edge_light: Hsla,
    /// Pale left inner-edge highlight.
    rim_tint: Hsla,
    glow: Option<Hsla>,
    ambient: f32,
}

fn tone_spec(tone: Tone) -> ToneSpec {
    match tone {
        Tone::Silver => ToneSpec {
            top: 0xE9F7FE,
            low: 0x8FC4E4,
            hover_top: 0xFAFDFF,
            hover_low: 0xA9D7F0,
            press_top: 0x74ADD2,
            press_low: 0xBCE0F3,
            border: 0x1F5F8A,
            hover_border: 0x185179,
            press_border: 0x12446A,
            text: INK,
            gloss_top: 0.90,
            gloss_low: 0.10,
            bounce: alpha(0xD6F4FF, 0.42),
            inner_glow: alpha(0xE4F7FF, 0.30),
            edge_light: alpha(0xF2FCFF, 0.55),
            rim_tint: alpha(0xFFFFFF, 0.42),
            glow: None,
            ambient: 0.30,
        },
        Tone::Aqua => ToneSpec {
            top: 0x8CF1FF,
            low: 0x0E9FD3,
            hover_top: 0xAEF8FF,
            hover_low: 0x17B5E6,
            press_top: 0x0A88B8,
            press_low: 0x48C9E8,
            border: 0x04516F,
            hover_border: 0x05607F,
            press_border: 0x03435E,
            text: 0x03202C,
            gloss_top: 0.56,
            gloss_low: 0.05,
            bounce: alpha(0xB8F5FF, 0.40),
            inner_glow: alpha(0x7DEBFF, 0.34),
            edge_light: alpha(0xCFFAFF, 0.70),
            rim_tint: alpha(0xD8FBFF, 0.40),
            glow: Some(alpha(0x2FD2FF, 0.52)),
            ambient: 0.34,
        },
        Tone::Lime => ToneSpec {
            top: 0xE2FFA6,
            low: 0x7ED132,
            hover_top: 0xF0FFC4,
            hover_low: 0x92E147,
            press_top: 0x6CBB26,
            press_low: 0xB2EE66,
            border: 0x346C18,
            hover_border: 0x3F7C1F,
            press_border: 0x295A11,
            text: 0x0E270D,
            gloss_top: 0.58,
            gloss_low: 0.05,
            bounce: alpha(0xF0FFD2, 0.34),
            inner_glow: alpha(0xC6FF7A, 0.30),
            edge_light: alpha(0xEAFFD0, 0.58),
            rim_tint: alpha(0xE9FFD0, 0.36),
            glow: Some(alpha(LIME, 0.30)),
            ambient: 0.32,
        },
        Tone::Dark => ToneSpec {
            top: 0x345C72,
            low: 0x0A1E2B,
            hover_top: 0x40697F,
            hover_low: 0x102736,
            press_top: 0x071824,
            press_low: 0x2A4E62,
            border: 0x021018,
            hover_border: 0x061A26,
            press_border: 0x010A11,
            text: PAPER,
            gloss_top: 0.20,
            gloss_low: 0.02,
            bounce: alpha(0x9FE2F5, 0.24),
            inner_glow: alpha(0x3FA8D8, 0.16),
            edge_light: alpha(0x8FD8EE, 0.34),
            rim_tint: alpha(0xA9E4F5, 0.20),
            glow: None,
            ambient: 0.42,
        },
        Tone::Active => ToneSpec {
            top: 0x5C50B6,
            low: 0x2B2466,
            hover_top: 0x675BC4,
            hover_low: 0x362D7A,
            press_top: 0x221C55,
            press_low: 0x5044A0,
            border: 0x19143E,
            hover_border: 0x211B50,
            press_border: 0x110D2E,
            text: 0xFFFFFF,
            gloss_top: 0.16,
            gloss_low: 0.02,
            bounce: alpha(0xD6C8FF, 0.26),
            inner_glow: alpha(0xB9A8FF, 0.26),
            edge_light: alpha(0xE4DCFF, 0.42),
            rim_tint: alpha(0xD9CFFF, 0.26),
            glow: Some(alpha(0x9F8CFF, 0.58)),
            ambient: 0.42,
        },
        Tone::Danger => ToneSpec {
            top: 0xC23931,
            low: 0x8C1A24,
            hover_top: 0xC83D35,
            hover_low: 0x971E27,
            press_top: 0x78141D,
            press_low: 0xB33A32,
            border: 0x551015,
            hover_border: 0x62151A,
            press_border: 0x410B0F,
            text: 0xFFF8F4,
            gloss_top: 0.18,
            gloss_low: 0.02,
            bounce: alpha(0xFFD9CF, 0.22),
            inner_glow: alpha(0xFF9C8C, 0.22),
            edge_light: alpha(0xFFD2C6, 0.36),
            rim_tint: alpha(0xFFD0C4, 0.22),
            glow: Some(alpha(0xFF6A5A, 0.34)),
            ambient: 0.40,
        },
    }
}

impl ToneSpec {
    /// Raised resting state. GPUI paints shadows in vec order (later = on
    /// top), so the coloured halo and soft ambient drop go first, then the
    /// pale 1px lower lip, then the dark 1px contact edge on top of it.
    fn resting_shadows(&self) -> Vec<BoxShadow> {
        let mut shadows = Vec::with_capacity(5);
        if let Some(glow) = self.glow {
            shadows.push(shade(glow, 0., 3., 12., 0.));
            shadows.push(shade(glow.opacity(0.55), 0., 1., 4., 0.));
        }
        shadows.push(shade(alpha(0x052B47, self.ambient), 0., 4., 8., -1.));
        shadows.push(shade(alpha(0xE2F8FF, 0.62), 0., 2., 0., 0.));
        shadows.push(shade(alpha(0x02131F, 0.62), 0., 1., 0., 0.));
        shadows
    }

    /// Hover: the gel key lifts a hair — brighter face, wider halo, deeper lip.
    fn hover_shadows(&self) -> Vec<BoxShadow> {
        let mut shadows = Vec::with_capacity(5);
        if let Some(glow) = self.glow {
            shadows.push(shade(glow.opacity(1.45), 0., 4., 18., 1.));
            shadows.push(shade(glow.opacity(0.78), 0., 1., 5., 0.));
        }
        shadows.push(shade(
            alpha(0x052B47, self.ambient + 0.08),
            0.,
            5.,
            11.,
            -1.,
        ));
        shadows.push(shade(alpha(0xEEFAFF, 0.72), 0., 2., 0., 0.));
        shadows.push(shade(alpha(0x02131F, 0.68), 0., 1., 0., 0.));
        shadows
    }

    /// Pressed: the lift collapses. Only a tight contact seam stays, plus a
    /// faint outer shade above the top edge so the key reads as sunk in.
    fn press_shadows(&self) -> Vec<BoxShadow> {
        vec![
            shade(alpha(0x02131F, 0.34), 0., 1., 1.5, 0.),
            shade(alpha(0x02131F, 0.20), 0., -1., 1., 0.),
        ]
    }
}

// ---------------------------------------------------------------------------
// Colour / paint helpers
// ---------------------------------------------------------------------------

fn col(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

fn alpha(hex: u32, a: f32) -> Hsla {
    col(hex).alpha(a)
}

/// Linear sRGB mix (`t = 0` → `a`, `t = 1` → `b`).
fn blend(a: u32, b: u32, t: f32) -> Hsla {
    let (a, b) = (rgb(a), rgb(b));
    Hsla::from(Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: 1.0,
    })
}

/// Top-to-bottom two-stop linear gradient (CSS 180deg).
fn vgrad(top: Hsla, bottom: Hsla) -> Background {
    linear_gradient(
        180.,
        linear_color_stop(top, 0.0),
        linear_color_stop(bottom, 1.0),
    )
}

fn shade(color: Hsla, x: f32, y: f32, blur: f32, spread: f32) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(x), px(y)),
        blur_radius: px(blur),
        spread_radius: px(spread),
    }
}

/// Monospace stack. Mirrors gpui-component's default `mono_font_family`
/// (Menlo / Consolas / DejaVu Sans Mono) so skin labels match the rest of the
/// application and resolve on every platform GPUI targets.
fn mono_family() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "DejaVu Sans Mono"
    }
}

// ---------------------------------------------------------------------------
// Button
// ---------------------------------------------------------------------------

/// Compact 28px-tall clear-gel keycap with real hover and pressed feedback.
///
/// The caller supplies a stable `id` and attaches `.on_click(...)` (and any
/// width modifiers such as `.w_full()` / `.flex_1()`); the returned
/// `Stateful<Div>` is the interactive element itself, so all GPUI event
/// helpers chain naturally after it.
///
/// Anatomy (inner face is 26px tall inside the 1px bevel seam):
/// * clipped white dome reflection over the top 11px (≈42%) with a crisp
///   directional glint inside it;
/// * coloured light pooled in the lower half, a bottom bounce rim and slim
///   refractive lines down the clear left edge and right bounce edge;
/// * **hover**: brighter face, brighter border, wider halo, deeper lip;
/// * **pressed** (`.active`): inverted gradient, no lip/glow, tight contact
///   shadow, and the label nudged down 1px.
///
/// The label is rendered as given (not uppercased) in bold 12px mono. Tones
/// stay visually distinct: [`Tone::Aqua`] is a luminous cyan primary with a
/// strong halo, while [`Tone::Active`] is a deep latched violet with pure
/// white text, an inner lilac light and a wider lilac halo.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tone: Tone,
) -> Stateful<Div> {
    let spec = tone_spec(tone);
    let label: SharedString = label.into();

    // Luminous gel body: coloured light pooling inside the lower half.
    let gel_glow = div()
        .absolute()
        .left(px(1.))
        .right(px(1.))
        .bottom(px(0.))
        .h(px(13.))
        .rounded_t(px(7.))
        .rounded_b(px(4.))
        .bg(vgrad(spec.inner_glow.alpha(0.0), spec.inner_glow));

    // Clipped dome reflection over the top 11px (≈42% of the inner face).
    let specular = div()
        .absolute()
        .top(px(0.))
        .left(px(0.))
        .right(px(0.))
        .h(px(11.))
        .rounded_t(px(4.))
        .rounded_b(px(6.))
        .bg(vgrad(
            alpha(0xFFFFFF, spec.gloss_top),
            alpha(0xFFFFFF, spec.gloss_low),
        ));

    // Directional glint inside the dome: brightest top-left, fading right.
    let glint = div()
        .absolute()
        .top(px(1.4))
        .left(px(3.))
        .right(px(3.))
        .h(px(2.4))
        .rounded_full()
        .bg(linear_gradient(
            90.,
            linear_color_stop(alpha(0xFFFFFF, spec.gloss_top * 0.55), 0.0),
            linear_color_stop(alpha(0xFFFFFF, spec.gloss_low * 0.6), 1.0),
        ));

    // Thin refraction highlight down the clear left edge.
    let edge_left = div()
        .absolute()
        .left(px(1.5))
        .top(px(3.))
        .bottom(px(5.))
        .w(px(1.2))
        .rounded_full()
        .bg(vgrad(spec.rim_tint, spec.rim_tint.alpha(0.0)));

    // Slim backlit line down the right bounce edge.
    let edge_right = div()
        .absolute()
        .right(px(1.4))
        .top(px(6.))
        .bottom(px(3.5))
        .w(px(1.))
        .rounded_full()
        .bg(vgrad(spec.edge_light.alpha(0.0), spec.edge_light));

    // Fine bounce light along the bottom inner rim.
    let rim_light = div()
        .absolute()
        .bottom(px(0.))
        .left(px(0.))
        .right(px(0.))
        .h(px(8.))
        .rounded_t(px(5.))
        .rounded_b(px(4.))
        .bg(vgrad(spec.bounce.alpha(0.0), spec.bounce));

    let text = div()
        .font_family(mono_family())
        .text_size(px(12.))
        .font_weight(FontWeight::BOLD)
        .line_height(px(14.))
        .text_color(col(spec.text))
        .whitespace_nowrap()
        .child(label);

    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(28.))
        .px(px(12.))
        .rounded(px(5.))
        .border_1()
        .border_color(col(spec.border))
        .bg(vgrad(col(spec.top), col(spec.low)))
        .shadow(spec.resting_shadows())
        .overflow_hidden()
        .cursor_pointer()
        .text_color(col(spec.text))
        .hover(move |style| {
            style
                .bg(vgrad(col(spec.hover_top), col(spec.hover_low)))
                .border_color(col(spec.hover_border))
                .shadow(spec.hover_shadows())
        })
        .active(move |style| {
            style
                .bg(vgrad(col(spec.press_top), col(spec.press_low)))
                .border_color(col(spec.press_border))
                .shadow(spec.press_shadows())
                // The 28px outer height is fixed: extra top padding moves the
                // flex-centred label down 1px without touching hitbox bounds.
                .pt(px(2.))
        })
        .child(gel_glow)
        .child(rim_light)
        .child(specular)
        .child(glint)
        .child(edge_left)
        .child(edge_right)
        .child(text)
}

// ---------------------------------------------------------------------------
// Surfaces
// ---------------------------------------------------------------------------

/// Translucent ocean-blue polycarbonate outer body: the clear molded casing
/// for the whole app or a major pane.
///
/// No width, height, padding or margin are set. The casing is rounded to
/// 10px, so either inset it on a dark [`DEEP`] root or let it sit with a
/// matching window background. Absolute helper layers (directional gleam,
/// fogged top light, deep mid band, bottom light pipe, inset hardware canvas,
/// molded seam, pale inner rim and refractive optics canvas) paint beneath
/// caller content and follow any size the caller assigns.
///
/// The hardware composition lives in the wide empty stretch of the header
/// (between the tab plates and the right-hand chips) and adapts to that
/// gap; four tiny cap screws sit in the rounded corners. Main work areas are
/// normally covered by [`panel`] / [`well`] surfaces, so the casing reads as
/// the lit frame around the work.
pub fn shell() -> Div {
    // 1. Broad diagonal gleam from the top-left: soft directional light.
    let gleam = div()
        .absolute()
        .inset_0()
        .rounded(px(9.))
        .bg(linear_gradient(
            122.,
            linear_color_stop(alpha(0xEDFBFF, 0.30), 0.0),
            linear_color_stop(alpha(0xEDFBFF, 0.0), 0.42),
        ));

    // 2. Tight fogged gloss band across the header: light scattering in the
    //    clear layer along the top wall of the casing.
    let head_gloss = div()
        .absolute()
        .top(px(1.))
        .left(px(1.))
        .right(px(1.))
        .h(px(64.))
        .rounded_t(px(9.))
        .rounded_b(px(14.))
        .bg(vgrad(alpha(0xEAFBFF, 0.32), alpha(0xEAFBFF, 0.0)));

    // 3. Soft counter gleam from the upper right: molded, slightly curved face.
    let counter = div()
        .absolute()
        .inset_0()
        .rounded(px(9.))
        .bg(linear_gradient(
            56.,
            linear_color_stop(alpha(0xCFF2FF, 0.12), 0.0),
            linear_color_stop(alpha(0xCFF2FF, 0.0), 0.24),
        ));

    // 4. Deeper ocean band behind the main work area, so plates float on depth.
    let depth = div()
        .absolute()
        .inset_0()
        .rounded(px(9.))
        .bg(linear_gradient(
            180.,
            linear_color_stop(alpha(0x0B4777, 0.0), 0.11),
            linear_color_stop(alpha(0x0B4777, 0.17), 0.76),
        ));

    // 4b. Thick side walls of the header band: the casing looks denser and
    //     deeper toward its curved left / right edges.
    let wall_left = div()
        .absolute()
        .top(px(0.))
        .left(px(0.))
        .w(px(240.))
        .h(px(56.))
        .rounded_tl(px(9.))
        .bg(linear_gradient(
            90.,
            linear_color_stop(alpha(0x0A4778, 0.24), 0.0),
            linear_color_stop(alpha(0x0A4778, 0.0), 1.0),
        ));

    let wall_right = div()
        .absolute()
        .top(px(0.))
        .right(px(0.))
        .w(px(240.))
        .h(px(56.))
        .rounded_tr(px(9.))
        .bg(linear_gradient(
            90.,
            linear_color_stop(alpha(0x0A4778, 0.0), 0.0),
            linear_color_stop(alpha(0x0A4778, 0.20), 1.0),
        ));

    // 5. Bottom light pipe: light escaping through the thin lower casing wall.
    let light_pipe = div()
        .absolute()
        .inset_0()
        .rounded(px(9.))
        .bg(linear_gradient(
            180.,
            linear_color_stop(alpha(0xD2F3FF, 0.0), 0.78),
            linear_color_stop(alpha(0xD2F3FF, 0.74), 1.0),
        ));

    // 6. Narrow dome reflection hugging the top edge, like ceiling light on a
    //    curved clear bezel.
    let dome = div()
        .absolute()
        .top(px(1.5))
        .left(px(12.))
        .right(px(12.))
        .h(px(11.))
        .rounded_t(px(8.))
        .rounded_b(px(10.))
        .bg(vgrad(alpha(0xFFFFFF, 0.20), alpha(0xFFFFFF, 0.02)));

    // 7. Molded seam: fine inset parting line of the casing layers.
    let seam = div()
        .absolute()
        .top(px(5.))
        .left(px(5.))
        .right(px(5.))
        .bottom(px(5.))
        .rounded(px(6.))
        .border_1()
        .border_color(alpha(0x083B66, 0.13));

    // 8. Pale inner rim ring; the optics canvas adds directional highlights.
    let rim = div()
        .absolute()
        .inset_0()
        .rounded(px(9.))
        .border_1()
        .border_color(alpha(0xD8F5FF, 0.42));

    div()
        .rounded(px(10.))
        .bg(vgrad(col(SHELL_TOP), col(SHELL_LOW)))
        .border_1()
        .border_color(col(SHELL_EDGE))
        .shadow(vec![
            shade(alpha(0x2AAEEA, 0.24), 0., 0., 22., 0.),
            shade(alpha(0x02131F, 0.42), 0., 6., 16., -2.),
            shade(alpha(0x02131F, 0.62), 0., 1., 1., 0.),
        ])
        .text_color(col(INK))
        .child(gleam)
        .child(counter)
        .child(depth)
        .child(wall_left)
        .child(wall_right)
        .child(light_pipe)
        .child(head_gloss)
        .child(dome)
        .child(hardware::electronics_layer())
        .child(seam)
        .child(rim)
        .child(hardware::optics_layer())
}

/// Raised frosted backlit plate that sits on the [`shell`] or another panel.
///
/// No width, height, padding or margin are set. Rounded to 8px with a deep
/// ocean seam, a pale refractive inner rim, a faint molded hairline, a top
/// fog sheen, a diagonal gleam and a cyan backlight glow rising from the
/// lower edge. Dark [`INK`] text keeps strong contrast across the whole plate
/// (about 13:1 at the lit top and 10:1 at the lower stop).
pub fn panel() -> Div {
    let sheen = div()
        .absolute()
        .inset_0()
        .rounded(px(7.))
        .bg(linear_gradient(
            180.,
            linear_color_stop(alpha(0xFFFFFF, 0.36), 0.0),
            linear_color_stop(alpha(0xFFFFFF, 0.0), 0.28),
        ));

    let gleam = div()
        .absolute()
        .inset_0()
        .rounded(px(7.))
        .bg(linear_gradient(
            118.,
            linear_color_stop(alpha(0xD9F7FF, 0.20), 0.0),
            linear_color_stop(alpha(0xD9F7FF, 0.0), 0.46),
        ));

    // Cyan light bleeding up through the plate from behind the lower lip.
    let backlight = div()
        .absolute()
        .inset_0()
        .rounded(px(7.))
        .bg(linear_gradient(
            180.,
            linear_color_stop(alpha(0x9FE9FF, 0.0), 0.62),
            linear_color_stop(alpha(0x9FE9FF, 0.34), 1.0),
        ));

    // Fine molded hairline, like the edge of a laminated clear plate.
    let seam = div()
        .absolute()
        .top(px(3.))
        .left(px(3.))
        .right(px(3.))
        .bottom(px(3.))
        .rounded(px(6.))
        .border_1()
        .border_color(alpha(0x2A7BAE, 0.10));

    let rim = div()
        .absolute()
        .inset_0()
        .rounded(px(7.))
        .border_1()
        .border_color(alpha(0xF4FDFF, 0.64));

    div()
        .rounded(px(8.))
        .bg(vgrad(col(PANEL_TOP), col(PANEL_LOW)))
        .border_1()
        .border_color(col(PANEL_EDGE))
        .shadow(vec![
            shade(alpha(0x45C8F5, 0.18), 0., 0., 14., 0.),
            shade(alpha(0x062B47, 0.32), 0., 4., 10., -2.),
            shade(alpha(0x062B47, 0.16), 0., 12., 22., -8.),
            shade(alpha(0xE4F9FF, 0.58), 0., 2., 0., 0.),
            shade(alpha(0x02131F, 0.52), 0., 1., 0., 0.),
        ])
        .text_color(col(INK))
        .child(sheen)
        .child(gleam)
        .child(backlight)
        .child(seam)
        .child(rim)
}

/// Recessed dark petrol glass well for LCD read-outs, logs and graph panes.
///
/// No width, height, padding or margin are set. Text defaults to [`PAPER`]
/// so plain children are legible; use [`MUTED`] for secondary lines inside.
/// The absolute layers add a top shade, a faint diagonal lens sheen, an aqua
/// CRT glow at the bottom, left/right vignettes and a hairline screen rim
/// under caller content. Outside the recess, a pale cyan chamfer line hints
/// at the clear polycarbonate lip around the cut-out.
pub fn well() -> Div {
    let top_shade = div()
        .absolute()
        .inset_0()
        .rounded(px(5.))
        .bg(linear_gradient(
            180.,
            linear_color_stop(alpha(0x010609, 0.66), 0.0),
            linear_color_stop(alpha(0x010609, 0.0), 0.16),
        ));

    // Soft diagonal reflection off the glass cover.
    let lens = div()
        .absolute()
        .inset_0()
        .rounded(px(5.))
        .bg(linear_gradient(
            118.,
            linear_color_stop(alpha(0xA9E8FA, 0.06), 0.0),
            linear_color_stop(alpha(0xA9E8FA, 0.0), 0.26),
        ));

    let bottom_glow = div()
        .absolute()
        .inset_0()
        .rounded(px(5.))
        .bg(linear_gradient(
            180.,
            linear_color_stop(alpha(0x3FD0F0, 0.0), 0.82),
            linear_color_stop(alpha(0x3FD0F0, 0.10), 1.0),
        ));

    let left_vignette = div()
        .absolute()
        .inset_0()
        .rounded(px(5.))
        .bg(linear_gradient(
            90.,
            linear_color_stop(alpha(0x010609, 0.34), 0.0),
            linear_color_stop(alpha(0x010609, 0.0), 0.055),
        ));

    let right_vignette = div()
        .absolute()
        .inset_0()
        .rounded(px(5.))
        .bg(linear_gradient(
            90.,
            linear_color_stop(alpha(0x010609, 0.0), 0.945),
            linear_color_stop(alpha(0x010609, 0.34), 1.0),
        ));

    let screen_ring = div()
        .absolute()
        .inset_0()
        .rounded(px(5.))
        .border_1()
        .border_color(alpha(0xA9E6F5, 0.14));

    div()
        .rounded(px(6.))
        .bg(vgrad(col(DEEP), col(LCD_LOW)))
        .border_1()
        .border_color(col(0x030C12))
        .shadow(vec![
            shade(alpha(0x02131D, 0.50), 0., 1., 4., 0.),
            // Pale cyan chamfer highlight on the casing under the recess.
            shade(alpha(0xCFF4FF, 0.55), 0., 1., 0., 0.),
        ])
        .text_color(col(PAPER))
        .child(top_shade)
        .child(lens)
        .child(bottom_glow)
        .child(left_vignette)
        .child(right_vignette)
        .child(screen_ring)
}

// ---------------------------------------------------------------------------
// Small parts
// ---------------------------------------------------------------------------

/// Small dark-on-light section label: bold 10.5px mono, uppercased, with a
/// pale cyan letterpress highlight below the ink for an embossed look on
/// polycarbonate plates.
///
/// The text is uppercased for the caller. Single-line (`nowrap`), no padding
/// or margin; the div itself sizes to its content in a row or stretches in a
/// column like any block-level GPUI div.
pub fn label(text: impl Into<SharedString>) -> Div {
    let text: SharedString = text.into().to_uppercase().into();

    // Pale highlight underneath, shifted down 1px; painted first.
    let highlight = div()
        .absolute()
        .top(px(1.))
        .left(px(0.))
        .text_color(alpha(0xD8F8FF, 0.62))
        .child(text.clone());

    let face = div().text_color(col(INK)).child(text);

    div()
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .font_family(mono_family())
        .text_size(px(10.5))
        .font_weight(FontWeight::BOLD)
        .line_height(px(13.))
        .whitespace_nowrap()
        .child(highlight)
        .child(face)
}

/// 8px round status LED lens in the given RGB hex colour (for example
/// [`LIME`]) with a lit top-left specular, an inner bottom caustic, a dark
/// socket ring and a coloured bloom. Self-contained; callers place it with
/// flex or margin.
pub fn led(color: u32) -> Div {
    let base = col(color);
    let hi = blend(color, 0xFFFFFF, 0.52);
    let bloom = alpha(color, 0.62);

    let caustic = div()
        .absolute()
        .bottom(px(0.8))
        .left(px(1.5))
        .right(px(1.5))
        .h(px(2.))
        .rounded_full()
        .bg(vgrad(alpha(0xFFFFFF, 0.06), blend(color, 0xFFFFFF, 0.74)));

    let specular = div()
        .absolute()
        .top(px(1.))
        .left(px(1.5))
        .w(px(2.6))
        .h(px(1.7))
        .rounded_full()
        .bg(alpha(0xFFFFFF, 0.92));

    div()
        .relative()
        .flex_none()
        .size(px(8.))
        .rounded_full()
        .border_1()
        .border_color(alpha(0x03151F, 0.92))
        .bg(vgrad(hi, base))
        .shadow(vec![
            shade(alpha(color, 0.50), 0., 0., 8., 1.2),
            shade(bloom, 0., 0., 2.5, 0.),
            shade(alpha(0x02131F, 0.50), 0., 1., 1.2, 0.),
        ])
        .child(caustic)
        .child(specular)
}

// ---------------------------------------------------------------------------
// Brand
// ---------------------------------------------------------------------------

const BRAND_W: f32 = 136.;
const BRAND_H: f32 = 40.;
const ICON_SIZE: f32 = 38.;

/// The bundled 256×256 icon is decoded once and reused across frames (GPUI
/// caches the decoded pixels by image id).
fn brand_image() -> Arc<Image> {
    static IMAGE: OnceLock<Arc<Image>> = OnceLock::new();
    IMAGE
        .get_or_init(|| {
            Arc::new(Image::from_bytes(
                ImageFormat::Png,
                include_bytes!("../assets/aero.png").to_vec(),
            ))
        })
        .clone()
}

/// Handcrafted glass-orb fallback for the bundled icon: a glossy aqua sphere
/// holding a lowercase "a", circled by a silver rail with two lime nodes.
/// Only painted if the bundled PNG fails to decode.
fn orb_icon() -> Div {
    let node = |left: bool| {
        let mut node = div()
            .absolute()
            .top(px(16.5))
            .size(px(5.))
            .rounded_full()
            .border_1()
            .border_color(alpha(0x1B5712, 0.88))
            .bg(vgrad(blend(LIME, 0xFFFFFF, 0.55), col(LIME)))
            .shadow(vec![
                shade(alpha(LIME, 0.50), 0., 0., 5., 0.),
                shade(alpha(DEEP, 0.35), 0., 1., 1., 0.),
            ])
            .child(
                div()
                    .absolute()
                    .top(px(0.4))
                    .left(px(0.7))
                    .w(px(1.8))
                    .h(px(1.2))
                    .rounded_full()
                    .bg(alpha(0xFFFFFF, 0.88)),
            );
        node = if left {
            node.left(px(0.))
        } else {
            node.right(px(0.))
        };
        node
    };

    let rail = div()
        .absolute()
        .left(px(0.))
        .right(px(0.))
        .top(px(17.5))
        .h(px(3.))
        .rounded_full()
        .bg(linear_gradient(
            90.,
            linear_color_stop(col(0xE9F3FA), 0.0),
            linear_color_stop(col(0x7F9AB0), 1.0),
        ))
        .shadow(vec![shade(alpha(DEEP, 0.40), 0., 1., 1., 0.)]);

    let orb = div()
        .absolute()
        .left(px(5.))
        .top(px(5.))
        .size(px(28.))
        .rounded_full()
        .bg(linear_gradient(
            155.,
            linear_color_stop(col(0x7DEBFF), 0.0),
            linear_color_stop(col(0x083FAE), 1.0),
        ))
        .border_1()
        .border_color(alpha(0x04276B, 0.82))
        .shadow(vec![
            shade(alpha(0x2FC4FF, 0.42), 0., 0., 7., 0.),
            shade(alpha(DEEP, 0.42), 0., 2., 3., -1.),
        ])
        .child(
            // Luminous aqua bounce inside the lower glass.
            div()
                .absolute()
                .bottom(px(0.))
                .left(px(2.5))
                .right(px(2.5))
                .h(px(8.))
                .rounded_b(px(10.))
                .rounded_t(px(8.))
                .bg(vgrad(alpha(0x67ECFF, 0.0), alpha(0x7DF1FF, 0.72))),
        )
        .child(
            // Soft glass cap.
            div()
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .right(px(0.))
                .h(px(9.))
                .rounded_t(px(13.))
                .rounded_b(px(8.))
                .bg(vgrad(alpha(0xFFFFFF, 0.42), alpha(0xFFFFFF, 0.03))),
        )
        .child(
            // Extruded shadow copy of the glyph, painted under the white face.
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .font_family(BRAND_FONT)
                .font_weight(FontWeight::BOLD)
                .text_size(px(17.))
                .line_height(px(18.))
                .pt(px(1.))
                .pl(px(1.))
                .text_color(alpha(0x04276B, 0.72))
                .child("a"),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .font_family(BRAND_FONT)
                .font_weight(FontWeight::BOLD)
                .text_size(px(17.))
                .line_height(px(18.))
                .text_color(col(0xF6FDFF))
                .child("a"),
        );

    div()
        .relative()
        .flex_none()
        .size(px(ICON_SIZE))
        .child(rail)
        .child(node(true))
        .child(node(false))
        .child(orb)
}

/// Brand lockup: bundled glass-orb icon (`assets/aero.png`) plus a custom
/// lowercase "aero" wordmark. Fixed 136×40 box: 38px icon, 7px gap, 27px
/// geometric bold wordmark in deep petrol ink with a pale cyan letterpress
/// highlight and a deep aqua "o". Falls back to a handcrafted gradient orb
/// if the PNG cannot be decoded.
pub fn brand() -> Div {
    let icon = img(brand_image())
        .flex_none()
        .size(px(ICON_SIZE))
        .object_fit(ObjectFit::Contain)
        .with_fallback(|| orb_icon().into_any_element());

    let word_font = |text_color: Hsla| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .font_family(BRAND_FONT)
            .font_weight(FontWeight::BOLD)
            .text_size(px(27.))
            .line_height(px(28.))
            .text_color(text_color)
    };

    // Pale cyan highlight underneath the letters, shifted down 1px.
    let highlight = div()
        .absolute()
        .top(px(1.))
        .left(px(0.))
        .child(word_font(alpha(0xE2F9FF, 0.66)).child("aero"));

    // Face: "aer" in deep petrol ink, "o" in deep aqua to tie in the icon.
    // 0x06547C keeps about 4.1:1 against the lit top of the casing, and the
    // 27px bold wordmark clears the 3:1 large-text bar everywhere.
    let face = div().relative().child(
        word_font(col(0x0A2130))
            .child("aer")
            .child(div().text_color(col(0x06547C)).child("o")),
    );

    div()
        .relative()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(7.))
        .w(px(BRAND_W))
        .h(px(BRAND_H))
        .child(icon)
        .child(
            div()
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .child(highlight)
                .child(face),
        )
}
