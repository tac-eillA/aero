use std::fs;
use std::io::Cursor;
use std::time::{Duration, Instant};

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

use super::budget;
use super::{
    Graph, InkPoint, MAX_BODY_BYTES, MAX_GRAPH_FILE_BYTES, NodeEdit, NodeKind, Stroke,
    ValidatedImage,
};

fn png_bytes(seed: u8) -> Vec<u8> {
    let mut image = RgbImage::new(2, 2);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        *pixel = Rgb([
            seed.wrapping_add(x as u8 * 31),
            seed.wrapping_add(y as u8 * 57),
            seed.wrapping_add(11),
        ]);
    }
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image)
        .write_to(&mut out, ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn tiny_stroke() -> Stroke {
    Stroke {
        points: vec![InkPoint {
            x: 0.0,
            y: 0.0,
            pressure: 1.0,
        }],
        color: 0x112233,
        width: 2.0,
    }
}

#[test]
fn size_accounting_matches_serde_json_for_escaped_fields_images_and_ink() {
    for sample in [
        "",
        "plain ascii",
        "\"quoted\" \\ slash",
        "line\nfeed\ttab\rreturn",
        "\u{8}\u{c}\u{0}\u{1f}",
        "non-ascii: café 😀",
        "slash/not-escaped",
    ] {
        assert_eq!(
            budget::json_string_len(sample),
            serde_json::to_string(sample).unwrap().len(),
            "string escaping length for {sample:?}"
        );
    }

    let mut graph = Graph::new();
    let first = graph
        .add_node(
            NodeKind::Function,
            "Title \"quoted\" \\ slash\nline\ttab\u{1}",
            "Body \u{0}\u{1f} emoji 😀 \"quotes\" \\ slash",
            -12.345678,
            0.000001,
        )
        .unwrap();
    let second = graph
        .add_node(NodeKind::Note, "", "café", 1e-7, -0.0)
        .unwrap();
    graph.connect(first, second).unwrap();
    graph
        .set_build_instruction(Some("Instr \"x\"\n\\ \u{2}".to_string()))
        .unwrap();

    let png = png_bytes(1);
    let attached = graph
        .attach_image_bytes(first, Some("diagram.png".into()), &png)
        .unwrap();
    let prepared = ValidatedImage::prepare(&png).unwrap();
    graph
        .attach_validated_image(second, Some("diagram.png".into()), &prepared)
        .unwrap();
    graph
        .add_stroke(Stroke {
            points: vec![
                InkPoint {
                    x: 123_456.79,
                    y: -0.000_123_456_79,
                    pressure: 0.333_333_34,
                },
                InkPoint {
                    x: -0.0,
                    y: 1.0e-7,
                    pressure: 1.0,
                },
            ],
            color: 0x123_456,
            width: 12.5,
        })
        .unwrap();
    graph
        .edit_node(
            first,
            NodeEdit {
                kind: Some(NodeKind::System),
                ..NodeEdit::default()
            },
        )
        .unwrap();

    let compact = serde_json::to_string(&graph).unwrap();
    let compact_len = compact.len() + 1;
    let pretty_len = serde_json::to_string_pretty(&graph).unwrap().len() + 1;

    assert_eq!(graph.encoded_len, compact_len);
    assert_eq!(budget::graph_encoded_len(&graph), compact_len);
    assert_eq!(
        compact_len + budget::pretty_overhead(&graph),
        pretty_len,
        "pretty overhead must match serde_json::to_string_pretty"
    );

    let json = graph.to_json().unwrap();
    assert_eq!(json, serde_json::to_string_pretty(&graph).unwrap() + "\n");
    assert_eq!(Graph::from_json(&json).unwrap(), graph);
    assert_eq!(
        graph.image(attached.image_id).unwrap().bytes(),
        png.as_slice()
    );
}

#[test]
fn compact_fallback_is_bounded_exact_and_schema_identical() {
    let mut graph = Graph::new();
    let node = graph
        .add_node(
            NodeKind::Function,
            "Escaped \"title\"",
            "Body\nwith\tchars",
            0.0,
            0.0,
        )
        .unwrap();
    graph
        .attach_image_bytes(node, Some("small.png".into()), &png_bytes(7))
        .unwrap();
    graph.add_stroke(tiny_stroke()).unwrap();

    let compact = serde_json::to_string(&graph).unwrap() + "\n";
    let pretty = serde_json::to_string_pretty(&graph).unwrap() + "\n";
    let compact_len = budget::graph_encoded_len(&graph);
    let pretty_len = compact_len + budget::pretty_overhead(&graph);
    assert_eq!(compact.len(), compact_len);
    assert_eq!(pretty.len(), pretty_len);
    assert!(pretty_len > compact_len);

    // Pretty fits: pretty output is unchanged.
    assert_eq!(
        budget::serialize_graph_json(&graph, pretty_len).unwrap(),
        pretty
    );

    // Pretty would exceed a tight limit, compact fits exactly: emit compact.
    let compact_only_limit = pretty_len - 1;
    assert!(compact_only_limit >= compact_len);
    assert_eq!(
        budget::serialize_graph_json(&graph, compact_only_limit).unwrap(),
        compact
    );
    assert_eq!(
        budget::serialize_graph_json(&graph, compact_len).unwrap(),
        compact
    );
    assert_eq!(Graph::from_json(&compact).unwrap(), graph);

    // One byte below the compact size fails clearly without emitting JSON.
    let err = budget::serialize_graph_json(&graph, compact_len - 1)
        .unwrap_err()
        .to_string();
    assert!(err.contains("graph file limit"), "{err}");
    assert!(err.contains("remove content or images"), "{err}");
}

#[test]
fn normal_edit_hot_path_is_incremental_and_keeps_cache_exact() {
    let mut graph = Graph::new();
    let body = "b".repeat(MAX_BODY_BYTES);
    let id = graph
        .add_node(NodeKind::Function, "Title", body, 0.0, 0.0)
        .unwrap();
    let other = graph
        .add_node(NodeKind::Note, "Other", "body", 10.0, 10.0)
        .unwrap();
    graph.connect(id, other).unwrap();
    graph.add_stroke(tiny_stroke()).unwrap();

    let started = Instant::now();
    for step in 0..2_000 {
        let x = step as f32 * 0.75 - 300.0;
        graph
            .edit_node(
                id,
                NodeEdit {
                    x: Some(x),
                    y: Some(-x * 0.5),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "2000 coordinate drags took {elapsed:?}; the edit hot path must not serialize the graph"
    );
    assert_eq!(graph.encoded_len, budget::graph_encoded_len(&graph));

    graph
        .edit_node(
            id,
            NodeEdit {
                kind: Some(NodeKind::System),
                title: Some("New \"title\"\nwith\u{1}control".to_string()),
                body: Some("Body \\ with \u{1} control ".repeat(100)),
                ..NodeEdit::default()
            },
        )
        .unwrap();
    assert_eq!(graph.encoded_len, budget::graph_encoded_len(&graph));

    let json = graph.to_json().unwrap();
    assert_eq!(Graph::from_json(&json).unwrap(), graph);

    // Detach/clear/remove updates shrink the cached size exactly.
    graph.clear_strokes();
    assert_eq!(graph.encoded_len, budget::graph_encoded_len(&graph));
    graph.disconnect(graph.edges()[0].id).unwrap();
    assert_eq!(graph.encoded_len, budget::graph_encoded_len(&graph));

    let attached = graph
        .attach_image_bytes(other, Some("extra.png".into()), &png_bytes(9))
        .unwrap();
    graph.add_stroke(tiny_stroke()).unwrap();
    graph.connect(other, id).unwrap();
    assert_eq!(graph.encoded_len, budget::graph_encoded_len(&graph));
    graph
        .replace_strokes(vec![
            tiny_stroke(),
            Stroke {
                points: vec![
                    InkPoint {
                        x: 5.5,
                        y: -3.25,
                        pressure: 0.5,
                    },
                    InkPoint {
                        x: 8.0,
                        y: 1.0,
                        pressure: 1.0,
                    },
                ],
                color: 0xAB_CDEF,
                width: 4.0,
            },
        ])
        .unwrap();
    assert_eq!(graph.encoded_len, budget::graph_encoded_len(&graph));
    graph.remove_node(other).unwrap();
    assert!(graph.image(attached.image_id).is_none());
    assert_eq!(graph.edge_count(), 0);
    assert_eq!(graph.encoded_len, budget::graph_encoded_len(&graph));
}

#[test]
fn near_limit_graph_is_compact_saveable_and_mutations_fail_atomically() {
    let png = png_bytes(3);
    let other_png = png_bytes(99);
    let mut graph = Graph::new();
    let body = "z".repeat(MAX_BODY_BYTES);
    let mut ids = Vec::with_capacity(127);
    for index in 0..127 {
        let id = graph
            .add_node(
                NodeKind::Function,
                format!("N{index}"),
                body.clone(),
                index as f32,
                0.0,
            )
            .unwrap();
        ids.push(id);
    }
    drop(body);
    let tail = graph
        .add_node(NodeKind::Function, "Tail", "", 0.0, 0.0)
        .unwrap();
    let attached = graph
        .attach_image_bytes(ids[0], Some("pix.png".into()), &png)
        .unwrap();

    let headroom = MAX_GRAPH_FILE_BYTES
        .checked_sub(graph.encoded_len)
        .expect("initial graph fits");
    assert!(
        headroom > 0 && headroom <= MAX_BODY_BYTES,
        "headroom {headroom} must fit one remaining node body"
    );
    graph
        .edit_node(
            tail,
            NodeEdit {
                body: Some("z".repeat(headroom)),
                ..NodeEdit::default()
            },
        )
        .unwrap();
    let compact_len = MAX_GRAPH_FILE_BYTES;
    assert_eq!(graph.encoded_len, compact_len);
    assert_eq!(budget::graph_encoded_len(&graph), compact_len);

    // Pretty output is over the limit, compact output fits exactly.
    let pretty_len = compact_len + budget::pretty_overhead(&graph);
    assert!(pretty_len > MAX_GRAPH_FILE_BYTES);
    let json = graph.to_json().unwrap();
    assert_eq!(json.len(), compact_len);
    assert!(
        json.starts_with("{\"version\":1,\"nodes\":["),
        "near-limit graph must use compact fallback"
    );
    assert!(json.ends_with("}\n"));
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("near.json");
    graph.save_to_path(&path).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len() as usize, compact_len);
    drop(json);

    // Validation recomputes exact size, so a graph that somehow grows past the
    // limit without going through a mutation is still rejected on load/save.
    graph.nodes[0].title.push('x');
    let err = graph.validate().unwrap_err().to_string();
    assert!(err.contains("graph file limit"), "{err}");
    graph.nodes[0].title.pop();

    let before_node = graph.node(tail).unwrap().clone();
    let assert_unchanged = |graph: &Graph, before: &super::Node| {
        assert_eq!(graph.node(tail).unwrap(), before);
        assert_eq!(graph.encoded_len, compact_len);
        assert_eq!(budget::graph_encoded_len(graph), compact_len);
    };

    // Escaped body expansion fails atomically.
    let mut escaped = before_node.body.clone();
    escaped.replace_range(0..1, "\u{1}");
    let err = graph
        .edit_node(
            tail,
            NodeEdit {
                body: Some(escaped),
                ..NodeEdit::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("graph JSON would be") && err.contains("graph file limit"),
        "{err}"
    );
    assert_unchanged(&graph, &before_node);

    // Escaped title expansion fails atomically.
    assert!(
        graph
            .edit_node(
                tail,
                NodeEdit {
                    title: Some("\u{1}".to_string()),
                    ..NodeEdit::default()
                },
            )
            .is_err()
    );
    assert_unchanged(&graph, &before_node);

    // Moving to a coordinate with a longer JSON representation fails atomically.
    assert!(
        graph
            .edit_node(
                tail,
                NodeEdit {
                    x: Some(123_456.79),
                    ..NodeEdit::default()
                },
            )
            .is_err()
    );
    assert_unchanged(&graph, &before_node);

    // Instruction, node, edge, ink, and new image growth all fail atomically.
    assert!(graph.set_build_instruction(Some("x".to_string())).is_err());
    assert_eq!(graph.build_instruction(), None);
    assert!(graph.add_node(NodeKind::Note, "n", "b", 0.0, 0.0).is_err());
    assert_eq!(graph.node_count(), 128);
    assert!(graph.connect(tail, ids[0]).is_err());
    assert_eq!(graph.edge_count(), 0);
    assert!(graph.add_stroke(tiny_stroke()).is_err());
    assert!(graph.strokes().is_empty());
    assert!(
        graph
            .attach_image_bytes(tail, Some("other.png".into()), &other_png)
            .is_err()
    );
    assert_eq!(graph.image_count(), 1);
    assert!(graph.node(tail).unwrap().image_ids.is_empty());
    assert_unchanged(&graph, &before_node);

    // Repeated attachment of the same bytes to the already-attached node is a
    // no-op that succeeds; attaching it to a new node needs bytes and fails.
    let repeat = graph
        .attach_image_bytes(ids[0], Some("pix.png".into()), &png)
        .unwrap();
    assert!(repeat.deduplicated() && repeat.already_attached());
    assert_unchanged(&graph, &before_node);
    let err = graph
        .attach_image_bytes(tail, Some("pix.png".into()), &png)
        .unwrap_err()
        .to_string();
    assert!(err.contains("graph JSON would be"), "{err}");
    assert_unchanged(&graph, &before_node);

    // Detach releases the id and last image reference; re-attaching the same
    // image to another node has the same serialized size and fits exactly.
    graph.detach_image(ids[0], attached.image_id).unwrap();
    assert_eq!(graph.image_count(), 0);
    assert_eq!(budget::graph_encoded_len(&graph), graph.encoded_len);
    let reattached = graph
        .attach_image_bytes(tail, Some("pix.png".into()), &png)
        .unwrap();
    assert!(reattached.added_to_store && reattached.added_to_node);
    assert_eq!(graph.encoded_len, compact_len);
    assert_eq!(budget::graph_encoded_len(&graph), compact_len);

    // A second reference to the stored image still costs its id and fails.
    let err = graph
        .attach_image_bytes(ids[0], Some("pix.png".into()), &png)
        .unwrap_err()
        .to_string();
    assert!(err.contains("graph JSON would be"), "{err}");

    // Shrinking edits succeed and restoring exact size fits again.
    graph
        .edit_node(
            tail,
            NodeEdit {
                title: Some("T".to_string()),
                ..NodeEdit::default()
            },
        )
        .unwrap();
    assert!(graph.encoded_len < compact_len);
    assert_eq!(budget::graph_encoded_len(&graph), graph.encoded_len);
    graph
        .edit_node(
            tail,
            NodeEdit {
                title: Some("Tail".to_string()),
                ..NodeEdit::default()
            },
        )
        .unwrap();
    assert_eq!(graph.encoded_len, compact_len);
    assert_eq!(budget::graph_encoded_len(&graph), compact_len);

    // Removing a node frees room for ink again, with exact accounting.
    graph.remove_node(ids[126]).unwrap();
    assert_eq!(budget::graph_encoded_len(&graph), graph.encoded_len);
    graph.add_stroke(tiny_stroke()).unwrap();
    assert_eq!(budget::graph_encoded_len(&graph), graph.encoded_len);

    // Proposal merge appends fresh nodes through the same checked path and
    // fails cleanly without returning an unsaveable merged graph.
    let mut proposed = Graph::new();
    proposed
        .add_node(
            NodeKind::Function,
            "Proposed one",
            "p".repeat(MAX_BODY_BYTES),
            0.0,
            0.0,
        )
        .unwrap();
    proposed
        .add_node(
            NodeKind::Note,
            "Proposed two",
            "p".repeat(MAX_BODY_BYTES),
            0.0,
            100.0,
        )
        .unwrap();
    let err = crate::proposal::merge(&graph, &proposed)
        .unwrap_err()
        .to_string();
    assert!(err.contains("graph file limit"), "{err}");
}
