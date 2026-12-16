//! Pure gesture recognition for aero's signature interaction.
//!
//! After drawing, the user surrounds a region with a freehand rectangle and
//! double-taps a stylus inside it. This module owns the recognition rules for
//! both gestures, with no timers, GPUI, or other side effects. Ink points and
//! regions live in graph space; `zoom` converts graph units to screen pixels
//! so tolerances and minimum sizes stay constant on screen.

use std::time::Duration;

use crate::graph::InkPoint;

/// Smallest accepted region side, in screen pixels.
pub const MIN_REGION_SCREEN_PX: f32 = 24.0;

/// Maximum deviation from horizontal/vertical accepted as "near-axis-aligned".
const MAX_SKEW_DEG: f64 = 12.0;
/// Distance from a bbox side that still counts as lying on the rectangle, in screen px.
const SIDE_SLOP_PX: f64 = 8.0;
/// Keeps side slop proportional on tiny shapes.
const MAX_SLOP_FRACTION_OF_MIN_SIDE: f64 = 0.20;
/// Maximum start-to-end gap for a closed/near-closed stroke, in screen px.
const CLOSE_SLOP_PX: f64 = 16.0;
/// Maximum start-to-end gap as a fraction of the rectangle's short side.
const MAX_CLOSE_FRACTION_OF_MIN_SIDE: f64 = 0.22;
/// Stroke length relative to bbox perimeter. Circles/ellipses top out near 0.785;
/// rounded or jittered rectangles stay close to 1; scribbles run much longer.
const LENGTH_RATIO_MIN: f64 = 0.86;
const LENGTH_RATIO_MAX: f64 = 1.50;
/// How strongly tangents align to one pair of orthogonal axes.
const MIN_ORIENTATION_COHERENCE: f64 = 0.40;
/// Fraction of samples that must lie near the fitted rectangle boundary.
const MIN_BOUNDARY_FRACTION: f64 = 0.95;
/// Fraction of each side's length covered by samples near that side.
const MIN_SIDE_COVERAGE: f64 = 0.55;
/// Maximum tangent deviation from a side's axis for samples to count as that side.
const MAX_SIDE_TANGENT_DEG: f64 = 20.0;
/// Central part of each side used for tangent-ordered side checks.
const CENTRAL_MARGIN_FRACTION: f64 = 0.20;
/// Ignore side labels that are nearly tied between adjacent sides (corners).
const AMBIGUITY_FRACTION_OF_SLOP: f64 = 0.25;
/// Uniform arc-length samples used for geometry classification.
const RESAMPLE_COUNT: usize = 128;
/// Neighbour span for smoothing tangents over stylus jitter.
const TANGENT_WINDOW_SAMPLES: usize = 2;
/// At least four corners plus the closing sample.
const MIN_POINTS: usize = 5;
/// Maximum ratio between the returned axis-aligned marquee area and the
/// orientation-fitted rectangle area. Near-square hand-drawn shapes stay well
/// under this even at the skew limit; extremely thin rectangles tilted near
/// the limit would otherwise expand into a much larger marquee than the user
/// drew (the editor shows the actual marquee before the double tap).
const MAX_MARQUEE_AREA_EXPANSION: f64 = 1.6;

/// Stylus tap limits used by [`is_tap`] and [`DoubleTap`].
pub const TAP_MAX_DISTANCE_PX: f32 = 12.0;
pub const TAP_MAX_DURATION: Duration = Duration::from_millis(300);
/// Maximum completion-to-completion interval for a double tap.
pub const DOUBLE_TAP_MAX_INTERVAL: Duration = Duration::from_millis(450);
/// Duplicate/stutter events closer than this are ignored rather than paired.
pub const DOUBLE_TAP_MIN_INTERVAL: Duration = Duration::from_millis(30);
/// Maximum travel between the two completed taps, in screen pixels.
pub const DOUBLE_TAP_MAX_DISTANCE_PX: f32 = 24.0;

/// An axis-aligned rectangle in graph space, normalized so `left <= right`
/// and `top <= bottom`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Region {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Region {
    /// Normalize two opposite corners and enforce finite, minimum-screen-size bounds.
    pub fn from_corners(x0: f32, y0: f32, x1: f32, y1: f32, zoom: f32) -> Option<Region> {
        if ![x0, y0, x1, y1, zoom].into_iter().all(f32::is_finite) || zoom <= 0.0 {
            return None;
        }
        let left = x0.min(x1);
        let right = x0.max(x1);
        let top = y0.min(y1);
        let bottom = y0.max(y1);
        let min_side = f64::from(MIN_REGION_SCREEN_PX) / f64::from(zoom);
        let width = right - left;
        let height = bottom - top;
        if !width.is_finite()
            || !height.is_finite()
            || f64::from(width) < min_side
            || f64::from(height) < min_side
        {
            return None;
        }
        Some(Region {
            left,
            top,
            right,
            bottom,
        })
    }

    /// Inclusive hit test; non-finite points never hit.
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }

    pub fn width(&self) -> f32 {
        self.right - self.left
    }

    pub fn height(&self) -> f32 {
        self.bottom - self.top
    }
}

/// True when a completed pointer contact moved little enough and ended quickly
/// enough to be a stylus tap rather than a drag.
pub fn is_tap(distance_px: f32, duration: Duration) -> bool {
    distance_px.is_finite()
        && (0.0..=TAP_MAX_DISTANCE_PX).contains(&distance_px)
        && duration <= TAP_MAX_DURATION
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LastTap {
    x: f32,
    y: f32,
    at: Duration,
}

/// Pairing state for completed stylus taps in screen coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DoubleTap {
    last: Option<LastTap>,
    /// Whether `last` is a live first tap that may complete a pair. After a
    /// successful double tap `last` is kept as a suppression anchor (so
    /// stutter duplicates of the completing tap are ignored) but disarmed;
    /// the next genuine tap starts a fresh pair.
    armed: bool,
}

impl DoubleTap {
    /// Forget any pending first tap.
    pub fn reset(&mut self) {
        self.last = None;
        self.armed = false;
    }

    /// Record a completed tap at screen position `(x, y)` and monotonic
    /// timestamp `at`. Returns true exactly when it completes a double tap,
    /// then resets so a third tap starts a fresh pair.
    pub fn tap(&mut self, x: f32, y: f32, at: Duration) -> bool {
        if !x.is_finite() || !y.is_finite() {
            self.reset();
            return false;
        }
        let current = LastTap { x, y, at };
        let Some(prev) = self.last else {
            self.last = Some(current);
            self.armed = true;
            return false;
        };
        if at < prev.at {
            self.last = Some(current);
            self.armed = true;
            return false;
        }
        let elapsed = at - prev.at;
        if elapsed < DOUBLE_TAP_MIN_INTERVAL {
            // Duplicate or stuttering event: keep the original anchor and its
            // armed state (a first tap stays pairable; a post-success anchor
            // keeps suppressing duplicates of the completing tap).
            return false;
        }
        let dx = f64::from(x) - f64::from(prev.x);
        let dy = f64::from(y) - f64::from(prev.y);
        let distance = dx.hypot(dy);
        if self.armed
            && elapsed <= DOUBLE_TAP_MAX_INTERVAL
            && distance <= f64::from(DOUBLE_TAP_MAX_DISTANCE_PX)
        {
            // Keep the completing tap as a disarmed suppression anchor so a
            // stuttering duplicate cannot become the first tap of a false
            // second double tap.
            self.last = Some(current);
            self.armed = false;
            return true;
        }
        // Too late, too far, or a fresh tap after a completed pair: this tap
        // may begin the next pair.
        self.last = Some(current);
        self.armed = true;
        false
    }
}

/// Recognize a freehand near-axis-aligned rectangle and return its bounding
/// [`Region`]. Returns `None` for open paths, tiny shapes, and non-rectangles.
pub fn recognize_rectangle(points: &[InkPoint], zoom: f32) -> Option<Region> {
    if !zoom.is_finite() || zoom <= 0.0 || points.len() < MIN_POINTS {
        return None;
    }
    if points.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
        return None;
    }
    let pts: Vec<(f64, f64)> = points
        .iter()
        .map(|p| (f64::from(p.x), f64::from(p.y)))
        .collect();
    let length = polyline_length(&pts);
    if !length.is_finite() || length <= 0.0 {
        return None;
    }
    let samples = resample(&pts, RESAMPLE_COUNT, length);
    let (angle, coherence) = dominant_orientation(&samples);
    if !coherence.is_finite() || coherence < MIN_ORIENTATION_COHERENCE {
        return None;
    }
    if angle.abs() > MAX_SKEW_DEG.to_radians() {
        return None;
    }

    let (cos, sin) = (angle.cos(), angle.sin());
    let rotated: Vec<(f64, f64)> = pts
        .iter()
        .map(|&(x, y)| (x * cos + y * sin, -x * sin + y * cos))
        .collect();
    let rotated_samples: Vec<(f64, f64)> = samples
        .iter()
        .map(|&(x, y)| (x * cos + y * sin, -x * sin + y * cos))
        .collect();
    let (u0, u1, v0, v1) = bounds(&rotated)?;
    let width = u1 - u0;
    let height = v1 - v0;
    let min_side = width.min(height);
    if min_side <= 0.0
        || width * f64::from(zoom) < f64::from(MIN_REGION_SCREEN_PX)
        || height * f64::from(zoom) < f64::from(MIN_REGION_SCREEN_PX)
    {
        return None;
    }

    let close_slop =
        (CLOSE_SLOP_PX / f64::from(zoom)).min(MAX_CLOSE_FRACTION_OF_MIN_SIDE * min_side);
    let gap = distance(samples[0], *samples.last()?);
    if gap > close_slop {
        return None;
    }

    let perimeter = 2.0 * (width + height);
    let ratio = length / perimeter;
    if !(LENGTH_RATIO_MIN..=LENGTH_RATIO_MAX).contains(&ratio) {
        return None;
    }

    let side_slop = (SIDE_SLOP_PX / f64::from(zoom)).min(MAX_SLOP_FRACTION_OF_MIN_SIDE * min_side);
    if !sides_support_rectangle(&rotated_samples, (u0, u1, v0, v1), side_slop) {
        return None;
    }

    let (x0, x1, y0, y1) = bounds(&pts)?;
    let rotated_area = width * height;
    let marquee_area = (x1 - x0) * (y1 - y0);
    if !rotated_area.is_finite()
        || !marquee_area.is_finite()
        || rotated_area <= 0.0
        || marquee_area > MAX_MARQUEE_AREA_EXPANSION * rotated_area
    {
        return None;
    }
    Region::from_corners(x0 as f32, y0 as f32, x1 as f32, y1 as f32, zoom)
}

fn polyline_length(points: &[(f64, f64)]) -> f64 {
    points.windows(2).map(|w| distance(w[0], w[1])).sum()
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// Bounds as `(min_x, max_x, min_y, max_y)`.
fn bounds(points: &[(f64, f64)]) -> Option<(f64, f64, f64, f64)> {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(x, y) in points {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    (min_x <= max_x && min_y <= max_y).then_some((min_x, max_x, min_y, max_y))
}

/// Evenly spaced samples along the polyline by arc length, endpoints included.
fn resample(points: &[(f64, f64)], count: usize, total: f64) -> Vec<(f64, f64)> {
    let step = total / (count - 1) as f64;
    let mut out = Vec::with_capacity(count);
    let mut seg = 0usize;
    let mut seg_start = 0.0;
    let mut seg_end = if points.len() > 1 {
        distance(points[0], points[1])
    } else {
        0.0
    };
    for k in 0..count {
        let target = (k as f64 * step).min(total);
        while seg + 2 < points.len() && target > seg_end {
            seg += 1;
            seg_start = seg_end;
            seg_end += distance(points[seg], points[seg + 1]);
        }
        let seg_len = seg_end - seg_start;
        let t = if seg_len > 0.0 {
            ((target - seg_start) / seg_len).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let a = points[seg];
        let b = points[(seg + 1).min(points.len() - 1)];
        out.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
    }
    out
}

/// Circular mean of tangent directions modulo 90 degrees. Returns the angle in
/// `[-45deg, 45deg)` and a 0..1 alignment coherence.
fn dominant_orientation(samples: &[(f64, f64)]) -> (f64, f64) {
    let mut sum_sin = 0.0;
    let mut sum_cos = 0.0;
    let mut count = 0.0;
    for i in 0..samples.len() {
        let prev = samples[i.saturating_sub(TANGENT_WINDOW_SAMPLES)];
        let next = samples[(i + TANGENT_WINDOW_SAMPLES).min(samples.len() - 1)];
        let dx = next.0 - prev.0;
        let dy = next.1 - prev.1;
        if dx == 0.0 && dy == 0.0 {
            continue;
        }
        let angle = dy.atan2(dx);
        sum_sin += (4.0 * angle).sin();
        sum_cos += (4.0 * angle).cos();
        count += 1.0;
    }
    if count == 0.0 {
        return (0.0, 0.0);
    }
    let coherence = sum_sin.hypot(sum_cos) / count;
    let angle = sum_sin.atan2(sum_cos) / 4.0;
    (angle, coherence)
}

/// Verify boundary closeness, per-side coverage, and cyclic side order in the
/// orientation-aligned frame. Bounds are `(u0, u1, v0, v1)` and sides are
/// numbered clockwise: 0 top, 1 right, 2 bottom, 3 left.
fn sides_support_rectangle(
    samples: &[(f64, f64)],
    (u0, u1, v0, v1): (f64, f64, f64, f64),
    slop: f64,
) -> bool {
    let width = u1 - u0;
    let height = v1 - v0;
    let mut near_count = 0usize;
    let mut span_min = [f64::INFINITY; 4];
    let mut span_max = [f64::NEG_INFINITY; 4];
    let mut counts = [0usize; 4];
    let margin_u = CENTRAL_MARGIN_FRACTION * width;
    let margin_v = CENTRAL_MARGIN_FRACTION * height;
    let mut labels = Vec::with_capacity(samples.len());

    let tangent_limit = MAX_SIDE_TANGENT_DEG.to_radians().tan();
    for (i, &(u, v)) in samples.iter().enumerate() {
        // Clockwise side distances: top, right, bottom, left.
        let dist = [v - v0, u1 - u, v1 - v, u - u0];
        let (side, d) = min_side(&dist);
        if d > slop {
            continue;
        }
        near_count += 1;
        let prev = samples[i.saturating_sub(TANGENT_WINDOW_SAMPLES)];
        let next = samples[(i + TANGENT_WINDOW_SAMPLES).min(samples.len() - 1)];
        let (tx, ty) = ((next.0 - prev.0).abs(), (next.1 - prev.1).abs());
        let tangent_aligned = if side % 2 == 0 {
            ty <= tangent_limit * tx && tx > 0.0
        } else {
            tx <= tangent_limit * ty && ty > 0.0
        };
        if !tangent_aligned {
            continue;
        }
        counts[side] += 1;
        let along = if side % 2 == 0 { u } else { v };
        span_min[side] = span_min[side].min(along);
        span_max[side] = span_max[side].max(along);

        let central = match side {
            0 | 2 => along >= u0 + margin_u && along <= u1 - margin_u,
            1 | 3 => along >= v0 + margin_v && along <= v1 - margin_v,
            _ => false,
        };
        let second = dist
            .iter()
            .enumerate()
            .filter(|&(other, _)| other != side)
            .map(|(_, &value)| value)
            .fold(f64::INFINITY, f64::min);
        if central && second - d >= AMBIGUITY_FRACTION_OF_SLOP * slop {
            labels.push(side);
        }
    }

    let total = samples.len() as f64;
    if total == 0.0 || (near_count as f64) / total < MIN_BOUNDARY_FRACTION {
        return false;
    }
    for side in 0..4 {
        let side_len = if side % 2 == 0 { width } else { height };
        if counts[side] < 3 || span_max[side] - span_min[side] < MIN_SIDE_COVERAGE * side_len {
            return false;
        }
    }
    sides_in_cyclic_order(&labels)
}

fn min_side(dist: &[f64; 4]) -> (usize, f64) {
    let mut side = 0;
    let mut best = dist[0];
    for (index, &value) in dist.iter().enumerate().skip(1) {
        if value < best {
            side = index;
            best = value;
        }
    }
    (side, best)
}

/// Compress side labels into runs and require all four sides exactly once in
/// clockwise or counter-clockwise order, ignoring isolated corner flips.
fn sides_in_cyclic_order(labels: &[usize]) -> bool {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for &label in labels {
        match runs.last_mut() {
            Some(last) if last.0 == label => last.1 += 1,
            _ => runs.push((label, 1)),
        }
    }
    let mut changed = true;
    while changed && runs.len() > 2 {
        changed = false;
        let mut i = 0;
        while i < runs.len() && runs.len() > 2 {
            let prev = runs[(i + runs.len() - 1) % runs.len()].0;
            let next = runs[(i + 1) % runs.len()].0;
            if runs[i].1 < 2 && prev == next && runs[i].0 != prev {
                runs.remove(i);
                changed = true;
                if i > 0 && runs[i - 1].0 == runs[i % runs.len()].0 {
                    let count = runs.remove(i % runs.len()).1;
                    let prev = (i + runs.len() - 1) % runs.len();
                    runs[prev].1 += count;
                }
            } else {
                i += 1;
            }
        }
    }
    let mut sides: Vec<usize> = Vec::new();
    for (side, _) in runs {
        if sides.last() != Some(&side) {
            sides.push(side);
        }
    }
    if sides.len() > 1 && sides.first() == sides.last() {
        sides.pop();
    }
    if sides.len() != 4 {
        return false;
    }
    let mut seen = [false; 4];
    for &side in &sides {
        if side >= 4 || seen[side] {
            return false;
        }
        seen[side] = true;
    }
    let step = (sides[1] + 4 - sides[0]) % 4;
    if step != 1 && step != 3 {
        return false;
    }
    (0..4).all(|i| (sides[(i + 1) % 4] + 4 - sides[i]) % 4 == step)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn pt(x: f32, y: f32) -> InkPoint {
        InkPoint {
            x,
            y,
            pressure: 0.5,
        }
    }

    fn to_points(path: &[(f32, f32)]) -> Vec<InkPoint> {
        path.iter().map(|&(x, y)| pt(x, y)).collect()
    }

    /// Clockwise closed outline; per_side=1 gives corners plus closure.
    fn outline(l: f32, t: f32, r: f32, b: f32, per_side: usize) -> Vec<(f32, f32)> {
        let corners = [(l, t), (r, t), (r, b), (l, b)];
        let mut out = Vec::new();
        for i in 0..4 {
            let a = corners[i];
            let c = corners[(i + 1) % 4];
            for k in 0..per_side {
                let f = k as f32 / per_side as f32;
                out.push((a.0 + (c.0 - a.0) * f, a.1 + (c.1 - a.1) * f));
            }
        }
        out.push(corners[0]);
        out
    }

    fn rotate_start(closed: &[(f32, f32)], start: usize) -> Vec<(f32, f32)> {
        let cycle = &closed[..closed.len() - 1];
        let n = cycle.len();
        let mut out: Vec<(f32, f32)> = (0..n).map(|i| cycle[(start + i) % n]).collect();
        out.push(out[0]);
        out
    }

    fn reverse_closed(closed: &[(f32, f32)], start: usize) -> Vec<(f32, f32)> {
        let n = closed.len() - 1;
        let mut out: Vec<(f32, f32)> = (0..n).map(|i| closed[(start + n - i) % n]).collect();
        out.push(out[0]);
        out
    }

    fn rotate_about(path: &[(f32, f32)], cx: f32, cy: f32, deg: f32) -> Vec<(f32, f32)> {
        let rad = deg.to_radians();
        let (s, c) = (rad.sin(), rad.cos());
        path.iter()
            .map(|&(x, y)| {
                let dx = x - cx;
                let dy = y - cy;
                (cx + dx * c - dy * s, cy + dx * s + dy * c)
            })
            .collect()
    }

    fn rounded_outline(
        l: f32,
        t: f32,
        r: f32,
        b: f32,
        radius: f32,
        steps: usize,
    ) -> Vec<(f32, f32)> {
        let mut out = Vec::new();
        // Clockwise: top edge, top-right arc, right edge, etc.
        let edges = [
            ((l + radius, t), (r - radius, t)),
            ((r, t + radius), (r, b - radius)),
            ((r - radius, b), (l + radius, b)),
            ((l, b - radius), (l, t + radius)),
        ];
        let centers = [
            (r - radius, t + radius, -90.0f32),
            (r - radius, b - radius, 0.0),
            (l + radius, b - radius, 90.0),
            (l + radius, t + radius, 180.0),
        ];
        for i in 0..4 {
            let (a, c) = edges[i];
            for k in 0..steps {
                let f = k as f32 / steps as f32;
                out.push((a.0 + (c.0 - a.0) * f, a.1 + (c.1 - a.1) * f));
            }
            let (ox, oy, start) = centers[i];
            for k in 0..steps {
                let f = k as f32 / steps as f32;
                let ang = (start + 90.0 * f).to_radians();
                out.push((ox + radius * ang.cos(), oy + radius * ang.sin()));
            }
        }
        out.push(out[0]);
        out
    }

    fn lcg(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*state >> 33) as f32) / (u32::MAX as f32) * 2.0 - 1.0
    }

    fn circle(cx: f32, cy: f32, rx: f32, ry: f32, n: usize) -> Vec<(f32, f32)> {
        let mut out: Vec<(f32, f32)> = (0..n)
            .map(|i| {
                let a = std::f32::consts::TAU * i as f32 / n as f32;
                (cx + rx * a.cos(), cy + ry * a.sin())
            })
            .collect();
        out.push(out[0]);
        out
    }

    fn triangle(path: &[(f32, f32)], per_side: usize) -> Vec<(f32, f32)> {
        let mut out = Vec::new();
        for i in 0..3 {
            let a = path[i];
            let b = path[(i + 1) % 3];
            for k in 0..per_side {
                let f = k as f32 / per_side as f32;
                out.push((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f));
            }
        }
        out.push(out[0]);
        out
    }

    #[test]
    fn region_normalizes_and_checks_hit_edges() {
        let r = Region::from_corners(40.0, 50.0, 14.0, 20.0, 1.0).unwrap();
        assert_eq!(
            r,
            Region {
                left: 14.0,
                top: 20.0,
                right: 40.0,
                bottom: 50.0
            }
        );
        assert_eq!(r.width(), 26.0);
        assert_eq!(r.height(), 30.0);
        for &(x, y) in &[
            (14.0, 20.0),
            (40.0, 50.0),
            (14.0, 50.0),
            (40.0, 20.0),
            (27.0, 35.0),
        ] {
            assert!(r.contains(x, y), "hit {x},{y}");
        }
        for &(x, y) in &[(13.99, 35.0), (40.01, 35.0), (27.0, 19.99), (27.0, 50.01)] {
            assert!(!r.contains(x, y), "miss {x},{y}");
        }
        assert!(!r.contains(f32::NAN, 35.0));
        assert!(!r.contains(27.0, f32::INFINITY));
        assert!(Region::from_corners(0.0, 0.0, 20.0, 30.0, 1.0).is_none());
    }

    #[test]
    fn region_enforces_minimum_screen_size_and_finite_inputs() {
        assert!(Region::from_corners(0.0, 0.0, 24.0, 24.0, 1.0).is_some());
        assert!(Region::from_corners(0.0, 0.0, 23.9, 24.0, 1.0).is_none());
        // At 2x zoom, 12 graph units are 24 screen pixels.
        assert!(Region::from_corners(0.0, 0.0, 12.0, 12.0, 2.0).is_some());
        assert!(Region::from_corners(0.0, 0.0, 11.5, 12.0, 2.0).is_none());
        assert!(Region::from_corners(0.0, 0.0, 30.0, 30.0, 0.0).is_none());
        assert!(Region::from_corners(0.0, 0.0, 30.0, 30.0, -1.0).is_none());
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(Region::from_corners(bad, 0.0, 30.0, 30.0, 1.0).is_none());
            assert!(Region::from_corners(0.0, 0.0, 30.0, 30.0, bad).is_none());
        }
        assert!(Region::from_corners(-3.4e38, 0.0, 3.4e38, 30.0, 1.0).is_none());
    }

    #[test]
    fn is_tap_checks_distance_duration_and_bad_values() {
        assert!(is_tap(0.0, ms(0)));
        assert!(is_tap(12.0, ms(300)));
        assert!(!is_tap(12.01, ms(100)));
        assert!(!is_tap(2.0, ms(301)));
        assert!(!is_tap(-1.0, ms(50)));
        assert!(!is_tap(f32::NAN, ms(50)));
        assert!(!is_tap(f32::INFINITY, ms(50)));
    }

    #[test]
    fn double_tap_pairs_close_taps_and_resets_after_success() {
        let mut dt = DoubleTap::default();
        assert!(!dt.tap(100.0, 100.0, ms(0)));
        assert!(dt.tap(112.0, 105.0, ms(250)));
        // Reset after success: third tap starts a new pair.
        assert!(!dt.tap(113.0, 105.0, ms(400)));
        assert!(dt.tap(110.0, 108.0, ms(600)));
        // Explicit reset drops a pending first tap.
        assert!(!dt.tap(50.0, 50.0, ms(1_000)));
        dt.reset();
        assert!(!dt.tap(50.0, 50.0, ms(1_100)));
        assert!(dt.tap(50.0, 50.0, ms(1_300)));
    }

    #[test]
    fn double_tap_rejects_timeout_far_and_duplicate_events() {
        let mut dt = DoubleTap::default();
        assert!(!dt.tap(0.0, 0.0, ms(0)));
        assert!(!dt.tap(0.0, 0.0, ms(451)));
        // The late tap became the new first tap.
        assert!(dt.tap(10.0, 10.0, ms(700)));

        let mut dt = DoubleTap::default();
        assert!(!dt.tap(0.0, 0.0, ms(0)));
        // Too far: does not pair, becomes new first.
        assert!(!dt.tap(24.1, 0.0, ms(200)));
        assert!(dt.tap(24.1, 20.0, ms(400)));

        let mut dt = DoubleTap::default();
        assert!(!dt.tap(5.0, 5.0, ms(1_000)));
        // Same-timestamp / stuttering duplicate is ignored, not paired.
        assert!(!dt.tap(5.0, 5.0, ms(1_000)));
        assert!(!dt.tap(6.0, 5.0, ms(1_010)));
        // Original first tap still pairs with a genuine second tap.
        assert!(dt.tap(5.0, 5.0, ms(1_250)));

        let mut dt = DoubleTap::default();
        assert!(!dt.tap(f32::NAN, 0.0, ms(0)));
        assert!(!dt.tap(0.0, 0.0, ms(100)));
        assert!(!dt.tap(0.0, 0.0, ms(50))); // backwards time restarts
        assert!(dt.tap(1.0, 1.0, ms(200)));
    }

    #[test]
    fn double_tap_ignores_duplicate_completion_without_allowing_second_pair_or_false_reset() {
        let mut dt = DoubleTap::default();
        assert!(!dt.tap(0.0, 0.0, ms(0)));
        assert!(dt.tap(0.0, 0.0, ms(200)));
        // A stutter duplicate of the completing tap must stay suppressed and
        // must not become the anchor for a second double tap at 450ms.
        assert!(!dt.tap(0.0, 0.0, ms(210)));
        assert!(!dt.tap(0.0, 0.0, ms(450)));
        // The tap at 450ms is a fresh first tap and can pair normally later.
        assert!(dt.tap(0.0, 0.0, ms(650)));

        // Explicit reset clears the suppression anchor too.
        let mut dt = DoubleTap::default();
        assert!(!dt.tap(0.0, 0.0, ms(0)));
        assert!(dt.tap(0.0, 0.0, ms(200)));
        dt.reset();
        assert!(!dt.tap(0.0, 0.0, ms(210)));
        assert!(dt.tap(0.0, 0.0, ms(410)));

        // Duplicate suppression still preserves a genuine first tap.
        let mut dt = DoubleTap::default();
        assert!(!dt.tap(0.0, 0.0, ms(1_000)));
        assert!(!dt.tap(0.0, 0.0, ms(1_010)));
        assert!(dt.tap(0.0, 0.0, ms(1_200)));
    }

    #[test]
    fn bounds_marquee_expansion_for_thin_tilted_rectangles() {
        let skinny = outline(0.0, 0.0, 200.0, 30.0, 25);
        let center = (100.0, 15.0);
        // 11 degrees of tilt would expand this 200x30 shape's axis-aligned
        // marquee by >2x in area; reject that pathological expansion.
        let steep = rotate_about(&skinny, center.0, center.1, 11.0);
        assert!(
            recognize_rectangle(&to_points(&steep), 1.0).is_none(),
            "thin 11-degree tilted rectangle should not yield a >2x marquee"
        );
        // A small hand-drawn tilt of the same thin shape stays usable.
        let mild = rotate_about(&skinny, center.0, center.1, 3.0);
        let region = recognize_rectangle(&to_points(&mild), 1.0)
            .expect("small tilt of a thin rectangle should still be recognized");
        let area = f64::from(region.width()) * f64::from(region.height());
        assert!(area <= 1.6 * (200.0 * 30.0) + 1.0, "area {area}");
        // Ordinary near-square shapes remain tolerated near the skew limit.
        let square = outline(0.0, 0.0, 200.0, 200.0, 25);
        let tilted_square = rotate_about(&square, 100.0, 100.0, 11.5);
        assert!(
            recognize_rectangle(&to_points(&tilted_square), 1.0).is_some(),
            "near-square rectangle at 11.5 degrees should remain accepted"
        );
    }

    #[test]
    fn recognizes_clean_rectangles_from_any_start_and_direction() {
        let closed = outline(10.0, 20.0, 130.0, 100.0, 20);
        for start in [0, 3, 17, 31, 55] {
            let expect = Region::from_corners(10.0, 20.0, 130.0, 100.0, 1.0).unwrap();
            let cw = to_points(&rotate_start(&closed, start));
            let ccw = to_points(&reverse_closed(&closed, start));
            assert_eq!(
                recognize_rectangle(&cw, 1.0),
                Some(expect),
                "cw start {start}"
            );
            assert_eq!(
                recognize_rectangle(&ccw, 1.0),
                Some(expect),
                "ccw start {start}"
            );
        }
    }

    #[test]
    fn recognizes_sparse_closed_and_near_closed_rectangles() {
        let sparse = outline(50.0, 60.0, 170.0, 150.0, 1); // 4 corners + repeat
        assert_eq!(sparse.len(), 5);
        let r = recognize_rectangle(&to_points(&sparse), 1.0).unwrap();
        assert_eq!(
            (r.left, r.top, r.right, r.bottom),
            (50.0, 60.0, 170.0, 150.0)
        );

        // Stop one dense sample short of the start: a small natural gap.
        let dense = outline(50.0, 60.0, 170.0, 150.0, 10);
        let mut near = dense[..dense.len() - 1].to_vec();
        near.push((50.0 + 6.0, 60.0 + 0.0)); // near start but slightly off
        let near = rotate_start(&near, 7);
        assert!(recognize_rectangle(&to_points(&near), 1.0).is_some());

        // Slightly overshot past the start along the top edge.
        let mut over = outline(50.0, 60.0, 170.0, 150.0, 15);
        over.push((62.0, 60.0));
        assert!(recognize_rectangle(&to_points(&over), 1.0).is_some());
    }

    #[test]
    fn recognizes_rounded_corners_and_modest_skew() {
        let rounded = rounded_outline(40.0, 40.0, 200.0, 160.0, 16.0, 8);
        let pts = to_points(&rounded);
        let r = recognize_rectangle(&pts, 1.0).unwrap();
        assert!(r.contains(40.0, 40.0) && r.contains(200.0, 160.0));

        let plain = outline(-40.0, -30.0, 60.0, 50.0, 25);
        let center = (10.0, 10.0);
        for deg in [-8.0, -3.0, 4.0, 10.0] {
            let tilted = rotate_about(&plain, center.0, center.1, deg);
            let r = recognize_rectangle(&to_points(&tilted), 1.0);
            assert!(r.is_some(), "rotation {deg} should be accepted");
        }
        for deg in [20.0, 45.0, 75.0] {
            let tilted = rotate_about(&plain, center.0, center.1, deg);
            assert!(
                recognize_rectangle(&to_points(&tilted), 1.0).is_none(),
                "rotation {deg} should be rejected as not axis-aligned"
            );
        }
    }

    #[test]
    fn tolerates_stylus_jitter_uneven_sampling_and_pressure() {
        let base = outline(10.0, 15.0, 190.0, 145.0, 35);
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut noisy = Vec::new();
        for (i, &(x, y)) in base.iter().enumerate() {
            // Uneven sampling: drop some samples, duplicate others.
            if i % 11 == 5 && i + 2 < base.len() {
                continue;
            }
            let jx = lcg(&mut state) * 1.6;
            let jy = lcg(&mut state) * 1.6;
            let pressure = (lcg(&mut state) * 0.5 + 0.5).abs();
            noisy.push(InkPoint {
                x: x + jx,
                y: y + jy,
                pressure,
            });
            if i % 13 == 7 {
                noisy.push(InkPoint {
                    x: x + jx,
                    y: y + jy,
                    pressure: 1.0 - pressure,
                });
            }
        }
        assert!(recognize_rectangle(&noisy, 1.0).is_some());

        // Sparse noisy corners + mid-side points.
        let sparse = outline(30.0, 40.0, 180.0, 140.0, 3);
        let jittered: Vec<InkPoint> = sparse
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| InkPoint {
                x: x + if i % 2 == 0 { 0.8 } else { -0.7 },
                y: y + if i % 3 == 0 { -0.9 } else { 0.6 },
                pressure: 0.0,
            })
            .collect();
        assert!(recognize_rectangle(&jittered, 1.0).is_some());

        // Pressure is unrelated to geometry.
        let mut pressured = to_points(&outline(10.0, 10.0, 110.0, 90.0, 20));
        for (i, p) in pressured.iter_mut().enumerate() {
            p.pressure = if i % 2 == 0 { 0.0 } else { 1.0 };
        }
        assert!(recognize_rectangle(&pressured, 1.0).is_some());
    }

    #[test]
    fn zoom_scales_minimum_size_and_jitter_slop() {
        // 10x10 graph units: too small at 1x, big enough (30px) at 3x.
        let small = outline(0.0, 0.0, 10.0, 10.0, 12);
        assert!(recognize_rectangle(&to_points(&small), 1.0).is_none());
        let r = recognize_rectangle(&to_points(&small), 3.0).unwrap();
        assert_eq!((r.left, r.top, r.right, r.bottom), (0.0, 0.0, 10.0, 10.0));

        // Jitter scales in screen px: 3 graph units at 3x zoom is 9px (too
        // much), while the same 3 graph units is 3px at 1x zoom (fine).
        let base = outline(0.0, 0.0, 80.0, 80.0, 25);
        let spiky: Vec<(f32, f32)> = base
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| {
                let bump = if i % 5 == 0 { 3.0 } else { 0.0 };
                (x + bump, y - bump)
            })
            .collect();
        assert!(recognize_rectangle(&to_points(&spiky), 1.0).is_some());
        assert!(recognize_rectangle(&to_points(&spiky), 3.0).is_none());
        assert!(recognize_rectangle(&to_points(&base), 0.0).is_none());
        assert!(recognize_rectangle(&to_points(&base), f32::NAN).is_none());
    }

    #[test]
    fn rejects_circles_ellipses_and_triangles() {
        for &(rx, ry) in &[
            (15.0, 15.0),
            (25.0, 25.0),
            (60.0, 60.0),
            (100.0, 100.0),
            (90.0, 45.0),
            (45.0, 90.0),
            (130.0, 35.0),
        ] {
            let pts = to_points(&circle(200.0, 200.0, rx, ry, 160));
            assert!(
                recognize_rectangle(&pts, 1.0).is_none(),
                "ellipse {rx}x{ry} should be rejected"
            );
        }
        let triangles = [
            [(20.0, 20.0), (140.0, 20.0), (20.0, 120.0)],
            [(20.0, 120.0), (80.0, 20.0), (140.0, 120.0)],
            [(80.0, 10.0), (150.0, 120.0), (10.0, 120.0)],
        ];
        for tri in triangles {
            let pts = to_points(&triangle(&tri, 40));
            assert!(recognize_rectangle(&pts, 1.0).is_none(), "triangle {tri:?}");
        }
        // Pill/stadium shape: straight top and bottom with semicircular ends.
        let mut pill = Vec::new();
        let (l, t, r, b) = (20.0f32, 60.0f32, 220.0f32, 90.0f32);
        let rad = (b - t) / 2.0;
        for i in 0..40 {
            let f = i as f32 / 40.0;
            pill.push((l + rad + (r - l - 2.0 * rad) * f, t));
        }
        for i in 0..40 {
            let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / 40.0;
            pill.push((r - rad + rad * a.cos(), t + rad + rad * a.sin()));
        }
        for i in 0..40 {
            let f = i as f32 / 40.0;
            pill.push((r - rad - (r - l - 2.0 * rad) * f, b));
        }
        for i in 0..40 {
            let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * i as f32 / 40.0;
            pill.push((l + rad + rad * a.cos(), t + rad + rad * a.sin()));
        }
        pill.push(pill[0]);
        assert!(
            recognize_rectangle(&to_points(&pill), 1.0).is_none(),
            "pill shape"
        );
    }

    #[test]
    fn rejects_open_paths_lines_scribbles_and_tiny_shapes() {
        // Open rectangle: missing left side.
        let open = [(20.0, 20.0), (140.0, 20.0), (140.0, 120.0), (20.0, 120.0)];
        let mut open_pts = Vec::new();
        for i in 0..3 {
            let a = open[i];
            let b = open[i + 1];
            for k in 0..25 {
                let f = k as f32 / 25.0;
                open_pts.push((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f));
            }
        }
        open_pts.push(open[3]);
        assert!(recognize_rectangle(&to_points(&open_pts), 1.0).is_none());

        // Open square with a large corner gap.
        let closed = outline(20.0, 20.0, 140.0, 140.0, 20);
        let cut = closed[..closed.len() * 3 / 4].to_vec();
        assert!(recognize_rectangle(&to_points(&cut), 1.0).is_none());

        // Line and back-and-forth line.
        let line: Vec<InkPoint> = (0..40).map(|i| pt(i as f32 * 4.0, 50.0)).collect();
        assert!(recognize_rectangle(&line, 1.0).is_none());
        let mut doubled: Vec<InkPoint> = (0..30).map(|i| pt(i as f32 * 4.0, 50.0)).collect();
        doubled.extend((0..30).rev().map(|i| pt(i as f32 * 4.0, 50.5)));
        assert!(recognize_rectangle(&doubled, 1.0).is_none());

        // Tiny 16px square.
        let tiny = outline(0.0, 0.0, 16.0, 16.0, 8);
        assert!(recognize_rectangle(&to_points(&tiny), 1.0).is_none());

        // Scribble: looping figure-eight.
        let mut scribble: Vec<InkPoint> = (0..180)
            .map(|i| {
                let t = i as f32 / 180.0 * std::f32::consts::TAU * 2.0;
                pt(100.0 + 60.0 * t.sin(), 100.0 + 40.0 * (2.0 * t).sin())
            })
            .collect();
        let first = scribble[0];
        scribble.push(first);
        assert!(recognize_rectangle(&scribble, 1.0).is_none());

        // Zigzag scribble covering the bounding box.
        let mut zigzag = Vec::new();
        for i in 0..20 {
            let y = 10.0 + i as f32 * 5.0;
            zigzag.push(pt(20.0, y));
            zigzag.push(pt(160.0, y + 2.0));
        }
        zigzag.push(zigzag[0]);
        assert!(recognize_rectangle(&zigzag, 1.0).is_none());

        // Random scribble inside a square.
        let mut state = 42u64;
        let mut random = Vec::new();
        let mut x = 80.0;
        let mut y = 80.0;
        for _ in 0..160 {
            x += lcg(&mut state) * 18.0;
            y += lcg(&mut state) * 18.0;
            x = x.clamp(20.0, 160.0);
            y = y.clamp(20.0, 160.0);
            random.push(pt(x, y));
        }
        random.push(random[0]);
        assert!(recognize_rectangle(&random, 1.0).is_none());

        // Degenerate lists and non-finite points.
        assert!(recognize_rectangle(&[], 1.0).is_none());
        assert!(recognize_rectangle(&[pt(0.0, 0.0)], 1.0).is_none());
        let rect = to_points(&outline(10.0, 10.0, 110.0, 90.0, 10));
        let mut bad = rect.clone();
        bad[3].x = f32::NAN;
        assert!(recognize_rectangle(&bad, 1.0).is_none());
        let mut bad = rect.clone();
        bad[7].y = f32::INFINITY;
        assert!(recognize_rectangle(&bad, 1.0).is_none());
        let zero: Vec<InkPoint> = (0..10).map(|_| pt(5.0, 5.0)).collect();
        assert!(recognize_rectangle(&zero, 1.0).is_none());
    }

    #[test]
    fn enforces_minimum_shape_size_on_screen_and_handles_duplicate_samples() {
        let exact = outline(0.0, 0.0, 24.0, 24.0, 12);
        assert!(recognize_rectangle(&to_points(&exact), 1.0).is_some());
        let small = outline(0.0, 0.0, 23.5, 40.0, 12);
        assert!(recognize_rectangle(&to_points(&small), 1.0).is_none());
        let scaled = outline(0.0, 0.0, 12.0, 12.0, 12);
        assert!(recognize_rectangle(&to_points(&scaled), 2.0).is_some());
        assert!(recognize_rectangle(&to_points(&scaled), 1.9).is_none());

        // Heavy duplicate samples and uneven speeds still trace one rectangle.
        let base = outline(10.0, 12.0, 140.0, 105.0, 18);
        let mut uneven = Vec::new();
        for (i, &(x, y)) in base.iter().enumerate() {
            uneven.push(pt(x, y));
            if i % 3 == 0 {
                uneven.push(pt(x, y));
            }
            if i % 7 == 0 {
                for _ in 0..4 {
                    uneven.push(pt(x, y));
                }
            }
        }
        assert!(recognize_rectangle(&uneven, 1.0).is_some());
    }

    #[test]
    fn accepts_modest_shear_but_rejects_jittered_curves_and_wide_gaps() {
        // Parallelogram: horizontal top/bottom, vertical sides lean ~5 degrees.
        let base = outline(20.0, 20.0, 140.0, 120.0, 25);
        let sheared: Vec<(f32, f32)> = base
            .iter()
            .map(|&(x, y)| (x + (y - 20.0) * 0.09, y))
            .collect();
        assert!(recognize_rectangle(&to_points(&sheared), 1.0).is_some());

        // Jagged circle: more path length, still not a rectangle.
        let clean = circle(100.0, 100.0, 55.0, 55.0, 180);
        let mut state = 0xfeed_face_cafe_beefu64;
        let jagged: Vec<(f32, f32)> = clean
            .iter()
            .map(|&(x, y)| (x + lcg(&mut state) * 3.0, y + lcg(&mut state) * 3.0))
            .collect();
        assert!(recognize_rectangle(&to_points(&jagged), 1.0).is_none());

        // Closed square with a gap wider than closure tolerance.
        let closed = outline(20.0, 20.0, 140.0, 140.0, 20);
        let gap = closed[..closed.len() - 6].to_vec();
        assert!(recognize_rectangle(&to_points(&gap), 1.0).is_none());

        // Large overshoot is no longer a slight overshoot.
        let mut overshot = outline(20.0, 20.0, 140.0, 140.0, 20);
        overshot.push((60.0, 20.0));
        assert!(recognize_rectangle(&to_points(&overshot), 1.0).is_none());
    }

    #[test]
    fn recognized_region_contains_edges_and_bounds_ink() {
        let closed = outline(10.0, 20.0, 130.0, 100.0, 20);
        let r = recognize_rectangle(&to_points(&rotate_start(&closed, 7)), 1.0).unwrap();
        assert!(r.contains(r.left, r.top));
        assert!(r.contains(r.right, r.bottom));
        assert!(r.contains(10.0, 20.0));
        assert!(r.contains(130.0, 100.0));
        assert!(!r.contains(9.0, 50.0));
    }
}
