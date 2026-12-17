//! Editor palette derived from the shared [`aero::design`] tokens.
//!
//! Graphite Desk keeps the graph surface calm: a flat `#0C0E13` ground,
//! neutral `#161A23` cards, hairline structure, and kind colour only as data
//! encoding (Function = iris, System = jade, Note = sand).

use gpui::{Hsla, rgb};

use aero::design as d;

use crate::editor::geometry::VisualKind;

/// Resting node-card border (one step above `design::LINE` for card edge
/// definition on the graph ground).
pub const CARD_BORDER: u32 = d::GRAPH_CARD_BORDER;
/// Hovered node-card border. Chosen for > 3:1 contrast against `design::NODE`.
pub const CARD_BORDER_HOVER: u32 = d::GRAPH_CARD_BORDER_HOVER;

/// Node-card corner radius in world units, with a small screen-pixel floor.
pub const CARD_RADIUS_WORLD: f32 = d::GRAPH_CARD_RADIUS_WORLD;
pub const CARD_RADIUS_MIN: f32 = d::GRAPH_CARD_RADIUS_MIN;

/// Kind strip along the left edge of every node card (world units).
pub const KIND_STRIP_WORLD: f32 = d::GRAPH_KIND_STRIP_WORLD;

/// World-unit type sizes and their screen-pixel floors (Graphite Desk).
pub const TITLE_WORLD: f32 = d::GRAPH_TITLE_WORLD;
pub const TITLE_MIN: f32 = d::GRAPH_TITLE_MIN;
pub const TITLE_LINE: f32 = d::GRAPH_TITLE_LINE;
pub const PREVIEW_WORLD: f32 = d::GRAPH_PREVIEW_WORLD;
pub const PREVIEW_MIN: f32 = d::GRAPH_PREVIEW_MIN;
pub const PREVIEW_LINE: f32 = d::GRAPH_PREVIEW_LINE;
pub const META_WORLD: f32 = d::GRAPH_META_WORLD;
pub const META_MIN: f32 = d::GRAPH_META_MIN;
pub const META_LINE: f32 = d::GRAPH_META_LINE;
pub const KIND_WORD_WORLD: f32 = d::GRAPH_KIND_WORD_WORLD;
pub const KIND_WORD_MIN: f32 = d::GRAPH_KIND_WORD_MIN;
pub const IMAGE_TAG_WORLD: f32 = d::GRAPH_IMAGE_TAG_WORLD;
pub const IMAGE_TAG_MIN: f32 = d::GRAPH_IMAGE_TAG_MIN;
pub const BADGE_LETTER_WORLD: f32 = d::GRAPH_BADGE_LETTER_WORLD;
pub const BADGE_LETTER_MIN: f32 = d::GRAPH_BADGE_LETTER_MIN;
pub const BADGE_W_WORLD: f32 = d::GRAPH_BADGE_W_WORLD;
pub const BADGE_H_WORLD: f32 = d::GRAPH_BADGE_H_WORLD;
pub const BADGE_W_MIN: f32 = d::GRAPH_BADGE_W_MIN;
pub const BADGE_H_MIN: f32 = d::GRAPH_BADGE_H_MIN;

/// Detail thresholds: preview/meta below `.72`, meta alone below `.88`.
pub const DETAIL_ZOOM: f32 = d::GRAPH_DETAIL_ZOOM;
pub const META_ZOOM: f32 = d::GRAPH_META_ZOOM;

/// Wire styling in screen pixels.
pub const WIRE_REST_W: f32 = d::GRAPH_WIRE_REST_W;
pub const WIRE_REST_ALPHA: f32 = d::GRAPH_WIRE_REST_ALPHA;
pub const WIRE_HOVER_W: f32 = d::GRAPH_WIRE_HOVER_W;
pub const WIRE_SELECTED_W: f32 = d::GRAPH_WIRE_SELECTED_W;
pub const WIRE_REST_CHEVRON: f32 = d::GRAPH_WIRE_REST_CHEVRON;
pub const WIRE_SELECTED_CHEVRON: f32 = d::GRAPH_WIRE_SELECTED_CHEVRON;
pub const WIRE_TERMINAL_RADIUS: f32 = d::GRAPH_WIRE_TERMINAL_RADIUS;

/// Port styling (screen pixels at 1x zoom): 13px outer diameter, 1.5px ring,
/// 5px output / 4px input contact diameter, 2px active ring and a 4px halo.
pub const PORT_DIAMETER: f32 = d::GRAPH_PORT_DIAMETER;
pub const PORT_RING_W: f32 = d::GRAPH_PORT_RING;
pub const PORT_ACTIVE_RING_W: f32 = d::GRAPH_PORT_ACTIVE_RING;
pub const PORT_HALO: f32 = d::GRAPH_PORT_HALO;
pub const PORT_OUTPUT_DIAMETER: f32 = d::GRAPH_PORT_OUTPUT_DIAMETER;
pub const PORT_INPUT_DIAMETER: f32 = d::GRAPH_PORT_INPUT_DIAMETER;

/// Translucent version of a hex colour.
pub fn alpha(hex: u32, a: f32) -> Hsla {
    Hsla::from(rgb(hex)).opacity(a)
}

#[derive(Clone, Copy, Debug)]
pub struct KindPalette {
    /// Kind marker / wire / port colour (Function iris, System jade, Note sand).
    pub accent: u32,
    /// Soft kind band/badge surface.
    pub soft: u32,
}

pub fn kind_palette(kind: VisualKind) -> KindPalette {
    let (accent, soft) = match kind {
        VisualKind::Function => (d::FUNCTION, d::FUNCTION_SOFT),
        VisualKind::System => (d::SYSTEM, d::SYSTEM_SOFT),
        VisualKind::Note => (d::NOTE, d::NOTE_SOFT),
    };
    KindPalette { accent, soft }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_accents_follow_shared_design_tokens() {
        assert_eq!(kind_palette(VisualKind::Function).accent, d::FUNCTION);
        assert_eq!(kind_palette(VisualKind::System).accent, d::SYSTEM);
        assert_eq!(kind_palette(VisualKind::Note).accent, d::NOTE);
        assert_eq!(kind_palette(VisualKind::Function).soft, d::FUNCTION_SOFT);
        assert_eq!(kind_palette(VisualKind::System).soft, d::SYSTEM_SOFT);
        assert_eq!(kind_palette(VisualKind::Note).soft, d::NOTE_SOFT);
    }

    #[test]
    fn card_hover_border_is_visible_on_node_surface() {
        let ratio = d::contrast_ratio(CARD_BORDER_HOVER, d::NODE);
        assert!(
            ratio > 3.0,
            "hover border {CARD_BORDER_HOVER:#08X} on NODE must exceed 3:1, got {ratio:.2}:1"
        );
        assert!(
            d::contrast_ratio(CARD_BORDER, d::NODE) < ratio,
            "hover border must be a visible step above resting border"
        );
    }

    #[test]
    fn graph_paint_constants_are_shared_with_design() {
        assert_eq!(CARD_BORDER, d::GRAPH_CARD_BORDER);
        assert_eq!(CARD_BORDER_HOVER, d::GRAPH_CARD_BORDER_HOVER);
        assert_eq!(DETAIL_ZOOM, d::GRAPH_DETAIL_ZOOM);
        assert_eq!(META_ZOOM, d::GRAPH_META_ZOOM);
        assert_eq!(PORT_DIAMETER, d::GRAPH_PORT_DIAMETER);
        assert_eq!(PORT_OUTPUT_DIAMETER, 5.0);
        assert_eq!(PORT_INPUT_DIAMETER, 4.0);
        assert_eq!(WIRE_REST_ALPHA, d::GRAPH_WIRE_REST_ALPHA);
    }
}
