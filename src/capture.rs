//! Selected-area graph capture renderer.
//!
//! Renders only the graph content inside an axis-aligned region of graph
//! coordinates into a real, opaque PNG: deep petrol ground, grid, glossy
//! connection curves, node cards with live text and embedded image
//! thumbnails, jack ports, and the pressure-sensitive freehand ink overlay.
//!
//! This is a pure in-memory rasterizer (tiny-skia + system font outlines via
//! fontdb/ttf-parser). It never reads a desktop framebuffer, invokes external
//! applications, or adds hidden graph metadata to the image. Pixels outside
//! the selected bounds are never drawn, and partially intersecting cards,
//! thumbnails, wires, and ink strokes are clipped exactly at the selection.
//!
//! Capture glyphs come from an installed system sans-serif face
//! (`fontdb::Database::load_system_fonts`, with fontconfig-resolved fallback
//! faces for missing glyphs). No font payload is bundled or emitted into PNG.

mod palette;
mod raster;
mod text;

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use gpui::RenderImage;
use tiny_skia::Pixmap;

use crate::gesture::Region;
use crate::graph::Graph;

/// Base output scale in pixels per graph unit (independent of editor zoom).
pub const BASE_PIXELS_PER_UNIT: f64 = 2.0;
/// Largest output width or height in pixels.
pub const MAX_OUTPUT_DIMENSION: u32 = 2_400;
/// Largest output pixel count.
pub const MAX_OUTPUT_PIXELS: u64 = 4_000_000;
/// Largest absolute coordinate accepted for a capture region.
pub const MAX_REGION_COORD: f32 = 1_000_000_000.0;
/// Largest accepted region span in graph units.
pub const MAX_REGION_SPAN: f32 = 1_000_000.0;
/// Largest edge of the bounded preview handed to the UI. The submitted PNG is
/// always rendered at full capture resolution.
pub const MAX_PREVIEW_EDGE: u32 = 960;
/// Upper bound on the scale-up applied to a tiny selection so it covers at
/// least one output pixel without creating unrepresentable geometry.
const MAX_SUBPIXEL_GUARD_SCALE: f64 = 1_000_000.0;

/// Render the graph content inside `region` into encoded PNG bytes (RGB/RGBA
/// 8-bit, fully opaque, with no ancillary text or path metadata).
///
/// This is the 1× editor-zoom wrapper around [`render_region_at_zoom`].
pub fn render_region(graph: &Graph, region: Region) -> Result<Vec<u8>> {
    render_region_at_zoom(graph, region, 1.0)
}

/// Render the graph content inside `region` as it is visibly presented in the
/// editor at viewport `zoom` (for example 0.4 for an overview/fitted graph or
/// 1.0 for 100%). Cards hide descriptions/meta below the editor's detail
/// threshold, clamp typography, and adjust their spacing/thumbnail sizes the
/// same way the GPUI card renderer does; wires, ports, grid and ink keep the
/// same world positions with screen-sized styling scaled to the capture
/// resolution.
///
/// The output covers exactly the selected region at a fixed, screen-independent
/// high resolution (up to [`MAX_OUTPUT_DIMENSION`] and [`MAX_OUTPUT_PIXELS`]).
/// Only graph content is drawn: no selection marquee, gesture hints, cursor
/// rings, inspector chrome, or content outside the selected bounds.
///
/// # Errors
///
/// Returns a descriptive error when the selection is empty, has non-finite or
/// out-of-range coordinates, is too large to represent, the zoom is invalid,
/// or the region contains more geometry than the bounded rasterizer accepts.
pub fn render_region_at_zoom(graph: &Graph, region: Region, zoom: f32) -> Result<Vec<u8>> {
    let cancelled: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
    let canvas = rasterize_capture(graph, region, zoom, &cancelled)?
        .ok_or_else(|| anyhow!("capture rendering was cancelled before encoding"))?;
    encode_capture_png(&canvas)
}

/// A capture render ready to hand to the selection panel: the exact encoded
/// PNG bytes that are submitted and a bounded preview built from the same
/// already-rendered pixels (without decoding the PNG again).
pub struct CaptureRender {
    /// Exact PNG bytes submitted to the model and retained for retry.
    pub png: Vec<u8>,
    /// Full capture width in pixels.
    pub width: u32,
    /// Full capture height in pixels.
    pub height: u32,
    /// Bounded BGRA preview for `gpui::img`, derived directly from the pixels
    /// that were encoded into `png`.
    pub preview: Arc<RenderImage>,
}

/// Render one zoom-aware capture for the UI handoff. `cancelled` is polled
/// between raster stages and before PNG/preview encoding; when it becomes true
/// this returns `Ok(None)` without producing stale output.
///
/// The submitted PNG remains the full-resolution renderer output, while the
/// preview is downsampled from those exact pixels (bounded to
/// [`MAX_PREVIEW_EDGE`]) so auto-send never has to decode the PNG a second
/// time. Invalid regions and zoom still return descriptive errors.
pub fn render_capture(
    graph: &Graph,
    region: Region,
    zoom: f32,
    cancelled: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<Option<CaptureRender>> {
    let cancelled: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(cancelled);
    let Some(canvas) = rasterize_capture(graph, region, zoom, &cancelled)? else {
        return Ok(None);
    };
    if cancelled() {
        return Ok(None);
    }
    let png = encode_capture_png(&canvas)?;
    if cancelled() {
        return Ok(None);
    }
    let preview = preview_from_pixmap(&canvas)?;
    let width = canvas.width();
    let height = canvas.height();
    Ok(Some(CaptureRender {
        png,
        width,
        height,
        preview,
    }))
}

fn encode_capture_png(canvas: &Pixmap) -> Result<Vec<u8>> {
    canvas
        .encode_png()
        .map_err(|err| anyhow!("failed to encode capture PNG: {err}"))
}

fn preview_from_pixmap(canvas: &Pixmap) -> Result<Arc<RenderImage>> {
    let width = canvas.width();
    let height = canvas.height();
    if width == 0 || height == 0 {
        bail!("could not build a capture preview from an empty image");
    }
    // Match tiny-skia's PNG encoder demultiplication so the preview is derived
    // from the exact pixels stored in the submitted PNG.
    let mut rgba = Vec::with_capacity(canvas.data().len());
    for pixel in canvas.pixels() {
        let color = pixel.demultiply();
        rgba.extend_from_slice(&[color.red(), color.green(), color.blue(), color.alpha()]);
    }
    let rgba = image::RgbaImage::from_raw(width, height, rgba).ok_or_else(|| {
        anyhow!("could not build the {width}×{height} capture preview from rendered pixels")
    })?;
    let decoded = image::DynamicImage::ImageRgba8(rgba);
    let preview_source = if width.max(height) > MAX_PREVIEW_EDGE {
        decoded.thumbnail(MAX_PREVIEW_EDGE, MAX_PREVIEW_EDGE)
    } else {
        decoded
    };
    let mut rgba = preview_source.to_rgba8();
    // GPUI's RenderImage expects BGRA byte order.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Ok(Arc::new(RenderImage::new(vec![frame])))
}

fn rasterize_capture(
    graph: &Graph,
    region: Region,
    zoom: f32,
    cancelled: &Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<Option<Pixmap>> {
    if !zoom.is_finite() || zoom <= 0.0 {
        bail!("capture zoom must be finite and positive (got {zoom})");
    }
    let editor_zoom = f64::from(zoom);
    let Region {
        left,
        top,
        right,
        bottom,
    } = region;
    validate_region(left, top, right, bottom)?;
    if cancelled() {
        return Ok(None);
    }

    let left64 = f64::from(left);
    let top64 = f64::from(top);
    let right64 = f64::from(right);
    let bottom64 = f64::from(bottom);
    let world_w = right64 - left64;
    let world_h = bottom64 - top64;

    let mut scale = BASE_PIXELS_PER_UNIT;
    // Guard subpixel slivers: a tiny selection should still map to at least a
    // single output pixel edge instead of being crushed into an all-empty
    // fractional sliver. The dimension/pixel caps below still win for extreme
    // aspect ratios.
    let min_dim_scale = (1.0 / world_w).max(1.0 / world_h);
    if min_dim_scale.is_finite() && min_dim_scale > scale {
        scale = min_dim_scale.min(MAX_SUBPIXEL_GUARD_SCALE);
    }
    let max_dim = f64::from(MAX_OUTPUT_DIMENSION);
    if world_w * scale > max_dim || world_h * scale > max_dim {
        scale = scale.min(max_dim / world_w).min(max_dim / world_h);
    }
    let pixel_budget_scale = (MAX_OUTPUT_PIXELS as f64 / (world_w * world_h)).sqrt();
    if world_w * world_h * scale * scale > MAX_OUTPUT_PIXELS as f64 {
        scale = scale.min(pixel_budget_scale);
    }
    if !(scale.is_finite() && scale > 0.0) {
        bail!(
            "selected region is too large to render: {world_w} × {world_h} graph units; choose a smaller area"
        );
    }

    // Exact fractional pixel extents plus integer output dimensions. The
    // tiny epsilon keeps a mathematically integral size from gaining a sliver
    // column/row due to floating-point dust.
    let dimensions = |scale: f64| -> (u32, u32, f64, f64) {
        let exact_w = world_w * scale;
        let exact_h = world_h * scale;
        let width_px = ((exact_w - 1e-9).ceil().clamp(1.0, max_dim)) as u32;
        let height_px = ((exact_h - 1e-9).ceil().clamp(1.0, max_dim)) as u32;
        (width_px, height_px, exact_w, exact_h)
    };
    let (mut width_px, mut height_px, _, _) = dimensions(scale);
    // Rounding at the ceiling can overshoot the pixel budget by a few pixels;
    // shrink the scale slightly until the final dimensions fit.
    for _ in 0..64 {
        if u64::from(width_px) * u64::from(height_px) <= MAX_OUTPUT_PIXELS {
            break;
        }
        scale *= 0.995;
        (width_px, height_px, _, _) = dimensions(scale);
    }
    if u64::from(width_px) * u64::from(height_px) > MAX_OUTPUT_PIXELS {
        bail!(
            "selected region is too large to render at a useful resolution; select a smaller area"
        );
    }
    let (_, _, exact_w, exact_h) = dimensions(scale);

    let view = raster::View {
        left: left64,
        top: top64,
        scale,
        zoom: editor_zoom,
        width: exact_w,
        height: exact_h,
    };
    let mut canvas = Pixmap::new(width_px, height_px).ok_or_else(|| {
        anyhow!(
            "could not allocate a {width_px}×{height_px} capture canvas for the selected region"
        )
    })?;
    raster::draw_background(&mut canvas, &view);
    if cancelled() {
        return Ok(None);
    }

    let mask = raster::exact_clip_mask(width_px, height_px, exact_w, exact_h).ok_or_else(|| {
        anyhow!("could not allocate the {width_px}×{height_px} capture clip mask")
    })?;
    let mut layer = Pixmap::new(width_px, height_px)
        .ok_or_else(|| anyhow!("could not allocate a {width_px}×{height_px} capture layer"))?;

    raster::draw_grid(&mut layer, &view);
    raster::composite_masked(&mut canvas, &mut layer, &mask);
    if cancelled() {
        return Ok(None);
    }

    let cancel_check = Arc::clone(cancelled);
    let mut budget = raster::Budget::with_cancel_check(Box::new(move || cancel_check()));
    if let Err(err) = raster::draw_wires(&mut canvas, graph, &view, &mut budget) {
        if cancelled() {
            return Ok(None);
        }
        return Err(err);
    }
    if cancelled() {
        return Ok(None);
    }

    if let Err(err) = raster::draw_cards(&mut layer, graph, &view, &mut budget) {
        if cancelled() {
            return Ok(None);
        }
        return Err(err);
    }
    raster::composite_masked(&mut canvas, &mut layer, &mask);
    if cancelled() {
        return Ok(None);
    }

    if let Err(err) = raster::draw_ink(&mut canvas, graph, &view, &mut budget) {
        if cancelled() {
            return Ok(None);
        }
        return Err(err);
    }
    if cancelled() {
        return Ok(None);
    }
    Ok(Some(canvas))
}

fn validate_region(left: f32, top: f32, right: f32, bottom: f32) -> Result<()> {
    if ![left, top, right, bottom].into_iter().all(f32::is_finite) {
        bail!(
            "selected region has non-finite coordinates (left={left}, top={top}, right={right}, bottom={bottom}); draw the selection inside the graph canvas"
        );
    }
    if right <= left || bottom <= top {
        bail!(
            "selected region is empty (left={left}, top={top}, right={right}, bottom={bottom}); surround at least a small part of the graph before capturing"
        );
    }
    let width = f64::from(right) - f64::from(left);
    let height = f64::from(bottom) - f64::from(top);
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        bail!(
            "selected region is too small or not finite (width={width}, height={height}); draw a larger selection"
        );
    }
    let limit = MAX_REGION_COORD;
    if left.abs() > limit || top.abs() > limit || right.abs() > limit || bottom.abs() > limit {
        bail!(
            "selected region coordinates must be within ±{limit} graph units; got ({left}, {top}) to ({right}, {bottom})"
        );
    }
    if width > f64::from(MAX_REGION_SPAN) || height > f64::from(MAX_REGION_SPAN) {
        bail!(
            "selected region is too large ({width:.0} × {height:.0} graph units; the limit is {MAX_REGION_SPAN} per side); select a smaller area"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
