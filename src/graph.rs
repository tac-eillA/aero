//! Graph domain model for aero.
//!
//! A [`Graph`] is a directed acyclic graph of plain-text [`Node`]s (`Function`,
//! `System`, or `Note`) with attached, embedded images and an optional single
//! build instruction. Edges point from a prerequisite (`from`) to a dependent
//! (`to`): `from` must be implemented before `to`.
//!
//! The module owns all persistence and compilation rules:
//!
//! * Mutations validate their inputs and keep the graph acyclic.
//! * Images are validated, embedded by value (base64 in JSON), and deduplicated
//!   across the whole graph. They keep their original encoded bytes.
//! * [`Graph::validate`] checks structural integrity and stored image
//!   invariants without re-decoding immutable, already verified payloads.
//! * [`Graph::compile`] turns the entire graph (connected or not) into one
//!   deterministic Markdown coding brief plus ordered real image bytes.
//! * [`Graph::save_to_path`] / [`Graph::load_from_path`] provide atomic JSON
//!   persistence with schema-version checks.
//!
//! Errors are returned as [`anyhow::Error`] with single-level, actionable
//! messages, so callers can display `err.to_string()` directly.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{Cursor, Read as _};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::de::Visitor;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::disk;

mod budget;
#[cfg(test)]
mod budget_tests;
mod de;
mod ink;
pub use ink::{InkPoint, Stroke};

/// Current on-disk JSON schema version.
pub const GRAPH_SCHEMA_VERSION: u32 = 1;

/// Maximum accepted size of one encoded image (20 MiB).
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// Portable guard for standalone graph JSON files. Bounded deserializers stop
/// malformed payloads earlier; this caps the raw read before parsing.
const MAX_GRAPH_FILE_BYTES: usize = 128 * 1024 * 1024;

/// Maximum number of nodes in one graph across editing, loading, and saving.
pub(crate) const MAX_GRAPH_NODES: usize = 8_192;

/// Maximum number of dependency edges in one graph across editing, loading,
/// and saving.
pub(crate) const MAX_GRAPH_EDGES: usize = 16_384;

/// Maximum number of stored images in one graph across editing, loading, and
/// saving.
pub(crate) const MAX_GRAPH_IMAGES: usize = 4_096;

/// Maximum accepted byte length of one node title (8 KiB).
const MAX_TITLE_BYTES: usize = 8 * 1024;

/// Maximum accepted byte length of one node body (1 MiB), generous enough for
/// realistic pasted code while bounding per-field memory amplification.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Maximum accepted byte length of the optional build instruction (1 MiB).
const MAX_BUILD_INSTRUCTION_BYTES: usize = 1024 * 1024;

/// Maximum accepted pixel count of one decoded image (40 megapixels).
pub const MAX_IMAGE_PIXELS: u64 = 40_000_000;

/// Maximum accepted byte length of a stored image display file name (255
/// bytes, matching the agent attachment-name transport limit).
const MAX_IMAGE_FILE_NAME_BYTES: usize = 255;

/// Maximum accepted Markdown output of [`Graph::compile`] (8 MiB, matching
/// the workflow prompt limit).
pub const MAX_COMPILED_BRIEF_BYTES: usize = 8 * 1024 * 1024;

/// Maximum bytes of a dependency-cycle node chain included in diagnostics.
const MAX_CYCLE_CHAIN_BYTES: usize = 8 * 1024;
/// Maximum bytes of one node handle embedded in a cycle diagnostic.
const MAX_CYCLE_HANDLE_BYTES: usize = 512;

fn text_limit_message(field: &str, actual: usize, limit: usize, action: &str) -> String {
    format!("{field} is {actual} bytes, exceeding the {limit} byte {field} limit; {action}")
}

fn check_text_budget(field: &str, value: &str, limit: usize, action: &str) -> Result<()> {
    if value.len() > limit {
        bail!("{}", text_limit_message(field, value.len(), limit, action));
    }
    Ok(())
}

fn check_graph_json_size(subject: &str, byte_len: usize) -> Result<()> {
    if byte_len > MAX_GRAPH_FILE_BYTES {
        bail!(
            "{subject} is {byte_len} bytes, exceeding the {MAX_GRAPH_FILE_BYTES} byte graph file limit; remove content or images to reduce its size"
        );
    }
    Ok(())
}

/// Maximum decoder-internal allocation allowed while validating one image.
///
/// Covers the largest accepted 40 MP RGBA16 output buffer (320 MiB) plus
/// decoder workspace, and bounds PNG decompression buffers and chunk expansion
/// before a full pixel decode starts.
const MAX_IMAGE_DECODE_ALLOC_BYTES: u64 = 512 * 1024 * 1024;

/// Stable identifier of a [`Node`] (UUID v4).
pub type NodeId = Uuid;
/// Stable identifier of an [`Edge`] (UUID v4).
pub type EdgeId = Uuid;
/// Stable identifier of a [`StoredImage`] (UUID v4).
pub type ImageId = Uuid;

// ---------------------------------------------------------------------------
// Nodes and edges
// ---------------------------------------------------------------------------

/// The three kinds of node in a graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// Required implementation work.
    Function,
    /// Standing guidance and constraints.
    System,
    /// Context, caveats, and verification notes.
    Note,
}

impl NodeKind {
    /// All kinds in canonical display order.
    pub const ALL: [NodeKind; 3] = [NodeKind::Function, NodeKind::System, NodeKind::Note];

    /// Human-readable label used in the UI and compiled brief.
    pub const fn label(self) -> &'static str {
        match self {
            NodeKind::Function => "Function",
            NodeKind::System => "System",
            NodeKind::Note => "Note",
        }
    }

    /// How this kind is treated when the graph is compiled.
    pub const fn role(self) -> &'static str {
        match self {
            NodeKind::Function => "Required implementation work in the selected workspace.",
            NodeKind::System => "Standing guidance that applies throughout this brief.",
            NodeKind::Note => {
                "Context and verification guidance; not a standalone feature unless its text asks for changes."
            }
        }
    }
}

/// A plain-text node positioned on the canvas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    /// Unique node identifier.
    pub id: NodeId,
    /// What kind of contribution this node makes to the brief.
    pub kind: NodeKind,
    /// Single-line display title. May be empty while editing; compilation rejects it.
    #[serde(deserialize_with = "de::deserialize_title")]
    pub title: String,
    /// Plain-text instructions or notes. May be empty while editing; compilation rejects it.
    #[serde(deserialize_with = "de::deserialize_body")]
    pub body: String,
    /// Canvas x coordinate (finite `f32`).
    pub x: f32,
    /// Canvas y coordinate (finite `f32`).
    pub y: f32,
    /// Attached images in display/compile order. Look them up with
    /// [`Graph::image`] or [`Graph::node_images`].
    pub image_ids: Vec<ImageId>,
}

impl Node {
    /// Number of images attached to this node.
    pub fn image_count(&self) -> usize {
        self.image_ids.len()
    }
}

/// Partial update passed to [`Graph::edit_node`].
///
/// `None` leaves the corresponding field unchanged. Start from
/// `NodeEdit::default()` and set only the fields that changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeEdit {
    pub kind: Option<NodeKind>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub x: Option<f32>,
    pub y: Option<f32>,
}

/// A dependency edge. `from` is the prerequisite; `to` depends on `from`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    /// Unique edge identifier.
    pub id: EdgeId,
    /// Prerequisite node.
    pub from: NodeId,
    /// Dependent node, which must be implemented after `from`.
    pub to: NodeId,
}

/// Result of [`Graph::remove_node`].
#[derive(Debug, Clone, PartialEq)]
pub struct RemovedNode {
    /// The removed node, including its final field values.
    pub node: Node,
    /// Every edge that touched the removed node, in their original order.
    pub removed_edges: Vec<Edge>,
}

// ---------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------

/// Supported embedded image formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageMediaType {
    Png,
    Jpeg,
    WebP,
}

impl ImageMediaType {
    /// All supported media types.
    pub const ALL: [ImageMediaType; 3] = [
        ImageMediaType::Png,
        ImageMediaType::Jpeg,
        ImageMediaType::WebP,
    ];

    /// Uppercase display label (`PNG`, `JPEG`, `WebP`).
    pub const fn label(self) -> &'static str {
        match self {
            ImageMediaType::Png => "PNG",
            ImageMediaType::Jpeg => "JPEG",
            ImageMediaType::WebP => "WebP",
        }
    }

    /// Canonical file extension without the dot.
    pub const fn extension(self) -> &'static str {
        match self {
            ImageMediaType::Png => "png",
            ImageMediaType::Jpeg => "jpg",
            ImageMediaType::WebP => "webp",
        }
    }

    /// MIME type suitable for data URLs and model APIs.
    pub const fn mime_type(self) -> &'static str {
        match self {
            ImageMediaType::Png => "image/png",
            ImageMediaType::Jpeg => "image/jpeg",
            ImageMediaType::WebP => "image/webp",
        }
    }

    /// Map an [`image::ImageFormat`] to a supported media type, or `None`.
    pub fn from_image_format(format: image::ImageFormat) -> Option<Self> {
        match format {
            image::ImageFormat::Png => Some(ImageMediaType::Png),
            image::ImageFormat::Jpeg => Some(ImageMediaType::Jpeg),
            image::ImageFormat::WebP => Some(ImageMediaType::WebP),
            _ => None,
        }
    }

    /// The corresponding [`image::ImageFormat`].
    pub const fn to_image_format(self) -> image::ImageFormat {
        match self {
            ImageMediaType::Png => image::ImageFormat::Png,
            ImageMediaType::Jpeg => image::ImageFormat::Jpeg,
            ImageMediaType::WebP => image::ImageFormat::WebP,
        }
    }
}

/// An image stored inside the graph by value.
///
/// `data` holds the original encoded file bytes (not re-encoded pixels) as a
/// shared immutable slice, so cloning a graph or taking undo snapshots does
/// not duplicate embedded images. In JSON the bytes are represented as a
/// standard base64 string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredImage {
    /// Unique image identifier, reused when identical bytes are attached again.
    pub id: ImageId,
    /// Optional display name: the source file's base name, or caller-supplied label.
    #[serde(default, deserialize_with = "deserialize_image_file_name")]
    pub file_name: Option<String>,
    /// Validated image format.
    pub media_type: ImageMediaType,
    /// Decoded width in pixels.
    pub width: u32,
    /// Decoded height in pixels.
    pub height: u32,
    /// Original encoded image bytes, base64-encoded in JSON.
    #[serde(with = "base64_bytes")]
    pub data: Arc<[u8]>,
}

impl StoredImage {
    /// Encoded byte length.
    pub fn byte_len(&self) -> usize {
        self.data.len()
    }

    /// Borrow the real encoded image bytes.
    pub fn bytes(&self) -> &[u8] {
        self.data.as_ref()
    }

    /// Standard base64 encoding of the image bytes.
    pub fn to_base64(&self) -> String {
        STANDARD.encode(self.bytes())
    }

    /// A `data:` URL containing the base64-encoded image.
    pub fn data_url(&self) -> String {
        format!(
            "data:{};base64,{}",
            self.media_type.mime_type(),
            STANDARD.encode(self.bytes())
        )
    }
}

/// An immutable encoded image that has already passed full validation.
///
/// Create one with [`ValidatedImage::prepare`] on a background worker, then
/// hand it to [`Graph::attach_validated_image`]. Preparation performs the same
/// size, format, header-dimension, pixel-limit, and full-decode checks as
/// [`Graph::attach_image_bytes`]; attaching a prepared image never decodes the
/// payload again, so it is safe to call from a UI thread.
///
/// Clones share the validated encoded bytes through an [`Arc`] without copying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedImage {
    media_type: ImageMediaType,
    width: u32,
    height: u32,
    data: Arc<[u8]>,
}

impl ValidatedImage {
    /// Deeply validate untrusted encoded image bytes into an immutable payload.
    ///
    /// This performs the full image decode and should be called off the UI
    /// thread for picker imports. The returned value cannot be mutated, so
    /// later attachment can trust its format, dimensions, and payload without
    /// decoding again.
    pub fn prepare(bytes: &[u8]) -> Result<Self> {
        let (validated, _) = Self::prepare_with_decoded(bytes)?;
        Ok(validated)
    }

    /// Variant of [`ValidatedImage::prepare`] that also returns the fully
    /// decoded pixels from the same validation pass.
    ///
    /// The picker derives its thumbnail from this decoded image instead of
    /// decoding the payload a second time. Validation is identical to
    /// [`ValidatedImage::prepare`], including the full decode.
    pub fn prepare_with_decoded(bytes: &[u8]) -> Result<(Self, image::DynamicImage)> {
        let (inspected, decoded) = inspect_image_bytes_decoded(bytes)?;
        Ok((
            Self {
                media_type: inspected.media_type,
                width: inspected.width,
                height: inspected.height,
                data: Arc::from(bytes),
            },
            decoded,
        ))
    }

    /// Validated image format.
    pub fn media_type(&self) -> ImageMediaType {
        self.media_type
    }

    /// Decoded width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Decoded height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Encoded byte length.
    pub fn byte_len(&self) -> usize {
        self.data.len()
    }

    /// Borrow the real encoded image bytes.
    pub fn bytes(&self) -> &[u8] {
        self.data.as_ref()
    }
}

/// Outcome of [`Graph::attach_image`] / [`Graph::attach_image_bytes`] /
/// [`Graph::attach_validated_image`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachImage {
    /// Identifier of the stored image (new or reused).
    pub image_id: ImageId,
    /// Validated media type.
    pub media_type: ImageMediaType,
    /// Decoded width in pixels.
    pub width: u32,
    /// Decoded height in pixels.
    pub height: u32,
    /// `true` when these bytes were not in the graph store and were added.
    pub added_to_store: bool,
    /// `true` when the image was newly appended to the target node.
    pub added_to_node: bool,
}

impl AttachImage {
    /// `true` when identical bytes were already stored in the graph.
    pub fn deduplicated(&self) -> bool {
        !self.added_to_store
    }

    /// `true` when the target node already had this image attached.
    pub fn already_attached(&self) -> bool {
        !self.added_to_node
    }
}

mod base64_bytes {
    use std::fmt;

    use super::{Arc, Deserializer, MAX_IMAGE_BYTES, Serializer};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::de::Visitor;

    /// Longest canonical base64 string that can encode `MAX_IMAGE_BYTES`.
    pub(super) const MAX_ENCODED_IMAGE_BYTES: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;

    pub fn serialize<S>(bytes: &Arc<[u8]>, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&STANDARD.encode(bytes.as_ref()))
    }

    fn encoded_decoded_len(encoded: &str) -> Option<usize> {
        if !encoded.len().is_multiple_of(4) {
            return None;
        }
        let padding = if encoded.ends_with("==") {
            2
        } else if encoded.ends_with('=') {
            1
        } else {
            0
        };
        Some((encoded.len() / 4) * 3 - padding)
    }

    pub(super) fn decode_encoded(encoded: &str) -> std::result::Result<Arc<[u8]>, String> {
        if encoded.len() > MAX_ENCODED_IMAGE_BYTES {
            return Err(format!(
                "invalid base64 image data: encoded length {} characters is exceeding the {MAX_ENCODED_IMAGE_BYTES} character limit for a {} byte (20 MiB) image",
                encoded.len(),
                MAX_IMAGE_BYTES
            ));
        }
        if let Some(decoded_len) = encoded_decoded_len(encoded)
            && decoded_len > MAX_IMAGE_BYTES
        {
            return Err(format!(
                "invalid base64 image data: decoded length {decoded_len} bytes is exceeding the {MAX_IMAGE_BYTES} byte (20 MiB) image limit"
            ));
        }
        let decoded = STANDARD
            .decode(encoded.as_bytes())
            .map_err(|err| format!("invalid base64 image data: {err}"))?;
        if decoded.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "invalid base64 image data: decoded length {} bytes is exceeding the {MAX_IMAGE_BYTES} byte (20 MiB) image limit",
                decoded.len()
            ));
        }
        Ok(Arc::from(decoded))
    }

    struct EncodedBytesVisitor;

    impl<'de> Visitor<'de> for EncodedBytesVisitor {
        type Value = Arc<[u8]>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a base64-encoded image string")
        }

        fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            decode_encoded(value).map_err(E::custom)
        }

        fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            decode_encoded(&value).map_err(E::custom)
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> std::result::Result<Arc<[u8]>, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(EncodedBytesVisitor)
    }
}

#[derive(Debug, Clone, Copy)]
struct InspectedImage {
    media_type: ImageMediaType,
    width: u32,
    height: u32,
}

fn format_label(format: image::ImageFormat) -> String {
    match format {
        image::ImageFormat::Png => "PNG".to_string(),
        image::ImageFormat::Jpeg => "JPEG".to_string(),
        image::ImageFormat::WebP => "WebP".to_string(),
        image::ImageFormat::Gif => "GIF".to_string(),
        image::ImageFormat::Bmp => "BMP".to_string(),
        image::ImageFormat::Tiff => "TIFF".to_string(),
        image::ImageFormat::Tga => "TGA".to_string(),
        image::ImageFormat::Pnm => "PNM".to_string(),
        image::ImageFormat::Ico => "ICO".to_string(),
        image::ImageFormat::Hdr => "HDR".to_string(),
        image::ImageFormat::OpenExr => "OpenEXR".to_string(),
        image::ImageFormat::Qoi => "QOI".to_string(),
        image::ImageFormat::Dds => "DDS".to_string(),
        image::ImageFormat::Farbfeld => "Farbfeld".to_string(),
        image::ImageFormat::Avif => "AVIF".to_string(),
        other => format!("{other:?}"),
    }
}

fn check_image_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("decoded dimensions are invalid ({width}x{height})");
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_IMAGE_PIXELS {
        bail!(
            "image is {width}x{height} ({pixels} pixels), exceeding the {} pixel limit; resize it first",
            MAX_IMAGE_PIXELS
        );
    }
    Ok(())
}

/// Decoder resource limits applied before any pixel data is decoded: strict
/// per-edge limits derived from [`MAX_IMAGE_PIXELS`] and a bounded allocation
/// budget covering the largest accepted output plus decoder workspace.
fn image_decode_limits() -> image::Limits {
    let max_edge = u32::try_from(MAX_IMAGE_PIXELS).unwrap_or(u32::MAX);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_edge);
    limits.max_image_height = Some(max_edge);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);
    limits
}

/// Cheap size, format, and header-dimension checks for encoded image bytes.
///
/// This inspects only the header and never decodes the pixel payload, so it is
/// safe to rerun on already verified immutable image data. Decoder resource
/// limits bound header/chunk allocations while dimensions are read.
fn inspect_image_header(bytes: &[u8]) -> Result<InspectedImage> {
    if bytes.is_empty() {
        bail!("data is empty; expected a PNG, JPEG, or WebP file");
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        bail!(
            "data is {} bytes, exceeding the {} byte (20 MiB) limit; resize or compress the image first",
            bytes.len(),
            MAX_IMAGE_BYTES
        );
    }
    let format = image::guess_format(bytes)
        .map_err(|_| anyhow!("data is not a recognized PNG, JPEG, or WebP image"))?;
    let media_type = ImageMediaType::from_image_format(format).ok_or_else(|| {
        anyhow!(
            "detected {} format, but only PNG, JPEG, and WebP images are supported",
            format_label(format)
        )
    })?;

    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(image_decode_limits());
    let (width, height) = reader.into_dimensions().map_err(|err| {
        anyhow!(
            "data looks like {} but could not be decoded (invalid dimensions: {err}); the image may be corrupted or truncated",
            media_type.label()
        )
    })?;
    check_image_dimensions(width, height)?;
    Ok(InspectedImage {
        media_type,
        width,
        height,
    })
}

/// Size, format, pixel-limit, allocation-limit, and full-decode checks for
/// encoded image bytes. Returns the immutable payload metadata alongside the
/// decoded pixels so callers that also need a preview can reuse one decode.
fn inspect_image_bytes_decoded(bytes: &[u8]) -> Result<(InspectedImage, image::DynamicImage)> {
    let inspected = inspect_image_header(bytes)?;
    let mut reader =
        image::ImageReader::with_format(Cursor::new(bytes), inspected.media_type.to_image_format());
    reader.limits(image_decode_limits());
    let decoded = reader.decode().map_err(|err| {
        anyhow!(
            "data looks like {} but could not be decoded ({err}); the image may be corrupted or truncated",
            inspected.media_type.label()
        )
    })?;
    let (width, height) = (decoded.width(), decoded.height());
    check_image_dimensions(width, height)?;
    Ok((
        InspectedImage {
            media_type: inspected.media_type,
            width,
            height,
        },
        decoded,
    ))
}

fn inspect_image_bytes(bytes: &[u8]) -> Result<InspectedImage> {
    inspect_image_bytes_decoded(bytes).map(|(inspected, _)| inspected)
}

fn check_image_file_name(name: &str) -> Result<()> {
    if name.len() > MAX_IMAGE_FILE_NAME_BYTES {
        bail!(
            "file_name is {} bytes, exceeding the {MAX_IMAGE_FILE_NAME_BYTES} byte image file name limit; shorten it or use null",
            name.len()
        );
    }
    if name.trim().is_empty() {
        bail!("blank file_name; use null instead");
    }
    if name.contains(['/', '\\']) {
        bail!(
            "file_name {:?} contains a path separator; store only a plain file name",
            name
        );
    }
    if name.chars().any(char::is_control) {
        bail!(
            "file_name contains control characters or line breaks; store a single-line plain file name"
        );
    }
    if name == "." || name == ".." {
        bail!(
            "file_name {:?} is not a plain file name; use a real name or null",
            name
        );
    }
    if name.trim() != name {
        bail!("file_name has leading or trailing whitespace; trim it or use null");
    }
    Ok(())
}

fn normalize_file_name(file_name: Option<String>) -> Result<Option<String>> {
    match file_name {
        None => Ok(None),
        Some(name) => {
            check_image_file_name(&name)?;
            Ok(Some(name))
        }
    }
}

fn deserialize_image_file_name<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct FileNameVisitor;

    impl<'de> Visitor<'de> for FileNameVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("null or a plain image file name string")
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
        where
            D: Deserializer<'de>,
        {
            deserializer.deserialize_string(FileNameStringVisitor)
        }

        fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            check_image_file_name(value).map_err(|err| E::custom(err.to_string()))?;
            Ok(Some(value.to_owned()))
        }
    }

    struct FileNameStringVisitor;

    impl<'de> Visitor<'de> for FileNameStringVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an image file name string")
        }

        fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            check_image_file_name(value).map_err(|err| E::custom(err.to_string()))?;
            Ok(Some(value.to_owned()))
        }

        fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if let Err(err) = check_image_file_name(&value) {
                return Err(E::custom(err.to_string()));
            }
            Ok(Some(value))
        }
    }

    deserializer.deserialize_option(FileNameVisitor)
}

fn validate_stored_image_identity(image: &StoredImage) -> Result<()> {
    if image.id.is_nil() {
        bail!("stored image has the nil UUID; assign a real v4 UUID");
    }
    if let Some(name) = &image.file_name {
        check_image_file_name(name)
            .map_err(|err| anyhow!("stored image {} has {err}", image.id))?;
    }
    Ok(())
}

fn check_stored_image_metadata(image: &StoredImage, inspected: InspectedImage) -> Result<()> {
    let label = image_label(image);
    if inspected.media_type != image.media_type {
        bail!(
            "stored image {label} is labelled {} but its bytes are {}; re-attach the original image",
            image.media_type.label(),
            inspected.media_type.label()
        );
    }
    if inspected.width != image.width || inspected.height != image.height {
        bail!(
            "stored image {label} is labelled {}x{} but its bytes are {}x{}; re-attach the original image",
            image.width,
            image.height,
            inspected.width,
            inspected.height
        );
    }
    Ok(())
}

/// Deep validation used for untrusted image input (import and JSON load).
fn validate_stored_image_deep(image: &StoredImage) -> Result<()> {
    validate_stored_image_identity(image)?;
    let label = image_label(image);
    let inspected = inspect_image_bytes(image.bytes())
        .map_err(|reason| anyhow!("stored image {label} is malformed: {reason}"))?;
    check_stored_image_metadata(image, inspected)
}

/// Cheap validation for immutable bytes already deeply verified on import/load.
///
/// The header check still confirms that the stored format, dimensions, and
/// public metadata agree, without decoding the pixel payload.
fn validate_stored_image(image: &StoredImage) -> Result<()> {
    validate_stored_image_identity(image)?;
    let label = image_label(image);
    let inspected = inspect_image_header(image.bytes())
        .map_err(|reason| anyhow!("stored image {label} is malformed: {reason}"))?;
    check_stored_image_metadata(image, inspected)
}

fn image_label(image: &StoredImage) -> String {
    match &image.file_name {
        Some(name) => format!("`{name}` ({})", image.id),
        None => format!("({})", image.id),
    }
}

// ---------------------------------------------------------------------------
// Compilation output
// ---------------------------------------------------------------------------

/// One image attachment in compiled order, carrying real encoded bytes.
///
/// There is one entry per node attachment, ordered by compiled node order and
/// then by each node's `image_ids` order. An image shared by several nodes
/// appears once for each node that attaches it, with the same `image_id` and
/// bytes but its own `index`, `reference`, and `node_id`. Repeated attachments
/// and the original [`StoredImage`] share the same immutable byte buffer
/// through an [`Arc`], so compiling never copies the encoded payload.
///
/// When the graph has freehand ink, one extra entry is appended after all node
/// attachments for the rendered sketch PNG. Use [`CompiledImage::is_drawing`]
/// to distinguish it: it has a nil `image_id` and nil `node_id`, `node_index`
/// 0, and is not backed by a [`StoredImage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledImage {
    /// 1-based position across the whole compiled brief (`{{image:N}}`).
    pub index: usize,
    /// Reference token written into the brief, for example `{{image:1}}`.
    pub reference: String,
    /// 1-based position of the owning node in [`CompiledBrief::node_order`].
    pub node_index: usize,
    /// Owning node identifier.
    pub node_id: NodeId,
    /// Owning node's trimmed title.
    pub node_title: String,
    /// Owning node's kind.
    pub node_kind: NodeKind,
    /// Stored image identifier (shared across attachments of identical bytes).
    pub image_id: ImageId,
    /// Display file name, if one was known when the image was first stored.
    pub file_name: Option<String>,
    /// Validated media type.
    pub media_type: ImageMediaType,
    /// Decoded width in pixels.
    pub width: u32,
    /// Decoded height in pixels.
    pub height: u32,
    /// Original encoded image bytes (real PNG/JPEG/WebP file bytes), shared
    /// immutably with the stored image instead of copied per attachment.
    pub data: Arc<[u8]>,
}

impl CompiledImage {
    /// Borrow the real encoded image bytes.
    pub fn bytes(&self) -> &[u8] {
        self.data.as_ref()
    }

    /// Standard base64 encoding of the image bytes.
    pub fn to_base64(&self) -> String {
        STANDARD.encode(self.bytes())
    }

    /// `true` when this entry is the graph's rendered freehand sketch rather
    /// than an image attached to a node.
    pub fn is_drawing(&self) -> bool {
        self.image_id.is_nil()
    }
}

/// A complete, deterministic build of a graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledBrief {
    /// Structured Markdown coding brief covering every node and edge.
    pub markdown: String,
    /// Ordered image attachments with real bytes matching `{{image:N}}` tokens.
    pub images: Vec<CompiledImage>,
    /// Every node id exactly once, in stable dependency order.
    pub node_order: Vec<NodeId>,
}

impl CompiledBrief {
    /// Number of ordered image attachments.
    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    /// Look up an image by its 1-based compiled index (`{{image:N}}`).
    pub fn image(&self, index: usize) -> Option<&CompiledImage> {
        index
            .checked_sub(1)
            .and_then(|position| self.images.get(position))
    }
}

// ---------------------------------------------------------------------------
// Graph
// ---------------------------------------------------------------------------

/// A directed acyclic graph of nodes, dependency edges, embedded images, and an
/// optional build instruction.
///
/// All public mutators preserve graph invariants. Deserialization deeply
/// validates the graph, including decoding every image, so a successfully
/// loaded `Graph` is structurally valid and acyclic with verified immutable
/// image payloads. [`Graph::validate`] re-checks structural integrity and cheap
/// image invariants without decoding pixels again.
#[derive(Debug, Clone, PartialEq)]
pub struct Graph {
    version: u32,
    build_instruction: Option<String>,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    images: Vec<StoredImage>,
    /// Vector ink is shared through an `Arc` so undo/redo snapshots and graph
    /// clones are cheap. Mutations use copy-on-write only when shared.
    strokes: Arc<Vec<Stroke>>,
    /// Exact compact JSON size including the trailing newline, maintained
    /// incrementally by mutations and checked before every growth so an
    /// accepted graph always fits the graph file limit.
    encoded_len: usize,
}

struct GraphData {
    version: u32,
    build_instruction: Option<String>,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    images: Vec<StoredImage>,
    strokes: Vec<Stroke>,
}

struct BriefRenderContext<'a, 'nodes, 'images> {
    node_order: &'a [NodeId],
    node_by_id: &'a HashMap<NodeId, &'nodes Node>,
    position_by_id: &'a HashMap<NodeId, usize>,
    image_by_id: &'a HashMap<ImageId, &'images StoredImage>,
    prerequisites: &'a HashMap<NodeId, Vec<NodeId>>,
    node_attachment_count: usize,
}

impl Graph {
    /// Create an empty draft graph (schema version 1).
    pub fn new() -> Self {
        let mut graph = Self {
            version: GRAPH_SCHEMA_VERSION,
            build_instruction: None,
            nodes: Vec::new(),
            edges: Vec::new(),
            images: Vec::new(),
            strokes: Arc::new(Vec::new()),
            encoded_len: 0,
        };
        graph.encoded_len = budget::graph_encoded_len(&graph);
        graph
    }

    /// Create the editable starter graph: a small, dependency-free "slug
    /// service" task that demonstrates `System`, `Function`, and `Note` nodes,
    /// edges, an optional build instruction, and a compilable brief.
    pub fn starter() -> Self {
        let mut graph = Self::new();

        // Built-in starter ids are stable so equality against `Graph::starter()`
        // (used to detect a pristine document) works across constructions and
        // after saving/reloading. User-created nodes and edges still get fresh
        // random UUIDs.
        let guardrails = graph
            .add_node_with_id(
                starter_node_id(1),
                NodeKind::System,
                "Project guardrails",
                STARTER_PROJECT_GUARDRAILS,
                48.0,
                320.0,
            )
            .expect("starter coordinates are finite");
        let slug = graph
            .add_node_with_id(
                starter_node_id(2),
                NodeKind::Function,
                "Slug generation",
                STARTER_SLUG_GENERATION,
                400.0,
                64.0,
            )
            .expect("starter coordinates are finite");
        let registry = graph
            .add_node_with_id(
                starter_node_id(3),
                NodeKind::Function,
                "Link registry",
                STARTER_LINK_REGISTRY,
                400.0,
                470.0,
            )
            .expect("starter coordinates are finite");
        graph
            .add_node_with_id(
                starter_node_id(4),
                NodeKind::Note,
                "Checks before you finish",
                STARTER_CHECKS,
                760.0,
                250.0,
            )
            .expect("starter coordinates are finite");

        graph
            .connect_with_id(starter_edge_id(1), guardrails, slug)
            .expect("starter edge is valid");
        graph
            .connect_with_id(starter_edge_id(2), guardrails, registry)
            .expect("starter edge is valid");
        graph
            .connect_with_id(starter_edge_id(3), slug, registry)
            .expect("starter edge is valid");
        // The verification note is intentionally left unwired: it applies to
        // the whole brief, and a Note needs no incoming dependency to be useful.
        graph
            .set_build_instruction(Some(STARTER_BUILD_INSTRUCTION.to_string()))
            .expect("starter build instruction is within the field budget");
        graph
    }

    /// Schema version of this in-memory graph (always [`GRAPH_SCHEMA_VERSION`]).
    pub fn version(&self) -> u32 {
        self.version
    }

    /// All nodes in stable creation order.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// All edges in stable creation order.
    pub fn edges(&self) -> &[Edge] {
        &self.edges
    }

    /// All stored images in first-import order.
    pub fn images(&self) -> &[StoredImage] {
        &self.images
    }

    /// Look up a node by id.
    pub fn node(&self, node_id: NodeId) -> Option<&Node> {
        self.nodes.iter().find(|node| node.id == node_id)
    }

    /// Look up an edge by id.
    pub fn edge(&self, edge_id: EdgeId) -> Option<&Edge> {
        self.edges.iter().find(|edge| edge.id == edge_id)
    }

    /// Look up a stored image by id.
    pub fn image(&self, image_id: ImageId) -> Option<&StoredImage> {
        self.images.iter().find(|image| image.id == image_id)
    }

    /// Images attached to `node_id`, in the node's attachment order.
    ///
    /// Returns an error if the node does not exist or a referenced image is
    /// missing from the store.
    pub fn node_images(&self, node_id: NodeId) -> Result<Vec<&StoredImage>> {
        let node = self
            .node(node_id)
            .ok_or_else(|| anyhow!("cannot read images for node {node_id}: node does not exist"))?;
        node.image_ids
            .iter()
            .map(|image_id| {
                self.image(*image_id).ok_or_else(|| {
                    anyhow!(
                        "node {} references image {image_id}, which is missing from the image store",
                        node.id
                    )
                })
            })
            .collect()
    }

    /// Number of nodes.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Number of dependency edges.
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Number of unique stored images.
    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    /// `true` when the graph has no nodes and no freehand ink.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.strokes.is_empty()
    }

    /// The optional single build instruction, if one is set.
    pub fn build_instruction(&self) -> Option<&str> {
        self.build_instruction.as_deref()
    }

    /// Set or clear the single optional build instruction.
    ///
    /// A `Some` value containing only whitespace is normalized to `None`.
    /// Non-blank text is stored verbatim; compilation trims surrounding
    /// whitespace when rendering it. Oversized instructions are rejected
    /// without changing the stored instruction.
    pub fn set_build_instruction(&mut self, instruction: Option<String>) -> Result<()> {
        if let Some(text) = &instruction {
            check_text_budget(
                "build_instruction",
                text,
                MAX_BUILD_INSTRUCTION_BYTES,
                "shorten the build instruction and try again",
            )?;
        }
        let new_instruction = instruction.filter(|text| !text.trim().is_empty());
        let old_part = self
            .build_instruction
            .as_deref()
            .map_or(0, budget::build_instruction_field_len);
        let new_part = new_instruction
            .as_deref()
            .map_or(0, budget::build_instruction_field_len);
        let new_len = budget::check_encoded_change(
            self.encoded_len,
            old_part,
            new_part,
            "set build instruction",
        )?;
        self.build_instruction = new_instruction;
        self.encoded_len = new_len;
        Ok(())
    }

    // -- Freehand ink -------------------------------------------------------

    /// All freehand strokes in creation order, in graph world coordinates.
    pub fn strokes(&self) -> &[Stroke] {
        self.strokes.as_slice()
    }

    /// Append one validated stroke to the whole-graph ink layer.
    ///
    /// Empty strokes, non-finite/out-of-range samples, invalid pressure or
    /// width, non-RGB colors, and drawings beyond the ink limits are rejected
    /// without mutating the graph.
    pub fn add_stroke(&mut self, stroke: Stroke) -> Result<()> {
        let point_count: usize = self.strokes.iter().map(|stroke| stroke.points.len()).sum();
        ink::validate_added_stroke(self.strokes.len(), point_count, &stroke)?;
        let stroke_len = budget::stroke_len(&stroke);
        let added = if self.strokes.is_empty() {
            ",\"strokes\":[".len() + stroke_len + 1
        } else {
            budget::array_added_element_delta(self.strokes.len(), stroke_len)
        };
        let new_len = budget::check_encoded_change(self.encoded_len, 0, added, "add ink stroke")?;
        Arc::make_mut(&mut self.strokes).push(stroke);
        self.encoded_len = new_len;
        Ok(())
    }

    /// Replace the whole ink layer atomically after validating every stroke.
    ///
    /// Passing an empty vector clears the drawing. The graph is unchanged on
    /// error.
    pub fn replace_strokes(&mut self, strokes: Vec<Stroke>) -> Result<()> {
        ink::validate_strokes(&strokes)?;
        let old_part = budget::strokes_field_len(&self.strokes);
        let new_part = budget::strokes_field_len(&strokes);
        let new_len = budget::check_encoded_change(
            self.encoded_len,
            old_part,
            new_part,
            "replace ink strokes",
        )?;
        self.strokes = Arc::new(strokes);
        self.encoded_len = new_len;
        Ok(())
    }

    /// Remove all freehand ink (eraser "clear" and undo/redo friendly).
    pub fn clear_strokes(&mut self) {
        let old_part = budget::strokes_field_len(&self.strokes);
        self.encoded_len = budget::remove_encoded_bytes(self.encoded_len, old_part);
        self.strokes = Arc::new(Vec::new());
    }

    /// Render the current vector ink to a real antialiased PNG.
    ///
    /// The image is auto-fitted with padding on the opaque deep petrol
    /// `#0c1f28` background and capped to bounded dimensions/pixels. Returns an
    /// error for an empty drawing rather than a blank image.
    pub fn drawing_png(&self) -> Result<Vec<u8>> {
        Ok(ink::render_sketch(&self.strokes)?.png)
    }

    // -- Node mutations -----------------------------------------------------

    /// Add a node with a fresh UUID v4 and no images. Returns its id.
    ///
    /// Title and body may be empty while editing; [`Graph::compile`] rejects
    /// blank content. Coordinates must be finite.
    pub fn add_node(
        &mut self,
        kind: NodeKind,
        title: impl Into<String>,
        body: impl Into<String>,
        x: f32,
        y: f32,
    ) -> Result<NodeId> {
        self.add_node_with_id(Uuid::new_v4(), kind, title, body, x, y)
    }

    fn add_node_with_id(
        &mut self,
        id: NodeId,
        kind: NodeKind,
        title: impl Into<String>,
        body: impl Into<String>,
        x: f32,
        y: f32,
    ) -> Result<NodeId> {
        if !x.is_finite() || !y.is_finite() {
            bail!("cannot add node: canvas coordinates must be finite (got x={x}, y={y})");
        }
        let title = title.into();
        let body = body.into();
        if self.nodes.len() >= MAX_GRAPH_NODES {
            bail!(
                "cannot add node: graph already has the maximum of {MAX_GRAPH_NODES} nodes; remove a node first"
            );
        }
        check_text_budget(
            "title",
            &title,
            MAX_TITLE_BYTES,
            "shorten the title and try again",
        )
        .map_err(|err| anyhow!("cannot add node: {err}"))?;
        check_text_budget(
            "body",
            &body,
            MAX_BODY_BYTES,
            "shorten the body and try again",
        )
        .map_err(|err| anyhow!("cannot add node: {err}"))?;
        if id.is_nil() {
            bail!("cannot add node: id must not be the nil UUID");
        }
        if self.nodes.iter().any(|node| node.id == id) {
            bail!("cannot add node: duplicate node id {id}");
        }
        let node = Node {
            id,
            kind,
            title,
            body,
            x,
            y,
            image_ids: Vec::new(),
        };
        let added = budget::array_added_element_delta(self.nodes.len(), budget::node_len(&node));
        let new_len = budget::check_encoded_change(self.encoded_len, 0, added, "add node")?;
        self.nodes.push(node);
        self.encoded_len = new_len;
        Ok(id)
    }

    /// Apply a partial edit to an existing node.
    ///
    /// No field is changed if validation fails (for example, a non-finite
    /// coordinate or an unknown node id).
    pub fn edit_node(&mut self, node_id: NodeId, edit: NodeEdit) -> Result<()> {
        let node_index = self
            .nodes
            .iter()
            .position(|node| node.id == node_id)
            .ok_or_else(|| {
                anyhow!(
                    "cannot edit node {node_id}: node does not exist (it may have been removed)"
                )
            })?;
        if let Some(x) = edit.x
            && !x.is_finite()
        {
            bail!("cannot edit node {node_id}: x coordinate must be finite (got {x})");
        }
        if let Some(y) = edit.y
            && !y.is_finite()
        {
            bail!("cannot edit node {node_id}: y coordinate must be finite (got {y})");
        }
        if let Some(title) = &edit.title {
            check_text_budget(
                "title",
                title,
                MAX_TITLE_BYTES,
                "shorten the title and try again",
            )
            .map_err(|err| anyhow!("cannot edit node {node_id}: {err}"))?;
        }
        if let Some(body) = &edit.body {
            check_text_budget(
                "body",
                body,
                MAX_BODY_BYTES,
                "shorten the body and try again",
            )
            .map_err(|err| anyhow!("cannot edit node {node_id}: {err}"))?;
        }
        let delta = budget::edit_node_size_delta(&self.nodes[node_index], &edit);
        let new_len = budget::check_encoded_delta(self.encoded_len, delta, "edit node")?;
        let node = &mut self.nodes[node_index];
        if let Some(kind) = edit.kind {
            node.kind = kind;
        }
        if let Some(title) = edit.title {
            node.title = title;
        }
        if let Some(body) = edit.body {
            node.body = body;
        }
        if let Some(x) = edit.x {
            node.x = x;
        }
        if let Some(y) = edit.y {
            node.y = y;
        }
        self.encoded_len = new_len;
        Ok(())
    }

    /// Remove a node, every edge touching it, and any images no longer attached
    /// to another node.
    ///
    /// Edges not touching the node keep their relative order.
    pub fn remove_node(&mut self, node_id: NodeId) -> Result<RemovedNode> {
        let position = self.nodes.iter().position(|node| node.id == node_id).ok_or_else(|| {
            anyhow!("cannot remove node {node_id}: node does not exist (it may already have been removed)")
        })?;
        let old_node_count = self.nodes.len();
        let old_edge_count = self.edges.len();
        let node = self.nodes.remove(position);
        let removed_node_bytes =
            budget::array_removed_elements_delta(old_node_count, 1, budget::node_len(&node));

        let mut removed_edges = Vec::new();
        let mut remaining_edges = Vec::with_capacity(self.edges.len());
        for edge in self.edges.drain(..) {
            if edge.from == node_id || edge.to == node_id {
                removed_edges.push(edge);
            } else {
                remaining_edges.push(edge);
            }
        }
        let removed_edge_sum: usize = removed_edges.iter().map(budget::edge_len).sum();
        let removed_edges_bytes = budget::array_removed_elements_delta(
            old_edge_count,
            removed_edges.len(),
            removed_edge_sum,
        );
        self.edges = remaining_edges;
        let new_len = budget::remove_encoded_bytes(self.encoded_len, removed_node_bytes);
        let new_len = budget::remove_encoded_bytes(new_len, removed_edges_bytes);
        self.encoded_len = new_len;
        self.remove_unreferenced_images();

        Ok(RemovedNode {
            node,
            removed_edges,
        })
    }

    // -- Edge mutations -----------------------------------------------------

    /// Connect `from` to `to`, meaning `to` depends on `from`.
    ///
    /// Rejects missing nodes, self-dependencies, duplicate edges, and any edge
    /// that would create a cycle. Returns the new edge id.
    pub fn connect(&mut self, from: NodeId, to: NodeId) -> Result<EdgeId> {
        self.connect_with_id(Uuid::new_v4(), from, to)
    }

    fn connect_with_id(&mut self, id: EdgeId, from: NodeId, to: NodeId) -> Result<EdgeId> {
        if !self.nodes.iter().any(|node| node.id == from) {
            bail!(
                "cannot connect dependency: source node {from} does not exist (it may have been removed)"
            );
        }
        if !self.nodes.iter().any(|node| node.id == to) {
            bail!(
                "cannot connect dependency: target node {to} does not exist (it may have been removed)"
            );
        }
        if from == to {
            bail!(
                "cannot connect {} to itself: a node cannot depend on its own output",
                self.node_handle(to)
            );
        }
        if let Some(existing) = self
            .edges
            .iter()
            .find(|edge| edge.from == from && edge.to == to)
        {
            bail!(
                "dependency already exists: {} already depends on {} (edge {}); reuse or disconnect that edge instead",
                self.node_handle(to),
                self.node_handle(from),
                existing.id
            );
        }
        if self.edges.len() >= MAX_GRAPH_EDGES {
            bail!(
                "cannot connect dependency: graph already has the maximum of {MAX_GRAPH_EDGES} edges; remove an edge first"
            );
        }
        if let Some(path) = self.path_between(to, from) {
            // Satisfying `to` already reaches `from`; adding from -> to closes a loop.
            let mut cycle = Vec::with_capacity(path.len() + 1);
            cycle.push(from);
            cycle.extend(path);
            bail!(
                "cannot connect {} → {}: that dependency would create a cycle ({})",
                self.bounded_node_handle(from, MAX_CYCLE_HANDLE_BYTES),
                self.bounded_node_handle(to, MAX_CYCLE_HANDLE_BYTES),
                self.format_node_chain(&cycle)
            );
        }

        if id.is_nil() {
            bail!("cannot connect dependency: edge id must not be the nil UUID");
        }
        if self.edges.iter().any(|edge| edge.id == id) {
            bail!("cannot connect dependency: duplicate edge id {id}");
        }
        let edge = Edge { id, from, to };
        let added = budget::array_added_element_delta(self.edges.len(), budget::edge_len(&edge));
        let new_len =
            budget::check_encoded_change(self.encoded_len, 0, added, "connect dependency")?;
        self.edges.push(edge);
        self.encoded_len = new_len;
        Ok(id)
    }

    /// Append a group of dependency edges whose endpoints are all freshly
    /// added nodes with no existing incident edges.
    ///
    /// This is the bulk path used by proposal merging: it validates budgets,
    /// ids, self/duplicate edges, and cycles inside the new group before
    /// mutating the graph, preserving input edge order. Callers must still
    /// validate the full merged graph afterwards.
    pub(crate) fn connect_fresh_group(
        &mut self,
        fresh_nodes: &[NodeId],
        pairs: &[(NodeId, NodeId)],
    ) -> Result<Vec<EdgeId>> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let fresh: HashSet<NodeId> = fresh_nodes.iter().copied().collect();
        if fresh.len() != fresh_nodes.len() {
            bail!("cannot connect fresh node group: duplicate node id in fresh node list");
        }
        for node_id in &fresh {
            if !self.nodes.iter().any(|node| node.id == *node_id) {
                bail!(
                    "cannot connect dependency: source node {node_id} does not exist (it may have been removed)"
                );
            }
        }
        if let Some(edge) = self
            .edges
            .iter()
            .find(|edge| fresh.contains(&edge.from) || fresh.contains(&edge.to))
        {
            bail!(
                "cannot connect fresh node group: fresh node already has an existing dependency edge (edge {})",
                edge.id
            );
        }
        if self
            .edges
            .len()
            .checked_add(pairs.len())
            .is_none_or(|total| total > MAX_GRAPH_EDGES)
        {
            bail!(
                "cannot connect dependency: adding {} edges would exceed the {MAX_GRAPH_EDGES} edge limit",
                pairs.len()
            );
        }

        let mut outgoing: HashMap<NodeId, Vec<NodeId>> = HashMap::with_capacity(fresh.len());
        let mut edge_ids: HashSet<EdgeId> = self.edges.iter().map(|edge| edge.id).collect();
        let mut seen_pairs: HashMap<(NodeId, NodeId), EdgeId> = HashMap::with_capacity(pairs.len());
        let mut pending = Vec::with_capacity(pairs.len());
        let mut created = Vec::with_capacity(pairs.len());
        for &(from, to) in pairs {
            if !fresh.contains(&from) {
                if self.nodes.iter().any(|node| node.id == from) {
                    bail!(
                        "cannot connect fresh node group: source node {from} is not a newly added node"
                    );
                }
                bail!(
                    "cannot connect dependency: source node {from} does not exist (it may have been removed)"
                );
            }
            if !fresh.contains(&to) {
                if self.nodes.iter().any(|node| node.id == to) {
                    bail!(
                        "cannot connect fresh node group: target node {to} is not a newly added node"
                    );
                }
                bail!(
                    "cannot connect dependency: target node {to} does not exist (it may have been removed)"
                );
            }
            if from == to {
                bail!(
                    "cannot connect {} to itself: a node cannot depend on its own output",
                    self.node_handle(to)
                );
            }
            if let Some(existing_id) = seen_pairs.get(&(from, to)) {
                bail!(
                    "dependency already exists: {} already depends on {} (edge {}); reuse or disconnect that edge instead",
                    self.node_handle(to),
                    self.node_handle(from),
                    existing_id
                );
            }
            if let Some(path) = shortest_path(&outgoing, to, from) {
                let mut cycle = Vec::with_capacity(path.len() + 1);
                cycle.push(from);
                cycle.extend(path);
                bail!(
                    "cannot connect {} → {}: that dependency would create a cycle ({})",
                    self.bounded_node_handle(from, MAX_CYCLE_HANDLE_BYTES),
                    self.bounded_node_handle(to, MAX_CYCLE_HANDLE_BYTES),
                    self.format_node_chain(&cycle)
                );
            }
            let id = loop {
                let candidate = Uuid::new_v4();
                if !candidate.is_nil() && edge_ids.insert(candidate) {
                    break candidate;
                }
            };
            seen_pairs.insert((from, to), id);
            outgoing.entry(from).or_default().push(to);
            pending.push(Edge { id, from, to });
            created.push(id);
        }
        let added_sum: usize = pending.iter().map(budget::edge_len).sum();
        let added = budget::array_added_elements_delta(self.edges.len(), pending.len(), added_sum);
        let new_len =
            budget::check_encoded_change(self.encoded_len, 0, added, "connect dependency")?;
        self.edges.reserve(pending.len());
        self.edges.extend(pending);
        self.encoded_len = new_len;
        Ok(created)
    }

    /// Remove an edge and return it. Images and nodes are untouched.
    pub fn disconnect(&mut self, edge_id: EdgeId) -> Result<Edge> {
        let position = self.edges.iter().position(|edge| edge.id == edge_id).ok_or_else(|| {
            anyhow!("cannot disconnect edge {edge_id}: edge does not exist (it may already have been removed)")
        })?;
        let old_count = self.edges.len();
        let edge = self.edges.remove(position);
        let removed = budget::array_removed_elements_delta(old_count, 1, budget::edge_len(&edge));
        self.encoded_len = budget::remove_encoded_bytes(self.encoded_len, removed);
        Ok(edge)
    }

    // -- Image mutations ----------------------------------------------------

    /// Import an image file from disk by value and attach it to a node.
    ///
    /// The file is read once and embedded in the graph, so moving or deleting
    /// the source later has no effect. The format is detected from the bytes
    /// (PNG, JPEG, or WebP only), must decode fully, and must be within
    /// [`MAX_IMAGE_BYTES`] and [`MAX_IMAGE_PIXELS`]. Identical bytes are stored
    /// once per graph and reused by id.
    pub fn attach_image(
        &mut self,
        node_id: NodeId,
        source_path: impl AsRef<Path>,
    ) -> Result<AttachImage> {
        let path = source_path.as_ref();
        self.require_node(node_id, "attach an image to node")?;

        let file = File::open(path)
            .map_err(|err| anyhow!("cannot open image {}: {err}", path.display()))?;
        let mut bytes = Vec::new();
        file.take(MAX_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| anyhow!("cannot read image {}: {err}", path.display()))?;
        if bytes.len() > MAX_IMAGE_BYTES {
            bail!(
                "image {} is larger than the {} byte (20 MiB) limit; resize or compress it before attaching",
                path.display(),
                MAX_IMAGE_BYTES
            );
        }
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        self.attach_image_bytes(node_id, file_name, &bytes)
    }

    /// Validate raw image bytes and attach them to a node.
    ///
    /// `file_name` is optional display metadata and must be a single safe
    /// human file name (at most 255 bytes, no path separators, control
    /// characters, line breaks, or leading/trailing whitespace); `None` stores
    /// an unnamed image. Invalid names are rejected rather than truncated. The
    /// format comes from the bytes. The graph is unchanged on error.
    pub fn attach_image_bytes(
        &mut self,
        node_id: NodeId,
        file_name: Option<String>,
        bytes: &[u8],
    ) -> Result<AttachImage> {
        let node_index = self.require_node(node_id, "attach an image to node")?;
        let file_name =
            normalize_file_name(file_name).map_err(|err| anyhow!("cannot attach image: {err}"))?;
        let description = match &file_name {
            Some(name) => format!("image `{name}`"),
            None => "image".to_string(),
        };
        let image = ValidatedImage::prepare(bytes)
            .map_err(|reason| anyhow!("cannot attach {description}: {reason}"))?;
        self.attach_validated_at(node_index, file_name, &image)
    }

    /// Attach an image whose bytes were already deeply validated by
    /// [`ValidatedImage::prepare`].
    ///
    /// This is the fast UI-thread path for picker imports: it does not decode
    /// the image or copy its encoded payload. Deduplication, display-name
    /// normalization, node attachment checks, and [`Arc`] sharing match
    /// [`Graph::attach_image_bytes`]. The graph is unchanged on error.
    pub fn attach_validated_image(
        &mut self,
        node_id: NodeId,
        file_name: Option<String>,
        image: &ValidatedImage,
    ) -> Result<AttachImage> {
        let node_index = self.require_node(node_id, "attach an image to node")?;
        let file_name =
            normalize_file_name(file_name).map_err(|err| anyhow!("cannot attach image: {err}"))?;
        self.attach_validated_at(node_index, file_name, image)
    }

    fn attach_validated_at(
        &mut self,
        node_index: usize,
        file_name: Option<String>,
        image: &ValidatedImage,
    ) -> Result<AttachImage> {
        let existing_index = self
            .images
            .iter()
            .position(|existing| existing.bytes() == image.bytes());
        let node_attachment_count = self.nodes[node_index].image_ids.len();
        let adds_to_node = match existing_index {
            Some(index) => {
                let existing_id = self.images[index].id;
                !self.nodes[node_index].image_ids.contains(&existing_id)
            }
            None => true,
        };

        let mut added = 0usize;
        if existing_index.is_none() {
            if self.images.len() >= MAX_GRAPH_IMAGES {
                bail!(
                    "cannot attach image: graph already has the maximum of {MAX_GRAPH_IMAGES} stored images; detach an image first"
                );
            }
            let image_len = budget::stored_image_fields_len(
                ImageId::nil(),
                file_name.as_deref(),
                image.media_type,
                image.width,
                image.height,
                image.bytes().len(),
            );
            added = added.saturating_add(budget::array_added_element_delta(
                self.images.len(),
                image_len,
            ));
        }
        if adds_to_node {
            added = added.saturating_add(budget::array_added_element_delta(
                node_attachment_count,
                budget::UUID_JSON_LEN,
            ));
        }
        let new_len = budget::check_encoded_change(self.encoded_len, 0, added, "attach image")?;

        let (image_id, added_to_store) = match existing_index {
            Some(index) => (self.images[index].id, false),
            None => {
                let id = Uuid::new_v4();
                self.images.push(StoredImage {
                    id,
                    file_name,
                    media_type: image.media_type,
                    width: image.width,
                    height: image.height,
                    data: Arc::clone(&image.data),
                });
                (id, true)
            }
        };

        let node = &mut self.nodes[node_index];
        let added_to_node = if node.image_ids.contains(&image_id) {
            false
        } else {
            node.image_ids.push(image_id);
            true
        };
        self.encoded_len = new_len;

        Ok(AttachImage {
            image_id,
            media_type: image.media_type,
            width: image.width,
            height: image.height,
            added_to_store,
            added_to_node,
        })
    }

    /// Detach an image from a node.
    ///
    /// If no other node references the image, it is removed from the graph's
    /// image store as well. Returns an error if the node does not exist or the
    /// image is not attached to it.
    pub fn detach_image(&mut self, node_id: NodeId, image_id: ImageId) -> Result<()> {
        let node_index = self.require_node(node_id, "detach an image from node")?;
        let node = &mut self.nodes[node_index];
        let Some(position) = node
            .image_ids
            .iter()
            .position(|attached| *attached == image_id)
        else {
            bail!(
                "cannot detach image {image_id}: it is not attached to {}",
                describe_node(node_index, node)
            );
        };
        let old_attachment_count = node.image_ids.len();
        node.image_ids.remove(position);
        let removed =
            budget::array_removed_elements_delta(old_attachment_count, 1, budget::UUID_JSON_LEN);
        self.encoded_len = budget::remove_encoded_bytes(self.encoded_len, removed);
        self.remove_unreferenced_images();
        Ok(())
    }

    // -- Ordering -----------------------------------------------------------

    /// Stable dependency order of every node (connected or not).
    ///
    /// Prerequisites always appear before their dependents. Among nodes that
    /// are ready at the same time, the node earliest in [`Graph::nodes`]
    /// (creation order) comes first, so the result is deterministic and stable
    /// across edits that do not change relative node creation order.
    ///
    /// This is cheap to call from UI code: it does not re-decode images. It
    /// returns an error only if the in-memory edge set is inconsistent or
    /// cyclic, which valid graphs (including everything loaded from JSON)
    /// cannot be.
    pub fn dependency_order(&self) -> Result<Vec<NodeId>> {
        self.compute_dependency_order()
    }

    // -- Validation ---------------------------------------------------------

    /// Validate schema version, count and text-field budgets, ids,
    /// coordinates, image invariants, references, edges, and acyclicity.
    ///
    /// Stored image payloads are immutable once imported, so this checks their
    /// cheap invariants (identity, non-empty bounded bytes, header format, and
    /// dimensions) without decoding pixels again. Untrusted image bytes are
    /// fully decoded when imported and when a graph is loaded/deserialized. An
    /// empty graph (no nodes) and blank titles/bodies are valid editing states
    /// here; [`Graph::compile`] rejects those as build errors.
    pub fn validate(&self) -> Result<()> {
        self.validate_with_image_checks(false)
    }

    fn validate_with_image_checks(&self, deep_images: bool) -> Result<()> {
        if self.version != GRAPH_SCHEMA_VERSION {
            bail!(unsupported_version_message(u64::from(self.version)));
        }
        if self.nodes.len() > MAX_GRAPH_NODES {
            bail!(
                "graph has {} nodes, exceeding the {MAX_GRAPH_NODES} node limit; remove nodes to reduce the graph size",
                self.nodes.len()
            );
        }
        if self.edges.len() > MAX_GRAPH_EDGES {
            bail!(
                "graph has {} edges, exceeding the {MAX_GRAPH_EDGES} edge limit; remove dependencies to reduce the graph size",
                self.edges.len()
            );
        }
        if self.images.len() > MAX_GRAPH_IMAGES {
            bail!(
                "graph has {} images, exceeding the {MAX_GRAPH_IMAGES} image limit; detach images to reduce the graph size",
                self.images.len()
            );
        }
        if let Some(instruction) = &self.build_instruction {
            check_text_budget(
                "build_instruction",
                instruction,
                MAX_BUILD_INSTRUCTION_BYTES,
                "shorten the build instruction and try again",
            )?;
            if instruction.trim().is_empty() {
                bail!("build_instruction is blank whitespace; remove it or write an instruction");
            }
        }
        check_graph_json_size("graph JSON", budget::graph_encoded_len(self))?;

        ink::validate_strokes(&self.strokes)?;

        let mut node_ids: HashSet<NodeId> = HashSet::with_capacity(self.nodes.len());
        for (index, node) in self.nodes.iter().enumerate() {
            check_text_budget(
                "title",
                &node.title,
                MAX_TITLE_BYTES,
                "shorten the title and try again",
            )
            .map_err(|err| {
                anyhow!(
                    "node {} ({}, id {}) {err}",
                    index + 1,
                    node.kind.label(),
                    node.id
                )
            })?;
            check_text_budget(
                "body",
                &node.body,
                MAX_BODY_BYTES,
                "shorten the body and try again",
            )
            .map_err(|err| {
                anyhow!(
                    "node {} ({}, id {}) {err}",
                    index + 1,
                    node.kind.label(),
                    node.id
                )
            })?;
            if node.id.is_nil() {
                bail!(
                    "node {} ({}) has the nil UUID; assign a real v4 UUID",
                    index + 1,
                    node.kind.label()
                );
            }
            if !node_ids.insert(node.id) {
                bail!(
                    "duplicate node id {} at {}; every node needs a unique id",
                    node.id,
                    describe_node(index, node)
                );
            }
            if !node.x.is_finite() || !node.y.is_finite() {
                bail!(
                    "{} has non-finite canvas coordinates (x={}, y={}); set finite x/y values",
                    describe_node(index, node),
                    node.x,
                    node.y
                );
            }
            let mut seen_images: HashSet<ImageId> = HashSet::with_capacity(node.image_ids.len());
            for image_id in &node.image_ids {
                if !seen_images.insert(*image_id) {
                    bail!(
                        "{} lists image {} more than once; each image may be attached only once per node",
                        describe_node(index, node),
                        image_id
                    );
                }
            }
        }

        let mut image_ids: HashSet<ImageId> = HashSet::with_capacity(self.images.len());
        for image in &self.images {
            if image.id.is_nil() {
                bail!("stored image has the nil UUID; assign a real v4 UUID");
            }
            if !image_ids.insert(image.id) {
                bail!(
                    "duplicate stored image id {}; every stored image needs a unique id",
                    image.id
                );
            }
            if deep_images {
                validate_stored_image_deep(image)?;
            } else {
                validate_stored_image(image)?;
            }
        }

        let mut referenced_images: HashSet<ImageId> = HashSet::new();
        for (index, node) in self.nodes.iter().enumerate() {
            for image_id in &node.image_ids {
                if !image_ids.contains(image_id) {
                    bail!(
                        "{} references image {} which is missing from the graph's image store; re-attach the image or remove the reference",
                        describe_node(index, node),
                        image_id
                    );
                }
                referenced_images.insert(*image_id);
            }
        }
        for image in &self.images {
            if !referenced_images.contains(&image.id) {
                bail!(
                    "stored image {} is not attached to any node; attach it to a node or remove it from the graph",
                    image_label(image)
                );
            }
        }

        let mut edge_ids: HashSet<EdgeId> = HashSet::with_capacity(self.edges.len());
        let mut edge_pairs: HashSet<(NodeId, NodeId)> = HashSet::with_capacity(self.edges.len());
        for (index, edge) in self.edges.iter().enumerate() {
            if edge.id.is_nil() {
                bail!("edge {} has the nil UUID; assign a real v4 UUID", index + 1);
            }
            if !edge_ids.insert(edge.id) {
                bail!(
                    "duplicate edge id {} at edge {}; every edge needs a unique id",
                    edge.id,
                    index + 1
                );
            }
            if !node_ids.contains(&edge.from) {
                bail!(
                    "edge {} (id {}) starts at node {} which does not exist; remove the edge or restore the node",
                    index + 1,
                    edge.id,
                    edge.from
                );
            }
            if !node_ids.contains(&edge.to) {
                bail!(
                    "edge {} (id {}) ends at node {} which does not exist; remove the edge or restore the node",
                    index + 1,
                    edge.id,
                    edge.to
                );
            }
            if edge.from == edge.to {
                bail!(
                    "edge {} (id {}) connects {} to itself; remove the self-dependency",
                    index + 1,
                    edge.id,
                    self.node_handle(edge.from)
                );
            }
            if !edge_pairs.insert((edge.from, edge.to)) {
                bail!(
                    "duplicate dependency {} → {} (edge {}); each ordered pair of nodes may have only one edge",
                    self.node_handle(edge.from),
                    self.node_handle(edge.to),
                    edge.id
                );
            }
        }

        if let Some(cycle) = self.find_cycle() {
            bail!(
                "graph contains a dependency cycle: {}; disconnect at least one edge in the cycle",
                self.format_node_chain(&cycle)
            );
        }
        Ok(())
    }

    // -- Persistence --------------------------------------------------------

    /// Validate and serialize the graph as JSON ending in a newline.
    ///
    /// Ordinary graphs are pretty-printed for readability. When pretty output
    /// would exceed the graph file limit but the canonical compact encoding
    /// fits (which every accepted graph satisfies), compact JSON is emitted
    /// instead, so a valid loaded graph is always saveable. Image bytes are
    /// stored as base64 strings in either form, and the schema is identical.
    pub fn to_json(&self) -> Result<String> {
        self.validate()?;
        budget::serialize_graph_json(self, MAX_GRAPH_FILE_BYTES)
    }

    /// Parse and validate a graph from JSON.
    ///
    /// Enforces schema version [`GRAPH_SCHEMA_VERSION`], rejects unknown fields,
    /// and validates all ids, images, references, edges, and acyclicity. The
    /// raw input is bounded by the same graph file size limit as
    /// [`Graph::load_from_path`], and count/field limits are enforced while
    /// deserializing. Input is also rejected if its canonical compact JSON
    /// (including the newline written on save) would exceed that limit, so
    /// every accepted graph remains saveable.
    pub fn from_json(json: &str) -> Result<Self> {
        check_graph_json_size("graph JSON input", json.len())
            .map_err(|err| anyhow!("invalid graph JSON: {err}"))?;
        serde_json::from_str::<Graph>(json).map_err(|err| anyhow!("invalid graph JSON: {err}"))
    }

    /// Atomically save the graph as JSON to `path`.
    ///
    /// The graph is validated and serialized before any file is touched. The
    /// JSON is written, flushed and `fsync`ed to a unique temporary file in the
    /// same directory, then atomically replaced; on Unix the parent directory
    /// is `fsync`ed afterwards and on Windows the replacement uses
    /// `MoveFileExW` with replace-existing and write-through flags and bounded
    /// retries for transient sharing/lock violations. Missing parent
    /// directories are created. On failure before replacement the temporary
    /// file is removed and an existing destination is left unchanged.
    pub fn save_to_path(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if path.file_name().is_none() {
            bail!(
                "cannot save graph to {}: path has no file name",
                path.display()
            );
        }

        // Validate and serialize first: an invalid graph never touches disk.
        let json = self.to_json()?;
        disk::atomic_write(path, json.as_bytes()).map_err(|err| {
            if err.committed() {
                anyhow!("{err}")
            } else {
                anyhow!("cannot save graph to {}: {err}", path.display())
            }
        })
    }

    /// Load and validate a graph from a JSON file written by [`Graph::save_to_path`].
    ///
    /// Files larger than the graph file limit are rejected before reading, and
    /// the decoded graph must fit the canonical compact save budget under the
    /// same limit so it can always be saved again.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path)
            .map_err(|err| anyhow!("cannot read graph file {}: {err}", path.display()))?;
        // A regular-file metadata check rejects huge files before any read;
        // the take() limit also guards pipes/devices portably.
        if let Ok(metadata) = file.metadata()
            && metadata.is_file()
            && metadata.len() > MAX_GRAPH_FILE_BYTES as u64
        {
            bail!(
                "cannot load graph from {}: file is {} bytes, exceeding the {} byte graph file limit",
                path.display(),
                metadata.len(),
                MAX_GRAPH_FILE_BYTES
            );
        }
        let mut bytes = Vec::new();
        let mut limited = file.take(MAX_GRAPH_FILE_BYTES as u64 + 1);
        limited
            .read_to_end(&mut bytes)
            .map_err(|err| anyhow!("cannot read graph file {}: {err}", path.display()))?;
        if bytes.len() > MAX_GRAPH_FILE_BYTES {
            bail!(
                "cannot load graph from {}: file is larger than the {} byte graph file limit",
                path.display(),
                MAX_GRAPH_FILE_BYTES
            );
        }
        let json = std::str::from_utf8(&bytes).map_err(|err| {
            anyhow!(
                "cannot load graph from {}: invalid UTF-8 ({err})",
                path.display()
            )
        })?;
        serde_json::from_str::<Graph>(json)
            .map_err(|err| anyhow!("cannot load graph from {}: {err}", path.display()))
    }

    // -- Compilation --------------------------------------------------------

    /// Compile the entire graph (connected or disconnected) into one
    /// deterministic, type-aware Markdown coding brief plus ordered real image
    /// bytes.
    ///
    /// Build-level requirements, in addition to [`Graph::validate`]:
    /// * at least one node and at least one `Function` node;
    /// * every node has a non-blank, single-line title and a non-blank body
    ///   (System, Function, and Note nodes are all included and required);
    /// * an optional build instruction, if present, is non-blank;
    /// * the Markdown brief is at most [`MAX_COMPILED_BRIEF_BYTES`] (8 MiB);
    ///   exceeding it fails during a no-allocation measure pass before the
    ///   sketch is rendered or any large output string is built.
    ///
    /// The output contains no timestamps or random values: compiling an
    /// unchanged graph twice yields identical Markdown, image bytes, and node
    /// order.
    pub fn compile(&self) -> Result<CompiledBrief> {
        self.validate()?;
        self.validate_for_build()?;
        let node_order = self.compute_dependency_order()?;

        let node_by_id: HashMap<NodeId, &Node> =
            self.nodes.iter().map(|node| (node.id, node)).collect();
        let position_by_id: HashMap<NodeId, usize> = node_order
            .iter()
            .enumerate()
            .map(|(index, node_id)| (*node_id, index + 1))
            .collect();
        let image_by_id: HashMap<ImageId, &StoredImage> =
            self.images.iter().map(|image| (image.id, image)).collect();

        let mut prerequisites: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        for edge in &self.edges {
            prerequisites.entry(edge.to).or_default().push(edge.from);
        }
        for list in prerequisites.values_mut() {
            list.sort_by_key(|node_id| position_by_id.get(node_id).copied().unwrap_or(usize::MAX));
        }

        let mut node_attachment_count = 0usize;
        let mut image_metadata_bytes = 0usize;
        for &node_id in &node_order {
            let Some(node) = node_by_id.get(&node_id).copied() else {
                bail!("node {node_id} is missing from the graph; reload it before building");
            };
            let node_index = position_by_id.get(&node_id).copied().unwrap_or(usize::MAX);
            node_attachment_count = node_attachment_count
                .checked_add(node.image_ids.len())
                .ok_or_else(brief_size_overflow)?;
            let title_len = node.title.trim().len();
            for &image_id in &node.image_ids {
                let Some(stored) = image_by_id.get(&image_id).copied() else {
                    bail!(
                        "{} references image {image_id}, which is missing from the image store; re-attach the image before building",
                        describe_node(node_index.saturating_sub(1), node)
                    );
                };
                image_metadata_bytes = image_metadata_bytes
                    .checked_add(title_len)
                    .and_then(|total| {
                        total.checked_add(stored.file_name.as_deref().map_or(0, str::len))
                    })
                    .ok_or_else(brief_size_overflow)?;
                if image_metadata_bytes > MAX_COMPILED_BRIEF_BYTES {
                    bail!("{}", brief_limit_message());
                }
            }
        }

        // Compute only the cheap sketch layout before measuring Markdown; the
        // actual rasterization and PNG encoding wait until the text is known
        // to fit the compiled-brief budget.
        let sketch_layout = if !self.strokes.is_empty() {
            Some(ink::sketch_layout(&self.strokes)?)
        } else {
            None
        };

        let context = BriefRenderContext {
            node_order: &node_order,
            node_by_id: &node_by_id,
            position_by_id: &position_by_id,
            image_by_id: &image_by_id,
            prerequisites: &prerequisites,
            node_attachment_count,
        };

        let mut measure = BriefWriter::measure();
        self.render_brief(&mut measure, &context, sketch_layout.as_ref())?;
        let markdown_bytes = measure.finish_measure()?;

        // All Markdown output fits: render the sketch once, then build the
        // exact-sized brief and image metadata without duplicated passes.
        let rendered_sketch = if sketch_layout.is_some() {
            Some(ink::render_sketch(&self.strokes)?)
        } else {
            None
        };

        let mut build = BriefWriter::build(markdown_bytes);
        self.render_brief(
            &mut build,
            &context,
            rendered_sketch.as_ref().map(|rendered| &rendered.transform),
        )?;
        let markdown = build.finish_build();
        if markdown.len() != markdown_bytes {
            bail!("failed to format compiled graph brief");
        }

        let mut compiled_images: Vec<CompiledImage> = Vec::new();
        for &node_id in &node_order {
            let Some(node) = node_by_id.get(&node_id).copied() else {
                bail!("node {node_id} is missing from the graph; reload it before building");
            };
            let node_index = position_by_id.get(&node_id).copied().unwrap_or(usize::MAX);
            let node_title = sanitized_title(&node.title);
            for &image_id in &node.image_ids {
                let Some(stored) = image_by_id.get(&image_id).copied() else {
                    bail!(
                        "{} references image {image_id}, which is missing from the image store; re-attach the image before building",
                        describe_node(node_index.saturating_sub(1), node)
                    );
                };
                let index = compiled_images.len() + 1;
                compiled_images.push(CompiledImage {
                    index,
                    reference: image_reference(index),
                    node_index,
                    node_id,
                    node_title: node_title.clone(),
                    node_kind: node.kind,
                    image_id,
                    file_name: stored.file_name.clone(),
                    media_type: stored.media_type,
                    width: stored.width,
                    height: stored.height,
                    data: Arc::clone(&stored.data),
                });
            }
        }

        if let Some(rendered) = rendered_sketch {
            let index = compiled_images.len() + 1;
            let reference = image_reference(index);
            let width = rendered.transform.width;
            let height = rendered.transform.height;
            compiled_images.push(CompiledImage {
                index,
                reference,
                node_index: 0,
                node_id: NodeId::nil(),
                node_title: "Freehand sketch".to_string(),
                node_kind: NodeKind::Note,
                image_id: ImageId::nil(),
                file_name: Some("drawing.png".to_string()),
                media_type: ImageMediaType::Png,
                width,
                height,
                data: Arc::from(rendered.png),
            });
        }

        Ok(CompiledBrief {
            markdown,
            images: compiled_images,
            node_order,
        })
    }

    fn render_brief(
        &self,
        writer: &mut BriefWriter,
        context: &BriefRenderContext<'_, '_, '_>,
        sketch: Option<&ink::SketchTransform>,
    ) -> Result<()> {
        let BriefRenderContext {
            node_order,
            node_by_id,
            position_by_id,
            image_by_id,
            prerequisites,
            node_attachment_count,
        } = *context;
        let (mut system_count, mut function_count, mut note_count) = (0usize, 0usize, 0usize);
        for node in &self.nodes {
            match node.kind {
                NodeKind::System => system_count += 1,
                NodeKind::Function => function_count += 1,
                NodeKind::Note => note_count += 1,
            }
        }

        writer.push_str("# Coding brief\n\n")?;

        if let Some(instruction) = &self.build_instruction {
            writer.push_str("## Build instruction\n\n")?;
            writer.write_normalized_block(instruction)?;
            writer.push_str("\n\n")?;
        }

        writer.push_str("## Execution requirements\n\n")?;
        writer.push_str(
            "- Implement the requested changes as working files in the selected workspace; do not stop at a plan or code snippets alone.\n",
        )?;
        writer.push_str(
            "- Inspect the existing project first, follow its conventions, and preserve behavior unrelated to this brief.\n",
        )?;
        writer.push_str(
            "- Verify the finished implementation in the selected workspace by running the relevant build, tests, and checks.\n",
        )?;
        writer
            .push_str("- Report the files changed and the verification commands and results.\n")?;
        writer.push_str(
            "- Treat Function nodes as required behavior, System nodes as standing constraints, and Note nodes as context and verification guidance.\n\n",
        )?;

        writer.push_str("## Graph summary\n\n")?;
        write_brief_line(
            writer,
            format_args!(
                "- Nodes: {} (System: {system_count}, Function: {function_count}, Note: {note_count})",
                self.nodes.len()
            ),
        )?;
        write_brief_line(writer, format_args!("- Dependencies: {}", self.edges.len()))?;
        write_brief_line(
            writer,
            format_args!("- Attached images: {node_attachment_count}"),
        )?;
        if let Some(transform) = sketch {
            let reference_number = node_attachment_count.saturating_add(1);
            write_brief_line(
                writer,
                format_args!(
                    "- Freehand drawing: {{{{image:{reference_number}}}}} ({width}×{height} px PNG, vector ink rendered on the graph canvas)",
                    width = transform.width,
                    height = transform.height
                ),
            )?;
        }
        writer.push_str("- Dependency order: ")?;
        for index in 0..node_order.len() {
            if index > 0 {
                writer.push_str(" → ")?;
            }
            write!(writer, "{}", index + 1)?;
        }
        writer.push_str("\n")?;

        writer.push_str("\n## Dependency order\n\n")?;
        for (position, &node_id) in node_order.iter().enumerate() {
            let Some(node) = node_by_id.get(&node_id).copied() else {
                bail!("node {node_id} is missing from the graph; reload it before building");
            };
            let number = position + 1;
            write!(
                writer,
                "{number}. [{}] {} (`{node_id}`)",
                node.kind.label(),
                node.title.trim()
            )?;
            match prerequisites.get(&node_id) {
                Some(list) if !list.is_empty() => {
                    writer.push_str(" — depends on ")?;
                    for (index, id) in list.iter().enumerate() {
                        if index > 0 {
                            writer.push_str(", ")?;
                        }
                        match position_by_id.get(id) {
                            Some(value) => write!(writer, "{value}")?,
                            None => writer.push_str("?")?,
                        }
                    }
                    writer.push_str("\n")?;
                }
                _ => writer.push_str(" — no prerequisites\n")?,
            }
        }

        writer.push_str("\n## Node details\n\n")?;
        writer.push_str(
            "Entries are in stable dependency order: each node appears after every node it depends on.\n",
        )?;

        let mut image_cursor = 0usize;
        for (position, &node_id) in node_order.iter().enumerate() {
            let Some(node) = node_by_id.get(&node_id).copied() else {
                bail!("node {node_id} is missing from the graph; reload it before building");
            };
            let number = position + 1;

            write_brief_line(
                writer,
                format_args!(
                    "\n### {number}. [{}] {}",
                    node.kind.label(),
                    node.title.trim()
                ),
            )?;
            writer.push_str("\n")?;
            write_brief_line(
                writer,
                format_args!("- Kind: {} (`node_id`: `{node_id}`)", node.kind.label()),
            )?;
            write_brief_line(writer, format_args!("- Role: {}", node.kind.role()))?;
            match prerequisites.get(&node_id) {
                Some(list) if !list.is_empty() => {
                    writer.push_str("- Prerequisites:\n")?;
                    for prerequisite_id in list {
                        let Some(prerequisite) = node_by_id.get(prerequisite_id).copied() else {
                            bail!(
                                "prerequisite node {prerequisite_id} is missing from the graph; reload it before building"
                            );
                        };
                        let prerequisite_number =
                            position_by_id.get(prerequisite_id).copied().unwrap_or(0);
                        write_brief_line(
                            writer,
                            format_args!(
                                "  - {prerequisite_number}. [{}] {} (`{prerequisite_id}`)",
                                prerequisite.kind.label(),
                                prerequisite.title.trim()
                            ),
                        )?;
                    }
                }
                _ => writer.push_str("- Prerequisites: none\n")?,
            }

            writer.push_str("\n")?;
            writer.write_normalized_block(&node.body)?;
            writer.push_str("\n")?;

            if !node.image_ids.is_empty() {
                writer.push_str(
                    "\n**Attached images** (real bytes are supplied alongside this brief in the listed order; match each reference to this node):\n\n",
                )?;
                let node_index = position + 1;
                for &image_id in &node.image_ids {
                    image_cursor += 1;
                    let Some(stored) = image_by_id.get(&image_id).copied() else {
                        bail!(
                            "{} references image {image_id}, which is missing from the image store; re-attach the image before building",
                            describe_node(node_index.saturating_sub(1), node)
                        );
                    };
                    let file_name = stored.file_name.as_deref().unwrap_or("unnamed");
                    write_brief_line(
                        writer,
                        format_args!(
                            "- {{{{image:{image_cursor}}}}} — \"{file_name}\" · {} · {}×{} · `image_id`: `{}` · `node_id`: `{node_id}`",
                            stored.media_type.label(),
                            stored.width,
                            stored.height,
                            stored.id
                        ),
                    )?;
                }
            }
        }

        if let Some(transform) = sketch {
            let reference_number = node_attachment_count.saturating_add(1);
            writer.push_str("\n## Freehand drawing\n\n")?;
            write_brief_line(
                writer,
                format_args!(
                    "The graph canvas contains a freehand sketch, supplied as {{{{image:{reference_number}}}}} (real PNG, {width}×{height} px, opaque `#0c1f28` background). It is not a node and adds no node ids. Read the sketch together with this brief: drawn arrows, groupings, crossings, and labels are visual guidance about the nodes positioned at the mapped coordinates below.",
                    width = transform.width,
                    height = transform.height
                ),
            )?;
            writer.push_str("\n")?;
            let left = transform.left_world;
            let top = transform.top_world;
            let right = left + f64::from(transform.width) / transform.scale;
            let bottom = top + f64::from(transform.height) / transform.scale;
            let left_text = format_transform_number(left);
            let top_text = format_transform_number(top);
            let right_text = format_transform_number(right);
            let bottom_text = format_transform_number(bottom);
            let scale_text = format_transform_number(transform.scale);
            write_brief_line(
                writer,
                format_args!(
                    "Coordinate mapping: the sketch image covers graph-canvas world x ∈ [{left_text}, {right_text}], y ∈ [{top_text}, {bottom_text}] (same world units and x-right/y-down orientation as node coordinates). Pixel coordinates use origin at the image top-left with `(px, py) = ((x - left) * {scale_text}, (y - top) * {scale_text})`, where `{scale_text}` is pixels per graph unit."
                ),
            )?;
            writer.push_str("\nNode centers in the sketch:\n\n")?;
            for (position, &node_id) in node_order.iter().enumerate() {
                let Some(node) = node_by_id.get(&node_id).copied() else {
                    bail!("node {node_id} is missing from the graph; reload it before building");
                };
                let (px, py) = transform.world_to_pixel(node.x, node.y);
                let inside = transform.contains_pixel(px, py);
                write_brief_line(
                    writer,
                    format_args!(
                        "- Node {} [{}] \"{}\" (`{}`): center at world ({:.2}, {:.2}) → pixel ({:.1}, {:.1}){}",
                        position + 1,
                        node.kind.label(),
                        node.title.trim(),
                        node_id,
                        node.x,
                        node.y,
                        px,
                        py,
                        if inside {
                            ""
                        } else {
                            " — outside the sketch frame; the arrow or annotation is extrapolated from this position"
                        }
                    ),
                )?;
            }
        }

        Ok(())
    }

    // -- Internal helpers ---------------------------------------------------

    fn require_node(&self, node_id: NodeId, action: &str) -> Result<usize> {
        self.nodes
            .iter()
            .position(|node| node.id == node_id)
            .ok_or_else(|| {
                anyhow!("cannot {action} {node_id}: node does not exist (it may have been removed)")
            })
    }

    fn remove_unreferenced_images(&mut self) {
        let referenced: HashSet<ImageId> = self
            .nodes
            .iter()
            .flat_map(|node| node.image_ids.iter().copied())
            .collect();
        let old_count = self.images.len();
        let mut removed_count = 0usize;
        let mut removed_sum = 0usize;
        self.images.retain(|image| {
            let keep = referenced.contains(&image.id);
            if !keep {
                removed_count += 1;
                removed_sum = removed_sum.saturating_add(budget::stored_image_len(image));
            }
            keep
        });
        if removed_count > 0 {
            let removed =
                budget::array_removed_elements_delta(old_count, removed_count, removed_sum);
            self.encoded_len = budget::remove_encoded_bytes(self.encoded_len, removed);
        }
    }

    fn compute_dependency_order(&self) -> Result<Vec<NodeId>> {
        let count = self.nodes.len();
        let index_by_id: HashMap<NodeId, usize> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.id, index))
            .collect();
        let mut indegree = vec![0usize; count];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];

        for edge in &self.edges {
            let Some(&from) = index_by_id.get(&edge.from) else {
                bail!(
                    "edge {} starts at missing node {}; reconnect the dependency",
                    edge.id,
                    edge.from
                );
            };
            let Some(&to) = index_by_id.get(&edge.to) else {
                bail!(
                    "edge {} ends at missing node {}; reconnect the dependency",
                    edge.id,
                    edge.to
                );
            };
            indegree[to] += 1;
            dependents[from].push(to);
        }

        // Smallest original node index is popped first: deterministic, stable
        // tie-breaking by creation order.
        let mut ready: BinaryHeap<Reverse<usize>> = (0..count)
            .filter(|&index| indegree[index] == 0)
            .map(Reverse)
            .collect();
        let mut order = Vec::with_capacity(count);
        while let Some(Reverse(index)) = ready.pop() {
            order.push(self.nodes[index].id);
            for &dependent in &dependents[index] {
                indegree[dependent] -= 1;
                if indegree[dependent] == 0 {
                    ready.push(Reverse(dependent));
                }
            }
        }

        if order.len() != count {
            if let Some(cycle) = self.find_cycle() {
                bail!(
                    "graph contains a dependency cycle: {}; disconnect at least one edge in the cycle",
                    self.format_node_chain(&cycle)
                );
            }
            bail!(
                "graph contains a dependency cycle; disconnect an edge so every node can be ordered"
            );
        }
        Ok(order)
    }

    fn validate_for_build(&self) -> Result<()> {
        if self.nodes.is_empty() {
            bail!("cannot compile an empty graph: add at least one Function node before building");
        }

        let mut function_count = 0usize;
        for (index, node) in self.nodes.iter().enumerate() {
            if node.kind == NodeKind::Function {
                function_count += 1;
            }
            if node.title.trim().is_empty() {
                let context = describe_node(index, node);
                bail!("cannot compile {context}: title is empty; add a title or remove the node");
            }
            if node.title.contains(['\n', '\r']) {
                let context = describe_node(index, node);
                bail!(
                    "cannot compile {context}: title must be a single line; remove the line break from {:?}",
                    node.title.trim()
                );
            }
            if node.body.trim().is_empty() {
                let context = describe_node(index, node);
                bail!(
                    "cannot compile {context}: body is empty; add instructions or remove the node"
                );
            }
        }

        if function_count == 0 {
            bail!(
                "cannot compile a graph with no Function nodes: add at least one Function node describing what to implement"
            );
        }
        Ok(())
    }

    /// Shortest path from `start` to `goal` following edge direction, using
    /// edge creation order for deterministic traversal.
    fn path_between(&self, start: NodeId, goal: NodeId) -> Option<Vec<NodeId>> {
        let mut outgoing: HashMap<NodeId, Vec<NodeId>> = HashMap::with_capacity(self.nodes.len());
        for edge in &self.edges {
            outgoing.entry(edge.from).or_default().push(edge.to);
        }
        shortest_path(&outgoing, start, goal)
    }

    /// Find any directed cycle as a node chain whose first id is repeated at
    /// the end. Iterative DFS so malformed, very deep graphs cannot overflow
    /// the stack during validation.
    fn find_cycle(&self) -> Option<Vec<NodeId>> {
        let count = self.nodes.len();
        let index_by_id: HashMap<NodeId, usize> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.id, index))
            .collect();
        let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); count];
        for edge in &self.edges {
            if let (Some(&from), Some(&to)) =
                (index_by_id.get(&edge.from), index_by_id.get(&edge.to))
            {
                adjacency[from].push(to);
            }
        }

        // 0 = unvisited, 1 = on the current path, 2 = fully explored.
        let mut state = vec![0u8; count];
        for start in 0..count {
            if state[start] != 0 {
                continue;
            }
            let mut path: Vec<usize> = vec![start];
            let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
            state[start] = 1;

            while let Some(&(node, next_edge)) = stack.last() {
                if next_edge < adjacency[node].len() {
                    let Some(frame) = stack.last_mut() else {
                        break;
                    };
                    frame.1 += 1;
                    let next = adjacency[node][next_edge];
                    match state[next] {
                        0 => {
                            state[next] = 1;
                            path.push(next);
                            stack.push((next, 0));
                        }
                        1 => {
                            let start_position =
                                path.iter().position(|&index| index == next).unwrap_or(0);
                            let mut cycle: Vec<NodeId> = path[start_position..]
                                .iter()
                                .map(|&index| self.nodes[index].id)
                                .collect();
                            cycle.push(self.nodes[next].id);
                            return Some(cycle);
                        }
                        _ => {}
                    }
                } else {
                    stack.pop();
                    path.pop();
                    state[node] = 2;
                }
            }
        }
        None
    }

    fn node_handle(&self, node_id: NodeId) -> String {
        match self.node(node_id) {
            Some(node) => {
                let title = sanitized_title(&node.title);
                if title.is_empty() {
                    format!("untitled {} ({node_id})", node.kind.label())
                } else {
                    format!("\"{title}\" ({node_id})")
                }
            }
            None => format!("missing node {node_id}"),
        }
    }

    fn bounded_node_handle(&self, node_id: NodeId, max_bytes: usize) -> String {
        let mut handle = self.node_handle(node_id);
        if handle.len() <= max_bytes {
            return handle;
        }
        let ellipsis = "…";
        let keep = max_bytes.saturating_sub(ellipsis.len());
        let mut cut = keep.min(handle.len());
        while cut > 0 && !handle.is_char_boundary(cut) {
            cut -= 1;
        }
        handle.truncate(cut);
        handle.push_str(ellipsis);
        handle
    }

    fn format_node_chain(&self, chain: &[NodeId]) -> String {
        let mut formatted = String::new();
        for (index, node_id) in chain.iter().enumerate() {
            let separator = if index == 0 { "" } else { " → " };
            let handle = self.bounded_node_handle(*node_id, MAX_CYCLE_HANDLE_BYTES);
            let needed = separator.len().saturating_add(handle.len());
            if formatted.len().saturating_add(needed) <= MAX_CYCLE_CHAIN_BYTES {
                formatted.push_str(separator);
                formatted.push_str(&handle);
            } else {
                let omitted = chain.len().saturating_sub(index);
                let suffix = if formatted.is_empty() {
                    format!("… (+{omitted} more nodes)")
                } else {
                    format!(" → … (+{omitted} more nodes)")
                };
                if formatted.len().saturating_add(suffix.len()) > MAX_CYCLE_CHAIN_BYTES {
                    let keep = MAX_CYCLE_CHAIN_BYTES.saturating_sub(suffix.len());
                    let mut cut = keep.min(formatted.len());
                    while cut > 0 && !formatted.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    formatted.truncate(cut);
                }
                formatted.push_str(&suffix);
                break;
            }
        }
        formatted
    }
}

impl Default for Graph {
    /// The default document is the editable starter graph.
    fn default() -> Self {
        Self::starter()
    }
}

impl Serialize for Graph {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct GraphRef<'a> {
            version: u32,
            #[serde(skip_serializing_if = "Option::is_none")]
            build_instruction: Option<&'a str>,
            nodes: &'a [Node],
            edges: &'a [Edge],
            images: &'a [StoredImage],
            #[serde(skip_serializing_if = "slice_is_empty")]
            strokes: &'a [Stroke],
        }

        GraphRef {
            version: self.version,
            build_instruction: self.build_instruction.as_deref(),
            nodes: &self.nodes,
            edges: &self.edges,
            images: &self.images,
            strokes: self.strokes.as_slice(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Graph {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let data = de::deserialize_graph_data(deserializer)
            .map_err(<D::Error as serde::de::Error>::custom)?;
        let graph = Self::from_data(data).map_err(<D::Error as serde::de::Error>::custom)?;
        graph
            .validate_with_image_checks(true)
            .map_err(<D::Error as serde::de::Error>::custom)?;
        Ok(graph)
    }
}

impl Graph {
    fn from_data(data: GraphData) -> Result<Self> {
        if data.version != GRAPH_SCHEMA_VERSION {
            bail!(unsupported_version_message(u64::from(data.version)));
        }
        let mut graph = Self {
            version: data.version,
            build_instruction: data.build_instruction,
            nodes: data.nodes,
            edges: data.edges,
            images: data.images,
            strokes: Arc::new(data.strokes),
            encoded_len: 0,
        };
        graph.encoded_len = budget::graph_encoded_len(&graph);
        Ok(graph)
    }
}

fn shortest_path(
    outgoing: &HashMap<NodeId, Vec<NodeId>>,
    start: NodeId,
    goal: NodeId,
) -> Option<Vec<NodeId>> {
    let mut queue = VecDeque::from([start]);
    let mut parent: HashMap<NodeId, Option<NodeId>> = HashMap::from([(start, None)]);
    while let Some(current) = queue.pop_front() {
        if current == goal {
            let mut path = Vec::new();
            let mut cursor = Some(current);
            while let Some(node_id) = cursor {
                path.push(node_id);
                cursor = parent.get(&node_id).copied().flatten();
            }
            path.reverse();
            return Some(path);
        }
        if let Some(neighbors) = outgoing.get(&current) {
            for &next in neighbors {
                if let std::collections::hash_map::Entry::Vacant(entry) = parent.entry(next) {
                    entry.insert(Some(current));
                    queue.push_back(next);
                }
            }
        }
    }
    None
}

fn slice_is_empty<T>(slice: &[T]) -> bool {
    slice.is_empty()
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

/// Format a sketch transform value with enough precision for large world
/// coordinates and very small scales, switching to scientific notation when
/// fixed decimals would lose significant digits or print as `0.0000`.
fn format_transform_number(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let magnitude = value.abs();
    if magnitude < 0.01 || magnitude >= 1_000_000.0 {
        format!("{value:.12e}")
    } else {
        let mut text = format!("{value:.6}");
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
        text
    }
}

fn unsupported_version_message(found: u64) -> String {
    if found > u64::from(GRAPH_SCHEMA_VERSION) {
        format!(
            "graph schema version {found} is newer than supported version {GRAPH_SCHEMA_VERSION}; update aero or open a graph saved with a compatible version"
        )
    } else {
        format!(
            "unsupported graph schema version {found}; aero supports version {GRAPH_SCHEMA_VERSION}"
        )
    }
}

fn sanitized_title(title: &str) -> String {
    title
        .trim()
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

fn describe_node(index: usize, node: &Node) -> String {
    let title = sanitized_title(&node.title);
    if title.is_empty() {
        format!("node {} ({}, id {})", index + 1, node.kind.label(), node.id)
    } else {
        format!(
            "node {} \"{}\" ({}, id {})",
            index + 1,
            title,
            node.kind.label(),
            node.id
        )
    }
}

fn image_reference(index: usize) -> String {
    format!("{{{{image:{index}}}}}")
}

fn brief_size_overflow() -> anyhow::Error {
    anyhow!(
        "cannot compile graph: compiled brief is too large to size safely; shorten node bodies, titles, or the build instruction and try again"
    )
}

fn brief_limit_message() -> String {
    format!(
        "cannot compile graph: compiled brief exceeds the {} MiB brief limit ({} bytes); shorten node bodies, titles, or the build instruction and try again",
        MAX_COMPILED_BRIEF_BYTES / (1024 * 1024),
        MAX_COMPILED_BRIEF_BYTES
    )
}

struct BriefSink<'a> {
    out: Option<&'a mut String>,
    len: &'a mut usize,
    limit: usize,
    overflow: bool,
    exceeded: bool,
}

impl BriefSink<'_> {
    fn add_len(&mut self, bytes: usize) -> fmt::Result {
        let Some(new_len) = self.len.checked_add(bytes) else {
            self.overflow = true;
            return Err(fmt::Error);
        };
        if new_len > self.limit {
            self.exceeded = true;
            return Err(fmt::Error);
        }
        *self.len = new_len;
        Ok(())
    }
}

impl fmt::Write for BriefSink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.add_len(s.len())?;
        if let Some(out) = self.out.as_deref_mut() {
            out.push_str(s);
        }
        Ok(())
    }
}

struct BriefWriter {
    out: Option<String>,
    len: usize,
    limit: usize,
}

impl BriefWriter {
    fn measure() -> Self {
        Self {
            out: None,
            len: 0,
            limit: MAX_COMPILED_BRIEF_BYTES,
        }
    }

    fn build(capacity: usize) -> Self {
        Self {
            out: Some(String::with_capacity(capacity)),
            len: 0,
            limit: MAX_COMPILED_BRIEF_BYTES,
        }
    }

    fn write_parts(&mut self, write: impl FnOnce(&mut BriefSink<'_>) -> fmt::Result) -> Result<()> {
        let (result, overflow, exceeded) = {
            let mut sink = BriefSink {
                out: self.out.as_mut(),
                len: &mut self.len,
                limit: self.limit,
                overflow: false,
                exceeded: false,
            };
            let result = write(&mut sink);
            (result, sink.overflow, sink.exceeded)
        };
        if overflow {
            return Err(brief_size_overflow());
        }
        if exceeded {
            bail!("{}", brief_limit_message());
        }
        if result.is_err() {
            bail!("failed to format compiled graph brief");
        }
        Ok(())
    }

    fn push_str(&mut self, text: &str) -> Result<()> {
        self.write_parts(|sink| sink.write_str(text))
    }

    fn push_len(&mut self, len: usize) -> Result<()> {
        debug_assert!(
            self.out.is_none(),
            "precomputed lengths are only used while measuring"
        );
        self.write_parts(|sink| sink.add_len(len))
    }

    fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> Result<()> {
        self.write_parts(|sink| fmt::write(sink, args))
    }

    fn write_normalized_block(&mut self, text: &str) -> Result<()> {
        if self.out.is_none() {
            return self.push_len(normalized_block_len(text));
        }
        let trimmed = text.trim();
        let bytes = trimmed.as_bytes();
        let mut start = 0usize;
        let mut index = 0usize;
        while index < bytes.len() {
            if bytes[index] == b'\r' {
                if index > start {
                    self.push_str(&trimmed[start..index])?;
                }
                if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                    index += 2;
                } else {
                    index += 1;
                }
                self.push_str("\n")?;
                start = index;
            } else {
                index += 1;
            }
        }
        if start < trimmed.len() {
            self.push_str(&trimmed[start..])?;
        }
        Ok(())
    }

    fn finish_measure(self) -> Result<usize> {
        Ok(self.len)
    }

    fn finish_build(self) -> String {
        let BriefWriter { out, len, .. } = self;
        let out = out.expect("build writer must own an output String");
        debug_assert_eq!(out.len(), len);
        out
    }
}

fn normalized_block_len(text: &str) -> usize {
    let bytes = text.trim().as_bytes();
    let mut len = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\r' {
            if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                index += 2;
            } else {
                index += 1;
            }
            len += 1;
        } else {
            index += 1;
            len += 1;
        }
    }
    len
}

fn write_brief_line(writer: &mut BriefWriter, args: fmt::Arguments<'_>) -> Result<()> {
    writer.write_fmt(args)?;
    writer.push_str("\n")
}

// ---------------------------------------------------------------------------
// Starter content
// ---------------------------------------------------------------------------

const STARTER_BUILD_INSTRUCTION: &str = "Favor the smallest clear implementation that fits the existing workspace. Add a dependency only when a Function node explicitly requires it.";

/// Deterministic v4-shaped identifiers for the built-in starter graph only.
fn starter_node_id(index: u8) -> NodeId {
    Uuid::from_u128(0x1000_0000_0000_4000_8000_0000_0000_0000 | u128::from(index))
}

fn starter_edge_id(index: u8) -> EdgeId {
    Uuid::from_u128(0x2000_0000_0000_4000_8000_0000_0000_0000 | u128::from(index))
}

const STARTER_PROJECT_GUARDRAILS: &str = "\
- Work inside the existing project and follow its language, layout, and conventions.
- Prefer what the project already provides; do not add third-party dependencies for this task.
- Keep unrelated behavior unchanged and keep the public surface minimal.
- Where this brief is silent, choose the simplest reasonable behavior and call it out in your final summary.";

const STARTER_SLUG_GENERATION: &str = "\
Add a pure helper `slugify(input: &str) -> String` in `src/slug.rs` and expose it from the crate root.

Behavior:
- Lowercase ASCII letters and digits; collapse every run of spaces, punctuation, or other non-alphanumeric characters into a single hyphen.
- Trim leading and trailing hyphens. Use `item` when the input has no usable characters.
- Cap the result at 60 characters without leaving a trailing hyphen.

Acceptance: unit tests cover a normal title, repeated separators, punctuation-only input, and an overlong title.";

const STARTER_LINK_REGISTRY: &str = "\
Add a `LinkRegistry` in `src/registry.rs`, exported from the crate root, built on `slugify`.

Behavior:
- `create(url)` accepts only `http://` and `https://` URLs and returns a unique slug plus the stored URL. Missing slugs use `slugify`; collisions get `-2`, `-3`, and so on.
- `resolve(slug)` returns the stored URL for an exact slug, or `None` when it is unknown.
- Keep the registry in memory; no web server, database, or network access is needed.

Acceptance: unit tests cover creation, repeated URLs producing distinct slugs, lookup, and rejection of other schemes.";

const STARTER_CHECKS: &str = "\
- Confirm `slugify(\"Hello, World!\")` returns `hello-world` and a punctuation-only input returns `item`.
- Confirm colliding URLs receive `-2`, `-3`, ... suffixes and unknown slugs resolve to `None`.
- Confirm `http://example.com` is accepted while `ftp://example.com` is rejected.
- Run the formatter, build, and full test suite, then summarize the commands and results.";

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use std::fs;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};

    // -- Test helpers -------------------------------------------------------

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "aero-graph-tests-{label}-{}-{}",
                std::process::id(),
                Uuid::new_v4()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// Build a real, non-trivial RGB image and encode it with the real encoder.
    fn encode_test_image(format: ImageFormat, width: u32, height: u32, seed: u8) -> Vec<u8> {
        let mut buffer = RgbImage::new(width, height);
        for (x, y, pixel) in buffer.enumerate_pixels_mut() {
            *pixel = Rgb([
                seed.wrapping_add((x * 17) as u8),
                seed.wrapping_add((y * 29) as u8),
                seed.wrapping_add(((x + y) * 7) as u8),
            ]);
        }
        let image = DynamicImage::ImageRgb8(buffer);
        let mut cursor = Cursor::new(Vec::new());
        image
            .write_to(&mut cursor, format)
            .expect("test image must encode");
        cursor.into_inner()
    }

    fn png_bytes(width: u32, height: u32, seed: u8) -> Vec<u8> {
        encode_test_image(ImageFormat::Png, width, height, seed)
    }

    fn jpeg_bytes(width: u32, height: u32, seed: u8) -> Vec<u8> {
        encode_test_image(ImageFormat::Jpeg, width, height, seed)
    }

    fn webp_bytes(width: u32, height: u32, seed: u8) -> Vec<u8> {
        encode_test_image(ImageFormat::WebP, width, height, seed)
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// A structurally valid PNG header claiming huge dimensions, with a
    /// corrected IHDR checksum and a tiny payload. Reading only the header must
    /// reject it without decoding (or allocating) the claimed pixel buffer.
    fn png_with_declared_dimensions(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = png_bytes(1, 1, 1);
        // PNG signature (8) + IHDR length (4) + "IHDR" (4) = 16; the IHDR
        // payload is 13 bytes (width, height, bit depth, color, compression,
        // filter, interlace) followed by its 4-byte CRC.
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        let checksum = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&checksum.to_be_bytes());
        bytes
    }

    fn attach_png(graph: &mut Graph, node_id: NodeId, name: &str, seed: u8) -> ImageId {
        let bytes = png_bytes(6, 4, seed);
        graph
            .attach_image_bytes(node_id, Some(name.to_string()), &bytes)
            .expect("attach test PNG")
            .image_id
    }

    fn budget_node_id(index: usize) -> String {
        format!("00000000-0000-4000-8000-{:012x}", index + 1)
    }

    fn budget_edge_id(index: usize) -> String {
        format!("10000000-0000-4000-8000-{:012x}", index + 1)
    }

    // -- Construction, editing, removal, edges ------------------------------

    #[test]
    fn new_graph_is_empty_and_default_is_compilable_starter() {
        let empty = Graph::new();
        assert!(empty.is_empty());
        assert_eq!(empty.version(), GRAPH_SCHEMA_VERSION);
        assert!(empty.nodes().is_empty());
        assert!(empty.edges().is_empty());
        assert!(empty.images().is_empty());
        assert_eq!(empty.build_instruction(), None);
        assert!(empty.compile().is_err(), "an empty draft cannot be built");

        // An empty draft is still a structurally valid editing state that can
        // be saved and reloaded; the build error returns after loading it.
        let empty_loaded = Graph::from_json(&empty.to_json().unwrap()).unwrap();
        assert!(empty_loaded.is_empty());
        assert_eq!(empty_loaded, empty);
        assert!(empty_loaded.compile().is_err());

        let starter = Graph::default();
        assert_eq!(starter.node_count(), 4);
        assert_eq!(starter.edge_count(), 3);
        assert_eq!(starter.image_count(), 0);
        assert!(starter.build_instruction().is_some());
        starter.validate().expect("starter graph must be valid");
        starter.compile().expect("starter graph must compile");
    }

    #[test]
    fn starter_is_stable_and_equality_tracks_structural_changes() {
        let starter = Graph::starter();
        assert_eq!(starter, Graph::starter());
        assert_eq!(starter, Graph::default());
        assert_eq!(
            Graph::from_json(&starter.to_json().unwrap()).unwrap(),
            starter,
            "stable starter ids survive save/load"
        );
        assert_eq!(
            starter.to_json().unwrap(),
            Graph::starter().to_json().unwrap()
        );

        // Starter ids are real, non-nil, and unique within each collection.
        let node_ids: HashSet<NodeId> = starter.nodes().iter().map(|node| node.id).collect();
        let edge_ids: HashSet<EdgeId> = starter.edges().iter().map(|edge| edge.id).collect();
        assert_eq!(node_ids.len(), starter.node_count());
        assert_eq!(edge_ids.len(), starter.edge_count());
        assert!(node_ids.iter().all(|id| !id.is_nil()));
        assert!(edge_ids.iter().all(|id| !id.is_nil()));
        assert!(node_ids.is_disjoint(&edge_ids.iter().copied().collect()));

        // Edits are structural changes, even when fields are later edited back
        // through a fresh copy.
        let mut title_changed = Graph::starter();
        let first = title_changed.nodes()[0].id;
        title_changed
            .edit_node(
                first,
                NodeEdit {
                    title: Some("Changed guardrails".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        assert_ne!(title_changed, starter);
        let mut moved = Graph::starter();
        moved
            .edit_node(
                first,
                NodeEdit {
                    x: Some(49.0),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        assert_ne!(moved, starter);

        let mut instruction_changed = Graph::starter();
        instruction_changed
            .set_build_instruction(Some("Different instruction.".into()))
            .unwrap();
        assert_ne!(instruction_changed, starter);

        // User-created nodes and edges still receive fresh unique ids and do
        // not collide with the built-in starter ids.
        let mut extended = Graph::starter();
        let a = extended
            .add_node(NodeKind::Note, "A", "Body A", 0.0, 0.0)
            .unwrap();
        let b = extended
            .add_node(NodeKind::Note, "B", "Body B", 0.0, 100.0)
            .unwrap();
        let slug = starter
            .nodes()
            .iter()
            .find(|node| node.title == "Slug generation")
            .unwrap()
            .id;
        let edge_ab = extended.connect(a, b).unwrap();
        let edge_slug_a = extended.connect(slug, a).unwrap();
        assert_ne!(a, b);
        assert_ne!(edge_ab, edge_slug_a);
        assert!(!node_ids.contains(&a) && !node_ids.contains(&b));
        assert!(!edge_ids.contains(&edge_ab) && !edge_ids.contains(&edge_slug_a));
        assert!(a.get_version_num() == 4 && edge_ab.get_version_num() == 4);
        assert_ne!(extended, starter);

        // Adding a node or an image changes equality too.
        let mut with_image = Graph::starter();
        let function = starter
            .nodes()
            .iter()
            .find(|node| node.kind == NodeKind::Function)
            .unwrap()
            .id;
        with_image
            .attach_image_bytes(function, Some("pic.png".into()), &png_bytes(3, 2, 1))
            .unwrap();
        assert_ne!(with_image, starter);
        assert_ne!(with_image, Graph::starter());
    }

    #[test]
    fn stored_image_bytes_share_arcs_across_edits_snapshots_and_undo() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "Draft", "Body", 1.0, 2.0)
            .unwrap();
        let png = png_bytes(9, 7, 123);
        let attached = graph
            .attach_image_bytes(node, Some("diagram.png".into()), &png)
            .unwrap();
        let image_id = attached.image_id;

        let shared = graph.image(image_id).unwrap().data.clone();
        assert!(Arc::ptr_eq(&graph.image(image_id).unwrap().data, &shared));
        assert_eq!(shared.as_ref(), png.as_slice());

        // Repeated keystroke-style edits never clone the embedded payload, and
        // every cloned undo snapshot keeps pointing at the same bytes.
        let mut undo_stack = vec![graph.clone()];
        for step in 0..25 {
            graph
                .edit_node(
                    node,
                    NodeEdit {
                        title: Some(format!("Draft {step}")),
                        body: Some(format!("Body {step}")),
                        x: Some(step as f32),
                        y: None,
                        kind: None,
                    },
                )
                .unwrap();
            let stored = graph.image(image_id).unwrap();
            assert!(Arc::ptr_eq(&stored.data, &shared));
            assert_eq!(stored.bytes(), png.as_slice());
            undo_stack.push(graph.clone());
        }
        for snapshot in &undo_stack {
            assert!(Arc::ptr_eq(
                &snapshot.image(image_id).unwrap().data,
                &shared
            ));
        }
        let original = undo_stack.first().unwrap().clone();
        graph
            .edit_node(
                node,
                NodeEdit {
                    title: Some("Final".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        let before_undo = graph.clone();
        graph = undo_stack[3].clone(); // undo-style restore
        assert_ne!(graph, before_undo);
        assert_eq!(graph, undo_stack[3]);
        assert!(Arc::ptr_eq(&graph.image(image_id).unwrap().data, &shared));
        assert!(Arc::ptr_eq(
            &original.image(image_id).unwrap().data,
            &shared
        ));

        // JSON output is unchanged, and a loaded graph shares bytes across its
        // own clones and save/compile calls as well.
        let json = graph.to_json().unwrap();
        let loaded = Graph::from_json(&json).unwrap();
        let loaded_clone = loaded.clone();
        assert_eq!(loaded, graph);
        assert!(Arc::ptr_eq(
            &loaded.image(image_id).unwrap().data,
            &loaded_clone.image(image_id).unwrap().data
        ));
        assert_eq!(loaded.to_json().unwrap(), json);

        // Compile shares the immutable stored payload via Arc instead of
        // copying it, and cloned briefs keep sharing the same allocation.
        let compiled = graph.compile().unwrap();
        assert_eq!(compiled.images.len(), 1);
        assert_eq!(compiled.images[0].bytes(), png.as_slice());
        assert!(Arc::ptr_eq(
            &compiled.images[0].data,
            &graph.image(image_id).unwrap().data
        ));
        assert_eq!(
            compiled.images[0].data.as_ptr(),
            graph.image(image_id).unwrap().bytes().as_ptr()
        );
        let cloned_brief = compiled.clone();
        assert!(Arc::ptr_eq(
            &cloned_brief.images[0].data,
            &compiled.images[0].data
        ));
        assert_eq!(graph.compile().unwrap(), compiled);
    }

    #[test]
    fn header_valid_but_corrupt_images_are_rejected_on_import_and_load() {
        let png = png_bytes(8, 8, 42);
        // Keep enough bytes for a valid header and dimensions, but truncate
        // the image data so only a full decode can detect the corruption.
        let mut corrupt = png.clone();
        corrupt.truncate(corrupt.len() - 24);
        assert!(
            inspect_image_header(&corrupt).is_ok(),
            "test payload must pass cheap header validation"
        );
        assert!(inspect_image_bytes(&corrupt).is_err());

        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "Image", "Keep it.", 0.0, 0.0)
            .unwrap();
        let attached = graph
            .attach_image_bytes(node, Some("good.png".into()), &png)
            .unwrap();

        // Import rejects the corrupt bytes without touching the graph.
        let before = graph.clone();
        let err = graph
            .attach_image_bytes(node, Some("corrupt.png".into()), &corrupt)
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("cannot attach"), "{message}");
        assert!(message.contains("corrupt.png"), "{message}");
        assert_eq!(graph, before);
        assert_eq!(graph.image_count(), 1);

        // Loading through Graph::from_json performs the deep decode even though
        // the cheap header checks would pass.
        let json = graph.to_json().unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["images"][0]["data"] = serde_json::json!(STANDARD.encode(&corrupt));
        let err = Graph::from_json(&value.to_string()).unwrap_err();
        assert!(err.to_string().contains("malformed"), "{err}");

        // Graph::load_from_path uses the same deep validation.
        let temp = TempDir::new("corrupt-load");
        let path = temp.path().join("corrupt.json");
        fs::write(&path, value.to_string()).unwrap();
        let err = Graph::load_from_path(&path).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("corrupt.json"), "{message}");
        assert!(message.contains("malformed"), "{message}");

        // The cheap in-memory validation still catches metadata drift without
        // decoding pixels.
        let mut tampered = graph.clone();
        tampered.images[0].width = 999;
        let err = tampered.validate().unwrap_err();
        assert!(err.to_string().contains("labelled 999x8"), "{err}");

        // The intact graph still validates, saves, and compiles with bytes.
        graph.validate().unwrap();
        assert_eq!(Graph::from_json(&json).unwrap(), graph);
        let compiled = graph.compile().unwrap();
        assert_eq!(compiled.images[0].image_id, attached.image_id);
        assert_eq!(compiled.images[0].bytes(), png.as_slice());
    }

    #[test]
    fn create_edit_and_validate_fields() {
        let mut graph = Graph::new();
        let id = graph
            .add_node(NodeKind::Function, "Old", "Old body", 12.5, -4.25)
            .unwrap();
        assert!(!id.is_nil());

        let node = graph.node(id).expect("node exists");
        assert_eq!(node.kind, NodeKind::Function);
        assert_eq!(node.title, "Old");
        assert_eq!(node.body, "Old body");
        assert_eq!(node.x, 12.5);
        assert_eq!(node.y, -4.25);
        assert!(node.image_ids.is_empty());

        graph
            .edit_node(
                id,
                NodeEdit {
                    kind: Some(NodeKind::Note),
                    title: Some("New title".to_string()),
                    body: Some("New body".to_string()),
                    x: Some(100.0),
                    y: None,
                },
            )
            .unwrap();
        let node = graph.node(id).unwrap();
        assert_eq!(node.kind, NodeKind::Note);
        assert_eq!(node.title, "New title");
        assert_eq!(node.body, "New body");
        assert_eq!(node.x, 100.0);
        assert_eq!(node.y, -4.25);
        assert_eq!(graph.node_count(), 1);

        // Non-finite coordinates are rejected without partially applying edits.
        let err = graph
            .edit_node(
                id,
                NodeEdit {
                    title: Some("Should not stick".to_string()),
                    x: Some(f32::NAN),
                    ..NodeEdit::default()
                },
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("x coordinate must be finite"),
            "{err}"
        );
        assert_eq!(graph.node(id).unwrap().title, "New title");
        assert_eq!(graph.node(id).unwrap().x, 100.0);

        let err = graph
            .edit_node(
                id,
                NodeEdit {
                    y: Some(f32::INFINITY),
                    ..NodeEdit::default()
                },
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("y coordinate must be finite"),
            "{err}"
        );

        let err = graph
            .add_node(NodeKind::Note, "Bad", "Bad", f32::NEG_INFINITY, 0.0)
            .unwrap_err();
        assert!(
            err.to_string().contains("coordinates must be finite"),
            "{err}"
        );

        let err = graph
            .edit_node(Uuid::new_v4(), NodeEdit::default())
            .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn remove_node_removes_incident_edges_and_garbage_collects_images() {
        let mut graph = Graph::new();
        let a = graph
            .add_node(NodeKind::System, "A", "Body A", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Function, "B", "Body B", 0.0, 100.0)
            .unwrap();
        let c = graph
            .add_node(NodeKind::Note, "C", "Body C", 0.0, 200.0)
            .unwrap();

        let ab = graph.connect(a, b).unwrap();
        let bc = graph.connect(b, c).unwrap();
        let ac = graph.connect(a, c).unwrap();
        let b_only = attach_png(&mut graph, b, "only-b.png", 1);
        let shared = attach_png(&mut graph, b, "shared.png", 2);
        let shared_again = graph
            .attach_image_bytes(c, Some("shared-copy.png".to_string()), &png_bytes(6, 4, 2))
            .unwrap();
        assert_eq!(shared_again.image_id, shared);
        assert!(!shared_again.added_to_store);
        assert!(shared_again.added_to_node);
        assert_eq!(graph.image_count(), 2);

        let removed = graph.remove_node(b).unwrap();
        assert_eq!(removed.node.id, b);
        assert_eq!(removed.node.title, "B");
        assert_eq!(
            removed
                .removed_edges
                .iter()
                .map(|edge| edge.id)
                .collect::<Vec<_>>(),
            vec![ab, bc]
        );
        assert_eq!(
            graph.edges().iter().map(|edge| edge.id).collect::<Vec<_>>(),
            vec![ac],
            "unrelated edge stays and keeps its order"
        );
        assert!(graph.node(b).is_none());
        assert!(graph.edge(ab).is_none());
        assert!(
            graph.image(b_only).is_none(),
            "unreferenced image is collected"
        );
        assert!(graph.image(shared).is_some(), "shared image is retained");
        assert_eq!(graph.image_count(), 1);
        assert_eq!(graph.node(c).unwrap().image_ids, vec![shared]);
        graph.validate().unwrap();

        let removed = graph.remove_node(a).unwrap();
        assert_eq!(
            removed
                .removed_edges
                .iter()
                .map(|edge| edge.id)
                .collect::<Vec<_>>(),
            vec![ac]
        );
        assert!(removed.removed_edges[0].from == a && removed.removed_edges[0].to == c);

        let removed = graph.remove_node(c).unwrap();
        assert!(removed.removed_edges.is_empty());
        assert!(graph.is_empty());
        assert!(graph.edges().is_empty());
        assert!(
            graph.images().is_empty(),
            "last reference collects the shared image"
        );
        graph.validate().unwrap();

        let err = graph.remove_node(c).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        let err = graph.disconnect(ac).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn detach_image_keeps_shared_images_until_last_reference() {
        let mut graph = Graph::new();
        let a = graph
            .add_node(NodeKind::Function, "A", "Body A", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Note, "B", "Body B", 10.0, 10.0)
            .unwrap();
        let bytes = png_bytes(5, 3, 9);
        let first = graph
            .attach_image_bytes(a, Some("pic.png".to_string()), &bytes)
            .unwrap();
        assert!(first.added_to_store && first.added_to_node);
        assert_eq!(first.width, 5);
        assert_eq!(first.height, 3);
        assert_eq!(first.media_type, ImageMediaType::Png);

        // Identical bytes via another file name: deduplicated, first name kept.
        let second = graph
            .attach_image_bytes(b, Some("other-name.png".to_string()), &bytes)
            .unwrap();
        assert_eq!(second.image_id, first.image_id);
        assert!(!second.added_to_store && second.added_to_node);
        assert!(second.deduplicated());
        assert!(!second.already_attached());
        assert_eq!(graph.image_count(), 1);
        assert_eq!(
            graph.image(first.image_id).unwrap().file_name.as_deref(),
            Some("pic.png")
        );

        // Re-attaching to the same node is a no-op.
        let third = graph.attach_image_bytes(a, None, &bytes).unwrap();
        assert_eq!(third.image_id, first.image_id);
        assert!(!third.added_to_store && !third.added_to_node);
        assert!(third.already_attached());
        assert_eq!(graph.node(a).unwrap().image_count(), 1);

        // The node accessor and node_images return attachments in order.
        let extra = graph
            .attach_image_bytes(a, None, &png_bytes(2, 2, 77))
            .unwrap();
        let ids: Vec<ImageId> = graph
            .node_images(a)
            .unwrap()
            .iter()
            .map(|image| image.id)
            .collect();
        assert_eq!(ids, vec![first.image_id, extra.image_id]);

        graph.detach_image(a, first.image_id).unwrap();
        assert_eq!(graph.image_count(), 2, "still referenced by node b");
        assert_eq!(graph.node(a).unwrap().image_ids, vec![extra.image_id]);
        graph.detach_image(b, first.image_id).unwrap();
        assert!(graph.image(first.image_id).is_none());
        assert_eq!(graph.image_count(), 1);
        graph.validate().unwrap();

        let err = graph.detach_image(a, first.image_id).unwrap_err();
        assert!(err.to_string().contains("not attached"), "{err}");
        let err = graph
            .detach_image(Uuid::new_v4(), extra.image_id)
            .unwrap_err();
        assert!(err.to_string().contains("node does not exist"), "{err}");
        assert!(graph.node_images(Uuid::new_v4()).is_err());
    }

    #[test]
    fn connect_validates_and_disconnect_allows_new_acyclic_edges() {
        let mut graph = Graph::new();
        let a = graph
            .add_node(NodeKind::Function, "A", "Body A", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Function, "B", "Body B", 0.0, 100.0)
            .unwrap();
        let c = graph
            .add_node(NodeKind::Function, "C", "Body C", 0.0, 200.0)
            .unwrap();

        let ab = graph.connect(a, b).unwrap();
        let bc = graph.connect(b, c).unwrap();

        let err = graph.connect(a, b).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(err.to_string().contains(&ab.to_string()), "{err}");

        let err = graph.connect(a, a).unwrap_err();
        assert!(err.to_string().contains("itself"), "{err}");

        let err = graph.connect(c, a).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("cycle"), "{message}");
        assert!(
            message.contains("A") && message.contains("B") && message.contains("C"),
            "{message}"
        );
        assert!(message.contains('→'), "{message}");
        assert_eq!(graph.edge_count(), 2, "rejected edges are not added");

        let missing = Uuid::new_v4();
        let err = graph.connect(missing, a).unwrap_err();
        assert!(
            err.to_string().contains("source node") && err.to_string().contains("does not exist"),
            "{err}"
        );
        let err = graph.connect(a, missing).unwrap_err();
        assert!(
            err.to_string().contains("target node") && err.to_string().contains("does not exist"),
            "{err}"
        );

        // Also reject a cycle that would close through a longer path.
        let d = graph
            .add_node(NodeKind::Note, "D", "Body D", 0.0, 300.0)
            .unwrap();
        graph.connect(c, d).unwrap();
        let err = graph.connect(d, a).unwrap_err();
        assert!(err.to_string().contains("cycle"), "{err}");
        assert!(
            err.to_string().contains("A") && err.to_string().contains("D"),
            "{err}"
        );
        graph.validate().unwrap();

        // Removing one edge of the prospective cycle allows the new edge.
        let removed = graph.disconnect(bc).unwrap();
        assert_eq!(removed.id, bc);
        assert!(graph.edge(bc).is_none());
        let ca = graph.connect(c, a).unwrap();
        assert!(graph.edge(ca).is_some());
        graph.validate().unwrap();
        // Ready: c -> c makes a and d ready; a makes b ready; b (index 1) is
        // still ahead of d (index 3) in creation order.
        assert_eq!(graph.dependency_order().unwrap(), vec![c, a, b, d]);
    }

    #[test]
    fn dependency_order_is_stable_and_includes_disconnected_nodes() {
        // Insertion order: A (0), B (1), C (2), D (3), E (4), F (5).
        // Edges: B -> A, D -> E. C and F are disconnected.
        let mut graph = Graph::new();
        let mut ids = Vec::new();
        for name in ["A", "B", "C", "D", "E", "F"] {
            ids.push(
                graph
                    .add_node(NodeKind::Function, name, "Body", 0.0, 0.0)
                    .unwrap(),
            );
        }
        graph.connect(ids[1], ids[0]).unwrap(); // B before A
        graph.connect(ids[3], ids[4]).unwrap(); // D before E

        // Ready order by original index: B(1), C(2), D(3), F(5).
        // Pop B -> A(0) becomes ready and jumps ahead of C/D/F.
        // Pop A -> rest are C(2), D(3), F(5); pop D -> E(4) becomes ready
        // ahead of F(5).
        let expected = vec![ids[1], ids[0], ids[2], ids[3], ids[4], ids[5]];
        assert_eq!(graph.dependency_order().unwrap(), expected);
        assert_eq!(
            graph.dependency_order().unwrap(),
            expected,
            "repeat call is identical"
        );

        // Removing an unrelated node keeps the relative order of the rest.
        graph.remove_node(ids[2]).unwrap();
        assert_eq!(
            graph.dependency_order().unwrap(),
            vec![ids[1], ids[0], ids[3], ids[4], ids[5]]
        );

        // A newly added independent node goes after existing ready nodes.
        let g = graph
            .add_node(NodeKind::Function, "G", "Body", 0.0, 0.0)
            .unwrap();
        assert_eq!(
            graph.dependency_order().unwrap(),
            vec![ids[1], ids[0], ids[3], ids[4], ids[5], g]
        );

        // A newly added dependent of G appears after G but follows ready priority.
        let h = graph
            .add_node(NodeKind::Function, "H", "Body", 0.0, 0.0)
            .unwrap();
        graph.connect(g, h).unwrap();
        assert_eq!(
            graph.dependency_order().unwrap(),
            vec![ids[1], ids[0], ids[3], ids[4], ids[5], g, h]
        );
        graph.validate().unwrap();
    }

    // -- Images -------------------------------------------------------------

    #[test]
    fn png_jpeg_webp_import_roundtrip_without_reencoding() {
        let png = png_bytes(7, 5, 11);
        let jpeg = jpeg_bytes(9, 6, 22);
        let webp = webp_bytes(8, 4, 33);

        let mut graph = Graph::new();
        let node = graph
            .add_node(
                NodeKind::Function,
                "Images",
                "Use the references.",
                0.0,
                0.0,
            )
            .unwrap();
        let node2 = graph
            .add_node(NodeKind::Note, "Reuse", "Same image again.", 0.0, 100.0)
            .unwrap();

        let p = graph
            .attach_image_bytes(node, Some("shot.png".into()), &png)
            .unwrap();
        let j = graph
            .attach_image_bytes(node, Some("photo.jpeg".into()), &jpeg)
            .unwrap();
        let w = graph
            .attach_image_bytes(node, Some("clip.webp".into()), &webp)
            .unwrap();
        let p_again = graph
            .attach_image_bytes(node2, Some("copy.png".into()), &png)
            .unwrap();

        assert_eq!(
            (p.media_type, p.width, p.height),
            (ImageMediaType::Png, 7, 5)
        );
        assert_eq!(
            (j.media_type, j.width, j.height),
            (ImageMediaType::Jpeg, 9, 6)
        );
        assert_eq!(
            (w.media_type, w.width, w.height),
            (ImageMediaType::WebP, 8, 4)
        );
        assert!(p.added_to_store && j.added_to_store && w.added_to_store);
        assert_eq!(p_again.image_id, p.image_id);
        assert!(!p_again.added_to_store && p_again.added_to_node);

        assert_eq!(graph.image_count(), 3);
        assert_eq!(graph.node_images(node).unwrap().len(), 3);
        assert_eq!(graph.node_images(node2).unwrap().len(), 1);

        let stored_png = graph.image(p.image_id).unwrap();
        let stored_jpeg = graph.image(j.image_id).unwrap();
        let stored_webp = graph.image(w.image_id).unwrap();
        assert_eq!(stored_png.bytes(), png.as_slice());
        assert_eq!(stored_png.byte_len(), png.len());
        assert_eq!(stored_jpeg.bytes(), jpeg.as_slice());
        assert_eq!(stored_webp.bytes(), webp.as_slice());
        assert_eq!(stored_png.file_name.as_deref(), Some("shot.png"));
        assert_eq!(stored_jpeg.media_type.extension(), "jpg");
        assert_eq!(stored_jpeg.media_type.mime_type(), "image/jpeg");
        assert!(stored_png.to_base64().starts_with("iVBOR"));
        assert!(
            stored_webp
                .data_url()
                .starts_with("data:image/webp;base64,")
        );

        // Stored bytes are original encoded bytes, not re-encoded pixels, and
        // they still decode cleanly with the real image crate.
        for (bytes, format, width, height) in [
            (&png, ImageFormat::Png, 7, 5),
            (&jpeg, ImageFormat::Jpeg, 9, 6),
            (&webp, ImageFormat::WebP, 8, 4),
        ] {
            let decoded = image::load_from_memory_with_format(bytes, format).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (width, height));
        }
        let decoded_png = image::load_from_memory(stored_png.bytes()).unwrap();
        assert_eq!((decoded_png.width(), decoded_png.height()), (7, 5));

        // Compilation and JSON persistence return the exact same real bytes.
        let compiled = graph.compile().unwrap();
        assert_eq!(compiled.images.len(), 4);
        assert_eq!(compiled.images[0].bytes(), png.as_slice());
        assert_eq!(compiled.images[1].bytes(), jpeg.as_slice());
        assert_eq!(compiled.images[2].bytes(), webp.as_slice());
        assert_eq!(compiled.images[3].bytes(), png.as_slice());
        assert_eq!(compiled.images[3].image_id, p.image_id);
        assert_eq!(compiled.images[0].to_base64(), stored_png.to_base64());
        assert!(Arc::ptr_eq(
            &compiled.images[0].data,
            &graph.image(p.image_id).unwrap().data
        ));
        assert!(Arc::ptr_eq(
            &compiled.images[3].data,
            &graph.image(p.image_id).unwrap().data
        ));
        assert!(Arc::ptr_eq(
            &compiled.images[0].data,
            &compiled.images[3].data
        ));

        let loaded = Graph::from_json(&graph.to_json().unwrap()).unwrap();
        assert_eq!(loaded, graph);
        assert_eq!(loaded.image(p.image_id).unwrap().bytes(), png.as_slice());
        let compiled_after = loaded.compile().unwrap();
        assert_eq!(compiled_after, compiled);
        let jpeg_again = image::load_from_memory(compiled_after.images[1].bytes()).unwrap();
        assert_eq!((jpeg_again.width(), jpeg_again.height()), (9, 6));
    }

    #[test]
    fn attach_from_path_embeds_bytes_survives_source_removal_and_save_load() {
        let temp = TempDir::new("embed");
        let source = temp.path().join("nested").join("diagram.png");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let original = png_bytes(13, 9, 55);
        fs::write(&source, &original).unwrap();

        let mut graph = Graph::new();
        let node = graph
            .add_node(
                NodeKind::Function,
                "Uses image",
                "Implement from the diagram.",
                1.0,
                2.0,
            )
            .unwrap();
        let attached = graph.attach_image(node, &source).unwrap();
        assert!(attached.added_to_store && attached.added_to_node);
        assert_eq!(attached.width, 13);
        assert_eq!(attached.height, 9);
        assert_eq!(
            graph.image(attached.image_id).unwrap().file_name.as_deref(),
            Some("diagram.png")
        );

        // Moving/deleting the source must not affect the graph.
        fs::remove_file(&source).unwrap();
        let compiled = graph.compile().unwrap();
        assert_eq!(compiled.images.len(), 1);
        assert_eq!(compiled.images[0].bytes(), original.as_slice());
        assert_eq!(compiled.images[0].image_id, attached.image_id);
        assert_eq!(compiled.images[0].node_id, node);
        assert_eq!(compiled.images[0].index, 1);
        assert_eq!(compiled.images[0].reference, "{{image:1}}");

        let saved = temp.path().join("exports").join("graph.json");
        graph.save_to_path(&saved).unwrap();
        fs::remove_dir_all(source.parent().unwrap()).unwrap(); // no source tree left
        let loaded = Graph::load_from_path(&saved).unwrap();
        assert_eq!(loaded, graph);
        let after_load = loaded.compile().unwrap();
        assert_eq!(after_load, compiled);
        assert_eq!(after_load.images[0].bytes(), original.as_slice());
        let decoded = image::load_from_memory(after_load.images[0].bytes()).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (13, 9));

        let err = graph
            .attach_image(node, temp.path().join("missing.png"))
            .unwrap_err();
        assert!(err.to_string().contains("cannot open image"), "{err}");
        assert_eq!(graph.image_count(), 1);
    }

    #[test]
    fn validated_images_attach_fast_share_arcs_and_dedup() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "Prepared", "Body", 0.0, 0.0)
            .unwrap();
        let other = graph
            .add_node(NodeKind::Note, "Other", "Body", 100.0, 0.0)
            .unwrap();
        let png = png_bytes(10, 8, 77);

        // Preparation performs deep validation and owns the immutable payload.
        let prepared = ValidatedImage::prepare(&png).expect("valid PNG prepares");
        assert_eq!(prepared.media_type(), ImageMediaType::Png);
        assert_eq!(prepared.width(), 10);
        assert_eq!(prepared.height(), 8);
        assert_eq!(prepared.byte_len(), png.len());
        assert_eq!(prepared.bytes(), png.as_slice());
        let prepared_clone = prepared.clone();
        assert_eq!(prepared_clone.bytes().as_ptr(), prepared.bytes().as_ptr());

        // Attaching moves the shared Arc into the graph store (no copy).
        let attached = graph
            .attach_validated_image(node, Some("shot.png".into()), &prepared)
            .unwrap();
        assert!(attached.added_to_store && attached.added_to_node);
        assert_eq!(attached.media_type, ImageMediaType::Png);
        assert_eq!((attached.width, attached.height), (10, 8));
        let stored = graph.image(attached.image_id).unwrap();
        assert_eq!(stored.file_name.as_deref(), Some("shot.png"));
        assert_eq!(stored.bytes().as_ptr(), prepared_clone.bytes().as_ptr());

        // The same prepared payload can be reused for another node: bytes are
        // deduplicated across the graph but attached newly to that node.
        let second = graph
            .attach_validated_image(other, Some("renamed.png".into()), &prepared)
            .unwrap();
        assert_eq!(second.image_id, attached.image_id);
        assert!(second.deduplicated());
        assert!(!second.already_attached());
        assert_eq!(graph.image_count(), 1);
        assert_eq!(graph.node_images(other).unwrap().len(), 1);

        // Independently prepared identical bytes deduplicate too, keeping the
        // original stored Arc and first display name.
        let duplicate = ValidatedImage::prepare(&png).unwrap();
        assert_ne!(duplicate.bytes().as_ptr(), prepared.bytes().as_ptr());
        let repeat = graph
            .attach_validated_image(node, Some("other-name.png".into()), &duplicate)
            .unwrap();
        assert_eq!(repeat.image_id, attached.image_id);
        assert!(repeat.deduplicated());
        assert!(repeat.already_attached());
        let stored = graph.image(attached.image_id).unwrap();
        assert_eq!(stored.bytes().as_ptr(), prepared_clone.bytes().as_ptr());
        assert_eq!(stored.file_name.as_deref(), Some("shot.png"));
        assert_eq!(graph.node_images(node).unwrap().len(), 1);

        // Unknown target nodes fail before mutating anything.
        let before = graph.clone();
        let err = graph
            .attach_validated_image(Uuid::new_v4(), None, &prepared)
            .unwrap_err();
        assert!(err.to_string().contains("node does not exist"), "{err}");
        assert_eq!(graph, before);

        // Untrusted corrupt payloads never produce a ValidatedImage.
        let mut corrupt = png.clone();
        corrupt.truncate(corrupt.len() - 24);
        assert!(ValidatedImage::prepare(&corrupt).is_err());

        // Attaching prepared payloads still preserves JSON compatibility.
        let json = graph.to_json().unwrap();
        assert_eq!(Graph::from_json(&json).unwrap(), graph);
        graph.validate().unwrap();
    }

    #[test]
    fn oversized_pixel_dimensions_are_rejected_from_the_header_before_decoding() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "A", "Body", 0.0, 0.0)
            .unwrap();
        let huge = png_with_declared_dimensions(8_000, 8_000);
        assert!(huge.len() < 1_024, "test payload stays tiny");

        let err = graph
            .attach_image_bytes(node, Some("too-many-pixels.png".into()), &huge)
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("too-many-pixels.png"), "{message}");
        assert!(message.contains("8000x8000"), "{message}");
        assert!(message.contains("64000000 pixels"), "{message}");
        assert!(message.contains("40000000 pixel limit"), "{message}");
        assert_eq!(graph.image_count(), 0);
        assert!(graph.node(node).unwrap().image_ids.is_empty());

        // The same IHDR patch within the limit still hits the full decoder and
        // is rejected because the tiny payload cannot produce those pixels.
        let header_ok = png_with_declared_dimensions(64, 64);
        let err = graph
            .attach_image_bytes(node, Some("header-only.png".into()), &header_ok)
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("could not be decoded"), "{message}");
        assert_eq!(graph.image_count(), 0);

        // A real small image still attaches afterwards.
        let normal = png_bytes(8, 8, 1);
        assert!(graph.attach_image_bytes(node, None, &normal).is_ok());
        assert_eq!(graph.image_count(), 1);
    }

    #[test]
    fn image_validation_enforces_pixel_cap_boundary_before_decoding() {
        // Exactly 40 MP is within the header cap; one row over is rejected.
        assert!(check_image_dimensions(8_000, 5_000).is_ok());
        let err = check_image_dimensions(8_000, 5_001)
            .unwrap_err()
            .to_string();
        assert!(err.contains("40008000 pixels"), "{err}");
        assert!(err.contains("40000000 pixel limit"), "{err}");

        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "A", "Body", 0.0, 0.0)
            .unwrap();
        // A payload within the pixel cap reaches the full decoder and fails
        // as truncated/corrupt rather than hitting the pixel limit.
        let header_only = png_with_declared_dimensions(64, 64);
        let err = graph
            .attach_image_bytes(node, Some("header-only.png".into()), &header_only)
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not be decoded"), "{err}");
        assert!(!err.contains("pixel limit"), "{err}");

        // One row over the 40 MP cap is rejected from the header without
        // reaching the pixel decoder.
        let over_limit = png_with_declared_dimensions(8_000, 5_001);
        let err = graph
            .attach_image_bytes(node, Some("over-limit.png".into()), &over_limit)
            .unwrap_err()
            .to_string();
        assert!(err.contains("40008000 pixels"), "{err}");
        assert!(err.contains("40000000 pixel limit"), "{err}");
        assert_eq!(graph.image_count(), 0);
    }

    #[test]
    fn bad_images_are_rejected_without_mutating_the_graph() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "A", "Body", 0.0, 0.0)
            .unwrap();
        let valid_png = png_bytes(4, 4, 3);

        // Empty data.
        let err = graph
            .attach_image_bytes(node, Some("empty.png".into()), &[])
            .unwrap_err();
        assert!(
            err.to_string().contains("empty.png") && err.to_string().contains("empty"),
            "{err}"
        );

        // Not an image at all.
        let err = graph
            .attach_image_bytes(node, Some("notes.txt".into()), b"hello, not an image")
            .unwrap_err();
        assert!(err.to_string().contains("notes.txt"), "{err}");
        assert!(err.to_string().contains("PNG, JPEG, or WebP"), "{err}");

        // Recognized but unsupported format (GIF signature).
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x00\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";
        let err = graph
            .attach_image_bytes(node, Some("anim.gif".into()), gif)
            .unwrap_err();
        assert!(err.to_string().contains("GIF"), "{err}");
        assert!(
            err.to_string().contains("only PNG, JPEG, and WebP"),
            "{err}"
        );

        // Truncated PNG: correct signature, undecodable payload.
        let truncated = &valid_png[..valid_png.len() / 2];
        let err = graph
            .attach_image_bytes(node, Some("broken.png".into()), truncated)
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("broken.png"), "{message}");
        assert!(message.contains("PNG"), "{message}");
        assert!(message.contains("decoded"), "{message}");

        // PNG signature plus garbage.
        let garbage_png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 64]].concat();
        let err = graph
            .attach_image_bytes(node, Some("garbage.png".into()), &garbage_png)
            .unwrap_err();
        assert!(err.to_string().contains("PNG"), "{err}");

        // Oversize by one byte (size check happens before format sniffing).
        let too_big = vec![0u8; MAX_IMAGE_BYTES + 1];
        let err = graph
            .attach_image_bytes(node, Some("huge.png".into()), &too_big)
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("exceeding"), "{message}");
        assert!(message.contains("20 MiB"), "{message}");

        // Oversize file on disk: rejected by the bounded read without importing.
        let temp = TempDir::new("oversize");
        let big_path = temp.path().join("big.png");
        fs::write(&big_path, vec![0u8; MAX_IMAGE_BYTES + 10]).unwrap();
        let err = graph.attach_image(node, &big_path).unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
        assert!(err.to_string().contains("20 MiB"), "{err}");

        // Unknown node: error, and nothing is read or stored.
        let err = graph
            .attach_image_bytes(Uuid::new_v4(), Some("ok.png".into()), &valid_png)
            .unwrap_err();
        assert!(err.to_string().contains("node does not exist"), "{err}");

        assert_eq!(graph.image_count(), 0);
        assert!(graph.node(node).unwrap().image_ids.is_empty());
        assert!(graph.images().is_empty());
        graph.validate().unwrap();

        // Unnamed images use `None`; invalid display names are rejected
        // instead of being trimmed or truncated into a different path.
        let unnamed = graph.attach_image_bytes(node, None, &valid_png).unwrap();
        assert_eq!(graph.image(unnamed.image_id).unwrap().file_name, None);
        let named = graph
            .attach_image_bytes(node, Some("shot.png".into()), &png_bytes(3, 3, 8))
            .unwrap();
        assert_eq!(
            graph.image(named.image_id).unwrap().file_name.as_deref(),
            Some("shot.png")
        );
        for invalid in [
            String::new(),
            "   ".into(),
            "folder/shot.png".into(),
            "folder\\shot.png".into(),
            "../..".into(),
            ".".into(),
            "..".into(),
            "line\nbreak.png".into(),
            "tab\tname.png".into(),
            "nul\0name.png".into(),
            " leading.png".into(),
            "trailing.png ".into(),
            "a".repeat(MAX_IMAGE_FILE_NAME_BYTES + 1),
        ] {
            let err = graph
                .attach_image_bytes(node, Some(invalid), &png_bytes(3, 3, 9))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("file_name") || err.contains("cannot attach image"),
                "{err}"
            );
        }
        assert_eq!(graph.image_count(), 2);
    }

    // -- Validation and versioning ------------------------------------------

    #[test]
    fn json_roundtrip_is_pretty_base64_and_validates_version() {
        let mut graph = Graph::default();
        let first_function = graph
            .nodes()
            .iter()
            .find(|node| node.kind == NodeKind::Function)
            .unwrap()
            .id;
        let bytes = png_bytes(10, 8, 44);
        let image = graph
            .attach_image_bytes(first_function, Some("wireframe.png".into()), &bytes)
            .unwrap();

        let json = graph.to_json().unwrap();
        assert!(json.ends_with('\n'));
        assert!(json.contains("\n  \"nodes\": ["), "pretty printed: {json}");
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(raw["version"], 1);
        assert!(
            raw["images"][0]["data"].is_string(),
            "image bytes are base64 text"
        );
        assert_eq!(
            raw["images"][0]["data"].as_str().unwrap(),
            STANDARD.encode(&bytes)
        );
        assert_eq!(raw["images"][0]["id"], image.image_id.to_string());
        assert_eq!(raw["build_instruction"].as_str(), graph.build_instruction());

        let loaded = Graph::from_json(&json).unwrap();
        assert_eq!(loaded, graph);
        assert_eq!(
            loaded.image(image.image_id).unwrap().bytes(),
            bytes.as_slice()
        );
        assert_eq!(loaded.build_instruction(), graph.build_instruction());
        assert_eq!(loaded.to_json().unwrap(), json, "save format is stable");
        assert_eq!(loaded.compile().unwrap(), graph.compile().unwrap());

        // Leaving the optional build instruction out is fine.
        graph.set_build_instruction(None).unwrap();
        let mut raw_without = serde_json::to_value(&graph).unwrap();
        assert!(raw_without.get("build_instruction").is_none());
        raw_without
            .as_object_mut()
            .unwrap()
            .remove("build_instruction");
        let parsed: Graph = serde_json::from_value(raw_without).unwrap();
        assert_eq!(parsed.build_instruction(), None);
        assert_eq!(parsed, graph);

        // Blank instructions normalize to None through the setter.
        graph.set_build_instruction(Some("   \n\t".into())).unwrap();
        assert_eq!(graph.build_instruction(), None);
        // Non-blank instructions are stored verbatim.
        graph
            .set_build_instruction(Some("  Keep it small.  ".into()))
            .unwrap();
        assert_eq!(graph.build_instruction(), Some("  Keep it small.  "));
        graph.compile().unwrap();
    }

    #[test]
    fn version_validation_rejects_newer_older_missing_and_invalid_versions() {
        let graph = Graph::default();
        let base: serde_json::Value = serde_json::from_str(&graph.to_json().unwrap()).unwrap();

        let mut newer = base.clone();
        newer["version"] = serde_json::json!(GRAPH_SCHEMA_VERSION + 1);
        let err = Graph::from_json(&newer.to_string()).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("newer"), "{message}");
        assert!(message.contains("version 2"), "{message}");
        assert!(message.contains("aero"), "{message}");

        let mut older = base.clone();
        older["version"] = serde_json::json!(0);
        let err = Graph::from_json(&older.to_string()).unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported graph schema version 0"),
            "{err}"
        );

        let mut missing = base.clone();
        missing.as_object_mut().unwrap().remove("version");
        let err = Graph::from_json(&missing.to_string()).unwrap_err();
        assert!(
            err.to_string().contains("missing") && err.to_string().contains("version"),
            "{err}"
        );

        let mut wrong_type = base.clone();
        wrong_type["version"] = serde_json::json!("1");
        let err = Graph::from_json(&wrong_type.to_string()).unwrap_err();
        assert!(err.to_string().contains("non-negative integer"), "{err}");

        let err = Graph::from_json("[]").unwrap_err();
        assert!(err.to_string().contains("must be an object"), "{err}");
        let err = Graph::from_json("{ not json").unwrap_err();
        assert!(err.to_string().contains("invalid graph JSON"), "{err}");
    }

    #[test]
    fn load_and_validate_reject_malformed_graphs_without_silent_omission() {
        // Build a compact valid graph: A -> B, one image on A, one Note.
        let mut graph = Graph::new();
        let a = graph
            .add_node(NodeKind::Function, "A", "Body A", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Function, "B", "Body B", 10.0, 10.0)
            .unwrap();
        let c = graph
            .add_node(NodeKind::Note, "C", "Body C", 20.0, 20.0)
            .unwrap();
        let edge_ab = graph.connect(a, b).unwrap();
        let image_id = attach_png(&mut graph, a, "pic.png", 5);
        let base: serde_json::Value = serde_json::from_str(&graph.to_json().unwrap()).unwrap();

        let parse = |value: &serde_json::Value| -> String {
            Graph::from_json(&value.to_string())
                .expect_err("malformed graph must be rejected")
                .to_string()
        };

        // Unknown top-level and nested fields.
        let mut value = base.clone();
        value["surprise"] = serde_json::json!(true);
        assert!(parse(&value).contains("unknown field"), "{}", parse(&value));
        let mut value = base.clone();
        value["nodes"][0]["extra"] = serde_json::json!(1);
        assert!(parse(&value).contains("unknown field"), "{}", parse(&value));
        let mut value = base.clone();
        value["edges"][0]["label"] = serde_json::json!("x");
        assert!(parse(&value).contains("unknown field"), "{}", parse(&value));

        // Missing required collections.
        for field in ["nodes", "edges", "images"] {
            let mut value = base.clone();
            value.as_object_mut().unwrap().remove(field);
            let message = parse(&value);
            assert!(message.contains(field), "{field}: {message}");
        }

        // Duplicate node id.
        let mut value = base.clone();
        let duplicate = value["nodes"][0]["id"].clone();
        value["nodes"][1]["id"] = duplicate;
        let message = parse(&value);
        assert!(message.contains("duplicate node id"), "{message}");

        // Non-finite coordinates cannot be represented as JSON floats, but a
        // string coordinate is malformed.
        let mut value = base.clone();
        value["nodes"][0]["x"] = serde_json::json!("left");
        assert!(parse(&value).contains("invalid type"), "{}", parse(&value));

        // Blank title and body remain loadable editing states; compile rejects them.
        let mut value = base.clone();
        value["nodes"][2]["body"] = serde_json::json!("   ");
        let editing = Graph::from_json(&value.to_string()).unwrap();
        let err = editing.compile().unwrap_err();
        assert!(err.to_string().contains("body is empty"), "{err}");

        // Blank build instruction is malformed on disk.
        let mut value = base.clone();
        value["build_instruction"] = serde_json::json!(" \n ");
        let message = parse(&value);
        assert!(message.contains("build_instruction is blank"), "{message}");

        // Edge referencing a missing node.
        let mut value = base.clone();
        value["edges"][0]["to"] = serde_json::json!(Uuid::new_v4().to_string());
        let message = parse(&value);
        assert!(message.contains("which does not exist"), "{message}");

        // Self-edge.
        let mut value = base.clone();
        value["edges"][0]["to"] = value["edges"][0]["from"].clone();
        let message = parse(&value);
        assert!(message.contains("self-dependency"), "{message}");

        // Duplicate edge pair.
        let mut value = base.clone();
        let mut duplicate_edge = value["edges"][0].clone();
        duplicate_edge["id"] = serde_json::json!(Uuid::new_v4().to_string());
        value["edges"].as_array_mut().unwrap().push(duplicate_edge);
        let message = parse(&value);
        assert!(message.contains("duplicate dependency"), "{message}");

        // Duplicate edge id.
        let mut value = base.clone();
        let mut duplicate_id_edge = value["edges"][0].clone();
        duplicate_id_edge["from"] = serde_json::json!(a.to_string());
        duplicate_id_edge["to"] = serde_json::json!(c.to_string());
        value["edges"]
            .as_array_mut()
            .unwrap()
            .push(duplicate_id_edge);
        let message = parse(&value);
        assert!(message.contains("duplicate edge id"), "{message}");

        // Cyclic graph written by hand (A -> B and B -> A, plus a longer cycle).
        let mut value = base.clone();
        let reverse = serde_json::json!({
            "id": Uuid::new_v4().to_string(),
            "from": b.to_string(),
            "to": a.to_string(),
        });
        value["edges"].as_array_mut().unwrap().push(reverse);
        let message = parse(&value);
        assert!(message.contains("cycle"), "{message}");
        assert!(
            message.contains("disconnect at least one edge"),
            "{message}"
        );
        assert!(
            message.contains(&a.to_string()) && message.contains(&b.to_string()),
            "{message}"
        );

        let mut value = base.clone();
        value["edges"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": Uuid::new_v4().to_string(),
                "from": b.to_string(),
                "to": c.to_string(),
            }));
        value["edges"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": Uuid::new_v4().to_string(),
                "from": c.to_string(),
                "to": a.to_string(),
            }));
        let message = parse(&value);
        assert!(message.contains("cycle"), "{message}");
        assert!(message.contains(&c.to_string()), "{message}");

        // Nil ids.
        let mut value = base.clone();
        value["nodes"][0]["id"] = serde_json::json!(Uuid::nil().to_string());
        let message = parse(&value);
        assert!(message.contains("nil UUID"), "{message}");
        let mut value = base.clone();
        value["edges"][0]["id"] = serde_json::json!(Uuid::nil().to_string());
        let message = parse(&value);
        assert!(message.contains("nil UUID"), "{message}");
        let mut value = base.clone();
        value["images"][0]["id"] = serde_json::json!(Uuid::nil().to_string());
        let message = parse(&value);
        assert!(message.contains("nil UUID"), "{message}");

        // Missing image reference on a node.
        let mut value = base.clone();
        value["nodes"][0]["image_ids"] = serde_json::json!([Uuid::new_v4().to_string()]);
        let message = parse(&value);
        assert!(
            message.contains("missing from the graph's image store"),
            "{message}"
        );

        // Duplicate image reference on one node.
        let mut value = base.clone();
        value["nodes"][0]["image_ids"] =
            serde_json::json!([image_id.to_string(), image_id.to_string()]);
        let message = parse(&value);
        assert!(message.contains("more than once"), "{message}");

        // Orphan stored image is rejected rather than silently dropped.
        let mut value = base.clone();
        value["nodes"][0]["image_ids"] = serde_json::json!([]);
        let message = parse(&value);
        assert!(message.contains("not attached to any node"), "{message}");

        // Duplicate stored image ids: reusing the id is rejected even though
        // the orphan check would also fail on the extra copy.
        let mut value = base.clone();
        let duplicate_image = value["images"][0].clone();
        value["images"]
            .as_array_mut()
            .unwrap()
            .push(duplicate_image);
        let message = parse(&value);
        assert!(message.contains("duplicate stored image id"), "{message}");

        // A second stored image with a fresh id but no node reference is an
        // orphan and is rejected too.
        let mut value = base.clone();
        let mut orphan_image = value["images"][0].clone();
        orphan_image["id"] = serde_json::json!(Uuid::new_v4().to_string());
        value["images"].as_array_mut().unwrap().push(orphan_image);
        let message = parse(&value);
        assert!(message.contains("not attached to any node"), "{message}");

        // Corrupt base64.
        let mut value = base.clone();
        value["images"][0]["data"] = serde_json::json!("not base64!!!");
        let message = parse(&value);
        assert!(message.contains("invalid base64 image data"), "{message}");

        // Valid base64, but not a valid PNG.
        let mut value = base.clone();
        value["images"][0]["data"] = serde_json::json!(STANDARD.encode(b"plain text"));
        let message = parse(&value);
        assert!(message.contains("malformed"), "{message}");

        // Valid image bytes with mismatched declared format.
        let mut value = base.clone();
        value["images"][0]["media_type"] = serde_json::json!("webp");
        let message = parse(&value);
        assert!(message.contains("labelled WebP"), "{message}");
        assert!(message.contains("PNG"), "{message}");

        // Valid image bytes with mismatched dimensions.
        let mut value = base.clone();
        value["images"][0]["width"] = serde_json::json!(999);
        let message = parse(&value);
        assert!(message.contains("labelled 999x4"), "{message}");

        // Invalid file names: blank, backslash, slash.
        let mut value = base.clone();
        value["images"][0]["file_name"] = serde_json::json!("  ");
        let message = parse(&value);
        assert!(message.contains("blank file_name"), "{message}");
        let mut value = base.clone();
        value["images"][0]["file_name"] = serde_json::json!("../escape.png");
        let message = parse(&value);
        assert!(message.contains("path separator"), "{message}");
        for invalid in [
            "line\nbreak.png",
            "control\u{7}name.png",
            ".",
            "..",
            " leading.png",
        ] {
            let mut value = base.clone();
            value["images"][0]["file_name"] = serde_json::json!(invalid);
            let message = parse(&value);
            assert!(message.contains("file_name"), "{invalid:?}: {message}");
        }
        let mut value = base.clone();
        value["images"][0]["file_name"] =
            serde_json::json!("a".repeat(MAX_IMAGE_FILE_NAME_BYTES + 1));
        let message = parse(&value);
        assert!(message.contains("image file name limit"), "{message}");

        // Base64 that decodes to a real image but is over the byte limit is
        // rejected by validation too (no file path involved).
        let mut value = base.clone();
        let mut oversized = vec![0u8; MAX_IMAGE_BYTES + 1];
        oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        value["images"][0]["data"] = serde_json::json!(STANDARD.encode(&oversized));
        let message = parse(&value);
        assert!(message.contains("exceeding"), "{message}");

        // The untouched base still parses, proving the mutations were the cause.
        let valid = Graph::from_json(&base.to_string()).unwrap();
        assert_eq!(valid.edge_count(), 1);
        assert_eq!(valid.edge(edge_ab).unwrap().to, b);
    }

    // -- Persistence --------------------------------------------------------

    #[test]
    fn save_and_load_are_atomic_overwrite_safe_and_leave_only_the_target() {
        let temp = TempDir::new("save");
        let target = temp.path().join("nested").join("project.aero.json");

        let mut graph = Graph::default();
        let function = graph
            .nodes()
            .iter()
            .find(|node| node.kind == NodeKind::Function)
            .unwrap()
            .id;
        let bytes = png_bytes(12, 7, 90);
        let image = graph
            .attach_image_bytes(function, Some("mockup.png".into()), &bytes)
            .unwrap();
        graph.save_to_path(&target).unwrap();

        let entries: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries,
            vec!["project.aero.json".to_string()],
            "no temp files left behind"
        );

        let on_disk = fs::read_to_string(&target).unwrap();
        assert_eq!(on_disk, graph.to_json().unwrap());
        let loaded = Graph::load_from_path(&target).unwrap();
        assert_eq!(loaded, graph);
        assert_eq!(
            loaded.image(image.image_id).unwrap().bytes(),
            bytes.as_slice()
        );

        // Overwrite with a changed graph (new title, removed image).
        let old_image = loaded.images().to_vec();
        let mut changed = loaded;
        changed
            .edit_node(
                function,
                NodeEdit {
                    title: Some("Slug generation revised".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        changed.detach_image(function, image.image_id).unwrap();
        changed
            .set_build_instruction(Some("Ship the smallest clean change.".into()))
            .unwrap();
        changed.save_to_path(&target).unwrap();
        assert!(changed.image(image.image_id).is_none());
        assert!(!old_image.is_empty());

        let entries: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["project.aero.json".to_string()]);
        let reloaded = Graph::load_from_path(&target).unwrap();
        assert_eq!(reloaded, changed);
        assert_eq!(reloaded.images().len(), 0);
        assert_eq!(
            reloaded.node(function).unwrap().title,
            "Slug generation revised"
        );

        // Loading a missing file and a corrupt file gives path-specific errors.
        let missing = temp.path().join("does-not-exist.json");
        let err = Graph::load_from_path(&missing).unwrap_err();
        assert!(err.to_string().contains("does-not-exist.json"), "{err}");
        let corrupt = temp.path().join("corrupt.json");
        fs::write(&corrupt, "{ \"version\": 1, \"nodes\": [ }").unwrap();
        let err = Graph::load_from_path(&corrupt).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("corrupt.json"), "{message}");
        assert!(
            message.contains("invalid graph JSON") || message.contains("cannot load"),
            "{message}"
        );

        // A path without a file name is rejected.
        let err = graph.save_to_path(temp.path().join("..")).unwrap_err();
        assert!(err.to_string().contains("no file name"), "{err}");
    }

    #[test]
    fn failed_save_does_not_clobber_existing_file_or_leave_temp_files() {
        let temp = TempDir::new("atomic");
        let target = temp.path().join("graph.json");
        let good = Graph::starter();
        good.save_to_path(&target).unwrap();
        let original = fs::read(&target).unwrap();

        // Rename over a non-empty directory fails; the directory must survive
        // and no temporary file may be left in the parent.
        let blocking_dir = temp.path().join("blocked");
        fs::create_dir_all(blocking_dir.join("child")).unwrap();
        let err = good.save_to_path(&blocking_dir).unwrap_err();
        assert!(err.to_string().contains("blocked"), "{err}");
        assert!(blocking_dir.join("child").is_dir());
        let mut names: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["blocked".to_string(), "graph.json".to_string()]);
        assert_eq!(fs::read(&target).unwrap(), original);

        // Saving to an unwritable target reports an error with the path.
        let err = good.save_to_path("/").unwrap_err();
        assert!(
            err.to_string().contains("no file name") || err.to_string().contains("cannot"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn overwriting_saved_graph_keeps_private_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new("save-permissions");
        let target = temp.path().join("graph.json");
        let graph = Graph::starter();
        fs::write(&target, b"previous").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

        graph.save_to_path(&target).unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(Graph::load_from_path(&target).unwrap(), graph);
    }

    // -- Compilation --------------------------------------------------------

    #[test]
    fn compile_starter_is_deterministic_type_aware_and_actionable() {
        let graph = Graph::starter();
        let first = graph.compile().unwrap();
        let second = graph.compile().unwrap();
        assert_eq!(first, second, "compile is deterministic");
        assert!(first.images.is_empty());
        assert_eq!(first.node_order, graph.dependency_order().unwrap());
        assert_eq!(first.node_order.len(), 4);

        let order: Vec<&str> = first
            .node_order
            .iter()
            .map(|id| graph.node(*id).unwrap().title.as_str())
            .collect();
        assert_eq!(
            order,
            vec![
                "Project guardrails",
                "Slug generation",
                "Link registry",
                "Checks before you finish"
            ]
        );

        let md = &first.markdown;
        assert!(md.starts_with("# Coding brief\n\n"));
        assert!(md.contains("## Build instruction\n\n"));
        assert!(md.contains(graph.build_instruction().unwrap()));
        assert!(md.contains("## Execution requirements"));
        assert!(md.contains(
            "Implement the requested changes as working files in the selected workspace"
        ));
        assert!(md.contains("Verify the finished implementation in the selected workspace"));
        assert!(md.contains("- Nodes: 4 (System: 1, Function: 2, Note: 1)"));
        assert!(md.contains("- Dependencies: 3"));
        assert!(md.contains("- Attached images: 0"));
        assert!(md.contains("- Dependency order: 1 → 2 → 3 → 4"));

        // Sections appear in dependency order and use type-aware labels/roles.
        let positions: Vec<usize> = [
            "### 1. [System] Project guardrails",
            "### 2. [Function] Slug generation",
            "### 3. [Function] Link registry",
            "### 4. [Note] Checks before you finish",
        ]
        .iter()
        .map(|heading| {
            md.find(heading)
                .unwrap_or_else(|| panic!("missing heading {heading}"))
        })
        .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(md.contains("- Role: Standing guidance that applies throughout this brief."));
        assert!(md.contains("- Role: Required implementation work in the selected workspace."));
        assert!(md.contains("- Role: Context and verification guidance"));
        assert!(md.contains("1. [System] Project guardrails"));
        assert!(md.contains("  - 1. [System] Project guardrails"));
        assert!(md.contains("  - 2. [Function] Slug generation"));
        assert!(md.contains("— depends on 1, 2"));
        assert!(md.contains("— no prerequisites"));
        assert!(md.contains("`slugify(input: &str) -> String`"));
        assert!(md.contains("`LinkRegistry`"));
        assert!(md.contains("Checks before you finish"));
        assert!(md.ends_with('\n'));

        // Removing the optional instruction omits its section cleanly.
        let mut no_instruction = graph.clone();
        no_instruction.set_build_instruction(None).unwrap();
        let compiled = no_instruction.compile().unwrap();
        assert!(!compiled.markdown.contains("## Build instruction"));
        assert!(compiled.markdown.contains("## Execution requirements"));
        no_instruction.validate().unwrap();
    }

    #[test]
    fn compile_covers_connected_and_disconnected_nodes_with_ordered_images() {
        let mut graph = Graph::new();
        // Deliberately interleave creation order, kinds, and independence.
        let note = graph
            .add_node(
                NodeKind::Note,
                "Wrap-up note",
                "Check the edge cases.",
                0.0,
                0.0,
            )
            .unwrap();
        let system = graph
            .add_node(
                NodeKind::System,
                "Global rules",
                "Keep it simple.",
                0.0,
                0.0,
            )
            .unwrap();
        let a = graph
            .add_node(NodeKind::Function, "Alpha", "Implement alpha.", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(
                NodeKind::Function,
                "Beta",
                "Implement beta using alpha.",
                0.0,
                0.0,
            )
            .unwrap();
        let island = graph
            .add_node(
                NodeKind::Function,
                "Island",
                "Independent disconnected task.",
                0.0,
                0.0,
            )
            .unwrap();
        let tail = graph
            .add_node(
                NodeKind::Note,
                "Trailing note",
                "Mention the limits.",
                0.0,
                0.0,
            )
            .unwrap();

        // Chain system -> a -> b -> note; island and tail are disconnected.
        graph.connect(system, a).unwrap();
        graph.connect(a, b).unwrap();
        graph.connect(b, note).unwrap();
        // An independent edge from the disconnected island to the tail, which
        // makes tail depend on island (not on the main chain).
        graph.connect(island, tail).unwrap();

        // Import in an order unrelated to compiled order; share one image.
        let island_first = png_bytes(4, 3, 101);
        let common = png_bytes(5, 4, 102);
        let beta_img = jpeg_bytes(6, 5, 103);
        let alpha_img = webp_bytes(7, 6, 104);
        let tail_img = png_bytes(8, 7, 105);

        let common_id = graph
            .attach_image_bytes(island, Some("common.png".into()), &common)
            .unwrap()
            .image_id;
        let island_first_id = graph
            .attach_image_bytes(island, Some("island-first.png".into()), &island_first)
            .unwrap()
            .image_id;
        // Attach common after the first image on the island.
        graph
            .attach_image_bytes(island, Some("ignored-copy.png".into()), &common)
            .unwrap();
        assert_eq!(
            graph.node(island).unwrap().image_ids,
            vec![common_id, island_first_id]
        );

        let alpha_id = graph
            .attach_image_bytes(a, Some("alpha.webp".into()), &alpha_img)
            .unwrap()
            .image_id;
        let beta_id = graph
            .attach_image_bytes(b, Some("beta.jpg".into()), &beta_img)
            .unwrap()
            .image_id;
        graph
            .attach_image_bytes(b, Some("common-b.png".into()), &common)
            .unwrap();
        let tail_id = graph
            .attach_image_bytes(tail, Some("tail.png".into()), &tail_img)
            .unwrap()
            .image_id;

        // Only one copy of "common" is stored in the graph.
        assert_eq!(graph.image_count(), 5);

        // Stable Kahn order: initially ready are system(1) and island(4).
        // Pop system -> a(2) becomes ready and is popped next -> b(3) -> note(0)
        // becomes ready and, being earliest in creation order, jumps ahead of
        // island(4). Then island -> tail(5). Note is disconnected from creation
        // order but not from the chain: it depends on Beta.
        let expected_order = vec![system, a, b, note, island, tail];
        assert_eq!(graph.dependency_order().unwrap(), expected_order);

        let compiled = graph.compile().unwrap();
        assert_eq!(compiled.node_order, expected_order);
        assert_eq!(
            compiled.image_count(),
            6,
            "one compiled image per attachment"
        );

        let summary: Vec<(usize, NodeId, ImageId, ImageMediaType, u32, u32)> = compiled
            .images
            .iter()
            .map(|image| {
                (
                    image.index,
                    image.node_id,
                    image.image_id,
                    image.media_type,
                    image.width,
                    image.height,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, a, alpha_id, ImageMediaType::WebP, 7, 6),
                (2, b, beta_id, ImageMediaType::Jpeg, 6, 5),
                (3, b, common_id, ImageMediaType::Png, 5, 4),
                (4, island, common_id, ImageMediaType::Png, 5, 4),
                (5, island, island_first_id, ImageMediaType::Png, 4, 3),
                (6, tail, tail_id, ImageMediaType::Png, 8, 7),
            ]
        );
        assert_eq!(
            compiled
                .images
                .iter()
                .map(|image| image.bytes().to_vec())
                .collect::<Vec<_>>(),
            vec![
                alpha_img.clone(),
                beta_img.clone(),
                common.clone(),
                common.clone(),
                island_first.clone(),
                tail_img.clone(),
            ]
        );
        assert_eq!(
            compiled
                .images
                .iter()
                .map(|image| image.reference.as_str())
                .collect::<Vec<_>>(),
            vec![
                "{{image:1}}",
                "{{image:2}}",
                "{{image:3}}",
                "{{image:4}}",
                "{{image:5}}",
                "{{image:6}}",
            ]
        );
        assert_eq!(compiled.images[2].image_id, compiled.images[3].image_id);
        // Repeated references to one stored image share the same byte buffer
        // with the graph instead of copying it per attachment.
        assert!(Arc::ptr_eq(
            &compiled.images[2].data,
            &compiled.images[3].data
        ));
        assert!(Arc::ptr_eq(
            &compiled.images[2].data,
            &graph.image(common_id).unwrap().data
        ));
        assert_eq!(compiled.image(1), Some(&compiled.images[0]));
        assert_eq!(compiled.image(6), Some(&compiled.images[5]));
        assert_eq!(compiled.image(0), None);
        assert_eq!(compiled.image(7), None);
        assert_eq!(compiled.images[0].node_title, "Alpha");
        assert_eq!(compiled.images[0].node_index, 2);
        assert_eq!(compiled.images[0].node_kind, NodeKind::Function);
        assert_eq!(compiled.images[3].node_index, 5);
        assert_eq!(compiled.images[5].node_index, 6);

        let md = &compiled.markdown;
        assert!(md.contains("- Nodes: 6 (System: 1, Function: 3, Note: 2)"));
        assert!(md.contains("- Dependencies: 4"));
        assert!(md.contains("- Attached images: 6"));
        assert!(md.contains("- Dependency order: 1 → 2 → 3 → 4 → 5 → 6"));

        // Every title appears, including disconnected ones, and sections are in
        // dependency order.
        let section_order: Vec<usize> = [
            "### 1. [System] Global rules",
            "### 2. [Function] Alpha",
            "### 3. [Function] Beta",
            "### 4. [Note] Wrap-up note",
            "### 5. [Function] Island",
            "### 6. [Note] Trailing note",
        ]
        .iter()
        .map(|needle| {
            md.find(needle)
                .unwrap_or_else(|| panic!("missing {needle}"))
        })
        .collect();
        assert!(section_order.windows(2).all(|pair| pair[0] < pair[1]));

        // Prerequisite lists are explicit for the chain and the disconnected
        // component.
        assert!(md.contains("— no prerequisites"));
        assert!(md.contains("2. [Function] Alpha (`"));
        assert!(md.contains("— depends on 1"));
        assert!(md.contains("3. [Function] Beta (`"));
        assert!(md.contains("— depends on 2"));
        assert!(md.contains("4. [Note] Wrap-up note (`"));
        assert!(md.contains("— depends on 3"));
        assert!(md.contains("  - 3. [Function] Beta"));
        assert!(md.contains("  - 5. [Function] Island"));
        assert!(md.contains("6. [Note] Trailing note (`"));
        assert!(md.contains("— depends on 5"));

        // Image references appear in each owning section in the same global
        // order as the returned bytes, and IDs are present for both references.
        let beta_section = md.find("### 3. [Function] Beta").unwrap();
        let note_section = md.find("### 4. [Note] Wrap-up note").unwrap();
        let island_section = md.find("### 5. [Function] Island").unwrap();
        let tail_section = md.find("### 6. [Note] Trailing note").unwrap();
        let beta_text = &md[beta_section..note_section];
        let island_text = &md[island_section..tail_section];
        assert!(beta_text.contains("{{image:2}}") && beta_text.contains("{{image:3}}"));
        assert!(island_text.contains("{{image:4}}") && island_text.contains("{{image:5}}"));
        assert!(
            island_text.find("{{image:4}}").unwrap() < island_text.find("{{image:5}}").unwrap()
        );
        assert!(beta_text.contains(&beta_id.to_string()));
        assert!(beta_text.contains(&common_id.to_string()));
        assert!(island_text.contains(&common_id.to_string()));
        assert!(
            beta_text.contains(&b.to_string()),
            "node_id reference is in the image line"
        );
        assert!(island_text.contains(&island.to_string()));
        assert!(!island_text.contains(&b.to_string()));
        assert!(island_text.contains("common.png"));
        assert!(!beta_text.contains("{{image:1}}"));
        assert!(
            !island_text.contains("{{image:3}}"),
            "image numbers are global, not per node"
        );
        assert!(md[tail_section..].contains("{{image:6}}"));

        // Relaxed validation also passes, and saving/loading preserves the
        // exact compile output byte-for-byte.
        graph.validate().unwrap();
        let loaded = Graph::from_json(&graph.to_json().unwrap()).unwrap();
        assert_eq!(loaded.compile().unwrap(), compiled);

        // Recompiling after no change is byte-identical.
        assert_eq!(graph.compile().unwrap(), compiled);
    }

    #[test]
    fn compile_rejects_empty_malformed_and_functionless_builds() {
        // Empty graph.
        let err = Graph::new().compile().unwrap_err();
        let message = err.to_string();
        assert!(message.contains("empty graph"), "{message}");
        assert!(message.contains("add at least one Function"), "{message}");

        // System + Note only: no Function to implement.
        let mut graph = Graph::new();
        let system = graph
            .add_node(NodeKind::System, "Rules", "Follow the rules.", 0.0, 0.0)
            .unwrap();
        let note = graph
            .add_node(NodeKind::Note, "Note", "Remember this.", 0.0, 0.0)
            .unwrap();
        graph.connect(system, note).unwrap();
        graph.validate().unwrap();
        let err = graph.compile().unwrap_err();
        assert!(err.to_string().contains("no Function nodes"), "{err}");
        assert!(
            err.to_string().contains("add at least one Function"),
            "{err}"
        );

        // Blank title on a Function.
        let function = graph
            .add_node(
                NodeKind::Function,
                "  \t ",
                "Implement the feature.",
                0.0,
                0.0,
            )
            .unwrap();
        let err = graph.compile().unwrap_err();
        let message = err.to_string();
        assert!(message.contains("title is empty"), "{message}");
        assert!(!message.contains("Slug"));
        assert!(
            message.contains("add a title or remove the node"),
            "{message}"
        );
        assert!(message.contains(&function.to_string()), "{message}");

        // Blank body on any kind is rejected, including System and Note.
        graph
            .edit_node(
                function,
                NodeEdit {
                    title: Some("Feature".into()),
                    body: Some(" \n\t ".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        let err = graph.compile().unwrap_err();
        assert!(
            err.to_string().contains("Feature") && err.to_string().contains("body is empty"),
            "{err}"
        );

        graph
            .edit_node(
                function,
                NodeEdit {
                    body: Some("Implement it well.".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        graph.compile().unwrap();

        graph
            .edit_node(
                system,
                NodeEdit {
                    body: Some("".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        let err = graph.compile().unwrap_err();
        assert!(
            err.to_string().contains("Rules") && err.to_string().contains("System"),
            "{err}"
        );
        assert!(err.to_string().contains("body is empty"), "{err}");
        graph
            .edit_node(
                system,
                NodeEdit {
                    body: Some("Rules restored.".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        graph.compile().unwrap();

        graph
            .edit_node(
                note,
                NodeEdit {
                    title: Some("\t".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        let err = graph.compile().unwrap_err();
        assert!(
            err.to_string().contains("Note") && err.to_string().contains("title is empty"),
            "{err}"
        );
        graph
            .edit_node(
                note,
                NodeEdit {
                    title: Some("Reminder".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        graph.compile().unwrap();

        // Multi-line titles (LF or CR) are malformed headings.
        for bad_title in [
            "First line\nSecond line",
            "Carriage\rReturn",
            "CRLF\r\nTitle",
        ] {
            graph
                .edit_node(
                    function,
                    NodeEdit {
                        title: Some(bad_title.into()),
                        ..NodeEdit::default()
                    },
                )
                .unwrap();
            graph
                .validate()
                .expect("multiline title is an editing state");
            let err = graph.compile().unwrap_err();
            let message = err.to_string();
            assert!(message.contains("single line"), "{message}");
            assert!(message.contains("remove the line break"), "{message}");
        }
        graph
            .edit_node(
                function,
                NodeEdit {
                    title: Some("Feature".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();

        // CRLF and surrounding whitespace in bodies are normalized in output.
        graph
            .edit_node(
                function,
                NodeEdit {
                    body: Some("\r\n  Line one.\r\nLine two.\r\n\r\n".into()),
                    ..NodeEdit::default()
                },
            )
            .unwrap();
        let compiled = graph.compile().unwrap();
        assert!(
            compiled.markdown.contains("\n\nLine one.\nLine two.\n"),
            "{}",
            compiled.markdown
        );
        assert!(!compiled.markdown.contains('\r'));

        // Build instruction blanks cannot be introduced through the setter, and
        // a previously exported file with one is rejected on load/compile.
        graph.set_build_instruction(Some("  \n ".into())).unwrap();
        assert_eq!(graph.build_instruction(), None);
        let mut value: serde_json::Value = serde_json::from_str(&graph.to_json().unwrap()).unwrap();
        value["build_instruction"] = serde_json::json!("   ");
        let err = Graph::from_json(&value.to_string()).unwrap_err();
        assert!(
            err.to_string().contains("build_instruction is blank"),
            "{err}"
        );
    }

    #[test]
    fn compile_does_not_mutate_or_omit_any_node_or_edge() {
        // Every node and edge in a graph with duplicate-looking titles must be
        // represented; nothing is merged, sorted away, or hidden.
        let mut graph = Graph::new();
        let a = graph
            .add_node(NodeKind::Function, "Same title", "First body.", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Function, "Same title", "Second body.", 0.0, 0.0)
            .unwrap();
        let c = graph
            .add_node(NodeKind::Function, "Same title", "Third body.", 0.0, 0.0)
            .unwrap();
        graph.connect(a, b).unwrap();
        graph.connect(a, c).unwrap();
        graph.connect(b, c).unwrap();

        let before = graph.clone();
        let compiled = graph.compile().unwrap();
        assert_eq!(graph, before, "compile never mutates the graph");
        assert_eq!(compiled.node_order, vec![a, b, c]);
        let md = &compiled.markdown;
        assert!(md.contains("### 1. [Function] Same title"));
        assert!(md.contains("### 2. [Function] Same title"));
        assert!(md.contains("### 3. [Function] Same title"));
        assert!(
            md.contains("First body.") && md.contains("Second body.") && md.contains("Third body.")
        );
        assert!(md.find("First body.").unwrap() < md.find("Second body.").unwrap());
        assert!(md.find("Second body.").unwrap() < md.find("Third body.").unwrap());
        assert!(
            md.contains(&a.to_string())
                && md.contains(&b.to_string())
                && md.contains(&c.to_string())
        );
        assert!(md.contains("— depends on 1, 2"));
        assert_eq!(compiled.images.len(), 0);
    }

    // -- Freehand ink -------------------------------------------------------

    fn ink_point(x: f32, y: f32, pressure: f32) -> InkPoint {
        InkPoint { x, y, pressure }
    }

    fn ink_stroke(points: Vec<InkPoint>, color: u32, width: f32) -> Stroke {
        Stroke {
            points,
            color,
            width,
        }
    }

    fn count_non_background(image: &image::RgbaImage) -> usize {
        image
            .pixels()
            .filter(|pixel| pixel.0[..3] != graph_background_rgb())
            .count()
    }

    fn graph_background_rgb() -> [u8; 3] {
        [0x0c, 0x1f, 0x28]
    }

    fn decode_drawing(png: &[u8]) -> image::RgbaImage {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "real PNG signature");
        image::load_from_memory_with_format(png, ImageFormat::Png)
            .expect("drawing must decode as PNG")
            .to_rgba8()
    }

    #[test]
    fn legacy_json_without_strokes_loads_and_reserializes_identically() {
        // A pre-ink graph file has no `strokes` field at all.
        let legacy = r#"{
  "version": 1,
  "nodes": [
    {
      "id": "10000000-0000-4000-8000-000000000001",
      "kind": "function",
      "title": "Legacy task",
      "body": "Implement the legacy task.",
      "x": 12.5,
      "y": -8.0,
      "image_ids": []
    },
    {
      "id": "10000000-0000-4000-8000-000000000002",
      "kind": "system",
      "title": "Rules",
      "body": "Keep it simple.",
      "x": 0.0,
      "y": 0.0,
      "image_ids": []
    }
  ],
  "edges": [
    {
      "id": "20000000-0000-4000-8000-000000000001",
      "from": "10000000-0000-4000-8000-000000000002",
      "to": "10000000-0000-4000-8000-000000000001"
    }
  ],
  "images": []
}"#;
        let loaded = Graph::from_json(legacy).expect("legacy JSON must load");
        assert!(loaded.strokes().is_empty());
        assert_eq!(loaded.node_count(), 2);
        assert_eq!(loaded.edge_count(), 1);
        assert_eq!(loaded.version(), 1);

        // Re-serializing an ink-free graph remains the exact old shape: no
        // `strokes` key is emitted, so untouched graphs stay byte-compatible.
        let reserialized = loaded.to_json().unwrap();
        assert!(
            !reserialized.contains("\"strokes\""),
            "ink-free graphs must not gain a strokes field:\n{reserialized}"
        );
        let expected_value: serde_json::Value = serde_json::from_str(legacy).unwrap();
        let actual_value: serde_json::Value = serde_json::from_str(&reserialized).unwrap();
        assert_eq!(actual_value, expected_value);
        assert_eq!(
            Graph::from_json(&reserialized).unwrap(),
            loaded,
            "legacy roundtrip is lossless"
        );
        let compiled = loaded.compile().unwrap();
        assert_eq!(compiled.images.len(), 0);
        assert!(!compiled.markdown.contains("Freehand drawing"));

        // Adding ink introduces the field; removing it returns to the old form.
        let mut with_ink = loaded.clone();
        with_ink
            .add_stroke(ink_stroke(
                vec![ink_point(1.0, 2.0, 1.0), ink_point(3.0, 4.0, 0.5)],
                0x112233,
                3.0,
            ))
            .unwrap();
        let ink_json = with_ink.to_json().unwrap();
        assert!(ink_json.contains("\"strokes\""));
        with_ink.clear_strokes();
        assert_eq!(with_ink.to_json().unwrap(), reserialized);
    }

    #[test]
    fn strokes_roundtrip_json_and_snapshots_share_arcs_for_undo_redo() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "Draft", "Draw the flow.", 10.0, 20.0)
            .unwrap();
        let first = ink_stroke(
            vec![
                ink_point(0.0, 0.0, 1.0),
                ink_point(10.0, 5.0, 0.6),
                ink_point(20.0, -5.0, 0.25),
            ],
            0xE8F1F2,
            4.5,
        );
        let dot = ink_stroke(vec![ink_point(100.0, 50.0, 0.5)], 0xFF8800, 12.0);
        graph.add_stroke(first.clone()).unwrap();
        graph.add_stroke(dot.clone()).unwrap();
        assert_eq!(graph.strokes(), vec![first.clone(), dot.clone()].as_slice());

        let json = graph.to_json().unwrap();
        assert!(json.contains("\"strokes\""), "{json}");
        assert!(json.contains("\"points\""), "{json}");
        assert!(json.contains("\"pressure\""), "{json}");
        assert!(json.contains("\"color\""), "{json}");
        assert!(json.contains("\"width\""), "{json}");
        let loaded = Graph::from_json(&json).unwrap();
        assert_eq!(loaded, graph);
        assert_eq!(
            loaded.strokes(),
            vec![first.clone(), dot.clone()].as_slice()
        );
        assert_eq!(loaded.to_json().unwrap(), json, "vector JSON is stable");

        // Graph/undo snapshots share the immutable stroke vector.
        let snapshot = graph.clone();
        assert!(Arc::ptr_eq(&graph.strokes, &snapshot.strokes));
        let mut redo_branch = snapshot.clone();
        assert!(Arc::ptr_eq(&snapshot.strokes, &redo_branch.strokes));

        // Copy-on-write mutation never alters a snapshot, and every clone made
        // before the mutation continues sharing the old arc.
        let third = ink_stroke(vec![ink_point(30.0, 30.0, 1.0)], 0x00FF00, 2.0);
        redo_branch.add_stroke(third.clone()).unwrap();
        assert_eq!(snapshot.strokes().len(), 2);
        assert_eq!(redo_branch.strokes().len(), 3);
        assert!(!Arc::ptr_eq(&snapshot.strokes, &redo_branch.strokes));

        // Typical undo stack: mutate, snapshot, restore clone.
        let mut undo: Vec<Graph> = vec![graph.clone()];
        graph
            .replace_strokes(vec![first.clone(), third.clone()])
            .unwrap();
        undo.push(graph.clone());
        graph.clear_strokes();
        undo.push(graph.clone());
        assert!(graph.strokes().is_empty());
        assert!(graph.strokes_arc_is_shared_for_test(&undo));
        let restored = undo.remove(1);
        assert_eq!(
            restored.strokes(),
            vec![first.clone(), third.clone()].as_slice()
        );
        assert_eq!(restored.node(node).unwrap().title, "Draft");

        // Replacing strokes validates first and never leaks partial edits.
        let before = restored.clone();
        let mut bad = third.clone();
        bad.width = 0.0;
        assert!(restored.clone().replace_strokes(vec![bad.clone()]).is_err());
        assert_eq!(restored, before);
        assert!(restored.clone().replace_strokes(vec![first, bad]).is_err());
        assert_eq!(restored, before);

        let _ = node;
    }

    trait GraphInkTestExt {
        fn strokes_arc_is_shared_for_test(&self, snapshots: &[Graph]) -> bool;
    }

    impl GraphInkTestExt for Graph {
        fn strokes_arc_is_shared_for_test(&self, snapshots: &[Graph]) -> bool {
            snapshots
                .iter()
                .filter(|snapshot| snapshot.strokes.is_empty())
                .all(|snapshot| Arc::ptr_eq(&self.strokes, &snapshot.strokes))
        }
    }

    #[test]
    fn invalid_ink_is_rejected_without_mutating_the_graph() {
        let mut graph = Graph::new();
        graph
            .add_node(NodeKind::Function, "Task", "Do it.", 0.0, 0.0)
            .unwrap();
        let valid = ink_stroke(vec![ink_point(1.0, 2.0, 1.0)], 0xFFFFFF, 4.0);
        graph.add_stroke(valid.clone()).unwrap();
        let baseline = graph.clone();

        let bad_strokes = [
            ("empty points", ink_stroke(vec![], 0xFFFFFF, 4.0)),
            (
                "zero width",
                ink_stroke(vec![ink_point(0.0, 0.0, 1.0)], 0xFFFFFF, 0.0),
            ),
            (
                "below min width",
                ink_stroke(vec![ink_point(0.0, 0.0, 1.0)], 0xFFFFFF, 0.5),
            ),
            (
                "above max width",
                ink_stroke(vec![ink_point(0.0, 0.0, 1.0)], 0xFFFFFF, 65.0),
            ),
            (
                "NaN width",
                ink_stroke(vec![ink_point(0.0, 0.0, 1.0)], 0xFFFFFF, f32::NAN),
            ),
            (
                "infinite width",
                ink_stroke(vec![ink_point(0.0, 0.0, 1.0)], 0xFFFFFF, f32::INFINITY),
            ),
            (
                "color above RGB",
                ink_stroke(vec![ink_point(0.0, 0.0, 1.0)], 0x0100_0000, 4.0),
            ),
            (
                "NaN x",
                ink_stroke(vec![ink_point(f32::NAN, 0.0, 1.0)], 0xFFFFFF, 4.0),
            ),
            (
                "infinite y",
                ink_stroke(vec![ink_point(0.0, f32::INFINITY, 1.0)], 0xFFFFFF, 4.0),
            ),
            (
                "huge coordinate",
                ink_stroke(
                    vec![ink_point(ink::MAX_INK_WORLD_COORD * 2.0, 0.0, 1.0)],
                    0xFFFFFF,
                    4.0,
                ),
            ),
            (
                "negative pressure",
                ink_stroke(vec![ink_point(0.0, 0.0, -0.01)], 0xFFFFFF, 4.0),
            ),
            (
                "pressure above one",
                ink_stroke(vec![ink_point(0.0, 0.0, 1.01)], 0xFFFFFF, 4.0),
            ),
            (
                "NaN pressure",
                ink_stroke(vec![ink_point(0.0, 0.0, f32::NAN)], 0xFFFFFF, 4.0),
            ),
        ];

        for (label, stroke) in bad_strokes {
            let mut candidate = baseline.clone();
            let err = candidate
                .add_stroke(stroke.clone())
                .expect_err(label)
                .to_string();
            assert!(!err.is_empty(), "{label}");
            assert_eq!(candidate, baseline, "{label} must not mutate");
            assert!(candidate.replace_strokes(vec![stroke]).is_err(), "{label}");
            assert_eq!(candidate, baseline, "{label} replace must not mutate");
        }

        // A single point with zero pressure and valid bounds is a legal dot.
        let mut dots = Graph::new();
        dots.add_stroke(ink_stroke(vec![ink_point(0.0, 0.0, 0.0)], 0, 1.0))
            .unwrap();
        assert_eq!(dots.strokes().len(), 1);

        // Per-stroke point cap.
        let too_many_points = vec![ink_point(0.0, 0.0, 1.0); ink::MAX_INK_POINTS_PER_STROKE + 1];
        let err = graph
            .add_stroke(ink_stroke(too_many_points, 0xFFFFFF, 4.0))
            .unwrap_err()
            .to_string();
        assert!(err.contains("per-stroke limit"), "{err}");
        assert_eq!(graph, baseline);

        // Graph-wide total point cap through add and replace.
        let mut heavy = Graph::new();
        let chunk = vec![ink_point(0.0, 0.0, 1.0); ink::MAX_INK_POINTS_PER_STROKE];
        let chunks_needed = ink::MAX_INK_TOTAL_POINTS / ink::MAX_INK_POINTS_PER_STROKE;
        for index in 0..chunks_needed {
            heavy
                .add_stroke(ink_stroke(chunk.clone(), 0xFFFFFF, 4.0))
                .unwrap_or_else(|err| panic!("chunk {index}: {err}"));
        }
        let err = heavy
            .add_stroke(ink_stroke(chunk.clone(), 0xFFFFFF, 4.0))
            .unwrap_err()
            .to_string();
        assert!(err.contains("total point limit"), "{err}");
        let too_many_chunks = vec![ink_stroke(chunk.clone(), 0xFFFFFF, 4.0); chunks_needed + 2];
        assert!(heavy.replace_strokes(too_many_chunks).is_err());

        // Graph-wide stroke cap (empty point lists would fail earlier, so use
        // the smallest valid stroke).
        let mut many = Graph::new();
        let mut all = Vec::new();
        for index in 0..=ink::MAX_INK_STROKES {
            all.push(ink_stroke(
                vec![ink_point(index as f32, 0.0, 1.0)],
                0xFFFFFF,
                1.0,
            ));
        }
        let err = many.replace_strokes(all.clone()).unwrap_err().to_string();
        assert!(err.contains("stroke limit"), "{err}");

        // Hostile JSON: bad ranges and unknown fields fail loudly on load.
        let base: serde_json::Value = serde_json::from_str(&graph.to_json().unwrap()).unwrap();
        let mut bad_pressure = base.clone();
        bad_pressure["strokes"][0]["points"][0]["pressure"] = serde_json::json!(1.5);
        assert!(Graph::from_json(&bad_pressure.to_string()).is_err());

        let mut bad_width = base.clone();
        bad_width["strokes"][0]["width"] = serde_json::json!(0.0);
        assert!(Graph::from_json(&bad_width.to_string()).is_err());

        let mut bad_color = base.clone();
        bad_color["strokes"][0]["color"] = serde_json::json!(0x1FF_FFFFu32);
        assert!(Graph::from_json(&bad_color.to_string()).is_err());

        let mut empty_points = base.clone();
        empty_points["strokes"][0]["points"] = serde_json::json!([]);
        assert!(Graph::from_json(&empty_points.to_string()).is_err());

        let mut unknown_stroke = base.clone();
        unknown_stroke["strokes"][0]["extra"] = serde_json::json!(true);
        assert!(
            Graph::from_json(&unknown_stroke.to_string())
                .unwrap_err()
                .to_string()
                .contains("unknown field")
        );

        let mut unknown_point = base;
        unknown_point["strokes"][0]["points"][0]["tilt"] = serde_json::json!(0.5);
        assert!(
            Graph::from_json(&unknown_point.to_string())
                .unwrap_err()
                .to_string()
                .contains("unknown field")
        );
    }

    #[test]
    fn json_loading_enforces_ink_and_image_guards_before_large_allocations() {
        let point = r#"{"x":0.0,"y":0.0,"pressure":1.0}"#;

        // Per-stroke point budget is enforced while parsing the point array.
        let too_many_points = vec![point; ink::MAX_INK_POINTS_PER_STROKE + 1].join(",");
        let json = format!(
            r#"{{"version":1,"nodes":[],"edges":[],"images":[],"strokes":[{{"points":[{too_many_points}],"color":16777215,"width":4.0}}]}}"#
        );
        let err = Graph::from_json(&json).unwrap_err().to_string();
        assert!(err.contains("per-stroke limit"), "{err}");

        // The graph-wide total point budget is enforced across strokes.
        let max_stroke_points = vec![point; ink::MAX_INK_POINTS_PER_STROKE].join(",");
        let max_stroke =
            format!(r#"{{"points":[{max_stroke_points}],"color":16777215,"width":4.0}}"#);
        let chunks = ink::MAX_INK_TOTAL_POINTS / ink::MAX_INK_POINTS_PER_STROKE + 1;
        let strokes = vec![max_stroke.as_str(); chunks].join(",");
        let json =
            format!(r#"{{"version":1,"nodes":[],"edges":[],"images":[],"strokes":[{strokes}]}}"#);
        let err = Graph::from_json(&json).unwrap_err().to_string();
        assert!(err.contains("total point limit"), "{err}");

        // The stroke count budget is enforced without materializing extra
        // strokes beyond the limit.
        let one_stroke =
            r#"{"points":[{"x":0.0,"y":0.0,"pressure":1.0}],"color":16777215,"width":4.0}"#;
        let strokes = vec![one_stroke; ink::MAX_INK_STROKES + 1].join(",");
        let json =
            format!(r#"{{"version":1,"nodes":[],"edges":[],"images":[],"strokes":[{strokes}]}}"#);
        let err = Graph::from_json(&json).unwrap_err().to_string();
        assert!(err.contains("stroke limit"), "{err}");

        // Encoded image length is rejected before base64 decoding.
        let oversized_encoded = "A".repeat(super::base64_bytes::MAX_ENCODED_IMAGE_BYTES + 1);
        let err = super::base64_bytes::decode_encoded(&oversized_encoded).unwrap_err();
        assert!(err.contains("invalid base64 image data"), "{err}");
        assert!(err.contains("exceeding"), "{err}");

        // File input has a portable bounded read guard before JSON parsing.
        let temp = TempDir::new("graph-file-limit");
        let path = temp.path().join("huge.json");
        let file = File::create(&path).unwrap();
        file.set_len(MAX_GRAPH_FILE_BYTES as u64 + 1).unwrap();
        drop(file);
        let err = Graph::load_from_path(&path).unwrap_err().to_string();
        assert!(err.contains("huge.json"), "{err}");
        assert!(err.contains("exceeding"), "{err}");
        assert!(err.contains("limit"), "{err}");
    }

    #[test]
    fn graph_text_field_budgets_are_enforced_on_add_edit_set_and_load() {
        let max_title = "t".repeat(MAX_TITLE_BYTES);
        let max_body = "b".repeat(MAX_BODY_BYTES);
        let mut graph = Graph::new();
        let id = graph
            .add_node(
                NodeKind::Function,
                max_title.clone(),
                max_body.clone(),
                0.0,
                0.0,
            )
            .unwrap();
        assert_eq!(graph.node(id).unwrap().title.len(), MAX_TITLE_BYTES);
        assert_eq!(graph.node(id).unwrap().body.len(), MAX_BODY_BYTES);

        let before = graph.clone();
        let err = graph
            .add_node(
                NodeKind::Function,
                "t".repeat(MAX_TITLE_BYTES + 1),
                "body",
                0.0,
                0.0,
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("title") && err.contains("exceeding") && err.contains("limit"),
            "{err}"
        );
        assert_eq!(graph, before);
        let err = graph
            .add_node(
                NodeKind::Function,
                "title",
                "b".repeat(MAX_BODY_BYTES + 1),
                0.0,
                0.0,
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("body") && err.contains("exceeding") && err.contains("limit"),
            "{err}"
        );
        assert_eq!(graph, before);

        let err = graph
            .edit_node(
                id,
                NodeEdit {
                    title: Some("t".repeat(MAX_TITLE_BYTES + 1)),
                    body: Some("changed".to_string()),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("title") && err.contains("exceeding") && err.contains("limit"),
            "{err}"
        );
        assert_eq!(graph, before, "oversized title edit must be atomic");
        let err = graph
            .edit_node(
                id,
                NodeEdit {
                    body: Some("b".repeat(MAX_BODY_BYTES + 1)),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("body") && err.contains("exceeding") && err.contains("limit"),
            "{err}"
        );
        assert_eq!(graph, before, "oversized body edit must be atomic");

        graph
            .set_build_instruction(Some("i".repeat(MAX_BUILD_INSTRUCTION_BYTES)))
            .unwrap();
        assert_eq!(
            graph.build_instruction().unwrap().len(),
            MAX_BUILD_INSTRUCTION_BYTES
        );
        let before = graph.clone();
        let err = graph
            .set_build_instruction(Some("i".repeat(MAX_BUILD_INSTRUCTION_BYTES + 1)))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("build_instruction") && err.contains("exceeding") && err.contains("limit"),
            "{err}"
        );
        assert_eq!(
            graph, before,
            "oversized instruction must not replace the stored one"
        );

        // Exact-budget values roundtrip; over-budget JSON fields fail while
        // deserializing rather than materializing unbounded strings.
        let json_at = graph.to_json().unwrap();
        assert_eq!(Graph::from_json(&json_at).unwrap(), graph);

        let node_json = |title: &str, body: &str, instruction: Option<&str>| -> String {
            let mut json = format!(
                r#"{{"version":1,"nodes":[{{"id":"{}","kind":"function","title":{},"body":{},"x":0.0,"y":0.0,"image_ids":[]}}],"edges":[],"images":[]"#,
                budget_node_id(0),
                serde_json::to_string(title).unwrap(),
                serde_json::to_string(body).unwrap()
            );
            if let Some(instruction) = instruction {
                json.push_str(&format!(
                    r#","build_instruction":{}"#,
                    serde_json::to_string(instruction).unwrap()
                ));
            }
            json.push('}');
            json
        };
        let err = Graph::from_json(&node_json(&"t".repeat(MAX_TITLE_BYTES + 1), "body", None))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("title") && err.contains("exceeding") && err.contains("limit"),
            "{err}"
        );
        let err = Graph::from_json(&node_json("title", &"b".repeat(MAX_BODY_BYTES + 1), None))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("body") && err.contains("exceeding") && err.contains("limit"),
            "{err}"
        );
        let err = Graph::from_json(&node_json(
            "title",
            "body",
            Some(&"i".repeat(MAX_BUILD_INSTRUCTION_BYTES + 1)),
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("build_instruction") && err.contains("exceeding") && err.contains("limit"),
            "{err}"
        );
    }

    #[test]
    fn graph_count_budgets_are_enforced_just_at_and_over() {
        let nodes_json = |count: usize| -> String {
            let mut nodes = String::new();
            for index in 0..count {
                if index > 0 {
                    nodes.push(',');
                }
                nodes.push_str(&format!(
                    r#"{{"id":"{}","kind":"function","title":"T","body":"B","x":0.0,"y":0.0,"image_ids":[]}}"#,
                    budget_node_id(index)
                ));
            }
            nodes
        };

        let node_json_at = format!(
            r#"{{"version":1,"nodes":[{}],"edges":[],"images":[]}}"#,
            nodes_json(MAX_GRAPH_NODES)
        );
        let mut graph_at = Graph::from_json(&node_json_at).unwrap();
        assert_eq!(graph_at.node_count(), MAX_GRAPH_NODES);
        let err = graph_at
            .add_node(NodeKind::Function, "T", "B", 0.0, 0.0)
            .unwrap_err()
            .to_string();
        assert!(err.contains("maximum") && err.contains("nodes"), "{err}");
        assert_eq!(graph_at.node_count(), MAX_GRAPH_NODES);

        let node_json_over = format!(
            r#"{{"version":1,"nodes":[{}],"edges":[],"images":[]}}"#,
            nodes_json(MAX_GRAPH_NODES + 1)
        );
        let err = Graph::from_json(&node_json_over).unwrap_err().to_string();
        assert!(
            err.contains(&format!("more than {MAX_GRAPH_NODES} nodes"))
                && err.contains("node limit"),
            "{err}"
        );

        let node_count = 182usize;
        assert!(node_count * (node_count - 1) / 2 > MAX_GRAPH_EDGES);
        let nodes_for_edges = nodes_json(node_count);
        let edges_json = |count: usize| -> String {
            let mut edges = String::new();
            let mut made = 0usize;
            'outer: for from in 0..node_count {
                for to in (from + 1)..node_count {
                    if made >= count {
                        break 'outer;
                    }
                    if made > 0 {
                        edges.push(',');
                    }
                    edges.push_str(&format!(
                        r#"{{"id":"{}","from":"{}","to":"{}"}}"#,
                        budget_edge_id(made),
                        budget_node_id(from),
                        budget_node_id(to)
                    ));
                    made += 1;
                }
            }
            assert_eq!(made, count);
            edges
        };
        let edge_json_at = format!(
            r#"{{"version":1,"nodes":[{}],"edges":[{}],"images":[]}}"#,
            nodes_for_edges,
            edges_json(MAX_GRAPH_EDGES)
        );
        let mut graph_edges_at = Graph::from_json(&edge_json_at).unwrap();
        assert_eq!(graph_edges_at.edge_count(), MAX_GRAPH_EDGES);
        let err = graph_edges_at
            .connect(
                graph_edges_at.nodes()[180].id,
                graph_edges_at.nodes()[181].id,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("maximum") && err.contains("edges"), "{err}");
        assert_eq!(graph_edges_at.edge_count(), MAX_GRAPH_EDGES);

        let edge_json_over = format!(
            r#"{{"version":1,"nodes":[{}],"edges":[{}],"images":[]}}"#,
            nodes_for_edges,
            edges_json(MAX_GRAPH_EDGES + 1)
        );
        let err = Graph::from_json(&edge_json_over).unwrap_err().to_string();
        assert!(
            err.contains(&format!("more than {MAX_GRAPH_EDGES} edges"))
                && err.contains("edge limit"),
            "{err}"
        );

        let encoded = STANDARD.encode(png_bytes(1, 1, 3));
        let image_json = format!(
            r#"{{"id":"{}","file_name":null,"media_type":"png","width":1,"height":1,"data":"{encoded}"}}"#,
            budget_node_id(0)
        );
        let images_at = vec![image_json.as_str(); MAX_GRAPH_IMAGES].join(",");
        let image_json_at =
            format!(r#"{{"version":1,"nodes":[],"edges":[],"images":[{images_at}]}}"#);
        let err = Graph::from_json(&image_json_at).unwrap_err().to_string();
        assert!(
            !err.contains("image limit"),
            "at-limit images must pass the count visitor: {err}"
        );
        assert!(err.contains("duplicate stored image id"), "{err}");
        let images_over = vec![image_json.as_str(); MAX_GRAPH_IMAGES + 1].join(",");
        let image_json_over =
            format!(r#"{{"version":1,"nodes":[],"edges":[],"images":[{images_over}]}}"#);
        let err = Graph::from_json(&image_json_over).unwrap_err().to_string();
        assert!(
            err.contains(&format!("more than {MAX_GRAPH_IMAGES} images"))
                && err.contains("image limit"),
            "{err}"
        );

        // Image attachments share the image-count ceiling and leave the graph
        // unchanged when the store is full of distinct images.
        let mut image_full = Graph::new();
        let node_id = image_full
            .add_node(NodeKind::Function, "T", "B", 0.0, 0.0)
            .unwrap();
        image_full.images = (0..MAX_GRAPH_IMAGES)
            .map(|index| StoredImage {
                id: Uuid::from_u128(index as u128 + 1),
                file_name: None,
                media_type: ImageMediaType::Png,
                width: 1,
                height: 1,
                data: Arc::from(vec![index as u8]),
            })
            .collect();
        let bytes = png_bytes(1, 1, 9);
        let err = image_full
            .attach_image_bytes(node_id, None, &bytes)
            .unwrap_err()
            .to_string();
        assert!(err.contains("maximum") && err.contains("images"), "{err}");
        assert_eq!(image_full.image_count(), MAX_GRAPH_IMAGES);
        assert!(image_full.node(node_id).unwrap().image_ids.is_empty());
    }

    #[test]
    fn graph_budget_checks_cover_version_last_json_and_schema_version_stays_strict() {
        let node = format!(
            r#"{{"id":"{}","kind":"function","title":"T","body":"B","x":0.0,"y":0.0,"image_ids":[]}}"#,
            budget_node_id(0)
        );
        let valid = format!(r#"{{"nodes":[{node}],"edges":[],"images":[],"version":1}}"#);
        let parsed = Graph::from_json(&valid).unwrap();
        assert_eq!(parsed.node_count(), 1);

        let newer = format!(r#"{{"images":[],"edges":[],"nodes":[{node}],"version":2}}"#);
        let err = Graph::from_json(&newer).unwrap_err().to_string();
        assert!(err.contains("newer") && err.contains("version 2"), "{err}");

        let too_many = vec![node.as_str(); MAX_GRAPH_NODES + 1].join(",");
        let version_last_over =
            format!(r#"{{"nodes":[{too_many}],"edges":[],"images":[],"version":1}}"#);
        let err = Graph::from_json(&version_last_over)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("more than {MAX_GRAPH_NODES} nodes"))
                && err.contains("node limit"),
            "{err}"
        );
    }

    #[test]
    fn graph_json_size_helper_matches_file_limit_boundary() {
        assert!(check_graph_json_size("graph JSON input", MAX_GRAPH_FILE_BYTES).is_ok());
        let err = check_graph_json_size("graph JSON input", MAX_GRAPH_FILE_BYTES + 1)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("graph JSON input")
                && err.contains("exceeding")
                && err.contains("graph file limit"),
            "{err}"
        );
    }

    #[test]
    fn connect_cycle_error_reports_exact_shortest_edge_order_chain() {
        let mut graph = Graph::new();
        let a = graph
            .add_node(NodeKind::Function, "A", "Body A", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Function, "B", "Body B", 0.0, 100.0)
            .unwrap();
        let c = graph
            .add_node(NodeKind::Function, "C", "Body C", 0.0, 200.0)
            .unwrap();
        let d = graph
            .add_node(NodeKind::Function, "D", "Body D", 0.0, 300.0)
            .unwrap();
        let e = graph
            .add_node(NodeKind::Function, "E", "Body E", 0.0, 400.0)
            .unwrap();
        let f = graph
            .add_node(NodeKind::Function, "F", "Body F", 0.0, 500.0)
            .unwrap();

        // Longer branch is created first; equal-length branches prefer the
        // earliest edge creation order (B before C).
        graph.connect(a, e).unwrap();
        graph.connect(e, f).unwrap();
        graph.connect(f, d).unwrap();
        graph.connect(a, b).unwrap();
        graph.connect(b, d).unwrap();
        graph.connect(a, c).unwrap();
        graph.connect(c, d).unwrap();

        let err = graph.connect(d, a).unwrap_err().to_string();
        let expected = format!(
            "cannot connect {} → {}: that dependency would create a cycle ({} → {} → {} → {})",
            graph.node_handle(d),
            graph.node_handle(a),
            graph.node_handle(d),
            graph.node_handle(a),
            graph.node_handle(b),
            graph.node_handle(d)
        );
        assert_eq!(err, expected);
        assert_eq!(graph.edge_count(), 7);
    }

    #[test]
    fn drawing_png_has_real_antialiased_pixels_petrol_background_and_padding() {
        let mut graph = Graph::new();
        assert!(
            graph
                .drawing_png()
                .unwrap_err()
                .to_string()
                .contains("empty"),
            "empty drawings must error, not emit a blank image"
        );

        // Diagonal stroke with pressure variation.
        let color = 0xF0A030;
        graph
            .add_stroke(ink_stroke(
                vec![
                    ink_point(0.0, 0.0, 1.0),
                    ink_point(100.0, 50.0, 0.5),
                    ink_point(200.0, 20.0, 1.0),
                ],
                color,
                4.0,
            ))
            .unwrap();
        let png = graph.drawing_png().unwrap();
        assert!(png.len() < MAX_IMAGE_BYTES);
        let image = decode_drawing(&png);
        let (width, height) = image.dimensions();
        assert!(width > 64 && height > 64, "{width}x{height}");
        assert!(width <= ink::MAX_DRAWING_DIMENSION);
        assert!(height <= ink::MAX_DRAWING_DIMENSION);
        assert!(u64::from(width) * u64::from(height) <= ink::MAX_DRAWING_PIXELS);

        // Every pixel is opaque; corners and padding are deep petrol #0c1f28.
        let background = image::Rgba([0x0c, 0x1f, 0x28, 255]);
        for pixel in image.pixels() {
            assert_eq!(pixel.0[3], 255, "background and ink are opaque");
        }
        for (x, y) in [
            (0, 0),
            (width - 1, 0),
            (0, height - 1),
            (width - 1, height - 1),
        ] {
            assert_eq!(image.get_pixel(x, y), &background);
        }

        // The ink is actually drawn in its distinct RGB color with full
        // opacity somewhere, and antialiased partial blends exist on the edge.
        let mut exact_color_pixels = 0usize;
        let mut anti_aliased_pixels = 0usize;
        let mut ink_min_x = width;
        let mut ink_max_x = 0;
        let mut ink_min_y = height;
        let mut ink_max_y = 0;
        for (x, y, pixel) in image.enumerate_pixels() {
            if pixel.0[..3] == [0xf0, 0xa0, 0x30] {
                exact_color_pixels += 1;
            } else if pixel.0[..3] != graph_background_rgb() {
                anti_aliased_pixels += 1;
            }
            if pixel.0[..3] != graph_background_rgb() {
                ink_min_x = ink_min_x.min(x);
                ink_max_x = ink_max_x.max(x);
                ink_min_y = ink_min_y.min(y);
                ink_max_y = ink_max_y.max(y);
            }
        }
        assert!(exact_color_pixels > 100, "{exact_color_pixels}");
        assert!(anti_aliased_pixels > 100, "{anti_aliased_pixels}");

        // Auto-fit with 24px padding: imprecise ink stays away from the border
        // and the aspect ratio follows the ink rather than the canvas.
        assert!(
            ink_min_x >= 22 && ink_min_y >= 22,
            "{ink_min_x},{ink_min_y}"
        );
        assert!(
            ink_max_x <= width.saturating_sub(25),
            "{ink_max_x} vs {width}"
        );
        assert!(
            ink_max_y <= height.saturating_sub(25),
            "{ink_max_y} vs {height}"
        );
        assert!(width > height, "wide ink should fit wide: {width}x{height}");

        // A deterministic render (needed for deterministic compiled briefs).
        assert_eq!(graph.drawing_png().unwrap(), png);

        // Lone dot: centered, round, visible, and never clipped.
        let mut dot = Graph::new();
        dot.add_stroke(ink_stroke(vec![ink_point(42.0, -17.0, 0.5)], 0xFFFFFF, 8.0))
            .unwrap();
        let dot_image = decode_drawing(&dot.drawing_png().unwrap());
        let (dw, dh) = dot_image.dimensions();
        assert!(dw >= 48 && dh >= 48, "{dw}x{dh}");
        assert_eq!(dot_image.get_pixel(0, 0), &background);
        let center = dot_image.get_pixel(dw / 2, dh / 2);
        assert_eq!(center.0, [255, 255, 255, 255], "dot center is opaque ink");
        let dot_pixels = count_non_background(&dot_image);
        assert!(dot_pixels > 4, "lone dot must be drawn");
        // Dots have equal width/height for a round cap.
        assert!(
            dw.abs_diff(dh) <= 1,
            "dot canvas should be square: {dw}x{dh}"
        );

        // Pressure controls width with width * (0.25 + 0.75 * pressure):
        // a zero-pressure horizontal stroke is visibly thinner than full pressure.
        let mut thin = Graph::new();
        thin.add_stroke(ink_stroke(
            vec![ink_point(-100.0, 0.0, 0.0), ink_point(100.0, 0.0, 0.0)],
            0xFFFFFF,
            16.0,
        ))
        .unwrap();
        let mut full = Graph::new();
        full.add_stroke(ink_stroke(
            vec![ink_point(-100.0, 0.0, 1.0), ink_point(100.0, 0.0, 1.0)],
            0xFFFFFF,
            16.0,
        ))
        .unwrap();
        let thin_pixels = count_non_background(&decode_drawing(&thin.drawing_png().unwrap()));
        let full_pixels = count_non_background(&decode_drawing(&full.drawing_png().unwrap()));
        assert!(
            thin_pixels > 0 && full_pixels > thin_pixels * 3,
            "pressure must scale width: thin={thin_pixels}, full={full_pixels}"
        );

        // Sparse strokes and erasures are reflected immediately (no stale cache).
        let mut sparse = Graph::new();
        sparse
            .add_stroke(ink_stroke(
                vec![
                    ink_point(0.0, 0.0, 1.0),
                    ink_point(10.0, 0.0, 1.0),
                    ink_point(1000.0, 0.0, 1.0),
                ],
                0x00FFFF,
                2.0,
            ))
            .unwrap();
        let sparse_png = sparse.drawing_png().unwrap();
        let sparse_image = decode_drawing(&sparse_png);
        assert!(sparse_image.width() <= ink::MAX_DRAWING_DIMENSION);
        assert!(count_non_background(&sparse_image) > 0);
        sparse
            .replace_strokes(vec![ink_stroke(
                vec![ink_point(0.0, 0.0, 1.0)],
                0xFF0000,
                4.0,
            )])
            .unwrap();
        assert_ne!(sparse.drawing_png().unwrap(), sparse_png);
        sparse.clear_strokes();
        assert!(sparse.drawing_png().is_err());

        // Large finite world bounds still render safely into bounded memory.
        let mut huge = Graph::new();
        huge.add_stroke(ink_stroke(
            vec![ink_point(-5.0e8, -5.0e8, 1.0), ink_point(5.0e8, 5.0e8, 1.0)],
            0xFFFFFF,
            4.0,
        ))
        .unwrap();
        let huge_image = decode_drawing(&huge.drawing_png().unwrap());
        assert!(huge_image.width() <= ink::MAX_DRAWING_DIMENSION);
        assert!(huge_image.height() <= ink::MAX_DRAWING_DIMENSION);
        assert!(count_non_background(&huge_image) > 0);
    }

    #[test]
    fn compile_includes_sketch_last_with_ordered_images_mapping_and_node_refs() {
        let mut graph = Graph::new();
        let system = graph
            .add_node(
                NodeKind::System,
                "Guardrails",
                "Stay inside the workspace.",
                -40.0,
                -30.0,
            )
            .unwrap();
        let function = graph
            .add_node(
                NodeKind::Function,
                "Render flow",
                "Implement the flow shown in the sketch.",
                200.0,
                100.0,
            )
            .unwrap();
        let note = graph
            .add_node(
                NodeKind::Note,
                "Distant note",
                "This node sits outside the sketched area.",
                5000.0,
                5000.0,
            )
            .unwrap();
        graph.connect(system, function).unwrap();
        graph.connect(function, note).unwrap();

        let attachment_png = png_bytes(8, 6, 77);
        let attached = graph
            .attach_image_bytes(function, Some("diagram.png".into()), &attachment_png)
            .unwrap();

        graph
            .add_stroke(ink_stroke(
                vec![
                    ink_point(-50.0, -40.0, 0.8),
                    ink_point(0.0, 0.0, 1.0),
                    ink_point(230.0, 120.0, 0.7),
                ],
                0xEAF4F4,
                5.0,
            ))
            .unwrap();
        graph
            .add_stroke(ink_stroke(
                vec![ink_point(200.0, 100.0, 1.0)],
                0xFFB000,
                10.0,
            ))
            .unwrap();

        let compiled = graph.compile().expect("graph with sketch must compile");
        let drawing_png = graph.drawing_png().unwrap();

        // Existing node attachment stays first with its exact bytes and node refs.
        assert_eq!(compiled.images.len(), 2, "attachment + appended drawing");
        let attachment = &compiled.images[0];
        assert!(!attachment.is_drawing());
        assert_eq!(attachment.index, 1);
        assert_eq!(attachment.reference, "{{image:1}}");
        assert_eq!(attachment.node_id, function);
        assert_eq!(attachment.node_index, 2);
        assert_eq!(attachment.node_title, "Render flow");
        assert_eq!(attachment.node_kind, NodeKind::Function);
        assert_eq!(attachment.image_id, attached.image_id);
        assert_eq!(attachment.file_name.as_deref(), Some("diagram.png"));
        assert_eq!(attachment.media_type, ImageMediaType::Png);
        assert_eq!((attachment.width, attachment.height), (8, 6));
        assert_eq!(attachment.bytes(), attachment_png.as_slice());

        // The sketch is appended last, distinct, and is not a fake node.
        let drawing = &compiled.images[1];
        assert!(drawing.is_drawing());
        assert_eq!(drawing.index, 2);
        assert_eq!(drawing.reference, "{{image:2}}");
        assert_eq!(drawing.node_id, NodeId::nil());
        assert_eq!(drawing.image_id, ImageId::nil());
        assert_eq!(drawing.node_index, 0);
        assert_eq!(drawing.media_type, ImageMediaType::Png);
        assert_eq!(drawing.file_name.as_deref(), Some("drawing.png"));
        assert_eq!(drawing.bytes(), drawing_png.as_slice());
        assert_eq!(drawing.bytes(), drawing_png.as_slice());

        // Independent surgical render for the transform used by the brief.
        let rendered = ink::render_sketch(graph.strokes()).unwrap();
        assert_eq!(drawing.width, rendered.transform.width);
        assert_eq!(drawing.height, rendered.transform.height);

        let md = &compiled.markdown;
        assert!(md.contains("- Attached images: 1"), "{md}");
        assert!(md.contains("- Freehand drawing: {{image:2}}"), "{md}");
        assert!(md.contains("## Freehand drawing"), "{md}");
        assert!(md.contains("{{image:2}}"), "{md}");
        assert!(
            md.contains("Freehand sketch") || md.contains("freehand sketch"),
            "{md}"
        );
        assert!(md.contains("not a node"), "{md}");
        assert!(md.contains("Coordinate mapping"), "{md}");
        // Existing node images keep their old reference numbering.
        assert!(md.contains("{{image:1}}"));
        assert!(md.contains("diagram.png"));

        // Spatial mapping lines map each node center into sketch pixel space.
        for node in [&system, &function, &note] {
            let node = graph.node(*node).unwrap();
            let (px, py) = rendered.transform.world_to_pixel(node.x, node.y);
            let expected = format!("pixel ({px:.1}, {py:.1})");
            assert!(
                md.contains(&expected),
                "missing mapped center {expected} for node at ({}, {})\n{md}",
                node.x,
                node.y
            );
            assert!(md.contains(&node.id.to_string()));
        }
        assert!(md.contains("outside the sketch frame"), "{md}");
        let function_node = graph.node(function).unwrap();
        let (fx, fy) = rendered
            .transform
            .world_to_pixel(function_node.x, function_node.y);
        assert!(
            rendered.transform.contains_pixel(fx, fy),
            "near node center should be inside sketch frame"
        );

        // Deterministic and persistent: compile twice and after JSON roundtrip.
        assert_eq!(graph.compile().unwrap(), compiled);
        let json = graph.to_json().unwrap();
        let loaded = Graph::from_json(&json).unwrap();
        assert_eq!(loaded.strokes(), graph.strokes());
        assert_eq!(loaded.compile().unwrap(), compiled);

        // Erasing/clearing removes the sketch image and marker entirely while
        // preserving the ordinary attachment and its node reference.
        let mut erased = graph.clone();
        erased.clear_strokes();
        let cleared = erased.compile().unwrap();
        assert_eq!(cleared.images.len(), 1);
        assert_eq!(cleared.images[0].bytes(), attachment_png.as_slice());
        assert_eq!(cleared.images[0].reference, "{{image:1}}");
        assert!(!cleared.markdown.contains("## Freehand drawing"));
        assert!(!erased.is_empty(), "graph still has nodes");

        // Ink-only draft: content is not "empty" and round-trips, but build
        // validation still requires real nodes/Function description.
        let mut ink_only = Graph::new();
        ink_only
            .add_stroke(ink_stroke(vec![ink_point(5.0, 5.0, 1.0)], 0xFFFFFF, 3.0))
            .unwrap();
        assert!(!ink_only.is_empty(), "ink-only draft must not look empty");
        assert!(ink_only.validate().is_ok());
        assert!(!ink_only.drawing_png().unwrap().is_empty());
        let ink_only_loaded = Graph::from_json(&ink_only.to_json().unwrap()).unwrap();
        assert_eq!(ink_only_loaded, ink_only);
        let err = ink_only.compile().unwrap_err().to_string();
        assert!(err.contains("empty graph"), "{err}");
        assert!(
            err.contains("Function"),
            "compile still requires a Function description: {err}"
        );
    }

    #[test]
    fn sketch_coordinate_mapping_formats_tiny_scale_and_large_world_accurately() {
        let mut graph = Graph::new();
        graph
            .add_node(
                NodeKind::Function,
                "Huge sketch",
                "Implement it.",
                1_000_000.0,
                2_000_000.0,
            )
            .unwrap();
        graph
            .add_stroke(ink_stroke(
                vec![ink_point(-5.0e8, -5.0e8, 1.0), ink_point(5.0e8, 5.0e8, 1.0)],
                0xFFFFFF,
                4.0,
            ))
            .unwrap();
        let rendered = ink::render_sketch(graph.strokes()).unwrap();
        let transform = rendered.transform;
        assert!(transform.scale > 0.0 && transform.scale < 1.0e-4);
        let compiled = graph.compile().unwrap();
        let line = compiled
            .markdown
            .lines()
            .find(|line| line.contains("Coordinate mapping"))
            .expect("mapping line");
        assert!(!line.contains("0.0000"), "{line}");
        let scale_text = format_transform_number(transform.scale);
        assert!(
            line.contains(&scale_text),
            "missing accurate scale in: {line}"
        );
        assert!(
            scale_text.contains('e'),
            "tiny scale uses scientific notation: {scale_text}"
        );
        let parsed_scale: f64 = scale_text.parse().unwrap();
        assert!((parsed_scale - transform.scale).abs() / transform.scale < 1.0e-9);
        assert!(
            line.contains(&format_transform_number(transform.left_world)),
            "{line}"
        );
        assert!(
            line.contains(&format_transform_number(transform.top_world)),
            "{line}"
        );
        // The rendered PNG still maps the in-bounds node to visible pixels.
        let (px, py) = transform.world_to_pixel(1_000_000.0, 2_000_000.0);
        assert!(transform.contains_pixel(px, py));
    }

    #[test]
    fn image_file_names_are_bounded_safe_and_consistent_across_attach_load_validate_compile() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "Images", "Inspect them.", 0.0, 0.0)
            .unwrap();
        let max_name = format!("{}.png", "a".repeat(MAX_IMAGE_FILE_NAME_BYTES - 4));
        assert_eq!(max_name.len(), MAX_IMAGE_FILE_NAME_BYTES);
        let max_attached = graph
            .attach_image_bytes(node, Some(max_name.clone()), &png_bytes(2, 2, 1))
            .unwrap();
        assert_eq!(
            graph
                .image(max_attached.image_id)
                .unwrap()
                .file_name
                .as_deref(),
            Some(max_name.as_str())
        );
        // The boundary-safe name also survives JSON load and compilation.
        let json = graph.to_json().unwrap();
        let loaded = Graph::from_json(&json).unwrap();
        assert_eq!(
            loaded
                .image(max_attached.image_id)
                .unwrap()
                .file_name
                .as_deref(),
            Some(max_name.as_str())
        );
        assert!(loaded.compile().is_ok());

        let too_long = "a".repeat(MAX_IMAGE_FILE_NAME_BYTES + 1);
        let err = graph
            .attach_image_bytes(node, Some(too_long), &png_bytes(2, 2, 2))
            .unwrap_err()
            .to_string();
        assert!(err.contains("image file name limit"), "{err}");

        // The hostile 8 MiB name with an injected line is rejected without
        // being formatted into Markdown or stored in the graph.
        let huge = format!("{}\nINJECTED", "n".repeat(8 * 1024 * 1024));
        let err = graph
            .attach_image_bytes(node, Some(huge), &png_bytes(2, 2, 3))
            .unwrap_err()
            .to_string();
        assert!(err.contains("image file name limit"), "{err}");
        assert_eq!(graph.image_count(), 1);

        let mut corrupt = graph.clone();
        corrupt.images[0].file_name = Some("bad\nname.png".into());
        let err = corrupt.validate().unwrap_err().to_string();
        assert!(err.contains("control characters or line breaks"), "{err}");
        let err = corrupt.compile().unwrap_err().to_string();
        assert!(err.contains("control characters or line breaks"), "{err}");

        // JSON load rejects every unsafe name with a bounded error, including
        // the same 255-byte cap.
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        for invalid in [
            "a".repeat(MAX_IMAGE_FILE_NAME_BYTES + 1),
            "line\nbreak.png".into(),
            "bad\u{7}name.png".into(),
            "path/slash.png".into(),
            "path\\backslash.png".into(),
            ".".into(),
            "..".into(),
            "   ".into(),
            " leading.png".into(),
        ] {
            let mut mutated = value.clone();
            mutated["images"][0]["file_name"] = serde_json::json!(invalid);
            let err = Graph::from_json(&mutated.to_string())
                .unwrap_err()
                .to_string();
            assert!(!err.contains("INJECTED"), "{err}");
            assert!(
                err.contains("file_name") || err.contains("image file name"),
                "{invalid:?}: {err}"
            );
        }
    }

    #[test]
    fn compile_enforces_exact_eight_mib_markdown_budget_and_rejects_hostile_sizes() {
        let mut graph = Graph::new();
        let node_count = 9usize;
        let ids: Vec<_> = (0..node_count)
            .map(|index| {
                graph
                    .add_node(
                        NodeKind::Function,
                        format!("N{index}"),
                        "x",
                        0.0,
                        index as f32,
                    )
                    .unwrap()
            })
            .collect();
        let baseline = graph.compile().unwrap().markdown.len();
        let extra = MAX_COMPILED_BRIEF_BYTES - baseline;
        let mut remaining = extra;
        for &id in &ids {
            let add = remaining.min(MAX_BODY_BYTES - 1);
            let body = "x".repeat(1 + add);
            graph
                .edit_node(
                    id,
                    NodeEdit {
                        body: Some(body),
                        ..Default::default()
                    },
                )
                .unwrap();
            remaining -= add;
        }
        assert_eq!(remaining, 0);
        let exact = graph.compile().unwrap();
        assert_eq!(exact.markdown.len(), MAX_COMPILED_BRIEF_BYTES);

        let grow = ids
            .iter()
            .copied()
            .find(|id| graph.node(*id).unwrap().body.len() < MAX_BODY_BYTES)
            .expect("some body has room to grow");
        let body = format!("{}x", graph.node(grow).unwrap().body);
        graph
            .edit_node(
                grow,
                NodeEdit {
                    body: Some(body),
                    ..Default::default()
                },
            )
            .unwrap();
        let err = graph.compile().unwrap_err().to_string();
        assert!(err.contains("brief limit"), "{err}");
        assert!(err.contains("8 MiB"), "{err}");
        assert!(err.contains("8388608"), "{err}");

        // Many maximum-size bodies fail during measurement without building a
        // huge Markdown string.
        let mut many_bodies = Graph::new();
        for index in 0..12 {
            many_bodies
                .add_node(
                    NodeKind::Function,
                    format!("B{index}"),
                    "b".repeat(MAX_BODY_BYTES),
                    0.0,
                    0.0,
                )
                .unwrap();
        }
        let err = many_bodies.compile().unwrap_err().to_string();
        assert!(err.contains("brief limit"), "{err}");

        // Repeated prerequisite titles count toward the same budget and are
        // rejected before allocating the repeated Markdown rows.
        let mut wide = Graph::new();
        let hub = wide
            .add_node(
                NodeKind::System,
                "h".repeat(MAX_TITLE_BYTES),
                "Rules.",
                0.0,
                0.0,
            )
            .unwrap();
        for index in 0..1_100 {
            let dependent = wide
                .add_node(NodeKind::Function, format!("D{index}"), "Work.", 0.0, 0.0)
                .unwrap();
            wide.connect(hub, dependent).unwrap();
        }
        let err = wide.compile().unwrap_err().to_string();
        assert!(err.contains("brief limit"), "{err}");
    }

    #[test]
    fn compile_measures_sketch_markdown_before_rendering_drawing() {
        let mut graph = Graph::new();
        for index in 0..12 {
            graph
                .add_node(
                    NodeKind::Function,
                    format!("S{index}"),
                    "b".repeat(MAX_BODY_BYTES),
                    0.0,
                    0.0,
                )
                .unwrap();
        }
        graph
            .add_stroke(ink_stroke(
                vec![ink_point(0.0, 0.0, 1.0), ink_point(20.0, 20.0, 1.0)],
                0xFFFFFF,
                3.0,
            ))
            .unwrap();
        let err = graph.compile().unwrap_err().to_string();
        assert!(err.contains("brief limit"), "{err}");
    }

    #[test]
    fn long_cycle_diagnostics_are_bounded_for_connect_validate_and_order() {
        let mut graph = Graph::new();
        let title = "A".repeat(MAX_TITLE_BYTES);
        let count = 512usize;
        let ids: Vec<_> = (0..count)
            .map(|_| {
                graph
                    .add_node(NodeKind::Function, title.clone(), "b", 0.0, 0.0)
                    .unwrap()
            })
            .collect();
        for index in 0..count - 1 {
            graph.connect(ids[index], ids[index + 1]).unwrap();
        }
        let err = graph
            .connect(ids[count - 1], ids[0])
            .unwrap_err()
            .to_string();
        assert!(err.contains("cycle"), "{}", &err[..err.len().min(200)]);
        assert!(
            err.contains("more nodes)"),
            "{}",
            &err[err.len().saturating_sub(80)..]
        );
        assert!(err.len() < MAX_CYCLE_CHAIN_BYTES + 1_024, "{}", err.len());

        graph.edges.push(Edge {
            id: Uuid::new_v4(),
            from: ids[count - 1],
            to: ids[0],
        });
        let err = graph.validate().unwrap_err().to_string();
        assert!(err.contains("cycle"), "{err}");
        assert!(err.len() < MAX_CYCLE_CHAIN_BYTES + 1_024, "{}", err.len());
        let err = graph.dependency_order().unwrap_err().to_string();
        assert!(err.contains("cycle"), "{err}");
        assert!(err.len() < MAX_CYCLE_CHAIN_BYTES + 1_024, "{}", err.len());
    }
}
