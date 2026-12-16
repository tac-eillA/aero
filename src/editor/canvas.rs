//! Low-level painting for the graph surface: deep petrol background with a
//! subtle dotted grid and glossy, smooth curved wires.
//!
//! Everything is painted into the `canvas` element that sits underneath the
//! node cards. Coordinates come in as canvas-local pixels; the canvas origin
//! is added when emitting primitives because `Window::paint_*` works in window
//! coordinates.

use gpui::{
    Background, BorderStyle, Bounds, Path, PathBuilder, Pixels, Window, fill, linear_color_stop,
    linear_gradient, point, px, rgb, size,
};

use crate::editor::geometry::{Viewport, dist, point_at_fraction, tangent_at_fraction};
use crate::editor::ink::{self, InkPaths};
use crate::editor::theme;
use crate::skin;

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
    pub accent: u32,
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
                window.paint_path(disc, theme::alpha(skin::PAPER, 0.10));
            }
            if let Some(ring) = ink::ring_path(cx, cy, radius, 1.5) {
                window.paint_path(ring, theme::alpha(skin::PAPER, 0.82));
            }
        } else {
            if let Some(ring) = ink::ring_path(cx, cy, radius + 1.5, 1.1) {
                window.paint_path(ring, theme::alpha(theme::tint(cursor.color, 0.45), 0.85));
            }
            if let Some(dot) = ink::disc_path(cx, cy, 1.3) {
                window.paint_path(dot, theme::alpha(skin::PAPER, 0.85));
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

/// Paint the signature capture marquee: subtle dimming outside the rectangle,
/// a light cyan tint inside, a bright refractive rim and unmistakable corner
/// brackets. Uses only shared skin colors and translucent fills (no opaque
/// light panels), so the dark petrol graph stays legible.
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

    // Subtle outside dimming (four bands, leaving the region itself clear).
    let dim = theme::alpha(skin::DEEP, if active { 0.34 } else { 0.18 });
    fill_screen_rect(ox, oy, ox + width, y0, dim, window);
    fill_screen_rect(ox, y1, ox + width, oy + height, dim, window);
    fill_screen_rect(ox, y0, x0, y1, dim, window);
    fill_screen_rect(x1, y0, ox + width, y1, dim, window);

    // Light tint inside the capture area so the region reads as selected.
    fill_screen_rect(
        x0,
        y0,
        x1,
        y1,
        theme::alpha(skin::AQUA, if active { 0.09 } else { 0.055 }),
        window,
    );

    // Soft outer glow + crisp cyan rim.
    let rim = theme::alpha(
        theme::tint(skin::AQUA, 0.30),
        if active { 0.98 } else { 0.72 },
    );
    if active {
        let glow = theme::alpha(skin::AQUA, 0.22);
        fill_screen_rect(x0 - 5.0, y0 - 5.0, x1 + 5.0, y0, glow, window);
        fill_screen_rect(x0 - 5.0, y1, x1 + 5.0, y1 + 5.0, glow, window);
        fill_screen_rect(x0 - 5.0, y0, x0, y1, glow, window);
        fill_screen_rect(x1, y0, x1 + 5.0, y1, glow, window);
    }
    let border = if active { 2.0 } else { 1.5 };
    fill_screen_rect(x0, y0, x1, y0 + border, rim, window);
    fill_screen_rect(x0, y1 - border, x1, y1, rim, window);
    fill_screen_rect(x0, y0 + border, x0 + border, y1 - border, rim, window);
    fill_screen_rect(x1 - border, y0 + border, x1, y1 - border, rim, window);

    // Corner brackets: thick bright cyan L-shapes, the unmistakable marquee
    // cue. Slightly inset so they sit cleanly on the rim.
    let arm = ((x1 - x0).min(y1 - y0) * 0.22).clamp(10.0, 22.0);
    let t = if active { 3.5 } else { 2.5 };
    let bracket = theme::alpha(theme::tint(skin::AQUA, 0.45), 0.99);
    let bracket_glow = theme::alpha(skin::AQUA, 0.26);
    let corners = [
        (x0, y0, 1.0_f32, 1.0_f32),
        (x1, y0, -1.0_f32, 1.0_f32),
        (x0, y1, 1.0_f32, -1.0_f32),
        (x1, y1, -1.0_f32, -1.0_f32),
    ];
    for (cx, cy, sx, sy) in corners {
        let hx0 = if sx > 0.0 { cx } else { cx - arm };
        let hx1 = if sx > 0.0 { cx + arm } else { cx };
        let vy0 = if sy > 0.0 { cy } else { cy - arm };
        let vy1 = if sy > 0.0 { cy + arm } else { cy };
        // Glow behind each bracket arm.
        fill_screen_rect(
            hx0 - 2.0,
            if sy > 0.0 { cy - 2.0 } else { cy - t },
            hx1 + 2.0,
            if sy > 0.0 { cy + t } else { cy + 2.0 },
            bracket_glow,
            window,
        );
        fill_screen_rect(
            if sx > 0.0 { cx - 2.0 } else { cx - t },
            vy0 - 2.0,
            if sx > 0.0 { cx + t } else { cx + 2.0 },
            vy1 + 2.0,
            bracket_glow,
            window,
        );
        // Bright bracket bars.
        fill_screen_rect(
            hx0,
            if sy > 0.0 { cy } else { cy - t },
            hx1,
            if sy > 0.0 { cy + t } else { cy },
            bracket,
            window,
        );
        fill_screen_rect(
            if sx > 0.0 { cx } else { cx - t },
            vy0,
            if sx > 0.0 { cx + t } else { cx },
            vy1,
            bracket,
            window,
        );
    }

    // Small centre ticks reinforce the midpoint when the region is large.
    if active && (x1 - x0) > 90.0 && (y1 - y0) > 90.0 {
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        let tick = theme::alpha(theme::tint(skin::AQUA, 0.20), 0.55);
        fill_screen_rect(cx - 5.0, cy - 0.75, cx + 5.0, cy + 0.75, tick, window);
        fill_screen_rect(cx - 0.75, cy - 5.0, cx + 0.75, cy + 5.0, tick, window);
    }
}

/// Paint the whole graph surface into the given canvas bounds.
pub fn paint(bounds: Bounds<Pixels>, scene: &Scene, window: &mut Window) {
    let origin = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 0.0 || height <= 0.0 {
        return;
    }

    paint_background(bounds, width, height, window);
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

    // Crisp inner edge so the surface reads as a recessed instrument well.
    if scene.panning {
        window.paint_quad(gpui::outline(
            bounds,
            theme::alpha(skin::AQUA, 0.35),
            BorderStyle::Solid,
        ));
    }
}

fn paint_background(bounds: Bounds<Pixels>, width: f32, height: f32, window: &mut Window) {
    // Deep petrol base with a soft top-to-bottom falloff.
    window.paint_quad(fill(
        bounds,
        theme::vgrad(
            gpui::rgb(theme::surface_top()),
            gpui::rgb(theme::surface_bottom()),
        ),
    ));

    // Cool light sheen across the top third.
    let sheen_h = height * 0.42;
    window.paint_quad(fill(
        Bounds::new(bounds.origin, size(px(width), px(sheen_h))),
        linear_gradient(
            180.0,
            linear_color_stop(theme::alpha(theme::tint(skin::AQUA, 0.55), 0.07), 0.0),
            linear_color_stop(theme::alpha(theme::tint(skin::AQUA, 0.55), 0.0), 1.0),
        ),
    ));

    // Grounding shadow at the bottom.
    let bottom_h = height * 0.36;
    window.paint_quad(fill(
        Bounds::new(
            point(bounds.origin.x, bounds.origin.y + px(height - bottom_h)),
            size(px(width), px(bottom_h)),
        ),
        linear_gradient(
            180.0,
            linear_color_stop(theme::alpha(0x000000, 0.0), 0.0),
            linear_color_stop(theme::alpha(0x000000, 0.32), 1.0),
        ),
    ));

    // Vignette bars along the edges for depth.
    let edge_w = 22.0_f32.min(width * 0.08);
    window.paint_quad(fill(
        Bounds::new(bounds.origin, size(px(edge_w), px(height))),
        linear_gradient(
            90.0,
            linear_color_stop(theme::alpha(0x000000, 0.26), 0.0),
            linear_color_stop(theme::alpha(0x000000, 0.0), 1.0),
        ),
    ));
    window.paint_quad(fill(
        Bounds::new(
            point(bounds.origin.x + px(width - edge_w), bounds.origin.y),
            size(px(edge_w), px(height)),
        ),
        linear_gradient(
            90.0,
            linear_color_stop(theme::alpha(0x000000, 0.0), 0.0),
            linear_color_stop(theme::alpha(0x000000, 0.26), 1.0),
        ),
    ));
    let edge_h = 16.0_f32.min(height * 0.06);
    window.paint_quad(fill(
        Bounds::new(bounds.origin, size(px(width), px(edge_h))),
        linear_gradient(
            180.0,
            linear_color_stop(theme::alpha(0x000000, 0.24), 0.0),
            linear_color_stop(theme::alpha(0x000000, 0.0), 1.0),
        ),
    ));
}

/// Dotted grid in world space. The cell doubles when zoomed far out so dots
/// never crowd into noise; every fourth intersection gets a brighter aqua dot
/// to give the surface an instrument-grid cadence.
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

    let minor = theme::alpha(skin::MUTED, 0.16);
    let major = theme::alpha(skin::AQUA, 0.34);

    for i in i0..=i1 {
        let sx = origin.0 + (i as f32 * cell) * zoom + viewport.pan_x;
        for j in j0..=j1 {
            let sy = origin.1 + (j as f32 * cell) * zoom + viewport.pan_y;
            let is_major = (i % (4 * stride)) == 0 && (j % (4 * stride)) == 0;
            let is_mid = (i % (2 * stride)) == 0 && (j % (2 * stride)) == 0;
            if is_major {
                let r = px(1.9);
                window.paint_quad(gpui::quad(
                    Bounds::new(point(px(sx - 1.9), px(sy - 1.9)), size(px(3.8), px(3.8))),
                    r,
                    major,
                    px(0.0),
                    gpui::transparent_black(),
                    BorderStyle::Solid,
                ));
            } else if is_mid {
                window.paint_quad(gpui::quad(
                    Bounds::new(point(px(sx - 1.5), px(sy - 1.5)), size(px(3.0), px(3.0))),
                    px(1.5),
                    theme::alpha(skin::MUTED, 0.24),
                    px(0.0),
                    gpui::transparent_black(),
                    BorderStyle::Solid,
                ));
            } else {
                let d = 2.2_f32;
                window.paint_quad(gpui::quad(
                    Bounds::new(
                        point(px(sx - d * 0.5), px(sy - d * 0.5)),
                        size(px(d), px(d)),
                    ),
                    px(d * 0.5),
                    minor,
                    px(0.0),
                    gpui::transparent_black(),
                    BorderStyle::Solid,
                ));
            }
        }
    }
}

/// Build a filled ribbon polygon around a sampled centre line. `half` is the
/// half width and `offset` nudges the ribbon (used for drop shadows/highlights).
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

/// Paint a glossy arrow head (two short strokes forming a chevron) centered at
/// the given fraction of the wire.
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

    let (glow_w, shadow_w, main_w, core, glow_a) = if selected {
        (
            15.0_f32,
            4.8_f32,
            3.6_f32,
            theme::tint(accent, 0.55),
            0.30_f32,
        )
    } else if hovered {
        (
            11.0_f32,
            4.2_f32,
            3.0_f32,
            theme::tint(accent, 0.28),
            0.20_f32,
        )
    } else {
        (6.0_f32, 3.4_f32, 2.3_f32, accent, 0.08_f32)
    };

    // Soft outer glow.
    paint_ribbon(
        &pts,
        glow_w * 0.5,
        (0.0, 0.0),
        theme::alpha(accent, glow_a),
        window,
    );
    if selected {
        paint_ribbon(
            &pts,
            glow_w * 0.34,
            (0.0, 0.0),
            theme::alpha(accent, 0.20),
            window,
        );
    }
    // Dark under-stroke for separation from the petrol grid.
    paint_ribbon(
        &pts,
        shadow_w * 0.5,
        (0.0, 1.7),
        theme::alpha(0x000000, 0.5),
        window,
    );
    // Core.
    paint_ribbon(
        &pts,
        main_w * 0.5,
        (0.0, 0.0),
        theme::alpha(core, 0.96),
        window,
    );
    // Glossy top highlight, like a rounded glass tube.
    paint_ribbon(
        &pts,
        (main_w * 0.17).max(0.75),
        (-0.2, -0.55),
        theme::alpha(theme::tint(core, 0.75), if selected { 0.8 } else { 0.5 }),
        window,
    );
    // Direction chevron.
    let arrow_color = theme::alpha(theme::tint(core, if selected { 0.5 } else { 0.15 }), 0.98);
    paint_arrow(
        &pts,
        0.5,
        if selected {
            11.0
        } else if hovered {
            9.5
        } else {
            8.5
        },
        arrow_color,
        window,
    );

    if selected {
        // Bright terminal beads mark the selected connection.
        for p in [pts[0], pts[pts.len() - 1]] {
            window.paint_quad(gpui::quad(
                Bounds::new(point(px(p.0 - 3.6), px(p.1 - 3.6)), size(px(7.2), px(7.2))),
                px(3.6),
                theme::alpha(theme::tint(core, 0.7), 0.95),
                px(0.0),
                gpui::transparent_black(),
                BorderStyle::Solid,
            ));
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

    let (color, dash) = match pending.state {
        PendingState::Snapped => (pending.accent, false),
        PendingState::Free => (pending.accent, true),
        PendingState::Invalid => (theme::DANGER, true),
    };

    if !dash {
        // Ready-to-connect: solid glowing cable.
        paint_ribbon(&pts, 6.0, (0.0, 0.0), theme::alpha(color, 0.24), window);
        paint_ribbon(&pts, 1.9, (0.0, 1.8), theme::alpha(0x000000, 0.5), window);
        paint_ribbon(
            &pts,
            1.6,
            (0.0, 0.0),
            theme::alpha(theme::tint(color, 0.25), 0.98),
            window,
        );
        paint_ribbon(
            &pts,
            0.7,
            (-0.2, -0.5),
            theme::alpha(0xFFFFFF, 0.55),
            window,
        );
        paint_arrow(
            &pts,
            0.82,
            10.0,
            theme::alpha(theme::tint(color, 0.45), 0.98),
            window,
        );
        return;
    }

    let segments = dash_polyline(&pts, 9.0, 6.0);
    for seg in &segments {
        paint_ribbon(seg, 4.6, (0.0, 0.0), theme::alpha(color, 0.16), window);
        paint_ribbon(seg, 1.8, (0.0, 1.4), theme::alpha(0x000000, 0.45), window);
        paint_ribbon(
            seg,
            1.45,
            (0.0, 0.0),
            theme::alpha(theme::tint(color, 0.15), 0.96),
            window,
        );
    }

    // End marker: arrow tip at the free cursor end, or an error cross for an
    // invalid port target.
    let end = pts[pts.len() - 1];
    let tan = tangent_at_fraction(&pts, 0.999);
    let nrm = (-tan.1, tan.0);
    if pending.state == PendingState::Invalid {
        let s = 4.6_f32;
        // Red "no entry" bead with a cross.
        window.paint_quad(gpui::quad(
            Bounds::new(
                point(px(end.0 - 8.5), px(end.1 - 8.5)),
                size(px(17.0), px(17.0)),
            ),
            px(8.5),
            theme::alpha(0x000000, 0.55),
            px(1.5),
            theme::alpha(color, 0.95),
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
        paint_ribbon(
            &[cross_a, cross_b],
            1.4,
            (0.0, 0.0),
            theme::alpha(0xFFFFFF, 0.95),
            window,
        );
        paint_ribbon(
            &[cross_c, cross_d],
            1.4,
            (0.0, 0.0),
            theme::alpha(0xFFFFFF, 0.95),
            window,
        );
    } else {
        // Arrow head pointing towards the cursor.
        let tip = (end.0 + tan.0 * 5.5, end.1 + tan.1 * 5.5);
        let back = (end.0 - tan.0 * 4.5, end.1 - tan.1 * 4.5);
        let w1 = (back.0 + nrm.0 * 5.2, back.1 + nrm.1 * 5.2);
        let w2 = (back.0 - nrm.0 * 5.2, back.1 - nrm.1 * 5.2);
        let head = theme::alpha(theme::tint(color, 0.2), 0.96);
        paint_ribbon(&[tip, w1], 1.55, (0.0, 0.0), head, window);
        paint_ribbon(&[tip, w2], 1.55, (0.0, 0.0), head, window);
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
}
