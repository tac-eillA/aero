//! Pure-Rust graph-only rasterizer for aperture-free region captures.
//!
//! Everything is drawn with `tiny-skia` primitives into an in-memory pixmap
//! whose bounds are the exact selected region. No desktop window, screenshot
//! API, clipboard, or external process is involved.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, anyhow, bail};
use sha2::{Digest, Sha256};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Mask, Paint, Path,
    PathBuilder, Pixmap, PixmapPaint, Point, Rect, Shader, SpreadMode, Stroke as SkStroke,
    Transform,
};

use crate::capture::palette::{self, KindPalette};
use crate::capture::text;
use crate::graph::{Graph, MAX_IMAGE_PIXELS, Node, NodeId, NodeKind, StoredImage};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PortSide {
    Input,
    Output,
}

// ---------------------------------------------------------------------------
// Limits and shared geometry
// ---------------------------------------------------------------------------

pub(crate) const MAX_VISIBLE_NODES: usize = 512;
pub(crate) const MAX_VISIBLE_EDGES: usize = 4_096;
/// Legacy per-capture image count (now also the global thumbnail cache entry
/// budget). Reaching it never drops valid thumbnails: work is bounded by the
/// decode-pixel budget, cache entries are evicted LRU only when not reused by
/// the current render, and an entry that cannot fit is simply kept in that
/// render's local memo instead of churning the cache.
#[allow(dead_code)]
pub(crate) const MAX_DECODED_THUMBS: usize = 128;
pub(crate) const MAX_RASTER_WORK: u64 = 1_200_000_000;
const MAX_INK_SAMPLES: usize = 1_000_000;

/// Maximum number of decoded thumbnails retained between captures.
pub(crate) const MAX_THUMB_CACHE_ENTRIES: usize = 128;
/// Maximum total RGBA bytes retained in the cross-capture thumbnail cache.
/// A single worst-case 256x256 thumbnail is 256 KiB, so 128 entries fit in
/// this 32 MiB budget.
pub(crate) const MAX_THUMB_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Total source pixels decoded for thumbnails within one *cold* capture.
/// Cache hits consume no decode budget: four uncached 40 MP images exactly use
/// the 160 MP budget and a warm repeat of those same images decodes zero
/// pixels. If a render needs more uncached pixels than this, it returns an
/// explicit error before decoding past the limit rather than omitting a
/// thumbnail or substituting a placeholder, and a later retry can complete
/// using the thumbnails already cached by the partial first pass.
pub(crate) const MAX_CAPTURE_DECODE_PIXELS: u64 = 4 * MAX_IMAGE_PIXELS;
/// Decoder allocation ceiling aligned with the 40 MP graph image cap. An RGBA
/// 16-bit 40 MP image needs 320 MiB, leaving headroom for decoder state.
const MAX_THUMB_DECODE_ALLOC: u64 = 512 * 1024 * 1024;
/// Longest edge of a cached thumbnail, matching editor thumbnail rendering.
const THUMB_MAX_EDGE: u32 = 256;

// Card geometry mirrored from editor/geometry.rs (world units at zoom 1).
pub(crate) const NODE_W: f64 = 236.0;
const HEADER_H: f64 = 30.0;

fn card_height(kind: NodeKind) -> f64 {
    match kind {
        NodeKind::Function => 118.0,
        NodeKind::System => 108.0,
        NodeKind::Note => 128.0,
    }
}

fn kind_letter(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Function => "F",
        NodeKind::System => "S",
        NodeKind::Note => "N",
    }
}

/// Output pixel mapping for a region: uniform scale, origin at region top-left.
///
/// `width`/`height` are the exact fractional pixel extents of the selected
/// world rectangle (not the integer pixmap dimensions, which are their ceil).
/// `zoom` is the editor viewport zoom used to mirror its visible card
/// presentation; screen-sized editor metrics are converted to capture pixels
/// with [`View::screen_len`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct View {
    pub left: f64,
    pub top: f64,
    pub scale: f64,
    pub zoom: f64,
    pub width: f64,
    pub height: f64,
}

impl View {
    #[inline]
    fn px(&self, x: f64, y: f64) -> (f64, f64) {
        ((x - self.left) * self.scale, (y - self.top) * self.scale)
    }
    /// Convert an editor screen-pixel metric at the captured viewport zoom
    /// into capture output pixels.
    #[inline]
    fn screen_len(&self, screen_px: f64) -> f64 {
        screen_px * self.scale / self.zoom
    }
    #[inline]
    fn world_width(&self) -> f64 {
        self.width / self.scale
    }
    #[inline]
    fn world_height(&self) -> f64 {
        self.height / self.scale
    }
    #[inline]
    fn clip_rect(&self) -> ClipRect {
        ClipRect {
            min_x: 0.0,
            min_y: 0.0,
            max_x: self.width,
            max_y: self.height,
        }
    }
}

/// Create an exact fractional clip mask for the region's true pixel bounds.
/// Pixels outside the selected extents have zero coverage; a partially
/// covered edge pixel gets its exact fractional area.
pub(crate) fn exact_clip_mask(
    width: u32,
    height: u32,
    exact_width: f64,
    exact_height: f64,
) -> Option<Mask> {
    let mut mask = Mask::new(width, height)?;
    let data = mask.data_mut();
    for y in 0..height {
        let cy = (exact_height - f64::from(y)).clamp(0.0, 1.0);
        if cy <= 0.0 {
            continue;
        }
        let row = y as usize * width as usize;
        for x in 0..width {
            let cx = (exact_width - f64::from(x)).clamp(0.0, 1.0);
            if cx <= 0.0 {
                continue;
            }
            let coverage = (cx * cy * 255.0).round().clamp(0.0, 255.0) as u8;
            data[row + x as usize] = coverage;
        }
    }
    Some(mask)
}

/// Apply the exact region clip to a transparent scratch layer and composite
/// it onto the opaque canvas, then clear the layer for reuse.
pub(crate) fn composite_masked(canvas: &mut Pixmap, layer: &mut Pixmap, mask: &Mask) {
    layer.apply_mask(mask);
    canvas.draw_pixmap(
        0,
        0,
        layer.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    layer.data_mut().fill(0);
}

#[derive(Default)]
pub(crate) struct Budget {
    work: u64,
    decode_pixels: u64,
    cancel: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl Budget {
    /// Attach an optional cooperative cancellation predicate checked between
    /// expensive raster and thumbnail operations.
    pub(crate) fn with_cancel_check(check: Box<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self {
            work: 0,
            decode_pixels: 0,
            cancel: Some(check),
        }
    }

    pub(crate) fn check_cancel(&self) -> Result<()> {
        if self.cancel.as_ref().is_some_and(|check| check()) {
            bail!("capture cancelled");
        }
        Ok(())
    }

    fn charge(&mut self, amount: u64) -> Result<()> {
        self.check_cancel()?;
        self.work = self.work.saturating_add(amount);
        if self.work > MAX_RASTER_WORK {
            bail!(
                "selected region is too complex to render within the capture work limit; select a smaller area"
            );
        }
        Ok(())
    }

    fn charge_decode_pixels(&mut self, pixels: u64) -> Result<()> {
        self.check_cancel()?;
        self.decode_pixels = self.decode_pixels.saturating_add(pixels);
        if self.decode_pixels > MAX_CAPTURE_DECODE_PIXELS {
            bail!(
                "selected region needs more than {MAX_CAPTURE_DECODE_PIXELS} decoded image pixels for its thumbnails (the capture image decode work limit); select a smaller area"
            );
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn rects_intersect(ax: f64, ay: f64, aw: f64, ah: f64, bx: f64, by: f64, bw: f64, bh: f64) -> bool {
    ax < bx + bw && ax + aw > bx && ay < by + bh && ay + ah > by
}

// ---------------------------------------------------------------------------
// tiny-skia helpers
// ---------------------------------------------------------------------------

fn solid(color: Color) -> Paint<'static> {
    Paint {
        shader: Shader::SolidColor(color),
        anti_alias: true,
        ..Default::default()
    }
}

fn vertical_gradient(x: f32, y0: f32, y1: f32, top: Color, bottom: Color) -> Paint<'static> {
    let shader = LinearGradient::new(
        Point::from_xy(x, y0),
        Point::from_xy(x, y1),
        vec![GradientStop::new(0.0, top), GradientStop::new(1.0, bottom)],
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap_or(Shader::SolidColor(top));
    Paint {
        shader,
        anti_alias: true,
        ..Default::default()
    }
}

fn rrect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.max(0.0).min(w * 0.5).min(h * 0.5);
    if r <= 0.01 {
        return Rect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
    }
    let mut b = PathBuilder::new();
    b.move_to(x + r, y);
    b.line_to(x + w - r, y);
    b.quad_to(x + w, y, x + w, y + r);
    b.line_to(x + w, y + h - r);
    b.quad_to(x + w, y + h, x + w - r, y + h);
    b.line_to(x + r, y + h);
    b.quad_to(x, y + h, x, y + h - r);
    b.line_to(x, y + r);
    b.quad_to(x, y, x + r, y);
    b.close();
    b.finish()
}

fn top_rrect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.max(0.0).min(w * 0.5).min(h);
    let mut b = PathBuilder::new();
    if r <= 0.01 {
        b.move_to(x, y);
    } else {
        b.move_to(x + r, y);
        b.line_to(x + w - r, y);
        b.quad_to(x + w, y, x + w, y + r);
    }
    b.line_to(x + w, y + h);
    b.line_to(x, y + h);
    if r > 0.01 {
        b.line_to(x, y + r);
        b.quad_to(x, y, x + r, y);
    }
    b.close();
    b.finish()
}

fn fill_path(canvas: &mut Pixmap, path: &Path, paint: &Paint<'_>) {
    fill_path_masked(canvas, path, paint, None);
}

fn fill_path_masked(canvas: &mut Pixmap, path: &Path, paint: &Paint<'_>, mask: Option<&Mask>) {
    canvas.fill_path(path, paint, FillRule::Winding, Transform::identity(), mask);
}

fn stroke_path(canvas: &mut Pixmap, path: &Path, color: Color, width: f32) {
    stroke_path_masked(canvas, path, color, width, None);
}

fn stroke_path_masked(
    canvas: &mut Pixmap,
    path: &Path,
    color: Color,
    width: f32,
    mask: Option<&Mask>,
) {
    if !(width.is_finite() && width > 0.0) {
        return;
    }
    let paint = solid(color);
    let stroke = SkStroke {
        width,
        miter_limit: 4.0,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    canvas.stroke_path(path, &paint, &stroke, Transform::identity(), mask);
}

fn fill_rrect(canvas: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
    fill_rrect_masked(canvas, x, y, w, h, r, color, None);
}

#[allow(clippy::too_many_arguments)]
fn fill_rrect_masked(
    canvas: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
    mask: Option<&Mask>,
) {
    if let Some(path) = rrect_path(x, y, w, h, r) {
        fill_path_masked(canvas, &path, &solid(color), mask);
    }
}

fn fill_circle(canvas: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color) {
    if !(cx.is_finite() && cy.is_finite() && r.is_finite() && r > 0.0) {
        return;
    }
    let mut b = PathBuilder::new();
    b.push_circle(cx, cy, r);
    if let Some(path) = b.finish() {
        fill_path(canvas, &path, &solid(color));
    }
}

// ---------------------------------------------------------------------------
// Polyline clipping
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Pt {
    x: f64,
    y: f64,
    h: f64,
}

impl Pt {
    fn xy(x: f64, y: f64) -> Self {
        Self { x, y, h: 0.0 }
    }
}

#[derive(Clone, Copy, Debug)]
struct ClipRect {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl ClipRect {
    fn around_canvas(view: &View, pad: f64) -> Self {
        Self {
            min_x: -pad,
            min_y: -pad,
            max_x: view.width + pad,
            max_y: view.height + pad,
        }
    }
    fn expand(&self, pad: f64) -> Self {
        Self {
            min_x: self.min_x - pad,
            min_y: self.min_y - pad,
            max_x: self.max_x + pad,
            max_y: self.max_y + pad,
        }
    }
    fn intersects_bbox(&self, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> bool {
        max_x >= self.min_x && min_x <= self.max_x && max_y >= self.min_y && min_y <= self.max_y
    }
    fn intersects_bbox_strict(&self, min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> bool {
        max_x > self.min_x && min_x < self.max_x && max_y > self.min_y && min_y < self.max_y
    }
}

fn clip_polygon_axis(
    input: &[(f64, f64)],
    axis: usize,
    bound: f64,
    keep_greater: bool,
) -> Vec<(f64, f64)> {
    if input.is_empty() {
        return Vec::new();
    }
    let inside = |p: &(f64, f64)| {
        let v = if axis == 0 { p.0 } else { p.1 };
        if keep_greater { v >= bound } else { v <= bound }
    };
    let mut out = Vec::with_capacity(input.len() + 2);
    let mut prev = input[input.len() - 1];
    let mut prev_in = inside(&prev);
    for &cur in input {
        let cur_in = inside(&cur);
        if cur_in != prev_in {
            let pv = if axis == 0 { prev.0 } else { prev.1 };
            let cv = if axis == 0 { cur.0 } else { cur.1 };
            let denom = cv - pv;
            if denom.abs() > 1e-12 {
                let t = (bound - pv) / denom;
                let mut x = prev.0 + (cur.0 - prev.0) * t;
                let mut y = prev.1 + (cur.1 - prev.1) * t;
                if axis == 0 {
                    x = bound;
                } else {
                    y = bound;
                }
                out.push((x, y));
            }
        }
        if cur_in {
            out.push(cur);
        }
        prev = cur;
        prev_in = cur_in;
    }
    out
}

/// Sutherland-Hodgman clip of a polygon against the exact region rectangle.
fn clip_polygon(points: &[(f64, f64)], rect: ClipRect) -> Vec<(f64, f64)> {
    if points.len() < 3 {
        return Vec::new();
    }
    let mut poly = points.to_vec();
    poly = clip_polygon_axis(&poly, 0, rect.min_x, true);
    poly = clip_polygon_axis(&poly, 0, rect.max_x, false);
    poly = clip_polygon_axis(&poly, 1, rect.min_y, true);
    poly = clip_polygon_axis(&poly, 1, rect.max_y, false);
    if poly.len() < 3 {
        return Vec::new();
    }
    // Drop exact/near-duplicate vertices and reject degenerate slivers.
    let mut cleaned: Vec<(f64, f64)> = Vec::with_capacity(poly.len());
    for p in poly {
        if !(p.0.is_finite() && p.1.is_finite()) {
            continue;
        }
        if cleaned
            .last()
            .is_some_and(|last| (last.0 - p.0).abs() < 1e-9 && (last.1 - p.1).abs() < 1e-9)
        {
            continue;
        }
        cleaned.push(p);
    }
    if cleaned.len() >= 2 {
        let first = cleaned[0];
        let last = cleaned[cleaned.len() - 1];
        if (first.0 - last.0).abs() < 1e-9 && (first.1 - last.1).abs() < 1e-9 {
            cleaned.pop();
        }
    }
    if cleaned.len() < 3 {
        return Vec::new();
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(x, y) in &cleaned {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    if max_x - min_x <= 1e-7 || max_y - min_y <= 1e-7 {
        return Vec::new();
    }
    // Signed shoelace area; reject subpixel slivers with negligible area.
    let mut area2 = 0.0;
    for i in 0..cleaned.len() {
        let a = cleaned[i];
        let b = cleaned[(i + 1) % cleaned.len()];
        area2 += a.0 * b.1 - b.0 * a.1;
    }
    if area2.abs() <= 1e-10 {
        return Vec::new();
    }
    cleaned
}

fn polygon_path(points: &[(f64, f64)]) -> Option<Path> {
    if points.len() < 3 {
        return None;
    }
    let mut b = PathBuilder::new();
    b.move_to(points[0].0 as f32, points[0].1 as f32);
    for &(x, y) in points.iter().skip(1) {
        b.line_to(x as f32, y as f32);
    }
    b.close();
    b.finish()
}

fn circle_polygon(cx: f64, cy: f64, r: f64, segments: usize) -> Vec<(f64, f64)> {
    let segments = segments.max(12);
    let mut points = Vec::with_capacity(segments);
    for i in 0..segments {
        let angle = std::f64::consts::TAU * i as f64 / segments as f64;
        points.push((cx + r * angle.cos(), cy + r * angle.sin()));
    }
    points
}

fn clipped_circle_path(cx: f64, cy: f64, r: f64, clip: ClipRect) -> Option<Path> {
    if !(cx.is_finite() && cy.is_finite() && r.is_finite() && r > 0.0) {
        return None;
    }
    if cx + r <= clip.min_x || cx - r >= clip.max_x || cy + r <= clip.min_y || cy - r >= clip.max_y
    {
        return None;
    }
    // Circle completely inside the exact clip rectangle: keep the analytic
    // tiny-skia circle for crisp, unchanged interior rendering.
    if cx - r >= clip.min_x && cx + r <= clip.max_x && cy - r >= clip.min_y && cy + r <= clip.max_y
    {
        let mut b = PathBuilder::new();
        b.push_circle(cx as f32, cy as f32, r as f32);
        return b.finish();
    }
    // Clip rectangle completely inside the circle: the visible result is the
    // exact clip rectangle itself (important for huge dots over tiny crops).
    let corners = [
        (clip.min_x, clip.min_y),
        (clip.max_x, clip.min_y),
        (clip.min_x, clip.max_y),
        (clip.max_x, clip.max_y),
    ];
    let r2 = r * r;
    if corners.iter().all(|&(x, y)| {
        let dx = x - cx;
        let dy = y - cy;
        dx * dx + dy * dy <= r2
    }) {
        return Rect::from_ltrb(
            clip.min_x as f32,
            clip.min_y as f32,
            clip.max_x as f32,
            clip.max_y as f32,
        )
        .map(PathBuilder::from_rect);
    }
    let segments = if r > 64.0 { 128 } else { 64 };
    let poly = circle_polygon(cx, cy, r, segments);
    let clipped = clip_polygon(&poly, clip);
    polygon_path(&clipped)
}

fn fill_clipped_circle(
    canvas: &mut Pixmap,
    cx: f64,
    cy: f64,
    r: f64,
    color: Color,
    clip: ClipRect,
) {
    if let Some(path) = clipped_circle_path(cx, cy, r, clip) {
        fill_path(canvas, &path, &solid(color));
    }
}

/// Liang-Barsky clip of one segment against an axis-aligned rectangle.
fn clip_segment(a: Pt, b: Pt, rect: ClipRect) -> Option<(Pt, Pt)> {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    let p = [-dx, dx, -dy, dy];
    let q = [
        a.x - rect.min_x,
        rect.max_x - a.x,
        a.y - rect.min_y,
        rect.max_y - a.y,
    ];
    for i in 0..4 {
        if p[i].abs() < 1e-12 {
            if q[i] < 0.0 {
                return None;
            }
        } else {
            let r = q[i] / p[i];
            if p[i] < 0.0 {
                if r > t1 {
                    return None;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return None;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    if t0 > t1 {
        return None;
    }
    let at = |t: f64| Pt {
        x: a.x + dx * t,
        y: a.y + dy * t,
        h: a.h + (b.h - a.h) * t,
    };
    Some((at(t0), at(t1)))
}

/// Clip a sampled polyline into one or more continuous runs inside `rect`.
fn clip_runs(samples: &[Pt], rect: ClipRect) -> Vec<Vec<Pt>> {
    let mut runs: Vec<Vec<Pt>> = Vec::new();
    let mut current: Vec<Pt> = Vec::new();
    for pair in samples.windows(2) {
        match clip_segment(pair[0], pair[1], rect) {
            Some((a, b)) => {
                if let Some(last) = current.last() {
                    if (last.x - a.x).abs() > 1e-6 || (last.y - a.y).abs() > 1e-6 {
                        runs.push(std::mem::take(&mut current));
                        current.push(a);
                    }
                } else {
                    current.push(a);
                }
                let duplicate = current
                    .last()
                    .is_some_and(|p| (p.x - b.x).abs() < 1e-9 && (p.y - b.y).abs() < 1e-9);
                if !duplicate {
                    current.push(b);
                }
            }
            None => {
                if !current.is_empty() {
                    runs.push(std::mem::take(&mut current));
                }
            }
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

fn ribbon_path(
    points: &[(f64, f64)],
    half: f64,
    offset: (f64, f64),
    clip: ClipRect,
) -> Option<Path> {
    if points.len() < 2 || !(half.is_finite() && half > 0.0) {
        return None;
    }
    let n = points.len();
    let mut left: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut right: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut last_normal = (0.0_f64, 1.0_f64);
    for i in 0..n {
        let prev = points[i.saturating_sub(1)];
        let next = points[(i + 1).min(n - 1)];
        let dx = next.0 - prev.0;
        let dy = next.1 - prev.1;
        let len = (dx * dx + dy * dy).sqrt();
        let normal = if len > 1e-6 {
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
    let mut polygon = Vec::with_capacity(n * 2);
    polygon.extend_from_slice(&left);
    polygon.extend(right.iter().rev().copied());
    let clipped = clip_polygon(&polygon, clip);
    polygon_path(&clipped)
}

fn draw_ribbon(
    canvas: &mut Pixmap,
    points: &[(f64, f64)],
    half: f64,
    offset: (f64, f64),
    color: Color,
    clip: ClipRect,
) {
    if let Some(path) = ribbon_path(points, half, offset, clip) {
        fill_path(canvas, &path, &solid(color));
    }
}

fn polyline_length(points: &[(f64, f64)]) -> f64 {
    points
        .windows(2)
        .map(|w| ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt())
        .sum()
}

fn point_at_fraction(points: &[(f64, f64)], fraction: f64) -> (f64, f64) {
    if points.is_empty() {
        return (0.0, 0.0);
    }
    if points.len() == 1 {
        return points[0];
    }
    let fraction = fraction.clamp(0.0, 1.0);
    let total = polyline_length(points);
    if total <= 1e-9 {
        return points[0];
    }
    let target = total * fraction;
    let mut walked = 0.0;
    for pair in points.windows(2) {
        let seg = ((pair[1].0 - pair[0].0).powi(2) + (pair[1].1 - pair[0].1).powi(2)).sqrt();
        if walked + seg >= target && seg > 1e-9 {
            let t = (target - walked) / seg;
            return (
                pair[0].0 + (pair[1].0 - pair[0].0) * t,
                pair[0].1 + (pair[1].1 - pair[0].1) * t,
            );
        }
        walked += seg;
    }
    *points.last().unwrap()
}

fn tangent_at_fraction(points: &[(f64, f64)], fraction: f64) -> (f64, f64) {
    if points.len() < 2 {
        return (1.0, 0.0);
    }
    let a = point_at_fraction(points, (fraction - 0.02).max(0.0));
    let b = point_at_fraction(points, (fraction + 0.02).min(1.0));
    let mut dx = b.0 - a.0;
    let mut dy = b.1 - a.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-6 {
        let first = points[0];
        let last = points[points.len() - 1];
        dx = last.0 - first.0;
        dy = last.1 - first.1;
        let l2 = (dx * dx + dy * dy).sqrt();
        if l2 < 1e-6 {
            return (1.0, 0.0);
        }
        return (dx / l2, dy / l2);
    }
    (dx / len, dy / len)
}

// ---------------------------------------------------------------------------
// Background + grid
// ---------------------------------------------------------------------------

pub(crate) fn draw_background(canvas: &mut Pixmap, _view: &View) {
    let w = canvas.width() as f32;
    let h = canvas.height() as f32;
    let top = palette::rgb(palette::surface_top());
    let bottom = palette::rgb(palette::surface_bottom());
    if let Some(rect) = Rect::from_xywh(0.0, 0.0, w, h) {
        let path = PathBuilder::from_rect(rect);
        let paint = vertical_gradient(0.0, 0.0, h, top, bottom);
        fill_path(canvas, &path, &paint);
    }
    // Cool sheen over the top 42%, mirroring editor/canvas.rs.
    let sheen_h = h * 0.42;
    if sheen_h > 0.0
        && let Some(rect) = Rect::from_xywh(0.0, 0.0, w, sheen_h)
    {
        let path = PathBuilder::from_rect(rect);
        let sheen_hex = palette::tint(palette::AQUA, 0.55);
        let paint = vertical_gradient(
            0.0,
            0.0,
            sheen_h,
            palette::rgba(sheen_hex, 0.07),
            palette::rgba(sheen_hex, 0.0),
        );
        fill_path(canvas, &path, &paint);
    }
}

pub(crate) fn draw_grid(canvas: &mut Pixmap, view: &View) {
    let zoom = view.zoom;
    let mut cell = 26.0_f64;
    let mut stride = 1_i64;
    while cell * zoom < 15.0 && stride < 16 {
        cell *= 2.0;
        stride *= 2;
    }
    let world_left = view.left;
    let world_top = view.top;
    let world_right = view.left + view.width / view.scale;
    let world_bottom = view.top + view.height / view.scale;
    let i0 = (world_left / cell).floor() as i64 - 1;
    let i1 = (world_right / cell).ceil() as i64 + 1;
    let j0 = (world_top / cell).floor() as i64 - 1;
    let j1 = (world_bottom / cell).ceil() as i64 + 1;
    let columns = (i1 - i0 + 1).max(0);
    let rows = (j1 - j0 + 1).max(0);
    if columns.saturating_mul(rows) > 40_000 {
        return;
    }
    let mut minor = PathBuilder::new();
    let mut mid = PathBuilder::new();
    let mut major = PathBuilder::new();
    let mut any_minor = false;
    let mut any_mid = false;
    let mut any_major = false;
    for i in i0..=i1 {
        let wx = i as f64 * cell;
        let (sx, _) = view.px(wx, 0.0);
        for j in j0..=j1 {
            let sy_world = j as f64 * cell;
            let (_, sy) = view.px(0.0, sy_world);
            let is_major = i % (4 * stride) == 0 && j % (4 * stride) == 0;
            let is_mid = !is_major && i % (2 * stride) == 0 && j % (2 * stride) == 0;
            let radius_screen = if is_major {
                1.9
            } else if is_mid {
                1.5
            } else {
                1.1
            };
            let r = view.screen_len(radius_screen);
            if !(r.is_finite() && r >= view.screen_len(0.05)) {
                continue;
            }
            let cx = sx;
            let cy = sy;
            // Strict exact-bounds cull: dots wholly outside the selected
            // world region never contribute to the ceil overhang.
            if !view
                .clip_rect()
                .intersects_bbox_strict(cx - r, cy - r, cx + r, cy + r)
            {
                continue;
            }
            let cx = cx as f32;
            let cy = cy as f32;
            let r = r as f32;
            if is_major {
                major.push_circle(cx, cy, r);
                any_major = true;
            } else if is_mid {
                mid.push_circle(cx, cy, r);
                any_mid = true;
            } else {
                minor.push_circle(cx, cy, r);
                any_minor = true;
            }
        }
    }
    if any_minor && let Some(path) = minor.finish() {
        fill_path(canvas, &path, &solid(palette::rgba(palette::MUTED, 0.16)));
    }
    if any_mid && let Some(path) = mid.finish() {
        fill_path(canvas, &path, &solid(palette::rgba(palette::MUTED, 0.24)));
    }
    if any_major && let Some(path) = major.finish() {
        fill_path(canvas, &path, &solid(palette::rgba(palette::AQUA, 0.34)));
    }
}

// ---------------------------------------------------------------------------
// Wires
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct WireCurve {
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    steps: usize,
}

impl WireCurve {
    fn new(start: (f64, f64), end: (f64, f64), view: &View) -> Self {
        let (x0, y0) = start;
        let (x1, y1) = end;
        let dx = x1 - x0;
        let dy = y1 - y0;
        let ctrl = if dx >= 0.0 {
            (dx * 0.55).clamp(44.0, 180.0)
        } else {
            ((x0 - x1) * 0.35 + 70.0 + dy.abs() * 0.08).clamp(90.0, 240.0)
        };
        let chord = (dx * dx + dy * dy).sqrt() * view.zoom;
        let steps = if chord.is_finite() {
            ((chord / 9.0) as usize).clamp(20, 56)
        } else {
            56
        };
        Self {
            p0: view.px(x0, y0),
            p1: view.px(x0 + ctrl, y0),
            p2: view.px(x1 - ctrl, y1),
            p3: view.px(x1, y1),
            steps,
        }
    }

    /// Conservative screen-space bounds from the cubic Bezier's control
    /// points. The curve lies inside their convex hull, so this is safe to use
    /// for culling before sampling; arrows and wire strokes sit on/near the
    /// curve and are covered by the caller's clip padding.
    fn control_bounds(&self) -> Option<(f64, f64, f64, f64)> {
        let controls = [self.p0, self.p1, self.p2, self.p3];
        if !controls
            .iter()
            .all(|&(x, y)| x.is_finite() && y.is_finite())
        {
            return None;
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in controls {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        Some((min_x, min_y, max_x, max_y))
    }

    fn sample(&self) -> Vec<(f64, f64)> {
        #[cfg(test)]
        WIRE_SAMPLE_ATTEMPTS.with(|count| count.set(count.get() + 1));
        let mut pts = Vec::with_capacity(self.steps + 1);
        for i in 0..=self.steps {
            let t = i as f64 / self.steps as f64;
            let u = 1.0 - t;
            let a = u * u * u;
            let b = 3.0 * u * u * t;
            let c = 3.0 * u * t * t;
            let d = t * t * t;
            pts.push((
                a * self.p0.0 + b * self.p1.0 + c * self.p2.0 + d * self.p3.0,
                a * self.p0.1 + b * self.p1.1 + c * self.p2.1 + d * self.p3.1,
            ));
        }
        pts
    }
}

#[cfg(test)]
thread_local! {
    static WIRE_SAMPLE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_wire_sample_attempts() {
    WIRE_SAMPLE_ATTEMPTS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn wire_sample_attempts() -> usize {
    WIRE_SAMPLE_ATTEMPTS.with(|count| count.get())
}

fn draw_wire_arrow(
    canvas: &mut Pixmap,
    center_line: &[(f64, f64)],
    size_px: f64,
    color: Color,
    half_px: f64,
    clip: ClipRect,
    budget: &mut Budget,
) -> Result<()> {
    let length = polyline_length(center_line);
    if !length.is_finite() || length < size_px * 4.5 {
        return Ok(());
    }
    let center = point_at_fraction(center_line, 0.5);
    let tan = tangent_at_fraction(center_line, 0.5);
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
    let segment_clip = clip.expand(half_px + 1.0);
    for wing in [wing_a, wing_b] {
        if let Some((a, b)) =
            clip_segment(Pt::xy(tip.0, tip.1), Pt::xy(wing.0, wing.1), segment_clip)
        {
            budget.charge(100)?;
            draw_ribbon(
                canvas,
                &[(a.x, a.y), (b.x, b.y)],
                half_px,
                (0.0, 0.0),
                color,
                clip,
            );
        }
    }
    Ok(())
}

pub(crate) fn draw_wires(
    canvas: &mut Pixmap,
    graph: &Graph,
    view: &View,
    budget: &mut Budget,
) -> Result<()> {
    let clip_exact = view.clip_rect();
    let k = view.screen_len(1.0);
    // Covers glow/shadow/highlight half-widths, their offsets, arrow chevrons
    // and the arrow stroke even for the thickest styling.
    let pad = (16.0 * k.max(1.0) + 4.0).max(8.5 * k * (0.55 + 0.68) + 1.9 * k + 4.0);
    let clip = ClipRect::around_canvas(view, pad);
    // Resolve endpoints with a single O(nodes) index instead of scanning the
    // node store per edge. This keeps far-away wire-heavy graphs linear.
    let mut node_index: HashMap<NodeId, &Node> = HashMap::with_capacity(graph.node_count());
    for node in graph.nodes() {
        node_index.insert(node.id, node);
    }
    let mut visible = 0usize;
    for edge in graph.edges() {
        budget.check_cancel()?;
        let (Some(from), Some(to)) = (
            node_index.get(&edge.from).copied(),
            node_index.get(&edge.to).copied(),
        ) else {
            continue;
        };
        // Match the editor: wires leave the source's output jack (right edge)
        // and enter the target's input jack (left edge), both at y = h*0.56.
        let from_x = f64::from(from.x) + NODE_W;
        let from_y = f64::from(from.y) + card_height(from.kind) * 0.56;
        let to_x = f64::from(to.x);
        let to_y = f64::from(to.y) + card_height(to.kind) * 0.56;
        let curve = WireCurve::new((from_x, from_y), (to_x, to_y), view);
        // Conservative control-hull cull before allocating/sampling the full
        // polyline. Include the clip padding for arrows and wire strokes.
        let Some((hull_min_x, hull_min_y, hull_max_x, hull_max_y)) = curve.control_bounds() else {
            continue;
        };
        if !clip.intersects_bbox(hull_min_x, hull_min_y, hull_max_x, hull_max_y) {
            continue;
        }
        let centerline = curve.sample();
        // Quick bbox reject before clipping.
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &(x, y) in &centerline {
            if !(x.is_finite() && y.is_finite()) {
                continue;
            }
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
            continue;
        }
        if !clip.intersects_bbox(min_x, min_y, max_x, max_y) {
            continue;
        }
        let samples: Vec<Pt> = centerline.iter().map(|&(x, y)| Pt::xy(x, y)).collect();
        let runs = clip_runs(&samples, clip);
        let runs: Vec<&Vec<Pt>> = runs.iter().filter(|r| r.len() >= 2).collect();
        if runs.is_empty() {
            continue;
        }
        // Even the thickest wire styling must have a centerline near the
        // exact selection bounds to contribute anything.
        let mut any_near = false;
        for run in &runs {
            let mut rx0 = f64::INFINITY;
            let mut ry0 = f64::INFINITY;
            let mut rx1 = f64::NEG_INFINITY;
            let mut ry1 = f64::NEG_INFINITY;
            for p in run.iter() {
                rx0 = rx0.min(p.x);
                ry0 = ry0.min(p.y);
                rx1 = rx1.max(p.x);
                ry1 = ry1.max(p.y);
            }
            if clip_exact.intersects_bbox_strict(rx0 - pad, ry0 - pad, rx1 + pad, ry1 + pad) {
                any_near = true;
                break;
            }
        }
        if !any_near {
            continue;
        }
        visible += 1;
        if visible > MAX_VISIBLE_EDGES {
            bail!(
                "selected region contains more than {MAX_VISIBLE_EDGES} connections; select a smaller area"
            );
        }
        let accent = palette::wire_accent(from.kind);
        let glow = palette::rgba(accent, 0.08);
        let glow_half = 3.0 * k;
        let shadow_half = 1.7 * k;
        let shadow_offset = (0.0, 1.7 * k);
        let main_half = 1.15 * k;
        let highlight_half = (2.3 * 0.17_f64).max(0.75) * k;
        let highlight_offset = (-0.2 * k, -0.55 * k);
        let core = palette::rgba(accent, 0.96);
        let highlight = palette::rgba(palette::tint(accent, 0.75), 0.5);
        let arrow_color = palette::rgba(palette::tint(accent, 0.15), 0.98);
        let arrow_size = 8.5 * k;
        let arrow_half = (arrow_size * 0.19).clamp(1.0 * k, 1.9 * k);
        for run in &runs {
            let pts: Vec<(f64, f64)> = run.iter().map(|p| (p.x, p.y)).collect();
            // Charge raster work based on the clipped wire bounds.
            let mut rx0 = f64::INFINITY;
            let mut ry0 = f64::INFINITY;
            let mut rx1 = f64::NEG_INFINITY;
            let mut ry1 = f64::NEG_INFINITY;
            for &(x, y) in &pts {
                rx0 = rx0.min(x);
                ry0 = ry0.min(y);
                rx1 = rx1.max(x);
                ry1 = ry1.max(y);
            }
            let cx0 = rx0.max(-pad).min(view.width);
            let cy0 = ry0.max(-pad).min(view.height);
            let cx1 = rx1.min(view.width + pad).max(0.0);
            let cy1 = ry1.min(view.height + pad).max(0.0);
            let area = ((cx1 - cx0).max(0.0) * (cy1 - cy0).max(0.0)) as u64;
            budget.charge(area.saturating_mul(5).saturating_add(pts.len() as u64))?;
            draw_ribbon(canvas, &pts, glow_half, (0.0, 0.0), glow, clip_exact);
            draw_ribbon(
                canvas,
                &pts,
                shadow_half,
                shadow_offset,
                palette::rgba(0x000000, 0.5),
                clip_exact,
            );
            draw_ribbon(canvas, &pts, main_half, (0.0, 0.0), core, clip_exact);
            draw_ribbon(
                canvas,
                &pts,
                highlight_half,
                highlight_offset,
                highlight,
                clip_exact,
            );
        }
        draw_wire_arrow(
            canvas,
            &centerline,
            arrow_size,
            arrow_color,
            arrow_half,
            clip_exact,
            budget,
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Thumbnails
// ---------------------------------------------------------------------------

struct Thumb {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

struct CacheEntry {
    digest: [u8; 32],
    thumb: Arc<Thumb>,
    last_used: u64,
}

struct GlobalThumbCache {
    entries: HashMap<(usize, usize), CacheEntry>,
    thumb_bytes: usize,
    clock: u64,
}

impl GlobalThumbCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            thumb_bytes: 0,
            clock: 0,
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn clear(&mut self) {
        self.entries.clear();
        self.thumb_bytes = 0;
        self.clock = 0;
    }

    fn get(&mut self, key: (usize, usize), digest: &[u8; 32]) -> Option<Arc<Thumb>> {
        let clock = self.clock.wrapping_add(1);
        self.clock = clock;
        let entry = self.entries.get_mut(&key)?;
        if &entry.digest != digest {
            return None;
        }
        entry.last_used = clock;
        Some(entry.thumb.clone())
    }

    /// Insert one decoded thumbnail. Entries protected by the current render
    /// (already used or queued by this capture pass) are never evicted to make
    /// room for a later scan item; if no unprotected victim can satisfy the
    /// entry/byte budgets, the new thumbnail is simply not cached globally and
    /// remains in the render's local memo. That keeps a 129-card pass or four
    /// large-source images from cascading into a full-cache miss on every
    /// repeat render while preserving the hard entry/byte ceilings.
    ///
    /// No source allocation is retained in any form (not even weakly): source
    /// identity is validated by the SHA-256 content digest at lookup, so a
    /// closed/private document or large media payload cannot be pinned by the
    /// cache's heap bookkeeping.
    fn insert(
        &mut self,
        key: (usize, usize),
        digest: [u8; 32],
        thumb: Arc<Thumb>,
        protected: impl Fn(&(usize, usize)) -> bool,
    ) {
        if let Some(old) = self.entries.remove(&key) {
            self.thumb_bytes = self.thumb_bytes.saturating_sub(old.thumb.rgba.len());
        }
        let thumb_bytes = thumb.rgba.len();
        if thumb_bytes > MAX_THUMB_CACHE_BYTES {
            return;
        }
        let mut candidates: Vec<((usize, usize), u64, usize)> = self
            .entries
            .iter()
            .filter(|(key, _)| !protected(key))
            .map(|(key, entry)| (*key, entry.last_used, entry.thumb.rgba.len()))
            .collect();
        candidates.sort_unstable_by_key(|(key, last_used, _)| (*last_used, *key));
        let mut planned_entries = self.entries.len();
        let mut planned_bytes = self.thumb_bytes;
        let mut victims: Vec<(usize, usize)> = Vec::new();
        for (candidate, _, bytes) in candidates {
            if planned_entries < MAX_THUMB_CACHE_ENTRIES
                && planned_bytes.saturating_add(thumb_bytes) <= MAX_THUMB_CACHE_BYTES
            {
                break;
            }
            planned_entries = planned_entries.saturating_sub(1);
            planned_bytes = planned_bytes.saturating_sub(bytes);
            victims.push(candidate);
        }
        if planned_entries >= MAX_THUMB_CACHE_ENTRIES
            || planned_bytes.saturating_add(thumb_bytes) > MAX_THUMB_CACHE_BYTES
        {
            // All remaining room is held by thumbnails reused in this render;
            // leave them intact and let this render use its local memo.
            return;
        }
        for victim in victims {
            if let Some(removed) = self.entries.remove(&victim) {
                self.thumb_bytes = self.thumb_bytes.saturating_sub(removed.thumb.rgba.len());
            }
        }
        let clock = self.clock.wrapping_add(1);
        self.clock = clock;
        self.entries.insert(
            key,
            CacheEntry {
                digest,
                thumb,
                last_used: clock,
            },
        );
        self.thumb_bytes = self.thumb_bytes.saturating_add(thumb_bytes);
    }
}

static THUMB_CACHE: OnceLock<Mutex<GlobalThumbCache>> = OnceLock::new();

fn global_thumb_cache() -> &'static Mutex<GlobalThumbCache> {
    THUMB_CACHE.get_or_init(|| Mutex::new(GlobalThumbCache::new()))
}

fn lock_thumb_cache() -> std::sync::MutexGuard<'static, GlobalThumbCache> {
    global_thumb_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Per-render memo plus access to the cross-capture bounded cache.
#[derive(Default)]
pub(crate) struct ThumbCache {
    local: HashMap<(usize, usize), Arc<Thumb>>,
}

impl ThumbCache {
    fn get(&mut self, image: &StoredImage, budget: &mut Budget) -> Result<Arc<Thumb>> {
        budget.check_cancel()?;
        let bytes = image.bytes();
        let key = (bytes.as_ptr() as usize, bytes.len());
        if let Some(thumb) = self.local.get(&key) {
            return Ok(thumb.clone());
        }
        // Content digest is validated against the cached thumbnail so a
        // recycled allocation address can never bleed pixels from another
        // edited/reopened document.
        let digest = image_digest(bytes);
        budget.check_cancel()?;
        let mut cache = lock_thumb_cache();
        if let Some(thumb) = cache.get(key, &digest) {
            drop(cache);
            self.local.insert(key, thumb.clone());
            return Ok(thumb);
        }
        drop(cache);
        let declared_pixels = u64::from(image.width).saturating_mul(u64::from(image.height));
        budget.charge_decode_pixels(declared_pixels)?;
        let thumb = Arc::new(decode_thumb(image, budget)?);
        let mut cache = lock_thumb_cache();
        cache.insert(key, digest, thumb.clone(), |key| {
            self.local.contains_key(key)
        });
        drop(cache);
        self.local.insert(key, thumb.clone());
        Ok(thumb)
    }
}

fn image_digest(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn image_label(image: &StoredImage) -> String {
    match &image.file_name {
        Some(name) => format!("`{name}` ({})", image.id),
        None => format!("({})", image.id),
    }
}

#[cfg(test)]
thread_local! {
    static THUMB_DECODE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_thumb_decode_attempts() {
    THUMB_DECODE_ATTEMPTS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn thumb_decode_attempts() -> usize {
    THUMB_DECODE_ATTEMPTS.with(|count| count.get())
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn reset_thumb_cache() {
    lock_thumb_cache().clear();
}

/// Serialize tests that exercise the process-global thumbnail cache so
/// parallel tests cannot reset or evict one another's entries.
#[cfg(test)]
pub(crate) fn lock_thumb_cache_tests() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    TEST_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
pub(crate) fn thumb_cache_stats() -> (usize, usize) {
    let cache = lock_thumb_cache();
    (cache.entries.len(), cache.thumb_bytes)
}

fn decode_thumb(image: &StoredImage, budget: &mut Budget) -> Result<Thumb> {
    #[cfg(test)]
    THUMB_DECODE_ATTEMPTS.with(|count| count.set(count.get() + 1));
    budget.check_cancel()?;
    let label = image_label(image);
    let bytes = image.bytes();
    if bytes.is_empty() {
        bail!("image {label} has empty encoded data and cannot be decoded for capture");
    }
    let declared_pixels = u64::from(image.width).saturating_mul(u64::from(image.height));
    if image.width == 0 || image.height == 0 || declared_pixels > MAX_IMAGE_PIXELS {
        bail!(
            "image {label} is {}x{} ({} pixels), outside the supported {} pixel capture image limit",
            image.width,
            image.height,
            declared_pixels,
            MAX_IMAGE_PIXELS
        );
    }
    let mut reader =
        image::ImageReader::with_format(Cursor::new(bytes), image.media_type.to_image_format());
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_THUMB_DECODE_ALLOC);
    // Apply the graph's 40 MP pixel cap rather than an arbitrary 20k side cap
    // so valid wide/tall images (for example 25000x500) render normally.
    let max_axis = u32::try_from(MAX_IMAGE_PIXELS).unwrap_or(u32::MAX);
    limits.max_image_width = Some(max_axis);
    limits.max_image_height = Some(max_axis);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|err| {
        anyhow!(
            "image {label} could not be decoded for capture ({err}); re-attach or replace the image"
        )
    })?;
    let (w, h) = (decoded.width(), decoded.height());
    let pixels = u64::from(w).saturating_mul(u64::from(h));
    if w == 0 || h == 0 || pixels > MAX_IMAGE_PIXELS {
        bail!(
            "image {label} decoded to {w}x{h} ({pixels} pixels), exceeding the supported {} pixel capture image limit",
            MAX_IMAGE_PIXELS
        );
    }
    let max_dim = w.max(h);
    let (tw, th) = if max_dim > THUMB_MAX_EDGE {
        let scale = THUMB_MAX_EDGE as f32 / max_dim as f32;
        (
            ((w as f32 * scale).round() as u32).max(1),
            ((h as f32 * scale).round() as u32).max(1),
        )
    } else {
        (w, h)
    };
    budget.check_cancel()?;
    // Resize in the decoded pixel format first, then convert only the tiny
    // thumbnail to RGBA. Converting the full 12/40 MP image to RGBA first
    // duplicates the entire pixel buffer for no benefit.
    let small = shrink_decoded(decoded, tw, th);
    let rgba = small.into_rgba8();
    let (out_w, out_h) = rgba.dimensions();
    if out_w == 0 || out_h == 0 {
        bail!("image {label} produced an empty thumbnail");
    }
    Ok(Thumb {
        width: out_w as usize,
        height: out_h as usize,
        rgba: rgba.into_raw(),
    })
}

fn shrink_decoded(decoded: image::DynamicImage, tw: u32, th: u32) -> image::DynamicImage {
    if (decoded.width(), decoded.height()) == (tw, th) {
        return decoded;
    }
    // Triangle resize allocates a width x target-height f32 RGBA intermediate.
    // For extremely wide/tall images (e.g. 40 MP x 1 px), fall back to the
    // bounded integer block-average thumbnailer to keep peak allocation small.
    let resize_intermediate_pixels = u64::from(decoded.width()) * u64::from(th);
    if resize_intermediate_pixels > 8_000_000 {
        decoded.thumbnail_exact(tw, th)
    } else {
        decoded.resize_exact(tw, th, image::imageops::FilterType::Triangle)
    }
}

/// Draw `thumb` object-fit: cover inside the rounded box, clipped and blended
/// directly into the premultiplied canvas.
fn blit_thumb_cover(
    canvas: &mut Pixmap,
    thumb: &Thumb,
    box_x: f64,
    box_y: f64,
    size: f64,
    radius: f64,
    mask: Option<&Mask>,
) -> Result<()> {
    if !(box_x.is_finite() && box_y.is_finite() && size.is_finite() && size > 0.0) {
        return Ok(());
    }
    let cw = canvas.width() as i64;
    let ch = canvas.height() as i64;
    let x0 = (box_x.floor() as i64).max(0);
    let y0 = (box_y.floor() as i64).max(0);
    let x1 = ((box_x + size).ceil() as i64).min(cw);
    let y1 = ((box_y + size).ceil() as i64).min(ch);
    if x1 <= x0 || y1 <= y0 {
        return Ok(());
    }
    let iw = thumb.width as f64;
    let ih = thumb.height as f64;
    if iw <= 0.0 || ih <= 0.0 {
        return Ok(());
    }
    // Cover crop: map a centred square source window onto the destination box.
    let cover_scale = (size / iw).max(size / ih);
    let src_w = size / cover_scale;
    let src_h = size / cover_scale;
    let src_x0 = (iw - src_w) * 0.5;
    let src_y0 = (ih - src_h) * 0.5;
    let half = size * 0.5;
    let r = radius.clamp(0.0, half);
    let cx = box_x + half;
    let cy = box_y + half;
    let tw = thumb.width as i64;
    let th = thumb.height as i64;
    let data = canvas.data_mut();
    for py in y0..y1 {
        let dy = (py as f64 + 0.5) - cy;
        for px in x0..x1 {
            let dx = (px as f64 + 0.5) - cx;
            // Signed distance to rounded square (negative inside).
            let qx = (dx.abs() - (half - r)).max(0.0);
            let qy = (dy.abs() - (half - r)).max(0.0);
            let dist = (qx * qx + qy * qy).sqrt()
                + (dx.abs() - (half - r)).max(dy.abs() - (half - r)).min(0.0)
                - r;
            let mut coverage = (0.5 - dist).clamp(0.0, 1.0);
            if let Some(mask) = mask {
                let clip_cov =
                    f64::from(mask.data()[py as usize * cw as usize + px as usize]) / 255.0;
                coverage *= clip_cov;
            }
            if coverage <= 0.0 {
                continue;
            }
            let u = (px as f64 + 0.5 - box_x) / cover_scale;
            let v = (py as f64 + 0.5 - box_y) / cover_scale;
            let sx = src_x0 + u - 0.5;
            let sy = src_y0 + v - 0.5;
            let ix0 = sx.floor();
            let iy0 = sy.floor();
            let tx = sx - ix0;
            let ty = sy - iy0;
            let ix0 = (ix0 as i64).clamp(0, tw - 1) as usize;
            let iy0 = (iy0 as i64).clamp(0, th - 1) as usize;
            let ix1 = (ix0 + 1).min(thumb.width - 1);
            let iy1 = (iy0 + 1).min(thumb.height - 1);
            let sample = |ix: usize, iy: usize, c: usize| -> f64 {
                thumb.rgba[(iy * thumb.width + ix) * 4 + c] as f64
            };
            let mut src = [0.0_f64; 4];
            for (c, src_channel) in src.iter_mut().enumerate() {
                let top = sample(ix0, iy0, c) * (1.0 - tx) + sample(ix1, iy0, c) * tx;
                let bottom = sample(ix0, iy1, c) * (1.0 - tx) + sample(ix1, iy1, c) * tx;
                *src_channel = top * (1.0 - ty) + bottom * ty;
            }
            let alpha = (src[3] / 255.0) * coverage;
            if alpha <= 0.0 {
                continue;
            }
            let idx = ((py * cw + px) * 4) as usize;
            let dst = &mut data[idx..idx + 4];
            let keep = 1.0 - alpha;
            for (dst_channel, &src_channel) in dst.iter_mut().take(3).zip(&src) {
                let premultiplied = src_channel * alpha;
                let out = premultiplied + f64::from(*dst_channel) * keep;
                *dst_channel = out.round().clamp(0.0, 255.0) as u8;
            }
            let out_a = 255.0 * alpha + f64::from(dst[3]) * keep;
            dst[3] = out_a.round().clamp(0.0, 255.0) as u8;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Text helpers (mirroring editor/model.rs)
// ---------------------------------------------------------------------------

fn display_title(node: &Node) -> Cow<'_, str> {
    let title = node.title.trim();
    if title.is_empty() {
        Cow::Owned(format!("Untitled {}", node.kind.label()))
    } else {
        Cow::Borrowed(title)
    }
}

/// Lazy word stream equivalent to `preview_text(body).split_whitespace()`.
/// Stops pulling body lines once the layout has all the words it can show,
/// avoiding allocation/scanning of a huge multi-megabyte body.
struct PreviewWords<'a> {
    lines: std::str::Lines<'a>,
    words: std::str::SplitWhitespace<'a>,
    emitted_any: bool,
    queued: Option<&'a str>,
}

impl<'a> PreviewWords<'a> {
    fn new(body: &'a str) -> Self {
        Self {
            lines: body.lines(),
            words: "".split_whitespace(),
            emitted_any: false,
            queued: None,
        }
    }

    fn load_line(&mut self) -> Option<&'a str> {
        for raw in self.lines.by_ref() {
            let mut line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
                line = rest.trim_start();
            }
            let mut words = line.split_whitespace();
            if let Some(first) = words.next() {
                self.words = words;
                return Some(first);
            }
        }
        None
    }
}

impl<'a> Iterator for PreviewWords<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        if let Some(queued) = self.queued.take() {
            return Some(queued);
        }
        if let Some(word) = self.words.next() {
            return Some(word);
        }
        let first = self.load_line()?;
        if self.emitted_any {
            self.queued = Some(first);
            return Some("·");
        }
        self.emitted_any = true;
        Some(first)
    }
}

fn plural_images(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => "1 image".to_string(),
        n => format!("{n} images"),
    }
}

fn ellipsize_chars(text: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(2);
    let mut out = String::new();
    for (count, ch) in text.chars().enumerate() {
        if count == max_chars {
            out.pop();
            out.push('…');
            return out;
        }
        out.push(ch);
    }
    out
}

fn push_word(
    lines: &mut Vec<String>,
    current: &mut String,
    word: &str,
    budget: usize,
    line_budget: usize,
) -> bool {
    let cur_len = current.chars().count();
    let word_len = word.chars().count();
    if cur_len == 0 {
        current.push_str(word);
        true
    } else if cur_len + 1 + word_len <= budget {
        current.push(' ');
        current.push_str(word);
        true
    } else if lines.len() + 1 >= line_budget {
        false
    } else {
        lines.push(std::mem::take(current));
        current.push_str(word);
        true
    }
}

fn wrap_word_iter<'a, I>(words: I, max_chars: usize, max_lines: usize) -> Vec<String>
where
    I: Iterator<Item = &'a str>,
{
    let budget = max_chars.max(4);
    let line_budget = max_lines.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut truncated = false;

    'outer: for word in words {
        let mut chunk = String::new();
        for ch in word.chars() {
            if chunk.chars().count() == budget {
                if !push_word(&mut lines, &mut current, &chunk, budget, line_budget) {
                    truncated = true;
                    break 'outer;
                }
                chunk.clear();
            }
            chunk.push(ch);
        }
        if !chunk.is_empty() && !push_word(&mut lines, &mut current, &chunk, budget, line_budget) {
            truncated = true;
            break;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines.truncate(line_budget);
    if truncated || lines.is_empty() {
        match lines.last_mut() {
            Some(last) => {
                let mut shortened: String = last.chars().take(budget.saturating_sub(1)).collect();
                shortened.push('…');
                *last = shortened;
            }
            None => lines.push("…".to_string()),
        }
    }
    lines
}

fn wrap_chars(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    wrap_word_iter(text.split_whitespace(), max_chars, max_lines)
}

const PREVIEW_PLACEHOLDER: &str = "No description yet — add one in the inspector.";

/// Wrap the collapsed body preview lazily. Returns `(lines, is_empty)` where
/// `is_empty` matches `preview_text(body).is_empty()` without materializing
/// hidden trailing lines.
fn wrap_preview(body: &str, max_chars: usize, max_lines: usize) -> (Vec<String>, bool) {
    let mut words = PreviewWords::new(body);
    match words.next() {
        Some(first) => (
            wrap_word_iter(std::iter::once(first).chain(words), max_chars, max_lines),
            false,
        ),
        None => (
            wrap_word_iter(PREVIEW_PLACEHOLDER.split_whitespace(), max_chars, max_lines),
            true,
        ),
    }
}

fn body_stats(body: &str) -> (usize, usize) {
    let lines = body.lines().filter(|line| !line.trim().is_empty()).count();
    // Count UTF-8 scalar values without decoding: every non-continuation byte
    // starts exactly one Unicode scalar value.
    let chars = body
        .as_bytes()
        .iter()
        .filter(|&&byte| (byte & 0xC0) != 0x80)
        .count();
    (lines, chars)
}

/// Baseline that vertically centres a single line box starting at `top`.
fn baseline_in_line(top: f32, line_height: f32, size: f32, bold: bool) -> f32 {
    let (ascent, descent) = text::line_metrics(size, bold);
    top + (line_height - (ascent + descent)) * 0.5 + ascent
}

fn centered_baseline(center_y: f32, size: f32, bold: bool) -> f32 {
    let (ascent, descent) = text::line_metrics(size, bold);
    center_y - (ascent + descent) * 0.5 + ascent
}

// ---------------------------------------------------------------------------
// Node cards + ports
// ---------------------------------------------------------------------------

pub(crate) fn draw_cards(
    canvas: &mut Pixmap,
    graph: &Graph,
    view: &View,
    budget: &mut Budget,
) -> Result<()> {
    let mut thumbs = ThumbCache::default();
    let mut visible = 0usize;
    let mut card_mask = Mask::new(canvas.width(), canvas.height())
        .ok_or_else(|| anyhow::anyhow!("could not allocate a card clip mask"))?;
    for node in graph.nodes() {
        budget.check_cancel()?;
        let nx = f64::from(node.x);
        let ny = f64::from(node.y);
        if !(nx.is_finite() && ny.is_finite()) {
            continue;
        }
        let h_world = card_height(node.kind);
        // Strict actual-card intersection against the exact world selection:
        // cards wholly outside the region (even with shadows or just across
        // the ceil overhang) never render or reveal metadata.
        if !rects_intersect(
            nx,
            ny,
            NODE_W,
            h_world,
            view.left,
            view.top,
            view.world_width(),
            view.world_height(),
        ) {
            continue;
        }
        visible += 1;
        if visible > MAX_VISIBLE_NODES {
            bail!(
                "selected region contains more than {MAX_VISIBLE_NODES} node cards; select a smaller area"
            );
        }
        draw_card(
            canvas,
            graph,
            node,
            view,
            &mut thumbs,
            budget,
            &mut card_mask,
        )?;
        draw_ports(canvas, node, view);
    }
    Ok(())
}

fn draw_card(
    canvas: &mut Pixmap,
    graph: &Graph,
    node: &Node,
    view: &View,
    thumbs: &mut ThumbCache,
    budget: &mut Budget,
    card_mask: &mut Mask,
) -> Result<()> {
    let z = view.zoom as f32;
    let fs = z.clamp(0.86, 1.28);
    let show_detail = z >= 0.72;
    let k = view.screen_len(1.0) as f32;
    let (cx, cy) = view.px(f64::from(node.x), f64::from(node.y));
    let x0 = cx as f32;
    let y0 = cy as f32;
    let w = (NODE_W * view.scale) as f32;
    let h = (card_height(node.kind) * view.scale) as f32;
    if !(x0.is_finite() && y0.is_finite() && w.is_finite() && h.is_finite()) {
        return Ok(());
    }
    let radius = (10.0 * z).max(7.0) * k;
    let palette = palette::kind_palette(node.kind);

    // Soft outer drop shadow made from concentric translucent rounded rects.
    let shadow_layers = 6;
    let shadow_grow = (15.0 * z).max(7.0) * k;
    let shadow_offset_y = (5.0 * z).max(2.5) * k;
    for i in 0..shadow_layers {
        let grow = shadow_grow * (1.0 - i as f32 / shadow_layers as f32);
        let alpha = 0.085;
        fill_rrect(
            canvas,
            x0 - grow,
            y0 - grow + shadow_offset_y,
            w + grow * 2.0,
            h + grow * 2.0,
            radius + grow * 0.6,
            palette::rgba(0x000000, alpha),
        );
    }

    // Children are clipped to the rounded card shape, mirroring the editor's
    // `overflow_hidden` card (important at low zoom where typography and
    // thumbnails can exceed the card's body height). The outer shadow above
    // intentionally remains unclipped.
    card_mask.clear();
    let canvas_w = canvas.width() as f32;
    let canvas_h = canvas.height() as f32;
    if x0 + radius <= 0.0
        && y0 + radius <= 0.0
        && x0 + w - radius >= canvas_w
        && y0 + h - radius >= canvas_h
    {
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, canvas_w, canvas_h) {
            card_mask.fill_path(
                &PathBuilder::from_rect(rect),
                FillRule::Winding,
                true,
                Transform::identity(),
            );
        }
    } else if let Some(card_path) = rrect_path(x0, y0, w, h, radius) {
        card_mask.fill_path(&card_path, FillRule::Winding, true, Transform::identity());
    }
    let card_clip = Some(&*card_mask);

    // Card body gradient.
    if let Some(body_path) = rrect_path(x0, y0, w, h, radius) {
        let paint = vertical_gradient(
            x0,
            y0,
            y0 + h,
            palette::rgb(palette.body_top),
            palette::rgb(palette.body_bottom),
        );
        fill_path_masked(canvas, &body_path, &paint, card_clip);
    }

    // Header band (rounded top corners, square bottom edge).
    let inset = 1.0 * k;
    let header_h = (HEADER_H as f32 * z).max(19.0) * k;
    let header_y = y0 + inset;
    if let Some(header_path) = top_rrect_path(
        x0 + inset,
        header_y,
        w - 2.0 * inset,
        header_h,
        radius - inset,
    ) {
        let paint = vertical_gradient(
            x0,
            header_y,
            header_y + header_h,
            palette::rgb(palette.header_top),
            palette::rgb(palette.header_bottom),
        );
        fill_path_masked(canvas, &header_path, &paint, card_clip);
    }
    // Header bottom hairline.
    fill_rrect_masked(
        canvas,
        x0 + inset,
        header_y + header_h - 1.0 * k,
        w - 2.0 * inset,
        1.0 * k,
        0.0,
        palette::rgba(palette::shade(palette::DEEP, 0.45), 0.55),
        card_clip,
    );

    let header_center = header_y + header_h * 0.5;
    let content_x = x0 + inset;
    let content_w = w - 2.0 * inset;
    let header_pad_x = (8.0 * z).max(6.0) * k;
    let header_gap = (6.0 * fs).max(4.0) * k;

    // Kind badge.
    let badge = (15.5 * fs).max(13.0) * k;
    let badge_x = content_x + header_pad_x;
    let badge_y = header_center - badge * 0.5;
    let badge_r = (4.5 * z).max(3.0) * k;
    fill_rrect_masked(
        canvas,
        badge_x,
        badge_y,
        badge,
        badge,
        badge_r,
        palette::rgba(palette::shade(palette::DEEP, 0.2), 0.86),
        card_clip,
    );
    if let Some(path) = rrect_path(badge_x, badge_y, badge, badge, badge_r) {
        stroke_path_masked(
            canvas,
            &path,
            palette::rgba(palette::tint(palette.accent, 0.5), 0.55),
            1.0 * k,
            card_clip,
        );
    }
    let badge_font = 9.5 * fs * k;
    text::draw_centered(
        canvas,
        kind_letter(node.kind),
        badge_x + badge * 0.5,
        centered_baseline(header_center, badge_font, true),
        badge_font,
        true,
        palette::rgb(palette.accent_soft),
        card_clip,
    );

    // Header kind label.
    let label_x = badge_x + badge + header_gap;
    let label_text = node.kind.label().to_uppercase();

    // Image count pill on the right.
    let mut label_max_w = content_x + content_w - header_pad_x - label_x;
    let image_count = node.image_ids.len();
    if image_count > 0 {
        let pill_font = (8.6 * fs).max(8.0) * k;
        let pill_text = format!("{image_count} IMG");
        let pill_text_w = text::measure(&pill_text, pill_font, true);
        let pill_pad_x = (5.0 * z).max(4.0) * k;
        let pill_pad_y = 1.0 * k;
        let (asc, desc) = text::line_metrics(pill_font, true);
        let pill_h = asc + desc + pill_pad_y * 2.0;
        let pill_w = pill_text_w + pill_pad_x * 2.0;
        let pill_right = content_x + content_w - header_pad_x;
        let pill_x = pill_right - pill_w;
        let pill_y = header_center - pill_h * 0.5;
        fill_rrect_masked(
            canvas,
            pill_x,
            pill_y,
            pill_w,
            pill_h,
            4.0 * k,
            palette::rgba(palette::shade(palette::DEEP, 0.3), 0.82),
            card_clip,
        );
        text::draw(
            canvas,
            &pill_text,
            pill_x + pill_pad_x,
            centered_baseline(header_center, pill_font, true),
            pill_font,
            true,
            palette::rgb(palette.accent_soft),
            None,
            card_clip,
        );
        label_max_w = (pill_x - header_gap - label_x).max(0.0);
    }
    let label_font = 9.8 * fs * k;
    text::draw(
        canvas,
        &label_text,
        label_x,
        centered_baseline(header_center, label_font, true),
        label_font,
        true,
        palette::rgb(palette.header_ink),
        Some(label_max_w.max(1.0)),
        card_clip,
    );

    // Body layout mirrors editor/nodes.rs at the captured viewport zoom.
    let body_top = header_y + header_h;
    let body_bottom = y0 + h - inset;
    let pad_x = (10.0 * z).max(7.0) * k;
    let pad_top = (7.0 * z).max(4.0) * k;
    let pad_bottom = (6.0 * z).max(4.0) * k;
    let gap_x = (8.0 * z).max(5.0) * k;
    let tsize = (46.0 * z).max(30.0) * k;
    let inner_w = (w - 2.0 * inset - 2.0 * pad_x).max(40.0 * k);
    let has_thumb = image_count > 0;
    let text_w = if has_thumb {
        (inner_w - tsize - gap_x).max(24.0 * k)
    } else {
        inner_w
    };
    let text_x = content_x + pad_x;
    let text_top = body_top + pad_top;
    let text_gap = (3.0 * z).max(2.0) * k;

    let title_font = 13.6 * fs * k;
    let title_line_h = title_font * 1.22;
    let title_trimmed = node.title.trim().is_empty();
    let display_title = display_title(node);
    let title_budget = ((text_w / (title_font * 0.58)).floor() as usize).max(6);
    // Mirrors editor/nodes.rs: detailed cards get one ellipsized title line,
    // while overview zoom wraps up to two lines and hides preview/meta.
    let title_lines: Vec<String> = if show_detail {
        vec![ellipsize_chars(&display_title, title_budget)]
    } else {
        wrap_chars(&display_title, title_budget, 2)
    };
    let title_color = if title_trimmed {
        palette::rgba(palette::PAPER, 0.55)
    } else {
        palette::rgba(palette::PAPER, 0.98)
    };
    for (i, line) in title_lines.iter().enumerate() {
        let top = text_top + i as f32 * title_line_h;
        let baseline = baseline_in_line(top, title_line_h, title_font, true);
        text::draw(
            canvas,
            line,
            text_x,
            baseline,
            title_font,
            true,
            title_color,
            Some(text_w),
            card_clip,
        );
    }
    let title_bottom = text_top + title_lines.len() as f32 * title_line_h;

    if show_detail {
        // Preview (two wrapped lines). Layout consumes only the prefix it can
        // display; the rest of a large body is never scanned/copied here.
        let preview_font = 10.8 * fs * k;
        let preview_line_h = preview_font * 1.32;
        let preview_budget = ((text_w / (preview_font * 0.52)).floor() as usize).max(8);
        let (preview_lines, preview_empty) = wrap_preview(&node.body, preview_budget, 2);
        let preview_color = if preview_empty {
            palette::rgba(palette::MUTED, 0.62)
        } else {
            palette::rgba(palette::MUTED, 0.95)
        };
        let preview_top = title_bottom + text_gap;
        for (i, line) in preview_lines.iter().enumerate() {
            let top = preview_top + i as f32 * preview_line_h;
            let baseline = baseline_in_line(top, preview_line_h, preview_font, false);
            text::draw(
                canvas,
                line,
                text_x,
                baseline,
                preview_font,
                false,
                preview_color,
                Some(text_w),
                card_clip,
            );
        }

        // Meta row pinned to the bottom of the body.
        let content_bottom = body_bottom - pad_bottom;
        let meta_font = (9.4 * fs).max(8.5) * k;
        let meta_line_h = meta_font * 1.15;
        let meta_top = content_bottom - meta_line_h + 2.0 * k;
        let meta_baseline = baseline_in_line(meta_top, meta_line_h, meta_font, false);
        let meta_color = palette::rgba(palette::MUTED, 0.6);
        let (body_lines, body_chars) = body_stats(&node.body);
        let left_meta = if body_chars == 0 {
            String::new()
        } else {
            format!("{body_lines} ln · {body_chars} ch")
        };
        let right_meta = if image_count > 0 {
            plural_images(image_count)
        } else {
            String::new()
        };
        let right_w = if right_meta.is_empty() {
            0.0
        } else {
            text::measure(&right_meta, meta_font, false)
        };
        if !right_meta.is_empty() {
            text::draw_right(
                canvas,
                &right_meta,
                text_x + text_w,
                meta_baseline,
                meta_font,
                false,
                meta_color,
                text_w,
                card_clip,
            );
        }
        if !left_meta.is_empty() {
            let max_left = if right_w > 0.0 {
                (text_w - right_w - 6.0 * k).max(0.0)
            } else {
                text_w
            };
            text::draw(
                canvas,
                &left_meta,
                text_x,
                meta_baseline,
                meta_font,
                false,
                meta_color,
                Some(max_left),
                card_clip,
            );
        }
    }

    // Thumbnail box with embedded image (or placeholder). Only a thumbnail
    // whose actual box intersects the exact selected world region is drawn or
    // decoded.
    if has_thumb {
        let box_x = text_x + text_w + gap_x;
        let box_y = text_top;
        let box_intersects = rects_intersect(
            f64::from(box_x),
            f64::from(box_y),
            f64::from(tsize),
            f64::from(tsize),
            0.0,
            0.0,
            view.width,
            view.height,
        );
        if box_intersects {
            let box_r = (7.0 * z).max(4.0) * k;
            // Subtle box shadow.
            fill_rrect_masked(
                canvas,
                box_x - 1.0 * k,
                box_y + 1.5 * k,
                tsize + 2.0 * k,
                tsize + 2.0 * k,
                box_r,
                palette::rgba(0x000000, 0.25),
                card_clip,
            );
            fill_rrect_masked(
                canvas,
                box_x,
                box_y,
                tsize,
                tsize,
                box_r,
                palette::rgba(palette::shade(palette::DEEP, 0.1), 0.7),
                card_clip,
            );
            let image_id =
                node.image_ids.first().copied().ok_or_else(|| {
                    anyhow!("node {} has an image count but no image id", node.id)
                })?;
            let image = graph.image(image_id).ok_or_else(|| {
                anyhow!(
                    "node {} references image {image_id}, which is missing from the image store",
                    node.id
                )
            })?;
            let thumb = thumbs.get(image, budget)?;
            budget.charge((tsize * tsize) as u64)?;
            blit_thumb_cover(
                canvas,
                thumb.as_ref(),
                f64::from(box_x),
                f64::from(box_y),
                f64::from(tsize),
                f64::from((6.0 * z).max(3.5) * k),
                card_clip,
            )?;
            if let Some(path) = rrect_path(box_x, box_y, tsize, tsize, box_r) {
                stroke_path_masked(
                    canvas,
                    &path,
                    palette::rgba(palette::tint(palette.accent, 0.35), 0.75),
                    1.0 * k,
                    card_clip,
                );
            }
        }
    }

    // Crisp card border on top.
    if let Some(path) = rrect_path(x0, y0, w, h, radius) {
        stroke_path_masked(
            canvas,
            &path,
            palette::rgba(palette.border, 0.95),
            1.0 * k,
            card_clip,
        );
    }
    budget.charge(((w * h) * 4.0) as u64)?;
    Ok(())
}

fn draw_ports(canvas: &mut Pixmap, node: &Node, view: &View) {
    let k = view.screen_len(1.0);
    let palette: KindPalette = palette::kind_palette(node.kind);
    let accent = palette.accent;
    // editor/geometry.rs: port_visual_radius(zoom) = max(PORT_R * zoom, 5.4)
    let base_vis = (6.5 * view.zoom).max(5.4) * k;
    let h_world = card_height(node.kind);
    let nx = f64::from(node.x);
    let ny = f64::from(node.y);
    let port_y_world = ny + h_world * 0.56;
    for side in [PortSide::Input, PortSide::Output] {
        let port_x_world = match side {
            PortSide::Input => nx,
            PortSide::Output => nx + NODE_W,
        };
        let (px, py) = view.px(port_x_world, port_y_world);
        let cx = px as f32;
        let cy = py as f32;
        let vis = base_vis as f32;
        if !(cx.is_finite() && cy.is_finite() && vis.is_finite() && vis > 0.0) {
            continue;
        }
        // Jack shadow.
        fill_circle(
            canvas,
            cx,
            cy + (1.2 * k) as f32,
            vis + (1.6 * k) as f32,
            palette::rgba(0x000000, 0.35),
        );
        // Outer jack with vertical glossy gradient.
        if let Some(path) = PathBuilder::from_circle(cx, cy, vis) {
            let paint = vertical_gradient(
                cx,
                cy - vis,
                cy + vis,
                palette::rgb(palette::tint(accent, 0.58)),
                palette::rgb(palette::shade(accent, 0.08)),
            );
            fill_path(canvas, &path, &paint);
            stroke_path(
                canvas,
                &path,
                palette::rgb(palette::tint(accent, 0.26)),
                (1.0 * k) as f32,
            );
        }
        // Inner contact pin/socket.
        let (contact_r, contact_color) = match side {
            PortSide::Input => (
                vis * 0.66 * 0.5,
                palette::rgba(palette::shade(palette::DEEP, 0.55), 0.96),
            ),
            PortSide::Output => (
                vis * 0.74 * 0.5,
                palette::rgba(palette::tint(palette::PAPER, 0.3), 0.95),
            ),
        };
        fill_circle(canvas, cx, cy, contact_r, contact_color);
    }
}

// ---------------------------------------------------------------------------
// Freehand ink overlay
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Sample {
    x: f64,
    y: f64,
    half: f64,
}

fn mapped_sample(view: &View, x: f32, y: f32, width: f64, pressure: f32) -> Option<Sample> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let p = if pressure.is_finite() {
        f64::from(pressure.clamp(0.0, 1.0))
    } else {
        0.5
    };
    let (px, py) = view.px(f64::from(x), f64::from(y));
    let half = 0.5 * width * (0.25 + 0.75 * p) * view.scale;
    if !(px.is_finite() && py.is_finite() && half.is_finite()) {
        return None;
    }
    Some(Sample {
        x: px,
        y: py,
        half: half.max(0.05),
    })
}

fn dense_sample(a: Sample, c: Sample, b: Sample, t: f64) -> Sample {
    let mt = 1.0 - t;
    Sample {
        x: mt * mt * a.x + 2.0 * mt * t * c.x + t * t * b.x,
        y: mt * mt * a.y + 2.0 * mt * t * c.y + t * t * b.y,
        half: (mt * mt * a.half + 2.0 * mt * t * c.half + t * t * b.half).max(0.05),
    }
}

type RibbonGeometry = (
    Option<Path>,
    Option<(f64, f64, f64)>,
    Option<(f64, f64, f64)>,
);

fn build_ink_ribbon(samples: &[Sample], clip: ClipRect, min_cap: f64) -> RibbonGeometry {
    if samples.len() < 2 {
        if let Some(p) = samples.first() {
            return (None, Some((p.x, p.y, p.half.max(min_cap).max(0.0))), None);
        }
        return (None, None, None);
    }
    let n = samples.len();
    let mut left: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut right: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut last_normal = (0.0_f64, 1.0_f64);
    for i in 0..n {
        let prev = &samples[i.saturating_sub(1)];
        let next = &samples[(i + 1).min(n - 1)];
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
        let p = &samples[i];
        left.push((p.x + normal.0 * p.half, p.y + normal.1 * p.half));
        right.push((p.x - normal.0 * p.half, p.y - normal.1 * p.half));
    }
    let mut polygon = Vec::with_capacity(n * 2);
    polygon.extend_from_slice(&left);
    polygon.extend(right.iter().rev().copied());
    let clipped = clip_polygon(&polygon, clip);
    let path = polygon_path(&clipped);
    let first = samples[0];
    let last = samples[n - 1];
    (
        path,
        Some((first.x, first.y, first.half.max(min_cap).max(0.0))),
        Some((last.x, last.y, last.half.max(min_cap).max(0.0))),
    )
}

fn draw_ink_dot(
    canvas: &mut Pixmap,
    sample: Sample,
    r: f64,
    color: Color,
    clip: ClipRect,
    budget: &mut Budget,
) -> Result<()> {
    if let Some(path) = clipped_circle_path(sample.x, sample.y, r, clip) {
        // Charge only the visible clipped intersection; a huge dot covering a
        // tiny crop is cheap even though its full radius is enormous.
        let x0 = (sample.x - r).max(clip.min_x);
        let y0 = (sample.y - r).max(clip.min_y);
        let x1 = (sample.x + r).min(clip.max_x);
        let y1 = (sample.y + r).min(clip.max_y);
        let area = ((x1 - x0).max(0.0) * (y1 - y0).max(0.0)) as u64;
        budget.charge(area.saturating_mul(4).saturating_add(16))?;
        fill_path(canvas, &path, &solid(color));
    }
    Ok(())
}

pub(crate) fn draw_ink(
    canvas: &mut Pixmap,
    graph: &Graph,
    view: &View,
    budget: &mut Budget,
) -> Result<()> {
    let strokes = graph.strokes();
    if strokes.is_empty() {
        return Ok(());
    }
    let mut total_samples = 0usize;
    let world_left = view.left;
    let world_top = view.top;
    let world_right = view.left + view.width / view.scale;
    let world_bottom = view.top + view.height / view.scale;
    let clip_exact = view.clip_rect();
    let k = view.screen_len(1.0);
    let min_cap = view.screen_len(0.05).max(1e-6);
    let min_dot = view.screen_len(0.4).max(1e-6);
    let dot_threshold = view.screen_len(0.05).max(1e-6);

    for stroke in strokes {
        budget.check_cancel()?;
        let width = f64::from(stroke.width);
        if !(width.is_finite() && width > 0.0) {
            continue;
        }
        let color = palette::rgb(stroke.color & 0x00FF_FFFF);
        let max_half_world = 0.5 * width;
        // Single-sample and collapsed dots use the editor's minimum 0.4
        // screen-px radius (see `view.screen_len(0.4)` below), which can be
        // much larger than the pressure-scaled world half-width at low zoom.
        // Cull using the actual maximum extent of both dots and ribbon caps so
        // a minimum-radius dot straddling a fractional region edge is kept.
        let min_dot_world = view.screen_len(0.4) / view.scale;
        let margin = max_half_world.max(min_dot_world) + 1e-4;
        let points = &stroke.points;
        if points.is_empty() {
            continue;
        }
        // Stroke bbox cull.
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for p in points {
            let px = f64::from(p.x);
            let py = f64::from(p.y);
            if !(px.is_finite() && py.is_finite()) {
                continue;
            }
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
        if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite()) {
            continue;
        }
        if max_x + margin <= world_left
            || min_x - margin >= world_right
            || max_y + margin <= world_top
            || min_y - margin >= world_bottom
        {
            continue;
        }

        if points.len() == 1 {
            let Some(sample) =
                mapped_sample(view, points[0].x, points[0].y, width, points[0].pressure)
            else {
                continue;
            };
            let r = sample.half.max(min_dot);
            draw_ink_dot(canvas, sample, r, color, clip_exact, budget)?;
            continue;
        }

        let mapped: Vec<Option<Sample>> = points
            .iter()
            .map(|p| mapped_sample(view, p.x, p.y, width, p.pressure))
            .collect();
        if mapped.iter().any(|m| m.is_none()) {
            // Defensive: a stroke with non-finite coordinates is never drawn.
            continue;
        }
        let mapped: Vec<Sample> = mapped.into_iter().flatten().collect();
        if mapped.is_empty() {
            continue;
        }
        // A multi-point stroke whose samples all coincide collapses to one
        // round dot instead of disappearing into a zero-length ribbon.
        let mut spread = 0.0_f64;
        for sample in &mapped {
            let dx = sample.x - mapped[0].x;
            let dy = sample.y - mapped[0].y;
            spread = spread.max((dx * dx + dy * dy).sqrt());
        }
        if mapped.len() < 2 || spread <= dot_threshold {
            let sample = mapped[0];
            let r = sample.half.max(min_dot);
            draw_ink_dot(canvas, sample, r, color, clip_exact, budget)?;
            continue;
        }
        let max_half_px = 0.5 * width * view.scale;
        let clip_pad = clip_exact.expand(max_half_px + 6.0 * k + 2.0);
        let midpoint = |a: &Sample, b: &Sample| Sample {
            x: 0.5 * (a.x + b.x),
            y: 0.5 * (a.y + b.y),
            half: 0.5 * (a.half + b.half),
        };
        let n = mapped.len();
        let mut runs: Vec<Vec<Sample>> = Vec::new();
        let mut current: Vec<Sample> = Vec::new();
        let push_dense = |dense: &mut Vec<Sample>, sample: Sample| {
            if let Some(last) = dense.last() {
                let dx = last.x - sample.x;
                let dy = last.y - sample.y;
                if dx * dx + dy * dy < 0.0025 {
                    return;
                }
            }
            dense.push(sample);
        };
        for i in 1..n {
            let a = if i == 1 {
                mapped[0]
            } else {
                midpoint(&mapped[i - 1], &mapped[i])
            };
            let c = mapped[i];
            let b = if i == n - 1 {
                mapped[n - 1]
            } else {
                midpoint(&mapped[i], &mapped[i + 1])
            };
            // Reject segments far outside the clip rectangle.
            let seg_min_x = a.x.min(b.x).min(c.x) - max_half_px;
            let seg_max_x = a.x.max(b.x).max(c.x) + max_half_px;
            let seg_min_y = a.y.min(b.y).min(c.y) - max_half_px;
            let seg_max_y = a.y.max(b.y).max(c.y) + max_half_px;
            if !clip_pad.intersects_bbox(seg_min_x, seg_min_y, seg_max_x, seg_max_y) {
                if !current.is_empty() {
                    runs.push(std::mem::take(&mut current));
                }
                continue;
            }
            let approx = ((a.x - c.x).powi(2) + (a.y - c.y).powi(2)).sqrt()
                + ((c.x - b.x).powi(2) + (c.y - b.y).powi(2)).sqrt();
            let steps = if approx.is_finite() {
                ((approx / 3.0).ceil() as usize).clamp(2, 40)
            } else {
                40
            };
            let start_s = if i > 1 && !current.is_empty() { 1 } else { 0 };
            for s in start_s..=steps {
                let t = s as f64 / steps as f64;
                let sample = dense_sample(a, c, b, t);
                if current.is_empty()
                    && s == start_s
                    && sample.x.is_finite()
                    && sample.y.is_finite()
                {
                    current.push(sample);
                } else {
                    push_dense(&mut current, sample);
                }
                total_samples += 1;
                if total_samples > MAX_INK_SAMPLES {
                    bail!(
                        "selected region contains too much freehand ink to render within limits; select a smaller area"
                    );
                }
            }
        }
        if !current.is_empty() {
            runs.push(current);
        }

        for run in runs {
            if run.len() < 2 {
                continue;
            }
            let pts: Vec<Pt> = run
                .iter()
                .map(|s| Pt {
                    x: s.x,
                    y: s.y,
                    h: s.half,
                })
                .collect();
            let clipped = clip_runs(&pts, clip_pad);
            for piece in clipped {
                if piece.is_empty() {
                    continue;
                }
                let samples: Vec<Sample> = piece
                    .iter()
                    .map(|p| Sample {
                        x: p.x,
                        y: p.y,
                        half: p.h.max(min_cap),
                    })
                    .collect();
                // Charge visible raster work per clipped stroke piece.
                let mut bx0 = f64::INFINITY;
                let mut by0 = f64::INFINITY;
                let mut bx1 = f64::NEG_INFINITY;
                let mut by1 = f64::NEG_INFINITY;
                for p in &samples {
                    bx0 = bx0.min(p.x - p.half);
                    by0 = by0.min(p.y - p.half);
                    bx1 = bx1.max(p.x + p.half);
                    by1 = by1.max(p.y + p.half);
                }
                let cx0 = bx0.max(0.0);
                let cy0 = by0.max(0.0);
                let cx1 = bx1.min(view.width);
                let cy1 = by1.min(view.height);
                let area = ((cx1 - cx0).max(0.0) * (cy1 - cy0).max(0.0)) as u64;
                budget.charge(area.saturating_add(samples.len() as u64))?;
                let (path, cap_a, cap_b) = build_ink_ribbon(&samples, clip_exact, min_cap);
                if let Some(path) = path {
                    fill_path(canvas, &path, &solid(color));
                }
                if let Some((x, y, r)) = cap_a {
                    fill_clipped_circle(canvas, x, y, r, color, clip_exact);
                }
                if let Some((x, y, r)) = cap_b {
                    fill_clipped_circle(canvas, x, y, r, color, clip_exact);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "raster_tests.rs"]
mod raster_tests;
