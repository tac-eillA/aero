//! Hand-laid hardware and optics for aero's clear polycarbonate casing.
//!
//! Everything here is painted with GPUI's native canvas primitives
//! (`PathBuilder` strokes and `paint_quad` fills) — no bitmaps, no assets.
//! Two layers wrap the shell:
//!
//! * [`electronics_layer`] sits directly on the casing tint and paints the
//!   restrained glimpses of inset hardware: a short routed trace bus with
//!   solder pads, one small controller, a discrete chip with its own vias, a
//!   ribbed connector edge, a perforated speaker vent and four corner screws.
//!   The header composition adapts to the space left between the tab plates
//!   and the right-hand chips so it never runs under text at normal widths.
//! * [`optics_layer`] sits above the casing seam and paints the clear-plastic
//!   light: crisp top / left refractive rims, a corner glint, the shaded lower
//!   lip and the luminous bottom light-pipe line.

use gpui::*;

use super::alpha;

// Hardware palette: cool, slightly green solder / teal copper seen through fog.
const TRACE_SHADOW: u32 = 0x063558;
const TRACE_BODY: u32 = 0x9FE4FB;
const TRACE_CORE: u32 = 0xE8FAFF;
const CHIP_DARK: u32 = 0x0A3C60;
const PAD_METAL: u32 = 0xE2F5EC;
const PAD_HOLE: u32 = 0x083A5F;
const RIM_ICE: u32 = 0xF4FDFF;
const RIM_SOFT: u32 = 0xBDEFFF;
const LIP_DEEP: u32 = 0x073A64;

// ---------------------------------------------------------------------------
// Canvas primitives
// ---------------------------------------------------------------------------

fn abs(o: Point<Pixels>, x: f32, y: f32) -> Point<Pixels> {
    point(o.x + px(x), o.y + px(y))
}

#[allow(clippy::too_many_arguments)]
fn fill_rounded(
    window: &mut Window,
    o: Point<Pixels>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Hsla,
) {
    let bounds = Bounds {
        origin: abs(o, x, y),
        size: size(px(w), px(h)),
    };
    window.paint_quad(fill(bounds, color).corner_radii(Corners::all(px(r))));
}

fn fill_circle(window: &mut Window, o: Point<Pixels>, cx: f32, cy: f32, r: f32, color: Hsla) {
    fill_rounded(window, o, cx - r, cy - r, r * 2.0, r * 2.0, r, color);
}

fn stroke_with(window: &mut Window, width: f32, color: Hsla, build: impl FnOnce(&mut PathBuilder)) {
    let mut builder = PathBuilder::stroke(px(width));
    build(&mut builder);
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn polyline(window: &mut Window, o: Point<Pixels>, width: f32, color: Hsla, pts: &[(f32, f32)]) {
    let Some(first) = pts.first() else { return };
    stroke_with(window, width, color, |b| {
        b.move_to(abs(o, first.0, first.1));
        for &(x, y) in &pts[1..] {
            b.line_to(abs(o, x, y));
        }
    });
}

// ---------------------------------------------------------------------------
// Inset electronics
// ---------------------------------------------------------------------------

/// A routed copper trace with a soft drop edge, a bright translucent body and
/// a fine specular core, so it reads as embedded under clear plastic.
fn pcb_trace(window: &mut Window, o: Point<Pixels>, pts: &[(f32, f32)], strength: f32) {
    let shifted: Vec<(f32, f32)> = pts.iter().map(|&(x, y)| (x + 0.7, y + 0.9)).collect();
    polyline(
        window,
        o,
        2.2,
        alpha(TRACE_SHADOW, 0.28 * strength),
        &shifted,
    );
    polyline(window, o, 1.7, alpha(TRACE_BODY, 0.44 * strength), pts);
    polyline(window, o, 0.6, alpha(TRACE_CORE, 0.40 * strength), pts);
}

/// Circular solder pad / via: soft seat shadow, metalized ring, glint, bore.
fn pad(window: &mut Window, o: Point<Pixels>, x: f32, y: f32, r: f32, strength: f32) {
    fill_circle(
        window,
        o,
        x + 0.5,
        y + 0.7,
        r + 0.4,
        alpha(TRACE_SHADOW, 0.22 * strength),
    );
    fill_circle(window, o, x, y, r, alpha(PAD_METAL, 0.58 * strength));
    fill_circle(
        window,
        o,
        x - r * 0.24,
        y - r * 0.28,
        r * 0.46,
        alpha(0xFFFFFF, 0.26 * strength),
    );
    fill_circle(window, o, x, y, r * 0.43, alpha(PAD_HOLE, 0.76 * strength));
}

/// Small surface-mount passive: dark body, metalized end caps, top glint.
fn smd_part(window: &mut Window, o: Point<Pixels>, x: f32, y: f32, w: f32, h: f32) {
    fill_rounded(
        window,
        o,
        x + 0.5,
        y + 0.7,
        w,
        h,
        1.2,
        alpha(TRACE_SHADOW, 0.22),
    );
    fill_rounded(window, o, x, y, w, h, 1.3, alpha(CHIP_DARK, 0.62));
    fill_rounded(window, o, x, y, 2.1, h, 1.0, alpha(PAD_METAL, 0.62));
    fill_rounded(
        window,
        o,
        x + w - 2.1,
        y,
        2.1,
        h,
        1.0,
        alpha(PAD_METAL, 0.62),
    );
    fill_rounded(
        window,
        o,
        x + 2.4,
        y + 0.8,
        w - 4.8,
        0.8,
        0.4,
        alpha(0xFFFFFF, 0.20),
    );
}

/// Tiny molded cap screw seated near a shell corner.
fn cap_screw(window: &mut Window, o: Point<Pixels>, x: f32, y: f32, light: f32) {
    fill_circle(window, o, x + 0.5, y + 0.7, 3.3, alpha(0x052B4A, 0.20));
    fill_circle(window, o, x, y, 3.1, alpha(0xD2F4FF, 0.22 * light));
    fill_circle(window, o, x, y, 2.45, alpha(0x073A61, 0.44));
    fill_circle(window, o, x, y, 1.85, alpha(0xB9E8FA, 0.36 * light));
    fill_circle(
        window,
        o,
        x - 0.35,
        y - 0.4,
        1.1,
        alpha(0xF0FCFF, 0.38 * light),
    );
    // One crisp slot across the head.
    polyline(
        window,
        o,
        0.9,
        alpha(0x062F50, 0.58),
        &[(x - 1.35, y + 0.62), (x + 1.35, y - 0.62)],
    );
    // Tiny witness tick on the boss edge.
    fill_circle(
        window,
        o,
        x + 2.7,
        y - 2.3,
        0.55,
        alpha(0xF2FDFF, 0.50 * light),
    );
}

/// A compact 8-pin controller with die window, pin-1 mark and metal pins.
fn controller(window: &mut Window, o: Point<Pixels>, x: f32, y: f32, w: f32, h: f32) {
    let pin_ys = [14.0f32, 20.0, 26.0, 32.0];
    // Pins first; the molded body overlaps their inner ends.
    for py in pin_ys {
        let left_x = if x < 60.0 { x - 3.4 } else { x - 3.2 };
        fill_rounded(
            window,
            o,
            left_x,
            py - 1.1 + 0.55,
            3.6,
            2.0,
            0.8,
            alpha(TRACE_SHADOW, 0.24),
        );
        fill_rounded(
            window,
            o,
            left_x,
            py - 1.1,
            3.5,
            2.2,
            0.8,
            alpha(PAD_METAL, 0.62),
        );
        fill_rounded(
            window,
            o,
            x + w - 0.3,
            py - 1.1,
            3.4,
            2.2,
            0.8,
            alpha(PAD_METAL, 0.62),
        );
    }
    // Seat halo and drop edge.
    fill_rounded(
        window,
        o,
        x - 1.6,
        y - 1.2,
        w + 3.2,
        h + 3.2,
        4.6,
        alpha(0x07395E, 0.13),
    );
    fill_rounded(
        window,
        o,
        x + 1.0,
        y + 1.4,
        w,
        h,
        3.2,
        alpha(0x052E4E, 0.28),
    );
    // Package body.
    fill_rounded(window, o, x, y, w, h, 3.0, alpha(CHIP_DARK, 0.66));
    fill_rounded(
        window,
        o,
        x + 2.4,
        y + 0.9,
        w - 4.8,
        1.0,
        0.5,
        alpha(0xD5F5FF, 0.32),
    );
    fill_rounded(
        window,
        o,
        x + 0.9,
        y + 3.0,
        1.0,
        h - 6.0,
        0.5,
        alpha(0xD5F5FF, 0.16),
    );
    // Die window and pin-1 witness dot.
    fill_rounded(
        window,
        o,
        x + 7.5,
        y + 8.5,
        13.0,
        10.0,
        1.6,
        alpha(0x0F517B, 0.42),
    );
    fill_rounded(
        window,
        o,
        x + 7.5,
        y + 8.5,
        13.0,
        0.9,
        0.45,
        alpha(0x5CB8E0, 0.34),
    );
    fill_circle(window, o, x + 5.4, y + 5.4, 1.15, alpha(0xCFF4FF, 0.46));
}

/// Small 6-pin companion chip (three pins per side).
fn companion_chip(window: &mut Window, o: Point<Pixels>, x: f32, y: f32, w: f32, h: f32) {
    let pin_ys = [14.5f32, 18.0, 21.5];
    for py in pin_ys {
        fill_rounded(
            window,
            o,
            x - 3.0,
            py - 0.95 + 0.5,
            3.2,
            1.8,
            0.7,
            alpha(TRACE_SHADOW, 0.22),
        );
        fill_rounded(
            window,
            o,
            x - 3.0,
            py - 0.95,
            3.1,
            1.9,
            0.7,
            alpha(PAD_METAL, 0.60),
        );
        fill_rounded(
            window,
            o,
            x + w - 0.1,
            py - 0.95,
            3.1,
            1.9,
            0.7,
            alpha(PAD_METAL, 0.60),
        );
    }
    fill_rounded(
        window,
        o,
        x - 1.4,
        y - 1.0,
        w + 2.8,
        h + 2.8,
        3.8,
        alpha(0x07395E, 0.12),
    );
    fill_rounded(
        window,
        o,
        x + 0.8,
        y + 1.1,
        w,
        h,
        2.6,
        alpha(0x052E4E, 0.25),
    );
    fill_rounded(window, o, x, y, w, h, 2.4, alpha(CHIP_DARK, 0.64));
    fill_rounded(
        window,
        o,
        x + 2.0,
        y + 0.8,
        w - 4.0,
        0.9,
        0.45,
        alpha(0xD5F5FF, 0.30),
    );
    fill_circle(window, o, x + 4.6, y + 4.2, 0.9, alpha(0xCFF4FF, 0.42));
    fill_rounded(
        window,
        o,
        x + 8.0,
        y + 4.4,
        w - 12.0,
        h - 8.8,
        1.0,
        alpha(0x0F517B, 0.34),
    );
}

/// Ribbed connector / heat-spreader edge: a recessed bar with fine fins.
fn ribbed_bar(window: &mut Window, o: Point<Pixels>, x: f32, y: f32, w: f32, h: f32) {
    fill_rounded(
        window,
        o,
        x + 0.5,
        y + 0.8,
        w,
        h,
        1.8,
        alpha(TRACE_SHADOW, 0.20),
    );
    fill_rounded(window, o, x, y, w, h, 1.8, alpha(0x08395F, 0.30));
    let mut fx = x + 3.6;
    let end = x + w - 2.4;
    while fx + 1.0 <= end {
        fill_rounded(
            window,
            o,
            fx,
            y + 1.5,
            1.1,
            h - 3.0,
            0.55,
            alpha(0xCFF2FF, 0.34),
        );
        fill_rounded(
            window,
            o,
            fx + 1.3,
            y + 1.5,
            0.9,
            h - 3.0,
            0.45,
            alpha(0x052F50, 0.20),
        );
        fx += 4.2;
    }
}

/// Perforated speaker pill: recessed capsule with two neat rows of bores.
fn speaker_vent(window: &mut Window, o: Point<Pixels>, x: f32, y: f32, w: f32, h: f32) {
    fill_rounded(
        window,
        o,
        x + 0.5,
        y + 0.8,
        w,
        h,
        h * 0.5,
        alpha(TRACE_SHADOW, 0.20),
    );
    fill_rounded(window, o, x, y, w, h, h * 0.5, alpha(0x083B61, 0.32));
    fill_rounded(
        window,
        o,
        x + 5.0,
        y + 1.1,
        w - 10.0,
        1.0,
        0.5,
        alpha(0xD2F4FF, 0.26),
    );
    fill_rounded(
        window,
        o,
        x + 3.0,
        y + h - 1.8,
        w - 6.0,
        0.9,
        0.45,
        alpha(0x042B4B, 0.24),
    );
    let cols = 10;
    let pitch = (w - 15.0) / (cols as f32 - 1.0);
    let row_a = y + h * 0.34;
    let row_b = y + h * 0.66;
    for row in [row_a, row_b] {
        for i in 0..cols {
            let cx = x + 7.5 + pitch * i as f32;
            fill_circle(
                window,
                o,
                cx + 0.45,
                row + 0.55,
                1.45,
                alpha(0xCFF2FF, 0.22),
            );
            fill_circle(window, o, cx, row, 1.25, alpha(0x042B4B, 0.64));
        }
    }
}

/// Left half of the header board: four pads, a 45° parallel bus, controller.
fn paint_left_board(o: Point<Pixels>, aw: f32, window: &mut Window) {
    let pad_x = 8.0f32;
    let pad_ys = [9.0f32, 15.0, 21.0, 27.0];
    let ic_x = 92.0f32;
    let ic_y = 10.0f32;
    let (ic_w, ic_h) = (28.0f32, 26.0f32);
    let jog_x = 60.0f32;
    let jog = 5.0f32;

    for y in pad_ys {
        let pin_y = y + jog;
        pcb_trace(
            window,
            o,
            &[
                (pad_x + 2.4, y),
                (jog_x, y),
                (jog_x + jog, pin_y),
                (ic_x, pin_y),
            ],
            1.0,
        );
        pad(window, o, pad_x, y, 2.7, 1.0);
    }

    let wide = aw >= 214.0;
    if wide {
        // Three right-hand pins fan out to a via, an SMD passive and a via.
        pcb_trace(
            window,
            o,
            &[(123.1, 14.0), (154.0, 14.0), (162.0, 22.0), (172.0, 22.0)],
            0.95,
        );
        pcb_trace(window, o, &[(123.1, 20.0), (140.0, 20.0)], 0.90);
        pad(window, o, 142.0, 20.0, 1.9, 0.95);
        pcb_trace(
            window,
            o,
            &[(123.1, 26.0), (132.0, 26.0), (138.0, 32.0), (154.0, 32.0)],
            0.92,
        );
        pad(window, o, 156.0, 32.0, 1.9, 0.92);
        smd_part(window, o, 172.0, 19.4, 11.0, 5.2);
        pcb_trace(window, o, &[(183.0, 22.0), (194.0, 22.0)], 0.90);
        pad(window, o, 196.0, 22.0, 2.1, 0.95);
    }

    controller(window, o, ic_x, ic_y, ic_w, ic_h);
}

/// Right half of the header board, anchored to the right edge of the art box.
fn paint_right_board(o: Point<Pixels>, aw: f32, window: &mut Window) {
    let sx = aw - 152.0;
    let sy = 11.0f32;
    let (sw, sh) = (26.0f32, 14.0f32);

    // Companion chip with two feed pads on the left and one via on the right.
    let left_ys = [(sx - 17.0, 14.5f32), (sx - 17.0, 21.5f32)];
    for (px_, py) in left_ys {
        pcb_trace(window, o, &[(px_ + 2.0, py), (sx, py)], 0.90);
        pad(window, o, px_, py, 2.15, 0.95);
    }
    pcb_trace(window, o, &[(sx + sw, 18.0), (sx + sw + 11.0, 18.0)], 0.90);
    pad(window, o, sx + sw + 13.0, 18.0, 2.1, 0.95);
    companion_chip(window, o, sx, sy, sw, sh);

    // Ribbed connector edge above the speaker vent, both right-aligned.
    let vent_w = 56.0f32;
    let vent_h = 16.0f32;
    let vx = aw - 4.0 - vent_w;
    let vy = 19.0;
    speaker_vent(window, o, vx, vy, vent_w, vent_h);
    ribbed_bar(window, o, aw - 50.0, 6.0, 46.0, 8.5);
}

fn paint_electronics(bounds: Bounds<Pixels>, window: &mut Window) {
    let o = bounds.origin;
    let w = f32::from(bounds.size.width);

    // Header art lives in the wide gap between the tab plates and the chips.
    let gap_left = 340.0f32;
    let gap_right = w - 552.0;
    let avail = gap_right - gap_left - 16.0;
    if avail >= 132.0 {
        let aw = avail.min(420.0);
        let ax = gap_left + 8.0 + (avail - aw) * 0.5;
        let art = abs(o, ax, 7.0);
        // Faint recessed logic bay under the components. With the full board
        // it spans the whole art box; a compact bay wraps just the controller.
        let full = aw >= 360.0;
        let (bay_x, bay_w) = if full {
            (-10.0, aw + 20.0)
        } else {
            (-8.0, 148.0)
        };
        fill_rounded(
            window,
            art,
            bay_x,
            -1.0,
            bay_w,
            42.0,
            15.0,
            alpha(0x0B3F68, 0.05),
        );
        let (bay_x, bay_w) = if full {
            (-4.0, aw + 8.0)
        } else {
            (-2.0, 136.0)
        };
        fill_rounded(
            window,
            art,
            bay_x,
            2.0,
            bay_w,
            36.0,
            11.0,
            alpha(0x0B3F68, 0.055),
        );
        paint_left_board(art, aw, window);
        if full {
            paint_right_board(art, aw, window);
        }
    }
}

// ---------------------------------------------------------------------------
// Optics
// ---------------------------------------------------------------------------

fn paint_optics(bounds: Bounds<Pixels>, window: &mut Window) {
    let o = bounds.origin;
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    let r = 8.5f32; // corner radius of the highlight rail inside the 10px shell

    // -- Lower lip: a soft shaded groove just above the light-pipe edge.
    polyline(
        window,
        o,
        3.4,
        alpha(LIP_DEEP, 0.10),
        &[(15.0, h - 4.6), (w - 15.0, h - 4.6)],
    );
    polyline(
        window,
        o,
        1.3,
        alpha(LIP_DEEP, 0.28),
        &[(13.0, h - 3.7), (w - 13.0, h - 3.7)],
    );

    // -- Bottom edge: luminous light-pipe rail with rounded corner arcs.
    let bottom_rail = |b: &mut PathBuilder| {
        b.move_to(abs(o, w - 1.5, h - 10.0));
        b.arc_to(
            point(px(r), px(r)),
            px(0.),
            false,
            true,
            abs(o, w - 10.0, h - 1.5),
        );
        b.line_to(abs(o, 10.0, h - 1.5));
        b.arc_to(
            point(px(r), px(r)),
            px(0.),
            false,
            true,
            abs(o, 1.5, h - 10.0),
        );
    };
    stroke_with(window, 4.6, alpha(0x9CE9FF, 0.15), bottom_rail);
    stroke_with(window, 1.25, alpha(0xCFF4FF, 0.58), bottom_rail);
    // Hotter segment where the light pipe is brightest.
    polyline(
        window,
        o,
        1.15,
        alpha(RIM_ICE, 0.52),
        &[(w * 0.66, h - 1.5), (w * 0.26, h - 1.5)],
    );

    // -- Left edge: long cool highlight, brightest near the top-left corner.
    polyline(
        window,
        o,
        3.2,
        alpha(RIM_SOFT, 0.13),
        &[(1.5, 12.0), (1.5, h * 0.28)],
    );
    polyline(
        window,
        o,
        1.25,
        alpha(RIM_ICE, 0.60),
        &[(1.5, 10.0), (1.5, h * 0.25)],
    );
    polyline(
        window,
        o,
        1.15,
        alpha(0xD6F6FF, 0.36),
        &[(1.5, h * 0.25), (1.5, h * 0.56)],
    );

    // -- Right edge: a quieter reflection so the light stays directional.
    polyline(
        window,
        o,
        1.1,
        alpha(0xD2F3FF, 0.32),
        &[(w - 1.5, 10.0), (w - 1.5, h * 0.30)],
    );

    // -- Top edge: soft bloom under a crisp refractive rail.
    let top_rail = |b: &mut PathBuilder| {
        b.move_to(abs(o, 1.5, 10.0));
        b.arc_to(point(px(r), px(r)), px(0.), false, true, abs(o, 10.0, 1.5));
        b.line_to(abs(o, w - 10.0, 1.5));
        b.arc_to(
            point(px(r), px(r)),
            px(0.),
            false,
            true,
            abs(o, w - 1.5, 10.0),
        );
    };
    stroke_with(window, 3.8, alpha(RIM_SOFT, 0.16), top_rail);
    stroke_with(window, 1.25, alpha(0xDDF7FF, 0.60), top_rail);
    // Left-leaning bright overlay: the side the light comes from.
    stroke_with(window, 1.15, alpha(RIM_ICE, 0.64), |b| {
        b.move_to(abs(o, 1.5, 10.0));
        b.arc_to(point(px(r), px(r)), px(0.), false, true, abs(o, 10.0, 1.5));
        b.line_to(abs(o, w * 0.42, 1.5));
    });

    // -- Corner glint on the top-left bend: a crisp hot arc over a soft bloom.
    let glint = |b: &mut PathBuilder| {
        let gr = 7.4f32;
        b.move_to(abs(o, 10.0 - gr * 0.94, 10.0 - gr * 0.34));
        b.arc_to(
            point(px(gr), px(gr)),
            px(0.),
            false,
            true,
            abs(o, 10.0 - gr * 0.34, 10.0 - gr * 0.94),
        );
    };
    stroke_with(window, 4.2, alpha(0xE4FAFF, 0.18), glint);
    stroke_with(window, 1.3, alpha(0xFFFFFF, 0.66), glint);

    // -- Four tiny cap screws seated on the rounded corners of the casing.
    let inset = 8.6f32;
    cap_screw(window, o, inset, inset, 0.92);
    cap_screw(window, o, w - inset, inset, 0.72);
    cap_screw(window, o, inset, h - inset, 0.82);
    cap_screw(window, o, w - inset, h - inset, 1.0);
}

// ---------------------------------------------------------------------------
// Layer wrappers
// ---------------------------------------------------------------------------

/// Hardware glimpses under the casing tint. Absolute; takes no layout space.
pub(super) fn electronics_layer() -> Div {
    div().absolute().inset_0().child(canvas(
        |_, _, _| {},
        |bounds, _, window, _| paint_electronics(bounds, window),
    ))
}

/// Refractive rims, lip shading and light-pipe line. Absolute; no layout.
pub(super) fn optics_layer() -> Div {
    div().absolute().inset_0().child(canvas(
        |_, _, _| {},
        |bounds, _, window, _| paint_optics(bounds, window),
    ))
}
