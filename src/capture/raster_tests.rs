use std::io::Cursor;
use std::sync::Arc;

use image::{ImageFormat, Rgb, RgbImage, RgbaImage};

use super::*;
use crate::capture::render_region_at_zoom;
use crate::gesture::Region;
use crate::graph::{Graph, NodeKind};

fn region(left: f32, top: f32, right: f32, bottom: f32) -> Region {
    Region {
        left,
        top,
        right,
        bottom,
    }
}

fn encode_rgb_png(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
    let image = RgbImage::from_pixel(width, height, Rgb(color));
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("encode fixture PNG");
    out
}

fn decode_rgba(png: &[u8]) -> RgbaImage {
    image::load_from_memory(png)
        .expect("valid capture PNG")
        .to_rgba8()
}

fn add_node(graph: &mut Graph, title: &str, body: &str, x: f32, y: f32) -> crate::graph::NodeId {
    graph
        .add_node(NodeKind::Function, title, body, x, y)
        .expect("add node")
}

#[test]
fn thumbnails_are_decoded_once_then_reused_across_renders() {
    let _cache_guard = lock_thumb_cache_tests();
    let mut graph = Graph::new();
    let node = add_node(&mut graph, "CACHE_HIT", "body", 40.0, 30.0);
    let image = encode_rgb_png(32, 32, [255, 0, 220]);
    graph
        .attach_image_bytes(node, Some("cache-hit.png".into()), &image)
        .unwrap();
    let reg = region(20.0, 10.0, 300.0, 180.0);

    reset_thumb_decode_attempts();
    let first = render_region_at_zoom(&graph, reg, 1.0).expect("first render");
    assert_eq!(thumb_decode_attempts(), 1, "first render decodes thumbnail");
    reset_thumb_decode_attempts();
    let second = render_region_at_zoom(&graph, reg, 1.0).expect("second render");
    assert_eq!(
        thumb_decode_attempts(),
        0,
        "second render reuses the cached thumbnail"
    );
    assert_eq!(first, second, "cached thumbnail renders identically");
}

#[test]
fn invisible_thumbnail_is_never_decoded() {
    let _cache_guard = lock_thumb_cache_tests();
    let mut graph = Graph::new();
    let node = add_node(&mut graph, "OFF_AREA", "body", 40.0, 30.0);
    let image = encode_rgb_png(32, 32, [0, 220, 255]);
    graph
        .attach_image_bytes(node, Some("off-area.png".into()), &image)
        .unwrap();

    reset_thumb_decode_attempts();
    let left = render_region_at_zoom(&graph, region(40.0, 30.0, 215.0, 148.0), 1.0).unwrap();
    assert_eq!(decode_rgba(&left).dimensions(), (350, 236));
    assert_eq!(
        thumb_decode_attempts(),
        0,
        "thumbnail outside the crop must not be decoded"
    );

    reset_thumb_decode_attempts();
    render_region_at_zoom(&graph, region(20.0, 10.0, 300.0, 180.0), 1.0).unwrap();
    assert_eq!(
        thumb_decode_attempts(),
        1,
        "visible thumbnail decodes once when first shown"
    );
}

#[test]
fn two_documents_with_same_image_id_and_different_pixels_do_not_bleed() {
    let _cache_guard = lock_thumb_cache_tests();
    let fixed_id = "11111111-1111-4111-8111-111111111111";

    fn graph_with_fixed_image_id(png: &[u8], fixed_id: &str) -> Graph {
        let mut graph = Graph::new();
        let node = add_node(&mut graph, "SAME_ID", "body", 40.0, 30.0);
        graph
            .attach_image_bytes(node, Some("same-id.png".into()), png)
            .unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&graph.to_json().unwrap()).unwrap();
        value["images"][0]["id"] = serde_json::Value::String(fixed_id.to_string());
        value["nodes"][0]["image_ids"][0] = serde_json::Value::String(fixed_id.to_string());
        Graph::from_json(&value.to_string()).unwrap()
    }

    let magenta = graph_with_fixed_image_id(&encode_rgb_png(32, 32, [255, 0, 220]), fixed_id);
    let green = graph_with_fixed_image_id(&encode_rgb_png(32, 32, [20, 220, 80]), fixed_id);
    assert_eq!(magenta.images()[0].id, green.images()[0].id);
    assert_ne!(magenta.images()[0].bytes(), green.images()[0].bytes());

    let reg = region(20.0, 10.0, 300.0, 180.0);
    reset_thumb_decode_attempts();
    let first_png = render_region_at_zoom(&magenta, reg, 1.0).unwrap();
    assert_eq!(thumb_decode_attempts(), 1);
    reset_thumb_decode_attempts();
    let second_png = render_region_at_zoom(&green, reg, 1.0).unwrap();
    assert_eq!(
        thumb_decode_attempts(),
        1,
        "different pixels at the same ImageId must not reuse the old thumbnail"
    );
    assert_ne!(first_png, second_png);
    let second_img = decode_rgba(&second_png);
    // Thumbnail centre inside the card at world (242, 91) -> pixel (444, 162).
    let centre = second_img.get_pixel(444, 162).0;
    assert!(
        centre[1] > 140 && centre[0] < 120,
        "second document rendered its own green thumbnail, got {centre:?}"
    );
    // Reusing the cached thumbnail for the first document must not bleed the
    // second document's green pixels back into it even though both share the
    // same ImageId and keep separate encoded allocations.
    reset_thumb_decode_attempts();
    let first_again = render_region_at_zoom(&magenta, reg, 1.0).unwrap();
    assert_eq!(
        thumb_decode_attempts(),
        0,
        "first document thumbnail is cached"
    );
    assert_eq!(first_again, first_png);
    assert_ne!(first_again, second_png);
    let first_img = decode_rgba(&first_again);
    let centre = first_img.get_pixel(444, 162).0;
    assert!(
        centre[0] > 170 && centre[2] > 170 && centre[1] < 110,
        "first document kept its own magenta thumbnail, got {centre:?}"
    );
}

#[test]
fn repeated_129_image_renders_are_scan_resistant_and_changed_last_color_renders() {
    let _cache_guard = lock_thumb_cache_tests();
    let mut graph = Graph::new();
    let cols = 13;
    let mut last = None;
    for index in 0..129usize {
        let col = index % cols;
        let row = index / cols;
        let x = col as f32 * 250.0 + 20.0;
        let y = row as f32 * 150.0 + 20.0;
        let node = add_node(&mut graph, "", "", x, y);
        let color = if index == 128 {
            [255, 0, 0]
        } else {
            [index as u8, 40, 200]
        };
        let attached = graph
            .attach_image_bytes(
                node,
                Some(format!("img-{index}.png")),
                &encode_rgb_png(2, 2, color),
            )
            .unwrap();
        if index == 128 {
            last = Some((node, attached.image_id));
        }
    }
    assert_eq!(graph.image_count(), 129);

    let reg = region(0.0, 0.0, cols as f32 * 250.0 + 40.0, 10.0 * 150.0 + 40.0);
    reset_thumb_cache();
    reset_thumb_decode_attempts();
    let first_png = render_region_at_zoom(&graph, reg, 1.0)
        .expect("129 distinct valid images must render (no silent IMG substitute)");
    assert_eq!(
        thumb_decode_attempts(),
        129,
        "cold render decodes every changed image once"
    );
    let first_img = decode_rgba(&first_png);
    assert!(
        first_img
            .pixels()
            .any(|pixel| pixel.0[0] > 210 && pixel.0[1] < 80 && pixel.0[2] < 80),
        "the 129th image's red thumbnail is actually drawn"
    );
    let (entries, thumb_bytes) = thumb_cache_stats();
    assert_eq!(entries, MAX_THUMB_CACHE_ENTRIES);
    assert!(thumb_bytes <= MAX_THUMB_CACHE_BYTES);

    // Repeating the same 129-card render must reuse the 128 protected entries
    // from the previous pass and decode only the overflow card. Before
    // scan-resistant eviction this cascaded into 129 decodes on every render.
    for repeat in 0..3 {
        reset_thumb_decode_attempts();
        let png = render_region_at_zoom(&graph, reg, 1.0)
            .expect("repeated 129-image render must not fail or omit a thumbnail");
        assert_eq!(
            thumb_decode_attempts(),
            1,
            "repeat render {repeat} should decode only the uncached overflow image"
        );
        assert_eq!(png, first_png, "repeat renders must be pixel-identical");
    }
    let (entries, thumb_bytes) = thumb_cache_stats();
    assert!(entries <= MAX_THUMB_CACHE_ENTRIES);
    assert!(thumb_bytes <= MAX_THUMB_CACHE_BYTES);

    // Change only the last card's pixels (the card that does not fit in the
    // 128-entry cache). The other 128 thumbnails stay warm and the changed
    // card is rendered with its new green pixels rather than a placeholder.
    let (last_node, last_image) = last.expect("last card");
    graph.detach_image(last_node, last_image).unwrap();
    graph
        .attach_image_bytes(
            last_node,
            Some("img-128-changed.png".into()),
            &encode_rgb_png(2, 2, [0, 255, 0]),
        )
        .unwrap();
    reset_thumb_decode_attempts();
    let changed_png = render_region_at_zoom(&graph, reg, 1.0).unwrap();
    assert_eq!(
        thumb_decode_attempts(),
        1,
        "only the changed overflow card needs a fresh decode"
    );
    let changed_img = decode_rgba(&changed_png);
    assert!(
        changed_img
            .pixels()
            .any(|pixel| pixel.0[1] > 210 && pixel.0[0] < 80 && pixel.0[2] < 80),
        "changed 129th image's green thumbnail is drawn"
    );
    assert!(
        !changed_img
            .pixels()
            .any(|pixel| pixel.0[0] > 210 && pixel.0[1] < 80 && pixel.0[2] < 80),
        "stale red thumbnail from the old pixels must not survive"
    );
    reset_thumb_decode_attempts();
    let changed_again = render_region_at_zoom(&graph, reg, 1.0).unwrap();
    assert_eq!(thumb_decode_attempts(), 1);
    assert_eq!(changed_again, changed_png);
    let (entries, thumb_bytes) = thumb_cache_stats();
    assert!(entries <= MAX_THUMB_CACHE_ENTRIES);
    assert!(thumb_bytes <= MAX_THUMB_CACHE_BYTES);
}

#[test]
fn explicit_decode_budget_and_cache_budgets_are_enforced() {
    let mut budget = Budget::default();
    budget
        .charge_decode_pixels(MAX_CAPTURE_DECODE_PIXELS)
        .expect("exact budget is allowed");
    let err = budget
        .charge_decode_pixels(1)
        .expect_err("one pixel over the decode budget must fail explicitly")
        .to_string();
    assert!(
        err.contains("decode work limit") && err.contains("select a smaller area"),
        "helpful explicit budget error, got: {err}"
    );

    let cancelled = Budget::with_cancel_check(Box::new(|| true));
    let err = cancelled.check_cancel().expect_err("cancel check fires");
    assert!(err.to_string().contains("cancelled"));
    let allowed = Budget::with_cancel_check(Box::new(|| false));
    allowed
        .check_cancel()
        .expect("false predicate allows progress");

    // The bounded cache evicts LRU entries under entry and byte budgets when
    // entries are not protected by the current render.
    let mut cache = GlobalThumbCache::new();
    for index in 0..(MAX_THUMB_CACHE_ENTRIES + 7) {
        cache.insert(
            (index, 8),
            [index as u8; 32],
            Arc::new(Thumb {
                width: 1,
                height: 1,
                rgba: vec![0; 4 * 1024],
            }),
            |_| false,
        );
    }
    assert_eq!(cache.entries.len(), MAX_THUMB_CACHE_ENTRIES);
    assert!(cache.thumb_bytes <= MAX_THUMB_CACHE_BYTES);
    assert!(!cache.entries.contains_key(&(0, 8)));
    assert!(cache.entries.contains_key(&(7, 8)));

    // A full cache whose entries are all protected by the current render must
    // keep every one of them and skip caching the scan overflow item instead
    // of evicting reused thumbnails and cascading misses on the next render.
    cache.clear();
    for index in 0..MAX_THUMB_CACHE_ENTRIES {
        cache.insert(
            (index, 8),
            [index as u8; 32],
            Arc::new(Thumb {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            }),
            |_| false,
        );
    }
    let protected: std::collections::HashSet<(usize, usize)> =
        cache.entries.keys().copied().collect();
    cache.insert(
        (MAX_THUMB_CACHE_ENTRIES, 8),
        [7u8; 32],
        Arc::new(Thumb {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        }),
        |key| protected.contains(key),
    );
    assert_eq!(cache.entries.len(), MAX_THUMB_CACHE_ENTRIES);
    assert!(!cache.entries.contains_key(&(MAX_THUMB_CACHE_ENTRIES, 8)));
    assert!(protected.iter().all(|key| cache.entries.contains_key(key)));

    // Byte-budget rejection when protected entries occupy all room likewise
    // leaves the protected set untouched.
    let mut byte_cache = GlobalThumbCache::new();
    let big = MAX_THUMB_CACHE_BYTES / 2;
    for index in 0..2usize {
        byte_cache.insert(
            (index, big),
            [index as u8; 32],
            Arc::new(Thumb {
                width: 1,
                height: 1,
                rgba: vec![0; big],
            }),
            |_| false,
        );
    }
    assert_eq!(byte_cache.entries.len(), 2);
    assert_eq!(byte_cache.thumb_bytes, MAX_THUMB_CACHE_BYTES);
    let big_protected: std::collections::HashSet<(usize, usize)> =
        byte_cache.entries.keys().copied().collect();
    byte_cache.insert(
        (9, big),
        [9u8; 32],
        Arc::new(Thumb {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        }),
        |key| big_protected.contains(key),
    );
    assert_eq!(byte_cache.entries.len(), 2);
    assert_eq!(byte_cache.thumb_bytes, MAX_THUMB_CACHE_BYTES);
    assert!(!byte_cache.entries.contains_key(&(9, big)));
}

#[test]
fn cache_identity_rejects_recycled_address_with_different_bytes_and_retains_no_source() {
    let mut cache = GlobalThumbCache::new();
    let key = (0x1234usize, 32usize);
    let thumb = |value: u8| {
        Arc::new(Thumb {
            width: 1,
            height: 1,
            rgba: vec![value; 4],
        })
    };
    cache.insert(key, [1u8; 32], thumb(11), |_| false);
    assert_eq!(cache.get(key, &[1u8; 32]).unwrap().rgba[0], 11);
    assert!(cache.get(key, &[2u8; 32]).is_none());
    cache.insert(key, [2u8; 32], thumb(22), |_| false);
    assert_eq!(cache.entries.len(), 1);
    assert_eq!(cache.get(key, &[2u8; 32]).unwrap().rgba[0], 22);
    assert!(cache.get(key, &[1u8; 32]).is_none());

    // The cache entry holds no reference to the source allocation, so closing
    // the document frees even an 18 MiB payload immediately.
    let source: Arc<[u8]> = Arc::from(vec![0u8; 18 * 1024 * 1024].into_boxed_slice());
    let weak = Arc::downgrade(&source);
    cache.insert((0xbeef, source.len()), [3u8; 32], thumb(33), |_| false);
    drop(source);
    assert!(
        weak.upgrade().is_none(),
        "thumbnail cache must not pin large source media via weak/strong heap references"
    );
    assert!(cache.entries.contains_key(&(0xbeef, 18 * 1024 * 1024)));
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (index, slot) in table.iter_mut().enumerate() {
        let mut value = index as u32;
        for _ in 0..8 {
            value = if value & 1 != 0 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
        }
        *slot = value;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc = table[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

fn encode_padded_rgb_png(width: u32, height: u32, color: [u8; 3], target_len: usize) -> Vec<u8> {
    let base = encode_rgb_png(width, height, color);
    assert!(base.len() + 12 <= target_len, "base PNG too large to pad");
    assert!(base.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]));
    let data_len = target_len - base.len() - 12;
    assert!(u32::try_from(data_len).is_ok());
    let chunk_type = b"aErO";
    let mut crc_input = Vec::with_capacity(4 + data_len);
    crc_input.extend_from_slice(chunk_type);
    crc_input.resize(4 + data_len, 0);
    let crc = crc32(&crc_input);
    let mut out = Vec::with_capacity(target_len);
    out.extend_from_slice(&base[..base.len() - 12]);
    out.extend_from_slice(&(data_len as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.resize(out.len() + data_len, 0);
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&base[base.len() - 12..]);
    assert_eq!(out.len(), target_len);
    out
}

#[test]
fn four_40mp_18mib_sources_render_cold_within_160mp_and_reuse_warm_without_omission() {
    let _cache_guard = lock_thumb_cache_tests();
    // Four 40 MP PNGs at the 18 MiB source size exercise the old 64 MiB
    // weak-source ceiling (4 × 18 MiB = 72 MiB) without any source-byte cache
    // cap or weak-allocation pinning. Cold decoding is exactly 160 MP
    // (MAX_CAPTURE_DECODE_PIXELS); the warm render must reuse all four
    // thumbnails with zero decode work and identical pixels.
    let source_len = 18 * 1024 * 1024;
    let mut graph = Graph::new();
    let colors = [[220, 30, 30], [30, 200, 60], [40, 80, 230], [230, 190, 30]];
    for (index, color) in colors.into_iter().enumerate() {
        let x = (index % 2) as f32 * 260.0 + 20.0;
        let y = (index / 2) as f32 * 160.0 + 20.0;
        let node = add_node(&mut graph, "", "", x, y);
        let png = encode_padded_rgb_png(8_000, 5_000, color, source_len);
        assert_eq!(png.len(), source_len);
        let attached = graph
            .attach_image_bytes(node, Some(format!("large-{index}.png")), &png)
            .unwrap();
        assert_eq!(attached.image_id.to_string().len(), 36);
        assert_eq!(
            graph.images()[index].width * graph.images()[index].height,
            40_000_000
        );
    }
    assert_eq!(graph.image_count(), 4);
    assert_eq!(MAX_CAPTURE_DECODE_PIXELS, 4 * MAX_IMAGE_PIXELS);

    let reg = region(0.0, 0.0, 540.0, 320.0);
    reset_thumb_cache();
    reset_thumb_decode_attempts();
    let cold = render_region_at_zoom(&graph, reg, 1.0)
        .expect("four uncached 40 MP images fit the exact 160 MP cold decode budget");
    assert_eq!(thumb_decode_attempts(), 4);
    let cold_img = decode_rgba(&cold);
    for color in colors {
        let threshold = |pixel: &image::Rgba<u8>| {
            let c = pixel.0;
            if color[0] > 180 {
                c[0] > 140 && c[1] < 130 && c[2] < 130
            } else if color[1] > 150 {
                c[1] > 130 && c[0] < 130
            } else if color[2] > 180 {
                c[2] > 150 && c[0] < 130 && c[1] < 150
            } else {
                c[0] > 150 && c[1] > 130 && c[2] < 120
            }
        };
        assert!(
            cold_img.pixels().any(threshold),
            "all four thumbnails must be drawn, missing color {color:?}"
        );
    }
    let (entries, thumb_bytes) = thumb_cache_stats();
    assert_eq!(entries, 4);
    assert!(entries <= MAX_THUMB_CACHE_ENTRIES);
    assert!(thumb_bytes <= MAX_THUMB_CACHE_BYTES);

    reset_thumb_decode_attempts();
    let warm = render_region_at_zoom(&graph, reg, 1.0)
        .expect("warm repeat of cached 40 MP images must not consume decode work");
    assert_eq!(
        thumb_decode_attempts(),
        0,
        "warm 160 MP render reuses all four cached thumbnails"
    );
    assert_eq!(warm, cold, "warm cache rendering is pixel-identical");
}

#[test]
fn wide_25000x500_image_within_graph_pixel_cap_renders() {
    let _cache_guard = lock_thumb_cache_tests();
    let mut graph = Graph::new();
    let node = add_node(&mut graph, "WIDE", "body", 40.0, 30.0);
    let image = encode_rgb_png(25_000, 500, [20, 220, 80]);
    graph
        .attach_image_bytes(node, Some("wide-25000x500.png".into()), &image)
        .expect("25k x 500 = 12.5 MP is within the graph 40 MP limit");

    reset_thumb_decode_attempts();
    let reg = region(20.0, 10.0, 300.0, 180.0);
    let png = render_region_at_zoom(&graph, reg, 1.0)
        .expect("width > 20000 must not be rejected as a placeholder");
    assert_eq!(thumb_decode_attempts(), 1);
    let img = decode_rgba(&png);
    let centre = img.get_pixel(444, 162).0;
    assert!(
        centre[1] > 140 && centre[0] < 120,
        "wide image thumbnail rendered its green pixels, got {centre:?}"
    );
}

#[test]
fn far_wires_are_culled_before_sampling_after_one_node_index_build() {
    let reg = region(0.0, 0.0, 120.0, 120.0);
    let empty = crate::capture::render_region(&Graph::new(), reg).unwrap();

    let mut far = Graph::new();
    let mut previous = add_node(&mut far, "Far", "far", 8000.0, 8000.0);
    for index in 1..300usize {
        let current = add_node(
            &mut far,
            "Far",
            "far",
            8000.0 + (index % 40) as f32 * 320.0,
            8000.0 + (index / 40) as f32 * 180.0,
        );
        far.connect(previous, current).unwrap();
        previous = current;
    }
    assert_eq!(far.edge_count(), 299);
    reset_wire_sample_attempts();
    let far_png = crate::capture::render_region(&far, reg).unwrap();
    assert_eq!(
        wire_sample_attempts(),
        0,
        "all far wires are rejected by conservative control bounds before sampling"
    );
    assert_eq!(far_png, empty, "far wires cannot leak into the crop");

    let mut near = Graph::new();
    let a = add_node(&mut near, "A", "source", -300.0, 0.0);
    let b = add_node(&mut near, "B", "target", 250.0, 0.0);
    near.connect(a, b).unwrap();
    reset_wire_sample_attempts();
    let near_png = crate::capture::render_region(&near, region(-10.0, 40.0, 80.0, 92.0)).unwrap();
    assert!(
        wire_sample_attempts() > 0,
        "near wire is sampled and rendered"
    );
    assert_ne!(
        near_png,
        crate::capture::render_region(&Graph::new(), region(-10.0, 40.0, 80.0, 92.0)).unwrap()
    );
}

fn reference_preview_text(body: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for raw in body.lines() {
        let mut line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            line = rest.trim_start();
        }
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            parts.push(collapsed);
        }
    }
    parts.join(" · ")
}

#[test]
fn streaming_preview_and_ellipsis_match_gpui_model_behavior() {
    let cases = [
        "",
        "   \n\n\t",
        "- Keep it small\n- Stay deterministic",
        "* One\n\n  Two   with   spaces \n- Three",
        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu",
        "Unicode héllo wörld — emoji 🧪 mixed\n- bullet with averyveryverylongwordwithoutspaces",
        "averyveryveryveryverylongsinglewordwithoutanywhitespaceatall",
    ];
    for body in cases {
        let (lines, empty) = wrap_preview(body, 18, 2);
        let reference_text = reference_preview_text(body);
        let expected_empty = reference_text.is_empty();
        let expected = if expected_empty {
            wrap_chars(PREVIEW_PLACEHOLDER, 18, 2)
        } else {
            wrap_chars(&reference_text, 18, 2)
        };
        assert_eq!(empty, expected_empty, "empty flag for {body:?}");
        assert_eq!(lines, expected, "preview lines for {body:?}");
    }

    // Huge trailing body text is equivalent to the GPUI token stream while
    // requiring only the displayed prefix.
    let mut huge = String::from("- Short first line\n- Second line ");
    huge.push_str(&"word ".repeat(200_000));
    let reference = reference_preview_text(&huge);
    let (lines, empty) = wrap_preview(&huge, 24, 2);
    assert!(!empty);
    assert_eq!(lines, wrap_chars(&reference, 24, 2));

    // Detail titles use measured fitting in text::fit_text instead of a
    // character budget, so wide/unicode glyphs and huge titles still fit.
    for (text, max_w, wants_ellipsis) in [
        ("short", 200.0_f32, false),
        ("WWWWWWWWWWWWWWWWWWWW", 60.0, true),
        ("界界界界界界界界界界", 60.0, true),
        ("héllo wörld", 60.0, true),
    ] {
        let fitted = text::fit_text(text, 13.0, true, max_w);
        assert!(
            text::measure(&fitted, 13.0, true) <= max_w + 0.05,
            "{fitted:?} must fit within {max_w}px"
        );
        assert_eq!(fitted.ends_with('…'), wants_ellipsis, "{fitted:?}");
    }
    let huge = "T".repeat(2_000_000);
    let fitted = text::fit_text(&huge, 13.0, true, 40.0);
    assert!(fitted.ends_with('…'));
    assert!(text::measure(&fitted, 13.0, true) <= 40.05);

    // Inline normalization never lets controls introduce a second card line.
    assert!(matches!(clean_inline("plain"), Cow::Borrowed("plain")));
    assert_eq!(clean_inline("a\nb\rz\u{2028}q"), "a b z q");
    assert_eq!(clean_inline("héllo 🧪 界"), "héllo 🧪 界");

    // Body stats count Unicode scalar values like chars(), not bytes.
    for body in ["", "abc", "héllo\n\n wörld 🧪", "a\n b\n"] {
        let (lines, chars) = body_stats(body);
        assert_eq!(chars, body.chars().count(), "chars for {body:?}");
        assert_eq!(
            lines,
            body.lines().filter(|line| !line.trim().is_empty()).count(),
            "lines for {body:?}"
        );
    }
}
