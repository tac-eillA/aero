//! Vector freehand ink stored on a graph and rasterized for compiled briefs.
//!
//! Strokes live in graph world coordinates (the same coordinate space as
//! [`super::Node`] positions) and are persisted in editable vector form. The
//! renderer fits the ink into a bounded, opaque PNG with a deep petrol
//! background for the agent's compiled brief.

use std::fmt;
use std::io::Cursor;

use anyhow::{anyhow, bail};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

/// Maximum number of strokes stored in one graph.
pub const MAX_INK_STROKES: usize = 4_096;
/// Maximum number of samples in one stroke.
pub const MAX_INK_POINTS_PER_STROKE: usize = 32_768;
/// Maximum total number of samples across all strokes in one graph.
pub const MAX_INK_TOTAL_POINTS: usize = 131_072;
/// Largest finite canvas coordinate accepted for an ink sample.
pub const MAX_INK_WORLD_COORD: f32 = 1_000_000_000.0;
/// Minimum stroke width in graph units.
pub const MIN_STROKE_WIDTH: f32 = 1.0;
/// Maximum stroke width in graph units.
pub const MAX_STROKE_WIDTH: f32 = 64.0;
/// Deep petrol canvas background (`#0c1f28`), opacity is always full.
pub const DRAWING_BACKGROUND: [u8; 3] = [0x0c, 0x1f, 0x28];
/// Largest width or height of a rendered sketch PNG.
pub const MAX_DRAWING_DIMENSION: u32 = 1_600;
/// Maximum pixel count of a rendered sketch PNG.
pub const MAX_DRAWING_PIXELS: u64 = 4_000_000;

const DRAWING_PADDING: f64 = 24.0;
const MAX_DRAWING_SCALE: f64 = 4.0;
// Bounds the total pixel work spent rasterizing a hostile drawing.
const MAX_RASTER_WORK: u64 = 120_000_000;

/// One pressure-sensitive sample of a freehand stroke in graph world units.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InkPoint {
    /// Canvas x coordinate (finite graph units).
    pub x: f32,
    /// Canvas y coordinate (finite graph units).
    pub y: f32,
    /// Pointer pressure factor in `0.0..=1.0` (`1.0` for a default pointer).
    pub pressure: f32,
}

/// One freehand stroke: ordered samples, RGB hex color, and width in graph units.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Stroke {
    /// Ordered samples. A single sample renders as a round dot.
    pub points: Vec<InkPoint>,
    /// Opaque RGB hex color (`0xRRGGBB`, high byte zero).
    pub color: u32,
    /// Line width in graph units (`1.0..=64.0`).
    pub width: f32,
}

impl Stroke {
    /// Validate this stroke's fields and point budget.
    pub fn validate(&self, label: &str) -> anyhow::Result<()> {
        if !self.width.is_finite() || !(MIN_STROKE_WIDTH..=MAX_STROKE_WIDTH).contains(&self.width) {
            bail!(
                "{label} has invalid width {}; width must be finite and between {} and {} graph units",
                self.width,
                MIN_STROKE_WIDTH,
                MAX_STROKE_WIDTH
            );
        }
        if self.color > 0x00FF_FFFF {
            bail!(
                "{label} has invalid color 0x{:08x}; use an opaque RGB hex value 0x000000..=0xFFFFFF",
                self.color
            );
        }
        if self.points.is_empty() {
            bail!("{label} has no points; add at least one sample (a single point is a dot)");
        }
        if self.points.len() > MAX_INK_POINTS_PER_STROKE {
            bail!(
                "{label} has {} points, exceeding the {MAX_INK_POINTS_PER_STROKE} point per-stroke limit",
                self.points.len()
            );
        }
        for (index, point) in self.points.iter().enumerate() {
            let sample = index + 1;
            if !point.x.is_finite() || !point.y.is_finite() {
                bail!(
                    "{label} point {sample} has non-finite coordinates (x={}, y={}); coordinates must be finite",
                    point.x,
                    point.y
                );
            }
            if point.x.abs() > MAX_INK_WORLD_COORD || point.y.abs() > MAX_INK_WORLD_COORD {
                bail!(
                    "{label} point {sample} is outside the supported canvas range (±{MAX_INK_WORLD_COORD}); got ({}, {})",
                    point.x,
                    point.y
                );
            }
            if !point.pressure.is_finite() || !(0.0..=1.0).contains(&point.pressure) {
                bail!(
                    "{label} point {sample} has invalid pressure {}; pressure must be finite and between 0 and 1",
                    point.pressure
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrokeJson {
    points: BoundedPoints,
    color: u32,
    width: f32,
}

impl<'de> Deserialize<'de> for Stroke {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = StrokeJson::deserialize(deserializer)?;
        Ok(Stroke {
            points: raw.points.0,
            color: raw.color,
            width: raw.width,
        })
    }
}

/// Sequence wrapper that rejects an over-long points array as soon as the
/// per-stroke limit is crossed, without allocating for the remaining points.
struct BoundedPoints(Vec<InkPoint>);

impl<'de> Deserialize<'de> for BoundedPoints {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(BoundedPointsVisitor)
    }
}

struct BoundedPointsVisitor;

impl<'de> Visitor<'de> for BoundedPointsVisitor {
    type Value = BoundedPoints;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a list of ink points")
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let capacity = seq.size_hint().unwrap_or(0).min(MAX_INK_POINTS_PER_STROKE);
        let mut points = Vec::with_capacity(capacity);
        while let Some(point) = seq.next_element::<InkPoint>()? {
            if points.len() >= MAX_INK_POINTS_PER_STROKE {
                return Err(de::Error::custom(format!(
                    "stroke has more than {MAX_INK_POINTS_PER_STROKE} points, exceeding the {MAX_INK_POINTS_PER_STROKE} point per-stroke limit"
                )));
            }
            points.push(point);
        }
        Ok(BoundedPoints(points))
    }
}

/// Validate an entire stroke list, including graph-wide count limits.
pub fn validate_strokes(strokes: &[Stroke]) -> anyhow::Result<()> {
    if strokes.len() > MAX_INK_STROKES {
        bail!(
            "drawing has {} strokes, exceeding the {MAX_INK_STROKES} stroke limit",
            strokes.len()
        );
    }
    let mut total_points = 0usize;
    for (index, stroke) in strokes.iter().enumerate() {
        let label = format!("stroke {}", index + 1);
        stroke.validate(&label)?;
        total_points = total_points.saturating_add(stroke.points.len());
        if total_points > MAX_INK_TOTAL_POINTS {
            bail!(
                "drawing exceeds the {MAX_INK_TOTAL_POINTS} total point limit; erase some ink and try again"
            );
        }
    }
    Ok(())
}

/// Validate one new stroke against the current counts without mutating.
pub fn validate_added_stroke(
    current_stroke_count: usize,
    current_point_count: usize,
    stroke: &Stroke,
) -> anyhow::Result<()> {
    if current_stroke_count >= MAX_INK_STROKES {
        bail!("cannot add stroke: drawing already has the maximum of {MAX_INK_STROKES} strokes");
    }
    stroke.validate(&format!("stroke {}", current_stroke_count + 1))?;
    let total = current_point_count.saturating_add(stroke.points.len());
    if total > MAX_INK_TOTAL_POINTS {
        bail!(
            "cannot add stroke: drawing would have {total} points, exceeding the {MAX_INK_TOTAL_POINTS} total point limit"
        );
    }
    Ok(())
}

/// Mapping from graph world coordinates to rendered sketch pixel coordinates.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SketchTransform {
    pub left_world: f64,
    pub top_world: f64,
    pub scale: f64,
    pub width: u32,
    pub height: u32,
}

impl SketchTransform {
    /// Convert a graph world point to pixel coordinates (origin top-left).
    pub fn world_to_pixel(&self, x: f32, y: f32) -> (f64, f64) {
        (
            (f64::from(x) - self.left_world) * self.scale,
            (f64::from(y) - self.top_world) * self.scale,
        )
    }

    /// Whether a pixel location falls inside the rendered image.
    pub fn contains_pixel(&self, px: f64, py: f64) -> bool {
        px >= 0.0 && py >= 0.0 && px <= f64::from(self.width) && py <= f64::from(self.height)
    }
}

/// A rendered sketch PNG plus the world-to-pixel mapping used for it.
pub(crate) struct RenderedSketch {
    pub png: Vec<u8>,
    pub transform: SketchTransform,
}

/// Compute the sketch bounds, scaled dimensions, and world-to-pixel mapping
/// without allocating a canvas or encoding a PNG. Used by compilation to
/// measure the drawing Markdown section before deciding whether to rasterize.
pub(crate) fn sketch_layout(strokes: &[Stroke]) -> anyhow::Result<SketchTransform> {
    validate_strokes(strokes)?;
    if strokes.is_empty() {
        bail!("cannot render drawing: the drawing is empty; draw something before exporting");
    }

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut max_half_width = 0.0f64;
    for stroke in strokes {
        let half = f64::from(stroke.width) * 0.5;
        max_half_width = max_half_width.max(half);
        for point in &stroke.points {
            let x = f64::from(point.x);
            let y = f64::from(point.y);
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }

    let content_min_x = min_x - max_half_width;
    let content_min_y = min_y - max_half_width;
    let content_max_x = max_x + max_half_width;
    let content_max_y = max_y + max_half_width;
    let content_width = (content_max_x - content_min_x).max(f64::EPSILON);
    let content_height = (content_max_y - content_min_y).max(f64::EPSILON);
    if !content_width.is_finite() || !content_height.is_finite() {
        bail!("cannot render drawing: ink bounds are not finite");
    }

    let available = f64::from(MAX_DRAWING_DIMENSION) - 2.0 * DRAWING_PADDING;
    let fit_scale = (available / content_width).min(available / content_height);
    let scale = fit_scale.min(MAX_DRAWING_SCALE);
    if !scale.is_finite() || scale <= 0.0 {
        bail!("cannot render drawing: ink bounds cannot be fitted into an image");
    }

    let content_px_width = (content_width * scale).ceil().clamp(1.0, available);
    let content_px_height = (content_height * scale).ceil().clamp(1.0, available);
    let width = (content_px_width + 2.0 * DRAWING_PADDING).ceil() as u32;
    let height = (content_px_height + 2.0 * DRAWING_PADDING).ceil() as u32;
    if width == 0 || height == 0 || width > MAX_DRAWING_DIMENSION || height > MAX_DRAWING_DIMENSION
    {
        bail!(
            "cannot render drawing: computed image size {width}×{height} exceeds the {MAX_DRAWING_DIMENSION} px limit"
        );
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_DRAWING_PIXELS {
        bail!(
            "cannot render drawing: {width}×{height} exceeds the {MAX_DRAWING_PIXELS} pixel limit"
        );
    }

    // The world-to-pixel mapping includes the padding border so the mapping
    // exposed to the brief matches the pixels actually drawn.
    let left_world = content_min_x - DRAWING_PADDING / scale;
    let top_world = content_min_y - DRAWING_PADDING / scale;
    Ok(SketchTransform {
        left_world,
        top_world,
        scale,
        width,
        height,
    })
}

/// Render strokes into a deterministic, antialiased PNG on the petrol canvas.
pub(crate) fn render_sketch(strokes: &[Stroke]) -> anyhow::Result<RenderedSketch> {
    let transform = sketch_layout(strokes)?;
    let (width, height) = (transform.width, transform.height);
    let scale = transform.scale;

    let background = Rgba([
        DRAWING_BACKGROUND[0],
        DRAWING_BACKGROUND[1],
        DRAWING_BACKGROUND[2],
        255,
    ]);
    let mut canvas = RgbaImage::from_pixel(width, height, background);
    let mut work = 0u64;

    for stroke in strokes {
        let r = ((stroke.color >> 16) & 0xFF) as u8;
        let g = ((stroke.color >> 8) & 0xFF) as u8;
        let b = (stroke.color & 0xFF) as u8;
        let color = [r, g, b];

        if stroke.points.len() == 1 {
            let point = stroke.points[0];
            let (px, py) = transform.world_to_pixel(point.x, point.y);
            let radius = pixel_radius(stroke.width, point.pressure, scale);
            draw_disc(&mut canvas, px, py, radius, color, &mut work)?;
            continue;
        }

        let first = stroke.points[0];
        let (mut x0, mut y0) = transform.world_to_pixel(first.x, first.y);
        let mut r0 = pixel_radius(stroke.width, first.pressure, scale);
        for &point in &stroke.points[1..] {
            let (x1, y1) = transform.world_to_pixel(point.x, point.y);
            let r1 = pixel_radius(stroke.width, point.pressure, scale);
            draw_capsule(&mut canvas, x0, y0, r0, x1, y1, r1, color, &mut work)?;
            x0 = x1;
            y0 = y1;
            r0 = r1;
        }
    }

    let mut png = Vec::new();
    DynamicImage::ImageRgba8(canvas)
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|err| anyhow!("failed to encode drawing PNG: {err}"))?;
    if png.len() > super::MAX_IMAGE_BYTES {
        bail!(
            "rendered drawing PNG is {} bytes, exceeding the {} byte image limit; simplify the drawing",
            png.len(),
            super::MAX_IMAGE_BYTES
        );
    }

    Ok(RenderedSketch { png, transform })
}

fn pixel_radius(width: f32, pressure: f32, scale: f64) -> f64 {
    let factor = 0.25 + 0.75 * f64::from(pressure);
    f64::from(width) * factor * scale * 0.5
}

#[inline]
fn blend_pixel(pixel: &mut Rgba<u8>, color: [u8; 3], coverage: f32) {
    if coverage <= 0.0 {
        return;
    }
    if coverage >= 1.0 {
        pixel.0 = [color[0], color[1], color[2], 255];
        return;
    }
    let inv = 1.0 - coverage;
    for (channel, &src_channel) in color.iter().enumerate() {
        let dst = f32::from(pixel.0[channel]);
        let src = f32::from(src_channel);
        pixel.0[channel] = (src * coverage + dst * inv).round().clamp(0.0, 255.0) as u8;
    }
    pixel.0[3] = 255;
}

#[inline]
fn charge_work(work: &mut u64, area: u64) -> anyhow::Result<()> {
    *work = work.saturating_add(area);
    if *work > MAX_RASTER_WORK {
        bail!(
            "drawing is too dense to render within the raster work limit; simplify or erase some strokes"
        );
    }
    Ok(())
}

fn pixel_bounds(
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    width: u32,
    height: u32,
) -> Option<(u32, u32, u32, u32)> {
    let x0 = min_x.floor().max(0.0);
    let y0 = min_y.floor().max(0.0);
    let x1 = max_x.ceil().min(f64::from(width));
    let y1 = max_y.ceil().min(f64::from(height));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0 as u32, y0 as u32, x1 as u32, y1 as u32))
}

fn draw_disc(
    canvas: &mut RgbaImage,
    cx: f64,
    cy: f64,
    radius: f64,
    color: [u8; 3],
    work: &mut u64,
) -> anyhow::Result<()> {
    let reach = radius.max(0.0) + 1.0;
    let Some((x0, y0, x1, y1)) = pixel_bounds(
        cx - reach,
        cy - reach,
        cx + reach,
        cy + reach,
        canvas.width(),
        canvas.height(),
    ) else {
        return Ok(());
    };
    charge_work(work, u64::from(x1 - x0) * u64::from(y1 - y0))?;
    for y in y0..y1 {
        let py = f64::from(y) + 0.5;
        for x in x0..x1 {
            let px = f64::from(x) + 0.5;
            let distance = ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt();
            let coverage = (radius - distance + 0.5).clamp(0.0, 1.0) as f32;
            if coverage > 0.0 {
                blend_pixel(canvas.get_pixel_mut(x, y), color, coverage);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_capsule(
    canvas: &mut RgbaImage,
    ax: f64,
    ay: f64,
    ar: f64,
    bx: f64,
    by: f64,
    br: f64,
    color: [u8; 3],
    work: &mut u64,
) -> anyhow::Result<()> {
    let vx = bx - ax;
    let vy = by - ay;
    let length_squared = vx * vx + vy * vy;
    let max_radius = ar.max(br);
    if length_squared <= 1.0e-12 {
        return draw_disc(canvas, ax, ay, max_radius, color, work);
    }

    let reach = max_radius.max(0.0) + 1.0;
    let Some((x0, y0, x1, y1)) = pixel_bounds(
        ax.min(bx) - reach,
        ay.min(by) - reach,
        ax.max(bx) + reach,
        ay.max(by) + reach,
        canvas.width(),
        canvas.height(),
    ) else {
        return Ok(());
    };
    charge_work(work, u64::from(x1 - x0) * u64::from(y1 - y0))?;

    for y in y0..y1 {
        let py = f64::from(y) + 0.5;
        for x in x0..x1 {
            let px = f64::from(x) + 0.5;
            let t = (((px - ax) * vx + (py - ay) * vy) / length_squared).clamp(0.0, 1.0);
            let nearest_x = ax + t * vx;
            let nearest_y = ay + t * vy;
            let dx = px - nearest_x;
            let dy = py - nearest_y;
            let distance = (dx * dx + dy * dy).sqrt();
            let radius = ar + (br - ar) * t;
            let coverage = (radius - distance + 0.5).clamp(0.0, 1.0) as f32;
            if coverage > 0.0 {
                blend_pixel(canvas.get_pixel_mut(x, y), color, coverage);
            }
        }
    }
    Ok(())
}
