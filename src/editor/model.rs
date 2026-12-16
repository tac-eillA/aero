//! Adapter between the persistent [`crate::graph`] model and the editor's
//! visual layer.
//!
//! Keeping every graph-model touch point here makes the UI code independent
//! from storage details and gives thumbnail decoding a single home.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::RenderImage;

use crate::editor::geometry::{VisualKind, WorldBounds, WorldRect};
use crate::graph::{
    Edge, Graph, ImageId, MAX_IMAGE_BYTES, Node, NodeId, NodeKind, StoredImage, ValidatedImage,
};
use crate::skin;

/// Maximum edge (in pixels) of decoded inspector/card thumbnails.
const THUMBNAIL_MAX_EDGE: u32 = 256;

/// Maximum total encoded image bytes retained for one picker selection.
///
/// Prepared images keep their validated payloads until the batch is applied,
/// so files are processed in selection order until this budget is exhausted;
/// later files get a per-file error without discarding earlier valid ones.
const MAX_BATCH_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of files processed in one picker selection. Bounds retained
/// per-image overhead (including preview handles) independently of encoded
/// byte size, which can be tiny for highly compressible images.
const MAX_BATCH_IMAGES: usize = 64;

pub fn visual_kind(kind: NodeKind) -> VisualKind {
    match kind {
        NodeKind::Function => VisualKind::Function,
        NodeKind::System => VisualKind::System,
        NodeKind::Note => VisualKind::Note,
    }
}

pub fn node_rect(node: &Node) -> WorldRect {
    WorldRect::new(node.x, node.y, visual_kind(node.kind))
}

/// World-space bounds of everything the canvas draws: node cards plus the
/// pressure-scaled ink strokes. Used by Fit so the whole sketch stays in view.
pub fn graph_bounds(graph: &Graph) -> WorldBounds {
    let mut bounds = WorldBounds::default();
    for node in graph.nodes() {
        bounds.include(&node_rect(node));
    }
    for stroke in graph.strokes() {
        let half = if stroke.width.is_finite() {
            (stroke.width * 0.5).max(0.0)
        } else {
            0.0
        };
        for point in &stroke.points {
            // The widest possible rendered radius is width / 2 (pressure = 1),
            // so padding by that keeps every pressure-scaled edge inside.
            bounds.include_spot(point.x, point.y, half);
        }
    }
    bounds
}

/// Trimmed title, or a friendly placeholder while the title is still empty.
pub fn display_title(node: &Node) -> String {
    let title = node.title.trim();
    if title.is_empty() {
        format!("Untitled {}", node.kind.label())
    } else {
        title.to_string()
    }
}

/// Compact quoted name for status messages.
pub fn quoted_name(graph: &Graph, id: crate::graph::NodeId) -> String {
    match graph.node(id) {
        Some(node) => format!("“{}”", display_title(node)),
        None => "a removed node".to_string(),
    }
}

/// Title used in edge summaries, unquoted.
pub fn node_name(graph: &Graph, id: crate::graph::NodeId) -> String {
    match graph.node(id) {
        Some(node) => display_title(node),
        None => "Removed node".to_string(),
    }
}

/// Collapse a multi-line body into a single breathable preview line. Markdown
/// list markers are stripped so cards read like short captions rather than raw
/// source.
pub fn preview_text(body: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for raw in body.lines() {
        let mut line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // Strip leading bullet markers ("- ", "* ", "• ").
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

/// Card text and body metrics for one node, derived only from the node's
/// kind, title, and body. Reused across renders while those fields are
/// unchanged so pointer-only redraws do not re-split/count every visible body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeDisplay {
    /// Trimmed title (or the empty-title placeholder).
    pub title: String,
    pub title_empty: bool,
    /// Collapsed one-line preview of the body.
    pub preview: String,
    pub body_lines: usize,
    pub body_chars: usize,
}

impl NodeDisplay {
    fn compute(node: &Node) -> Self {
        Self {
            title: display_title(node),
            title_empty: node.title.trim().is_empty(),
            preview: preview_text(&node.body),
            body_lines: node
                .body
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count(),
            body_chars: node.body.chars().count(),
        }
    }
}

/// Per-node cache of [`NodeDisplay`] values. Entries are validated against the
/// node's actual kind/title/body, so coordinate edits, selection, hover and
/// drawing leave them intact while any text/kind change rebuilds only that
/// node.
#[derive(Default)]
pub struct NodeDisplayCache {
    entries: HashMap<NodeId, CachedNodeDisplay>,
    #[cfg(test)]
    rebuilds: usize,
}

struct CachedNodeDisplay {
    kind: NodeKind,
    title: String,
    body: String,
    display: NodeDisplay,
}

impl NodeDisplayCache {
    /// Return the cached display metrics for `node`, rebuilding only when the
    /// node's kind, title, or body differs from the cached snapshot.
    pub fn get_or_update(&mut self, node: &Node) -> &NodeDisplay {
        let unchanged = self.entries.get(&node.id).is_some_and(|cached| {
            cached.kind == node.kind && cached.title == node.title && cached.body == node.body
        });
        if !unchanged {
            let display = NodeDisplay::compute(node);
            self.entries.insert(
                node.id,
                CachedNodeDisplay {
                    kind: node.kind,
                    title: node.title.clone(),
                    body: node.body.clone(),
                    display,
                },
            );
            #[cfg(test)]
            {
                self.rebuilds += 1;
            }
        }
        &self
            .entries
            .get(&node.id)
            .expect("entry inserted above")
            .display
    }

    /// Forget one removed node so its cached text is released.
    pub fn remove(&mut self, node_id: NodeId) {
        self.entries.remove(&node_id);
    }

    /// Retain only entries for nodes still present in `nodes`.
    pub fn retain_nodes(&mut self, nodes: &[Node]) {
        let keep: HashSet<NodeId> = nodes.iter().map(|node| node.id).collect();
        self.entries.retain(|id, _| keep.contains(id));
    }

    #[cfg(test)]
    fn rebuild_count(&self) -> usize {
        self.rebuilds
    }
}

/// "1 image" / "3 images" / "".
pub fn plural_images(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => "1 image".to_string(),
        n => format!("{n} images"),
    }
}

/// Truncate `text` to at most `max_chars` characters (Unicode scalar values),
/// appending an ellipsis when something was removed. Character-budget based
/// truncation is used instead of GPUI's soft-wrap/ellipsis support, which
/// mis-measures wrapped text in some nested flex layouts.
pub fn ellipsize(text: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(2);
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn push_word(
    lines: &mut Vec<String>,
    current: &mut String,
    word: &str,
    budget: usize,
    line_budget: usize,
) -> bool {
    let cur_len = current.chars().count();
    let word_len = word.chars().count();
    if cur_len == 0 {
        current.push_str(word);
        true
    } else if cur_len + 1 + word_len <= budget {
        current.push(' ');
        current.push_str(word);
        true
    } else if lines.len() + 1 >= line_budget {
        // `current` would become the final allowed line and there is still
        // text left over.
        false
    } else {
        lines.push(std::mem::take(current));
        current.push_str(word);
        true
    }
}

/// Greedy word-wrap `text` into at most `max_lines` lines of `max_chars`
/// characters each. Words longer than the budget are split across lines and
/// truncation is marked with a trailing ellipsis on the final line.
pub fn wrap_chars(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    let budget = max_chars.max(4);
    let line_budget = max_lines.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut truncated = false;

    'outer: for word in text.split_whitespace() {
        let mut chunk = String::new();
        for ch in word.chars() {
            if chunk.chars().count() == budget {
                if !push_word(&mut lines, &mut current, &chunk, budget, line_budget) {
                    truncated = true;
                    break 'outer;
                }
                chunk.clear();
            }
            chunk.push(ch);
        }
        if !chunk.is_empty() && !push_word(&mut lines, &mut current, &chunk, budget, line_budget) {
            truncated = true;
            break;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines.truncate(line_budget);

    if truncated || lines.is_empty() {
        match lines.last_mut() {
            Some(last) => {
                let mut shortened: String = last.chars().take(budget.saturating_sub(1)).collect();
                shortened.push('…');
                *last = shortened;
            }
            None => lines.push("…".to_string()),
        }
    }
    lines
}

/// Accent colour used for wires leaving `from`.
pub fn wire_accent(graph: &Graph, from: crate::graph::NodeId) -> u32 {
    match graph.node(from).map(|n| n.kind) {
        Some(NodeKind::Function) => skin::AQUA,
        Some(NodeKind::System) => skin::LIME,
        Some(NodeKind::Note) => skin::VIOLET,
        None => skin::STEEL,
    }
}

/// Accent colour for an edge (derived from its prerequisite node).
pub fn edge_accent(graph: &Graph, edge: &Edge) -> u32 {
    wire_accent(graph, edge.from)
}

/// Reject connections that must never be offered, with a short reason. Full
/// validation (including the exact cycle path) still happens in
/// [`Graph::connect`]; this helper only powers hover feedback while wiring.
pub fn connection_precheck(
    graph: &Graph,
    from: crate::graph::NodeId,
    to: crate::graph::NodeId,
) -> Result<(), String> {
    let Some(source) = graph.node(from) else {
        return Err("the source node no longer exists".to_string());
    };
    let Some(target) = graph.node(to) else {
        return Err("the target node no longer exists".to_string());
    };
    if !visual_kind(source.kind).has_ports() || !visual_kind(target.kind).has_ports() {
        return Err("that node kind cannot carry wires".to_string());
    }
    if from == to {
        return Err(format!(
            "{} cannot depend on its own output",
            display_title(source)
        ));
    }
    if graph.edges().iter().any(|e| e.from == from && e.to == to) {
        return Err(format!(
            "{} already depends on {}",
            display_title(target),
            display_title(source)
        ));
    }
    // Adding from -> to closes a loop exactly when `to` can already reach
    // `from` by following dependency edges.
    if reaches(graph, to, from) {
        return Err(format!(
            "that wire would create a cycle: {} already feeds {}",
            display_title(target),
            display_title(source)
        ));
    }
    Ok(())
}

fn reaches(graph: &Graph, start: crate::graph::NodeId, goal: crate::graph::NodeId) -> bool {
    let mut stack = vec![start];
    let mut seen = Vec::new();
    while let Some(current) = stack.pop() {
        if current == goal {
            return true;
        }
        if seen.contains(&current) {
            continue;
        }
        seen.push(current);
        for edge in graph.edges() {
            if edge.from == current {
                stack.push(edge.to);
            }
        }
    }
    false
}

/// File name for a stored image, falling back to a generated label.
pub fn image_name(image: &StoredImage) -> String {
    image
        .file_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| format!("image.{}", image.media_type.extension()))
}

/// "1280 × 720 · PNG · 84 KB"
pub fn image_meta(image: &StoredImage) -> String {
    let bytes = image.byte_len();
    let size = if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", (bytes as f64 / 1024.0).round() as u64)
    } else {
        format!("{bytes} B")
    };
    format!(
        "{} × {} · {} · {}",
        image.width,
        image.height,
        image.media_type.label(),
        size
    )
}

/// Result of applying a batch of prepared images to a node.
#[derive(Default)]
pub struct AttachOutcome {
    /// Image entries newly attached to the node.
    pub attached: usize,
    /// Files whose bytes were already attached to this node.
    pub already_attached: usize,
    /// Preview handles for every accepted file, keyed by image id, so the
    /// editor can seed its thumbnail cache without decoding again.
    pub previews: Vec<(ImageId, Option<Arc<RenderImage>>)>,
    /// Per-file rejection messages (read, format, size, decode errors).
    pub errors: Vec<String>,
}

/// Apply images that were already read, deeply validated, and previewed on a
/// background thread to `node_id`. Individual failures never discard the valid
/// files in the same selection. Attaching uses the prevalidated payloads, so no
/// full image decoding or payload copying happens here on the UI thread.
pub fn attach_prepared(
    graph: &mut Graph,
    node_id: crate::graph::NodeId,
    prepared: Vec<PreparedImage>,
) -> AttachOutcome {
    let mut outcome = AttachOutcome::default();
    if graph.node(node_id).is_none() {
        outcome
            .errors
            .push("the target node no longer exists".to_string());
        return outcome;
    }
    for item in prepared {
        let image = match item.bytes {
            Ok(image) => image,
            Err(message) => {
                outcome.errors.push(message);
                continue;
            }
        };
        match graph.attach_validated_image(node_id, item.file_name, &image) {
            Ok(info) => {
                outcome.previews.push((info.image_id, item.thumbnail));
                if info.already_attached() {
                    outcome.already_attached += 1;
                } else {
                    outcome.attached += 1;
                }
            }
            Err(err) => outcome.errors.push(err.to_string()),
        }
    }
    outcome
}

/// Maximum number of thumbnail cache entries retained at once.
///
/// Both completed entries (successes and cached failures) and in-flight decode
/// reservations count toward this bound, so a large graph cannot pin an
/// unbounded number of decoded previews or pending jobs in memory.
pub const THUMBNAIL_CACHE_CAPACITY: usize = 128;

/// Immutable identity of one stored image's content.
///
/// The graph shares immutable encoded payloads through `Arc<[u8]>`; clones,
/// undo snapshots and proposals reuse the same allocation. Comparing the
/// content allocation pointer plus the image id is therefore cheap (no
/// per-frame byte hashing) while still distinguishing a replacement that
/// happens to reuse an `ImageId` with different pixels. Keeping the `Arc`
/// alive in the identity also prevents allocator address reuse while an entry
/// or pending job still references it.
#[derive(Clone)]
pub struct ThumbnailIdentity {
    image_id: ImageId,
    content: Arc<[u8]>,
}

impl ThumbnailIdentity {
    pub fn from_image(image: &StoredImage) -> Self {
        Self {
            image_id: image.id,
            content: Arc::clone(&image.data),
        }
    }

    fn same_content(&self, other: &Self) -> bool {
        self.image_id == other.image_id && Arc::ptr_eq(&self.content, &other.content)
    }

    fn matches_image(&self, image: &StoredImage) -> bool {
        self.image_id == image.id && Arc::ptr_eq(&self.content, &image.data)
    }
}

impl std::fmt::Debug for ThumbnailIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThumbnailIdentity")
            .field("image_id", &self.image_id)
            .field("content_ptr", &(self.content.as_ptr() as usize))
            .field("content_len", &self.content.len())
            .finish()
    }
}

/// Anything a thumbnail cache operation can look up or store under.
///
/// `ImageId` is the legacy id-only target used by simple callers/tests; the
/// editor always passes the immutable content identity derived from a
/// [`StoredImage`].
pub trait ThumbnailSource {
    fn thumbnail_image_id(&self) -> ImageId;
    fn thumbnail_identity(&self) -> Option<ThumbnailIdentity>;
}

impl ThumbnailSource for ImageId {
    fn thumbnail_image_id(&self) -> ImageId {
        *self
    }

    fn thumbnail_identity(&self) -> Option<ThumbnailIdentity> {
        None
    }
}

impl ThumbnailSource for &StoredImage {
    fn thumbnail_image_id(&self) -> ImageId {
        self.id
    }

    fn thumbnail_identity(&self) -> Option<ThumbnailIdentity> {
        Some(ThumbnailIdentity::from_image(self))
    }
}

impl ThumbnailSource for ThumbnailIdentity {
    fn thumbnail_image_id(&self) -> ImageId {
        self.image_id
    }

    fn thumbnail_identity(&self) -> Option<ThumbnailIdentity> {
        Some(self.clone())
    }
}

impl ThumbnailSource for &ThumbnailIdentity {
    fn thumbnail_image_id(&self) -> ImageId {
        self.image_id
    }

    fn thumbnail_identity(&self) -> Option<ThumbnailIdentity> {
        Some((*self).clone())
    }
}

/// One background thumbnail decode reservation.
///
/// The opaque generation binds the result to the exact image content and
/// reservation that produced it. Completing a job after the image was
/// removed, detached, replaced with different bytes under the same id, or
/// after its cache entry was evicted is rejected as stale.
///
/// The job dereferences to the legacy `(ImageId, Arc<[u8]>)` pair so callers
/// can still read `job.0` / `job.1` or use the named accessors.
pub struct ThumbnailJob {
    pair: (ImageId, Arc<[u8]>),
    identity: ThumbnailIdentity,
    generation: u64,
}

impl ThumbnailJob {
    #[cfg(test)]
    pub fn image_id(&self) -> ImageId {
        self.pair.0
    }

    pub fn bytes(&self) -> &Arc<[u8]> {
        &self.pair.1
    }
}

impl std::ops::Deref for ThumbnailJob {
    type Target = (ImageId, Arc<[u8]>);

    fn deref(&self) -> &Self::Target {
        &self.pair
    }
}

#[derive(Clone)]
enum ThumbnailState {
    Pending { generation: u64 },
    Ready(Option<Arc<RenderImage>>),
}

#[derive(Clone)]
struct ThumbnailEntry {
    identity: Option<ThumbnailIdentity>,
    state: ThumbnailState,
    stamp: u64,
}

/// Cache of downsampled thumbnails bound to immutable image content.
///
/// Both successes (`Some`) and failures (`None`) are remembered so a corrupt
/// or undecodable image is never decoded again on every frame. Entries are
/// bound to the image's immutable content allocation, not merely its id, so a
/// same-id replacement with different pixels is decoded afresh and stale
/// completed jobs cannot overwrite newer results. Decoding always happens on
/// a background thread; rendering only ever reads this cache.
pub struct ThumbnailCache {
    entries: HashMap<ImageId, ThumbnailEntry>,
    capacity: usize,
    next_generation: u64,
    next_stamp: u64,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            capacity: THUMBNAIL_CACHE_CAPACITY,
            next_generation: 0,
            next_stamp: 0,
        }
    }
}

impl ThumbnailCache {
    fn alloc_stamp(&mut self) -> u64 {
        self.next_stamp = self.next_stamp.wrapping_add(1);
        self.next_stamp
    }

    fn alloc_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    /// Evict the oldest entry, preferring already-completed entries over
    /// pending reservations. Returns `false` only when the cache is full of
    /// pending reservations and `include_pending` is false.
    fn make_room(&mut self, include_pending: bool) -> bool {
        self.make_room_protected(include_pending, None)
    }

    /// Like [`Self::make_room`], but never evicts entries whose image id is in
    /// `protected` (currently demanded by visible cards / the inspector).
    /// When every slot is protected the cache refuses the new reservation
    /// instead of thrashing demanded entries; the scheduler can retry once
    /// demand changes or a protected entry is no longer needed.
    fn make_room_protected(
        &mut self,
        include_pending: bool,
        protected: Option<&HashSet<ImageId>>,
    ) -> bool {
        if self.entries.len() < self.capacity {
            return true;
        }
        let protected = |id: &ImageId| protected.is_some_and(|set| set.contains(id));
        let victim = self
            .entries
            .iter()
            .filter(|(id, entry)| !protected(id) && matches!(entry.state, ThumbnailState::Ready(_)))
            .min_by_key(|(_, entry)| entry.stamp)
            .map(|(id, _)| *id)
            .or_else(|| {
                include_pending
                    .then(|| {
                        self.entries
                            .iter()
                            .filter(|(id, _)| !protected(id))
                            .min_by_key(|(_, entry)| entry.stamp)
                            .map(|(id, _)| *id)
                    })
                    .flatten()
            });
        if let Some(id) = victim {
            self.entries.remove(&id);
            true
        } else {
            false
        }
    }

    /// Read-only lookup used while rendering. Never decodes.
    ///
    /// Passing a `&StoredImage` (or [`ThumbnailIdentity`]) verifies the cached
    /// entry belongs to that exact immutable content; passing a bare `ImageId`
    /// performs the legacy id-only lookup.
    #[cfg(test)]
    pub fn peek<S: ThumbnailSource>(&self, source: S) -> Option<Arc<RenderImage>> {
        let entry = self.entries.get(&source.thumbnail_image_id())?;
        if let Some(identity) = source.thumbnail_identity() {
            let bound = entry.identity.as_ref()?;
            if !bound.same_content(&identity) {
                return None;
            }
        }
        match &entry.state {
            ThumbnailState::Ready(thumbnail) => thumbnail.clone(),
            ThumbnailState::Pending { .. } => None,
        }
    }

    /// Content-bound lookup used by rendering: returns a preview only when it
    /// belongs to the exact immutable payload of `image`.
    pub fn peek_image(&self, image: &StoredImage) -> Option<Arc<RenderImage>> {
        let entry = self.entries.get(&image.id)?;
        let bound = entry.identity.as_ref()?;
        if !bound.matches_image(image) {
            return None;
        }
        match &entry.state {
            ThumbnailState::Ready(thumbnail) => thumbnail.clone(),
            ThumbnailState::Pending { .. } => None,
        }
    }

    /// `true` when this image still needs a background decode attempt.
    #[cfg(test)]
    pub fn needs_decode<S: ThumbnailSource>(&self, source: S) -> bool {
        match source.thumbnail_identity() {
            Some(identity) => match self.entries.get(&identity.image_id) {
                Some(entry) => !matches!(
                    &entry.identity,
                    Some(bound) if bound.same_content(&identity)
                ),
                None => true,
            },
            None => !self.entries.contains_key(&source.thumbnail_image_id()),
        }
    }

    #[cfg(test)]
    fn claim_identity(&mut self, identity: ThumbnailIdentity) -> Option<ThumbnailJob> {
        self.claim_identity_protected(identity, None)
    }

    fn claim_identity_protected(
        &mut self,
        identity: ThumbnailIdentity,
        protected: Option<&HashSet<ImageId>>,
    ) -> Option<ThumbnailJob> {
        let image_id = identity.image_id;
        if let Some(entry) = self.entries.get(&image_id) {
            let same_content = entry
                .identity
                .as_ref()
                .is_some_and(|bound| bound.same_content(&identity));
            if same_content {
                // Already pending or cached (including cached failures).
                return None;
            }
            // A stale entry for different content under the same id must not
            // suppress or satisfy the new content's decode.
            self.entries.remove(&image_id);
        }
        if !self.make_room_protected(true, protected) {
            return None;
        }
        let generation = self.alloc_generation();
        let stamp = self.alloc_stamp();
        let data = Arc::clone(&identity.content);
        self.entries.insert(
            image_id,
            ThumbnailEntry {
                identity: Some(identity.clone()),
                state: ThumbnailState::Pending { generation },
                stamp,
            },
        );
        Some(ThumbnailJob {
            pair: (image_id, data),
            identity,
            generation,
        })
    }

    /// Reserve a content-bound image for background decoding, returning the
    /// job token that must be passed to [`Self::complete`].
    #[cfg(test)]
    pub fn claim_job(&mut self, image: &StoredImage) -> Option<ThumbnailJob> {
        self.claim_identity(ThumbnailIdentity::from_image(image))
    }

    /// Reserve one currently-demanded image for background decoding without
    /// evicting any other image in `protected`. Images that are already
    /// pending, cached (including cached failures), or have different content
    /// under the same id return `None`; a full cache of protected entries also
    /// returns `None` rather than churning visible work.
    pub fn claim_job_protected(
        &mut self,
        image: &StoredImage,
        protected: &HashSet<ImageId>,
    ) -> Option<ThumbnailJob> {
        self.claim_identity_protected(ThumbnailIdentity::from_image(image), Some(protected))
    }

    /// Reserve an image for background decoding. Returns `false` when the
    /// image is already cached or another task is already decoding it.
    ///
    /// This bool-returning form is kept for simple callers; asynchronous
    /// decoding should use [`Self::claim_job`] / [`Self::claim_identity`] so
    /// its completion can be validated as current.
    #[cfg(test)]
    pub fn claim_decode<S: ThumbnailSource>(&mut self, source: S) -> bool {
        match source.thumbnail_identity() {
            Some(identity) => self.claim_identity(identity).is_some(),
            None => {
                let image_id = source.thumbnail_image_id();
                if self.entries.contains_key(&image_id) {
                    return false;
                }
                if !self.make_room(true) {
                    return false;
                }
                let generation = self.alloc_generation();
                let stamp = self.alloc_stamp();
                self.entries.insert(
                    image_id,
                    ThumbnailEntry {
                        identity: None,
                        state: ThumbnailState::Pending { generation },
                        stamp,
                    },
                );
                true
            }
        }
    }

    /// Store the result of a background decode attempt (including failures)
    /// only if `job` is still the current reservation for the same immutable
    /// content. Returns `true` when accepted; stale/out-of-order results are
    /// ignored without disturbing newer entries or pending jobs.
    pub fn complete(&mut self, job: &ThumbnailJob, thumbnail: Option<Arc<RenderImage>>) -> bool {
        let Some(entry) = self.entries.get_mut(&job.identity.image_id) else {
            return false;
        };
        if !entry
            .identity
            .as_ref()
            .is_some_and(|bound| bound.same_content(&job.identity))
        {
            return false;
        }
        match entry.state {
            ThumbnailState::Pending { generation } if generation == job.generation => {}
            _ => return false,
        }
        self.next_stamp = self.next_stamp.wrapping_add(1);
        entry.state = ThumbnailState::Ready(thumbnail);
        entry.stamp = self.next_stamp;
        true
    }

    /// Store a cached result (including failures) for `source`.
    ///
    /// When `source` is a `&StoredImage`/identity this seeds the exact content
    /// identity (used by the picker to reuse its single background decode);
    /// a bare `ImageId` preserves an existing entry's content identity or
    /// installs a legacy id-only entry.
    pub fn store<S: ThumbnailSource>(&mut self, source: S, thumbnail: Option<Arc<RenderImage>>) {
        let image_id = source.thumbnail_image_id();
        let identity = source.thumbnail_identity();
        let stamp = self.alloc_stamp();
        if let Some(entry) = self.entries.get_mut(&image_id) {
            if let Some(identity) = identity {
                entry.identity = Some(identity);
            }
            entry.state = ThumbnailState::Ready(thumbnail);
            entry.stamp = stamp;
            return;
        }
        if !self.make_room(true) {
            return;
        }
        self.entries.insert(
            image_id,
            ThumbnailEntry {
                identity,
                state: ThumbnailState::Ready(thumbnail),
                stamp,
            },
        );
    }

    /// Drop cached/pending thumbnails for images that no longer match the
    /// current graph's immutable content (deleted, detached, replaced, undo,
    /// redo, or whole-document replacement). Images still present with the
    /// same payload allocation keep their cached previews.
    pub fn retain_images(&mut self, images: &[StoredImage]) {
        let by_id: HashMap<ImageId, &StoredImage> =
            images.iter().map(|image| (image.id, image)).collect();
        self.entries.retain(|id, entry| {
            let Some(image) = by_id.get(id) else {
                return false;
            };
            entry
                .identity
                .as_ref()
                .is_some_and(|identity| identity.matches_image(image))
        });
    }

    /// Drop cached/pending thumbnails for images that no longer belong to the
    /// graph by id (legacy/id-only helper). Prefer [`Self::retain_images`] so
    /// same-id content replacements are detected too.
    #[cfg(test)]
    pub fn retain(&mut self, keep: &[ImageId]) {
        self.entries.retain(|id, _| keep.contains(id));
    }

    /// Number of retained entries (completed and pending), always bounded by
    /// [`THUMBNAIL_CACHE_CAPACITY`].
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Demand-driven thumbnail scheduler state.
///
/// The editor bumps its image revision only when the graph's image store or
/// attachments actually change, so cache pruning is skipped on ordinary
/// renders. Decode claims are always based on the current visible cards and
/// selected inspector, and are safe to run every render: pending, ready, and
/// cached-failure entries are never claimed twice, and entries that were
/// evicted after a pan/zoom/selection change are refilled when they become
/// demanded again.
#[derive(Default)]
pub struct ThumbnailDiscovery {
    last_scanned_rev: Option<u64>,
    #[cfg(test)]
    scans: usize,
}

impl ThumbnailDiscovery {
    /// Prune stale cache entries once per image `revision`, then claim bounded
    /// background decodes for `demanded` images only (in priority order).
    ///
    /// Every demanded image still present in `images` with the same immutable
    /// content protects its cache slot for this pass, so filling one visible
    /// card can never evict another visible card or the selected inspector.
    /// When demand exceeds [`THUMBNAIL_CACHE_CAPACITY`], entries beyond the
    /// bound are skipped without churning the protected set; they are claimed
    /// later if existing demand goes away. Demanded images already pending,
    /// ready, or cached as failures return no job.
    pub fn claim_for_demand(
        &mut self,
        revision: u64,
        images: &[StoredImage],
        demanded: &[&StoredImage],
        cache: &mut ThumbnailCache,
    ) -> Vec<ThumbnailJob> {
        if self.last_scanned_rev != Some(revision) {
            self.last_scanned_rev = Some(revision);
            #[cfg(test)]
            {
                self.scans += 1;
            }
            cache.retain_images(images);
        }

        let mut protected: HashSet<ImageId> = HashSet::with_capacity(demanded.len());
        for image in demanded {
            if images
                .iter()
                .any(|current| current.id == image.id && Arc::ptr_eq(&current.data, &image.data))
            {
                protected.insert(image.id);
            }
        }

        let mut jobs = Vec::new();
        for image in demanded {
            if !protected.contains(&image.id) {
                continue;
            }
            if let Some(job) = cache.claim_job_protected(image, &protected) {
                jobs.push(job);
            }
        }
        jobs
    }

    #[cfg(test)]
    fn scan_count(&self) -> usize {
        self.scans
    }
}

/// Decode encoded PNG/JPEG/WebP bytes into a small BGRA `RenderImage`.
///
/// Intended to run on a background executor: the full image is decoded once,
/// then box-downsampled to at most [`THUMBNAIL_MAX_EDGE`] pixels per edge so
/// cached thumbnails stay tiny (≤ 256 × 256 × 4 bytes each).
pub fn decode_thumbnail(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let decoded = image::load_from_memory(bytes).ok()?;
    downsample_to_render_image(decoded)
}

fn downsample_to_render_image(decoded: image::DynamicImage) -> Option<Arc<RenderImage>> {
    let thumb = decoded.thumbnail(THUMBNAIL_MAX_EDGE, THUMBNAIL_MAX_EDGE);
    let mut rgba = thumb.to_rgba8();
    // GPUI's RenderImage expects BGRA byte order.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Some(Arc::new(RenderImage::new(vec![frame])))
}

/// One file chosen in the image picker after it has been read, validated, and
/// previewed on a background thread. Applying it to the graph happens on the UI
/// thread using the already validated payload.
#[derive(Debug)]
pub struct PreparedImage {
    pub file_name: Option<String>,
    /// Deeply validated immutable image payload, or a human-readable
    /// read/validation error.
    pub bytes: Result<ValidatedImage, String>,
    /// Downsampled preview decoded from the payload.
    pub thumbnail: Option<Arc<RenderImage>>,
}

fn attachment_error(file_name: Option<&str>, reason: &anyhow::Error) -> String {
    let description = match file_name {
        Some(name) => format!("image `{name}`"),
        None => "image".to_string(),
    };
    format!("cannot attach {description}: {reason}")
}

fn oversized_file_error(file_name: Option<&str>, size: u64) -> String {
    attachment_error(
        file_name,
        &anyhow::anyhow!(
            "file is {} bytes, exceeding the {} byte (20 MiB) limit; resize or compress the image first",
            size,
            MAX_IMAGE_BYTES
        ),
    )
}

fn batch_limit_error(file_name: Option<&str>) -> String {
    attachment_error(
        file_name,
        &anyhow::anyhow!(
            "selection would exceed the {} MiB total image batch limit; select fewer images at once",
            MAX_BATCH_IMAGE_BYTES / (1024 * 1024)
        ),
    )
}

fn batch_count_limit_error(file_name: Option<&str>) -> String {
    attachment_error(
        file_name,
        &anyhow::anyhow!(
            "selection exceeds the {} image batch limit; select fewer images at once",
            MAX_BATCH_IMAGES
        ),
    )
}

fn check_picked_file_size(
    file_name: Option<&str>,
    size: u64,
    remaining_batch_bytes: Option<usize>,
) -> Result<(), String> {
    if size > MAX_IMAGE_BYTES as u64 {
        return Err(oversized_file_error(file_name, size));
    }
    if let Some(remaining) = remaining_batch_bytes
        && size > remaining as u64
    {
        return Err(batch_limit_error(file_name));
    }
    Ok(())
}

/// Read one picked regular file with bounded memory.
///
/// Metadata is checked before opening so directories, devices, sockets, and
/// FIFOs are rejected without waiting on a stream, and a declared oversize
/// (including a sparse file) is rejected before allocating or reading. The
/// actual read is still capped at `MAX_IMAGE_BYTES + 1` to tolerate a file
/// growing between the metadata check and the read.
fn read_picked_file_bytes(
    path: &std::path::Path,
    file_name: Option<&str>,
    remaining_batch_bytes: Option<usize>,
) -> Result<Vec<u8>, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|err| format!("cannot read image {}: {err}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "cannot read image {}: not a regular file",
            path.display()
        ));
    }
    check_picked_file_size(file_name, metadata.len(), remaining_batch_bytes)?;

    let file = std::fs::File::open(path)
        .map_err(|err| format!("cannot read image {}: {err}", path.display()))?;
    let opened = file
        .metadata()
        .map_err(|err| format!("cannot read image {}: {err}", path.display()))?;
    if !opened.is_file() {
        return Err(format!(
            "cannot read image {}: not a regular file",
            path.display()
        ));
    }
    check_picked_file_size(file_name, opened.len(), remaining_batch_bytes)?;

    use std::io::Read as _;
    let capacity = opened.len().min(MAX_IMAGE_BYTES as u64) as usize;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read image {}: {err}", path.display()))?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(oversized_file_error(file_name, bytes.len() as u64));
    }
    if let Some(remaining) = remaining_batch_bytes
        && bytes.len() > remaining
    {
        return Err(batch_limit_error(file_name));
    }
    Ok(bytes)
}

fn read_and_preview_with_budget(
    path: &std::path::Path,
    remaining_batch_bytes: Option<usize>,
) -> PreparedImage {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let bytes = match read_picked_file_bytes(path, file_name.as_deref(), remaining_batch_bytes) {
        Ok(bytes) => bytes,
        Err(message) => {
            return PreparedImage {
                file_name,
                bytes: Err(message),
                thumbnail: None,
            };
        }
    };
    match ValidatedImage::prepare_with_decoded(&bytes) {
        Ok((validated, decoded)) => {
            // Reuse the decoded pixels from validation for the preview instead
            // of decoding the encoded payload a second time.
            let thumbnail = downsample_to_render_image(decoded);
            PreparedImage {
                file_name,
                bytes: Ok(validated),
                thumbnail,
            }
        }
        Err(reason) => PreparedImage {
            file_name: file_name.clone(),
            bytes: Err(attachment_error(file_name.as_deref(), &reason)),
            thumbnail: None,
        },
    }
}

/// Read one picked file, deeply validate its image bytes, and build its
/// preview from the same decode. Runs on a background executor: no filesystem,
/// validation decoding, or thumbnail decoding work happens on the UI thread.
pub fn read_and_preview(path: &std::path::Path) -> PreparedImage {
    read_and_preview_with_budget(path, None)
}

fn read_and_preview_batch_with_budget(
    paths: &[std::path::PathBuf],
    budget: usize,
) -> Vec<PreparedImage> {
    let mut remaining = budget;
    let mut prepared = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let item = if index >= MAX_BATCH_IMAGES {
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            PreparedImage {
                bytes: Err(batch_count_limit_error(file_name.as_deref())),
                file_name,
                thumbnail: None,
            }
        } else {
            read_and_preview_with_budget(path, Some(remaining))
        };
        if let Ok(image) = &item.bytes {
            remaining = remaining.saturating_sub(image.byte_len());
        }
        prepared.push(item);
    }
    prepared
}

/// Batch version of [`read_and_preview`] for a whole picker selection.
///
/// Files are processed independently so invalid ones do not discard valid
/// ones. Accepted payloads share [`MAX_BATCH_IMAGE_BYTES`] and the selection is
/// capped at [`MAX_BATCH_IMAGES`] files; files beyond either limit receive a
/// per-file error instead of retaining unbounded memory.
pub fn read_and_preview_all(paths: &[std::path::PathBuf]) -> Vec<PreparedImage> {
    if let [path] = paths {
        return vec![read_and_preview(path)];
    }
    read_and_preview_batch_with_budget(paths, MAX_BATCH_IMAGE_BYTES)
}

/// Colour of the glossy LED for a kind.
pub fn kind_accent(kind: NodeKind) -> u32 {
    match kind {
        NodeKind::Function => skin::AQUA,
        NodeKind::System => skin::LIME,
        NodeKind::Note => skin::VIOLET,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::NodeEdit;

    #[test]
    fn preview_collapses_lines_and_bullets() {
        let text = "- First line\n\n  second   line\n* third";
        assert_eq!(preview_text(text), "First line · second line · third");
        assert_eq!(preview_text("   \n\n"), "");
    }

    #[test]
    fn precheck_rejects_self_and_duplicates_but_allows_every_kind() {
        let mut graph = Graph::new();
        let a = graph
            .add_node(NodeKind::Function, "A", "a", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Function, "B", "b", 300.0, 0.0)
            .unwrap();
        let note = graph
            .add_node(NodeKind::Note, "N", "n", 600.0, 0.0)
            .unwrap();
        let system = graph
            .add_node(NodeKind::System, "S", "s", 900.0, 0.0)
            .unwrap();
        assert!(connection_precheck(&graph, a, a).is_err());
        // Notes and systems accept and emit wires like any other node kind.
        assert!(connection_precheck(&graph, a, note).is_ok());
        assert!(connection_precheck(&graph, note, a).is_ok());
        assert!(connection_precheck(&graph, system, note).is_ok());
        assert!(connection_precheck(&graph, note, system).is_ok());
        assert!(connection_precheck(&graph, a, b).is_ok());
        graph.connect(a, b).unwrap();
        graph.connect(b, note).unwrap();
        assert!(connection_precheck(&graph, a, b).is_err());
        assert!(connection_precheck(&graph, b, a).is_err());
        assert!(connection_precheck(&graph, note, a).is_err());
        // The real model agrees with the precheck.
        assert!(graph.connect(b, a).is_err());
        assert!(graph.connect(note, a).is_err());
        assert!(graph.connect(a, note).is_ok());
    }

    #[test]
    fn precheck_detects_indirect_cycles() {
        let mut graph = Graph::new();
        let a = graph
            .add_node(NodeKind::Function, "A", "a", 0.0, 0.0)
            .unwrap();
        let b = graph
            .add_node(NodeKind::Function, "B", "b", 0.0, 100.0)
            .unwrap();
        let c = graph
            .add_node(NodeKind::System, "C", "c", 0.0, 200.0)
            .unwrap();
        graph.connect(a, b).unwrap();
        graph.connect(b, c).unwrap();
        assert!(connection_precheck(&graph, c, a).is_err());
        assert!(connection_precheck(&graph, a, c).is_ok());
    }

    #[test]
    fn starter_graph_is_non_trivial_and_bounded() {
        let graph = Graph::starter();
        assert!(graph.node_count() >= 3);
        assert!(graph.edge_count() >= 2);
        let bounds = graph_bounds(&graph);
        assert!(bounds.valid);
        assert!(bounds.width() > 100.0 && bounds.height() > 100.0);
    }

    #[test]
    fn graph_bounds_cover_ink_padding_and_outlying_ink() {
        let mut graph = Graph::new();
        graph
            .add_node(NodeKind::Function, "A", "a", 0.0, 0.0)
            .unwrap();
        let nodes_only = graph_bounds(&graph);
        assert_eq!(nodes_only.min_x, 0.0);
        assert_eq!(nodes_only.max_x, 236.0);

        graph
            .add_stroke(crate::graph::Stroke {
                points: vec![
                    crate::graph::InkPoint {
                        x: -30.0,
                        y: 40.0,
                        pressure: 1.0,
                    },
                    crate::graph::InkPoint {
                        x: 500.0,
                        y: 260.0,
                        pressure: 0.25,
                    },
                ],
                color: 0x24C4E4,
                width: 8.0,
            })
            .unwrap();
        let with_ink = graph_bounds(&graph);
        // Node bounds are still covered.
        assert_eq!(with_ink.min_y, 0.0);
        assert!(with_ink.min_x <= -34.0 + 1e-4, "min_x={}", with_ink.min_x);
        // Width 8 adds a 4-unit half-width around the furthest sample.
        assert!(with_ink.max_x >= 504.0 - 1e-4, "max_x={}", with_ink.max_x);
        // y max is 260 + half width of the widest sample (4), not the node.
        assert!(with_ink.max_y >= 264.0 - 1e-4, "max_y={}", with_ink.max_y);

        // Ink alone (no nodes) still produces valid bounds for Fit.
        let mut ink_only = Graph::new();
        ink_only
            .add_stroke(crate::graph::Stroke {
                points: vec![crate::graph::InkPoint {
                    x: 10.0,
                    y: 20.0,
                    pressure: 1.0,
                }],
                color: 0xFFFFFF,
                width: 4.0,
            })
            .unwrap();
        let bounds = graph_bounds(&ink_only);
        assert!(bounds.valid);
        assert_eq!(bounds.min_x, 8.0);
        assert_eq!(bounds.max_x, 12.0);
        assert_eq!(bounds.min_y, 18.0);
        assert_eq!(bounds.max_y, 22.0);
    }

    #[test]
    fn node_display_cache_rebuilds_only_on_text_or_kind_change() {
        let mut graph = Graph::new();
        let id = graph
            .add_node(
                NodeKind::Function,
                "  Title  ",
                "- first\n\n  second   line",
                10.0,
                20.0,
            )
            .unwrap();
        let node = graph.node(id).unwrap();
        let mut cache = NodeDisplayCache::default();

        let display = cache.get_or_update(node);
        assert_eq!(display.title, "Title");
        assert!(!display.title_empty);
        assert_eq!(display.preview, "first · second line");
        assert_eq!(display.body_lines, 2);
        assert_eq!(display.body_chars, 24);
        assert_eq!(cache.rebuild_count(), 1);

        // Repeated renders (pointer-only drawing/hover) reuse the entry.
        for _ in 0..50 {
            let again = cache.get_or_update(graph.node(id).unwrap());
            assert_eq!(again.preview, "first · second line");
        }
        assert_eq!(cache.rebuild_count(), 1);

        // Moving the node coordinates must not invalidate text metrics.
        graph
            .edit_node(
                id,
                NodeEdit {
                    x: Some(55.0),
                    y: Some(75.0),
                    ..Default::default()
                },
            )
            .unwrap();
        let display = cache.get_or_update(graph.node(id).unwrap());
        assert_eq!(display.title, "Title");
        assert_eq!(cache.rebuild_count(), 1);

        // A real body edit rebuilds the metrics for that node.
        graph
            .edit_node(
                id,
                NodeEdit {
                    body: Some("one\ntwo\nthree".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        let display = cache.get_or_update(graph.node(id).unwrap());
        assert_eq!(display.preview, "one · two · three");
        assert_eq!(display.body_lines, 3);
        assert_eq!(cache.rebuild_count(), 2);

        // A title edit updates the display title and empty flag.
        graph
            .edit_node(
                id,
                NodeEdit {
                    title: Some("   ".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        let display = cache.get_or_update(graph.node(id).unwrap());
        assert!(display.title_empty);
        assert_eq!(display.title, "Untitled Function");
        assert_eq!(cache.rebuild_count(), 3);

        // Changing kind while the title is empty changes the placeholder.
        graph
            .edit_node(
                id,
                NodeEdit {
                    kind: Some(NodeKind::System),
                    ..Default::default()
                },
            )
            .unwrap();
        let display = cache.get_or_update(graph.node(id).unwrap());
        assert_eq!(display.title, "Untitled System");
        assert_eq!(cache.rebuild_count(), 4);

        // Removal and retain release stale entries without touching others.
        cache.remove(id);
        assert!(cache.entries.is_empty());
        let node = graph.node(id).unwrap();
        let _ = cache.get_or_update(node);
        assert_eq!(cache.rebuild_count(), 5);
        cache.retain_nodes(&[]);
        assert!(cache.entries.is_empty());
    }

    fn stored_png(bytes: Vec<u8>) -> StoredImage {
        StoredImage {
            id: ImageId::new_v4(),
            file_name: None,
            media_type: crate::graph::ImageMediaType::Png,
            width: 20,
            height: 20,
            data: Arc::from(bytes),
        }
    }

    #[test]
    fn thumbnail_discovery_scans_only_when_image_revision_changes() {
        let images = vec![stored_png(png_bytes(20, 20)), stored_png(png_bytes(24, 24))];
        let mut cache = ThumbnailCache::default();
        let mut discovery = ThumbnailDiscovery::default();

        // Only demanded images are scheduled, even on the first scan.
        let jobs = discovery.claim_for_demand(1, &images, &[&images[0]], &mut cache);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].image_id(), images[0].id);
        assert_eq!(discovery.scan_count(), 1);
        assert!(
            cache.needs_decode(&images[1]),
            "undemanded image not claimed"
        );

        // Same revision: no scan, no duplicate job, even if called on every
        // pointer frame.
        for _ in 0..100 {
            assert!(
                discovery
                    .claim_for_demand(1, &images, &[&images[0]], &mut cache)
                    .is_empty()
            );
        }
        assert_eq!(discovery.scan_count(), 1);

        // Pan/zoom/selection demand changes with the same image revision can
        // claim a previously undemanded image without rescanning/pruning.
        let jobs = discovery.claim_for_demand(1, &images, &[&images[1]], &mut cache);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].image_id(), images[1].id);
        assert_eq!(discovery.scan_count(), 1);

        // A real revision bump prunes/scans once and claims only new demand;
        // already-pending images are not claimed twice.
        let extra = stored_png(png_bytes(28, 28));
        let mut extended = images.clone();
        extended.push(extra.clone());
        let jobs = discovery.claim_for_demand(2, &extended, &[&images[0], &extra], &mut cache);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].image_id(), extra.id);
        assert_eq!(discovery.scan_count(), 2);

        // Completing decodes and bumping again finds nothing new.
        cache.store(&images[0], None);
        cache.store(&images[1], None);
        cache.store(&extra, None);
        assert!(
            discovery
                .claim_for_demand(3, &extended, &[&images[0], &images[1], &extra], &mut cache)
                .is_empty()
        );
        assert_eq!(discovery.scan_count(), 3);
    }

    #[test]
    fn thumbnail_demand_scheduler_bounds_129_images_and_refills_evicted_visible() {
        // More images than the cache can hold: a demand-driven pass claims
        // only what fits, preserves the protected pending jobs (no oldest-job
        // eviction), and does not churn on repeated renders.
        let images: Vec<StoredImage> = (0..THUMBNAIL_CACHE_CAPACITY + 1)
            .map(|i| {
                let fill = [((i * 37) % 255) as u8, (i % 255) as u8, 200, 255];
                stored_png(solid_png_bytes(fill))
            })
            .collect();
        let mut cache = ThumbnailCache::default();
        let mut discovery = ThumbnailDiscovery::default();

        let all_demanded: Vec<&StoredImage> = images.iter().collect();
        let jobs = discovery.claim_for_demand(1, &images, &all_demanded, &mut cache);
        assert_eq!(jobs.len(), THUMBNAIL_CACHE_CAPACITY);
        assert_eq!(cache.len(), THUMBNAIL_CACHE_CAPACITY);
        assert_eq!(jobs[0].image_id(), images[0].id);

        // Repeated frames with an over-capacity demand set claim nothing,
        // evict nothing, and keep the first pending job alive.
        for _ in 0..10 {
            assert!(
                discovery
                    .claim_for_demand(1, &images, &all_demanded, &mut cache)
                    .is_empty()
            );
            assert_eq!(cache.len(), THUMBNAIL_CACHE_CAPACITY);
        }
        let first_thumb = decode_thumbnail(images[0].bytes()).unwrap();
        assert!(
            cache.complete(&jobs[0], Some(first_thumb)),
            "protected first visible job must not be evicted by over-capacity demand"
        );
        assert!(cache.peek_image(&images[0]).is_some());

        // Complete the other currently pending jobs.
        for job in jobs.iter().skip(1) {
            let image = images
                .iter()
                .find(|image| image.id == job.image_id())
                .unwrap();
            let thumb = decode_thumbnail(image.bytes()).unwrap();
            assert!(cache.complete(job, Some(thumb)));
        }

        // The early image is cached; the late (>128th) image was not claimed.
        assert!(cache.peek_image(&images[0]).is_some());
        let late = &images[THUMBNAIL_CACHE_CAPACITY];
        assert!(cache.peek_image(late).is_none());

        // Pan/zoom to demand only the late image: it refills by evicting one
        // undemanded completed entry, without touching its content identity.
        let late_jobs = discovery.claim_for_demand(1, &images, &[late], &mut cache);
        assert_eq!(late_jobs.len(), 1);
        assert_eq!(late_jobs[0].image_id(), late.id);
        assert_eq!(cache.len(), THUMBNAIL_CACHE_CAPACITY);
        let late_thumb = decode_thumbnail(late.bytes()).unwrap();
        assert!(cache.complete(&late_jobs[0], Some(late_thumb)));
        assert!(cache.peek_image(late).is_some());

        // One earlier ready entry was evicted; demanding it again refills it
        // safely with a new generation.
        let missing = images[..THUMBNAIL_CACHE_CAPACITY]
            .iter()
            .find(|image| cache.peek_image(image).is_none() && cache.needs_decode(*image))
            .expect("one undemanded ready entry was evicted");
        let refill_jobs = discovery.claim_for_demand(1, &images, &[missing], &mut cache);
        assert_eq!(refill_jobs.len(), 1);
        assert_eq!(refill_jobs[0].image_id(), missing.id);
        assert!(cache.complete(&refill_jobs[0], decode_thumbnail(missing.bytes())));
        assert!(cache.peek_image(missing).is_some());

        // Deleting the early image on a new revision prunes its preview while
        // the late image's resolved pixels remain.
        let without_early: Vec<StoredImage> = images[1..].to_vec();
        assert!(
            discovery
                .claim_for_demand(2, &without_early, &[], &mut cache)
                .is_empty()
        );
        assert!(cache.peek_image(&images[0]).is_none());
        assert!(cache.peek_image(late).is_some());
    }

    #[test]
    fn thumbnail_demand_priority_keeps_selected_inspector_over_capacity() {
        // Selected inspector images are passed first; with more than capacity
        // demanded, the selected image gets a job and stays cached.
        let images: Vec<StoredImage> = (0..THUMBNAIL_CACHE_CAPACITY + 4)
            .map(|i| stored_png(solid_png_bytes([i as u8, 80, 160, 255])))
            .collect();
        let selected = &images[images.len() - 1];
        let mut demanded: Vec<&StoredImage> = vec![selected];
        demanded.extend(images[..images.len() - 1].iter());
        let mut cache = ThumbnailCache::default();
        let mut discovery = ThumbnailDiscovery::default();
        let jobs = discovery.claim_for_demand(1, &images, &demanded, &mut cache);
        assert_eq!(jobs.len(), THUMBNAIL_CACHE_CAPACITY);
        assert_eq!(jobs[0].image_id(), selected.id);
        let thumb = decode_thumbnail(selected.bytes()).unwrap();
        assert!(cache.complete(&jobs[0], Some(thumb)));
        assert!(cache.peek_image(selected).is_some());
    }

    #[test]
    fn thumbnail_cache_retain_drops_removed_images() {
        let mut cache = ThumbnailCache::default();
        let kept = ImageId::new_v4();
        let dropped = ImageId::new_v4();
        let thumb = decode_thumbnail(&png_bytes(20, 20));
        cache.store(kept, thumb);
        cache.store(dropped, None);
        cache.retain(&[kept]);
        assert!(cache.peek(kept).is_some());
        assert!(cache.needs_decode(dropped), "dropped image is forgotten");
        assert!(!cache.needs_decode(kept));
    }

    #[test]
    fn ellipsize_and_wrap_budget() {
        assert_eq!(ellipsize("short", 10), "short");
        assert_eq!(ellipsize("hello world", 8), "hello w…");
        assert_eq!(ellipsize("héllo wörld", 6), "héllo…");

        assert_eq!(wrap_chars("one two", 9, 2), vec!["one two"]);
        assert_eq!(
            wrap_chars("one two three four five", 9, 2),
            vec!["one two", "three…"]
        );
        // A single over-long word is split hard across lines.
        assert_eq!(wrap_chars("abcdefghij", 4, 3), vec!["abcd", "efgh", "ij"]);
        // Every produced line respects the character budget.
        let wrapped = wrap_chars(
            "Add a pure helper `slugify(input: &str) -> String` in `src/slug.rs`",
            18,
            2,
        );
        assert_eq!(wrapped.len(), 2);
        for line in &wrapped {
            assert!(line.chars().count() <= 18, "line too long: {line}");
        }
        assert!(wrapped.last().unwrap().ends_with('…'));
    }

    #[test]
    fn wrap_never_drops_a_short_text() {
        let lines = wrap_chars("alpha beta gamma", 20, 2);
        assert_eq!(lines, vec!["alpha beta gamma"]);
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([20, 140, 220, 255]));
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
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

    /// Build a valid PNG padded with a `tEXt` chunk to an exact encoded size.
    fn png_padded_to_len(width: u32, height: u32, total_len: usize) -> Vec<u8> {
        let png = png_bytes(width, height);
        assert!(png.len() + 12 < total_len);
        let iend_start = png.len() - 12;
        let chunk_bytes = total_len - png.len();
        let data_len = chunk_bytes - 12;
        let keyword = b"Comment\0";
        assert!(data_len > keyword.len());
        let mut chunk = Vec::with_capacity(chunk_bytes);
        chunk.extend_from_slice(&(data_len as u32).to_be_bytes());
        chunk.extend_from_slice(b"tEXt");
        chunk.extend_from_slice(keyword);
        chunk.resize(chunk_bytes - 4, b'x');
        let checksum = crc32(&chunk[4..]);
        chunk.extend_from_slice(&checksum.to_be_bytes());
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&png[..iend_start]);
        out.extend_from_slice(&chunk);
        out.extend_from_slice(&png[iend_start..]);
        assert_eq!(out.len(), total_len);
        out
    }

    #[test]
    fn thumbnail_decode_downsamples_and_handles_failures() {
        let bytes = png_bytes(600, 300);
        let thumb = decode_thumbnail(&bytes).expect("valid png decodes");
        let size = thumb.size(0);
        assert!(size.width.0 <= THUMBNAIL_MAX_EDGE as i32);
        assert!(size.height.0 <= THUMBNAIL_MAX_EDGE as i32);
        assert_eq!(size.width.0, 256);
        assert_eq!(size.height.0, 128);

        assert!(decode_thumbnail(b"definitely not an image").is_none());
    }

    #[test]
    fn thumbnail_cache_remembers_success_and_failure() {
        let mut cache = ThumbnailCache::default();
        let ok_id = ImageId::new_v4();
        let bad_id = ImageId::new_v4();

        assert!(cache.needs_decode(ok_id));
        assert!(cache.claim_decode(ok_id));
        // A pending decode is never claimed twice.
        assert!(!cache.claim_decode(ok_id));
        let thumb = decode_thumbnail(&png_bytes(20, 20));
        cache.store(ok_id, thumb);
        assert!(!cache.needs_decode(ok_id));
        assert!(cache.peek(ok_id).is_some());

        // Failures are cached too: no retry and no placeholder churn.
        assert!(cache.claim_decode(bad_id));
        cache.store(bad_id, None);
        assert!(!cache.needs_decode(bad_id));
        assert!(!cache.claim_decode(bad_id));
        assert!(cache.peek(bad_id).is_none());
    }

    fn stored_png_with_id(id: ImageId, bytes: Vec<u8>) -> StoredImage {
        StoredImage {
            id,
            file_name: None,
            media_type: crate::graph::ImageMediaType::Png,
            width: 20,
            height: 20,
            data: Arc::from(bytes),
        }
    }

    fn solid_png_bytes(rgba: [u8; 4]) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba(rgba));
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    #[test]
    fn thumbnail_cache_rejects_stale_same_id_jobs_and_decodes_new_pixels() {
        let first = stored_png_with_id(ImageId::new_v4(), solid_png_bytes([220, 30, 40, 255]));
        let id = first.id;
        let replacement = stored_png_with_id(id, solid_png_bytes([20, 200, 60, 128]));

        let mut cache = ThumbnailCache::default();
        let mut discovery = ThumbnailDiscovery::default();
        let first_jobs =
            discovery.claim_for_demand(1, std::slice::from_ref(&first), &[&first], &mut cache);
        assert_eq!(first_jobs.len(), 1);
        let first_job = &first_jobs[0];
        assert_eq!(first_job.image_id(), id);

        // Same ImageId, new immutable payload: the old pending reservation is
        // pruned and new content gets a fresh decode job.
        let replacement_jobs = discovery.claim_for_demand(
            2,
            std::slice::from_ref(&replacement),
            &[&replacement],
            &mut cache,
        );
        assert_eq!(replacement_jobs.len(), 1);
        assert_eq!(replacement_jobs[0].image_id(), id);
        assert_eq!(cache.len(), 1);

        let first_thumb = decode_thumbnail(first.bytes()).unwrap();
        let replacement_thumb = decode_thumbnail(replacement.bytes()).unwrap();

        // Old result completing after replacement must be ignored, whether it
        // completes before or after the newer result.
        assert!(!cache.complete(first_job, Some(first_thumb.clone())));
        assert!(cache.peek(&replacement).is_none());
        assert!(cache.complete(&replacement_jobs[0], Some(replacement_thumb.clone())));
        assert!(cache.peek(&replacement).is_some());
        assert!(!cache.complete(first_job, Some(first_thumb.clone())));
        assert!(cache.peek(&replacement).is_some());
        assert_eq!(cache.len(), 1);

        // Reorder fresh: new job completes first, then stale old one — newer
        // preview must survive untouched (distinct RenderImage ids).
        let mut cache = ThumbnailCache::default();
        let mut discovery = ThumbnailDiscovery::default();
        let old_jobs =
            discovery.claim_for_demand(1, std::slice::from_ref(&first), &[&first], &mut cache);
        let new_jobs = discovery.claim_for_demand(
            2,
            std::slice::from_ref(&replacement),
            &[&replacement],
            &mut cache,
        );
        assert!(cache.complete(&new_jobs[0], Some(replacement_thumb.clone())));
        let new_id = cache.peek(&replacement).unwrap().id;
        assert!(!cache.complete(&old_jobs[0], Some(first_thumb.clone())));
        assert_eq!(cache.peek(&replacement).unwrap().id, new_id);
        assert!(cache.peek(&first).is_none(), "old content preview is gone");
    }

    #[test]
    fn thumbnail_cache_same_id_replacement_after_ready_evicts_old_preview() {
        let first = stored_png_with_id(ImageId::new_v4(), solid_png_bytes([255, 255, 255, 255]));
        let id = first.id;
        let replacement = stored_png_with_id(id, solid_png_bytes([0, 0, 0, 0]));
        let mut cache = ThumbnailCache::default();
        let mut discovery = ThumbnailDiscovery::default();

        let jobs =
            discovery.claim_for_demand(1, std::slice::from_ref(&first), &[&first], &mut cache);
        let first_thumb = decode_thumbnail(first.bytes()).unwrap();
        assert!(cache.complete(&jobs[0], Some(first_thumb)));
        assert!(cache.peek_image(&first).is_some());
        assert!(!cache.needs_decode(&first));

        let jobs = discovery.claim_for_demand(
            2,
            std::slice::from_ref(&replacement),
            &[&replacement],
            &mut cache,
        );
        assert_eq!(jobs.len(), 1, "new pixels under same id must decode");
        assert!(
            cache.peek_image(&replacement).is_none(),
            "old cached preview must not be shown for new pixels"
        );
        let replacement_thumb = decode_thumbnail(replacement.bytes()).unwrap();
        assert!(cache.complete(&jobs[0], Some(replacement_thumb)));
        assert!(cache.peek_image(&replacement).is_some());
    }

    #[test]
    fn thumbnail_cache_picker_seed_reuses_preview_and_beats_inflight_job() {
        let image = stored_png(png_bytes(20, 20));
        let mut cache = ThumbnailCache::default();
        let mut discovery = ThumbnailDiscovery::default();

        // Picker preview is stored directly against the immutable content;
        // discovery must not schedule a second decode for it.
        let preview = decode_thumbnail(image.bytes()).unwrap();
        cache.store(&image, Some(preview));
        assert!(
            discovery
                .claim_for_demand(1, std::slice::from_ref(&image), &[&image], &mut cache)
                .is_empty()
        );
        assert!(cache.peek_image(&image).is_some());

        // If discovery had already reserved a job, seeding the picker preview
        // supersedes it and its late completion cannot overwrite the preview.
        let second = stored_png(png_bytes(24, 24));
        let mut second_cache = ThumbnailCache::default();
        let mut second_discovery = ThumbnailDiscovery::default();
        let jobs = second_discovery.claim_for_demand(
            1,
            std::slice::from_ref(&second),
            &[&second],
            &mut second_cache,
        );
        let stale_thumb = decode_thumbnail(&png_bytes(28, 28)).unwrap();
        let seed_thumb = decode_thumbnail(second.bytes()).unwrap();
        let seed_id = seed_thumb.id;
        second_cache.store(&second, Some(seed_thumb));
        assert!(!second_cache.complete(&jobs[0], Some(stale_thumb)));
        assert_eq!(second_cache.peek_image(&second).unwrap().id, seed_id);
    }

    #[test]
    fn thumbnail_cache_delete_detach_and_retain_prune_entries_and_jobs() {
        let image = stored_png(png_bytes(20, 20));
        let mut cache = ThumbnailCache::default();
        let mut discovery = ThumbnailDiscovery::default();

        // Real-value syntax proves the job token cannot be replayed after the
        // image is removed from the graph (delete/detach).
        let jobs =
            discovery.claim_for_demand(1, std::slice::from_ref(&image), &[&image], &mut cache);
        assert_eq!(jobs.len(), 1);
        cache.retain_images(&[]);
        assert!(cache.is_empty());
        assert!(cache.peek_image(&image).is_none());
        let thumb = decode_thumbnail(image.bytes()).unwrap();
        assert!(!cache.complete(&jobs[0], Some(thumb)));
        assert!(cache.is_empty(), "late completion must not resurrect entry");

        // Completed entries are pruned too, and missing images need decode.
        cache.store(&image, decode_thumbnail(image.bytes()));
        assert!(cache.peek_image(&image).is_some());
        cache.retain_images(&[]);
        assert!(cache.peek_image(&image).is_none());
        assert!(cache.needs_decode(&image));
        assert!(cache.is_empty());

        // A new revision scanning a graph where the image disappeared also
        // prunes its cached preview.
        cache.store(&image, decode_thumbnail(image.bytes()));
        let jobs = discovery.claim_for_demand(2, &[], &[], &mut cache);
        assert!(jobs.is_empty());
        assert!(cache.is_empty());
        assert!(cache.peek_image(&image).is_none());
    }

    #[test]
    fn thumbnail_cache_is_bounded_and_evicts_stale_jobs() {
        let mut images = Vec::new();
        for _ in 0..(THUMBNAIL_CACHE_CAPACITY + 8) {
            images.push(stored_png(png_bytes(20, 20)));
        }

        // Completed entries are bounded; old completed entries are evicted.
        let mut cache = ThumbnailCache::default();
        for image in &images[..THUMBNAIL_CACHE_CAPACITY] {
            cache.store(image, None);
        }
        assert_eq!(cache.len(), THUMBNAIL_CACHE_CAPACITY);
        let first = &images[0];
        assert!(!cache.needs_decode(first));
        cache.claim_job(&images[THUMBNAIL_CACHE_CAPACITY]).unwrap();
        assert_eq!(cache.len(), THUMBNAIL_CACHE_CAPACITY);
        assert!(
            cache.needs_decode(first),
            "oldest completed entry was evicted"
        );

        // Claiming pending jobs beyond capacity never grows the cache and
        // never suppresses newer work: the oldest pending reservation is
        // evicted and its eventual completion becomes stale.
        let mut pending_cache = ThumbnailCache::default();
        let first_job = pending_cache.claim_job(&images[0]).unwrap();
        for image in &images[1..] {
            assert!(pending_cache.claim_job(image).is_some());
        }
        assert_eq!(pending_cache.len(), THUMBNAIL_CACHE_CAPACITY);
        assert!(!pending_cache.complete(&first_job, None));
        assert!(!pending_cache.needs_decode(&images[images.len() - 1]));
        // Earlier evicted pending images need a fresh claim.
        assert!(pending_cache.needs_decode(&images[0]));

        // Seeding a result when all slots are pending evicts the oldest
        // reservation, making its late completion stale.
        let mut seed_cache = ThumbnailCache::default();
        let mut seed_jobs = Vec::new();
        for image in &images[..THUMBNAIL_CACHE_CAPACITY] {
            seed_jobs.push(seed_cache.claim_job(image).unwrap());
        }
        let oldest_job = seed_jobs.remove(0);
        let extra = stored_png(png_bytes(20, 20));
        seed_cache.store(&extra, None);
        assert_eq!(seed_cache.len(), THUMBNAIL_CACHE_CAPACITY);
        assert!(!seed_cache.complete(&oldest_job, None));
        assert!(!seed_cache.needs_decode(&extra));
    }

    #[test]
    fn thumbnail_cache_preserves_color_channel_order_and_alpha() {
        let bytes = solid_png_bytes([220, 30, 40, 128]);
        let thumb = decode_thumbnail(&bytes).expect("valid png decodes");
        let size = thumb.size(0);
        assert!(size.width.0 <= THUMBNAIL_MAX_EDGE as i32);
        assert!(size.height.0 <= THUMBNAIL_MAX_EDGE as i32);
        assert!(size.width.0 >= 2 && size.height.0 >= 2);
        let pixels = thumb.as_bytes(0).expect("frame data");
        // GPUI RenderImage expects BGRA; alpha must remain intact.
        for pixel in pixels.as_chunks::<4>().0 {
            assert_eq!(*pixel, [40, 30, 220, 128]);
        }
    }

    #[test]
    fn read_and_preview_reads_isolated_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let good_path = dir.path().join("diagram.png");
        std::fs::write(&good_path, png_bytes(640, 400)).unwrap();
        let prepared = read_and_preview(&good_path);
        assert_eq!(prepared.file_name.as_deref(), Some("diagram.png"));
        let image = prepared.bytes.expect("valid png is prepared off-thread");
        assert_eq!(image.width(), 640);
        assert_eq!(image.height(), 400);
        assert!(prepared.thumbnail.is_some());

        let not_image = dir.path().join("notes.txt");
        std::fs::write(&not_image, b"plain text, not an image").unwrap();
        let prepared = read_and_preview(&not_image);
        let err = prepared
            .bytes
            .expect_err("non-image is rejected off-thread");
        assert!(err.contains("notes.txt"), "{err}");
        assert!(err.contains("PNG, JPEG, or WebP"), "{err}");
        assert!(prepared.thumbnail.is_none());

        let missing = read_and_preview(&dir.path().join("missing.png"));
        assert!(missing.bytes.is_err());
        assert!(missing.thumbnail.is_none());
    }

    #[test]
    fn attach_prepared_reports_outcomes_and_handles_failures() {
        let dir = tempfile::tempdir().expect("temp dir");
        let good_path = dir.path().join("diagram.png");
        std::fs::write(&good_path, png_bytes(120, 80)).unwrap();
        let good = read_and_preview(&good_path);
        let payload_ptr = good
            .bytes
            .as_ref()
            .expect("valid image prepared")
            .bytes()
            .as_ptr();
        let shared_payload = good.bytes.as_ref().expect("valid image prepared").clone();
        assert_eq!(shared_payload.bytes().as_ptr(), payload_ptr);

        let bad_path = dir.path().join("broken.png");
        std::fs::write(&bad_path, b"not an image").unwrap();
        let bad = read_and_preview(&bad_path);

        let mut graph = Graph::starter();
        let target = graph.nodes()[0].id;
        let outcome = attach_prepared(&mut graph, target, vec![good, bad]);
        assert_eq!(outcome.attached, 1);
        assert_eq!(outcome.already_attached, 0);
        assert_eq!(outcome.previews.len(), 1);
        assert!(outcome.previews[0].1.is_some());
        assert_eq!(outcome.errors.len(), 1);
        assert!(
            outcome.errors[0].contains("broken.png"),
            "{:?}",
            outcome.errors
        );
        let image_id = outcome.previews[0].0;
        assert!(graph.node(target).unwrap().image_ids.contains(&image_id));
        assert_eq!(graph.node_images(target).unwrap().len(), 1);
        // The stored graph shares the prepared immutable payload instead of
        // copying it on the UI thread.
        assert_eq!(graph.image(image_id).unwrap().bytes().as_ptr(), payload_ptr);
        assert_eq!(
            graph.image(image_id).unwrap().bytes().as_ptr(),
            shared_payload.bytes().as_ptr()
        );

        // Attaching the same bytes again deduplicates and reports it.
        let again = read_and_preview(&good_path);
        let repeat = attach_prepared(&mut graph, target, vec![again]);
        assert_eq!(repeat.attached, 0);
        assert_eq!(repeat.already_attached, 1);
        assert_eq!(repeat.errors.len(), 0);
        assert_eq!(graph.node_images(target).unwrap().len(), 1);

        // A node removed while the picker was open is rejected cleanly.
        let missing = crate::graph::NodeId::new_v4();
        let stale = attach_prepared(&mut graph, missing, vec![read_and_preview(&good_path)]);
        assert_eq!(stale.attached, 0);
        assert_eq!(stale.errors.len(), 1);
        assert!(stale.errors[0].contains("no longer exists"));
    }

    #[test]
    fn read_and_preview_rejects_sparse_oversize_and_non_regular_files() {
        let dir = tempfile::tempdir().expect("temp dir");

        // A huge sparse file is rejected from metadata before reading/allocating.
        let sparse_path = dir.path().join("sparse.png");
        let sparse = std::fs::File::create(&sparse_path).unwrap();
        sparse.set_len(8 * 1024 * 1024 * 1024).unwrap();
        drop(sparse);
        let prepared = read_and_preview(&sparse_path);
        let err = prepared
            .bytes
            .expect_err("oversize sparse file must be rejected");
        assert!(err.contains("sparse.png"), "{err}");
        assert!(err.contains("exceeding"), "{err}");
        assert!(err.contains("20 MiB"), "{err}");
        assert!(prepared.thumbnail.is_none());

        // Directories and sockets are non-regular and rejected without reading.
        let directory = dir.path().join("folder.png");
        std::fs::create_dir(&directory).unwrap();
        let prepared = read_and_preview(&directory);
        let err = prepared.bytes.expect_err("directory must be rejected");
        assert!(err.contains("not a regular file"), "{err}");
        assert!(prepared.thumbnail.is_none());

        #[cfg(unix)]
        {
            use std::os::unix::net::UnixListener;
            // Unix socket paths are bounded by SUN_LEN and TMPDIR may be a
            // long CI/workspace path, so isolate the socket under a short base
            // (or a relative short directory as a last resort).
            let socket_dir = ["/tmp", "/var/tmp", "."]
                .into_iter()
                .find_map(|base| {
                    tempfile::Builder::new()
                        .prefix("aero-sun-")
                        .tempdir_in(base)
                        .ok()
                })
                .unwrap_or_else(|| {
                    tempfile::Builder::new()
                        .prefix("aero-sun-")
                        .tempdir()
                        .expect("short socket temp dir")
                });
            let socket_path = socket_dir.path().join("stream.png");
            let _listener = UnixListener::bind(&socket_path).unwrap();
            let prepared = read_and_preview(&socket_path);
            let err = prepared.bytes.expect_err("socket must be rejected");
            assert!(err.contains("not a regular file"), "{err}");
            assert!(prepared.thumbnail.is_none());
        }
    }

    #[test]
    fn read_and_preview_rejects_invalid_and_truncated_images() {
        let dir = tempfile::tempdir().expect("temp dir");
        let good = png_bytes(64, 48);

        let mut truncated = good.clone();
        truncated.truncate(good.len() - 24);
        assert!(
            image::ImageReader::new(std::io::Cursor::new(&truncated))
                .with_guessed_format()
                .unwrap()
                .into_dimensions()
                .is_ok(),
            "test payload must have a valid PNG header"
        );
        let truncated_path = dir.path().join("broken.png");
        std::fs::write(&truncated_path, &truncated).unwrap();
        let prepared = read_and_preview(&truncated_path);
        let err = prepared
            .bytes
            .expect_err("truncated image must fail validation");
        assert!(err.contains("broken.png"), "{err}");
        assert!(err.contains("PNG"), "{err}");
        assert!(err.contains("could not be decoded"), "{err}");
        assert!(prepared.thumbnail.is_none());

        let garbage_path = dir.path().join("garbage.png");
        std::fs::write(&garbage_path, b"not an image").unwrap();
        let prepared = read_and_preview(&garbage_path);
        let err = prepared.bytes.expect_err("garbage must be rejected");
        assert!(err.contains("garbage.png"), "{err}");
        assert!(err.contains("PNG, JPEG, or WebP"), "{err}");
        assert!(prepared.thumbnail.is_none());
    }

    #[test]
    fn read_and_preview_accepts_png_at_exact_byte_limit() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("near-limit.png");
        let bytes = png_padded_to_len(8, 8, MAX_IMAGE_BYTES);
        std::fs::write(&path, &bytes).unwrap();

        let prepared = read_and_preview(&path);
        let image = prepared
            .bytes
            .expect("PNG at the exact 20 MiB limit is accepted");
        assert_eq!((image.width(), image.height()), (8, 8));
        assert_eq!(image.byte_len(), MAX_IMAGE_BYTES);
        assert!(prepared.thumbnail.is_some());
    }

    #[test]
    fn read_and_preview_all_preserves_partial_success_across_failures() {
        let dir = tempfile::tempdir().expect("temp dir");
        let first = dir.path().join("first.png");
        let second = dir.path().join("second.png");
        let bad = dir.path().join("bad.png");
        let folder = dir.path().join("folder.png");
        std::fs::write(&first, png_bytes(40, 30)).unwrap();
        std::fs::write(&second, png_bytes(50, 35)).unwrap();
        std::fs::write(&bad, b"not an image").unwrap();
        std::fs::create_dir(&folder).unwrap();
        let missing = dir.path().join("missing.png");

        let prepared = read_and_preview_all(&[first, bad, missing, folder, second]);
        assert_eq!(prepared.len(), 5);
        assert!(prepared[0].bytes.is_ok());
        assert!(prepared[0].thumbnail.is_some());
        assert!(prepared[1].bytes.is_err());
        assert!(prepared[1].thumbnail.is_none());
        assert!(prepared[2].bytes.is_err());
        assert!(prepared[3].bytes.is_err());
        assert!(prepared[4].bytes.is_ok());
        assert!(prepared[4].thumbnail.is_some());

        let mut graph = Graph::starter();
        let target = graph.nodes()[0].id;
        let outcome = attach_prepared(&mut graph, target, prepared);
        assert_eq!(outcome.attached, 2);
        assert_eq!(outcome.previews.len(), 2);
        assert_eq!(outcome.errors.len(), 3);
        assert_eq!(graph.node_images(target).unwrap().len(), 2);
    }

    #[test]
    fn read_and_preview_batch_bounds_aggregate_retained_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let bytes = png_bytes(64, 48);
        let first = dir.path().join("one.png");
        let second = dir.path().join("two.png");
        let third = dir.path().join("three.png");
        let bad = dir.path().join("bad.png");
        std::fs::write(&first, &bytes).unwrap();
        std::fs::write(&second, &bytes).unwrap();
        std::fs::write(&third, &bytes).unwrap();
        std::fs::write(&bad, b"not an image").unwrap();

        // Invalid input consumes no payload budget; once the aggregate budget
        // is exhausted the next file is rejected per-file while earlier
        // accepted files remain valid.
        let prepared =
            read_and_preview_batch_with_budget(&[bad, first, second, third], bytes.len() * 2 + 1);
        assert_eq!(prepared.len(), 4);
        assert!(prepared[0].bytes.is_err());
        assert!(prepared[1].bytes.is_ok());
        assert!(prepared[2].bytes.is_ok());
        let err = prepared[3]
            .bytes
            .as_ref()
            .expect_err("third valid file exceeds the batch budget");
        assert!(err.contains("three.png"), "{err}");
        assert!(err.contains("batch limit"), "{err}");
        assert!(prepared[3].thumbnail.is_none());
    }

    #[test]
    fn read_and_preview_all_caps_number_of_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let bytes = png_bytes(2, 2);
        let total = MAX_BATCH_IMAGES + 2;
        let paths: Vec<_> = (0..total)
            .map(|index| {
                let path = dir.path().join(format!("image-{index}.png"));
                std::fs::write(&path, &bytes).unwrap();
                path
            })
            .collect();

        let prepared = read_and_preview_all(&paths);
        assert_eq!(prepared.len(), total);
        for item in &prepared[..MAX_BATCH_IMAGES] {
            assert!(item.bytes.is_ok());
        }
        for item in &prepared[MAX_BATCH_IMAGES..] {
            let err = item.bytes.as_ref().expect_err("file beyond count cap");
            assert!(err.contains("image batch limit"), "{err}");
            assert!(item.thumbnail.is_none());
        }
    }
}
