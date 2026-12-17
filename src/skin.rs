//! Graphite Desk control primitives for aero's UI.
//!
//! Every surface and control here is flat: solid fills, 1px hairlines, crisp
//! typography, and explicit rest/hover/pressed/selected/disabled states. There
//! are no gradients, bevels, glow halos, hardware drawings, or faux keycaps.
//! Palette values come from [`aero::design`]; this module only turns them into
//! GPUI elements.
//!
//! Layout contract: [`shell`], [`panel`], and [`well`] set no width, height,
//! padding, or margin — the caller owns layout. They do set a default text
//! colour ([`TEXT`](aero::design::TEXT)) so plain `.child("text")` remains
//! readable.

use gpui::{
    BoxShadow, Div, ElementId, FontWeight, Hsla, InteractiveElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, div, point, px, rgb, transparent_black,
};

use aero::design as d;

// ---------------------------------------------------------------------------
// Colour helpers
// ---------------------------------------------------------------------------

fn col(hex: u32) -> Hsla {
    Hsla::from(rgb(hex))
}

fn surface_bg(hex: Option<u32>) -> Hsla {
    hex.map(col).unwrap_or_else(transparent_black)
}

/// Monospace stack mirroring gpui-component's `mono_font_family` so skin
/// labels match the component theme on every platform GPUI targets.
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
// Tone
// ---------------------------------------------------------------------------

/// Visual intent for [`button`] and [`icon_button`]: the six canonical
/// Graphite Desk roles.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Tone {
    /// Single accessible iris-filled primary action.
    Primary,
    /// Matte raised neutral control (rest `RAISED`).
    Secondary,
    /// Transparent low-emphasis control (icon-only / tertiary actions).
    Quiet,
    /// Latched/selected control: dark iris surface, accent border, soft text.
    Selected,
    /// Rose-filled destructive confirmation / active Stop.
    Destructive,
    /// Destructive outline: rose text/border with soft rose hover.
    DangerOutline,
}

impl Tone {
    /// Return the canonical Graphite Desk role (all variants are canonical).
    pub const fn canonical(self) -> Tone {
        self
    }
}

/// Shared rest/hover/pressed recipe for one canonical control tone.
/// `chrome::button` and `skin::button`/`icon_button` all resolve through
/// [`tone_spec`] so the palette cannot drift between surfaces.
#[derive(Clone, Copy)]
pub(crate) struct ToneSpec {
    pub(crate) rest_bg: Option<u32>,
    pub(crate) hover_bg: Option<u32>,
    pub(crate) press_bg: Option<u32>,
    pub(crate) rest_border: Option<u32>,
    pub(crate) hover_border: Option<u32>,
    pub(crate) press_border: Option<u32>,
    pub(crate) rest_text: u32,
    pub(crate) hover_text: u32,
    pub(crate) press_text: u32,
    pub(crate) weight: FontWeight,
}

pub(crate) fn tone_spec(tone: Tone) -> ToneSpec {
    match tone.canonical() {
        Tone::Primary => ToneSpec {
            rest_bg: Some(d::ACCENT_FILL),
            hover_bg: Some(d::ACCENT_FILL_HOVER),
            press_bg: Some(d::ACCENT_FILL_PRESSED),
            rest_border: Some(d::ACCENT_FILL),
            hover_border: Some(d::ACCENT_FILL_HOVER),
            press_border: Some(d::ACCENT_FILL_PRESSED),
            rest_text: d::ON_ACCENT,
            hover_text: d::ON_ACCENT,
            press_text: d::ON_ACCENT,
            weight: FontWeight::SEMIBOLD,
        },
        Tone::Secondary => ToneSpec {
            rest_bg: Some(d::RAISED),
            hover_bg: Some(d::HOVER),
            press_bg: Some(d::SECONDARY_PRESSED),
            rest_border: Some(d::LINE),
            hover_border: Some(d::LINE_STRONG),
            press_border: Some(d::LINE),
            rest_text: d::TEXT,
            hover_text: d::TEXT,
            press_text: d::TEXT,
            weight: FontWeight::MEDIUM,
        },
        Tone::Quiet => ToneSpec {
            rest_bg: None,
            hover_bg: Some(d::HOVER),
            press_bg: Some(d::RAISED),
            rest_border: None,
            hover_border: None,
            press_border: None,
            rest_text: d::SECONDARY,
            hover_text: d::TEXT,
            press_text: d::TEXT,
            weight: FontWeight::MEDIUM,
        },
        Tone::Selected => ToneSpec {
            rest_bg: Some(d::SELECTED),
            hover_bg: Some(d::SELECTED),
            press_bg: Some(d::SELECTED_PRESSED),
            rest_border: Some(d::ACCENT_BORDER),
            hover_border: Some(d::ACCENT),
            press_border: Some(d::ACCENT_BORDER),
            rest_text: d::ACCENT_TEXT,
            hover_text: d::ACCENT_TEXT,
            press_text: d::ACCENT_TEXT,
            weight: FontWeight::SEMIBOLD,
        },
        Tone::Destructive => ToneSpec {
            rest_bg: Some(d::DANGER_FILL),
            hover_bg: Some(d::DANGER_FILL_HOVER),
            press_bg: Some(d::DANGER_FILL_PRESSED),
            rest_border: Some(d::DANGER_FILL),
            hover_border: Some(d::DANGER_FILL_HOVER),
            press_border: Some(d::DANGER_FILL_PRESSED),
            rest_text: d::ON_DANGER,
            hover_text: d::ON_DANGER,
            press_text: d::ON_DANGER,
            weight: FontWeight::SEMIBOLD,
        },
        Tone::DangerOutline => ToneSpec {
            rest_bg: None,
            hover_bg: Some(d::DANGER_SOFT),
            press_bg: Some(d::DANGER_OUTLINE_PRESSED),
            rest_border: Some(d::DANGER),
            hover_border: Some(d::DANGER),
            press_border: Some(d::DANGER),
            rest_text: d::DANGER,
            hover_text: d::DANGER,
            press_text: d::DANGER,
            weight: FontWeight::MEDIUM,
        },
    }
}

/// Crisp 2px outer focus ring (zero blur, not elevation or glow).
pub(crate) fn focus_ring() -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: col(d::FOCUS),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(2.),
    }]
}

// ---------------------------------------------------------------------------
// Buttons
// ---------------------------------------------------------------------------

/// Flat text button with explicit rest, hover, pressed, and focus states.
///
/// The caller supplies a stable `id` and attaches `.on_click(...)` (and any
/// width/height modifiers such as `.w_full()` / `.flex_1()` / `.h(px(30.))`);
/// the returned `Stateful<Div>` is the interactive element itself. The default
/// height is [`d::BUTTON_HEIGHT`] (32px), radius 6, 12px semibold/medium UI
/// type. There are no gradients, shadows, bevels, or label shifts; pressed
/// state darkens the fill and keeps the label in place.
///
/// Role mapping:
/// * [`Tone::Primary`] — the single iris-filled primary action (`ON_ACCENT`).
/// * [`Tone::Secondary`] — matte `RAISED` neutral button, `HOVER` on hover.
/// * [`Tone::Quiet`] — transparent, low-emphasis control.
/// * [`Tone::Selected`] — latched dark-iris surface + accent border + soft text.
/// * [`Tone::Destructive`] — rose-filled confirm / active Stop.
/// * [`Tone::DangerOutline`] — rose outline/text with soft rose hover.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tone: Tone,
) -> Stateful<Div> {
    let spec = tone_spec(tone);
    let label: SharedString = label.into();
    let hover_bg = surface_bg(spec.hover_bg);
    let press_bg = surface_bg(spec.press_bg);
    let hover_border = surface_bg(spec.hover_border);
    let press_border = surface_bg(spec.press_border);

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
        .border_color(surface_bg(spec.rest_border))
        .bg(surface_bg(spec.rest_bg))
        .cursor_pointer()
        .text_color(col(spec.rest_text))
        .font_weight(spec.weight)
        .text_size(px(12.))
        .line_height(px(16.))
        .whitespace_nowrap()
        .hover(move |style| {
            style
                .bg(hover_bg)
                .border_color(hover_border)
                .text_color(col(spec.hover_text))
        })
        .active(move |style| {
            style
                .bg(press_bg)
                .border_color(press_border)
                .text_color(col(spec.press_text))
        })
        .focus(|style| style.border_color(col(d::FOCUS)).shadow(focus_ring()))
        .child(label)
}

/// 28×28 flat icon button.
///
/// `name` selects a bundled line icon from [`crate::icons::UiIcon`], rendered
/// at 16px through [`crate::icons::inherited_icon`] so it follows the role's
/// rest/hover/pressed text colour. Hover, pressed, pointer-cursor, and focus
/// styling are attached **only when `enabled` is true**. Disabled
/// controls use explicit `DISABLED_FILL` / `DISABLED_BORDER` / `DISABLED`
/// tokens and keep their layout and readable icon; they attach no hover,
/// active, or focus handlers and use the default cursor. Callers attach their
/// own tooltips and `.on_click(...)` events (gated on the same `enabled`).
pub fn icon_button(
    id: impl Into<gpui::ElementId>,
    name: crate::icons::UiIcon,
    tone: Tone,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    let spec = tone_spec(tone);
    let base = div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(d::ICON_BUTTON))
        .rounded(px(d::RADIUS_CONTROL))
        .border_1();

    if !enabled {
        return base
            .bg(col(d::DISABLED_FILL))
            .border_color(col(d::DISABLED_BORDER))
            .text_color(col(d::DISABLED))
            .child(crate::icons::inherited_icon(name, 16.));
    }

    let hover_bg = surface_bg(spec.hover_bg);
    let press_bg = surface_bg(spec.press_bg);
    let hover_border = surface_bg(spec.hover_border);
    let press_border = surface_bg(spec.press_border);

    base.bg(surface_bg(spec.rest_bg))
        .border_color(surface_bg(spec.rest_border))
        .text_color(col(spec.rest_text))
        .cursor_pointer()
        .hover(move |style| {
            style
                .bg(hover_bg)
                .border_color(hover_border)
                .text_color(col(spec.hover_text))
        })
        .active(move |style| {
            style
                .bg(press_bg)
                .border_color(press_border)
                .text_color(col(spec.press_text))
        })
        .focus(|style| style.border_color(col(d::FOCUS)).shadow(focus_ring()))
        .child(crate::icons::inherited_icon(name, 16.))
}

// ---------------------------------------------------------------------------
// Surfaces
// ---------------------------------------------------------------------------

/// Window body surface (`bg.shell`, primary text). No layout owned.
pub fn shell() -> Div {
    div().bg(col(d::SHELL)).text_color(col(d::TEXT))
}

/// Matte pane surface (`bg.panel`, 1px subtle border, radius 10). No layout
/// owned; callers set width, height, padding, and scrolling.
pub fn panel() -> Div {
    div()
        .rounded(px(d::RADIUS_PANE))
        .bg(col(d::PANEL))
        .border_1()
        .border_color(col(d::LINE_SUBTLE))
        .text_color(col(d::TEXT))
}

/// Recessed well for inputs, logs, code blocks, and segmented tracks
/// (`bg.sunken`, 1px default border, radius 6). No layout owned.
pub fn well() -> Div {
    div()
        .rounded(px(d::RADIUS_CONTROL))
        .bg(col(d::SUNKEN))
        .border_1()
        .border_color(col(d::LINE))
        .text_color(col(d::TEXT))
}

// ---------------------------------------------------------------------------
// Small parts
// ---------------------------------------------------------------------------

/// Short uppercase mono overline/state tag: 11px/15 semibold mono in
/// `TEXT_TERTIARY`, no padding or letterpress. The text is uppercased for the
/// caller. Use sparingly for rare metadata only; prefer sentence-case
/// [`TEXT_SECONDARY`](aero::design::SECONDARY) labels elsewhere.
pub fn label(text: impl Into<SharedString>) -> Div {
    let text: SharedString = text.into().to_uppercase().into();
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .font_family(mono_family())
        .text_size(px(d::FONT_MIN))
        .font_weight(FontWeight::SEMIBOLD)
        .line_height(px(15.))
        .text_color(col(d::TERTIARY))
        .whitespace_nowrap()
        .child(text)
}

/// Flat 6px status dot in the given RGB colour. Self-contained; callers place
/// it with flex or margin. No border, glow, or specular lighting.
pub fn led(color: u32) -> Div {
    div().flex_none().size(px(6.)).rounded_full().bg(col(color))
}

#[cfg(test)]
mod tests {
    use super::{Tone, focus_ring, tone_spec};
    use aero::design as d;
    use aero::design::contrast_ratio;
    use gpui::{FontWeight, point, px};

    fn check_states(tone: Tone, parent: u32) {
        let spec = tone_spec(tone);
        let states = [
            ("rest", spec.rest_bg, spec.rest_text),
            ("hover", spec.hover_bg, spec.hover_text),
            ("pressed", spec.press_bg, spec.press_text),
        ];
        for (name, bg, fg) in states {
            let ratio = contrast_ratio(fg, bg.unwrap_or(parent));
            assert!(
                ratio >= 4.5,
                "{tone:?} {name} text {fg:#08X} on {:#08X} is {ratio:.2}:1",
                bg.unwrap_or(parent)
            );
        }
    }

    #[test]
    fn every_tone_role_keeps_text_accessible_in_all_states() {
        let tones = [
            Tone::Primary,
            Tone::Secondary,
            Tone::Quiet,
            Tone::Selected,
            Tone::Destructive,
            Tone::DangerOutline,
        ];
        for tone in tones {
            for parent in [d::SHELL, d::PANEL, d::OVERLAY, d::RAISED, d::SELECTED] {
                check_states(tone, parent);
            }
        }
    }

    #[test]
    fn primary_is_single_iris_fill_with_on_accent_text() {
        let spec = tone_spec(Tone::Primary);
        assert_eq!(spec.rest_bg, Some(d::ACCENT_FILL));
        assert_eq!(spec.hover_bg, Some(d::ACCENT_FILL_HOVER));
        assert_eq!(spec.press_bg, Some(d::ACCENT_FILL_PRESSED));
        assert_eq!(spec.rest_text, d::ON_ACCENT);
        assert_eq!(spec.press_text, d::ON_ACCENT);
        assert_eq!(spec.weight, FontWeight::SEMIBOLD);
        // Hover lifts, pressed darkens, and none of them emit a halo.
        assert!(
            d::relative_luminance(d::ACCENT_FILL_HOVER) > d::relative_luminance(d::ACCENT_FILL)
        );
        assert!(
            d::relative_luminance(d::ACCENT_FILL_PRESSED) < d::relative_luminance(d::ACCENT_FILL)
        );
    }

    #[test]
    fn secondary_and_quiet_are_neutral_matte_controls() {
        let secondary = tone_spec(Tone::Secondary);
        assert_eq!(secondary.rest_bg, Some(d::RAISED));
        assert_eq!(secondary.hover_bg, Some(d::HOVER));
        assert_eq!(secondary.rest_border, Some(d::LINE));
        assert_eq!(secondary.hover_border, Some(d::LINE_STRONG));
        assert_eq!(secondary.rest_text, d::TEXT);
        assert!(
            contrast_ratio(d::LINE_STRONG, d::PANEL) >= 3.0,
            "secondary hover border must be a 3:1 boundary"
        );

        let quiet = tone_spec(Tone::Quiet);
        assert_eq!(quiet.rest_bg, None);
        assert_eq!(quiet.rest_border, None);
        assert_eq!(quiet.hover_bg, Some(d::HOVER));
        assert_eq!(quiet.rest_text, d::SECONDARY);
        assert_eq!(quiet.hover_text, d::TEXT);
    }

    #[test]
    fn selected_is_dark_iris_with_soft_text_and_accent_border() {
        let spec = tone_spec(Tone::Selected);
        assert_eq!(spec.rest_bg, Some(d::SELECTED));
        assert_eq!(spec.rest_border, Some(d::ACCENT_BORDER));
        assert_eq!(spec.hover_border, Some(d::ACCENT));
        assert_eq!(spec.press_bg, Some(d::SELECTED_PRESSED));
        assert_eq!(spec.rest_text, d::ACCENT_TEXT);
        assert_eq!(spec.press_text, d::ACCENT_TEXT);
        assert_eq!(spec.weight, FontWeight::SEMIBOLD);
        assert!(d::relative_luminance(spec.press_bg.unwrap()) < d::relative_luminance(d::SELECTED));
        assert!(contrast_ratio(d::ACCENT_BORDER, d::SELECTED) >= 3.0);
    }

    #[test]
    fn destructive_is_rose_filled_and_danger_outline_is_quiet_rose() {
        let filled = tone_spec(Tone::Destructive);
        assert_eq!(filled.rest_bg, Some(d::DANGER_FILL));
        assert_eq!(filled.hover_bg, Some(d::DANGER_FILL_HOVER));
        assert_eq!(filled.press_bg, Some(d::DANGER_FILL_PRESSED));
        assert_eq!(filled.rest_text, d::ON_DANGER);
        assert_eq!(filled.press_text, d::ON_DANGER);

        let outline = tone_spec(Tone::DangerOutline);
        assert_eq!(outline.rest_bg, None);
        assert_eq!(outline.rest_border, Some(d::DANGER));
        assert_eq!(outline.rest_text, d::DANGER);
        assert_eq!(outline.hover_bg, Some(d::DANGER_SOFT));
        assert_eq!(outline.hover_text, d::DANGER);
    }

    #[test]
    fn active_tones_are_canonical_and_have_distinct_semantics() {
        let tones = [
            Tone::Primary,
            Tone::Secondary,
            Tone::Quiet,
            Tone::Selected,
            Tone::Destructive,
            Tone::DangerOutline,
        ];
        for tone in tones {
            assert_eq!(tone.canonical(), tone);
        }
        // Roles remain intentionally distinct: iris primary, matte neutral,
        // latched iris, filled rose, and quiet rose outline.
        assert_ne!(
            tone_spec(Tone::Primary).rest_bg,
            tone_spec(Tone::Secondary).rest_bg
        );
        assert_ne!(
            tone_spec(Tone::Selected).rest_bg,
            tone_spec(Tone::Primary).rest_bg
        );
        assert_ne!(
            tone_spec(Tone::Destructive).rest_bg,
            tone_spec(Tone::DangerOutline).rest_bg
        );
        assert_ne!(
            tone_spec(Tone::Secondary).rest_bg,
            tone_spec(Tone::Quiet).rest_bg
        );
    }

    #[test]
    fn disabled_tokens_stay_readable_and_do_not_borrow_accent() {
        assert!(contrast_ratio(d::DISABLED, d::DISABLED_FILL) >= 4.5);
        assert!(contrast_ratio(d::DISABLED, d::SELECTED) >= 4.5);
        assert!(contrast_ratio(d::DISABLED, d::PANEL) >= 4.5);
        assert_ne!(d::DISABLED_FILL, d::ACCENT_FILL);
        assert_ne!(d::DISABLED_FILL, d::HOVER);
    }

    #[test]
    fn focus_ring_is_a_crisp_two_pixel_zero_blur_ring() {
        let ring = focus_ring();
        assert_eq!(ring.len(), 1);
        assert_eq!(ring[0].blur_radius, px(0.));
        assert_eq!(ring[0].spread_radius, px(2.));
        assert_eq!(ring[0].offset, point(px(0.), px(0.)));
        assert!(contrast_ratio(d::FOCUS, d::PANEL) >= 3.0);
        assert!(contrast_ratio(d::FOCUS, d::SHELL) >= 3.0);
        assert!(contrast_ratio(d::FOCUS, d::OVERLAY) >= 3.0);
    }
}
