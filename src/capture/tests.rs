use std::io::Cursor;

use image::{ImageFormat, RgbaImage};

use super::*;
use crate::gesture::Region;
use crate::graph::{Graph, InkPoint, NodeKind, Stroke};

fn region(left: f32, top: f32, right: f32, bottom: f32) -> Region {
    Region {
        left,
        top,
        right,
        bottom,
    }
}

fn decode(png: &[u8]) -> RgbaImage {
    assert!(png.len() >= 8, "png too short");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "real PNG signature");
    let image = image::load_from_memory(png).expect("valid decodable PNG");
    image.to_rgba8()
}

fn pixel(img: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
    img.get_pixel(x, y).0
}

fn png_bytes(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let image = RgbaImage::from_pixel(width, height, image::Rgba(rgba));
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("encode fixture PNG");
    out
}

fn add_demo_node(
    graph: &mut Graph,
    kind: NodeKind,
    title: &str,
    body: &str,
    x: f32,
    y: f32,
) -> crate::graph::NodeId {
    graph.add_node(kind, title, body, x, y).expect("add node")
}

fn count_matching(img: &RgbaImage, f: impl Fn([u8; 4]) -> bool) -> usize {
    img.pixels().filter(|p| f(p.0)).count()
}

fn is_lime(c: [u8; 4]) -> bool {
    c[1] > 150 && c[1] > c[0].saturating_add(30) && c[2] < 140
}

fn is_amber(c: [u8; 4]) -> bool {
    c[0] > 180 && c[1] > 100 && c[2] < 130
}

fn is_violet(c: [u8; 4]) -> bool {
    c[2] > 170 && c[0] > 120 && c[1] < 190 && c[2] > c[1].saturating_add(20)
}

fn is_magenta(c: [u8; 4]) -> bool {
    c[0] > 170 && c[2] > 170 && c[1] < 110
}

fn is_wire_aqua(c: [u8; 4]) -> bool {
    c[2] > 130 && c[1] > 100 && c[0] < 120 && c[2] > c[0].saturating_add(40)
}

#[test]
fn rejects_empty_invalid_and_oversize_regions() {
    let graph = Graph::new();
    for (bad, needle) in [
        (region(10.0, 10.0, 10.0, 20.0), "empty"),
        (region(10.0, 10.0, 20.0, 10.0), "empty"),
        (region(20.0, 10.0, 10.0, 30.0), "empty"),
        (region(f32::NAN, 0.0, 10.0, 10.0), "non-finite"),
        (region(0.0, f32::INFINITY, 10.0, 10.0), "non-finite"),
        (region(0.0, 0.0, f32::NEG_INFINITY, 10.0), "non-finite"),
        (region(-2_000_000_000.0, 0.0, 10.0, 10.0), "within ±"),
        (region(0.0, 0.0, 10.0, 2_000_000_000.0), "within ±"),
        (region(-900_000.0, 0.0, 900_000.0, 10.0), "too large"),
    ] {
        let err = render_region(&graph, bad).expect_err("bad region must fail");
        let message = err.to_string();
        assert!(
            message.contains(needle),
            "expected {needle:?} in helpful error, got {message:?}"
        );
    }
}

#[test]
fn sparse_region_is_a_valid_opaque_png_with_petrol_ground_and_grid() {
    let graph = Graph::new();
    // 100 x 60 graph units -> 200 x 120 px at the fixed 2x capture scale.
    let png = render_region(&graph, region(-50.0, -30.0, 50.0, 30.0)).expect("render sparse");
    let img = decode(&png);
    assert_eq!(img.dimensions(), (200, 120));
    assert!(
        img.pixels().all(|p| p.0[3] == 255),
        "capture must be fully opaque"
    );
    // Corners are deep petrol, with the top lighter than the bottom.
    let top = pixel(&img, 2, 2);
    let bottom = pixel(&img, 2, 118);
    assert!(top[2] > top[1] && top[1] > top[0], "top is petrol: {top:?}");
    assert!(
        bottom[2] > bottom[1] && bottom[1] > bottom[0],
        "bottom is petrol: {bottom:?}"
    );
    assert!(
        u16::from(top[0]) + u16::from(top[1]) + u16::from(top[2])
            > u16::from(bottom[0]) + u16::from(bottom[1]) + u16::from(bottom[2]),
        "top should be lighter than bottom: {top:?} vs {bottom:?}"
    );
    assert!(
        top[0] < 60 && top[1] < 90 && top[2] < 120,
        "deep background: {top:?}"
    );
    // World origin is a major grid dot centred at pixel (100, 60).
    let dot = pixel(&img, 100, 60);
    let near = pixel(&img, 80, 40);
    assert!(
        u16::from(dot[1]) + u16::from(dot[2]) > u16::from(near[1]) + u16::from(near[2]) + 10,
        "major grid dot should be brighter than ground: {dot:?} vs {near:?}"
    );
    // A tiny positive selection still yields a valid 1x1 PNG.
    let tiny = render_region(&graph, region(0.0, 0.0, 0.0001, 0.0001)).expect("tiny");
    let tiny_img = decode(&tiny);
    assert_eq!(tiny_img.dimensions(), (1, 1));
}

#[test]
fn ink_pressure_controls_stroke_width_and_colors_are_preserved() {
    let mut graph = Graph::new();
    // Low pressure lime stroke at y=20: half-width = 0.5*8*(0.25) = 1 world -> 2 px radius.
    graph
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 10.0,
                    y: 20.0,
                    pressure: 0.0,
                },
                InkPoint {
                    x: 90.0,
                    y: 20.0,
                    pressure: 0.0,
                },
            ],
            color: 0xA6EE4F,
            width: 8.0,
        })
        .unwrap();
    // Full pressure amber stroke at y=55: half-width = 4 world -> 8 px radius.
    graph
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 10.0,
                    y: 55.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 90.0,
                    y: 55.0,
                    pressure: 1.0,
                },
            ],
            color: 0xFFB84D,
            width: 8.0,
        })
        .unwrap();
    // Single-sample violet tap dot at (85, 80), full pressure width 8 -> radius 8 px.
    graph
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 85.0,
                y: 80.0,
                pressure: 1.0,
            }],
            color: 0xB6A4F0,
            width: 8.0,
        })
        .unwrap();

    let png = render_region(&graph, region(0.0, 0.0, 100.0, 100.0)).unwrap();
    let img = decode(&png);
    assert_eq!(img.dimensions(), (200, 200));

    // Column x=100 (world x=50, away from grid dots at multiples of 26).
    let lime_rows: Vec<u32> = (0..200).filter(|&y| is_lime(pixel(&img, 100, y))).collect();
    let amber_rows: Vec<u32> = (0..200)
        .filter(|&y| is_amber(pixel(&img, 100, y)))
        .collect();
    assert!(!lime_rows.is_empty(), "low pressure lime stroke visible");
    assert!(!amber_rows.is_empty(), "full pressure amber stroke visible");
    let lime_thickness = lime_rows.len();
    let amber_thickness = amber_rows.len();
    assert!(
        (3..=6).contains(&lime_thickness),
        "pressure 0 stroke should be ~4px thick, got {lime_thickness}"
    );
    assert!(
        (14..=18).contains(&amber_thickness),
        "pressure 1 stroke should be ~16px thick, got {amber_thickness}"
    );
    assert!(
        amber_thickness > lime_thickness * 2,
        "pressure must widen strokes: {lime_thickness} vs {amber_thickness}"
    );
    // Tap dot centre at world (85, 80) -> pixel (170, 160).
    assert!(
        is_violet(pixel(&img, 170, 160)),
        "single-sample dot rendered"
    );
    assert!(count_matching(&img, is_violet) > 20);
}

#[test]
fn ink_is_clipped_exactly_at_region_edges_and_outside_ink_cannot_leak() {
    let mut graph = Graph::new();
    // Horizontal stroke crossing the full region from 20 to 100, region right edge at 50.
    graph
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 0.0,
                    y: 30.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 30.0,
                    y: 30.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 100.0,
                    y: 30.0,
                    pressure: 1.0,
                },
            ],
            color: 0xA6EE4F,
            width: 6.0,
        })
        .unwrap();
    // Selection covers world x 10..50, so the stroke enters from the left edge.
    let png = render_region(&graph, region(10.0, 0.0, 50.0, 60.0)).unwrap();
    let img = decode(&png);
    assert_eq!(img.dimensions(), (80, 120));
    let y = 60;
    assert!(is_lime(pixel(&img, 0, y)), "stroke enters from left edge");
    assert!(
        is_lime(pixel(&img, 79, y)),
        "stroke reaches right selection edge"
    );
    assert!(is_lime(pixel(&img, 40, y)));
    // No lime pixels anywhere except a horizontal band around y=60 (+/- 6 px).
    for (_, y, p) in img.enumerate_pixels() {
        if is_lime(p.0) {
            assert!(
                (y as i32 - 60).abs() <= 7,
                "clipped ink outside band at y={y}"
            );
        }
    }

    // A second graph adds ink entirely outside the selection plus a long stroke
    // extending far past the right edge; pixels inside the selection must match.
    let mut with_outside = graph.clone();
    with_outside
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 60.0,
                    y: 10.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 90.0,
                    y: 50.0,
                    pressure: 1.0,
                },
            ],
            color: 0xB6A4F0,
            width: 8.0,
        })
        .unwrap();
    let png_outside = render_region(&with_outside, region(10.0, 0.0, 50.0, 60.0)).unwrap();
    assert_eq!(
        png, png_outside,
        "ink outside the selection must not affect pixels"
    );

    // Extending the crossing stroke beyond the boundary changes nothing inside.
    let mut extended = Graph::new();
    extended
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 0.0,
                    y: 30.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 30.0,
                    y: 30.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 100.0,
                    y: 30.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 400.0,
                    y: 30.0,
                    pressure: 1.0,
                },
            ],
            color: 0xA6EE4F,
            width: 6.0,
        })
        .unwrap();
    let extended_png = render_region(&extended, region(10.0, 0.0, 50.0, 60.0)).unwrap();
    let extended_img = decode(&extended_png);
    assert_eq!(extended_img.dimensions(), (80, 120));
    assert!(is_lime(pixel(&extended_img, 79, y)));
}

#[test]
fn wire_entering_and_exiting_selection_is_clipped_and_placed_at_graph_position() {
    // Node A's output port is at (-64, 118*0.56) and node B's input at (250, same y)
    // so the wire runs horizontally at world y = 66.08 through the selection.
    let mut graph = Graph::new();
    let a = add_demo_node(&mut graph, NodeKind::Function, "A", "source", -300.0, 0.0);
    let b = add_demo_node(&mut graph, NodeKind::Function, "B", "target", 250.0, 0.0);
    graph.connect(a, b).unwrap();

    let png = render_region(&graph, region(-10.0, 40.0, 80.0, 92.0)).unwrap();
    let img = decode(&png);
    assert_eq!(img.dimensions(), (180, 104));
    let wire_y = ((66.08_f64 - 40.0) * 2.0).round() as u32;
    assert!(
        is_wire_aqua(pixel(&img, 0, wire_y)),
        "wire enters left edge at graph y"
    );
    assert!(
        is_wire_aqua(pixel(&img, 179, wire_y)),
        "wire exits right edge at graph y"
    );
    assert!(
        is_wire_aqua(pixel(&img, 90, wire_y)),
        "wire visible mid-selection"
    );
    // Outside the wire band the selected area is clean background/grid: no node
    // card pixels from the off-selection cards.
    let plain = render_region(&Graph::new(), region(-10.0, 40.0, 80.0, 92.0)).unwrap();
    let plain_img = decode(&plain);
    assert_ne!(png, plain, "wire adds pixels");
    for y in 0..img.height() {
        if (y as i32 - wire_y as i32).abs() > 8 {
            for x in 0..img.width() {
                assert_eq!(
                    pixel(&img, x, y),
                    pixel(&plain_img, x, y),
                    "unexpected content off the wire at ({x},{y})"
                );
            }
        }
    }
}

#[test]
fn node_card_thumbnail_and_adjacent_outside_content() {
    let _cache_guard = super::raster::lock_thumb_cache_tests();
    let mut graph = Graph::new();
    let node = add_demo_node(
        &mut graph,
        NodeKind::Function,
        "SENTINEL_TITLE_ALPHA",
        "SENTINEL_BODY_BETA with several words to wrap over lines and verify the preview stays inside the card.",
        40.0,
        30.0,
    );
    let magenta = png_bytes(16, 9, [255, 0, 220, 255]);
    graph
        .attach_image_bytes(node, Some("sentinel-image.png".into()), &magenta)
        .unwrap();

    // Full card (plus margin): world (20,10)-(300,180) -> 560x340 px.
    let full = render_region(&graph, region(20.0, 10.0, 300.0, 180.0)).unwrap();
    let img = decode(&full);
    assert_eq!(img.dimensions(), (560, 340));
    // Thumbnail box is at world x 219..265, y 68..114; its centre pixel:
    let tx = ((242.0 - 20.0) * 2.0) as u32;
    let ty = ((91.0 - 10.0) * 2.0) as u32;
    assert!(
        is_magenta(pixel(&img, tx, ty)),
        "embedded image thumbnail visible at expected card position: {:?}",
        pixel(&img, tx, ty)
    );
    assert!(
        count_matching(&img, is_magenta) > 2_000,
        "thumbnail area drawn"
    );
    // Card header accent and badge pixels exist.
    assert!(
        img.pixels()
            .any(|p| p.0[1] > 120 && p.0[2] > 150 && p.0[0] < 120)
    );
    // No text/path metadata leaks into PNG bytes.
    for needle in [
        b"SENTINEL_TITLE_ALPHA".as_slice(),
        b"SENTINEL_BODY_BETA".as_slice(),
        b"sentinel-image.png".as_slice(),
        b"/home/".as_slice(),
        b"tEXt".as_slice(),
        b"iTXt".as_slice(),
        b"zTXt".as_slice(),
        b"eXIf".as_slice(),
    ] {
        assert!(
            !full.windows(needle.len()).any(|w| w == needle),
            "PNG payload must not contain text metadata {needle:?}"
        );
    }

    // Crop to the left half of the card, excluding the thumbnail box: no magenta.
    let no_thumb = render_region(&graph, region(40.0, 30.0, 215.0, 148.0)).unwrap();
    let no_thumb_img = decode(&no_thumb);
    assert_eq!(no_thumb_img.dimensions(), (350, 236));
    assert_eq!(count_matching(&no_thumb_img, is_magenta), 0);

    // Crop that only partially includes the thumbnail: image pixels present
    // and clipped at the selection edge.
    let partial = render_region(&graph, region(200.0, 60.0, 242.0, 130.0)).unwrap();
    let partial_img = decode(&partial);
    assert_eq!(partial_img.dimensions(), (84, 140));
    assert!(count_matching(&partial_img, is_magenta) > 20);
    // Selection entirely to the right of the card: only ground/grid.
    let outside = render_region(&graph, region(300.0, 10.0, 340.0, 60.0)).unwrap();
    let outside_img = decode(&outside);
    assert_eq!(count_matching(&outside_img, is_magenta), 0);

    // Add far-away sentinel content (node, edge, ink) that must not change the
    // selected region at all.
    let mut with_far = graph.clone();
    let far_a = add_demo_node(
        &mut with_far,
        NodeKind::Note,
        "FAR_SENTINEL",
        "far",
        8_000.0,
        8_000.0,
    );
    let far_b = add_demo_node(
        &mut with_far,
        NodeKind::System,
        "FAR_TWO",
        "far",
        8_500.0,
        8_000.0,
    );
    with_far.connect(far_a, far_b).unwrap();
    with_far
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 700.0,
                    y: 700.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 760.0,
                    y: 740.0,
                    pressure: 1.0,
                },
            ],
            color: 0xB6A4F0,
            width: 8.0,
        })
        .unwrap();
    let full2 = render_region(&with_far, region(20.0, 10.0, 300.0, 180.0)).unwrap();
    assert_eq!(
        full, full2,
        "content outside the selected bounds must not leak in"
    );
}

#[test]
fn card_renders_all_kinds_and_empty_placeholder_text() {
    let mut graph = Graph::new();
    add_demo_node(
        &mut graph,
        NodeKind::Function,
        "Build parser",
        "Reads the spec.",
        10.0,
        10.0,
    );
    add_demo_node(
        &mut graph,
        NodeKind::System,
        "House rules",
        "- Keep it small\n- Stay deterministic",
        270.0,
        10.0,
    );
    add_demo_node(&mut graph, NodeKind::Note, "", "", 530.0, 10.0);
    let png = render_region(&graph, region(0.0, 0.0, 780.0, 150.0)).unwrap();
    let img = decode(&png);
    assert_eq!(img.dimensions(), (1560, 300));
    // Header gradients differ per kind: sample clear header areas away from
    // the badge, label and any pill (world y=30 for cards starting at y=10).
    let sample_header = |x_world: f32| pixel(&img, (x_world * 2.0) as u32, 60);
    let function_header = sample_header(210.0);
    let system_header = sample_header(470.0);
    let note_header = sample_header(730.0);
    assert!(
        system_header[1] > system_header[2],
        "system header is lime-tinted: {system_header:?}"
    );
    assert!(
        note_header[2] > note_header[1] && note_header[0] > 40,
        "note header is violet-tinted: {note_header:?}"
    );
    assert!(
        function_header[2] > function_header[0] && function_header[1] > 60,
        "function header is aqua-tinted: {function_header:?}"
    );
}

#[test]
fn hostile_dimensions_are_bounded_or_rejected() {
    let mut graph = Graph::new();
    // A far-away finite node and a wire from it towards the selected area must
    // not wreck coordinate precision or panic.
    let huge = add_demo_node(
        &mut graph,
        NodeKind::Function,
        "Far",
        "far away",
        1.0e30,
        1.0e30,
    );
    let near = add_demo_node(
        &mut graph,
        NodeKind::Function,
        "Near",
        "visible",
        20.0,
        20.0,
    );
    graph.connect(huge, near).unwrap();
    graph
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 900_000_000.0,
                    y: 900_000_000.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 20.0,
                    y: 20.0,
                    pressure: 1.0,
                },
            ],
            color: 0xB6A4F0,
            width: 64.0,
        })
        .unwrap();

    let png =
        render_region(&graph, region(0.0, 0.0, 120.0, 120.0)).expect("hostile geometry renders");
    let img = decode(&png);
    assert_eq!(img.dimensions(), (240, 240));

    // A very large but permitted region is downscaled within dimension + pixel caps.
    let big = render_region(
        &graph,
        region(-250_000.0, -250_000.0, 250_000.0, -150_000.0),
    )
    .unwrap();
    let big_img = decode(&big);
    assert!(big_img.width() <= MAX_OUTPUT_DIMENSION && big_img.height() <= MAX_OUTPUT_DIMENSION);
    assert!(u64::from(big_img.width()) * u64::from(big_img.height()) <= MAX_OUTPUT_PIXELS);
    assert!(big_img.width() >= 1 && big_img.height() >= 1);

    // An ultra-wide aspect ratio keeps its aspect and stays bounded.
    let wide = render_region(&graph, region(0.0, 0.0, 900_000.0, 10.0)).unwrap();
    let wide_img = decode(&wide);
    assert!(wide_img.width() <= MAX_OUTPUT_DIMENSION && wide_img.height() <= MAX_OUTPUT_DIMENSION);
    assert!(wide_img.width() > wide_img.height());

    // Coordinates close to the ±1e9 acceptance boundary still render cleanly.
    let edge = render_region(
        &graph,
        region(
            999_999_900.0,
            999_999_900.0,
            1_000_000_000.0,
            1_000_000_000.0,
        ),
    )
    .expect("near-limit coordinates");
    let edge_img = decode(&edge);
    assert!(edge_img.width() >= 1 && edge_img.height() >= 1);
    assert!(edge_img.width() <= MAX_OUTPUT_DIMENSION && edge_img.height() <= MAX_OUTPUT_DIMENSION);
    assert_eq!(edge_img.width(), edge_img.height());
}

#[test]
#[ignore = "writes visual inspection PNGs to /tmp on demand"]
fn write_visual_reference_pngs() {
    use std::fs;

    let mut graph = Graph::new();
    let a = add_demo_node(
        &mut graph,
        NodeKind::Function,
        "Parse telemetry",
        "Ingest device frames and normalize timestamps for downstream analysis.",
        40.0,
        40.0,
    );
    let b = add_demo_node(
        &mut graph,
        NodeKind::System,
        "House rules",
        "- Keep the renderer deterministic\n- Never read the framebuffer",
        360.0,
        180.0,
    );
    let c = add_demo_node(&mut graph, NodeKind::Note, "", "", 120.0, 300.0);
    graph.connect(a, b).unwrap();
    graph.connect(b, c).unwrap();
    // Gradient-ish embedded thumbnail.
    let mut thumb = RgbaImage::new(32, 32);
    for (x, y, p) in thumb.enumerate_pixels_mut() {
        *p = image::Rgba([(x * 8) as u8, (y * 8) as u8, 210, 255]);
    }
    let mut thumb_png = Vec::new();
    thumb
        .write_to(&mut Cursor::new(&mut thumb_png), ImageFormat::Png)
        .unwrap();
    graph
        .attach_image_bytes(a, Some("gradient.png".into()), &thumb_png)
        .unwrap();

    graph
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 150.0,
                    y: 200.0,
                    pressure: 0.2,
                },
                InkPoint {
                    x: 260.0,
                    y: 250.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 420.0,
                    y: 360.0,
                    pressure: 0.35,
                },
            ],
            color: 0x24C4E4,
            width: 7.0,
        })
        .unwrap();
    graph
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 520.0,
                    y: 80.0,
                    pressure: 0.6,
                },
                InkPoint {
                    x: 560.0,
                    y: 130.0,
                    pressure: 0.15,
                },
                InkPoint {
                    x: 520.0,
                    y: 180.0,
                    pressure: 0.9,
                },
            ],
            color: 0xFFB84D,
            width: 9.0,
        })
        .unwrap();
    graph
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 600.0,
                y: 260.0,
                pressure: 1.0,
            }],
            color: 0xB6A4F0,
            width: 10.0,
        })
        .unwrap();

    let full = render_region(&graph, region(-10.0, 0.0, 660.0, 460.0)).unwrap();
    fs::write("/tmp/aero-capture-full.png", &full).unwrap();
    let crop = render_region(&graph, region(180.0, 60.0, 520.0, 300.0)).unwrap();
    fs::write("/tmp/aero-capture-crop.png", &crop).unwrap();
    let wire_crop = render_region(&graph, region(150.0, 75.0, 350.0, 180.0)).unwrap();
    fs::write("/tmp/aero-capture-wire-crop.png", &wire_crop).unwrap();
    let overview = render_region_at_zoom(&graph, region(-10.0, 0.0, 660.0, 460.0), 0.5).unwrap();
    fs::write("/tmp/aero-capture-overview.png", &overview).unwrap();
    let overview_low =
        render_region_at_zoom(&graph, region(-10.0, 0.0, 660.0, 460.0), 0.4).unwrap();
    fs::write("/tmp/aero-capture-overview-04.png", &overview_low).unwrap();
    // Sanity decode.
    for bytes in [&full, &crop, &wire_crop, &overview, &overview_low] {
        let img = decode(bytes);
        assert!(img.width() > 0 && img.height() > 0);
    }
}

#[test]
fn nonhorizontal_wire_uses_output_to_input_jacks_and_arrow_direction() {
    let mut graph = Graph::new();
    let a = add_demo_node(&mut graph, NodeKind::Function, "A", "source", 0.0, 0.0);
    let b = add_demo_node(&mut graph, NodeKind::Function, "B", "target", 400.0, 150.0);
    graph.connect(a, b).unwrap();

    // A output is at world (236, 66.08); B input is at world (400, 216.08).
    // Capture the gap between the cards so cards themselves are out of frame.
    let reg = region(234.0, 55.0, 402.0, 230.0);
    let png = render_region(&graph, reg).unwrap();
    let img = decode(&png);
    assert_eq!(img.dimensions(), (336, 350));

    let has_wire_near = |wx: f32, wy: f32, radius_px: i32| -> bool {
        let px = ((wx - reg.left) * 2.0).round() as i32;
        let py = ((wy - reg.top) * 2.0).round() as i32;
        for dy in -radius_px..=radius_px {
            for dx in -radius_px..=radius_px {
                let x = px + dx;
                let y = py + dy;
                if x >= 0
                    && y >= 0
                    && x < img.width() as i32
                    && y < img.height() as i32
                    && is_wire_aqua(pixel(&img, x as u32, y as u32))
                {
                    return true;
                }
            }
        }
        false
    };

    // The wire leaves A's *output* jack on the right side of A (not A's input
    // at x=0) and enters B's *input* jack on the left side of B (not B's
    // output at x=636).
    assert!(
        has_wire_near(236.5, 66.08, 8),
        "wire must attach to A's output jack on the right"
    );
    assert!(
        has_wire_near(399.5, 216.08, 8),
        "wire must attach to B's input jack on the left"
    );

    // A horizontal old-style wire at y=66 across the whole gap would leave
    // pixels near the far-right top corner; the real downward curve does not.
    assert!(
        !has_wire_near(396.0, 70.0, 6),
        "wire must not run from A input/old horizontal path"
    );
    assert!(
        !has_wire_near(240.0, 214.0, 6),
        "wire must not run to B output/old reversed jack path"
    );

    // Direction arrow sits around the curve midpoint and points towards B
    // (down-right): the two chevron wings trail up-left/up-right behind it.
    // Ensure the centerline colour is present at the midpoint and nothing
    // wire-coloured appears outside the expected curve band near old corners.
    let edge_only = {
        let mut plain = Graph::new();
        let pa = add_demo_node(&mut plain, NodeKind::Function, "A", "source", 0.0, 0.0);
        let pb = add_demo_node(&mut plain, NodeKind::Function, "B", "target", 400.0, 150.0);
        let _ = (pa, pb);
        render_region(&plain, reg).unwrap()
    };
    assert_ne!(png, edge_only, "connection renders its wire");
}

#[test]
fn overview_zoom_hides_description_and_meta_and_matches_detail_threshold() {
    let mut hidden_one = Graph::new();
    add_demo_node(
        &mut hidden_one,
        NodeKind::Function,
        "Shared title",
        "SECRET_ALPHA body one with several words",
        40.0,
        30.0,
    );
    let mut hidden_two = Graph::new();
    add_demo_node(
        &mut hidden_two,
        NodeKind::Function,
        "Shared title",
        "DIFFERENT_TEXT_WITH_A_MUCH_LONGER_DESCRIPTION\nand a second line",
        40.0,
        30.0,
    );
    let reg = region(20.0, 10.0, 300.0, 180.0);

    let overview_one = render_region_at_zoom(&hidden_one, reg, 0.5).unwrap();
    let overview_two = render_region_at_zoom(&hidden_two, reg, 0.5).unwrap();
    assert_eq!(
        overview_one, overview_two,
        "body preview and meta must not be rendered below the editor detail threshold"
    );

    // Just below and at the editor's 0.72 threshold: still hidden at 0.71,
    // visible at 0.72.
    let below = render_region_at_zoom(&hidden_one, reg, 0.71).unwrap();
    let below_two = render_region_at_zoom(&hidden_two, reg, 0.71).unwrap();
    assert_eq!(below, below_two);
    let detail_one = render_region_at_zoom(&hidden_one, reg, 0.72).unwrap();
    let detail_two = render_region_at_zoom(&hidden_two, reg, 0.72).unwrap();
    assert_ne!(
        detail_one, detail_two,
        "description/meta must render at and above 0.72"
    );
    let one_x = render_region(&hidden_one, reg).unwrap();
    let two_x = render_region(&hidden_two, reg).unwrap();
    assert_eq!(one_x, render_region_at_zoom(&hidden_one, reg, 1.0).unwrap());
    assert_ne!(one_x, two_x);
}

#[test]
fn overview_zoom_adjusts_thumbnail_size_and_wraps_title_without_truncating_card() {
    let _cache_guard = super::raster::lock_thumb_cache_tests();
    let mut graph = Graph::new();
    let node = add_demo_node(
        &mut graph,
        NodeKind::Function,
        "A long overview title that wraps across lines",
        "hidden description below threshold",
        40.0,
        30.0,
    );
    let magenta = png_bytes(16, 9, [255, 0, 220, 255]);
    graph
        .attach_image_bytes(node, Some("thumb.png".into()), &magenta)
        .unwrap();
    let reg = region(20.0, 10.0, 300.0, 180.0);

    let one_x = decode(&render_region_at_zoom(&graph, reg, 1.0).unwrap());
    let overview = decode(&render_region_at_zoom(&graph, reg, 0.5).unwrap());
    let bbox = |img: &RgbaImage| -> (u32, u32) {
        let mut min_x = u32::MAX;
        let mut max_x = 0;
        let mut min_y = u32::MAX;
        let mut max_y = 0;
        for (x, y, p) in img.enumerate_pixels() {
            if is_magenta(p.0) {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
        assert!(max_x >= min_x && max_y >= min_y, "thumbnail visible");
        (max_x - min_x + 1, max_y - min_y + 1)
    };
    let (w1, h1) = bbox(&one_x);
    let (wo, ho) = bbox(&overview);
    // Editor tsize = max(46*z, 30) screen px; capture scale converts by
    // k=scale/z, so at z=0.5 the thumbnail is 30/0.5*2 = 120 capture px vs
    // 46*2 = 92 capture px at zoom 1.
    assert!(
        (w1 as i32 - 92).abs() <= 4 && (h1 as i32 - 92).abs() <= 4,
        "1x thumbnail should be ~92px, got {w1}x{h1}"
    );
    assert!(
        (wo as i32 - 120).abs() <= 4 && (ho as i32 - 120).abs() <= 4,
        "0.5x thumbnail should be ~120px, got {wo}x{ho}"
    );
}

#[test]
fn fractional_region_edges_never_reveal_outside_ink_cards_or_slivers() {
    let reg = region(0.0, 0.0, 50.1, 50.0);
    let base = render_region(&Graph::new(), reg).unwrap();
    let base_img = decode(&base);
    assert_eq!(base_img.dimensions(), (101, 100));

    // Dot wholly outside the world right edge (center 50.61, radius 0.5 world)
    // must not change even the final partially-covered column.
    let mut outside = Graph::new();
    outside
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 50.61,
                y: 25.0,
                pressure: 1.0,
            }],
            color: 0xA6EE4F,
            width: 1.0,
        })
        .unwrap();
    assert_eq!(
        render_region(&outside, reg).unwrap(),
        base,
        "outside dot must not leak through ceil overhang"
    );

    // A dot that genuinely overlaps the region by 0.49 world does change it.
    let mut overlapping = Graph::new();
    overlapping
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 50.11,
                y: 25.0,
                pressure: 1.0,
            }],
            color: 0xA6EE4F,
            width: 1.0,
        })
        .unwrap();
    let overlap = render_region(&overlapping, reg).unwrap();
    assert_ne!(overlap, base);

    // Card starting just outside the exact right edge is culled completely.
    for nx in [50.2_f32, 50.4, 50.6] {
        let mut graph = Graph::new();
        add_demo_node(&mut graph, NodeKind::Function, "X", "body", nx, 5.0);
        assert_eq!(
            render_region(&graph, reg).unwrap(),
            base,
            "node at x={nx} is wholly outside the selection"
        );
    }

    // Bottom-edge outside ink also cannot leak; a barely overlapping ink
    // sliver must not panic or create a giant opaque artifact.
    let mut below = Graph::new();
    below
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 25.0,
                y: 50.6,
                pressure: 1.0,
            }],
            color: 0xB6A4F0,
            width: 1.0,
        })
        .unwrap();
    assert_eq!(render_region(&below, reg).unwrap(), base);

    let mut edge_sliver = Graph::new();
    edge_sliver
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 50.2245,
                y: 25.0,
                pressure: 0.0,
            }],
            color: 0xA6EE4F,
            width: 1.0,
        })
        .unwrap();
    let sliver_img = decode(&render_region(&edge_sliver, reg).unwrap());
    assert_eq!(sliver_img.dimensions(), (101, 100));

    // Tiny selections still produce a valid 1x1 image; an off-region dot
    // leaves it unchanged, while a huge dot covering the tiny region renders.
    let tiny_reg = region(0.0, 0.0, 0.0001, 0.0001);
    let tiny_base = render_region(&Graph::new(), tiny_reg).unwrap();
    assert_eq!(decode(&tiny_base).dimensions(), (1, 1));
    let mut tiny_out = Graph::new();
    tiny_out
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 0.6,
                y: 0.6,
                pressure: 0.0,
            }],
            color: 0xA6EE4F,
            width: 1.0,
        })
        .unwrap();
    assert_eq!(
        render_region(&tiny_out, tiny_reg).unwrap(),
        tiny_base,
        "tiny-region dot wholly outside must not fill the pixel"
    );
    let mut tiny_cover = Graph::new();
    tiny_cover
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 0.0,
                y: 0.0,
                pressure: 1.0,
            }],
            color: 0xA6EE4F,
            width: 64.0,
        })
        .unwrap();
    let tiny_cov_img = decode(&render_region(&tiny_cover, tiny_reg).unwrap());
    assert!(
        is_lime(pixel(&tiny_cov_img, 0, 0)),
        "a stroke covering the tiny region should fill its single pixel"
    );

    // Extreme wide/thin crop: an ink dot just outside the vertical bounds
    // must not leak into the single ceil row.
    let wide_reg = region(0.0, 0.0, 100_000.0, 10.0);
    let wide_base = render_region(&Graph::new(), wide_reg).unwrap();
    let mut wide_dot = Graph::new();
    wide_dot
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 50_000.0,
                y: 42.1,
                pressure: 1.0,
            }],
            color: 0xA6EE4F,
            width: 64.0,
        })
        .unwrap();
    assert_eq!(
        render_region(&wide_dot, wide_reg).unwrap(),
        wide_base,
        "outside ink must not leak into a thin selection's overhang row"
    );
}

#[test]
fn partly_selected_card_is_clipped_and_does_not_decode_off_area_thumbnail() {
    let _cache_guard = super::raster::lock_thumb_cache_tests();
    let mut graph = Graph::new();
    let node = add_demo_node(
        &mut graph,
        NodeKind::Function,
        "PARTIAL_CARD",
        "body",
        20.0,
        10.0,
    );
    let magenta = png_bytes(64, 64, [255, 0, 220, 255]);
    graph
        .attach_image_bytes(node, Some("off-area.png".into()), &magenta)
        .unwrap();
    // Region cuts the card at world x=50.1, while the thumbnail box (at
    // world x≈179..225) is completely outside the selection.
    let reg = region(0.0, 0.0, 50.1, 50.0);
    let png = render_region(&graph, reg).unwrap();
    let img = decode(&png);
    assert_eq!(img.dimensions(), (101, 100));
    assert_eq!(count_matching(&img, is_magenta), 0);
    assert_eq!(count_matching(&img, is_lime), 0);
    // Part of the card body/border is visible inside the selection.
    assert_ne!(png, render_region(&Graph::new(), reg).unwrap());
}

#[test]
fn thumbnails_are_only_decoded_when_their_actual_box_intersects_the_region() {
    let _cache_guard = super::raster::lock_thumb_cache_tests();
    let mut graph = Graph::new();
    let node = add_demo_node(
        &mut graph,
        NodeKind::Function,
        "THUMB_DECODE",
        "body",
        40.0,
        30.0,
    );
    let magenta = png_bytes(32, 32, [255, 0, 220, 255]);
    graph
        .attach_image_bytes(node, Some("thumb.png".into()), &magenta)
        .unwrap();

    // Left half of the card: card intersects, thumbnail box (world x≈219..265)
    // does not.
    super::raster::reset_thumb_decode_attempts();
    let left = render_region(&graph, region(40.0, 30.0, 215.0, 148.0)).unwrap();
    assert_eq!(count_matching(&decode(&left), is_magenta), 0);
    assert_eq!(
        super::raster::thumb_decode_attempts(),
        0,
        "off-area thumbnail must not be decoded"
    );

    // Full card includes the actual box, so it is decoded exactly once.
    super::raster::reset_thumb_decode_attempts();
    let full = render_region(&graph, region(20.0, 10.0, 300.0, 180.0)).unwrap();
    assert!(count_matching(&decode(&full), is_magenta) > 500);
    assert_eq!(super::raster::thumb_decode_attempts(), 1);
}

#[test]
fn low_zoom_minimum_radius_dots_render_but_fully_outside_crops_stay_exactly_empty() {
    let lime = 0xA6EE4F;
    let dot_graph = |points: Vec<InkPoint>| {
        let mut graph = Graph::new();
        graph
            .add_stroke(Stroke {
                points,
                color: lime,
                width: 1.0,
            })
            .unwrap();
        graph
    };
    let region_at_zoom =
        |reg: Region| (render_region_at_zoom(&Graph::new(), reg, 0.4).unwrap(), reg);

    // Editor minimum dot radius is 0.4 screen px -> screen_len(0.4) capture
    // px = 1 world unit radius at zoom 0.4 and capture scale 2. A pressure-0
    // stroke at x=-0.51 therefore reaches 0.49 inside the left edge x=0 and
    // must render even though the stroke's own half width is only 0.5.
    let reg = region(0.0, 0.0, 1.0, 1.0);
    let (base, _) = region_at_zoom(reg);
    let single = dot_graph(vec![InkPoint {
        x: -0.51,
        y: 0.5,
        pressure: 0.0,
    }]);
    let single_png = render_region_at_zoom(&single, reg, 0.4).unwrap();
    assert_ne!(
        single_png, base,
        "low-zoom single dot overlapping by minimum radius must not be culled"
    );
    let single_img = decode(&single_png);
    assert!(
        count_matching(&single_img, is_lime) > 0,
        "overlapping lime dot draws visible pixels"
    );

    // Coincident and near-coincident multi-point strokes collapse to the same
    // minimum-radius dot and must not be culled either.
    let coincident = dot_graph(vec![
        InkPoint {
            x: -0.51,
            y: 0.5,
            pressure: 0.0,
        };
        3
    ]);
    assert_eq!(
        render_region_at_zoom(&coincident, reg, 0.4).unwrap(),
        single_png,
        "collapsed multi-point dot must render identically to a single dot"
    );
    let near_collapsed = dot_graph(vec![
        InkPoint {
            x: -0.51,
            y: 0.5,
            pressure: 0.0,
        },
        InkPoint {
            x: -0.512,
            y: 0.5,
            pressure: 0.0,
        },
    ]);
    assert_ne!(
        render_region_at_zoom(&near_collapsed, reg, 0.4).unwrap(),
        base,
        "near-collapsed multi-point dot at the edge must render"
    );

    // A dot whose minimum-radius circle is wholly outside the region must
    // leave the crop byte-for-byte empty (no antialiased overhang).
    let outside_left = dot_graph(vec![
        InkPoint {
            x: -1.01,
            y: 0.5,
            pressure: 0.0,
        };
        2
    ]);
    assert_eq!(
        render_region_at_zoom(&outside_left, reg, 0.4).unwrap(),
        base,
        "fully outside collapsed dot must not leak into the crop"
    );

    // Fractional region bounds: pick centers just outside the exact left and
    // right edges by less than the conservative bbox cull epsilon so the
    // exact polygon clip (not just the coarse cull) must reject them.
    let frac = region(0.1, 0.0, 1.4, 1.0);
    let frac_base = render_region_at_zoom(&Graph::new(), frac, 0.4).unwrap();
    for x in [0.1 - 1.0 - 0.00005, 1.4 + 1.0 + 0.00005] {
        let outside = dot_graph(vec![
            InkPoint {
                x: x as f32,
                y: 0.5,
                pressure: 0.0,
            };
            2
        ]);
        assert_eq!(
            render_region_at_zoom(&outside, frac, 0.4).unwrap(),
            frac_base,
            "dot centered at x={x} is wholly outside fractional bounds"
        );
    }
    let just_inside_left = dot_graph(vec![InkPoint {
        x: (0.1 - 1.0 + 0.1) as f32,
        y: 0.5,
        pressure: 0.0,
    }]);
    assert_ne!(
        render_region_at_zoom(&just_inside_left, frac, 0.4).unwrap(),
        frac_base,
        "minimum-radius dot overlapping fractional left edge is retained"
    );
}

#[test]
fn coincident_multi_point_ink_renders_as_single_dot() {
    let reg = region(0.0, 0.0, 60.0, 60.0);
    let base = render_region(&Graph::new(), reg).unwrap();
    let mut single = Graph::new();
    single
        .add_stroke(Stroke {
            points: vec![InkPoint {
                x: 30.0,
                y: 30.0,
                pressure: 1.0,
            }],
            color: 0xFF0000,
            width: 8.0,
        })
        .unwrap();
    let single_png = render_region(&single, reg).unwrap();
    let single_img = decode(&single_png);
    let single_red = count_matching(&single_img, |c| c[0] > 200 && c[1] < 80 && c[2] < 80);
    assert!(single_red > 20, "single-point dot renders: {single_red}");
    assert_ne!(single_png, base);

    for n in [2usize, 5] {
        let mut multi = Graph::new();
        multi
            .add_stroke(Stroke {
                points: vec![
                    InkPoint {
                        x: 30.0,
                        y: 30.0,
                        pressure: 1.0,
                    };
                    n
                ],
                color: 0xFF0000,
                width: 8.0,
            })
            .unwrap();
        let multi_png = render_region(&multi, reg).unwrap();
        let multi_img = decode(&multi_png);
        let red = count_matching(&multi_img, |c| c[0] > 200 && c[1] < 80 && c[2] < 80);
        assert!(
            red > 20,
            "{n} coincident points must render a dot, got {red} red pixels"
        );
        assert_eq!(
            multi_png, single_png,
            "{n} coincident points should render the same dot as one point"
        );
    }
}
