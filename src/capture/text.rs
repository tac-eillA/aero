//! System-font text rasterization for the capture renderer.
//!
//! Loads an installed sans-serif family (and its bold face) through `fontdb`
//! with graceful fallback to other installed faces for missing glyphs. Glyph
//! outlines come from `ttf-parser` and are filled with `tiny-skia` so labels
//! stay crisp at capture resolution without depending on a desktop window.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use fontdb::{Database, Family, Query, Stretch, Style, Weight};
use tiny_skia::{Color, FillRule, Mask, PathBuilder, Pixmap, Transform};
use ttf_parser::{Face, GlyphId, OutlineBuilder};

#[derive(Clone)]
struct FontFace {
    data: Arc<[u8]>,
    index: u32,
}

struct FallbackCache {
    db: Database,
    glyphs: HashMap<char, Option<(FontFace, GlyphId)>>,
}

pub struct TextEngine {
    regular: FontFace,
    bold: FontFace,
    fallback: Mutex<FallbackCache>,
}

fn copy_face(db: &Database, id: fontdb::ID) -> Option<FontFace> {
    db.with_face_data(id, |data, index| {
        // Verify the face parses before accepting it.
        Face::parse(data, index).ok()?;
        Some(FontFace {
            data: Arc::from(data),
            index,
        })
    })
    .flatten()
}

impl TextEngine {
    fn load() -> Option<TextEngine> {
        let mut db = Database::new();
        db.load_system_fonts();
        let families = [
            Family::Name("Inter"),
            Family::Name("Noto Sans"),
            Family::Name("DejaVu Sans"),
            Family::Name("Liberation Sans"),
            Family::SansSerif,
        ];
        let query_face = |db: &Database, weight: Weight| -> Option<FontFace> {
            let query = Query {
                families: &families,
                weight,
                stretch: Stretch::Normal,
                style: Style::Normal,
            };
            let id = db.query(&query)?;
            copy_face(db, id)
        };
        let mut regular = query_face(&db, Weight::NORMAL);
        let mut bold = query_face(&db, Weight::BOLD);
        if regular.is_none() && bold.is_none() {
            // Some minimal Linux environments have fonts outside the
            // fontconfig search path. Try well-known system directories.
            for dir in [
                "/run/current-system/sw/share/fonts",
                "/usr/share/fonts",
                "/usr/local/share/fonts",
                "/System/Library/Fonts",
                "/Library/Fonts",
            ] {
                if std::path::Path::new(dir).is_dir() {
                    db.load_fonts_dir(dir);
                }
            }
            regular = query_face(&db, Weight::NORMAL);
            bold = query_face(&db, Weight::BOLD);
        }
        let regular = regular.or_else(|| bold.clone())?;
        let bold = bold.unwrap_or_else(|| regular.clone());
        Some(TextEngine {
            regular,
            bold,
            fallback: Mutex::new(FallbackCache {
                db,
                glyphs: HashMap::new(),
            }),
        })
    }

    fn face(&self, bold: bool) -> &FontFace {
        if bold { &self.bold } else { &self.regular }
    }

    /// Resolve a glyph in the primary face, or lazily in any installed fallback.
    fn resolve_fallback(&self, ch: char) -> Option<(FontFace, GlyphId)> {
        let mut cache = self.fallback.lock().ok()?;
        if let Some(hit) = cache.glyphs.get(&ch) {
            return hit.clone();
        }
        let mut found = None;
        for info in cache.db.faces() {
            let candidate = cache.db.with_face_data(info.id, |data, index| {
                let face = Face::parse(data, index).ok()?;
                let gid = face.glyph_index(ch)?;
                Some(FontFace {
                    data: Arc::from(data),
                    index,
                })
                .map(|font| (font, gid))
            });
            if let Some(Some(hit)) = candidate {
                found = Some(hit);
                break;
            }
        }
        cache.glyphs.insert(ch, found.clone());
        found
    }

    fn glyph_advance(&self, ch: char, primary: &Face<'_>, size: f32) -> f32 {
        if let Some(gid) = primary.glyph_index(ch) {
            let scale = size / f32::from(primary.units_per_em().max(1));
            return f32::from(primary.glyph_hor_advance(gid).unwrap_or(0)) * scale;
        }
        if let Some((face, gid)) = self.resolve_fallback(ch)
            && let Ok(fallback) = Face::parse(&face.data, face.index)
        {
            let scale = size / f32::from(fallback.units_per_em().max(1));
            return f32::from(fallback.glyph_hor_advance(gid).unwrap_or(0)) * scale;
        }
        // Unknown glyph: keep a narrow blank rather than overlapping neighbours.
        size * 0.32
    }

    pub fn measure(&self, text: &str, size: f32, bold: bool) -> f32 {
        if !(size.is_finite() && size > 0.0) {
            return 0.0;
        }
        let font_face = self.face(bold);
        let Ok(primary) = Face::parse(&font_face.data, font_face.index) else {
            return 0.0;
        };
        let mut width = 0.0;
        for ch in text.chars() {
            if ch.is_control() {
                continue;
            }
            width += self.glyph_advance(ch, &primary, size);
        }
        width
    }

    pub fn line_metrics(&self, size: f32, bold: bool) -> (f32, f32) {
        let font_face = self.face(bold);
        if let Ok(primary) = Face::parse(&font_face.data, font_face.index) {
            let upm = f32::from(primary.units_per_em().max(1));
            let ascent = f32::from(primary.ascender()) / upm * size;
            let descent = (-f32::from(primary.descender())) / upm * size;
            return (ascent.max(0.0), descent.max(0.0));
        }
        (size * 0.8, size * 0.2)
    }

    /// Truncate `text` with a trailing ellipsis so it fits within `max_width`.
    pub fn fit_text(&self, text: &str, size: f32, bold: bool, max_width: f32) -> String {
        if max_width <= 0.0 {
            return String::new();
        }
        if self.measure(text, size, bold) <= max_width + 0.01 {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let ellipsis = '…';
        let ell_w = self.measure("…", size, bold);
        let mut out = String::new();
        let mut width = 0.0;
        for &ch in &chars {
            let adv = self.measure(&ch.to_string(), size, bold);
            if width + adv + ell_w > max_width + 0.01 {
                break;
            }
            out.push(ch);
            width += adv;
        }
        out.push(ellipsis);
        out
    }

    /// Draw `text` with its left edge at `x` and baseline at `baseline`.
    /// Returns the drawn width (excluding any fitted truncation beyond `max_width`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        canvas: &mut Pixmap,
        text: &str,
        x: f32,
        baseline: f32,
        size: f32,
        bold: bool,
        color: Color,
        max_width: Option<f32>,
        mask: Option<&Mask>,
    ) -> f32 {
        if !(size.is_finite() && size > 0.0) || !x.is_finite() || !baseline.is_finite() {
            return 0.0;
        }
        let owned;
        let text: &str = match max_width {
            Some(limit) => {
                owned = self.fit_text(text, size, bold, limit);
                &owned
            }
            None => text,
        };
        let font_face = self.face(bold);
        let Ok(primary) = Face::parse(&font_face.data, font_face.index) else {
            return 0.0;
        };
        let mut pen = x;
        let start = x;
        let paint = tiny_skia::Paint {
            shader: tiny_skia::Shader::SolidColor(color),
            anti_alias: true,
            ..Default::default()
        };
        for ch in text.chars() {
            if ch.is_control() {
                continue;
            }
            if let Some(gid) = primary.glyph_index(ch) {
                self.draw_glyph(
                    canvas, &primary, font_face, gid, pen, baseline, size, &paint, mask,
                );
                pen += self.glyph_advance(ch, &primary, size);
            } else if let Some((face, gid)) = self.resolve_fallback(ch) {
                if let Ok(fallback) = Face::parse(&face.data, face.index) {
                    self.draw_glyph(
                        canvas, &fallback, &face, gid, pen, baseline, size, &paint, mask,
                    );
                    let scale = size / f32::from(fallback.units_per_em().max(1));
                    pen += f32::from(fallback.glyph_hor_advance(gid).unwrap_or(0)) * scale;
                } else {
                    pen += size * 0.32;
                }
            } else {
                pen += size * 0.32;
            }
        }
        pen - start
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_glyph(
        &self,
        canvas: &mut Pixmap,
        face: &Face<'_>,
        _font_face: &FontFace,
        gid: GlyphId,
        x: f32,
        baseline: f32,
        size: f32,
        paint: &tiny_skia::Paint<'_>,
        mask: Option<&Mask>,
    ) {
        let upm = f32::from(face.units_per_em().max(1));
        let scale = size / upm;
        let mut builder = PathBuilder::new();
        let mut sink = OutlineSink {
            builder: &mut builder,
            ox: x,
            oy: baseline,
            scale,
            active: false,
        };
        if face.outline_glyph(gid, &mut sink).is_none() {
            return;
        }
        if !sink.active {
            return;
        }
        if let Some(path) = builder.finish() {
            canvas.fill_path(&path, paint, FillRule::Winding, Transform::identity(), mask);
        }
    }
}

struct OutlineSink<'a> {
    builder: &'a mut PathBuilder,
    ox: f32,
    oy: f32,
    scale: f32,
    active: bool,
}

impl OutlineSink<'_> {
    fn tx(&self, x: f32) -> f32 {
        self.ox + x * self.scale
    }
    fn ty(&self, y: f32) -> f32 {
        self.oy - y * self.scale
    }
}

impl OutlineBuilder for OutlineSink<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.active = true;
        self.builder.move_to(self.tx(x), self.ty(y));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.active = true;
        self.builder.line_to(self.tx(x), self.ty(y));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.active = true;
        self.builder
            .quad_to(self.tx(x1), self.ty(y1), self.tx(x), self.ty(y));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.active = true;
        self.builder.cubic_to(
            self.tx(x1),
            self.ty(y1),
            self.tx(x2),
            self.ty(y2),
            self.tx(x),
            self.ty(y),
        );
    }
    fn close(&mut self) {
        self.builder.close();
    }
}

static ENGINE: OnceLock<Option<TextEngine>> = OnceLock::new();

pub fn engine() -> Option<&'static TextEngine> {
    ENGINE.get_or_init(TextEngine::load).as_ref()
}

/// Fallback width estimate when no system font could be loaded.
fn approximate_width(text: &str, size: f32) -> f32 {
    text.chars().filter(|c| !c.is_control()).count() as f32 * size * 0.56
}

pub fn measure(text: &str, size: f32, bold: bool) -> f32 {
    match engine() {
        Some(engine) => engine.measure(text, size, bold),
        None => approximate_width(text, size) * if bold { 1.06 } else { 1.0 },
    }
}

pub fn line_metrics(size: f32, bold: bool) -> (f32, f32) {
    match engine() {
        Some(engine) => engine.line_metrics(size, bold),
        None => (size * 0.8, size * 0.2),
    }
}

pub fn fit_text(text: &str, size: f32, bold: bool, max_width: f32) -> String {
    match engine() {
        Some(engine) => engine.fit_text(text, size, bold, max_width),
        None => {
            if approximate_width(text, size) <= max_width {
                return text.to_string();
            }
            let budget = ((max_width / (size * 0.56)).floor() as usize).max(1);
            let mut out: String = text.chars().take(budget.saturating_sub(1)).collect();
            out.push('…');
            out
        }
    }
}

/// Draw left-aligned text at baseline; returns the drawn width.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    canvas: &mut Pixmap,
    text: &str,
    x: f32,
    baseline: f32,
    size: f32,
    bold: bool,
    color: Color,
    max_width: Option<f32>,
    mask: Option<&Mask>,
) -> f32 {
    match engine() {
        Some(engine) => engine.draw(
            canvas, text, x, baseline, size, bold, color, max_width, mask,
        ),
        None => 0.0,
    }
}

/// Draw text centred horizontally around `center_x` at the given baseline.
#[allow(clippy::too_many_arguments)]
pub fn draw_centered(
    canvas: &mut Pixmap,
    text: &str,
    center_x: f32,
    baseline: f32,
    size: f32,
    bold: bool,
    color: Color,
    mask: Option<&Mask>,
) {
    let width = measure(text, size, bold);
    draw(
        canvas,
        text,
        center_x - width * 0.5,
        baseline,
        size,
        bold,
        color,
        None,
        mask,
    );
}

/// Draw right-aligned text ending at `right_x`.
#[allow(clippy::too_many_arguments)]
pub fn draw_right(
    canvas: &mut Pixmap,
    text: &str,
    right_x: f32,
    baseline: f32,
    size: f32,
    bold: bool,
    color: Color,
    max_width: f32,
    mask: Option<&Mask>,
) {
    let fitted = fit_text(text, size, bold, max_width);
    let width = measure(&fitted, size, bold);
    draw(
        canvas,
        &fitted,
        right_x - width,
        baseline,
        size,
        bold,
        color,
        None,
        mask,
    );
}
