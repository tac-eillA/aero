//! Pure runtime compiler for reusable aero graph workflows.
//!
//! A workflow is either the saved canvas as a whole (`target = None`) or one
//! existing `Function` node plus all of its transitive incoming prerequisites
//! (`target = Some(node_id)`). Compilation is deterministic, does not mutate
//! the graph, and never executes shell commands or expands templates
//! recursively.
//!
//! Plain-text titles, bodies, and (for whole-canvas workflows) the graph
//! instruction may contain `{{name}}` parameters, where `name` consists of
//! ASCII letters, digits, and underscores. Values are substituted literally
//! once in a single pass. Image references such as `{{image:1}}` and unrelated
//! brace syntax are left untouched.
//!
//! Preparation is bounded before allocating expanded prompt text or copying
//! image payloads: selected workflow text plus input values are capped at
//! 4 MiB, up to 256 distinct parameter names of at most 128 bytes each are
//! accepted, the fully expanded prompt is capped at 8 MiB, and selected image
//! attachments (including any whole-canvas drawing) obey the documented
//! 16-image, 20 MiB per-image, and 64 MiB total agent transport limits.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{self, Write as _};

use anyhow::{Result, anyhow, bail};

use crate::agent::{Access, Attachment};
use crate::graph::{Graph, ImageId, ImageMediaType, Node, NodeId, NodeKind, StoredImage};

// Keep these in step with the agent's request limits in `agent.rs`.
const MAX_IMAGES: usize = 16;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum bytes of selected raw workflow text plus supplied parameter
/// names and values (4 MiB).
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum bytes of the fully expanded workflow prompt sent to an agent
/// (8 MiB).
const MAX_PROMPT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of distinct `{{name}}` parameters in one workflow.
const MAX_PARAMETERS: usize = 256;
/// Maximum accepted byte length of one parameter name.
const MAX_PARAMETER_NAME_BYTES: usize = 128;

/// Prompt and validated attachments ready to send to an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// Complete workflow prompt with parameters substituted.
    pub prompt: String,
    /// Image attachments in `{{image:N}}` order, carrying original bytes.
    pub images: Vec<Attachment>,
    /// Number of selected workflow nodes (excluding the canvas drawing).
    pub node_count: usize,
}

struct Scope<'a> {
    /// Selected nodes in stable dependency order.
    nodes: Vec<&'a Node>,
    /// Incoming prerequisite positions per selected node, sorted ascending by
    /// dependency-order position. Indices refer to `nodes`.
    prerequisites: Vec<Vec<usize>>,
    /// `true` when compiling the whole saved canvas.
    whole_canvas: bool,
    /// The selected target function, if any.
    target: Option<&'a Node>,
    /// Position of the selected target in `nodes`, if any.
    target_position: Option<usize>,
}

/// List the parameters used by a workflow, in stable first-use order.
///
/// The selected scope is validated first, so a stale target id, a non-Function
/// target, an empty canvas, or an incomplete selected node returns an
/// actionable error. `{{image:N}}` is reserved for image references and is not
/// reported as a parameter.
pub fn parameters(graph: &Graph, target: Option<NodeId>) -> Result<Vec<String>> {
    let scope = select_scope(graph, target)?;
    check_selected_text_budget(graph, &scope)?;
    collect_parameters(graph, &scope)
}

/// Compile a workflow into an executable agent prompt and ordered attachments.
///
/// `target = Some(id)` requires an existing `Function` node and selects it plus
/// every transitive incoming prerequisite, in stable dependency order. No other
/// nodes, downstream work, unrelated images, graph instruction, or canvas
/// drawing are included. `target = None` compiles all saved nodes, the graph
/// instruction, and any whole-canvas drawing.
///
/// Every declared parameter must have a non-blank entry in `inputs`; unknown or
/// stale input keys are rejected. Values are inserted literally once, without
/// recursive expansion. The access mode determines whether the prompt asks for
/// a read-only (`Ask`) result or authorized workspace work (`Build`).
pub fn prepare(
    graph: &Graph,
    target: Option<NodeId>,
    inputs: &BTreeMap<String, String>,
    access: Access,
) -> Result<Prepared> {
    let scope = select_scope(graph, target)?;
    check_input_budget(graph, &scope, inputs)?;
    let parameter_names = collect_parameters(graph, &scope)?;
    validate_inputs(&parameter_names, inputs)?;

    let image_plan = preflight_images(graph, &scope)?;
    let node_count = scope.nodes.len();

    let instruction = if scope.whole_canvas {
        graph.build_instruction()
    } else {
        None
    };
    let title_metrics = scope
        .nodes
        .iter()
        .map(|node| expanded_metrics(&node.title, inputs))
        .collect::<Result<Vec<_>>>()?;
    let body_metrics = scope
        .nodes
        .iter()
        .map(|node| expanded_metrics(&node.body, inputs))
        .collect::<Result<Vec<_>>>()?;
    let instruction_metrics = match instruction {
        Some(text) => Some(expanded_metrics(text, inputs)?),
        None => None,
    };

    // Measure the exact expanded prompt with checked arithmetic before
    // allocating any expanded title, prompt String, or rendered drawing.
    let measure_fields = PromptFields {
        title_metrics: &title_metrics,
        body_metrics: &body_metrics,
        instruction_metrics,
        built_titles: None,
        inputs,
    };
    let mut measure_writer = PromptWriter::measure();
    render_prompt(
        &mut measure_writer,
        &scope,
        instruction,
        access,
        &measure_fields,
        &image_plan,
    )?;
    let prompt_bytes = measure_writer.finish_measure()?;

    // The drawing is rendered only after count and node-image totals have
    // passed preflight and the prompt budget is known to fit. Its actual
    // encoded bytes are then validated before any attachment is copied.
    let drawing_png = match &image_plan.drawing {
        Some(drawing_plan) => {
            let drawing = graph
                .drawing_png()
                .map_err(|err| anyhow!("cannot render the workflow canvas drawing: {err}"))?;
            let mut budget = image_plan.budget;
            budget.add(&drawing_plan.name, drawing.len())?;
            Some(drawing)
        }
        None => None,
    };

    // All budget checks passed: allocate exactly-sized expanded titles (each
    // title is substituted once and reused everywhere it appears) and prompt.
    let built_titles = scope
        .nodes
        .iter()
        .enumerate()
        .map(|(index, node)| {
            substitute_with_capacity(&node.title, inputs, title_metrics[index].len)
        })
        .collect::<Vec<_>>();
    let build_fields = PromptFields {
        title_metrics: &title_metrics,
        body_metrics: &body_metrics,
        instruction_metrics,
        built_titles: Some(&built_titles),
        inputs,
    };
    let mut build_writer = PromptWriter::build(prompt_bytes);
    render_prompt(
        &mut build_writer,
        &scope,
        instruction,
        access,
        &build_fields,
        &image_plan,
    )?;
    let prompt = build_writer.finish_build();
    debug_assert_eq!(prompt.len(), prompt_bytes);

    if prompt.trim().is_empty() {
        bail!("compiled workflow prompt is empty; add instructions before running");
    }
    if prompt.contains('\0') {
        bail!(
            "compiled workflow prompt contains a NUL character, which cannot be sent to an agent; remove it from the workflow text and try again"
        );
    }

    let ImagePlan {
        node_images,
        drawing: drawing_plan,
        ..
    } = image_plan;
    let mut images = Vec::with_capacity(node_images.len() + usize::from(drawing_png.is_some()));
    for planned in node_images {
        images.push(Attachment {
            name: planned.name,
            mime: planned.stored.media_type.mime_type().to_string(),
            bytes: planned.stored.bytes().to_vec(),
        });
    }
    match (drawing_png, drawing_plan) {
        (Some(drawing), Some(drawing_plan)) => {
            images.push(Attachment {
                name: drawing_plan.name,
                mime: ImageMediaType::Png.mime_type().to_string(),
                bytes: drawing,
            });
        }
        (None, None) => {}
        _ => unreachable!("drawing plan and rendered drawing must agree"),
    }

    Ok(Prepared {
        prompt,
        images,
        node_count,
    })
}

fn select_scope<'a>(graph: &'a Graph, target: Option<NodeId>) -> Result<Scope<'a>> {
    graph.validate()?;
    let order = graph
        .dependency_order()
        .map_err(|err| anyhow!("cannot order workflow nodes: {err}"))?;

    let node_by_id: HashMap<NodeId, &'a Node> =
        graph.nodes().iter().map(|node| (node.id, node)).collect();
    let mut incoming: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
    for edge in graph.edges() {
        incoming.entry(edge.to).or_default().push(edge.from);
    }

    if let Some(target_id) = target {
        let target_node = node_by_id.get(&target_id).copied().ok_or_else(|| {
            anyhow!(
                "cannot run workflow target {target_id}: node does not exist (it may have been removed or the workflow is stale); refresh the graph and choose an existing Function node"
            )
        })?;
        if target_node.kind != NodeKind::Function {
            bail!(
                "cannot run workflow target \"{}\" ({target_id}): it is a {}, but a workflow target must be a Function node",
                target_node.title.trim(),
                target_node.kind.label()
            );
        }

        let mut selected_ids: HashSet<NodeId> = HashSet::from([target_id]);
        let mut pending = vec![target_id];
        while let Some(current) = pending.pop() {
            if let Some(predecessors) = incoming.get(&current) {
                for &from in predecessors {
                    if selected_ids.insert(from) {
                        if !node_by_id.contains_key(&from) {
                            bail!(
                                "cannot run workflow target {target_id}: prerequisite node {} is missing (the graph may be stale); reload it or reconnect the dependency",
                                from
                            );
                        }
                        pending.push(from);
                    }
                }
            }
        }

        let mut nodes = Vec::with_capacity(selected_ids.len());
        for node_id in &order {
            if selected_ids.contains(node_id) {
                if let Some(node) = node_by_id.get(node_id).copied() {
                    nodes.push(node);
                } else {
                    bail!(
                        "cannot run workflow target {target_id}: selected node {node_id} is missing; reload the graph"
                    );
                }
            }
        }
        validate_selected_nodes(&nodes, graph, Some(target_id))?;
        Ok(build_scope(nodes, &incoming, false, Some(target_node)))
    } else {
        if graph.nodes().is_empty() {
            bail!(
                "cannot run a workflow from an empty graph: add at least one Function node describing the task"
            );
        }
        let mut nodes = Vec::with_capacity(order.len());
        for node_id in order {
            let node = node_by_id.get(&node_id).copied().ok_or_else(|| {
                anyhow!(
                    "cannot run workflow: node {node_id} is missing from the graph; reload it before running"
                )
            })?;
            nodes.push(node);
        }
        if !nodes.iter().any(|node| node.kind == NodeKind::Function) {
            bail!(
                "cannot run a workflow with no Function nodes: add at least one Function node describing the task to run"
            );
        }
        validate_selected_nodes(&nodes, graph, None)?;
        Ok(build_scope(nodes, &incoming, true, None))
    }
}

fn build_scope<'a>(
    nodes: Vec<&'a Node>,
    incoming: &HashMap<NodeId, Vec<NodeId>>,
    whole_canvas: bool,
    target: Option<&'a Node>,
) -> Scope<'a> {
    let position_by_id: HashMap<NodeId, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id, index))
        .collect();
    let prerequisites = nodes
        .iter()
        .map(|node| {
            let mut list: Vec<usize> = incoming
                .get(&node.id)
                .into_iter()
                .flatten()
                .filter_map(|from| position_by_id.get(from).copied())
                .collect();
            list.sort_unstable();
            list
        })
        .collect();
    let target_position = target.map(|target_node| {
        position_by_id
            .get(&target_node.id)
            .copied()
            .expect("selected target must be in the compiled scope")
    });
    Scope {
        nodes,
        prerequisites,
        whole_canvas,
        target,
        target_position,
    }
}

fn validate_selected_nodes(nodes: &[&Node], graph: &Graph, target: Option<NodeId>) -> Result<()> {
    let positions: HashMap<NodeId, usize> = graph
        .nodes()
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id, index + 1))
        .collect();
    for node in nodes {
        let position = positions.get(&node.id).copied().unwrap_or(0);
        let title = node.title.trim();
        let context = if title.is_empty() {
            format!("node {position} ({}, id {})", node.kind.label(), node.id)
        } else {
            format!(
                "node {position} \"{title}\" ({}, id {})",
                node.kind.label(),
                node.id
            )
        };
        let target_note = if target == Some(node.id) {
            " (selected target)"
        } else {
            ""
        };
        if title.is_empty() {
            bail!(
                "cannot run workflow: {context}{target_note} has an empty title; add a title or remove the node"
            );
        }
        if node.title.contains(['\n', '\r']) {
            bail!(
                "cannot run workflow: {context}{target_note} has a multi-line title; keep the title on one line"
            );
        }
        if node.body.trim().is_empty() {
            bail!(
                "cannot run workflow: {context}{target_note} has an empty body; add instructions or remove the node"
            );
        }
    }
    Ok(())
}

fn node_kind_counts(nodes: &[&Node]) -> (usize, usize, usize) {
    let mut systems = 0;
    let mut functions = 0;
    let mut notes = 0;
    for node in nodes {
        match node.kind {
            NodeKind::System => systems += 1,
            NodeKind::Function => functions += 1,
            NodeKind::Note => notes += 1,
        }
    }
    (systems, functions, notes)
}

fn collect_parameters(graph: &Graph, scope: &Scope<'_>) -> Result<Vec<String>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    let mut collect = |text: &str| -> Result<()> {
        let mut failure: Option<anyhow::Error> = None;
        for_each_parameter(text, |name| {
            if failure.is_some() {
                return false;
            }
            if name.len() > MAX_PARAMETER_NAME_BYTES {
                failure = Some(anyhow!(
                    "cannot run workflow: parameter name is {} bytes, exceeding the {MAX_PARAMETER_NAME_BYTES} byte parameter name limit; shorten the {{{{name}}}} placeholder and try again",
                    name.len()
                ));
                return false;
            }
            if !seen.contains(name) {
                if names.len() >= MAX_PARAMETERS {
                    failure = Some(anyhow!(
                        "cannot run workflow: workflow declares more than {MAX_PARAMETERS} distinct parameters; reduce the number of {{{{name}}}} placeholders and try again"
                    ));
                    return false;
                }
                let owned = name.to_string();
                seen.insert(owned.clone());
                names.push(owned);
            }
            true
        });
        match failure {
            Some(err) => Err(err),
            None => Ok(()),
        }
    };

    if scope.whole_canvas
        && let Some(instruction) = graph.build_instruction()
    {
        collect(instruction)?;
    }
    for node in &scope.nodes {
        collect(&node.title)?;
        collect(&node.body)?;
    }
    Ok(names)
}

fn validate_inputs(parameters: &[String], inputs: &BTreeMap<String, String>) -> Result<()> {
    let expected: HashSet<&str> = parameters.iter().map(String::as_str).collect();
    let missing: Vec<&str> = parameters
        .iter()
        .map(String::as_str)
        .filter(|name| !inputs.contains_key(*name))
        .collect();
    let unknown: Vec<&str> = inputs
        .keys()
        .map(String::as_str)
        .filter(|name| !expected.contains(*name))
        .collect();

    if !missing.is_empty() || !unknown.is_empty() {
        let available = if parameters.is_empty() {
            "none".to_string()
        } else {
            parameters
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut problems = Vec::new();
        if !missing.is_empty() {
            let list = missing
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            problems.push(format!(
                "missing required parameter(s): {list}; supply a value for each {{{{name}}}} placeholder"
            ));
        }
        if !unknown.is_empty() {
            let list = unknown
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            problems.push(format!(
                "unknown or stale parameter(s): {list}; remove them or refresh the workflow"
            ));
        }
        bail!(
            "cannot run workflow: {} (this workflow accepts: {available})",
            problems.join("; ")
        );
    }
    for name in parameters {
        let value = &inputs[name];
        if value.trim().is_empty() {
            bail!(
                "workflow parameter `{name}` is empty; enter a non-blank value for {{{{name}}}} before running"
            );
        }
        if value.contains('\0') {
            bail!(
                "workflow parameter `{name}` contains a NUL character, which cannot be sent to an agent; remove it and try again"
            );
        }
    }
    Ok(())
}

fn mib(bytes: usize) -> usize {
    bytes / (1024 * 1024)
}

fn input_size_overflow() -> anyhow::Error {
    anyhow!(
        "cannot run workflow: selected workflow text and parameter inputs are too large to size safely; shorten the workflow text or parameter values and try again"
    )
}

fn prompt_size_overflow() -> anyhow::Error {
    anyhow!(
        "cannot run workflow: expanded workflow prompt is too large to size safely; shorten the workflow text or parameter values and try again"
    )
}

fn too_many_images_error() -> anyhow::Error {
    anyhow!(
        "this workflow needs more than {MAX_IMAGES} images (including any canvas drawing); detach some images or clear the drawing and try again — no image was dropped or sent"
    )
}

fn selected_text_bytes(graph: &Graph, scope: &Scope<'_>) -> Result<usize> {
    let mut total = 0usize;
    let mut add = |len: usize| -> Result<()> {
        total = total.checked_add(len).ok_or_else(input_size_overflow)?;
        Ok(())
    };
    if scope.whole_canvas
        && let Some(instruction) = graph.build_instruction()
    {
        add(instruction.len())?;
    }
    for node in &scope.nodes {
        add(node.title.len())?;
        add(node.body.len())?;
    }
    Ok(total)
}

fn check_selected_text_budget(graph: &Graph, scope: &Scope<'_>) -> Result<usize> {
    let total = selected_text_bytes(graph, scope)?;
    if total > MAX_INPUT_BYTES {
        bail!(
            "cannot run workflow: selected workflow text totals {total} bytes, exceeding the {} MiB input limit ({} bytes); shorten the workflow text and try again",
            mib(MAX_INPUT_BYTES),
            MAX_INPUT_BYTES
        );
    }
    Ok(total)
}

fn check_input_budget(
    graph: &Graph,
    scope: &Scope<'_>,
    inputs: &BTreeMap<String, String>,
) -> Result<()> {
    let mut total = selected_text_bytes(graph, scope)?;
    let mut add = |len: usize| -> Result<()> {
        total = total.checked_add(len).ok_or_else(input_size_overflow)?;
        Ok(())
    };
    for (name, value) in inputs {
        add(name.len())?;
        add(value.len())?;
    }
    drop(add);
    if total > MAX_INPUT_BYTES {
        bail!(
            "cannot run workflow: selected workflow text and parameter inputs total {total} bytes, exceeding the {} MiB input limit ({} bytes); shorten the workflow text or parameter values and try again",
            mib(MAX_INPUT_BYTES),
            MAX_INPUT_BYTES
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ImageBudget {
    count: usize,
    total_bytes: usize,
}

impl ImageBudget {
    fn add(&mut self, name: &str, byte_len: usize) -> Result<()> {
        if self.count >= MAX_IMAGES {
            return Err(too_many_images_error());
        }
        self.count += 1;
        if byte_len == 0 {
            bail!("workflow image `{name}` is empty; re-attach it before running");
        }
        if byte_len > MAX_IMAGE_BYTES {
            bail!(
                "workflow image `{name}` exceeds the {} MiB per-image agent limit; resize or compress it before running",
                mib(MAX_IMAGE_BYTES)
            );
        }
        self.total_bytes = self
            .total_bytes
            .checked_add(byte_len)
            .ok_or_else(|| anyhow!("workflow images are too large to send"))?;
        if self.total_bytes > MAX_TOTAL_IMAGE_BYTES {
            bail!(
                "workflow images exceed the {} MiB total agent limit; remove or compress some images or clear the drawing and try again — no image was dropped or sent",
                mib(MAX_TOTAL_IMAGE_BYTES)
            );
        }
        Ok(())
    }
}

struct PlannedNodeImage<'a> {
    node_index: usize,
    reference: String,
    name: String,
    stored: &'a StoredImage,
}

struct PlannedDrawing {
    reference: String,
    name: String,
}

struct ImagePlan<'a> {
    node_images: Vec<PlannedNodeImage<'a>>,
    drawing: Option<PlannedDrawing>,
    budget: ImageBudget,
}

/// Validate and index every selected image without copying bytes or rendering
/// the canvas drawing. Count includes the drawing up front so an over-limit
/// workflow fails before any rendering or allocation.
fn preflight_images<'a>(graph: &'a Graph, scope: &Scope<'a>) -> Result<ImagePlan<'a>> {
    let has_drawing = scope.whole_canvas && !graph.strokes().is_empty();
    let mut selected_count = usize::from(has_drawing);
    for node in &scope.nodes {
        selected_count = selected_count
            .checked_add(node.image_ids.len())
            .ok_or_else(too_many_images_error)?;
        if selected_count > MAX_IMAGES {
            return Err(too_many_images_error());
        }
    }

    let image_by_id: HashMap<ImageId, &'a StoredImage> = graph
        .images()
        .iter()
        .map(|image| (image.id, image))
        .collect();
    let mut budget = ImageBudget::default();
    let mut node_images =
        Vec::with_capacity(selected_count.saturating_sub(usize::from(has_drawing)));
    for (node_index, node) in scope.nodes.iter().enumerate() {
        for &image_id in &node.image_ids {
            let stored = image_by_id.get(&image_id).copied().ok_or_else(|| {
                anyhow!(
                    "node {} references image {image_id}, which is missing from the image store",
                    node.id
                )
            })?;
            let number = node_images.len() + 1;
            let name = safe_image_name(
                stored.file_name.as_deref(),
                number,
                stored.media_type.extension(),
            );
            budget.add(&name, stored.bytes().len())?;
            node_images.push(PlannedNodeImage {
                node_index,
                reference: format!("{{{{image:{number}}}}}"),
                name,
                stored,
            });
        }
    }
    let drawing = if has_drawing {
        let number = node_images.len() + 1;
        let name = safe_image_name(Some("drawing.png"), number, ImageMediaType::Png.extension());
        Some(PlannedDrawing {
            reference: format!("{{{{image:{number}}}}}"),
            name,
        })
    } else {
        None
    };
    Ok(ImagePlan {
        node_images,
        drawing,
        budget,
    })
}

#[derive(Debug, Clone, Copy)]
struct ExpandedMetrics {
    len: usize,
    ends_with_newline: bool,
}

/// Compute the byte length and trailing newline of a literal one-pass
/// substitution without allocating the expanded string.
fn expanded_metrics(text: &str, inputs: &BTreeMap<String, String>) -> Result<ExpandedMetrics> {
    let mut len = text.len();
    let mut last_byte: Option<u8> = None;
    let mut copied_until = 0;
    let mut search_from = 0;
    while let Some((start, end, name)) = find_parameter(text, search_from) {
        if let Some(value) = inputs.get(name) {
            len = len
                .checked_sub(end - start)
                .ok_or_else(prompt_size_overflow)?
                .checked_add(value.len())
                .ok_or_else(prompt_size_overflow)?;
            let literal = &text[copied_until..start];
            if let Some(&byte) = literal.as_bytes().last() {
                last_byte = Some(byte);
            }
            if let Some(&byte) = value.as_bytes().last() {
                last_byte = Some(byte);
            }
            copied_until = end;
            search_from = end;
        } else {
            search_from = start + 1;
        }
    }
    let tail = &text[copied_until..];
    if let Some(&byte) = tail.as_bytes().last() {
        last_byte = Some(byte);
    }
    Ok(ExpandedMetrics {
        len,
        ends_with_newline: last_byte == Some(b'\n'),
    })
}

struct PromptFields<'a> {
    title_metrics: &'a [ExpandedMetrics],
    body_metrics: &'a [ExpandedMetrics],
    instruction_metrics: Option<ExpandedMetrics>,
    built_titles: Option<&'a [String]>,
    inputs: &'a BTreeMap<String, String>,
}

struct WriterSink<'a> {
    out: Option<&'a mut String>,
    len: &'a mut usize,
    limit: Option<usize>,
    overflow: bool,
    exceeded: bool,
}

impl WriterSink<'_> {
    fn add_len(&mut self, bytes: usize) -> fmt::Result {
        let Some(new_len) = self.len.checked_add(bytes) else {
            self.overflow = true;
            return Err(fmt::Error);
        };
        if self.limit.is_some_and(|limit| new_len > limit) {
            self.exceeded = true;
            return Err(fmt::Error);
        }
        *self.len = new_len;
        Ok(())
    }
}

impl fmt::Write for WriterSink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.add_len(s.len())?;
        if let Some(out) = self.out.as_deref_mut() {
            out.push_str(s);
        }
        Ok(())
    }
}

struct PromptWriter {
    out: Option<String>,
    len: usize,
    limit: Option<usize>,
}

impl PromptWriter {
    fn measure() -> Self {
        Self {
            out: None,
            len: 0,
            limit: None,
        }
    }

    fn build(capacity: usize) -> Self {
        Self {
            out: Some(String::with_capacity(capacity)),
            len: 0,
            limit: Some(MAX_PROMPT_BYTES),
        }
    }

    fn write_parts(
        &mut self,
        write: impl FnOnce(&mut WriterSink<'_>) -> fmt::Result,
    ) -> Result<()> {
        let (result, overflow, exceeded) = {
            let mut sink = WriterSink {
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
            return Err(prompt_size_overflow());
        }
        if exceeded {
            bail!(
                "cannot run workflow: expanded workflow prompt exceeds the {} MiB prompt limit ({} bytes); shorten the workflow text or parameter values and try again",
                mib(MAX_PROMPT_BYTES),
                MAX_PROMPT_BYTES
            );
        }
        if result.is_err() {
            bail!("failed to format workflow prompt");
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

    fn finish_measure(self) -> Result<usize> {
        let total = self.len;
        if total > MAX_PROMPT_BYTES {
            return Err(anyhow!(
                "cannot run workflow: expanded workflow prompt would be {total} bytes, exceeding the {} MiB prompt limit ({} bytes); shorten the workflow text or parameter values and try again",
                mib(MAX_PROMPT_BYTES),
                MAX_PROMPT_BYTES
            ));
        }
        Ok(total)
    }

    fn finish_build(self) -> String {
        let PromptWriter { out, len, .. } = self;
        let out = out.expect("build writer must own an output String");
        debug_assert_eq!(out.len(), len);
        out
    }
}

fn push_title(writer: &mut PromptWriter, fields: &PromptFields<'_>, index: usize) -> Result<()> {
    if let Some(titles) = fields.built_titles {
        writer.push_str(&titles[index])
    } else {
        writer.push_len(fields.title_metrics[index].len)
    }
}

fn render_prompt(
    writer: &mut PromptWriter,
    scope: &Scope<'_>,
    instruction: Option<&str>,
    access: Access,
    fields: &PromptFields<'_>,
    image_plan: &ImagePlan<'_>,
) -> Result<()> {
    writer.push_str("# Workflow run\n\n")?;
    writer.push_str("## Execution mode\n\n")?;
    match access {
        Access::Ask => {
            writer.push_str(
                "- Mode: Ask (read-only). Inspect the workspace only as needed with read-only tools. Do not create or modify files, run commands, or change any state.\n",
            )?;
            writer.push_str(
                "- Provide the requested result as an answer or plan in your reply, with no edits to files or workspace state.\n\n",
            )?;
        }
        Access::Build => {
            writer.push_str(
                "- Mode: Build (workspace-authorized). Execute this workflow now as a reusable task in the selected workspace; carry out the described task directly in the workspace rather than stopping at a plan.\n",
            )?;
            writer.push_str(
                "- You are authorized to inspect and modify the selected workspace using the available tools to complete this workflow. Make only the changes the workflow requires, verify your work, and report what you changed and any checks you ran.\n",
            )?;
            writer.push_str(
                "- Do not treat this as a request to design or scaffold a new system from scratch.\n\n",
            )?;
        }
    }

    writer.push_str("## Scope\n\n")?;
    match scope.target {
        Some(target_node) => {
            let target_position = scope
                .target_position
                .expect("selected target must have a scope position");
            writer.push_str("- Target: Function \"")?;
            push_title(writer, fields, target_position)?;
            writeln!(
                writer,
                "\" (`{}`) plus all transitive incoming prerequisites.",
                target_node.id
            )?;
        }
        None => writer.push_str("- Target: entire saved workflow canvas.\n")?,
    }
    let node_count = scope.nodes.len();
    let (systems, functions, notes) = node_kind_counts(&scope.nodes);
    write!(
        writer,
        "- Nodes: {node_count} (System: {systems}, Function: {functions}, Note: {notes})\n\n"
    )?;

    if let Some(instruction) = instruction {
        let metrics = fields
            .instruction_metrics
            .expect("instruction metrics must be measured");
        writer.push_str("## Workflow instruction\n\n")?;
        if fields.built_titles.is_some() {
            write_substituted(instruction, fields.inputs, writer)?;
        } else {
            writer.push_len(metrics.len)?;
        }
        if !metrics.ends_with_newline {
            writer.push_str("\n")?;
        }
        writer.push_str("\n")?;
    }

    writer.push_str("## Dependency order\n\n")?;
    writer.push_str(
        "Entries are in stable dependency order: every prerequisite appears before its dependents.\n\n",
    )?;
    for (index, node) in scope.nodes.iter().enumerate() {
        write!(writer, "{}. [{}] ", index + 1, node.kind.label())?;
        push_title(writer, fields, index)?;
        write!(writer, " (`{}`)", node.id)?;
        let prerequisites = &scope.prerequisites[index];
        if prerequisites.is_empty() {
            writer.push_str(" — no prerequisites\n")?;
        } else {
            writer.push_str(" — depends on ")?;
            for (number_index, &position) in prerequisites.iter().enumerate() {
                if number_index > 0 {
                    writer.push_str(", ")?;
                }
                write!(writer, "{}", position + 1)?;
            }
            writer.push_str("\n")?;
        }
    }
    writer.push_str("\n")?;

    writer.push_str("## Workflow nodes\n\n")?;
    let mut image_cursor = 0usize;
    for (index, node) in scope.nodes.iter().enumerate() {
        write!(writer, "### {}. [{}] ", index + 1, node.kind.label())?;
        push_title(writer, fields, index)?;
        writer.push_str("\n\n")?;
        write!(
            writer,
            "- Kind: {}\n- Node id: `{}`\n",
            node.kind.label(),
            node.id
        )?;
        let prerequisites = &scope.prerequisites[index];
        if prerequisites.is_empty() {
            writer.push_str("- Prerequisites: none\n\n")?;
        } else {
            writer.push_str("- Prerequisites: ")?;
            for (list_index, &position) in prerequisites.iter().enumerate() {
                if list_index > 0 {
                    writer.push_str("; ")?;
                }
                let prerequisite = scope.nodes[position];
                write!(writer, "{} [{}] ", position + 1, prerequisite.kind.label())?;
                push_title(writer, fields, position)?;
            }
            writer.push_str("\n\n")?;
        }

        if fields.built_titles.is_some() {
            write_substituted(&node.body, fields.inputs, writer)?;
        } else {
            writer.push_len(fields.body_metrics[index].len)?;
        }
        if !fields.body_metrics[index].ends_with_newline {
            writer.push_str("\n")?;
        }

        let has_node_images = image_plan
            .node_images
            .get(image_cursor)
            .is_some_and(|image| image.node_index == index);
        if has_node_images {
            writer.push_str(
                "\nImages for this node (real bytes are attached in order; each reference maps to the listed attachment):\n\n",
            )?;
            while let Some(planned) = image_plan.node_images.get(image_cursor) {
                if planned.node_index != index {
                    break;
                }
                writeln!(
                    writer,
                    "- {} — \"{}\" · {} · {}×{} · `image_id`: `{}`",
                    planned.reference,
                    planned.name,
                    planned.stored.media_type.label(),
                    planned.stored.width,
                    planned.stored.height,
                    planned.stored.id
                )?;
                image_cursor += 1;
            }
        }
        writer.push_str("\n")?;
    }

    if let Some(drawing_plan) = &image_plan.drawing {
        writer.push_str("## Canvas drawing\n\n")?;
        writeln!(
            writer,
            "The saved canvas includes a freehand drawing, attached as {} (real PNG bytes, file `drawing.png`). Read drawn arrows, groupings, and labels as visual guidance for the workflow nodes above. The drawing is not a node and does not change the node count.",
            drawing_plan.reference
        )?;
    }

    Ok(())
}

/// Produce an attachment name accepted by agent request validation while
/// preserving a safe original base name whenever possible.
fn safe_image_name(original: Option<&str>, index: usize, extension: &str) -> String {
    if let Some(raw) = original {
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
        let clean: String = base
            .chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>()
            .trim()
            .to_string();
        if !clean.is_empty() && clean != "." && clean != ".." && clean.len() <= 200 {
            return clean;
        }
    }
    format!("image-{index:02}.{extension}")
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Find the next exact `{{name}}` token at or after `from`.
///
/// Matches are ASCII-only and reject adjacent extra braces, so forms such as
/// `{{{name}}}` or unrelated code braces are not treated as parameters.
/// Reserved `{{image:N}}` tokens fail the name check on `:`.
fn find_parameter(text: &str, from: usize) -> Option<(usize, usize, &str)> {
    let bytes = text.as_bytes();
    let mut index = from;
    while index + 3 < bytes.len() {
        if bytes[index] == b'{'
            && bytes[index + 1] == b'{'
            && (index == 0 || bytes[index - 1] != b'{')
        {
            let mut end = index + 2;
            while end < bytes.len() && is_name_byte(bytes[end]) {
                end += 1;
            }
            if end > index + 2
                && end + 1 < bytes.len()
                && bytes[end] == b'}'
                && bytes[end + 1] == b'}'
                && (end + 2 >= bytes.len() || bytes[end + 2] != b'}')
            {
                return Some((index, end + 2, &text[index + 2..end]));
            }
        }
        index += 1;
    }
    None
}

fn for_each_parameter(text: &str, mut visit: impl FnMut(&str) -> bool) {
    let mut search_from = 0;
    while let Some((start, end, name)) = find_parameter(text, search_from) {
        if !visit(name) {
            break;
        }
        search_from = end.max(start + 1);
    }
}

/// Replace declared parameters literally in one pass; substituted values are
/// never rescanned, so expansion cannot recurse.
fn substitute_with_capacity(
    text: &str,
    inputs: &BTreeMap<String, String>,
    capacity: usize,
) -> String {
    let mut output = String::with_capacity(capacity);
    let mut copied_until = 0;
    let mut search_from = 0;
    while let Some((start, end, name)) = find_parameter(text, search_from) {
        if let Some(value) = inputs.get(name) {
            output.push_str(&text[copied_until..start]);
            output.push_str(value);
            copied_until = end;
            search_from = end;
        } else {
            search_from = start + 1;
        }
    }
    output.push_str(&text[copied_until..]);
    output
}

/// Write literal one-pass substitution directly into a prompt writer without
/// allocating an intermediate expanded body/instruction String.
fn write_substituted(
    text: &str,
    inputs: &BTreeMap<String, String>,
    writer: &mut PromptWriter,
) -> Result<()> {
    let mut copied_until = 0;
    let mut search_from = 0;
    while let Some((start, end, name)) = find_parameter(text, search_from) {
        if let Some(value) = inputs.get(name) {
            if copied_until < start {
                writer.push_str(&text[copied_until..start])?;
            }
            if !value.is_empty() {
                writer.push_str(value)?;
            }
            copied_until = end;
            search_from = end;
        } else {
            search_from = start + 1;
        }
    }
    if copied_until < text.len() {
        writer.push_str(&text[copied_until..])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{AttachImage, InkPoint, Stroke};
    use std::io::Cursor;

    fn png_bytes(seed: u8) -> Vec<u8> {
        let image = image::RgbImage::from_fn(3, 2, |x, y| {
            image::Rgb([
                seed.wrapping_add((x * 37) as u8),
                seed.wrapping_add((y * 53) as u8),
                0x80,
            ])
        });
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn attach(graph: &mut Graph, node: NodeId, seed: u8, name: &str) -> AttachImage {
        graph
            .attach_image_bytes(node, Some(name.to_string()), &png_bytes(seed))
            .expect("test image should attach")
    }

    fn stroke() -> Stroke {
        Stroke {
            points: vec![
                InkPoint {
                    x: 0.0,
                    y: 0.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 40.0,
                    y: 25.0,
                    pressure: 1.0,
                },
            ],
            color: 0x11aaee,
            width: 3.0,
        }
    }

    fn inputs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn parameters_follow_stable_topo_order_and_ignore_unrelated_syntax() {
        let mut graph = Graph::new();
        let unrelated = graph
            .add_node(NodeKind::Note, "Unrelated", "{{unrelated}}", 0.0, 0.0)
            .unwrap();
        let target = graph
            .add_node(
                NodeKind::Function,
                "Target {{title_param}}",
                "Run {{final}} with {{shared}}. Ignore {{image:1}}, {{ image }}, {single}, {{bad-name}}, {{a.b}}, {{}}, {{{{code}}}}, and plain braces { }.",
                100.0,
                0.0,
            )
            .unwrap();
        let _downstream = graph
            .add_node(
                NodeKind::Function,
                "Downstream",
                "{{downstream}}",
                200.0,
                0.0,
            )
            .unwrap();
        let prerequisite_system = graph
            .add_node(
                NodeKind::System,
                "Rules",
                "Use {{shared}} and {{alpha}}, plus {{name_2}} {{123}}.",
                0.0,
                100.0,
            )
            .unwrap();
        let prerequisite_function = graph
            .add_node(
                NodeKind::Function,
                "Prepare {{prep_title}}",
                "Prepare {{prep}}.",
                0.0,
                200.0,
            )
            .unwrap();
        graph
            .connect(prerequisite_system, prerequisite_function)
            .unwrap();
        graph.connect(prerequisite_function, target).unwrap();
        graph.connect(target, _downstream).unwrap();
        graph.connect(unrelated, _downstream).unwrap();
        let target_id = target;

        // The unrelated note is a prerequisite of target here; use a separate
        // disconnected note to prove exclusion from a targeted scope.
        let disconnected = graph
            .add_node(NodeKind::Note, "Disconnected", "{{never}}", 300.0, 0.0)
            .unwrap();
        assert_ne!(disconnected, target_id);

        let all = parameters(&graph, None).unwrap();
        assert_eq!(
            all,
            vec![
                "unrelated",
                "shared",
                "alpha",
                "name_2",
                "123",
                "prep_title",
                "prep",
                "title_param",
                "final",
                "downstream",
                "never",
            ]
        );

        let targeted = parameters(&graph, Some(target_id)).unwrap();
        assert_eq!(
            targeted,
            vec![
                "shared",
                "alpha",
                "name_2",
                "123",
                "prep_title",
                "prep",
                "title_param",
                "final",
            ]
        );
        assert!(!targeted.iter().any(|name| name == "downstream"));
        assert!(!targeted.iter().any(|name| name == "never"));
        assert!(!targeted.iter().any(|name| name == "image"));

        // Disconnected DAG still compiles deterministically.
        let first = prepare(&graph, None, &BTreeMap::new(), Access::Ask);
        assert!(first.is_err(), "missing parameters should be rejected");
    }

    #[test]
    fn parameters_edge_tokens_and_reserved_image_references() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(
                NodeKind::Function,
                "Token test",
                "{{image:1}} {{image:12}} {{image}} {{image_name}} {{a}}{{b}}{{a}} {{{c}}} {{d}}} {{{{e}}}}",
                0.0,
                0.0,
            )
            .unwrap();
        assert_eq!(
            parameters(&graph, Some(node)).unwrap(),
            vec!["image", "image_name", "a", "b"]
        );
    }

    #[test]
    fn whole_canvas_prepare_includes_everything_and_preserves_images() {
        let mut graph = Graph::new();
        let system = graph
            .add_node(
                NodeKind::System,
                "Style",
                "Answer for {{audience}} using {{style}}.",
                0.0,
                0.0,
            )
            .unwrap();
        let function = graph
            .add_node(
                NodeKind::Function,
                "Summarize",
                "Summarize the notes.\nKeep {{style}} in mind.",
                0.0,
                100.0,
            )
            .unwrap();
        let note = graph
            .add_node(
                NodeKind::Note,
                "Island",
                "A disconnected note with an image.",
                200.0,
                100.0,
            )
            .unwrap();
        graph.connect(system, function).unwrap();
        graph
            .set_build_instruction(Some("Apply this canvas-wide {{tone}}.".into()))
            .unwrap();
        let image_a = attach(&mut graph, system, 1, "alpha.png");
        let image_b = attach(&mut graph, note, 2, "beta image.png");
        let image_c = attach(&mut graph, function, 3, "gamma.png");
        graph.add_stroke(stroke()).unwrap();
        let original = graph.clone();

        assert_eq!(
            parameters(&graph, None).unwrap(),
            vec!["tone", "audience", "style"]
        );

        let prepared = prepare(
            &graph,
            None,
            &inputs(&[
                ("tone", "friendly"),
                ("audience", "the team"),
                ("style", "concise"),
            ]),
            Access::Ask,
        )
        .unwrap();

        assert_eq!(prepared.node_count, 3);
        assert_eq!(prepared.images.len(), 4);
        assert_eq!(prepared.images[0].bytes, png_bytes(1));
        assert_eq!(prepared.images[1].bytes, png_bytes(3));
        assert_eq!(prepared.images[2].bytes, png_bytes(2));
        assert_eq!(prepared.images[3].bytes, graph.drawing_png().unwrap());
        assert_eq!(prepared.images[0].name, "alpha.png");
        assert_eq!(prepared.images[1].name, "gamma.png");
        assert_eq!(prepared.images[2].name, "beta image.png");
        assert_eq!(prepared.images[3].name, "drawing.png");
        assert_eq!(prepared.images[3].mime, "image/png");
        assert_eq!(prepared.images[0].mime, "image/png");

        let prompt = &prepared.prompt;
        assert!(prompt.contains("Ask (read-only)"));
        assert!(prompt.contains("answer or plan"));
        assert!(prompt.contains("no edits"));
        assert!(!prompt.contains("Execute this workflow now"));
        assert!(!prompt.contains("carry out the described task directly"));
        assert!(!prompt.contains("verify your work"));
        assert!(prompt.contains("Do not create or modify files"));
        assert!(!prompt.contains("# Coding brief"));
        assert!(prompt.contains("Apply this canvas-wide friendly."));
        assert!(prompt.contains("Answer for the team using concise."));
        assert!(prompt.contains("Keep concise in mind."));
        assert!(prompt.contains("A disconnected note with an image."));
        assert!(prompt.contains("{{image:1}}"));
        assert!(prompt.contains("{{image:2}}"));
        assert!(prompt.contains("{{image:3}}"));
        assert!(prompt.contains("{{image:4}}"));
        assert!(prompt.contains("file `drawing.png`"));
        assert!(
            prompt.contains(image_a.image_id.to_string().as_str())
                || prompt.contains(&system.to_string())
        );
        let _ = (image_b, image_c);

        let style_pos = prompt.find("[System] Style").unwrap();
        let function_pos = prompt.find("[Function] Summarize").unwrap();
        let island_pos = prompt.find("[Note] Island").unwrap();
        assert!(style_pos < function_pos);
        assert!(island_pos > function_pos || island_pos < style_pos);
        assert_eq!(graph, original, "prepare must not mutate the graph");
    }

    #[test]
    fn targeted_prepare_excludes_unrelated_nodes_images_instruction_and_sketch() {
        let mut graph = Graph::new();
        let system = graph
            .add_node(NodeKind::System, "Guardrails", "Keep {{guard}}.", 0.0, 0.0)
            .unwrap();
        let helper = graph
            .add_node(
                NodeKind::Function,
                "Helper",
                "Do {{helper}} work.",
                0.0,
                100.0,
            )
            .unwrap();
        let target = graph
            .add_node(
                NodeKind::Function,
                "Target",
                "Produce {{product}} for {{audience}}.",
                100.0,
                100.0,
            )
            .unwrap();
        let downstream = graph
            .add_node(
                NodeKind::Function,
                "Downstream",
                "Downstream {{downstream}} text.",
                200.0,
                100.0,
            )
            .unwrap();
        let unrelated = graph
            .add_node(
                NodeKind::Note,
                "Unrelated",
                "Unrelated {{unrelated}} text.",
                300.0,
                100.0,
            )
            .unwrap();
        graph.connect(system, helper).unwrap();
        graph.connect(helper, target).unwrap();
        graph.connect(target, downstream).unwrap();
        graph
            .set_build_instruction(Some("GLOBAL INSTRUCTION {{global}}".into()))
            .unwrap();
        let system_image = attach(&mut graph, system, 10, "system.png");
        let helper_image = attach(&mut graph, helper, 11, "helper.png");
        let _target_image = attach(&mut graph, target, 12, "target.png");
        let _downstream_image = attach(&mut graph, downstream, 13, "downstream.png");
        let _unrelated_image = attach(&mut graph, unrelated, 14, "unrelated.png");
        graph.add_stroke(stroke()).unwrap();
        let original = graph.clone();

        assert_eq!(
            parameters(&graph, Some(target)).unwrap(),
            vec!["guard", "helper", "product", "audience"]
        );

        let prepared = prepare(
            &graph,
            Some(target),
            &inputs(&[
                ("guard", "safety"),
                ("helper", "supporting"),
                ("product", "a summary"),
                ("audience", "readers"),
            ]),
            Access::Build,
        )
        .unwrap();

        assert_eq!(prepared.node_count, 3);
        assert_eq!(prepared.images.len(), 3);
        assert_eq!(prepared.images[0].bytes, png_bytes(10));
        assert_eq!(prepared.images[1].bytes, png_bytes(11));
        assert_eq!(prepared.images[2].bytes, png_bytes(12));
        assert_eq!(prepared.images[0].name, "system.png");
        assert_eq!(prepared.images[2].name, "target.png");

        let prompt = &prepared.prompt;
        assert!(prompt.contains("Build (workspace-authorized)"));
        assert!(prompt.contains("Execute this workflow now"));
        assert!(prompt.contains("Keep safety."));
        assert!(prompt.contains("Do supporting work."));
        assert!(prompt.contains("Produce a summary for readers."));
        assert!(prompt.contains("{{image:1}}"));
        assert!(prompt.contains("{{image:2}}"));
        assert!(prompt.contains("{{image:3}}"));
        assert!(!prompt.contains("{{image:4}}"));
        assert!(!prompt.contains("GLOBAL INSTRUCTION"));
        assert!(!prompt.contains("Downstream"));
        assert!(!prompt.contains("Unrelated"));
        assert!(!prompt.contains("Canvas drawing"));
        assert!(!prompt.contains("drawing.png"));

        let guard_pos = prompt.find("[System] Guardrails").unwrap();
        let helper_pos = prompt.find("[Function] Helper").unwrap();
        let target_pos = prompt.find("[Function] Target").unwrap();
        assert!(guard_pos < helper_pos && helper_pos < target_pos);
        let _ = (system_image, helper_image, _target_image);
        assert_eq!(graph, original, "prepare must not mutate the graph");
    }

    #[test]
    fn ask_and_build_prompts_have_distinct_read_only_and_workspace_edit_contracts() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(
                NodeKind::Function,
                "Implement X",
                "Add X to the project.",
                0.0,
                0.0,
            )
            .unwrap();

        let ask = prepare(&graph, Some(node), &BTreeMap::new(), Access::Ask).unwrap();
        let ask_prompt = &ask.prompt;
        assert!(ask_prompt.contains("Ask (read-only)"));
        assert!(ask_prompt.contains("answer or plan"));
        assert!(ask_prompt.contains("no edits"));
        assert!(ask_prompt.contains("Do not create or modify files"));
        assert!(!ask_prompt.contains("Build (workspace-authorized)"));
        assert!(!ask_prompt.contains("Execute this workflow now"));
        assert!(!ask_prompt.contains("carry out the described task directly"));
        assert!(!ask_prompt.contains("authorized to inspect and modify"));
        assert!(!ask_prompt.contains("verify your work"));

        let build = prepare(&graph, Some(node), &BTreeMap::new(), Access::Build).unwrap();
        let build_prompt = &build.prompt;
        assert!(build_prompt.contains("Build (workspace-authorized)"));
        assert!(build_prompt.contains("Execute this workflow now"));
        assert!(build_prompt.contains("carry out the described task directly in the workspace"));
        assert!(build_prompt.contains("authorized to inspect and modify the selected workspace"));
        assert!(build_prompt.contains("verify your work"));
        assert!(!build_prompt.contains("Ask (read-only)"));
        assert!(!build_prompt.contains("answer or plan"));
        assert!(!build_prompt.contains("no edits"));
        assert!(!build_prompt.contains("Do not create or modify files"));
    }

    #[test]
    fn values_are_literal_unicode_multiline_and_not_recursively_expanded() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(
                NodeKind::Function,
                "Use {{title}}",
                "Greeting: {{user}}\nNotes: {{notes}}\nLater: {{later}}\nKeep {{image:7}} literal and {{user}} again.",
                0.0,
                0.0,
            )
            .unwrap();
        let prepared = prepare(
            &graph,
            Some(node),
            &inputs(&[
                ("title", "  Ünïcode  "),
                ("user", "Zoë 🚀 {{later}} $& literal"),
                ("notes", "line one\nline two\n  indented ✓"),
                ("later", "SECOND"),
            ]),
            Access::Ask,
        )
        .unwrap();
        let prompt = &prepared.prompt;
        assert!(prompt.contains("[Function] Use   Ünïcode  "));
        assert!(prompt.contains("Greeting: Zoë 🚀 {{later}} $& literal\nNotes: line one\nline two\n  indented ✓\nLater: SECOND"));
        assert!(prompt.contains("Keep {{image:7}} literal and Zoë 🚀 {{later}} $& literal again."));
        // The placeholder inside `user`'s value must not be expanded again.
        assert_eq!(prompt.matches("SECOND").count(), 1);
        assert_eq!(prepared.node_count, 1);
    }

    #[test]
    fn missing_stale_empty_and_nul_inputs_are_rejected() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(
                NodeKind::Function,
                "Task",
                "Use {{first}} and {{second}}.",
                0.0,
                0.0,
            )
            .unwrap();

        let missing = prepare(
            &graph,
            Some(node),
            &inputs(&[("first", "one")]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(missing.contains("missing"), "{missing}");
        assert!(missing.contains("second"), "{missing}");

        let stale = prepare(
            &graph,
            Some(node),
            &inputs(&[("first", "one"), ("second", "two"), ("old", "stale")]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(
            stale.contains("unknown") || stale.contains("stale"),
            "{stale}"
        );
        assert!(stale.contains("old"), "{stale}");

        // A parameter map left over from an older signature reports both the
        // newly required name and the stale key.
        let both = prepare(
            &graph,
            Some(node),
            &inputs(&[("first", "one"), ("old", "stale")]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(both.contains("missing"), "{both}");
        assert!(both.contains("second"), "{both}");
        assert!(both.contains("stale"), "{both}");
        assert!(both.contains("old"), "{both}");

        let empty = prepare(
            &graph,
            Some(node),
            &inputs(&[("first", "one"), ("second", "  \n\t")]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(empty.contains("empty"), "{empty}");
        assert!(empty.contains("second"), "{empty}");

        let nul = prepare(
            &graph,
            Some(node),
            &inputs(&[("first", "one\0two"), ("second", "two")]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(nul.contains("NUL"), "{nul}");
        assert!(nul.contains("first"), "{nul}");

        // A workflow with no parameters rejects any stale input map entry.
        let plain = graph
            .add_node(
                NodeKind::Function,
                "Plain",
                "No parameters here.",
                50.0,
                0.0,
            )
            .unwrap();
        let stale_plain = prepare(
            &graph,
            Some(plain),
            &inputs(&[("anything", "x")]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(stale_plain.contains("anything"), "{stale_plain}");
        assert!(stale_plain.contains("accepts: none"), "{stale_plain}");
    }

    #[test]
    fn stale_incomplete_and_non_function_targets_are_rejected_safely() {
        let mut graph = Graph::new();
        let note = graph
            .add_node(NodeKind::Note, "Only a note", "Context.", 0.0, 0.0)
            .unwrap();
        let function = graph
            .add_node(NodeKind::Function, "Work", "Do the task.", 0.0, 100.0)
            .unwrap();

        let missing_id = uuid::Uuid::new_v4();
        let missing = parameters(&graph, Some(missing_id))
            .unwrap_err()
            .to_string();
        assert!(missing.contains("does not exist"), "{missing}");
        assert!(missing.contains(&missing_id.to_string()), "{missing}");

        let wrong_kind = parameters(&graph, Some(note)).unwrap_err().to_string();
        assert!(wrong_kind.contains("must be a Function"), "{wrong_kind}");
        assert!(wrong_kind.contains("Note"), "{wrong_kind}");

        // Removing a recorded target makes it stale.
        let removed = graph.remove_node(function).unwrap();
        let after_removal = prepare(&graph, Some(removed.node.id), &BTreeMap::new(), Access::Ask)
            .unwrap_err()
            .to_string();
        assert!(after_removal.contains("does not exist"), "{after_removal}");

        // Empty canvases and canvases without any Function cannot run.
        let empty_error = parameters(&Graph::new(), None).unwrap_err().to_string();
        assert!(empty_error.contains("empty graph"), "{empty_error}");
        assert!(parameters(&graph, None).is_err());
        let functionless = {
            let mut g = Graph::new();
            g.add_node(NodeKind::Note, "N", "Note body.", 0.0, 0.0)
                .unwrap();
            g
        };
        let no_function = parameters(&functionless, None).unwrap_err().to_string();
        assert!(no_function.contains("no Function nodes"), "{no_function}");

        // Incomplete target and incomplete prerequisite are reported clearly.
        let mut incomplete = Graph::new();
        let prereq = incomplete
            .add_node(NodeKind::System, "Rules", "Constraint {{x}}.", 0.0, 0.0)
            .unwrap();
        let target = incomplete
            .add_node(NodeKind::Function, "Target", "", 100.0, 0.0)
            .unwrap();
        incomplete.connect(prereq, target).unwrap();
        let body_error = prepare(
            &incomplete,
            Some(target),
            &inputs(&[("x", "one")]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(body_error.contains("empty body"), "{body_error}");
        assert!(body_error.contains(&target.to_string()), "{body_error}");

        incomplete
            .edit_node(
                target,
                crate::graph::NodeEdit {
                    body: Some("Valid body.".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        incomplete
            .edit_node(
                prereq,
                crate::graph::NodeEdit {
                    body: Some("  \n ".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let prereq_error = parameters(&incomplete, Some(target))
            .unwrap_err()
            .to_string();
        assert!(prereq_error.contains("empty body"), "{prereq_error}");

        // An incomplete unrelated node does not block a complete targeted run.
        let mut scoped = Graph::new();
        let good = scoped
            .add_node(NodeKind::Function, "Good", "Run it.", 0.0, 0.0)
            .unwrap();
        scoped
            .add_node(NodeKind::Note, "Draft", "   ", 100.0, 0.0)
            .unwrap();
        let prepared = prepare(&scoped, Some(good), &BTreeMap::new(), Access::Ask).unwrap();
        assert_eq!(prepared.node_count, 1);
        assert!(parameters(&scoped, None).is_err());
    }

    #[test]
    fn image_limit_is_enforced_without_dropping_or_sending() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(
                NodeKind::Function,
                "Many images",
                "Inspect images.",
                0.0,
                0.0,
            )
            .unwrap();
        for seed in 0..17u8 {
            attach(&mut graph, node, seed, &format!("image-{seed}.png"));
        }
        let error = prepare(&graph, Some(node), &BTreeMap::new(), Access::Ask)
            .unwrap_err()
            .to_string();
        assert!(error.contains("16"), "{error}");
        assert!(error.contains("no image was dropped or sent"), "{error}");

        // Targeted run ignores unrelated images, so it stays under the limit.
        let mut scoped = Graph::new();
        let target = scoped
            .add_node(NodeKind::Function, "Small", "One image.", 0.0, 0.0)
            .unwrap();
        let other = scoped
            .add_node(NodeKind::Note, "Heavy", "Many images.", 100.0, 0.0)
            .unwrap();
        attach(&mut scoped, target, 50, "one.png");
        for seed in 0..16u8 {
            attach(&mut scoped, other, seed, &format!("other-{seed}.png"));
        }
        let prepared = prepare(&scoped, Some(target), &BTreeMap::new(), Access::Ask).unwrap();
        assert_eq!(prepared.images.len(), 1);
        assert_eq!(prepared.images[0].bytes, png_bytes(50));
    }

    #[test]
    fn exact_prompt_bytes_match_whole_canvas_and_targeted_compatibility() {
        let json = r#"{"version":1,"nodes":[
            {"id":"00000000-0000-4000-8000-000000000001","kind":"system","title":"Rules","body":"Keep {{tone}} short.","x":0.0,"y":0.0,"image_ids":[]},
            {"id":"00000000-0000-4000-8000-000000000002","kind":"function","title":"Task {{who}}","body":"Do {{work}}.","x":0.0,"y":0.0,"image_ids":[]}
        ],"edges":[
            {"id":"10000000-0000-4000-8000-000000000001","from":"00000000-0000-4000-8000-000000000001","to":"00000000-0000-4000-8000-000000000002"}
        ],"images":[]}"#;
        let mut graph = Graph::from_json(json).unwrap();
        graph
            .set_build_instruction(Some("Canvas {{tone}}.".into()))
            .unwrap();
        let target = uuid::Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap();
        let image = attach(&mut graph, target, 1, "chart.png");
        graph.add_stroke(stroke()).unwrap();
        let values = inputs(&[("tone", "calm"), ("who", "team"), ("work", "build")]);

        let prepared = prepare(&graph, None, &values, Access::Ask).unwrap();
        assert_eq!(prepared.node_count, 2);
        assert_eq!(prepared.images.len(), 2);
        assert_eq!(prepared.images[0].bytes, png_bytes(1));
        assert_eq!(prepared.images[1].bytes, graph.drawing_png().unwrap());

        let expected_whole = format!(
            r#"# Workflow run

## Execution mode

- Mode: Ask (read-only). Inspect the workspace only as needed with read-only tools. Do not create or modify files, run commands, or change any state.
- Provide the requested result as an answer or plan in your reply, with no edits to files or workspace state.

## Scope

- Target: entire saved workflow canvas.
- Nodes: 2 (System: 1, Function: 1, Note: 0)

## Workflow instruction

Canvas calm.

## Dependency order

Entries are in stable dependency order: every prerequisite appears before its dependents.

1. [System] Rules (`00000000-0000-4000-8000-000000000001`) — no prerequisites
2. [Function] Task team (`00000000-0000-4000-8000-000000000002`) — depends on 1

## Workflow nodes

### 1. [System] Rules

- Kind: System
- Node id: `00000000-0000-4000-8000-000000000001`
- Prerequisites: none

Keep calm short.

### 2. [Function] Task team

- Kind: Function
- Node id: `00000000-0000-4000-8000-000000000002`
- Prerequisites: 1 [System] Rules

Do build.

Images for this node (real bytes are attached in order; each reference maps to the listed attachment):

- {{{{image:1}}}} — "chart.png" · PNG · 3×2 · `image_id`: `{image_id}`

## Canvas drawing

The saved canvas includes a freehand drawing, attached as {{{{image:2}}}} (real PNG bytes, file `drawing.png`). Read drawn arrows, groupings, and labels as visual guidance for the workflow nodes above. The drawing is not a node and does not change the node count.
"#,
            image_id = image.image_id
        );
        assert_eq!(prepared.prompt, expected_whole);
        assert_eq!(prepared.prompt.len(), expected_whole.len());

        let prepared_target = prepare(&graph, Some(target), &values, Access::Ask).unwrap();
        assert_eq!(prepared_target.node_count, 2);
        assert_eq!(prepared_target.images.len(), 1);
        let expected_target = format!(
            r#"# Workflow run

## Execution mode

- Mode: Ask (read-only). Inspect the workspace only as needed with read-only tools. Do not create or modify files, run commands, or change any state.
- Provide the requested result as an answer or plan in your reply, with no edits to files or workspace state.

## Scope

- Target: Function "Task team" (`00000000-0000-4000-8000-000000000002`) plus all transitive incoming prerequisites.
- Nodes: 2 (System: 1, Function: 1, Note: 0)

## Dependency order

Entries are in stable dependency order: every prerequisite appears before its dependents.

1. [System] Rules (`00000000-0000-4000-8000-000000000001`) — no prerequisites
2. [Function] Task team (`00000000-0000-4000-8000-000000000002`) — depends on 1

## Workflow nodes

### 1. [System] Rules

- Kind: System
- Node id: `00000000-0000-4000-8000-000000000001`
- Prerequisites: none

Keep calm short.

### 2. [Function] Task team

- Kind: Function
- Node id: `00000000-0000-4000-8000-000000000002`
- Prerequisites: 1 [System] Rules

Do build.

Images for this node (real bytes are attached in order; each reference maps to the listed attachment):

- {{{{image:1}}}} — "chart.png" · PNG · 3×2 · `image_id`: `{image_id}`

"#,
            image_id = image.image_id
        );
        assert_eq!(prepared_target.prompt, expected_target);
        assert_eq!(prepared_target.prompt.len(), expected_target.len());
    }

    #[test]
    fn scope_is_upstream_only_on_chain_and_diamond_and_excludes_disconnected() {
        let mut chain = Graph::new();
        let chain_nodes: Vec<NodeId> = (0..4)
            .map(|index| {
                chain
                    .add_node(
                        NodeKind::Function,
                        format!("Chain {index} {{{{c{index}}}}}"),
                        format!("Body {index} {{{{c{index}}}}}."),
                        index as f32 * 100.0,
                        0.0,
                    )
                    .unwrap()
            })
            .collect();
        chain
            .add_node(
                NodeKind::Note,
                "Disconnected {{never}}",
                "Never selected.",
                0.0,
                100.0,
            )
            .unwrap();
        for index in 0..3 {
            chain
                .connect(chain_nodes[index], chain_nodes[index + 1])
                .unwrap();
        }

        assert_eq!(
            parameters(&chain, Some(chain_nodes[2])).unwrap(),
            vec!["c0", "c1", "c2"]
        );
        let prepared = prepare(
            &chain,
            Some(chain_nodes[2]),
            &inputs(&[("c0", "0"), ("c1", "1"), ("c2", "2")]),
            Access::Ask,
        )
        .unwrap();
        assert_eq!(prepared.node_count, 3);
        assert!(prepared.prompt.contains("1. [Function] Chain 0 0"));
        assert!(prepared.prompt.contains("2. [Function] Chain 1 1"));
        assert!(prepared.prompt.contains("3. [Function] Chain 2 2"));
        assert!(!prepared.prompt.contains("Chain 3"));
        assert!(!prepared.prompt.contains("Disconnected"));
        assert!(!prepared.prompt.contains("never"));

        let root = prepare(
            &chain,
            Some(chain_nodes[0]),
            &inputs(&[("c0", "0")]),
            Access::Ask,
        )
        .unwrap();
        assert_eq!(root.node_count, 1);
        assert!(!root.prompt.contains("Chain 1"));

        assert_eq!(
            parameters(&chain, Some(chain_nodes[3])).unwrap(),
            vec!["c0", "c1", "c2", "c3"]
        );

        let mut diamond = Graph::new();
        let a = diamond
            .add_node(NodeKind::Function, "A {{a}}", "Body {{a}}.", 0.0, 0.0)
            .unwrap();
        let b = diamond
            .add_node(NodeKind::Function, "B {{b}}", "Body {{b}}.", 100.0, 0.0)
            .unwrap();
        let c = diamond
            .add_node(NodeKind::Function, "C {{c}}", "Body {{c}}.", 200.0, 0.0)
            .unwrap();
        let d = diamond
            .add_node(NodeKind::Function, "D {{d}}", "Body {{d}}.", 300.0, 0.0)
            .unwrap();
        let downstream = diamond
            .add_node(
                NodeKind::Function,
                "After {{after}}",
                "Downstream.",
                400.0,
                0.0,
            )
            .unwrap();
        let detached = diamond
            .add_node(NodeKind::Note, "Other {{other}}", "Detached.", 0.0, 100.0)
            .unwrap();
        diamond.connect(a, c).unwrap();
        diamond.connect(a, b).unwrap();
        diamond.connect(c, d).unwrap();
        diamond.connect(b, d).unwrap();
        diamond.connect(d, downstream).unwrap();
        diamond.connect(detached, downstream).unwrap();

        assert_eq!(
            parameters(&diamond, Some(d)).unwrap(),
            vec!["a", "b", "c", "d"]
        );
        let prepared = prepare(
            &diamond,
            Some(d),
            &inputs(&[("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")]),
            Access::Ask,
        )
        .unwrap();
        assert_eq!(prepared.node_count, 4);
        assert!(prepared.prompt.contains("4. [Function] D 4"));
        assert!(prepared.prompt.contains("— depends on 2, 3\n"));
        assert!(
            prepared
                .prompt
                .contains("- Prerequisites: 2 [Function] B 2; 3 [Function] C 3\n\n")
        );
        assert!(!prepared.prompt.contains("After"));
        assert!(!prepared.prompt.contains("Downstream"));
        assert!(!prepared.prompt.contains("Other"));
        assert!(!prepared.prompt.contains("Detached"));
    }

    #[test]
    fn image_count_boundary_includes_drawing_only_for_whole_canvas() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "Node", "Body.", 0.0, 0.0)
            .unwrap();
        for seed in 0..15u8 {
            attach(&mut graph, node, seed, &format!("img-{seed}.png"));
        }
        graph.add_stroke(stroke()).unwrap();

        let whole = prepare(&graph, None, &BTreeMap::new(), Access::Ask).unwrap();
        assert_eq!(whole.node_count, 1);
        assert_eq!(whole.images.len(), 16);
        assert_eq!(whole.images[15].name, "drawing.png");
        assert_eq!(whole.images[15].bytes, graph.drawing_png().unwrap());
        assert_eq!(whole.images[15].mime, "image/png");
        assert!(whole.prompt.contains("attached as {{image:16}}"));

        attach(&mut graph, node, 15, "img-15.png");

        let targeted = prepare(&graph, Some(node), &BTreeMap::new(), Access::Ask).unwrap();
        assert_eq!(targeted.images.len(), 16);
        assert_eq!(targeted.images[15].bytes, png_bytes(15));
        assert!(!targeted.prompt.contains("Canvas drawing"));
        assert!(!targeted.prompt.contains("drawing.png"));

        let error = prepare(&graph, None, &BTreeMap::new(), Access::Ask)
            .unwrap_err()
            .to_string();
        assert!(error.contains("16"), "{error}");
        assert!(error.contains("no image was dropped or sent"), "{error}");

        // Exactly 16 node images with no drawing is still allowed.
        graph.clear_strokes();
        let whole = prepare(&graph, None, &BTreeMap::new(), Access::Ask).unwrap();
        assert_eq!(whole.images.len(), 16);
        assert!(!whole.prompt.contains("Canvas drawing"));
    }

    #[test]
    fn image_budget_boundaries_match_documented_transport_limits() {
        let mut budget = ImageBudget::default();
        for index in 0..MAX_IMAGES {
            budget.add(&format!("image-{index}.png"), 1).unwrap();
        }
        assert_eq!(budget.count, MAX_IMAGES);
        assert_eq!(budget.total_bytes, MAX_IMAGES);
        let error = budget.add("seventeenth.png", 1).unwrap_err().to_string();
        assert!(error.contains("16"), "{error}");
        assert!(error.contains("no image was dropped or sent"), "{error}");

        let mut budget = ImageBudget::default();
        let empty = budget.add("empty.png", 0).unwrap_err().to_string();
        assert!(empty.contains("empty"), "{empty}");
        let mut budget = ImageBudget::default();
        budget.add("max.png", MAX_IMAGE_BYTES).unwrap();
        assert_eq!(budget.total_bytes, MAX_IMAGE_BYTES);
        let error = budget
            .add("over-per-image.png", MAX_IMAGE_BYTES + 1)
            .unwrap_err()
            .to_string();
        assert!(error.contains("20 MiB"), "{error}");

        let mut budget = ImageBudget::default();
        budget.add("a.png", MAX_IMAGE_BYTES).unwrap();
        budget.add("b.png", MAX_IMAGE_BYTES).unwrap();
        budget.add("c.png", MAX_IMAGE_BYTES).unwrap();
        budget
            .add("d.png", MAX_TOTAL_IMAGE_BYTES - 3 * MAX_IMAGE_BYTES)
            .unwrap();
        assert_eq!(budget.total_bytes, MAX_TOTAL_IMAGE_BYTES);
        let error = budget.add("over-total.png", 1).unwrap_err().to_string();
        assert!(error.contains("64 MiB"), "{error}");
        assert!(error.contains("no image was dropped or sent"), "{error}");
    }

    #[test]
    fn expanded_prompt_budget_rejects_huge_parameter_expansion() {
        let mut graph = Graph::new();
        let mut previous = None;
        for _ in 0..512 {
            let node = graph
                .add_node(
                    NodeKind::Function,
                    "Use {{x}}",
                    "Apply {{x}} to step {{x}}.",
                    0.0,
                    0.0,
                )
                .unwrap();
            if let Some(previous) = previous {
                graph.connect(previous, node).unwrap();
            }
            previous = Some(node);
        }
        let value = "a".repeat(64 * 1024);
        let error = prepare(&graph, None, &inputs(&[("x", &value)]), Access::Ask)
            .unwrap_err()
            .to_string();
        assert!(error.contains("prompt"), "{error}");
        assert!(error.contains("MiB"), "{error}");
        assert!(error.contains("limit"), "{error}");
    }

    #[test]
    fn prompt_budget_boundary_is_exact_bytes_and_rejects_one_over() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "T", "{{x}}{{x}}{{x}}", 0.0, 0.0)
            .unwrap();
        let initial = prepare(&graph, Some(node), &inputs(&[("x", "a")]), Access::Ask).unwrap();
        let base = initial.prompt.len() - 3;
        let remainder = (MAX_PROMPT_BYTES - base) % 3;
        if remainder > 0 {
            graph
                .edit_node(
                    node,
                    crate::graph::NodeEdit {
                        body: Some(format!(
                            "{}{{{{x}}}}{{{{x}}}}{{{{x}}}}",
                            "z".repeat(remainder)
                        )),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let adjusted = prepare(&graph, Some(node), &inputs(&[("x", "a")]), Access::Ask).unwrap();
        let adjusted_base = adjusted.prompt.len() - 3;
        let value_len = (MAX_PROMPT_BYTES - adjusted_base) / 3;
        let value = "a".repeat(value_len);

        let prepared = prepare(&graph, Some(node), &inputs(&[("x", &value)]), Access::Ask).unwrap();
        assert_eq!(prepared.prompt.len(), MAX_PROMPT_BYTES);

        let too_long = "a".repeat(value_len + 1);
        let error = prepare(
            &graph,
            Some(node),
            &inputs(&[("x", &too_long)]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("prompt"), "{error}");
        assert!(
            error.contains(&(MAX_PROMPT_BYTES + 3).to_string()),
            "{error}"
        );
        assert!(error.contains("MiB"), "{error}");
        assert!(error.contains("limit"), "{error}");
    }

    #[test]
    fn input_budget_boundary_is_exact_bytes_and_rejects_one_over() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "T", "{{x}}", 0.0, 0.0)
            .unwrap();
        let fixed_bytes = "T".len() + "{{x}}".len() + "x".len();
        let value_len = MAX_INPUT_BYTES - fixed_bytes;
        let value = "a".repeat(value_len);
        let prepared = prepare(&graph, Some(node), &inputs(&[("x", &value)]), Access::Ask).unwrap();
        assert!(prepared.prompt.len() < MAX_PROMPT_BYTES);

        let too_long = "a".repeat(value_len + 1);
        let error = prepare(
            &graph,
            Some(node),
            &inputs(&[("x", &too_long)]),
            Access::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("input limit"), "{error}");
        assert!(error.contains("MiB"), "{error}");
        assert!(
            error.contains(&(MAX_INPUT_BYTES + 1).to_string()),
            "{error}"
        );
    }

    #[test]
    fn literal_unicode_values_with_trailing_newline_and_braces_are_exact() {
        let mut graph = Graph::new();
        let node = graph
            .add_node(NodeKind::Function, "T {{title}}", "{{body}}", 0.0, 0.0)
            .unwrap();
        let prepared = prepare(
            &graph,
            Some(node),
            &inputs(&[("title", "Ünïcode 🚀"), ("body", "line ✓ {{title}}\n")]),
            Access::Ask,
        )
        .unwrap();
        assert_eq!(prepared.node_count, 1);
        assert!(prepared.prompt.contains("[Function] T Ünïcode 🚀\n"));
        assert!(prepared.prompt.contains("line ✓ {{title}}\n\n"));
        assert_eq!(prepared.prompt.matches("Ünïcode 🚀").count(), 3);
        assert!(!prepared.prompt.contains("line ✓ Ünïcode 🚀"));
        assert_eq!(prepared.prompt.matches("{{title}}").count(), 1);
        assert!(!prepared.prompt.contains("{{body}}"));
    }

    #[test]
    fn instruction_trailing_parameter_newline_does_not_add_blank_line() {
        let mut graph = Graph::new();
        graph
            .add_node(NodeKind::Function, "T", "Do it.", 0.0, 0.0)
            .unwrap();
        graph
            .set_build_instruction(Some("Follow {{closing}}".into()))
            .unwrap();
        for closing in ["these steps.\n", "these steps."] {
            let prepared =
                prepare(&graph, None, &inputs(&[("closing", closing)]), Access::Ask).unwrap();
            assert!(
                prepared.prompt.contains(
                    "## Workflow instruction\n\nFollow these steps.\n\n## Dependency order"
                ),
                "unexpected instruction spacing: {}",
                prepared.prompt
            );
            assert!(
                !prepared.prompt.contains(
                    "## Workflow instruction\n\nFollow these steps.\n\n\n## Dependency order"
                ),
                "expanded trailing newline must not add a blank line: {}",
                prepared.prompt
            );
        }
    }

    #[test]
    fn parameter_budgets_reject_raw_text_many_names_and_long_keys_before_collecting() {
        // Five 1 MiB bodies exceed the 4 MiB raw selected-text budget and are
        // rejected before parameter collection can allocate hundreds of
        // thousands of name strings.
        let mut oversized = Graph::new();
        for index in 0..5 {
            oversized
                .add_node(
                    NodeKind::Function,
                    format!("N{index}"),
                    "x".repeat(1024 * 1024),
                    0.0,
                    0.0,
                )
                .unwrap();
        }
        let err = parameters(&oversized, None).unwrap_err().to_string();
        assert!(err.contains("input limit"), "{err}");
        assert!(err.contains("4 MiB"), "{err}");
        let err = prepare(&oversized, None, &BTreeMap::new(), Access::Ask)
            .unwrap_err()
            .to_string();
        assert!(err.contains("input limit"), "{err}");

        // Targeted preparation only measures the upstream closure, so a small
        // target still runs when unrelated canvas text exceeds 4 MiB.
        let target = oversized
            .add_node(NodeKind::Function, "Small {{p}}", "Body {{p}}.", 0.0, 100.0)
            .unwrap();
        assert_eq!(
            parameters(&oversized, Some(target)).unwrap(),
            vec!["p".to_string()]
        );
        let prepared = prepare(
            &oversized,
            Some(target),
            &inputs(&[("p", "value {{not_a_parameter}}")]),
            Access::Ask,
        )
        .unwrap();
        assert!(prepared.prompt.contains("value {{not_a_parameter}}"));
        assert_eq!(prepared.node_count, 1);
        assert!(
            prepare(
                &oversized,
                Some(target),
                &inputs(&[("p", "value"), ("not_a_parameter", "stale")]),
                Access::Ask,
            )
            .is_err(),
            "literal value placeholders must not become parameters"
        );

        // The distinct-parameter count boundary is accepted exactly and one
        // over is rejected.
        let mut counted = Graph::new();
        let mut body = String::new();
        for index in 0..MAX_PARAMETERS {
            write!(body, "{{{{p{index}}}}}").unwrap();
        }
        let node = counted
            .add_node(NodeKind::Function, "Many", body.clone(), 0.0, 0.0)
            .unwrap();
        let names = parameters(&counted, Some(node)).unwrap();
        assert_eq!(names.len(), MAX_PARAMETERS);
        counted
            .edit_node(
                node,
                crate::graph::NodeEdit {
                    body: Some(format!("{body}{{{{p{MAX_PARAMETERS}}}}}")),
                    ..Default::default()
                },
            )
            .unwrap();
        let err = parameters(&counted, Some(node)).unwrap_err().to_string();
        assert!(err.contains("distinct parameters"), "{err}");
        assert!(err.contains(&MAX_PARAMETERS.to_string()), "{err}");
        assert!(
            prepare(&counted, Some(node), &BTreeMap::new(), Access::Ask).is_err(),
            "prepare must enforce the same parameter count cap"
        );

        // Parameter-name byte length is capped at the exact boundary, and a
        // very long single key is rejected without allocating it as a String.
        let mut keys = Graph::new();
        let ok_name = "k".repeat(MAX_PARAMETER_NAME_BYTES);
        let node = keys
            .add_node(
                NodeKind::Function,
                "Key",
                format!("{{{{{ok_name}}}}}"),
                0.0,
                0.0,
            )
            .unwrap();
        assert_eq!(
            parameters(&keys, Some(node)).unwrap(),
            vec![ok_name.clone()]
        );
        let over_name = "k".repeat(MAX_PARAMETER_NAME_BYTES + 1);
        keys.edit_node(
            node,
            crate::graph::NodeEdit {
                body: Some(format!("{{{{{over_name}}}}}")),
                ..Default::default()
            },
        )
        .unwrap();
        let err = parameters(&keys, Some(node)).unwrap_err().to_string();
        assert!(err.contains("parameter name limit"), "{err}");
        let huge_name = "h".repeat(500_000);
        keys.edit_node(
            node,
            crate::graph::NodeEdit {
                body: Some(format!("{{{{{huge_name}}}}}")),
                ..Default::default()
            },
        )
        .unwrap();
        let err = parameters(&keys, Some(node)).unwrap_err().to_string();
        assert!(err.contains("parameter name limit"), "{err}");
        assert!(!err.contains(&huge_name));
    }
}
