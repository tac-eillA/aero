//! Pure geometry for the visual graph editor.
//!
//! Everything in this module is independent from GPUI's layout system so the
//! viewport transform, node card metrics, wire curves and hit testing can be
//! unit tested in isolation.

/// Width of a node card in world units.
pub const NODE_W: f32 = 236.0;
/// Height of the glossy header strip on every card, in world units.
pub const HEADER_H: f32 = 30.0;
/// Card heights per visual kind (world units).
pub const FUNCTION_H: f32 = 118.0;
pub const SYSTEM_H: f32 = 108.0;
pub const NOTE_H: f32 = 128.0;

pub const MIN_ZOOM: f32 = 0.4;
pub const MAX_ZOOM: f32 = 1.8;
pub const DEFAULT_ZOOM: f32 = 1.0;

/// Visible port radius (world units).
pub const PORT_R: f32 = 6.5;

/// Distance in screen pixels under which a click counts as hitting a wire.
pub const WIRE_HIT_PX: f32 = 8.0;

/// Visible jack radius in screen pixels for a given zoom. Jacks never shrink
/// below 5.4px so they stay visible and clickable on a fitted starter graph.
pub fn port_visual_radius(zoom: f32) -> f32 {
    (PORT_R * zoom).max(5.4)
}

/// Comfortable click target radius (screen pixels) for a jack.
pub fn port_hit_radius(zoom: f32) -> f32 {
    (port_visual_radius(zoom) + 5.5).max(12.0)
}

/// Visible graph kinds, mirrored from the persistence model so rendering never
/// depends on model internals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VisualKind {
    Function,
    System,
    Note,
}

impl VisualKind {
    pub fn card_height(self) -> f32 {
        match self {
            VisualKind::Function => FUNCTION_H,
            VisualKind::System => SYSTEM_H,
            VisualKind::Note => NOTE_H,
        }
    }

    /// Every node kind — Function, System and Note — can be wired into the
    /// dependency graph in either direction, so all kinds carry both jacks.
    pub fn has_ports(self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortSide {
    Input,
    Output,
}

/// Axis-aligned node rectangle in world coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl WorldRect {
    pub fn new(x: f32, y: f32, kind: VisualKind) -> Self {
        Self {
            x,
            y,
            w: NODE_W,
            h: kind.card_height(),
        }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// World position where wires attach for the given side. Ports sit on the
    /// vertical centre of the whole card so wires line up between cards.
    pub fn port(&self, side: PortSide) -> (f32, f32) {
        let y = self.y + self.h * 0.56;
        match side {
            PortSide::Input => (self.x, y),
            PortSide::Output => (self.right(), y),
        }
    }

    pub fn contains(&self, wx: f32, wy: f32) -> bool {
        wx >= self.x && wx <= self.right() && wy >= self.y && wy <= self.bottom()
    }
}

/// Bounding box accumulator in world coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WorldBounds {
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
    pub valid: bool,
}

impl WorldBounds {
    pub fn include(&mut self, rect: &WorldRect) {
        if !self.valid {
            self.min_x = rect.x;
            self.min_y = rect.y;
            self.max_x = rect.right();
            self.max_y = rect.bottom();
            self.valid = true;
        } else {
            self.min_x = self.min_x.min(rect.x);
            self.min_y = self.min_y.min(rect.y);
            self.max_x = self.max_x.max(rect.right());
            self.max_y = self.max_y.max(rect.bottom());
        }
    }

    /// Include a point with a symmetric padding radius (e.g. an ink sample
    /// plus its pressure-scaled stroke half-width).
    pub fn include_spot(&mut self, x: f32, y: f32, pad: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let pad = if pad.is_finite() { pad.abs() } else { 0.0 };
        if !self.valid {
            self.min_x = x - pad;
            self.min_y = y - pad;
            self.max_x = x + pad;
            self.max_y = y + pad;
            self.valid = true;
        } else {
            self.min_x = self.min_x.min(x - pad);
            self.min_y = self.min_y.min(y - pad);
            self.max_x = self.max_x.max(x + pad);
            self.max_y = self.max_y.max(y + pad);
        }
    }

    pub fn width(&self) -> f32 {
        self.max_x - self.min_x
    }

    pub fn height(&self) -> f32 {
        self.max_y - self.min_y
    }
}

/// Pan/zoom camera over the world canvas.
///
/// `pan` is the screen-space position (relative to the canvas' top-left) of
/// world origin; `zoom` scales world units to screen pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            pan_x: 48.0,
            pan_y: 40.0,
            zoom: DEFAULT_ZOOM,
        }
    }
}

impl Viewport {
    pub fn world_to_screen(&self, wx: f32, wy: f32) -> (f32, f32) {
        (wx * self.zoom + self.pan_x, wy * self.zoom + self.pan_y)
    }

    pub fn screen_to_world(&self, sx: f32, sy: f32) -> (f32, f32) {
        ((sx - self.pan_x) / self.zoom, (sy - self.pan_y) / self.zoom)
    }

    pub fn rect_screen(&self, rect: &WorldRect) -> (f32, f32, f32, f32) {
        let (x, y) = self.world_to_screen(rect.x, rect.y);
        (x, y, rect.w * self.zoom, rect.h * self.zoom)
    }

    /// Zoom to `target` while keeping the world point under `anchor` (canvas
    /// local screen coordinates) fixed. Returns the clamped zoom.
    pub fn zoom_towards(&mut self, anchor: (f32, f32), target: f32) -> f32 {
        let next = target.clamp(MIN_ZOOM, MAX_ZOOM);
        let (wx, wy) = self.screen_to_world(anchor.0, anchor.1);
        self.zoom = next;
        self.pan_x = anchor.0 - wx * next;
        self.pan_y = anchor.1 - wy * next;
        next
    }

    /// Fit `bounds` inside a canvas of `width` x `height` screen pixels.
    pub fn fit(bounds: &WorldBounds, width: f32, height: f32) -> Self {
        if width <= 1.0 || height <= 1.0 {
            return Self::default();
        }
        let pad = 44.0_f32.min(width * 0.08).min(height * 0.08);
        if !bounds.valid || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return Self {
                pan_x: width * 0.5,
                pan_y: height * 0.5,
                zoom: DEFAULT_ZOOM,
            };
        }
        let avail_w = (width - pad * 2.0).max(40.0);
        let avail_h = (height - pad * 2.0).max(40.0);
        // Never zoom past 1.08x on fit so a tiny starter graph still feels
        // like an instrument instead of a blown-up poster.
        let zoom = (avail_w / bounds.width())
            .min(avail_h / bounds.height())
            .clamp(MIN_ZOOM, 1.08);
        let world_cx = (bounds.min_x + bounds.max_x) * 0.5;
        let world_cy = (bounds.min_y + bounds.max_y) * 0.5;
        Self {
            pan_x: width * 0.5 - world_cx * zoom,
            pan_y: height * 0.5 - world_cy * zoom,
            zoom,
        }
    }
}

/// Compute the sampled screen-space polyline for a wire between two world
/// points. The curve leaves the output horizontally to the right and enters
/// the input horizontally from the left, giving the smooth S-curves familiar
/// from node editors.
pub fn wire_points(
    start_world: (f32, f32),
    end_world: (f32, f32),
    viewport: &Viewport,
) -> Vec<(f32, f32)> {
    let (x0, y0) = start_world;
    let (x1, y1) = end_world;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let ctrl = if dx >= 0.0 {
        (dx * 0.55).clamp(44.0, 180.0)
    } else {
        // Backward wires loop out a little wider so they stay readable.
        ((x0 - x1) * 0.35 + 70.0 + dy.abs() * 0.08).clamp(90.0, 240.0)
    };
    let c0 = (x0 + ctrl, y0);
    let c1 = (x1 - ctrl, y1);

    // Sample count scales with the on-screen chord length so long wires stay
    // smooth and short ones stay cheap.
    let chord = ((dx * dx + dy * dy).sqrt()) * viewport.zoom;
    let steps = ((chord / 9.0) as usize).clamp(20, 56);

    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let (wx, wy) = cubic_bezier((x0, y0), c0, c1, (x1, y1), t);
        pts.push(viewport.world_to_screen(wx, wy));
    }
    pts
}

pub fn cubic_bezier(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    t: f32,
) -> (f32, f32) {
    let u = 1.0 - t;
    let a = u * u * u;
    let b = 3.0 * u * u * t;
    let c = 3.0 * u * t * t;
    let d = t * t * t;
    (
        a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
        a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
    )
}

pub fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    (dx * dx + dy * dy).sqrt()
}

/// Shortest distance from `p` to the segment `a`-`b`.
pub fn dist_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let len2 = vx * vx + vy * vy;
    if len2 <= f32::EPSILON {
        return dist(p, a);
    }
    let t = (((p.0 - a.0) * vx + (p.1 - a.1) * vy) / len2).clamp(0.0, 1.0);
    let proj = (a.0 + vx * t, a.1 + vy * t);
    dist(p, proj)
}

/// Minimum distance from `p` to a sampled polyline, plus the index of the
/// closest segment.
pub fn dist_to_polyline(p: (f32, f32), pts: &[(f32, f32)]) -> (f32, usize) {
    let mut best = f32::INFINITY;
    let mut best_idx = 0;
    if pts.len() == 1 {
        return (dist(p, pts[0]), 0);
    }
    for (i, pair) in pts.windows(2).enumerate() {
        let d = dist_to_segment(p, pair[0], pair[1]);
        if d < best {
            best = d;
            best_idx = i;
        }
    }
    (best, best_idx)
}

/// Point at the given fraction of a polyline's arc length.
pub fn point_at_fraction(pts: &[(f32, f32)], fraction: f32) -> (f32, f32) {
    if pts.is_empty() {
        return (0.0, 0.0);
    }
    if pts.len() == 1 {
        return pts[0];
    }
    let fraction = fraction.clamp(0.0, 1.0);
    let mut total = 0.0;
    for pair in pts.windows(2) {
        total += dist(pair[0], pair[1]);
    }
    if total <= f32::EPSILON {
        return pts[0];
    }
    let target = total * fraction;
    let mut walked = 0.0;
    for pair in pts.windows(2) {
        let seg = dist(pair[0], pair[1]);
        if walked + seg >= target && seg > f32::EPSILON {
            let t = (target - walked) / seg;
            return (
                pair[0].0 + (pair[1].0 - pair[0].0) * t,
                pair[0].1 + (pair[1].1 - pair[0].1) * t,
            );
        }
        walked += seg;
    }
    *pts.last().unwrap()
}

/// Tangent direction (unit-ish vector) of the polyline around `fraction`.
pub fn tangent_at_fraction(pts: &[(f32, f32)], fraction: f32) -> (f32, f32) {
    if pts.len() < 2 {
        return (1.0, 0.0);
    }
    let center = point_at_fraction(pts, fraction);
    let eps = 0.02;
    let a = point_at_fraction(pts, (fraction - eps).max(0.0));
    let b = point_at_fraction(pts, (fraction + eps).min(1.0));
    let mut dx = b.0 - a.0;
    let mut dy = b.1 - a.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-4 {
        // Degenerate (zero length) polyline: fall back to the direction from
        // first to last sample.
        dx = pts[pts.len() - 1].0 - pts[0].0;
        dy = pts[pts.len() - 1].1 - pts[0].1;
        let l2 = (dx * dx + dy * dy).sqrt();
        if l2 < 1e-4 {
            return (1.0, 0.0);
        }
        return (dx / l2, dy / l2);
    }
    let _ = center;
    (dx / len, dy / len)
}

/// Clamp a node position into a generous world extent so a lost drag can
/// never push a card into unreachable coordinates.
pub fn clamp_world_pos(x: f32, y: f32) -> (f32, f32) {
    (x.clamp(-6000.0, 6000.0), y.clamp(-6000.0, 6000.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_roundtrip() {
        let vp = Viewport {
            pan_x: 37.0,
            pan_y: -12.0,
            zoom: 1.25,
        };
        let (sx, sy) = vp.world_to_screen(120.0, -40.0);
        let (wx, wy) = vp.screen_to_world(sx, sy);
        assert!((wx - 120.0).abs() < 1e-4);
        assert!((wy + 40.0).abs() < 1e-4);
    }

    #[test]
    fn zoom_keeps_anchor_fixed() {
        let mut vp = Viewport::default();
        let anchor = (300.0, 220.0);
        let before = vp.screen_to_world(anchor.0, anchor.1);
        let z = vp.zoom_towards(anchor, 2.4);
        assert!((z - MAX_ZOOM).abs() < 1e-5);
        let after = vp.screen_to_world(anchor.0, anchor.1);
        assert!((before.0 - after.0).abs() < 1e-3);
        assert!((before.1 - after.1).abs() < 1e-3);
    }

    #[test]
    fn include_spot_expands_bounds_both_ways() {
        let mut bounds = WorldBounds::default();
        assert!(!bounds.valid);
        bounds.include(&WorldRect::new(0.0, 0.0, VisualKind::Function));
        bounds.include_spot(600.0, 50.0, 10.0);
        assert!(bounds.valid);
        assert!(bounds.max_x >= 610.0 - 1e-4);
        assert!(bounds.max_y >= 60.0 - 1e-4);
        assert_eq!(bounds.min_x, 0.0);
        bounds.include_spot(-40.0, 200.0, 6.0);
        assert_eq!(bounds.min_x, -46.0);
        assert_eq!(bounds.max_y, 206.0);
        // Non-finite spots are ignored rather than poisoning the bounds.
        bounds.include_spot(f32::NAN, 10.0, 5.0);
        assert_eq!(bounds.min_x, -46.0);
    }

    #[test]
    fn fit_centres_bounds() {
        let mut bounds = WorldBounds::default();
        bounds.include(&WorldRect::new(0.0, 0.0, VisualKind::Function));
        bounds.include(&WorldRect::new(400.0, 200.0, VisualKind::Note));
        let vp = Viewport::fit(&bounds, 700.0, 500.0);
        assert!(vp.zoom >= MIN_ZOOM && vp.zoom <= 1.08);
        let (cx, cy) = vp.world_to_screen(
            (bounds.min_x + bounds.max_x) * 0.5,
            (bounds.min_y + bounds.max_y) * 0.5,
        );
        assert!((cx - 350.0).abs() < 0.5);
        assert!((cy - 250.0).abs() < 0.5);
        // Everything fits inside the canvas.
        let (x0, y0, w, h) = vp.rect_screen(&WorldRect::new(0.0, 0.0, VisualKind::Function));
        assert!(x0 >= 0.0 && y0 >= 0.0 && x0 + w <= 700.0 && y0 + h <= 500.0);
    }

    #[test]
    fn wire_curve_is_smooth_and_between_endpoints() {
        let vp = Viewport::default();
        let pts = wire_points((0.0, 0.0), (200.0, 90.0), &vp);
        assert!(pts.len() >= 20);
        let start = vp.world_to_screen(0.0, 0.0);
        let end = vp.world_to_screen(200.0, 90.0);
        assert_eq!(pts[0], start);
        let last = pts[pts.len() - 1];
        assert!((last.0 - end.0).abs() < 0.01);
        assert!((last.1 - end.1).abs() < 0.01);
        // Consecutive samples are close together (no jumps).
        for pair in pts.windows(2) {
            assert!(dist(pair[0], pair[1]) < 60.0);
        }
    }

    #[test]
    fn polyline_hit_and_fraction() {
        let pts = vec![(0.0, 0.0), (100.0, 0.0), (100.0, 100.0)];
        let (d, idx) = dist_to_polyline((50.0, 5.0), &pts);
        assert!((d - 5.0).abs() < 1e-4);
        assert_eq!(idx, 0);
        // Half the arc length of this 200px polyline lands on the corner.
        let mid = point_at_fraction(&pts, 0.5);
        assert!((mid.0 - 100.0).abs() < 1e-3);
        assert!(mid.1.abs() < 1e-3);
        // Three quarters of the way along we are halfway down the vertical leg.
        let three_quarters = point_at_fraction(&pts, 0.75);
        assert!((three_quarters.0 - 100.0).abs() < 1e-3);
        assert!((three_quarters.1 - 50.0).abs() < 1e-3);
        let tan = tangent_at_fraction(&pts, 0.75);
        assert!(tan.1 > 0.9);
    }
}
