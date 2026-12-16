//! Exact compact-JSON size accounting for [`super::Graph`].
//!
//! Every accepted graph must fit in the 128 MiB graph file limit when saved.
//! Pretty-printed JSON is larger than compact JSON because of indentation and
//! newlines, so capacity is always accounted in the canonical compact form
//! (including the trailing newline), and [`super::Graph::to_json`] falls back
//! to compact JSON when the pretty form would exceed the limit.
//!
//! The accounting mirrors `serde_json`'s compact representation exactly:
//! struct field order, JSON string escaping, base64 length, integer digits, and
//! `serde_json`'s float formatting. Mutations update a cached running length
//! from only the changed component, which keeps drag and keystroke edits O(1)
//! in the rest of the graph. Validation and serialization recompute the exact
//! length from the graph so a near-limit graph cannot slip past the limit.

use std::io;

use anyhow::{Result, anyhow, bail};

use super::{
    Edge, Graph, ImageId, ImageMediaType, MAX_GRAPH_FILE_BYTES, Node, NodeEdit, NodeId, NodeKind,
    StoredImage, Stroke,
};

/// Serialized length of a hyphenated, lowercase UUID string including quotes.
pub(super) const UUID_JSON_LEN: usize = 38;

/// Serialized size of one JSON string, including its surrounding quotes.
///
/// Mirrors `serde_json`'s escaping table: quote, backslash, backspace, form
/// feed, newline, carriage return, and tab use two-byte escapes; the remaining
/// ASCII control bytes use six-byte `\u00xx` escapes; all other bytes
/// (including non-ASCII UTF-8) are emitted verbatim.
pub(super) fn json_string_len(value: &str) -> usize {
    let mut len = 2;
    for &byte in value.as_bytes() {
        len += match byte {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
    }
    len
}

struct ByteCounter(usize);

impl io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serialized length of one `f32` exactly as `serde_json` writes it.
pub(super) fn json_f32_len(value: f32) -> usize {
    let mut counter = ByteCounter(0);
    // Serializing a primitive into the counter cannot fail and performs no
    // heap allocation beyond serde_json's stack float formatter.
    serde_json::to_writer(&mut counter, &value)
        .expect("serializing a finite f32 into a byte counter cannot fail");
    counter.0
}

fn decimal_len_u32(value: u32) -> usize {
    let mut digits = 1usize;
    let mut value = value;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

fn kind_json_len(kind: NodeKind) -> usize {
    2 + match kind {
        NodeKind::Function => "function".len(),
        NodeKind::System => "system".len(),
        NodeKind::Note => "note".len(),
    }
}

fn media_type_json_len(media_type: ImageMediaType) -> usize {
    2 + match media_type {
        ImageMediaType::Png => "png".len(),
        ImageMediaType::Jpeg => "jpeg".len(),
        ImageMediaType::WebP => "webp".len(),
    }
}

fn base64_len(byte_len: usize) -> usize {
    byte_len.div_ceil(3).saturating_mul(4)
}

/// Serialized size of one node, allowing prospective edited fields.
#[allow(clippy::too_many_arguments)]
pub(super) fn node_fields_len(
    _id: NodeId,
    kind: NodeKind,
    title: &str,
    body: &str,
    x: f32,
    y: f32,
    image_ids: &[ImageId],
) -> usize {
    let mut len = 1; // {
    len += "\"id\":".len() + UUID_JSON_LEN;
    len += ",\"kind\":".len() + kind_json_len(kind);
    len += ",\"title\":".len() + json_string_len(title);
    len += ",\"body\":".len() + json_string_len(body);
    len += ",\"x\":".len() + json_f32_len(x);
    len += ",\"y\":".len() + json_f32_len(y);
    len += ",\"image_ids\":[".len();
    for (index, _image_id) in image_ids.iter().enumerate() {
        if index > 0 {
            len += 1;
        }
        len += UUID_JSON_LEN;
    }
    len += 2; // ]}
    len
}

pub(super) fn node_len(node: &Node) -> usize {
    node_fields_len(
        node.id,
        node.kind,
        &node.title,
        &node.body,
        node.x,
        node.y,
        &node.image_ids,
    )
}

pub(super) fn edge_len(_edge: &Edge) -> usize {
    let mut len = 1; // {
    len += "\"id\":".len() + UUID_JSON_LEN;
    len += ",\"from\":".len() + UUID_JSON_LEN;
    len += ",\"to\":".len() + UUID_JSON_LEN;
    len += 1; // }
    len
}

#[allow(clippy::too_many_arguments)]
pub(super) fn stored_image_fields_len(
    _id: ImageId,
    file_name: Option<&str>,
    media_type: ImageMediaType,
    width: u32,
    height: u32,
    data_len: usize,
) -> usize {
    let mut len = 1; // {
    len += "\"id\":".len() + UUID_JSON_LEN;
    len += ",\"file_name\":".len()
        + match file_name {
            Some(name) => json_string_len(name),
            None => "null".len(),
        };
    len += ",\"media_type\":".len() + media_type_json_len(media_type);
    len += ",\"width\":".len() + decimal_len_u32(width);
    len += ",\"height\":".len() + decimal_len_u32(height);
    len += ",\"data\":".len() + 2 + base64_len(data_len);
    len += 1; // }
    len
}

pub(super) fn stored_image_len(image: &StoredImage) -> usize {
    stored_image_fields_len(
        image.id,
        image.file_name.as_deref(),
        image.media_type,
        image.width,
        image.height,
        image.data.len(),
    )
}

fn point_len(point: &super::InkPoint) -> usize {
    let mut len = 1; // {
    len += "\"x\":".len() + json_f32_len(point.x);
    len += ",\"y\":".len() + json_f32_len(point.y);
    len += ",\"pressure\":".len() + json_f32_len(point.pressure);
    len += 1; // }
    len
}

pub(super) fn stroke_len(stroke: &Stroke) -> usize {
    let mut len = 1; // {
    len += "\"points\":[".len();
    for (index, point) in stroke.points.iter().enumerate() {
        if index > 0 {
            len += 1;
        }
        len += point_len(point);
    }
    len += 1; // ]
    len += ",\"color\":".len() + decimal_len_u32(stroke.color);
    len += ",\"width\":".len() + json_f32_len(stroke.width);
    len += 1; // }
    len
}

/// Contribution of the optional `build_instruction` field to the root object,
/// including the leading comma and field name.
pub(super) fn build_instruction_field_len(instruction: &str) -> usize {
    ",\"build_instruction\":".len() + json_string_len(instruction)
}

/// Contribution of the optional `strokes` field to the root object, including
/// the leading comma and field name when non-empty. Empty strokes are omitted
/// from JSON.
pub(super) fn strokes_field_len(strokes: &[Stroke]) -> usize {
    if strokes.is_empty() {
        return 0;
    }
    let mut len = ",\"strokes\":[".len();
    for (index, stroke) in strokes.iter().enumerate() {
        if index > 0 {
            len += 1;
        }
        len += stroke_len(stroke);
    }
    len += 1; // ]
    len
}

/// Exact compact serialized length of the graph, including the trailing
/// newline appended by [`super::Graph::to_json`].
pub(super) fn graph_encoded_len(graph: &Graph) -> usize {
    let mut len = 1; // {
    len += "\"version\":".len() + decimal_len_u32(graph.version);
    if let Some(instruction) = &graph.build_instruction {
        len += ",\"build_instruction\":".len() + json_string_len(instruction);
    }
    len += ",\"nodes\":[".len();
    for (index, node) in graph.nodes.iter().enumerate() {
        if index > 0 {
            len += 1;
        }
        len += node_len(node);
    }
    len += "],\"edges\":[".len();
    for (index, edge) in graph.edges.iter().enumerate() {
        if index > 0 {
            len += 1;
        }
        len += edge_len(edge);
    }
    len += "],\"images\":[".len();
    for (index, image) in graph.images.iter().enumerate() {
        if index > 0 {
            len += 1;
        }
        len += stored_image_len(image);
    }
    len += "]".len();
    len += strokes_field_len(graph.strokes.as_slice());
    len += 1; // }
    len += 1; // trailing newline
    len
}

fn array_pretty_overhead(level: usize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    // One newline before each item and one before the closing bracket, two
    // spaces of indentation per nesting level for each item and the closer.
    (len + 1) + 2 * (level + 1) * len + 2 * level
}

fn object_pretty_overhead(level: usize, fields: usize) -> usize {
    if fields == 0 {
        return 0;
    }
    // One newline before each key and one before the closing brace, two spaces
    // of indentation per nesting level for each key, one space after each
    // colon, and the closer's indentation.
    (fields + 1) + 2 * (level + 1) * fields + 2 * level + fields
}

/// Exact additional bytes `serde_json::to_string_pretty` emits compared with
/// compact serialization for this graph. Content values (strings, numbers,
/// base64) are identical in both formats, so only structure matters.
pub(super) fn pretty_overhead(graph: &Graph) -> usize {
    let mut overhead = 0usize;
    let root_fields =
        4 + usize::from(graph.build_instruction.is_some()) + usize::from(!graph.strokes.is_empty());
    overhead += object_pretty_overhead(0, root_fields);
    overhead += array_pretty_overhead(1, graph.nodes.len());
    overhead += array_pretty_overhead(1, graph.edges.len());
    overhead += array_pretty_overhead(1, graph.images.len());
    if !graph.strokes.is_empty() {
        overhead += array_pretty_overhead(1, graph.strokes.len());
    }
    for node in &graph.nodes {
        overhead += object_pretty_overhead(2, 7);
        overhead += array_pretty_overhead(3, node.image_ids.len());
    }
    for _ in &graph.edges {
        overhead += object_pretty_overhead(2, 3);
    }
    for _ in &graph.images {
        overhead += object_pretty_overhead(2, 6);
    }
    for stroke in graph.strokes.iter() {
        overhead += object_pretty_overhead(2, 3);
        overhead += array_pretty_overhead(3, stroke.points.len());
        overhead += object_pretty_overhead(4, 3) * stroke.points.len();
    }
    overhead
}

/// Size delta of an atomic node edit, counting only the fields being changed.
/// Title/body escapes are scanned only when those fields change; coordinate
/// drags and nudges touch just two short float representations regardless of
/// how large the rest of the graph or node body is.
pub(super) fn edit_node_size_delta(node: &Node, edit: &NodeEdit) -> i128 {
    let mut delta = 0i128;
    if let Some(kind) = edit.kind
        && kind != node.kind
    {
        delta += kind_json_len(kind) as i128 - kind_json_len(node.kind) as i128;
    }
    if let Some(title) = &edit.title
        && title != &node.title
    {
        delta += json_string_len(title) as i128 - json_string_len(&node.title) as i128;
    }
    if let Some(body) = &edit.body
        && body != &node.body
    {
        delta += json_string_len(body) as i128 - json_string_len(&node.body) as i128;
    }
    if let Some(x) = edit.x {
        delta += json_f32_len(x) as i128 - json_f32_len(node.x) as i128;
    }
    if let Some(y) = edit.y {
        delta += json_f32_len(y) as i128 - json_f32_len(node.y) as i128;
    }
    delta
}

fn budget_error(proposed: i128, action: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "cannot {action}: graph JSON would be {proposed} bytes, exceeding the {MAX_GRAPH_FILE_BYTES} byte graph file limit; remove content or images to reduce its size"
    )
}

/// Validate a proposed encoded length after adding/replacing a component.
pub(super) fn check_encoded_change(
    current_len: usize,
    old_part: usize,
    new_part: usize,
    action: &str,
) -> Result<usize> {
    let proposed = current_len as i128 + new_part as i128 - old_part as i128;
    check_proposed_encoded_len(proposed, action)
}

pub(super) fn check_proposed_encoded_len(proposed: i128, action: &str) -> Result<usize> {
    if proposed < 0 {
        bail!("cannot {action}: internal graph size accounting underflowed; reload the graph");
    }
    if proposed > MAX_GRAPH_FILE_BYTES as i128 {
        return Err(budget_error(proposed, action));
    }
    Ok(proposed as usize)
}

pub(super) fn check_encoded_delta(current_len: usize, delta: i128, action: &str) -> Result<usize> {
    check_proposed_encoded_len(current_len as i128 + delta, action)
}

/// Remove accounted bytes for content that was deleted. Valid graphs cannot
/// underflow this counter; saturating keeps a corrupted cache from wrapping.
pub(super) fn remove_encoded_bytes(current_len: usize, removed: usize) -> usize {
    debug_assert!(current_len >= removed);
    current_len.saturating_sub(removed)
}

/// Added serialized bytes for one element appended to a JSON array.
pub(super) fn array_added_element_delta(existing_count: usize, element_len: usize) -> usize {
    element_len.saturating_add(usize::from(existing_count > 0))
}

/// Removed serialized bytes for several elements deleted from a JSON array.
pub(super) fn array_removed_elements_delta(
    old_count: usize,
    removed_count: usize,
    removed_sum: usize,
) -> usize {
    let old_commas = old_count.saturating_sub(1);
    let new_count = old_count.saturating_sub(removed_count);
    let new_commas = new_count.saturating_sub(1);
    removed_sum.saturating_add(old_commas.saturating_sub(new_commas))
}

/// Added serialized bytes for several elements appended to a JSON array.
pub(super) fn array_added_elements_delta(
    old_count: usize,
    added_count: usize,
    added_sum: usize,
) -> usize {
    if added_count == 0 {
        return 0;
    }
    let old_commas = old_count.saturating_sub(1);
    let new_count = old_count.saturating_add(added_count);
    let new_commas = new_count.saturating_sub(1);
    added_sum.saturating_add(new_commas.saturating_sub(old_commas))
}

struct LimitedWriter {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl LimitedWriter {
    fn new(expected_len: usize, limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(expected_len.min(limit)),
            limit,
            exceeded: false,
        }
    }
}

impl io::Write for LimitedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(next_len) = self.bytes.len().checked_add(buf.len()) else {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "graph JSON size limit exceeded",
            ));
        };
        if next_len > self.limit {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "graph JSON size limit exceeded",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn serialize_graph_json_with_format(
    graph: &Graph,
    pretty: bool,
    expected_len: usize,
    limit: usize,
) -> Result<String> {
    if expected_len == 0 || expected_len > limit {
        bail!(
            "graph JSON is {expected_len} bytes, exceeding the {limit} byte graph file limit; remove content or images to reduce its size"
        );
    }
    let max_json_bytes = limit - 1;
    let mut writer = LimitedWriter::new(expected_len - 1, max_json_bytes);
    let result = if pretty {
        serde_json::to_writer_pretty(&mut writer, graph)
    } else {
        serde_json::to_writer(&mut writer, graph)
    };
    if let Err(err) = result {
        if writer.exceeded {
            bail!(
                "graph JSON exceeds the {limit} byte graph file limit; remove content or images to reduce its size"
            );
        }
        bail!("failed to serialize graph to JSON: {err}");
    }
    debug_assert_eq!(
        writer.bytes.len() + 1,
        expected_len,
        "graph JSON size accounting must match serde_json output"
    );
    writer.bytes.push(b'\n');
    String::from_utf8(writer.bytes)
        .map_err(|err| anyhow!("failed to serialize graph to JSON: {err}"))
}

/// Serialize a graph into a bounded buffer and append the trailing newline.
///
/// Capacity is pre-sized to the exact computed length and the writer refuses
/// to grow past `limit`, so a whole oversized JSON document is never allocated
/// before its size is known. Pretty output is used when it fits; otherwise the
/// canonical compact encoding is emitted.
pub(super) fn serialize_graph_json(graph: &Graph, limit: usize) -> Result<String> {
    let compact_len = graph_encoded_len(graph);
    if compact_len > limit {
        bail!(
            "graph JSON is {compact_len} bytes, exceeding the {limit} byte graph file limit; remove content or images to reduce its size"
        );
    }
    let pretty_len = compact_len.saturating_add(pretty_overhead(graph));
    if pretty_len <= limit {
        serialize_graph_json_with_format(graph, true, pretty_len, limit)
    } else {
        serialize_graph_json_with_format(graph, false, compact_len, limit)
    }
}
