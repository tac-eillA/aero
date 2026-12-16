//! Streaming, allocation-bounded JSON deserialization for [`super::Graph`].
//!
//! Top-level fields are read directly from the deserializer instead of first
//! materializing the whole document as `serde_json::Value`, and node/edge/
//! image/stroke count budgets plus title/body/instruction byte limits are
//! enforced while sequences and strings are still being parsed.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use super::ink::{MAX_INK_STROKES, MAX_INK_TOTAL_POINTS};
use super::unsupported_version_message;
use super::{
    Edge, GRAPH_SCHEMA_VERSION, GraphData, MAX_BODY_BYTES, MAX_BUILD_INSTRUCTION_BYTES,
    MAX_GRAPH_EDGES, MAX_GRAPH_IMAGES, MAX_GRAPH_NODES, MAX_TITLE_BYTES, Node, StoredImage, Stroke,
    text_limit_message,
};

/// Deserialize the graph payload directly into [`GraphData`] while enforcing
/// version and stroke budget limits before large allocations.
pub(super) fn deserialize_graph_data<'de, D>(deserializer: D) -> Result<GraphData, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_any(GraphDataVisitor)
}

struct VersionValue(u64);

impl<'de> Deserialize<'de> for VersionValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(VersionVisitor)
    }
}

struct VersionVisitor;

impl<'de> Visitor<'de> for VersionVisitor {
    type Value = VersionValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a non-negative integer")
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(VersionValue(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        if value >= 0 {
            Ok(VersionValue(value as u64))
        } else {
            Err(E::custom(format!(
                "graph field `version` must be a non-negative integer, got {value}"
            )))
        }
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(format!(
            "graph field `version` must be a non-negative integer, got {value}"
        )))
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(format!(
            "graph field `version` must be a non-negative integer, got {value}"
        )))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(format!(
            "graph field `version` must be a non-negative integer, got {value:?}"
        )))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(
            "graph field `version` must be a non-negative integer, got null",
        ))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.visit_unit()
    }

    fn visit_seq<A>(self, _seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        Err(de::Error::custom(
            "graph field `version` must be a non-negative integer, got an array",
        ))
    }

    fn visit_map<A>(self, _map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        Err(de::Error::custom(
            "graph field `version` must be a non-negative integer, got an object",
        ))
    }
}

struct GraphDataVisitor;

impl<'de> Visitor<'de> for GraphDataVisitor {
    type Value = GraphData;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("graph JSON object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut version: Option<u64> = None;
        let mut build_instruction: Option<Option<String>> = None;
        let mut nodes: Option<Vec<Node>> = None;
        let mut edges: Option<Vec<Edge>> = None;
        let mut images: Option<Vec<StoredImage>> = None;
        let mut strokes: Option<Vec<Stroke>> = None;

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "version" => {
                    if version.is_some() {
                        return Err(de::Error::duplicate_field("version"));
                    }
                    let parsed: VersionValue = map.next_value()?;
                    if parsed.0 != u64::from(GRAPH_SCHEMA_VERSION) {
                        return Err(de::Error::custom(unsupported_version_message(parsed.0)));
                    }
                    version = Some(parsed.0);
                }
                "build_instruction" => {
                    if build_instruction.is_some() {
                        return Err(de::Error::duplicate_field("build_instruction"));
                    }
                    build_instruction = Some(map.next_value::<BoundedInstruction>()?.0);
                }
                "nodes" => {
                    if nodes.is_some() {
                        return Err(de::Error::duplicate_field("nodes"));
                    }
                    nodes = Some(map.next_value::<BoundedNodes>()?.0);
                }
                "edges" => {
                    if edges.is_some() {
                        return Err(de::Error::duplicate_field("edges"));
                    }
                    edges = Some(map.next_value::<BoundedEdges>()?.0);
                }
                "images" => {
                    if images.is_some() {
                        return Err(de::Error::duplicate_field("images"));
                    }
                    images = Some(map.next_value::<BoundedImages>()?.0);
                }
                "strokes" => {
                    if strokes.is_some() {
                        return Err(de::Error::duplicate_field("strokes"));
                    }
                    let bounded: BoundedStrokes = map.next_value()?;
                    strokes = Some(bounded.0);
                }
                _ => {
                    return Err(de::Error::custom(format!(
                        "unknown field `{key}`, expected one of `version`, `build_instruction`, `nodes`, `edges`, `images`, `strokes`"
                    )));
                }
            }
        }

        let version = version.ok_or_else(|| {
            de::Error::custom("graph JSON is missing required integer field `version`")
        })?;
        let nodes = nodes.ok_or_else(|| de::Error::missing_field("nodes"))?;
        let edges = edges.ok_or_else(|| de::Error::missing_field("edges"))?;
        let images = images.ok_or_else(|| de::Error::missing_field("images"))?;

        Ok(GraphData {
            version: version as u32,
            build_instruction: build_instruction.flatten(),
            nodes,
            edges,
            images,
            strokes: strokes.unwrap_or_default(),
        })
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(
            "graph JSON must be an object with a `version` field",
        ))
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(
            "graph JSON must be an object with a `version` field",
        ))
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(
            "graph JSON must be an object with a `version` field",
        ))
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(
            "graph JSON must be an object with a `version` field",
        ))
    }

    fn visit_str<E>(self, _value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(
            "graph JSON must be an object with a `version` field",
        ))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Err(E::custom(
            "graph JSON must be an object with a `version` field",
        ))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.visit_unit()
    }

    fn visit_seq<A>(self, _seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        Err(de::Error::custom(
            "graph JSON must be an object with a `version` field",
        ))
    }
}

macro_rules! bounded_sequence {
    ($wrapper:ident, $visitor:ident, $ty:ty, $limit:expr, $plural:literal, $singular:literal, $hint:literal) => {
        struct $wrapper(Vec<$ty>);

        impl<'de> Deserialize<'de> for $wrapper {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                deserializer.deserialize_seq($visitor)
            }
        }

        struct $visitor;

        impl<'de> Visitor<'de> for $visitor {
            type Value = $wrapper;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(concat!("a list of ", $plural))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let limit = $limit;
                let capacity = seq.size_hint().unwrap_or(0).min(limit);
                let mut values = Vec::with_capacity(capacity);
                loop {
                    if values.len() >= limit {
                        if seq.next_element::<IgnoredAny>()?.is_some() {
                            return Err(de::Error::custom(format!(
                                "graph has more than {limit} {}, exceeding the {limit} {} limit; {}",
                                $plural, $singular, $hint
                            )));
                        }
                        break;
                    }
                    let Some(value) = seq.next_element::<$ty>()? else {
                        break;
                    };
                    values.push(value);
                }
                Ok($wrapper(values))
            }
        }
    };
}

bounded_sequence!(
    BoundedNodes,
    BoundedNodesVisitor,
    Node,
    MAX_GRAPH_NODES,
    "nodes",
    "node",
    "remove nodes to reduce the graph size"
);
bounded_sequence!(
    BoundedEdges,
    BoundedEdgesVisitor,
    Edge,
    MAX_GRAPH_EDGES,
    "edges",
    "edge",
    "remove dependencies to reduce the graph size"
);
bounded_sequence!(
    BoundedImages,
    BoundedImagesVisitor,
    StoredImage,
    MAX_GRAPH_IMAGES,
    "images",
    "image",
    "detach images to reduce the graph size"
);

struct BoundedInstruction(Option<String>);

impl<'de> Deserialize<'de> for BoundedInstruction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_option(BoundedInstructionVisitor)
    }
}

struct BoundedInstructionVisitor;

impl<'de> Visitor<'de> for BoundedInstructionVisitor {
    type Value = BoundedInstruction;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an optional build instruction string")
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(BoundedInstruction(None))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(BoundedInstruction(None))
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = deserialize_bounded_text(
            deserializer,
            "build_instruction",
            MAX_BUILD_INSTRUCTION_BYTES,
            "shorten the build instruction and try again",
        )?;
        Ok(BoundedInstruction(Some(text)))
    }
}

pub(super) fn deserialize_title<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_text(
        deserializer,
        "title",
        MAX_TITLE_BYTES,
        "shorten the title and try again",
    )
}

pub(super) fn deserialize_body<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_bounded_text(
        deserializer,
        "body",
        MAX_BODY_BYTES,
        "shorten the body and try again",
    )
}

fn deserialize_bounded_text<'de, D>(
    deserializer: D,
    field: &'static str,
    limit: usize,
    action: &'static str,
) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_string(BoundedTextVisitor {
        field,
        limit,
        action,
    })
}

struct BoundedTextVisitor {
    field: &'static str,
    limit: usize,
    action: &'static str,
}

impl<'de> Visitor<'de> for BoundedTextVisitor {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a string of at most {} bytes", self.limit)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        if value.len() > self.limit {
            return Err(E::custom(text_limit_message(
                self.field,
                value.len(),
                self.limit,
                self.action,
            )));
        }
        Ok(value.to_owned())
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        if value.len() > self.limit {
            return Err(E::custom(text_limit_message(
                self.field,
                value.len(),
                self.limit,
                self.action,
            )));
        }
        Ok(value)
    }
}

struct BoundedStrokes(Vec<Stroke>);

impl<'de> Deserialize<'de> for BoundedStrokes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_seq(BoundedStrokesVisitor)
    }
}

struct BoundedStrokesVisitor;

impl<'de> Visitor<'de> for BoundedStrokesVisitor {
    type Value = BoundedStrokes;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a list of strokes")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let capacity = seq.size_hint().unwrap_or(0).min(MAX_INK_STROKES);
        let mut strokes = Vec::with_capacity(capacity);
        let mut total_points = 0usize;
        loop {
            if strokes.len() >= MAX_INK_STROKES {
                // Distinguish exactly-at-limit from over-limit without
                // materializing the extra stroke.
                if seq.next_element::<IgnoredAny>()?.is_some() {
                    return Err(de::Error::custom(format!(
                        "drawing has more than {MAX_INK_STROKES} strokes, exceeding the {MAX_INK_STROKES} stroke limit"
                    )));
                }
                break;
            }
            let Some(stroke) = seq.next_element::<Stroke>()? else {
                break;
            };
            total_points = total_points.saturating_add(stroke.points.len());
            if total_points > MAX_INK_TOTAL_POINTS {
                return Err(de::Error::custom(format!(
                    "drawing exceeds the {MAX_INK_TOTAL_POINTS} total point limit; erase some ink and try again"
                )));
            }
            strokes.push(stroke);
        }
        Ok(BoundedStrokes(strokes))
    }
}
