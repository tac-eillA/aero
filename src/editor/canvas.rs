//! Low-level painting for the graph surface: a flat graphite ground with a
//! finely spaced dotted grid, understated kind-coloured wires with midpoint
//! direction chevrons, and the ink/marquee overlay.
//!
//! Everything is painted into the `canvas` element that sits underneath the
//! node cards. Coordinates come in as canvas-local pixels; the canvas origin
//! is added when emitting primitives because `Window::paint_*` works in window
//! coordinates.

use gpui::{
    Background, BorderStyle, Bounds, Hsla, Path, PathBuilder, Pixels, Window, fill, point, px, rgb,
    size,
};

use aero::design as d;

use crate::editor::geometry::{Viewport, dist, point_at_fraction, tangent_at_fraction};
use crate::editor::ink::{self, InkPaths};
use crate::editor::theme;

/// A painted wire in canvas-local screen coordinates.
pub struct WireVisual {
    pub points: Vec<(f32, f32)>,
    pub accent: u32,
    pub selected: bool,
    pub hovered: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingState {
    /// Following the cursor without a target.
    Free,
    /// Cursor is over a valid input port; releasing/clicking would connect.
    Snapped,
    /// Cursor is over an input that cannot be connected.
    Invalid,
}

/// The wire currently being drawn from an output port.
pub struct PendingWire {
    pub points: Vec<(f32, f32)>,
    pub state: PendingState,
}

pub struct Scene<'a> {
    pub viewport: &'a Viewport,
    pub wires: &'a [WireVisual],
    pub pending: Option<PendingWire>,
    pub panning: bool,
}

/// Hover preview for the active drawing tool. `local` is canvas-local; the
/// origin is added while painting.
#[derive(Clone, Copy)]
pub struct InkCursor {
    pub local: (f32, f32),
    pub radius: f32,
    pub eraser: bool,
    pub color: u32,
}

/// Transient capture marquee (or precise drag preview) in canvas-local screen
/// coordinates. Painted only in the overlay canvas and never stored in the
/// graph model, so it can never leak into saved graphs or submitted images.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarqueeVisual {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    /// True for an armed marquee waiting for the double-tap; false while the
    /// precise Capture tool is still being dragged.
    pub active: bool,
}

/// Ink painted in the overlay canvas above nodes and wires. `base` holds the
/// cached, already-tessellated paths for committed (or eraser-preview) strokes
/// in window coordinates; `draft` holds the incrementally cached chunks of the
/// stroke currently under the pen.
pub struct InkScene {
    pub base: InkPaths,
    pub draft: InkPaths,
    pub cursor: Option<InkCursor>,
    pub marquee: Option<MarqueeVisual>,
}

/// Grid dot radii and tiers, in screen pixels. Shared with the capture
/// rasterizer so the model-facing crop matches the live surface.
pub const GRID_MINOR_RADIUS: f32 = d::GRAPH_GRID_MINOR_RADIUS;
pub const GRID_MID_RADIUS: f32 = d::GRAPH_GRID_MID_RADIUS;
pub const GRID_MAJOR_RADIUS: f32 = d::GRAPH_GRID_MAJOR_RADIUS;
pub const GRID_MINOR_ALPHA: f32 = d::GRAPH_GRID_MINOR_ALPHA;
pub const GRID_MID_ALPHA: f32 = d::GRAPH_GRID_MID_ALPHA;
pub const GRID_MAJOR_ALPHA: f32 = d::GRAPH_GRID_MAJOR_ALPHA;

/// Paint the freehand ink layer, the transient marquee overlay and the stylus
/// cursor ring into the overlay canvas. Paths in `base`/`draft` are already in
/// window coordinates.
pub fn paint_ink(bounds: Bounds<Pixels>, scene: &InkScene, window: &mut Window) {
    let origin = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
    for item in scene.base.iter() {
        window.paint_path(item.path.clone(), rgb(item.color));
    }
    for item in scene.draft.iter() {
        window.paint_path(item.path.clone(), rgb(item.color));
    }
    if let Some(marquee) = &scene.marquee {
        paint_marquee(bounds, marquee, window);
    }
    if let Some(cursor) = scene.cursor {
        let cx = origin.0 + cursor.local.0;
        let cy = origin.1 + cursor.local.1;
        let radius = cursor.radius.max(1.5);
        if cursor.eraser {
            // Translucent footprint plus a crisp rim so the eraser reads as a
            // soft tool, not as ink that was just drawn.
            if let Some(disc) = ink::disc_path(cx, cy, (radius - 0.8).max(0.5)) {
                window.paint_path(disc, theme::alpha(d::TEXT, 0.10));
            }
            if let Some(ring) = ink::ring_path(cx, cy, radius, 1.5) {
                window.paint_path(ring, theme::alpha(d::TEXT, 0.82));
            }
        } else {
            if let Some(ring) = ink::ring_path(cx, cy, radius + 1.5, 1.1) {
                window.paint_path(ring, theme::alpha(cursor.color, 0.90));
            }
            if let Some(dot) = ink::disc_path(cx, cy, 1.3) {
                window.paint_path(dot, theme::alpha(d::TEXT, 0.85));
            }
        }
    }
}

fn fill_screen_rect(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    color: impl Into<Background>,
    window: &mut Window,
) {
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    window.paint_quad(fill(
        Bounds::new(point(px(x0), px(y0)), size(px(x1 - x0), px(y1 - y0))),
        color,
    ));
}

/// Paint the capture marquee: a restrained iris rim and fill, a dark scrim
/// outside the selection, and four crisp corner brackets. No bloom or glow.
fn paint_marquee(bounds: Bounds<Pixels>, marquee: &MarqueeVisual, window: &mut Window) {
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let x0 = (ox + marquee.left).clamp(ox, ox + width);
    let y0 = (oy + marquee.top).clamp(oy, oy + height);
    let x1 = (ox + marquee.right).clamp(ox, ox + width);
    let y1 = (oy + marquee.bottom).clamp(oy, oy + height);
    if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
        return;
    }
    let active = marquee.active;

    // Outside scrim (four bands, leaving the region itself clear).
    let dim = theme::alpha(d::ROOT, if active { 0.22 } else { 0.16 });
    fill_screen_rect(ox, oy, ox + width, y0, dim, window);
    fill_screen_rect(ox, y1, ox + width, oy + height, dim, window);
    fill_screen_rect(ox, y0, x0, y1, dim, window);
    fill_screen_rect(x1, y0, ox + width, y1, dim, window);

    // Iris tint inside the capture area so the region reads as selected.
    fill_screen_rect(
        x0,
        y0,
        x1,
        y1,
        theme::alpha(d::ACCENT, if active { 0.08 } else { 0.05 }),
        window,
    );

    // 1.5px iris rim.
    let rim = theme::alpha(d::ACCENT, if active { 1.0 } else { 0.72 });
    let border = 1.5_f32;
    fill_screen_rect(x0, y0, x1, y0 + border, rim, window);
    fill_screen_rect(x0, y1 - border, x1, y1, rim, window);
    fill_screen_rect(x0, y0 + border, x0 + border, y1 - border, rim, window);
    fill_screen_rect(x1 - border, y0 + border, x1, y1 - border, rim, window);

    // Four 8px x 2px corner brackets, drawn inside the rim.
    let arm = 8.0_f32;
    let t = 2.0_f32;
    let bracket = theme::alpha(d::ACCENT, if active { 1.0 } else { 0.80 });
    // Top-left, top-right, bottom-left, bottom-right.
    fill_screen_rect(x0, y0, x0 + arm, y0 + t, bracket, window);
    fill_screen_rect(x0, y0, x0 + t, y0 + arm, bracket, window);

    fill_screen_rect(x1 - arm, y0, x1, y0 + t, bracket, window);
    fill_screen_rect(x1 - t, y0, x1, y0 + arm, bracket, window);

    fill_screen_rect(x0, y1 - t, x0 + arm, y1, bracket, window);
    fill_screen_rect(x0, y1 - arm, x0 + t, y1, bracket, window);

    fill_screen_rect(x1 - arm, y1 - t, x1, y1, bracket, window);
    fill_screen_rect(x1 - t, y1 - arm, x1, y1, bracket, window);
}

/// Paint the whole graph surface into the given canvas bounds.
pub fn paint(bounds: Bounds<Pixels>, scene: &Scene, window: &mut Window) {
    let origin = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 0.0 || height <= 0.0 {
        return;
    }

    paint_background(bounds, window);
    paint_grid(origin, width, height, scene.viewport, window);

    for wire in scene.wires {
        paint_wire(
            origin,
            &wire.points,
            wire.accent,
            wire.selected,
            wire.hovered,
            window,
        );
    }

    if let Some(pending) = &scene.pending {
        paint_pending(origin, pending, window);
    }

    // Iris frame while panning the surface.
    if scene.panning {
        window.paint_quad(gpui::outline(
            bounds,
            theme::alpha(d::ACCENT, 0.55),
            BorderStyle::Solid,
        ));
    }
}

fn paint_background(bounds: Bounds<Pixels>, window: &mut Window) {
    // One calm, flat graphite ground.
    window.paint_quad(fill(bounds, rgb(d::GRAPH)));
}

fn paint_dot(sx: f32, sy: f32, radius: f32, color: Hsla, window: &mut Window) {
    window.paint_quad(gpui::quad(
        Bounds::new(
            point(px(sx - radius), px(sy - radius)),
            size(px(radius * 2.0), px(radius * 2.0)),
        ),
        px(radius),
        color,
        px(0.0),
        gpui::transparent_black(),
        BorderStyle::Solid,
    ));
}

/// Dotted grid in world space. The cell doubles when zoomed far out so dots
/// never crowd into noise. Minor dots sit at 18% tertiary ink, every second
/// intersection at 30%, and every fourth at 46% — never dominating the cards.
fn paint_grid(
    origin: (f32, f32),
    width: f32,
    height: f32,
    viewport: &Viewport,
    window: &mut Window,
) {
    let zoom = viewport.zoom;
    let mut cell = 26.0_f32;
    let mut stride = 1_i64;
    while cell * zoom < 15.0 && stride < 16 {
        cell *= 2.0;
        stride *= 2;
    }

    let world_left = -viewport.pan_x / zoom;
    let world_top = -viewport.pan_y / zoom;
    let world_right = (width - viewport.pan_x) / zoom;
    let world_bottom = (height - viewport.pan_y) / zoom;

    let i0 = (world_left / cell).floor() as i64 - 1;
    let i1 = (world_right / cell).ceil() as i64 + 1;
    let j0 = (world_top / cell).floor() as i64 - 1;
    let j1 = (world_bottom / cell).ceil() as i64 + 1;

    // Cap the absolute dot count as a final safety net for extreme viewports.
    if (i1 - i0) * (j1 - j0) > 24_000 {
        return;
    }

    let minor = theme::alpha(d::TERTIARY, GRID_MINOR_ALPHA);
    let mid = theme::alpha(d::TERTIARY, GRID_MID_ALPHA);
    let major = theme::alpha(d::TERTIARY, GRID_MAJOR_ALPHA);

    for i in i0..=i1 {
        let sx = origin.0 + (i as f32 * cell) * zoom + viewport.pan_x;
        for j in j0..=j1 {
            let sy = origin.1 + (j as f32 * cell) * zoom + viewport.pan_y;
            let is_major = (i % (4 * stride)) == 0 && (j % (4 * stride)) == 0;
            let is_mid = (i % (2 * stride)) == 0 && (j % (2 * stride)) == 0;
            if is_major {
                paint_dot(sx, sy, GRID_MAJOR_RADIUS, major, window);
            } else if is_mid {
                paint_dot(sx, sy, GRID_MID_RADIUS, mid, window);
            } else {
                paint_dot(sx, sy, GRID_MINOR_RADIUS, minor, window);
            }
        }
    }
}

/// Build a filled ribbon polygon around a sampled centre line. `half` is the
/// half width and `offset` nudges the ribbon.
fn ribbon_path(points: &[(f32, f32)], half: f32, offset: (f32, f32)) -> Option<Path<Pixels>> {
    if points.len() < 2 {
        return None;
    }
    let n = points.len();
    let mut left = Vec::with_capacity(n);
    let mut right = Vec::with_capacity(n);
    let mut last_normal = (0.0_f32, 1.0_f32);
    for i in 0..n {
        let prev = points[i.saturating_sub(1)];
        let next = points[(i + 1).min(n - 1)];
        let dx = next.0 - prev.0;
        let dy = next.1 - prev.1;
        let len = (dx * dx + dy * dy).sqrt();
        let normal = if len > 1e-4 {
            let nrm = (-dy / len, dx / len);
            last_normal = nrm;
            nrm
        } else {
            last_normal
        };
        let p = points[i];
        left.push((
            p.0 + offset.0 + normal.0 * half,
            p.1 + offset.1 + normal.1 * half,
        ));
        right.push((
            p.0 + offset.0 - normal.0 * half,
            p.1 + offset.1 - normal.1 * half,
        ));
    }

    let mut builder = PathBuilder::fill();
    builder.move_to(point(px(left[0].0), px(left[0].1)));
    for p in left.iter().skip(1) {
        builder.line_to(point(px(p.0), px(p.1)));
    }
    for p in right.iter().rev() {
        builder.line_to(point(px(p.0), px(p.1)));
    }
    builder.close();
    builder.build().ok()
}

fn paint_ribbon(
    points: &[(f32, f32)],
    half: f32,
    offset: (f32, f32),
    color: impl Into<Background>,
    window: &mut Window,
) {
    if let Some(path) = ribbon_path(points, half, offset) {
        window.paint_path(path, color);
    }
}

fn polyline_length(points: &[(f32, f32)]) -> f32 {
    points.windows(2).map(|w| dist(w[0], w[1])).sum()
}

/// Paint a flat direction chevron centered at the given fraction of the wire.
fn paint_arrow(
    points: &[(f32, f32)],
    fraction: f32,
    size_px: f32,
    color: impl Into<Background> + Copy,
    window: &mut Window,
) {
    if polyline_length(points) < size_px * 4.5 {
        return;
    }
    let center = point_at_fraction(points, fraction);
    let tan = tangent_at_fraction(points, fraction);
    let nrm = (-tan.1, tan.0);
    let tip = (
        center.0 + tan.0 * size_px * 0.55,
        center.1 + tan.1 * size_px * 0.55,
    );
    let back = (
        center.0 - tan.0 * size_px * 0.55,
        center.1 - tan.1 * size_px * 0.55,
    );
    let wing_a = (
        back.0 + nrm.0 * size_px * 0.68,
        back.1 + nrm.1 * size_px * 0.68,
    );
    let wing_b = (
        back.0 - nrm.0 * size_px * 0.68,
        back.1 - nrm.1 * size_px * 0.68,
    );
    let half = (size_px * 0.19).clamp(1.0, 1.9);
    paint_ribbon(&[tip, wing_a], half, (0.0, 0.0), color, window);
    paint_ribbon(&[tip, wing_b], half, (0.0, 0.0), color, window);
}

fn paint_wire(
    origin: (f32, f32),
    points: &[(f32, f32)],
    accent: u32,
    selected: bool,
    hovered: bool,
    window: &mut Window,
) {
    if points.len() < 2 {
        return;
    }
    let pts: Vec<(f32, f32)> = points
        .iter()
        .map(|p| (p.0 + origin.0, p.1 + origin.1))
        .collect();

    // Flat bezier strokes: rest 1.75px kind colour at 72%, hover 2px at full
    // strength, selected 2.25px iris with a larger chevron and terminal dots.
    let (color, width_px, chevron_px, alpha) = if selected {
        (
            d::ACCENT,
            theme::WIRE_SELECTED_W,
            theme::WIRE_SELECTED_CHEVRON,
            1.0,
        )
    } else if hovered {
        (accent, theme::WIRE_HOVER_W, theme::WIRE_REST_CHEVRON, 1.0)
    } else {
        (
            accent,
            theme::WIRE_REST_W,
            theme::WIRE_REST_CHEVRON,
            theme::WIRE_REST_ALPHA,
        )
    };
    let stroke = theme::alpha(color, alpha);
    paint_ribbon(&pts, width_px * 0.5, (0.0, 0.0), stroke, window);
    paint_arrow(&pts, 0.5, chevron_px, stroke, window);

    if selected {
        // 6px iris terminal dots mark the selected connection.
        for p in [pts[0], pts[pts.len() - 1]] {
            paint_dot(
                p.0,
                p.1,
                theme::WIRE_TERMINAL_RADIUS,
                theme::alpha(color, 1.0),
                window,
            );
        }
    }
}

/// Split a polyline into dashes of `dash` on / `gap` off (screen pixels).
fn dash_polyline(points: &[(f32, f32)], dash: f32, gap: f32) -> Vec<Vec<(f32, f32)>> {
    let mut out = Vec::new();
    if points.len() < 2 {
        return out;
    }
    let mut current: Vec<(f32, f32)> = Vec::new();
    let mut drawing = true;
    let mut remaining = dash;

    let push_point = |cur: &mut Vec<(f32, f32)>, p: (f32, f32)| {
        if let Some(last) = cur.last()
            && dist(*last, p) < 0.01
        {
            return;
        }
        cur.push(p);
    };

    push_point(&mut current, points[0]);
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let seg = dist(a, b);
        if seg < 1e-4 {
            continue;
        }
        let mut consumed = 0.0_f32;
        while consumed < seg {
            let step = remaining.min(seg - consumed);
            let t = (consumed + step) / seg;
            let p = (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
            if drawing {
                push_point(&mut current, p);
            }
            consumed += step;
            remaining -= step;
            if remaining <= 1e-3 {
                if drawing {
                    if current.len() >= 2 {
                        out.push(std::mem::take(&mut current));
                    } else {
                        current.clear();
                    }
                }
                drawing = !drawing;
                remaining = if drawing { dash } else { gap };
                if drawing {
                    current.push(p);
                }
            }
        }
    }
    if drawing && current.len() >= 2 {
        out.push(current);
    }
    out
}

fn paint_pending(origin: (f32, f32), pending: &PendingWire, window: &mut Window) {
    if pending.points.len() < 2 {
        return;
    }
    let pts: Vec<(f32, f32)> = pending
        .points
        .iter()
        .map(|p| (p.0 + origin.0, p.1 + origin.1))
        .collect();

    // Pending wires are iris (danger when invalid): snapped is a solid 2px
    // cable, free/invalid are 2px dashed. No glow or tube highlight.
    let (color, dash) = match pending.state {
        PendingState::Snapped => (d::ACCENT, false),
        PendingState::Free => (d::ACCENT, true),
        PendingState::Invalid => (d::DANGER, true),
    };
    let half = 1.0_f32;

    if !dash {
        paint_ribbon(&pts, half, (0.0, 0.0), theme::alpha(color, 1.0), window);
        paint_arrow(&pts, 0.82, 9.0, theme::alpha(color, 1.0), window);
        return;
    }

    let segments = dash_polyline(&pts, 9.0, 6.0);
    for seg in &segments {
        paint_ribbon(seg, half, (0.0, 0.0), theme::alpha(color, 0.96), window);
    }

    // End marker: arrow tip at the free cursor end, or an error cross for an
    // invalid port target.
    let end = pts[pts.len() - 1];
    let tan = tangent_at_fraction(&pts, 0.999);
    let nrm = (-tan.1, tan.0);
    if pending.state == PendingState::Invalid {
        let s = 4.6_f32;
        // Danger ring with a cross on a neutral bead.
        window.paint_quad(gpui::quad(
            Bounds::new(
                point(px(end.0 - 8.5), px(end.1 - 8.5)),
                size(px(17.0), px(17.0)),
            ),
            px(8.5),
            theme::alpha(d::OVERLAY, 0.96),
            px(1.5),
            theme::alpha(color, 1.0),
            BorderStyle::Solid,
        ));
        let cross_a = (
            end.0 + nrm.0 * s * 0.5 + tan.0 * s * 0.5,
            end.1 + nrm.1 * s * 0.5 + tan.1 * s * 0.5,
        );
        let cross_b = (
            end.0 - nrm.0 * s * 0.5 - tan.0 * s * 0.5,
            end.1 - nrm.1 * s * 0.5 - tan.1 * s * 0.5,
        );
        let cross_c = (
            end.0 - nrm.0 * s * 0.5 + tan.0 * s * 0.5,
            end.1 - nrm.1 * s * 0.5 + tan.1 * s * 0.5,
        );
        let cross_d = (
            end.0 + nrm.0 * s * 0.5 - tan.0 * s * 0.5,
            end.1 + nrm.1 * s * 0.5 - tan.1 * s * 0.5,
        );
        let cross = theme::alpha(color, 1.0);
        paint_ribbon(&[cross_a, cross_b], 0.9, (0.0, 0.0), cross, window);
        paint_ribbon(&[cross_c, cross_d], 0.9, (0.0, 0.0), cross, window);
    } else {
        // Arrow head pointing towards the cursor.
        let tip = (end.0 + tan.0 * 5.5, end.1 + tan.1 * 5.5);
        let back = (end.0 - tan.0 * 4.5, end.1 - tan.1 * 4.5);
        let w1 = (back.0 + nrm.0 * 5.2, back.1 + nrm.1 * 5.2);
        let w2 = (back.0 - nrm.0 * 5.2, back.1 - nrm.1 * 5.2);
        let head = theme::alpha(color, 0.96);
        paint_ribbon(&[tip, w1], half, (0.0, 0.0), head, window);
        paint_ribbon(&[tip, w2], half, (0.0, 0.0), head, window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dash_split_covers_line() {
        let pts = vec![(0.0, 0.0), (100.0, 0.0)];
        let dashes = dash_polyline(&pts, 10.0, 5.0);
        assert!(dashes.len() >= 5);
        for d in &dashes {
            assert!(d.len() >= 2);
        }
        // First dash starts at the origin and is ~10px long.
        assert!(dist(dashes[0][0], (0.0, 0.0)) < 0.01);
        let len: f32 = polyline_length(&dashes[0]);
        assert!((len - 10.0).abs() < 0.6, "len={len}");
    }

    #[test]
    fn ribbon_path_builds() {
        let pts = vec![(0.0, 0.0), (20.0, 4.0), (40.0, 20.0)];
        assert!(ribbon_path(&pts, 2.0, (0.0, 0.0)).is_some());
        assert!(ribbon_path(&pts[..1], 2.0, (0.0, 0.0)).is_none());
    }

    #[test]
    fn grid_dots_are_fine_and_below_card_emphasis() {
        const {
            assert!(GRID_MINOR_RADIUS < GRID_MID_RADIUS);
            assert!(GRID_MID_RADIUS < GRID_MAJOR_RADIUS);
            assert!(GRID_MINOR_ALPHA < GRID_MID_ALPHA);
            assert!(GRID_MID_ALPHA < GRID_MAJOR_ALPHA);
        }
        // The brightest dot over the ground stays under 3:1 (decorative).
        let ground = d::alpha_over(d::TERTIARY, d::GRAPH, GRID_MAJOR_ALPHA);
        assert!(d::contrast_ratio(ground, d::GRAPH) < 3.0);
    }

    #[test]
    fn wire_styles_are_flat_and_hierarchy_is_ordered() {
        const {
            assert!(theme::WIRE_REST_W < theme::WIRE_HOVER_W);
            assert!(theme::WIRE_HOVER_W < theme::WIRE_SELECTED_W);
            assert!(theme::WIRE_REST_CHEVRON < theme::WIRE_SELECTED_CHEVRON);
            assert!(theme::WIRE_REST_ALPHA < 1.0);
        }
        // Rest wire colour on the graphite ground stays readable (3:1+).
        for kind in [d::FUNCTION, d::SYSTEM, d::NOTE] {
            let blended = d::alpha_over(kind, d::GRAPH, theme::WIRE_REST_ALPHA);
            let ratio = d::contrast_ratio(blended, d::GRAPH);
            assert!(
                ratio >= 3.0,
                "kind wire {kind:#08X} on ground is only {ratio:.2}:1"
            );
        }
    }
}
