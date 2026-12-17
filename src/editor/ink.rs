//! Freehand ink helpers for the graph editor.
//!
//! Everything here is independent of GPUI layout/events (except the final
//! tessellated [`Path`] used for painting): pressure-aware ribbon geometry,
//! stroke/segment erasing, pointer sampling and the screen-space path cache.
//! The persistent representation lives in [`crate::graph::Stroke`]; this
//! module only reads and prepares it for the canvas.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{Path, PathBuilder, Pixels, point, px};

use aero::design as d;

use crate::editor::geometry::Viewport;
use crate::graph::{InkPoint, Stroke};

/// Selectable pen colours (opaque RGB hex, label) shown as swatches.
///
/// Graphite Desk ink palette (design brief §5): every colour stays bright on
/// the matte graphite surface and carries a non-colour cue (ring + check +
/// name tooltip). The canonical table lives in [`aero::design::INK_SWATCHES`];
/// these values choose the colour of *future* strokes only. Strokes already
/// saved in a graph keep their persisted colour bytes untouched.
pub const SWATCHES: [(u32, &str); 5] = d::INK_SWATCHES;

/// Selectable pen widths in graph units (width, label).
pub const WIDTHS: [(f32, &str); 3] = [(2.0, "Fine"), (4.0, "Medium"), (8.0, "Broad")];

/// Default pen colour and width when the editor first opens. Iris is the
/// palette's default swatch for new drawings.
pub const DEFAULT_COLOR: u32 = d::INK_IRIS;
pub const DEFAULT_WIDTH: f32 = 4.0;

/// Radius of the eraser footprint in *screen* pixels. It stays constant on
/// screen so the eraser feels the same at every zoom level; converting to
/// graph units divides by the viewport zoom.
pub const ERASER_RADIUS_PX: f32 = 16.0;

/// Minimum distance (in screen pixels) between recorded samples. Keeping the
/// sample density tied to the screen keeps strokes smooth at any zoom without
/// piling up redundant points.
pub const MIN_POINT_SPACING_PX: f32 = 0.45;

/// Hard cap on samples recorded during one gesture. The graph model rejects
/// strokes above 32,768 points; staying just under that keeps the final commit
/// from failing after a very long stroke.
pub const MAX_GESTURE_POINTS: usize = 32_000;

/// How the eraser removes ink. The UI labels both modes exactly as they behave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EraseMode {
    /// Touch a stroke and that whole stroke disappears.
    WholeStroke,
    /// Trim/split only the ink under the eraser path.
    Segment,
}

impl EraseMode {
    pub fn label(self) -> &'static str {
        match self {
            EraseMode::WholeStroke => "Whole stroke",
            EraseMode::Segment => "Cut segment",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            EraseMode::WholeStroke => "Eraser: touches remove the whole stroke.",
            EraseMode::Segment => "Eraser: trims only ink under the eraser.",
        }
    }
}

/// Pressure in `0.0..=1.0` for the pointer sample currently being handled.
///
/// The native tablet adapter in [`crate::tablet`] dispatches stylus frames as
/// ordinary GPUI mouse events while scoped pressure is active, so a physical
/// pen and a mouse share the same event stream. `current_pressure()` returns
/// `Some(pressure)` (including a real `0.0` on initial pen contact) for native
/// tablet events and `None` for mouse/keyboard or platforms without a native
/// tablet backend; those fall back to full pressure (`1.0`) so mouse drawing
/// keeps the fixed selected width.
///
/// The rest of the pipeline is already pressure-aware: samples carry
/// `InkPoint.pressure`, the on-screen ribbon uses `width * (0.25 + 0.75 *
/// pressure)`, and the PNG compiler uses the same formula.
pub fn pointer_pressure() -> f32 {
    match crate::tablet::current_pressure() {
        Some(pressure) => pressure.clamp(0.0, 1.0),
        None => 1.0,
    }
}

/// Rendered radius in *graph* units for a stroke sample. Matches the PNG
/// compiler (`pixel_radius`) so on-screen ink and the compiled sketch agree.
/// The returned value is a half-width (radius), not the full diameter.
pub fn half_width_graph(width: f32, pressure: f32) -> f32 {
    0.5 * width * (0.25 + 0.75 * pressure.clamp(0.0, 1.0))
}

/// Rendered half-width in *screen* pixels for a stroke sample at `zoom`.
pub fn half_width_px(width: f32, pressure: f32, zoom: f32) -> f32 {
    half_width_graph(width, pressure) * zoom
}

/// Radius in screen pixels of the pen cursor preview ring.
pub fn pen_cursor_radius_px(width: f32, zoom: f32) -> f32 {
    half_width_px(width, 1.0, zoom).max(2.5)
}

/// Clamp a canvas-local pointer position into the drawable surface.
///
/// During a gesture the pointer may leave the canvas (over the inspector or
/// even outside the window). Clamping keeps the tail of the stroke on the
/// canvas edge so the ink stays reachable, and makes leave/re-enter and
/// up-outside behave predictably.
pub fn clamp_to_surface(local: (f32, f32), size: (f32, f32)) -> (f32, f32) {
    (
        local.0.clamp(0.0, size.0.max(0.0)),
        local.1.clamp(0.0, size.1.max(0.0)),
    )
}

fn sanitize(point: InkPoint) -> InkPoint {
    InkPoint {
        x: point.x,
        y: point.y,
        pressure: point.pressure.clamp(0.0, 1.0),
    }
}

/// Append `point` to `stroke` when it is at least `min_distance` (graph units)
/// away from the previous sample. Returns `true` when a sample was added.
/// The first sample is always accepted; pressure is clamped to `0..=1`.
pub fn append_ink_sample(stroke: &mut Stroke, point: InkPoint, min_distance: f32) -> bool {
    let point = sanitize(point);
    if let Some(last) = stroke.points.last() {
        if stroke.points.len() >= MAX_GESTURE_POINTS {
            return false;
        }
        let dx = point.x - last.x;
        let dy = point.y - last.y;
        let min = min_distance.max(0.0);
        if dx * dx + dy * dy < min * min {
            return false;
        }
    }
    stroke.points.push(point);
    true
}

// ---------------------------------------------------------------------------
// Hit testing and erasing (graph-space, pure)
// ---------------------------------------------------------------------------

fn dist2(a: (f32, f32), b: (f32, f32)) -> f32 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    dx * dx + dy * dy
}

fn dist2_point_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let len2 = vx * vx + vy * vy;
    if len2 <= f32::EPSILON {
        return dist2(p, a);
    }
    let t = (((p.0 - a.0) * vx + (p.1 - a.1) * vy) / len2).clamp(0.0, 1.0);
    dist2(p, (a.0 + vx * t, a.1 + vy * t))
}

fn segments_cross_strict(a: (f32, f32), b: (f32, f32), c: (f32, f32), d: (f32, f32)) -> bool {
    let orient = |p: (f32, f32), q: (f32, f32), r: (f32, f32)| {
        (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0)
    };
    let o1 = orient(a, b, c);
    let o2 = orient(a, b, d);
    let o3 = orient(c, d, a);
    let o4 = orient(c, d, b);
    ((o1 > 0.0 && o2 < 0.0) || (o1 < 0.0 && o2 > 0.0))
        && ((o3 > 0.0 && o4 < 0.0) || (o3 < 0.0 && o4 > 0.0))
}

/// True when segments `a-b` and `c-d` come within `radius` of each other.
fn segments_within(a: (f32, f32), b: (f32, f32), c: (f32, f32), d: (f32, f32), r2: f32) -> bool {
    if segments_cross_strict(a, b, c, d) {
        return true;
    }
    dist2_point_segment(a, c, d) <= r2
        || dist2_point_segment(b, c, d) <= r2
        || dist2_point_segment(c, a, b) <= r2
        || dist2_point_segment(d, a, b) <= r2
}

/// True when any part of `stroke` lies within `radius` (graph units) of the
/// eraser segment `from`–`to`.
pub fn stroke_touched_by(stroke: &Stroke, from: (f32, f32), to: (f32, f32), radius: f32) -> bool {
    let r2 = radius.max(0.0) * radius.max(0.0);
    let points = &stroke.points;
    match points.len() {
        0 => false,
        1 => dist2_point_segment((points[0].x, points[0].y), from, to) <= r2,
        _ => points.windows(2).any(|pair| {
            segments_within((pair[0].x, pair[0].y), (pair[1].x, pair[1].y), from, to, r2)
        }),
    }
}

/// Eraser mode "whole stroke": remove every stroke touched by the eraser path
/// `from`–`to`. Returns `true` when at least one stroke was removed.
pub fn erase_whole_strokes(
    strokes: &mut Vec<Stroke>,
    from: (f32, f32),
    to: (f32, f32),
    radius: f32,
) -> bool {
    if !radius.is_finite() || radius <= 0.0 {
        return false;
    }
    let before = strokes.len();
    strokes.retain(|stroke| !stroke_touched_by(stroke, from, to, radius));
    strokes.len() != before
}

fn run_length(points: &[InkPoint]) -> f32 {
    points
        .windows(2)
        .map(|pair| ((pair[1].x - pair[0].x).powi(2) + (pair[1].y - pair[0].y).powi(2)).sqrt())
        .sum()
}

fn lerp_point(a: InkPoint, b: InkPoint, t: f32) -> InkPoint {
    InkPoint {
        x: a.x + (b.x - a.x) * t,
        y: a.y + (b.y - a.y) * t,
        pressure: a.pressure + (b.pressure - a.pressure) * t,
    }
}

/// Eraser mode "cut segment": trim the parts of the stroke inside the capsule
/// swept from `from` to `to`, splitting the stroke into separate strokes where
/// the eraser cuts through it. Returns `None` when the stroke is untouched.
fn cut_stroke_with_capsule(
    stroke: &Stroke,
    from: (f32, f32),
    to: (f32, f32),
    radius: f32,
) -> Option<Vec<Stroke>> {
    if !stroke_touched_by(stroke, from, to, radius) {
        return None;
    }
    let points = &stroke.points;
    if points.len() <= 1 {
        // A dot that the capsule touched is gone entirely.
        return Some(Vec::new());
    }
    let r2 = radius * radius;
    let step = (radius * 0.34).max(0.05);
    let min_piece = (radius * 0.25).max(0.05);

    let mut runs: Vec<Vec<InkPoint>> = Vec::new();
    let mut current: Vec<InkPoint> = Vec::new();
    let flush = |current: &mut Vec<InkPoint>, runs: &mut Vec<Vec<InkPoint>>| {
        if current.len() >= 2 {
            runs.push(std::mem::take(current));
        } else {
            current.clear();
        }
    };

    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        let seg_len = (dx * dx + dy * dy).sqrt();
        let steps = ((seg_len / step).ceil() as usize).clamp(1, 256);
        for s in 0..steps {
            let t0 = s as f32 / steps as f32;
            let t1 = (s + 1) as f32 / steps as f32;
            let tm = 0.5 * (t0 + t1);
            let mid = (a.x + dx * tm, a.y + dy * tm);
            if dist2_point_segment(mid, from, to) <= r2 {
                flush(&mut current, &mut runs);
            } else {
                if current.is_empty() {
                    current.push(lerp_point(a, b, t0));
                }
                let end = lerp_point(a, b, t1);
                let duplicate = current.last().is_some_and(|last| {
                    (last.x - end.x).abs() < 1e-6 && (last.y - end.y).abs() < 1e-6
                });
                if !duplicate {
                    current.push(end);
                }
            }
        }
    }
    flush(&mut current, &mut runs);

    Some(
        runs.into_iter()
            .filter(|run| run_length(run) >= min_piece)
            .map(|run_points| Stroke {
                points: run_points,
                color: stroke.color,
                width: stroke.width,
            })
            .collect(),
    )
}

/// Eraser mode "cut segment": trim all strokes along the capsule swept from
/// `from` to `to`. Returns `true` when any ink changed.
pub fn erase_segment_strokes(
    strokes: &mut Vec<Stroke>,
    from: (f32, f32),
    to: (f32, f32),
    radius: f32,
) -> bool {
    if !radius.is_finite() || radius <= 0.0 {
        return false;
    }
    let mut changed = false;
    let mut next: Vec<Stroke> = Vec::with_capacity(strokes.len());
    for stroke in strokes.drain(..) {
        match cut_stroke_with_capsule(&stroke, from, to, radius) {
            None => next.push(stroke),
            Some(pieces) => {
                changed = true;
                next.extend(pieces);
            }
        }
    }
    *strokes = next;
    changed
}

// ---------------------------------------------------------------------------
// Screen-space path construction
// ---------------------------------------------------------------------------

/// Source segments per immutable draft chunk. The draft keeps every completed
/// chunk cached and only re-tessellates the bounded tail (at most
/// `DRAFT_CHUNK_SEGMENTS + 1` segments), so drawing a long stroke is linear in
/// the number of appended samples instead of quadratic.
const DRAFT_CHUNK_SEGMENTS: usize = 128;

/// Hard bounds on the per-stroke geometry cache. The document itself is capped
/// at 4,096 strokes / 131,072 samples, so an active doc always fits; stale
/// entries from earlier erase/undo/zoom states are evicted LRU-style.
const MAX_CACHE_ENTRIES: usize = 4_096;
const MAX_CACHE_TRIANGLES: usize = 1_000_000;

#[derive(Clone, Copy)]
struct RibbonSample {
    x: f32,
    y: f32,
    half: f32,
}

fn circle_subpath(builder: &mut PathBuilder, cx: f32, cy: f32, r: f32) {
    let segments = ((r * 2.0).ceil() as usize).clamp(10, 36);
    for i in 0..segments {
        // Decreasing angle matches the ribbon polygon's winding so the
        // non-zero fill rule unions the overlapping cap and ribbon cleanly.
        let angle = -std::f32::consts::TAU * i as f32 / segments as f32;
        let x = cx + r * angle.cos();
        let y = cy + r * angle.sin();
        if i == 0 {
            builder.move_to(point(px(x), px(y)));
        } else {
            builder.line_to(point(px(x), px(y)));
        }
    }
    builder.close();
}

/// Cached stroke geometry in *viewport-pan-independent* screen coordinates
/// relative to the stroke's first sample. It is stored as a flat triangle
/// list (six `f32`s per triangle), which is exactly what GPUI's `Path` holds
/// after lyon fill tessellation, but can be translated on pan without
/// resampling the spline or running the fill tessellator again.
#[derive(Clone, Debug)]
struct InkGeometry {
    vertices: Vec<f32>,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    /// `first_point * zoom` in screen coordinates.
    anchor: (f32, f32),
}

impl InkGeometry {
    fn new(anchor: (f32, f32)) -> Self {
        Self {
            vertices: Vec::new(),
            min_x: 0.0,
            min_y: 0.0,
            max_x: 0.0,
            max_y: 0.0,
            anchor,
        }
    }

    fn triangle_count(&self) -> usize {
        self.vertices.len() / 6
    }

    fn is_empty(&self) -> bool {
        self.vertices.is_empty()
    }

    fn push_tri(&mut self, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) {
        if !p0.0.is_finite()
            || !p0.1.is_finite()
            || !p1.0.is_finite()
            || !p1.1.is_finite()
            || !p2.0.is_finite()
            || !p2.1.is_finite()
        {
            return;
        }
        if self.vertices.is_empty() {
            self.min_x = p0.0.min(p1.0).min(p2.0);
            self.min_y = p0.1.min(p1.1).min(p2.1);
            self.max_x = p0.0.max(p1.0).max(p2.0);
            self.max_y = p0.1.max(p1.1).max(p2.1);
        } else {
            self.min_x = self.min_x.min(p0.0).min(p1.0).min(p2.0);
            self.min_y = self.min_y.min(p0.1).min(p1.1).min(p2.1);
            self.max_x = self.max_x.max(p0.0).max(p1.0).max(p2.0);
            self.max_y = self.max_y.max(p0.1).max(p1.1).max(p2.1);
        }
        self.vertices
            .extend_from_slice(&[p0.0, p0.1, p1.0, p1.1, p2.0, p2.1]);
    }

    #[cfg(test)]
    fn append(&mut self, other: &InkGeometry) {
        if other.is_empty() {
            return;
        }
        if self.vertices.is_empty() {
            self.min_x = other.min_x;
            self.min_y = other.min_y;
            self.max_x = other.max_x;
            self.max_y = other.max_y;
        } else {
            self.min_x = self.min_x.min(other.min_x);
            self.min_y = self.min_y.min(other.min_y);
            self.max_x = self.max_x.max(other.max_x);
            self.max_y = self.max_y.max(other.max_y);
        }
        self.vertices.extend_from_slice(&other.vertices);
    }

    fn local_bounds(&self) -> Option<(f32, f32, f32, f32)> {
        if self.is_empty() {
            None
        } else {
            Some((self.min_x, self.min_y, self.max_x, self.max_y))
        }
    }

    fn translated_bounds(&self, offset: (f32, f32)) -> Option<(f32, f32, f32, f32)> {
        self.local_bounds()
            .map(|(x0, y0, x1, y1)| (x0 + offset.0, y0 + offset.1, x1 + offset.0, y1 + offset.1))
    }

    fn translated_path(&self, offset: (f32, f32)) -> Option<Path<Pixels>> {
        if self.vertices.len() < 6 {
            return None;
        }
        let tx = offset.0;
        let ty = offset.1;
        let first = &self.vertices[..2];
        let mut path = Path::new(point(px(first[0] + tx), px(first[1] + ty)));
        for tri in self.vertices.as_chunks::<6>().0 {
            let p0 = point(px(tri[0] + tx), px(tri[1] + ty));
            let p1 = point(px(tri[2] + tx), px(tri[3] + ty));
            let p2 = point(px(tri[4] + tx), px(tri[5] + ty));
            path.push_triangle(
                (p0, p1, p2),
                (point(0.0, 1.0), point(0.0, 1.0), point(0.0, 1.0)),
            );
        }
        Some(path)
    }

    /// Full committed geometry for one stroke at `zoom`. The stroke is split
    /// into the exact same immutable chunks the incremental draft builder
    /// freezes, so the final draft and the committed stroke produce identical
    /// triangles.
    fn build_stroke(stroke: &Stroke, zoom: f32) -> Option<InkGeometry> {
        let points = &stroke.points;
        if points.is_empty() {
            return None;
        }
        let anchor = (points[0].x * zoom, points[0].y * zoom);
        let mut geometry = InkGeometry::new(anchor);
        if points.len() == 1 {
            let p = points[0];
            let r = half_width_px(stroke.width, p.pressure, zoom).max(0.4);
            append_disc(&mut geometry, 0.0, 0.0, r);
            return Some(geometry);
        }
        let n = points.len();
        let mut chunk = 0usize;
        while (chunk + 1) * DRAFT_CHUNK_SEGMENTS + 3 <= n {
            let a = chunk * DRAFT_CHUNK_SEGMENTS;
            let b = (chunk + 1) * DRAFT_CHUNK_SEGMENTS - 1;
            append_chunk_geometry(&mut geometry, points, stroke.width, zoom, anchor, a, b);
            chunk += 1;
        }
        let a = chunk * DRAFT_CHUNK_SEGMENTS;
        let b = n - 2;
        if a <= b {
            append_chunk_geometry(&mut geometry, points, stroke.width, zoom, anchor, a, b);
        }
        if geometry.is_empty() {
            let r = half_width_px(stroke.width, points[0].pressure, zoom).max(0.4);
            append_disc(&mut geometry, 0.0, 0.0, r);
        }
        Some(geometry)
    }
}

fn append_disc(geometry: &mut InkGeometry, cx: f32, cy: f32, r: f32) {
    let r = r.max(0.05);
    let segments = ((r * 2.0).ceil() as usize).clamp(10, 36);
    for i in 0..segments {
        let a0 = std::f32::consts::TAU * i as f32 / segments as f32;
        let a1 = std::f32::consts::TAU * (i + 1) as f32 / segments as f32;
        geometry.push_tri(
            (cx, cy),
            (cx + r * a0.cos(), cy + r * a0.sin()),
            (cx + r * a1.cos(), cy + r * a1.sin()),
        );
    }
}

fn mapped_sample(point: InkPoint, width: f32, zoom: f32, anchor: (f32, f32)) -> RibbonSample {
    RibbonSample {
        x: point.x * zoom - anchor.0,
        y: point.y * zoom - anchor.1,
        half: half_width_px(width, point.pressure, zoom),
    }
}

fn midpoint(a: &RibbonSample, b: &RibbonSample) -> RibbonSample {
    RibbonSample {
        x: 0.5 * (a.x + b.x),
        y: 0.5 * (a.y + b.y),
        half: 0.5 * (a.half + b.half),
    }
}

fn push_dense(dense: &mut Vec<RibbonSample>, sample: RibbonSample) {
    if let Some(last) = dense.last() {
        let dx = last.x - sample.x;
        let dy = last.y - sample.y;
        if dx * dx + dy * dy < 0.0025 {
            return;
        }
    }
    dense.push(sample);
}

/// Append the triangles for source segments `core_a..=core_b` (0-based, where
/// segment `s` is the midpoint-quadratic through control point `s + 1`).
///
/// Context segments `core_a - 1` and `core_b + 1` are generated solely to
/// supply the neighbouring dense samples needed for the end normals. The
/// result is deterministic from the local source-point window, allowing the
/// draft cache to freeze full chunks and reproduce the committed geometry
/// exactly. Chunks additionally overlap by one dense step so adjacent painted
/// chunk paths never leave an antialiased seam or visibility gap.
fn append_chunk_geometry(
    geometry: &mut InkGeometry,
    points: &[InkPoint],
    width: f32,
    zoom: f32,
    anchor: (f32, f32),
    core_a: usize,
    core_b: usize,
) {
    let n = points.len();
    if n < 2 || core_a > core_b || core_b > n - 2 {
        return;
    }

    let mapped = |index: usize| mapped_sample(points[index], width, zoom, anchor);
    let ctx_start = core_a.saturating_sub(1);
    let ctx_end = (core_b + 1).min(n - 2);
    let mut dense: Vec<RibbonSample> = Vec::with_capacity((ctx_end - ctx_start + 2) * 6);
    let mut core_start_idx: Option<usize> = None;
    let mut core_end_idx: Option<usize> = None;

    for seg in ctx_start..=ctx_end {
        if seg == core_a {
            let start = if core_a == 0 {
                dense.len()
            } else {
                dense.len().saturating_sub(1)
            };
            core_start_idx = Some(start);
        }

        let i = seg + 1;
        let c = mapped(i);
        let a = if i == 1 {
            mapped(0)
        } else {
            midpoint(&mapped(i - 1), &mapped(i))
        };
        let b = if i == n - 1 {
            mapped(n - 1)
        } else {
            midpoint(&mapped(i), &mapped(i + 1))
        };
        let approx = ((a.x - c.x).powi(2) + (a.y - c.y).powi(2)).sqrt()
            + ((c.x - b.x).powi(2) + (c.y - b.y).powi(2)).sqrt();
        let steps = ((approx / 3.0).ceil() as usize).clamp(2, 40);
        for s in 0..=steps {
            if i > 1 && s == 0 {
                continue;
            }
            let t = s as f32 / steps as f32;
            let mt = 1.0 - t;
            let x = mt * mt * a.x + 2.0 * mt * t * c.x + t * t * b.x;
            let y = mt * mt * a.y + 2.0 * mt * t * c.y + t * t * b.y;
            let half = (mt * mt * a.half + 2.0 * mt * t * c.half + t * t * b.half).max(0.05);
            push_dense(&mut dense, RibbonSample { x, y, half });
        }

        if seg == core_b {
            core_end_idx = Some(dense.len().saturating_sub(1));
        }
    }

    let Some(core_start) = core_start_idx else {
        return;
    };
    let Some(core_end) = core_end_idx else {
        return;
    };
    if dense.len() < 2 || core_start >= dense.len() || core_end < core_start {
        if core_a == 0 {
            let p = mapped(0);
            append_disc(geometry, p.x, p.y, p.half.max(0.4));
        }
        return;
    }

    // One extra dense step past the core end overlaps the next chunk; the
    // shared cross-section is internal to the following chunk's strip.
    let overlap_end = (core_end + 1).min(dense.len() - 1);
    let count = overlap_end - core_start + 1;
    let mut left: Vec<(f32, f32)> = Vec::with_capacity(count);
    let mut right: Vec<(f32, f32)> = Vec::with_capacity(count);
    let mut last_normal = (0.0_f32, 1.0_f32);
    for idx in core_start..=overlap_end {
        let prev = &dense[idx.saturating_sub(1)];
        let next = &dense[(idx + 1).min(dense.len() - 1)];
        let dx = next.x - prev.x;
        let dy = next.y - prev.y;
        let len = (dx * dx + dy * dy).sqrt();
        let normal = if len > 1e-5 {
            let nrm = (-dy / len, dx / len);
            last_normal = nrm;
            nrm
        } else {
            last_normal
        };
        let p = &dense[idx];
        left.push((p.x + normal.0 * p.half, p.y + normal.1 * p.half));
        right.push((p.x - normal.0 * p.half, p.y - normal.1 * p.half));
    }

    for k in 0..left.len().saturating_sub(1) {
        let l0 = left[k];
        let r0 = right[k];
        let l1 = left[k + 1];
        let r1 = right[k + 1];
        geometry.push_tri(l0, r0, r1);
        geometry.push_tri(l0, r1, l1);
    }

    if core_a == 0 {
        let p = dense[core_start];
        append_disc(geometry, p.x, p.y, p.half.max(0.05));
    }
    if core_b == n - 2 {
        let p = dense[core_end];
        append_disc(geometry, p.x, p.y, p.half.max(0.05));
    }
}

/// Build the immutable geometry for one full draft chunk `core_a..=core_b`.
fn build_chunk_geometry(
    points: &[InkPoint],
    width: f32,
    zoom: f32,
    anchor: (f32, f32),
    core_a: usize,
    core_b: usize,
) -> InkGeometry {
    let mut geometry = InkGeometry::new(anchor);
    append_chunk_geometry(&mut geometry, points, width, zoom, anchor, core_a, core_b);
    geometry
}

/// A filled, pressure-varying ribbon path for one graph-space stroke, in
/// window coordinates (`viewport` maps graph units to canvas-local pixels and
/// `origin` is the canvas origin inside the window).
///
/// The centre line is a midpoint-quadratic spline through the samples (smooth
/// without overshoot), resampled adaptively and offset by the pressure-aware
/// half-width. Round caps are added at both ends; a single-sample stroke
/// becomes a round dot.
#[allow(dead_code)]
pub fn stroke_path(
    stroke: &Stroke,
    viewport: &Viewport,
    origin: (f32, f32),
) -> Option<Path<Pixels>> {
    let zoom = viewport.zoom.max(0.01);
    let geometry = InkGeometry::build_stroke(stroke, zoom)?;
    let offset = (
        viewport.pan_x + origin.0 + geometry.anchor.0,
        viewport.pan_y + origin.1 + geometry.anchor.1,
    );
    geometry.translated_path(offset)
}

/// A filled disc of radius `radius` (window coordinates) for cursor previews.
pub fn disc_path(cx: f32, cy: f32, radius: f32) -> Option<Path<Pixels>> {
    if !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    let mut builder = PathBuilder::fill();
    circle_subpath(&mut builder, cx, cy, radius);
    builder.build().ok()
}

/// A translucent/outlined ring used for the pen and eraser cursor preview
/// (window coordinates).
pub fn ring_path(cx: f32, cy: f32, radius: f32, thickness: f32) -> Option<Path<Pixels>> {
    if !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    let inner = (radius - thickness.max(0.6)).max(0.0);
    let mut builder = PathBuilder::fill();
    circle_subpath(&mut builder, cx, cy, radius);
    if inner > 0.05 {
        circle_subpath(&mut builder, cx, cy, inner);
    }
    builder.build().ok()
}

// ---------------------------------------------------------------------------
// Screen-space path cache
// ---------------------------------------------------------------------------

/// One painted stroke path (window coordinates) with its colour.
#[derive(Clone)]
pub struct InkPath {
    pub path: Path<Pixels>,
    pub color: u32,
}

/// A list of painted paths shared by the scene and the cache. Individual
/// `InkPath`s are `Rc`-shared so unchanged strokes survive eraser edits and
/// revision bumps without deep-cloning their vertex buffers.
pub type InkPaths = Rc<Vec<Rc<InkPath>>>;

pub fn empty_ink_paths() -> InkPaths {
    Rc::new(Vec::new())
}

/// Everything that invalidates the cached committed/sketched stroke paths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InkCacheKey {
    pub revision: u64,
    pub origin: (f32, f32),
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
    pub width: f32,
    pub height: f32,
}

impl InkCacheKey {
    pub fn new(
        revision: u64,
        viewport: &Viewport,
        origin: (f32, f32),
        canvas_size: (f32, f32),
    ) -> Self {
        Self {
            revision,
            origin,
            pan_x: viewport.pan_x,
            pan_y: viewport.pan_y,
            zoom: viewport.zoom,
            width: canvas_size.0,
            height: canvas_size.1,
        }
    }
}

/// Stable content identity for a stroke. Keyed by all immutable stroke data,
/// never by pointer address, so freed/reused allocations, undo/redo and split
/// eraser pieces cannot alias stale geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct StrokeKey(u128);

fn hash_word(a: &mut u64, b: &mut u64, word: u32) {
    let word = word as u64;
    *a ^= word;
    *a = a.wrapping_mul(0x0000_0100_0000_01b3);
    *a ^= *a >> 29;
    *b = b.wrapping_add(word).wrapping_mul(0x9e37_79b1_85eb_ca87);
    *b = b.rotate_left(27);
}

fn stroke_source_info(stroke: &Stroke) -> SourceStrokeInfo {
    let mut a = 0xcbf2_9ce4_8422_2325u64;
    let mut b = 0x8422_2325_cbf2_9ce4u64;
    hash_word(&mut a, &mut b, 0x5354_524b);
    hash_word(&mut a, &mut b, stroke.color);
    hash_word(&mut a, &mut b, stroke.width.to_bits());
    hash_word(&mut a, &mut b, stroke.points.len() as u32);
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for p in &stroke.points {
        hash_word(&mut a, &mut b, p.x.to_bits());
        hash_word(&mut a, &mut b, p.y.to_bits());
        hash_word(&mut a, &mut b, p.pressure.to_bits());
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    let bounds = if stroke.points.is_empty() {
        None
    } else {
        Some((min_x, min_y, max_x, max_y))
    };
    SourceStrokeInfo {
        key: StrokeKey(((a as u128) << 64) | b as u128),
        bounds,
        width: stroke.width,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SourceStrokeInfo {
    key: StrokeKey,
    bounds: Option<(f32, f32, f32, f32)>,
    width: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GeometryKey {
    stroke: StrokeKey,
    zoom_bits: u32,
}

struct RenderedStroke {
    offset: (f32, f32),
    color: u32,
    path: Rc<InkPath>,
}

struct GeometryEntry {
    geometry: Rc<InkGeometry>,
    rendered: Option<RenderedStroke>,
    last_used: u64,
    triangles: usize,
}

fn bounds_visible(bounds: (f32, f32, f32, f32), canvas: (f32, f32, f32, f32)) -> bool {
    bounds.2 >= canvas.0 && bounds.0 <= canvas.2 && bounds.3 >= canvas.1 && bounds.1 <= canvas.3
}

fn canvas_window_rect(key: &InkCacheKey) -> Option<(f32, f32, f32, f32)> {
    if key.width <= 0.0 || key.height <= 0.0 {
        None
    } else {
        Some((
            key.origin.0,
            key.origin.1,
            key.origin.0 + key.width,
            key.origin.1 + key.height,
        ))
    }
}

fn materialize_rendered(
    geometry: &InkGeometry,
    offset: (f32, f32),
    color: u32,
) -> Option<RenderedStroke> {
    let path = geometry.translated_path(offset)?;
    Some(RenderedStroke {
        offset,
        color,
        path: Rc::new(InkPath { path, color }),
    })
}

/// Caches immutable per-stroke tessellated geometry, keyed by stroke content
/// and zoom, plus the last materialized translated path. Panning only
/// translates cached triangle geometry; eraser edits rebuild just the changed
/// stroke(s). Entries are bounded by count and triangle budget.
pub struct InkBaseCache {
    entries: HashMap<GeometryKey, GeometryEntry>,
    total_triangles: usize,
    clock: u64,
    last_key: Option<InkCacheKey>,
    last_sequence: Vec<SourceStrokeInfo>,
    last_paths: InkPaths,
    built_geometries: usize,
    built_triangles: usize,
    built_paths: usize,
}

impl Default for InkBaseCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            total_triangles: 0,
            clock: 0,
            last_key: None,
            last_sequence: Vec::new(),
            last_paths: empty_ink_paths(),
            built_geometries: 0,
            built_triangles: 0,
            built_paths: 0,
        }
    }
}

impl InkBaseCache {
    pub fn paths(
        &mut self,
        key: InkCacheKey,
        strokes: &[Stroke],
        _viewport: &Viewport,
        _origin: (f32, f32),
    ) -> InkPaths {
        let sequence: Vec<SourceStrokeInfo> = strokes.iter().map(stroke_source_info).collect();
        if self.last_key == Some(key) && self.last_sequence == sequence {
            return Rc::clone(&self.last_paths);
        }

        let zoom = key.zoom.max(0.01);
        let zoom_bits = zoom.to_bits();
        let canvas_rect = canvas_window_rect(&key);
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        let mut out: Vec<Rc<InkPath>> = Vec::with_capacity(strokes.len());

        for (stroke, info) in strokes.iter().zip(sequence.iter()) {
            if stroke.points.is_empty() {
                continue;
            }
            let Some(world_bounds) = info.bounds else {
                continue;
            };
            let screen_bounds = (
                world_bounds.0 * zoom + key.pan_x + key.origin.0,
                world_bounds.1 * zoom + key.pan_y + key.origin.1,
                world_bounds.2 * zoom + key.pan_x + key.origin.0,
                world_bounds.3 * zoom + key.pan_y + key.origin.1,
            );
            if let Some(canvas) = canvas_rect {
                let pad = 0.5 * info.width * zoom + 1.0;
                if !bounds_visible(
                    (
                        screen_bounds.0 - pad,
                        screen_bounds.1 - pad,
                        screen_bounds.2 + pad,
                        screen_bounds.3 + pad,
                    ),
                    canvas,
                ) {
                    continue;
                }
            }

            let geo_key = GeometryKey {
                stroke: info.key,
                zoom_bits,
            };
            let geometry = if let Some(entry) = self.entries.get_mut(&geo_key) {
                entry.last_used = stamp;
                Rc::clone(&entry.geometry)
            } else {
                let Some(geometry) = InkGeometry::build_stroke(stroke, zoom) else {
                    continue;
                };
                let triangles = geometry.triangle_count();
                if triangles == 0 {
                    continue;
                }
                let geometry = Rc::new(geometry);
                self.total_triangles += triangles;
                self.built_geometries += 1;
                self.built_triangles += triangles;
                self.entries.insert(
                    geo_key,
                    GeometryEntry {
                        geometry: Rc::clone(&geometry),
                        rendered: None,
                        last_used: stamp,
                        triangles,
                    },
                );
                geometry
            };

            let offset = (
                key.pan_x + key.origin.0 + geometry.anchor.0,
                key.pan_y + key.origin.1 + geometry.anchor.1,
            );
            if let Some(canvas) = canvas_rect
                && let Some(gb) = geometry.translated_bounds(offset)
                && !bounds_visible(gb, canvas)
            {
                continue;
            }

            let entry = self.entries.get_mut(&geo_key).expect("entry just ensured");
            entry.last_used = stamp;
            let reuse = match &entry.rendered {
                Some(r) if r.offset == offset && r.color == stroke.color => {
                    Some(Rc::clone(&r.path))
                }
                _ => None,
            };
            let (rendered, made_new) = match reuse {
                Some(path) => (path, false),
                None => {
                    let Some(r) = materialize_rendered(&geometry, offset, stroke.color) else {
                        continue;
                    };
                    let path = Rc::clone(&r.path);
                    entry.rendered = Some(r);
                    (path, true)
                }
            };
            if made_new {
                self.built_paths += 1;
            }
            out.push(rendered);
        }

        let paths = Rc::new(out);

        // Evict stale entries (never entries touched by the current frame)
        // until both the entry and triangle budgets are satisfied.
        if self.entries.len() > MAX_CACHE_ENTRIES || self.total_triangles > MAX_CACHE_TRIANGLES {
            let mut stale: Vec<(u64, GeometryKey)> = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.last_used != stamp)
                .map(|(k, entry)| (entry.last_used, *k))
                .collect();
            stale.sort_unstable_by_key(|(used, _)| *used);
            for (_, key) in stale {
                if self.entries.len() <= MAX_CACHE_ENTRIES
                    && self.total_triangles <= MAX_CACHE_TRIANGLES
                {
                    break;
                }
                if let Some(entry) = self.entries.remove(&key) {
                    self.total_triangles = self.total_triangles.saturating_sub(entry.triangles);
                }
            }
        }

        self.last_key = Some(key);
        self.last_sequence = sequence;
        self.last_paths = Rc::clone(&paths);
        paths
    }

    /// Drop the cached paths (e.g. when the editor switches documents).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_triangles = 0;
        self.clock = 0;
        self.last_key = None;
        self.last_sequence.clear();
        self.last_paths = empty_ink_paths();
        self.built_geometries = 0;
        self.built_triangles = 0;
        self.built_paths = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DraftOutputKey {
    len: usize,
    color: u32,
    zoom_bits: u32,
    offset_bits: (u32, u32),
    canvas_bits: (u32, u32),
}

struct DraftChunk {
    geometry: Rc<InkGeometry>,
    rendered: Option<RenderedStroke>,
}

/// Incremental geometry cache for the single in-progress pen stroke. Immutable
/// completed chunks are frozen once enough following samples exist; only the
/// bounded tail (<= `DRAFT_CHUNK_SEGMENTS + 1` segments) is rebuilt per new
/// sample. Geometry is viewport-pan independent and translated on paint.
pub struct InkDraftCache {
    zoom_bits: Option<u32>,
    anchor: (f32, f32),
    first_point: Option<InkPoint>,
    last_point: Option<InkPoint>,
    last_len: usize,
    frozen: Vec<DraftChunk>,
    next_chunk: usize,
    tail: Option<(usize, Rc<InkGeometry>)>,
    tail_rendered: Option<RenderedStroke>,
    last_output_key: Option<DraftOutputKey>,
    last_paths: InkPaths,
    built_geometries: usize,
    built_triangles: usize,
    built_paths: usize,
}

impl Default for InkDraftCache {
    fn default() -> Self {
        Self {
            zoom_bits: None,
            anchor: (0.0, 0.0),
            first_point: None,
            last_point: None,
            last_len: 0,
            frozen: Vec::new(),
            next_chunk: 0,
            tail: None,
            tail_rendered: None,
            last_output_key: None,
            last_paths: empty_ink_paths(),
            built_geometries: 0,
            built_triangles: 0,
            built_paths: 0,
        }
    }
}

impl InkDraftCache {
    fn reset_state(&mut self, zoom_bits: u32, anchor: (f32, f32), first: InkPoint) {
        self.zoom_bits = Some(zoom_bits);
        self.anchor = anchor;
        self.first_point = Some(first);
        self.last_point = None;
        self.last_len = 0;
        self.frozen.clear();
        self.next_chunk = 0;
        self.tail = None;
        self.tail_rendered = None;
        self.last_output_key = None;
        self.last_paths = empty_ink_paths();
        self.built_geometries = 0;
        self.built_triangles = 0;
        self.built_paths = 0;
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn paths(
        &mut self,
        stroke: &Stroke,
        viewport: &Viewport,
        origin: (f32, f32),
        canvas_size: (f32, f32),
    ) -> InkPaths {
        let points = &stroke.points;
        if points.is_empty() {
            self.clear();
            return empty_ink_paths();
        }
        let zoom = viewport.zoom.max(0.01);
        let zoom_bits = zoom.to_bits();
        let anchor = (points[0].x * zoom, points[0].y * zoom);
        let last_point = *points.last().expect("non-empty");
        let reset = self.zoom_bits != Some(zoom_bits)
            || self.first_point != Some(points[0])
            || points.len() < self.last_len
            || (self.last_len > 0
                && points.len() == self.last_len
                && self.last_point != Some(last_point));
        if reset {
            self.reset_state(zoom_bits, anchor, points[0]);
        }
        self.anchor = anchor;
        self.last_point = Some(last_point);
        let n = points.len();
        self.last_len = n;

        let offset = (
            viewport.pan_x + origin.0 + anchor.0,
            viewport.pan_y + origin.1 + anchor.1,
        );
        let output_key = DraftOutputKey {
            len: n,
            color: stroke.color,
            zoom_bits,
            offset_bits: (offset.0.to_bits(), offset.1.to_bits()),
            canvas_bits: (canvas_size.0.to_bits(), canvas_size.1.to_bits()),
        };
        if self.last_output_key == Some(output_key) {
            return Rc::clone(&self.last_paths);
        }

        let canvas_rect = if canvas_size.0 > 0.0 && canvas_size.1 > 0.0 {
            Some((
                origin.0,
                origin.1,
                origin.0 + canvas_size.0,
                origin.1 + canvas_size.1,
            ))
        } else {
            None
        };

        if n == 1 {
            let need_geometry = self.tail.as_ref().is_none_or(|(len, _)| *len != n);
            if need_geometry {
                let Some(geometry) = InkGeometry::build_stroke(stroke, zoom) else {
                    return empty_ink_paths();
                };
                self.built_geometries += 1;
                self.built_triangles += geometry.triangle_count();
                self.tail = Some((n, Rc::new(geometry)));
                self.tail_rendered = None;
            }
            let geometry = Rc::clone(&self.tail.as_ref().expect("dot geometry").1);
            let mut out = Vec::new();
            let visible = geometry
                .translated_bounds(offset)
                .is_none_or(|b| canvas_rect.is_none_or(|c| bounds_visible(b, c)));
            if visible && let Some(rendered) = materialize_rendered(&geometry, offset, stroke.color)
            {
                self.built_paths += 1;
                out.push(Rc::clone(&rendered.path));
            }
            let paths = Rc::new(out);
            self.last_output_key = Some(output_key);
            self.last_paths = Rc::clone(&paths);
            return paths;
        }

        // Freeze full chunks whose +1 context segment is no longer the end of
        // the stroke and whose +3 dependency points all exist.
        while (self.next_chunk + 1) * DRAFT_CHUNK_SEGMENTS + 3 <= n {
            let chunk = self.next_chunk;
            let a = chunk * DRAFT_CHUNK_SEGMENTS;
            let b = (chunk + 1) * DRAFT_CHUNK_SEGMENTS - 1;
            let geometry = build_chunk_geometry(points, stroke.width, zoom, anchor, a, b);
            self.built_geometries += 1;
            self.built_triangles += geometry.triangle_count();
            self.frozen.push(DraftChunk {
                geometry: Rc::new(geometry),
                rendered: None,
            });
            self.next_chunk += 1;
        }

        let tail_a = self.next_chunk * DRAFT_CHUNK_SEGMENTS;
        let tail_b = n - 2;
        let need_tail = match &self.tail {
            Some((len, _)) => *len != n,
            None => true,
        };
        if need_tail && tail_a <= tail_b {
            let geometry = build_chunk_geometry(points, stroke.width, zoom, anchor, tail_a, tail_b);
            self.built_geometries += 1;
            self.built_triangles += geometry.triangle_count();
            // The tail geometry is rebuilt on every new sample (including
            // chunk boundaries where the frozen prefix advances). Its
            // materialized path must never be reused for a different tail,
            // even when viewport offset and colour are unchanged.
            self.tail = Some((n, Rc::new(geometry)));
            self.tail_rendered = None;
        }

        let mut out: Vec<Rc<InkPath>> = Vec::with_capacity(self.frozen.len() + 1);
        for chunk in &mut self.frozen {
            let geometry = &chunk.geometry;
            if geometry.is_empty() {
                continue;
            }
            if let Some(canvas) = canvas_rect
                && let Some(bounds) = geometry.translated_bounds(offset)
                && !bounds_visible(bounds, canvas)
            {
                continue;
            }
            let reuse = match &chunk.rendered {
                Some(r) if r.offset == offset && r.color == stroke.color => {
                    Some(Rc::clone(&r.path))
                }
                _ => None,
            };
            let (rendered, made_new) = match reuse {
                Some(path) => (path, false),
                None => {
                    let Some(r) = materialize_rendered(geometry, offset, stroke.color) else {
                        continue;
                    };
                    let path = Rc::clone(&r.path);
                    chunk.rendered = Some(r);
                    (path, true)
                }
            };
            if made_new {
                self.built_paths += 1;
            }
            out.push(rendered);
        }
        let tail_geometry = self.tail.as_ref().map(|(_, geometry)| Rc::clone(geometry));
        if let Some(geometry) = tail_geometry
            && !geometry.is_empty()
        {
            let visible = geometry
                .translated_bounds(offset)
                .is_none_or(|b| canvas_rect.is_none_or(|c| bounds_visible(b, c)));
            if visible {
                let reuse = match &self.tail_rendered {
                    Some(r) if r.offset == offset && r.color == stroke.color => {
                        Some(Rc::clone(&r.path))
                    }
                    _ => None,
                };
                let rendered = match reuse {
                    Some(path) => Some(path),
                    None => materialize_rendered(&geometry, offset, stroke.color).map(|r| {
                        let path = Rc::clone(&r.path);
                        self.built_paths += 1;
                        self.tail_rendered = Some(r);
                        path
                    }),
                };
                if let Some(path) = rendered {
                    out.push(path);
                }
            }
        }

        let paths = Rc::new(out);
        self.last_output_key = Some(output_key);
        self.last_paths = Rc::clone(&paths);
        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point_at(x: f32, y: f32, pressure: f32) -> InkPoint {
        InkPoint { x, y, pressure }
    }

    fn stroke(points: Vec<InkPoint>, color: u32, width: f32) -> Stroke {
        Stroke {
            points,
            color,
            width,
        }
    }

    fn horizontal(y: f32, x0: f32, x1: f32, step: f32) -> Vec<InkPoint> {
        let mut pts = Vec::new();
        let mut x = x0;
        while x <= x1 + 1e-4 {
            pts.push(point_at(x, y, 1.0));
            x += step;
        }
        pts
    }

    #[test]
    fn pressure_fallback_is_full_and_matches_compiler_width() {
        // Mouse/platform fallback reports 1.0; native tablet pressure is
        // forwarded exactly, including real zero force.
        assert_eq!(crate::tablet::with_pressure(None, pointer_pressure), 1.0);
        assert_eq!(
            crate::tablet::with_pressure(Some(0.0), pointer_pressure),
            0.0
        );
        assert_eq!(
            crate::tablet::with_pressure(Some(0.42), pointer_pressure),
            0.42
        );
        // Radius = width * (0.25 + 0.75 * pressure) * zoom * 0.5.
        assert!((half_width_px(4.0, 1.0, 1.0) - 2.0).abs() < 1e-6);
        assert!((half_width_px(4.0, 0.0, 1.0) - 0.5).abs() < 1e-6);
        assert!((half_width_px(4.0, 0.5, 1.0) - 1.25).abs() < 1e-6);
        assert!((half_width_px(8.0, 1.0, 0.5) - 2.0).abs() < 1e-6);
        // Pressure is clamped defensively.
        assert_eq!(half_width_px(4.0, 5.0, 1.0), half_width_px(4.0, 1.0, 1.0));
        assert_eq!(half_width_px(4.0, -2.0, 1.0), half_width_px(4.0, 0.0, 1.0));
    }

    #[test]
    fn append_sample_filters_jitter_and_clamps_pressure() {
        let mut s = stroke(Vec::new(), 0x24C4E4, 4.0);
        assert!(append_ink_sample(&mut s, point_at(10.0, 10.0, 1.7), 0.5));
        assert_eq!(s.points[0].pressure, 1.0);
        // Too close to the previous sample: rejected.
        assert!(!append_ink_sample(&mut s, point_at(10.2, 10.1, 1.0), 0.5));
        // Far enough: accepted with clamped pressure.
        assert!(append_ink_sample(&mut s, point_at(11.0, 10.0, -0.3), 0.5));
        assert_eq!(s.points.len(), 2);
        assert_eq!(s.points[1].pressure, 0.0);
        // A single tap is one accepted sample.
        let mut dot = stroke(Vec::new(), 0xFFFFFF, 2.0);
        assert!(append_ink_sample(&mut dot, point_at(5.0, 5.0, 1.0), 0.5));
        assert!(!append_ink_sample(&mut dot, point_at(5.0, 5.0, 1.0), 0.5));
        assert_eq!(dot.points.len(), 1);
    }

    #[test]
    fn clamp_to_surface_keeps_ink_on_canvas() {
        let size = (700.0, 500.0);
        assert_eq!(clamp_to_surface((-20.0, 30.0), size), (0.0, 30.0));
        assert_eq!(clamp_to_surface((900.0, 999.0), size), (700.0, 500.0));
        assert_eq!(clamp_to_surface((100.0, 100.0), size), (100.0, 100.0));
    }

    #[test]
    fn whole_stroke_eraser_removes_touched_strokes_only() {
        let mut strokes = vec![
            stroke(horizontal(0.0, 0.0, 100.0, 5.0), 0x24C4E4, 4.0),
            stroke(horizontal(80.0, 0.0, 100.0, 5.0), 0xA6EE4F, 4.0),
        ];
        // Miss everything.
        assert!(!erase_whole_strokes(
            &mut strokes,
            (200.0, 200.0),
            (210.0, 210.0),
            10.0
        ));
        assert_eq!(strokes.len(), 2);
        // Touch the first stroke near its middle (not near a recorded point is
        // still a hit because segments are tested).
        assert!(erase_whole_strokes(
            &mut strokes,
            (52.0, 6.0),
            (52.0, 6.0),
            7.0
        ));
        assert_eq!(strokes.len(), 1);
        assert_eq!(strokes[0].color, 0xA6EE4F);
    }

    #[test]
    fn whole_stroke_eraser_handles_dots_and_drag_paths() {
        let mut strokes = vec![
            stroke(vec![point_at(10.0, 10.0, 1.0)], 0xFFFFFF, 2.0),
            stroke(horizontal(100.0, 0.0, 200.0, 4.0), 0xB6A4F0, 4.0),
        ];
        // Drag path passes below the dot and across the horizontal stroke.
        assert!(erase_whole_strokes(
            &mut strokes,
            (20.0, 50.0),
            (60.0, 100.0),
            6.0
        ));
        assert_eq!(strokes.len(), 1);
        assert_eq!(strokes[0].color, 0xFFFFFF);
    }

    #[test]
    fn segment_eraser_trims_only_under_the_capsule() {
        let original = stroke(horizontal(0.0, 0.0, 100.0, 1.0), 0x24C4E4, 4.0);
        let mut strokes = vec![original];
        // Erase a circular hole centred at x = 50 with radius 10.
        assert!(erase_segment_strokes(
            &mut strokes,
            (50.0, 0.0),
            (50.0, 0.0),
            10.0
        ));
        assert_eq!(strokes.len(), 2, "stroke splits into two pieces");
        let left = &strokes[0];
        let right = &strokes[1];
        assert!(left.points.iter().all(|p| p.x < 50.0));
        assert!(right.points.iter().all(|p| p.x > 50.0));
        // No kept sample lies inside the erased circle.
        for piece in &strokes {
            for p in &piece.points {
                assert!((p.x - 50.0).abs() >= 10.0 - 1e-3, "x={}", p.x);
                assert_eq!(p.y, 0.0);
                assert_eq!(p.pressure, 1.0);
            }
            assert_eq!(piece.color, 0x24C4E4);
            assert_eq!(piece.width, 4.0);
        }
        // The surviving ends reach the eraser edge (within one substep).
        let left_end = left.points.last().unwrap().x;
        let right_start = right.points.first().unwrap().x;
        assert!((left_end - 40.0).abs() <= 3.4, "left_end={left_end}");
        assert!(
            (right_start - 60.0).abs() <= 3.4,
            "right_start={right_start}"
        );
        // A second pass over the already-cleared middle is now a no-op.
        assert!(!erase_segment_strokes(
            &mut strokes,
            (48.0, 0.0),
            (52.0, 0.0),
            5.0
        ));
        assert_eq!(strokes.len(), 2);
    }

    #[test]
    fn segment_eraser_cuts_a_crossing_drag_path() {
        // Vertical stroke x = 30, y from 0..100; horizontal eraser drag y = 50
        // from x = 10 to x = 50 with radius 8 cuts it into two pieces.
        let mut pts = Vec::new();
        for i in 0..=100 {
            pts.push(point_at(30.0, i as f32, 1.0));
        }
        let mut strokes = vec![stroke(pts, 0xFFB84D, 8.0)];
        assert!(erase_segment_strokes(
            &mut strokes,
            (10.0, 50.0),
            (50.0, 50.0),
            8.0
        ));
        assert_eq!(strokes.len(), 2);
        // Sub-step sampling can leave at most one ~2.7-unit sub-step at the
        // eraser edge, so the kept ends stop within one sub-step of 42 / 58.
        assert!(strokes[0].points.iter().all(|p| p.y < 43.0));
        assert!(strokes[1].points.iter().all(|p| p.y > 57.0));
        assert!(strokes[0].points.iter().all(|p| (p.y - 50.0).abs() >= 7.0));
        assert!(strokes[1].points.iter().all(|p| (p.y - 50.0).abs() >= 7.0));
        // Untouched strokes keep their identity (not cloned or altered).
        let mut mixed = vec![
            stroke(horizontal(300.0, 0.0, 50.0, 5.0), 0xFFFFFF, 2.0),
            stroke(horizontal(0.0, 0.0, 50.0, 5.0), 0x24C4E4, 2.0),
        ];
        assert!(erase_segment_strokes(
            &mut mixed,
            (25.0, 0.0),
            (25.0, 0.0),
            5.0
        ));
        assert_eq!(mixed.len(), 3);
        assert!(
            mixed
                .iter()
                .any(|s| s.color == 0xFFFFFF && s.points.len() == 11)
        );
    }

    #[test]
    fn segment_eraser_tap_removes_dots_and_short_strokes() {
        let mut strokes = vec![
            stroke(vec![point_at(5.0, 5.0, 1.0)], 0x24C4E4, 2.0),
            stroke(vec![point_at(50.0, 50.0, 1.0)], 0xA6EE4F, 2.0),
        ];
        assert!(erase_segment_strokes(
            &mut strokes,
            (5.0, 5.0),
            (5.0, 5.0),
            6.0
        ));
        assert_eq!(strokes.len(), 1);
        assert_eq!(strokes[0].color, 0xA6EE4F);
        // Erasing a whole short stroke leaves nothing.
        let mut short = vec![stroke(
            vec![point_at(0.0, 0.0, 1.0), point_at(3.0, 0.0, 1.0)],
            0xFFFFFF,
            2.0,
        )];
        assert!(erase_segment_strokes(
            &mut short,
            (1.5, 0.0),
            (1.5, 0.0),
            5.0
        ));
        assert!(short.is_empty());
        // Far away drags change nothing.
        let mut untouched = vec![stroke(horizontal(0.0, 0.0, 50.0, 5.0), 0x24C4E4, 4.0)];
        let before = untouched.clone();
        assert!(!erase_segment_strokes(
            &mut untouched,
            (200.0, 200.0),
            (300.0, 200.0),
            10.0
        ));
        assert_eq!(untouched, before);
    }

    #[test]
    fn stroke_paths_build_for_dots_lines_and_pressure_ramps() {
        let vp = Viewport {
            pan_x: 40.0,
            pan_y: 25.0,
            zoom: 1.25,
        };
        let origin = (10.0, 30.0);
        // Single-sample stroke builds a dot.
        let dot = stroke(vec![point_at(20.0, 30.0, 1.0)], 0x24C4E4, 4.0);
        assert!(stroke_path(&dot, &vp, origin).is_some());
        // Two samples and a pressure ramp build a ribbon.
        let line = stroke(
            vec![
                point_at(0.0, 0.0, 0.1),
                point_at(30.0, 10.0, 0.5),
                point_at(60.0, 0.0, 1.0),
            ],
            0xFFFFFF,
            8.0,
        );
        assert!(stroke_path(&line, &vp, origin).is_some());
        // Empty strokes never produce a path.
        let empty = stroke(Vec::new(), 0xFFFFFF, 4.0);
        assert!(stroke_path(&empty, &vp, origin).is_none());
        // Cursor rings exist for both pen and eraser sizes.
        assert!(ring_path(100.0, 100.0, ERASER_RADIUS_PX, 1.4).is_some());
        assert!(ring_path(100.0, 100.0, 0.0, 1.0).is_none());
    }

    #[test]
    fn base_cache_reuses_paths_until_key_changes() {
        let vp = Viewport::default();
        let strokes = vec![
            stroke(horizontal(0.0, 0.0, 20.0, 4.0), 0x24C4E4, 4.0),
            stroke(vec![point_at(10.0, 10.0, 1.0)], 0xFFB84D, 2.0),
        ];
        let mut cache = InkBaseCache::default();
        let key = InkCacheKey::new(1, &vp, (0.0, 0.0), (800.0, 600.0));
        let first = cache.paths(key, &strokes, &vp, (0.0, 0.0));
        assert_eq!(first.len(), 2);
        let second = cache.paths(key, &strokes, &vp, (0.0, 0.0));
        assert!(
            Rc::ptr_eq(&first, &second),
            "unchanged key reuses the cached paths"
        );

        // Ink revision change rebuilds.
        let rev = InkCacheKey::new(2, &vp, (0.0, 0.0), (800.0, 600.0));
        let rebuilt = cache.paths(rev, &strokes, &vp, (0.0, 0.0));
        assert!(!Rc::ptr_eq(&first, &rebuilt));

        // Viewport pan/zoom change rebuilds.
        let moved = InkCacheKey::new(
            2,
            &Viewport { pan_x: 50.0, ..vp },
            (0.0, 0.0),
            (800.0, 600.0),
        );
        let moved_paths = cache.paths(moved, &strokes, &vp, (0.0, 0.0));
        assert!(!Rc::ptr_eq(&rebuilt, &moved_paths));

        // Canvas origin change rebuilds.
        let shifted = InkCacheKey::new(2, &vp, (10.0, 20.0), (800.0, 600.0));
        let shifted_paths = cache.paths(shifted, &strokes, &vp, (0.0, 0.0));
        assert!(!Rc::ptr_eq(&rebuilt, &shifted_paths));

        cache.clear();
        let after_clear = cache.paths(shifted, &strokes, &vp, (0.0, 0.0));
        assert!(!Rc::ptr_eq(&shifted_paths, &after_clear));
    }

    #[test]
    fn eraser_modes_are_labelled_honestly() {
        assert_eq!(EraseMode::WholeStroke.label(), "Whole stroke");
        assert_eq!(EraseMode::Segment.label(), "Cut segment");
        assert!(EraseMode::WholeStroke.hint().contains("whole stroke"));
        assert!(EraseMode::Segment.hint().contains("under the eraser"));
    }

    // -----------------------------------------------------------------
    // Geometry cache / incremental draft / transform focused tests
    // -----------------------------------------------------------------

    fn curved_stroke(n: usize) -> Stroke {
        let mut points = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 * 0.45;
            points.push(InkPoint {
                x: 60.0 + t,
                y: 300.0 + 55.0 * (t * 0.011).sin() + 24.0 * (t * 0.027).cos(),
                pressure: 0.15 + 0.8 * (0.5 + 0.5 * (t * 0.019).sin()),
            });
        }
        Stroke {
            points,
            color: 0x24C4E4,
            width: 6.0,
        }
    }

    fn draft_combined_geometry(draft: &InkDraftCache) -> InkGeometry {
        let mut out = InkGeometry::new(draft.anchor);
        for chunk in &draft.frozen {
            out.append(&chunk.geometry);
        }
        if let Some((_, tail)) = &draft.tail {
            out.append(tail);
        }
        out
    }

    fn point_in_tri(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
        let cross = |u: (f32, f32), v: (f32, f32), w: (f32, f32)| {
            (v.0 - u.0) * (w.1 - u.1) - (v.1 - u.1) * (w.0 - u.0)
        };
        let d1 = cross(a, b, p);
        let d2 = cross(b, c, p);
        let d3 = cross(c, a, p);
        let tol = 1e-3;
        let neg = d1 < -tol || d2 < -tol || d3 < -tol;
        let pos = d1 > tol || d2 > tol || d3 > tol;
        !(neg && pos)
    }

    fn geometry_contains(geometry: &InkGeometry, p: (f32, f32)) -> bool {
        geometry
            .vertices
            .as_chunks::<6>()
            .0
            .iter()
            .any(|t| point_in_tri(p, (t[0], t[1]), (t[2], t[3]), (t[4], t[5])))
    }

    #[test]
    fn draft_incremental_chunks_match_committed_geometry_for_every_prefix() {
        let vp = Viewport {
            pan_x: 40.0,
            pan_y: 30.0,
            zoom: 1.0,
        };
        let origin = (10.0, 20.0);
        let full_stroke = curved_stroke(600);
        let mut draft = InkDraftCache::default();
        let mut prefix = Stroke {
            points: Vec::with_capacity(600),
            color: full_stroke.color,
            width: full_stroke.width,
        };

        for i in 0..full_stroke.points.len() {
            prefix.points.push(full_stroke.points[i]);
            let _ = draft.paths(&prefix, &vp, origin, (2000.0, 1000.0));
            let committed = InkGeometry::build_stroke(&prefix, 1.0).unwrap();
            let combined = draft_combined_geometry(&draft);
            assert_eq!(
                combined.vertices, committed.vertices,
                "draft geometry differs from committed at prefix {i}"
            );
        }

        assert_eq!(
            draft.frozen.len(),
            4,
            "600 samples should freeze four 128-segment chunks"
        );
        let full = InkGeometry::build_stroke(&full_stroke, 1.0).unwrap();
        let tail = draft.tail.as_ref().expect("tail geometry").1.clone();
        assert!(
            tail.triangle_count() * 2 < full.triangle_count(),
            "tail must stay bounded; tail={} full={}",
            tail.triangle_count(),
            full.triangle_count()
        );
        // Quadratic incremental work: far below rebuilding the full prefix
        // on every sample (O(n^2) triangles built).
        let quadratic_bound = full.triangle_count() * (full_stroke.points.len() / 4);
        assert!(
            draft.built_triangles < quadratic_bound,
            "built {} triangles, quadratic bound {}",
            draft.built_triangles,
            quadratic_bound
        );
        assert_eq!(draft.built_geometries, 600 + 4);
        let _ = full;
    }

    #[test]
    fn draft_incremental_paths_track_every_tail_update_and_chunk_boundary() {
        let vp = Viewport {
            pan_x: 40.0,
            pan_y: 30.0,
            zoom: 1.0,
        };
        let origin = (10.0, 20.0);
        let canvas = (2000.0, 1000.0);
        let color = 0x24C4E4;
        let full_stroke = curved_stroke(270);
        let mut draft = InkDraftCache::default();
        let mut prefix = Stroke {
            points: Vec::with_capacity(270),
            color,
            width: full_stroke.width,
        };
        let mut previous_paths: Option<InkPaths> = None;
        let mut previous_frozen_len = 0usize;
        let mut previous_tail_signature: Option<String> = None;
        let mut tail_path_changes = 0usize;

        for i in 0..full_stroke.points.len() {
            prefix.points.push(full_stroke.points[i]);
            let paths = draft.paths(&prefix, &vp, origin, canvas);
            let n = prefix.points.len();

            // Path-level assertion: every returned path must be the exact
            // materialized path for the current geometry (frozen chunks +
            // rebuilt tail), never a stale path reused from an earlier tail.
            let offset = (
                vp.pan_x + origin.0 + prefix.points[0].x * vp.zoom,
                vp.pan_y + origin.1 + prefix.points[0].y * vp.zoom,
            );
            if n == 1 {
                let geometry = InkGeometry::build_stroke(&prefix, vp.zoom).unwrap();
                let expected = materialize_rendered(&geometry, offset, color).unwrap();
                assert_eq!(paths.len(), 1);
                assert_eq!(
                    format!("{:?}", paths[0].path),
                    format!("{:?}", expected.path.path)
                );
                previous_tail_signature = Some(format!("{:?}", paths[0].path));
            } else {
                let mut expected_count = 0usize;
                for chunk in &draft.frozen {
                    if chunk.geometry.is_empty() {
                        continue;
                    }
                    let expected = materialize_rendered(&chunk.geometry, offset, color).unwrap();
                    assert_eq!(
                        format!("{:?}", paths[expected_count].path),
                        format!("{:?}", expected.path.path),
                        "stale frozen chunk path at prefix {i}"
                    );
                    expected_count += 1;
                }
                let tail_geometry = draft.tail.as_ref().expect("tail").1.clone();
                if !tail_geometry.is_empty() {
                    let expected = materialize_rendered(&tail_geometry, offset, color).unwrap();
                    assert_eq!(
                        format!("{:?}", paths[expected_count].path),
                        format!("{:?}", expected.path.path),
                        "stale tail path at prefix {i} (len {n})"
                    );
                    expected_count += 1;
                    let signature = format!("{:?}", paths[expected_count - 1].path);
                    if previous_tail_signature.as_deref() != Some(signature.as_str()) {
                        tail_path_changes += 1;
                    }
                    previous_tail_signature = Some(signature);
                }
                assert_eq!(paths.len(), expected_count, "path count at prefix {i}");

                // Previously frozen chunk paths stay Rc-shared across following
                // samples; only the bounded tail path is re-materialized.
                if let Some(prev) = previous_paths.as_ref() {
                    for index in 0..previous_frozen_len {
                        assert!(
                            Rc::ptr_eq(&prev[index], &paths[index]),
                            "frozen path {index} changed at prefix {i}"
                        );
                    }
                }
                // Full path geometry still equals the committed stroke.
                assert_eq!(
                    draft_combined_geometry(&draft).vertices,
                    InkGeometry::build_stroke(&prefix, vp.zoom)
                        .unwrap()
                        .vertices,
                    "path-visible geometry differs from committed at prefix {i}"
                );
                previous_frozen_len = draft.frozen.len();
            }
            previous_paths = Some(Rc::clone(&paths));
        }

        // The tail path changed for every appended sample after the initial
        // dot, including across both 128-segment chunk boundaries.
        assert_eq!(tail_path_changes, 269, "tail path was reused stale");
        let expected_built_paths = full_stroke.points.len() + draft.frozen.len();
        assert_eq!(draft.built_paths, expected_built_paths);
        assert_eq!(draft.frozen.len(), 2);

        // The released/committed cache materializes the same full geometry
        // that the held draft assembled from its final chunk + tail paths.
        let mut base = InkBaseCache::default();
        let key = InkCacheKey::new(1, &vp, origin, canvas);
        let committed = base.paths(key, std::slice::from_ref(&full_stroke), &vp, origin);
        assert_eq!(committed.len(), 1);
        let full_geometry = InkGeometry::build_stroke(&full_stroke, vp.zoom).unwrap();
        let anchor = (
            vp.pan_x + origin.0 + full_geometry.anchor.0,
            vp.pan_y + origin.1 + full_geometry.anchor.1,
        );
        let committed_path = materialize_rendered(&full_geometry, anchor, color).unwrap();
        assert_eq!(
            format!("{:?}", committed[0].path),
            format!("{:?}", committed_path.path.path),
            "released path must match committed geometry"
        );
        let final_draft = previous_paths.expect("draft paths");
        let expected_tail =
            materialize_rendered(draft.tail.as_ref().expect("tail").1.as_ref(), anchor, color)
                .unwrap();
        assert_eq!(
            format!("{:?}", final_draft.last().unwrap().path),
            format!("{:?}", expected_tail.path.path),
            "final held tail path must be current before release"
        );
    }

    #[test]
    fn draft_chunks_have_no_centerline_holes_and_pressure_endpoints() {
        let source_stroke = curved_stroke(400);
        let zoom = 1.0;
        let full = InkGeometry::build_stroke(&source_stroke, zoom).unwrap();
        let anchor = full.anchor;
        let mapped =
            |i: usize| mapped_sample(source_stroke.points[i], source_stroke.width, zoom, anchor);
        let n = source_stroke.points.len();
        for i in 1..n {
            let c = mapped(i);
            let a = if i == 1 {
                mapped(0)
            } else {
                midpoint(&mapped(i - 1), &mapped(i))
            };
            let b = if i == n - 1 {
                mapped(n - 1)
            } else {
                midpoint(&mapped(i), &mapped(i + 1))
            };
            for t in [0.0, 0.25, 0.5, 0.75, 1.0] {
                let mt = 1.0 - t;
                let p = (
                    mt * mt * a.x + 2.0 * mt * t * c.x + t * t * b.x,
                    mt * mt * a.y + 2.0 * mt * t * c.y + t * t * b.y,
                );
                assert!(
                    geometry_contains(&full, p),
                    "centerline hole at segment {i} t={t} point={p:?}"
                );
            }
        }

        // Dots honour pressure-scaled radius (min 0.4 screen pixels).
        let dot_low =
            InkGeometry::build_stroke(&stroke(vec![point_at(10.0, 20.0, 0.0)], 0xFFFFFF, 4.0), 1.0)
                .unwrap();
        let dot_full =
            InkGeometry::build_stroke(&stroke(vec![point_at(10.0, 20.0, 1.0)], 0xFFFFFF, 4.0), 1.0)
                .unwrap();
        assert!((dot_low.min_x + 0.5).abs() < 1e-3);
        assert!((dot_low.max_x - 0.5).abs() < 1e-3);
        assert!((dot_full.min_x + 2.0).abs() < 1e-3);
        assert!((dot_full.max_x - 2.0).abs() < 1e-3);
        assert!(dot_full.triangle_count() >= 10);

        // Round caps follow the endpoint pressure: thin start, full-width end.
        let ramp = stroke(
            vec![point_at(0.0, 0.0, 0.0), point_at(100.0, 0.0, 1.0)],
            0xFFFFFF,
            4.0,
        );
        let ramp_geo = InkGeometry::build_stroke(&ramp, 1.0).unwrap();
        assert!(
            (ramp_geo.min_x + 0.5).abs() < 0.02,
            "min_x={}",
            ramp_geo.min_x
        );
        assert!(
            (ramp_geo.max_x - 102.0).abs() < 0.02,
            "max_x={}",
            ramp_geo.max_x
        );
    }

    #[test]
    fn base_cache_reuses_geometry_on_pan_edit_erase_and_content_change() {
        let vp = Viewport {
            pan_x: 40.0,
            pan_y: 30.0,
            zoom: 1.0,
        };
        let origin = (10.0, 20.0);
        let canvas = (2000.0, 1000.0);
        let make = |x: f32, color: u32| stroke(horizontal(200.0, x, x + 160.0, 2.0), color, 4.0);
        let strokes = vec![
            make(40.0, 0x24C4E4),
            make(40.0, 0xA6EE4F),
            make(40.0, 0xFFB84D),
        ];
        // Shift the second/third strokes vertically so erase hits only one.
        let mut strokes = strokes;
        for (i, s) in strokes.iter_mut().enumerate() {
            let y = 200.0 + i as f32 * 80.0;
            for p in &mut s.points {
                p.y = y;
            }
        }
        let mut cache = InkBaseCache::default();
        let key = InkCacheKey::new(1, &vp, origin, canvas);
        let first = cache.paths(key, &strokes, &vp, origin);
        assert_eq!(first.len(), 3);
        assert_eq!(cache.built_geometries, 3);
        assert_eq!(cache.built_triangles, cache.total_triangles);
        assert_eq!(cache.built_paths, 3);

        // Unchanged frame: Rc-shared output, no hashing/rebuild side effects
        // beyond the cheap content check.
        let again = cache.paths(key, &strokes, &vp, origin);
        assert!(Rc::ptr_eq(&first, &again));
        assert_eq!(cache.built_geometries, 3);
        assert_eq!(cache.built_paths, 3);

        // Pan: geometry is reused, paths are re-translated, no resplining.
        let pvp = Viewport { pan_x: 70.0, ..vp };
        let pkey = InkCacheKey::new(1, &pvp, origin, canvas);
        let panned = cache.paths(pkey, &strokes, &pvp, origin);
        assert_eq!(panned.len(), 3);
        assert_eq!(cache.built_geometries, 3, "pan must not rebuild geometry");
        assert_eq!(cache.built_paths, 6, "pan translates cached geometry");
        for (a, b) in first.iter().zip(panned.iter()) {
            assert!(!Rc::ptr_eq(a, b), "translated path is a new path");
        }

        // Eraser preview/commit on the middle stroke only.
        let mut scratch = strokes.clone();
        assert!(erase_segment_strokes(
            &mut scratch,
            (120.0, 280.0),
            (120.0, 280.0),
            12.0
        ));
        assert_eq!(scratch.len(), 4, "middle stroke splits into two pieces");
        let ekey = InkCacheKey::new(2, &pvp, origin, canvas);
        let erased = cache.paths(ekey, &scratch, &pvp, origin);
        assert_eq!(erased.len(), 4);
        assert_eq!(
            cache.built_geometries, 5,
            "only the two new split pieces are built"
        );
        assert!(
            Rc::ptr_eq(&panned[0], &erased[0]),
            "untouched first stroke path reused"
        );
        assert!(
            Rc::ptr_eq(&panned[2], &erased[3]),
            "untouched third stroke path reused"
        );
        assert!(!Rc::ptr_eq(&panned[1], &erased[1]));

        // Whole-stroke erase removes one stroke, keeps the rest shared.
        let mut whole = scratch.clone();
        assert!(erase_whole_strokes(
            &mut whole,
            (60.0, 200.0),
            (60.0, 200.0),
            10.0
        ));
        let wkey = InkCacheKey::new(3, &pvp, origin, canvas);
        let whole_paths = cache.paths(wkey, &whole, &pvp, origin);
        assert_eq!(whole_paths.len(), 3);
        assert!(Rc::ptr_eq(&erased[1], &whole_paths[0]));
        assert!(Rc::ptr_eq(&erased[2], &whole_paths[1]));
        assert!(Rc::ptr_eq(&erased[3], &whole_paths[2]));
        assert_eq!(cache.built_geometries, 5);

        // Content change with the same revision still invalidates (never
        // keyed by slice/pointer address): replacing the whole layer with
        // different same-shaped strokes rebuilds.
        let mut replaced = whole.clone();
        for s in &mut replaced {
            s.color = 0xFFFFFF;
        }
        let rkey = InkCacheKey::new(3, &pvp, origin, canvas);
        let replaced_paths = cache.paths(rkey, &replaced, &pvp, origin);
        assert_eq!(replaced_paths.len(), 3);
        assert_eq!(cache.built_geometries, 8);
        assert!(!Rc::ptr_eq(&whole_paths[0], &replaced_paths[0]));

        // Undo restoring the prior ink layer reuses its cached geometry and
        // rendered paths (no rebuild for restored strokes).
        let undo_key = InkCacheKey::new(5, &pvp, origin, canvas);
        let restored = cache.paths(undo_key, &whole, &pvp, origin);
        assert_eq!(cache.built_geometries, 8);
        for (old, new) in whole_paths.iter().zip(restored.iter()) {
            assert!(Rc::ptr_eq(old, new));
        }

        // Zoom change rebuilds geometry at the new scale.
        let width_at = |cache: &InkBaseCache, anchor_x: f32| -> Option<f32> {
            cache
                .entries
                .values()
                .filter(|e| (e.geometry.anchor.0 - anchor_x).abs() < 1e-3)
                .map(|e| e.geometry.max_x - e.geometry.min_x)
                .fold(None, |acc: Option<f32>, w| {
                    Some(acc.map_or(w, |a| a.max(w)))
                })
        };
        let width_1x = width_at(&cache, 40.0).expect("zoom-1 geometry");
        let zvp = Viewport { zoom: 2.0, ..pvp };
        let zkey = InkCacheKey::new(4, &zvp, origin, canvas);
        let zoomed = cache.paths(zkey, &replaced, &zvp, origin);
        assert_eq!(zoomed.len(), 3);
        assert_eq!(cache.built_geometries, 11);
        let width_2x = width_at(&cache, 80.0).expect("zoom-2 geometry");
        assert!(
            (width_2x - 2.0 * width_1x).abs() < 0.2,
            "zoom geometry should scale: 1x={width_1x} 2x={width_2x}"
        );
    }

    #[test]
    fn geometry_translation_is_exact_pan_delta() {
        let vp = Viewport {
            pan_x: 10.0,
            pan_y: 20.0,
            zoom: 1.0,
        };
        let s = stroke(horizontal(100.0, 50.0, 150.0, 2.0), 0x24C4E4, 4.0);
        let base = InkGeometry::build_stroke(&s, 1.0).unwrap();
        let p0 = base.translated_bounds((10.0, 20.0)).unwrap();
        let p1 = base.translated_bounds((35.0, 60.0)).unwrap();
        assert!((p1.0 - p0.0 - 25.0).abs() < 1e-4);
        assert!((p1.1 - p0.1 - 40.0).abs() < 1e-4);
        assert!((p1.2 - p0.2 - 25.0).abs() < 1e-4);
        assert!((p1.3 - p0.3 - 40.0).abs() < 1e-4);

        let mut cache = InkBaseCache::default();
        let origin = (5.0, 7.0);
        let k0 = InkCacheKey::new(1, &vp, origin, (800.0, 600.0));
        let a = cache.paths(k0, std::slice::from_ref(&s), &vp, origin);
        let moved = Viewport {
            pan_x: 35.0,
            pan_y: 60.0,
            zoom: 1.0,
        };
        let k1 = InkCacheKey::new(1, &moved, origin, (800.0, 600.0));
        let b = cache.paths(k1, std::slice::from_ref(&s), &moved, origin);
        assert_eq!(cache.built_geometries, 1);
        assert_eq!(cache.built_paths, 2);
        assert!(!Rc::ptr_eq(&a[0], &b[0]));
    }

    #[test]
    fn cache_culls_offscreen_and_is_bounded() {
        let vp = Viewport {
            pan_x: 0.0,
            pan_y: 0.0,
            zoom: 1.0,
        };
        let origin = (0.0, 0.0);
        let far = stroke(vec![point_at(5000.0, 5000.0, 1.0)], 0x24C4E4, 4.0);
        let mut cache = InkBaseCache::default();
        let key = InkCacheKey::new(1, &vp, origin, (800.0, 600.0));
        let hidden = cache.paths(key, std::slice::from_ref(&far), &vp, origin);
        assert!(hidden.is_empty());
        assert_eq!(cache.built_geometries, 0);

        let panned = Viewport {
            pan_x: -4950.0,
            pan_y: -4950.0,
            zoom: 1.0,
        };
        let pkey = InkCacheKey::new(1, &panned, origin, (800.0, 600.0));
        let visible = cache.paths(pkey, std::slice::from_ref(&far), &panned, origin);
        assert_eq!(visible.len(), 1);
        assert_eq!(cache.built_geometries, 1);

        // Feed many distinct visible strokes across revisions; stale entries
        // must be evicted so the cache stays bounded.
        let mut bound_cache = InkBaseCache::default();
        let mut rev = 0u64;
        for batch in 0..12u32 {
            let mut batch_strokes = Vec::new();
            for i in 0..500u32 {
                let idx = batch * 500 + i;
                batch_strokes.push(stroke(
                    vec![point_at(10.0 + (idx % 100) as f32, 10.0, 1.0)],
                    idx & 0x00FF_FFFF,
                    2.0 + (idx % 5) as f32,
                ));
            }
            rev += 1;
            let key = InkCacheKey::new(rev, &vp, origin, (800.0, 600.0));
            let paths = bound_cache.paths(key, &batch_strokes, &vp, origin);
            assert_eq!(paths.len(), 500);
            assert!(bound_cache.entries.len() <= MAX_CACHE_ENTRIES);
            assert!(bound_cache.total_triangles <= MAX_CACHE_TRIANGLES);
        }
        assert!(bound_cache.entries.len() >= 500);
        assert!(bound_cache.entries.len() <= MAX_CACHE_ENTRIES);
    }

    #[test]
    fn draft_resets_on_new_stroke_and_shorter_or_changed_prefix() {
        let vp = Viewport::default();
        let origin = (0.0, 0.0);
        let canvas = (2000.0, 1000.0);
        let mut draft = InkDraftCache::default();
        let a = curved_stroke(40);
        let _ = draft.paths(&a, &vp, origin, canvas);
        assert_eq!(
            draft_combined_geometry(&draft).vertices,
            InkGeometry::build_stroke(&a, vp.zoom).unwrap().vertices
        );

        // A new stroke sharing the first point but shorter must reset.
        let b = Stroke {
            points: a.points[..12].to_vec(),
            ..a.clone()
        };
        let _ = draft.paths(&b, &vp, origin, canvas);
        assert_eq!(
            draft_combined_geometry(&draft).vertices,
            InkGeometry::build_stroke(&b, vp.zoom).unwrap().vertices
        );

        // Same length but changed last sample must also reset (no stale tail).
        let mut c = b.clone();
        let last = c.points.len() - 1;
        c.points[last].x += 50.0;
        let _ = draft.paths(&c, &vp, origin, canvas);
        assert_eq!(
            draft_combined_geometry(&draft).vertices,
            InkGeometry::build_stroke(&c, vp.zoom).unwrap().vertices
        );

        // Explicit clear forgets the gesture entirely.
        draft.clear();
        assert!(draft.frozen.is_empty());
        assert!(draft.tail.is_none());
        assert_eq!(draft.built_geometries, 0);
    }
}
