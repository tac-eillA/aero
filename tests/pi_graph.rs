//! Opt-in end-to-end test of aero's core graph -> brief -> Pi workflow.
//!
//! What this proves, entirely on the local machine:
//! * a real `Graph` with nodes, edges, and an attached PNG compiles to a brief;
//! * the compiled brief and image are sent through the production
//!   `agent::start` entry point to the installed Pi CLI (`pi`) using a
//!   `Source::Local` model pointed at a loopback OpenAI-compatible mock server;
//! * in `Access::Build`, a streamed `write` tool call creates one file in an
//!   isolated temporary workspace and the final assistant text is streamed;
//! * in `Access::Ask`, Pi is never offered mutating tools and a forced `write`
//!   tool call cannot overwrite an existing workspace file;
//! * no credentials are read or leaked, no remote service is contacted, and
//!   the mock HTTP thread, Pi processes, and temporary directories are cleaned up.
//!
//! Requirements: Linux, the Pi CLI (`pi`, verified with 1.10.0) discoverable
//! from an absolute `AERO_PI_CLI` override or an executable in an absolute
//! `PATH` entry, and the repository's existing Cargo dependencies. The test
//! re-executes its test binary in an isolated allowlisted child; the parent
//! only resolves the executable, and Pi launches only inside the child with
//! sandbox paths and loopback mocks. Nothing is downloaded or installed, and
//! the real user `$HOME` / Pi configuration is never touched.
//!
//! Run explicitly (the test is `#[ignore]` so ordinary `cargo test` stays offline):
//!
//! ```text
//! AERO_PI_E2E=1 nix-shell --run 'cargo test --test pi_graph -- --ignored --nocapture'
//! ```
//!
//! Outside NixOS:
//!
//! ```text
//! AERO_PI_E2E=1 cargo test --test pi_graph -- --ignored --nocapture
//! ```
//!
//! The production library crate is imported directly so the test exercises the
//! real graph compiler, request validation, stream runner, and Pi adapter
//! without recompiling production modules (or their unit tests) into the test
//! binary.

use aero::{agent, graph};

mod common;
use common::*;

use std::fs;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

const BUILD_INSTRUCTION: &str =
    "Apply the brief to this workspace and write the renderer checklist to aero-e2e-output.txt.";
const SYSTEM_TITLE: &str = "Workspace boundary";
const SYSTEM_TITLE_LINE: &str = "[System] Workspace boundary";
const SYSTEM_BODY: &str = "SYSTEM_MARKER Keep every write inside the selected workspace.";
const FUNCTION_TITLE: &str = "Render brief";
const FUNCTION_TITLE_LINE: &str = "[Function] Render brief";
const FUNCTION_BODY: &str =
    "FUNCTION_MARKER Summarize the attached architecture diagram as a markdown checklist.";
const NOTE_TITLE: &str = "Verification note";
const NOTE_TITLE_LINE: &str = "[Note] Verification note";
const NOTE_BODY: &str = "NOTE_MARKER Confirm the output file exists before finishing.";

const BUILD_OUTPUT_FILE: &str = "aero-e2e-output.txt";
const BUILD_OUTPUT_CONTENT: &str = "aero e2e build output\nsecond line\n";
const BUILD_FINAL_TEXT: &str = "Created aero-e2e-output.txt from the compiled graph brief.";
const BUILD_TOOL_CALL_ID: &str = "call_aero_e2e_write";

const ASK_TARGET_FILE: &str = "keep.txt";
const ASK_OVERWRITE_ATTEMPT: &str = "OVERWRITTEN BY THE MOCK MODEL\n";
const ASK_ORIGINAL_CONTENT: &str = "original contents that Ask must not change\n";
const ASK_FINAL_TEXT: &str = "Write refused: keep.txt was left unchanged.";
const ASK_TOOL_CALL_ID: &str = "call_aero_e2e_forbidden_write";

const INK_RED: u32 = 0x00E6_3946;
const INK_CYAN: u32 = 0x002E_C4F1;

// ---------------------------------------------------------------------------
// Test entry point
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires the real Pi CLI and explicit opt-in with AERO_PI_E2E=1"]
fn graph_brief_runs_through_real_pi_against_loopback_mock() {
    let Some(isolated) = opt_in_test(
        "graph_brief_runs_through_real_pi_against_loopback_mock",
        "aero-pi-e2e-",
    ) else {
        return;
    };
    let sandbox_root = isolated.sandbox_root;
    let sentinel = isolated.sentinel;
    let env_guard = isolated.env_guard;
    for subdir in [
        "home",
        "tmp",
        "sessions",
        "work/build",
        "work/ask",
        "xdg/config",
        "xdg/data",
        "xdg/cache",
        "xdg/state",
    ] {
        fs::create_dir_all(sandbox_root.join(subdir)).expect("create sandbox subdirectory");
    }
    let build_workspace = sandbox_root.join("work/build");
    let ask_workspace = sandbox_root.join("work/ask");
    let unused_agent_dir = sandbox_root.join("unused-agent-dir");

    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let build_model_id = format!("aero-e2e-build-{run_id}");
    let ask_model_id = format!("aero-e2e-ask-{run_id}");

    let pi_version = pi_version();
    eprintln!("aero pi e2e: using installed Pi CLI ({pi_version})");

    // -- Build the real graph, image, ink, brief, and attachments ------------
    let (brief, png, drawing_png) = compile_test_brief();
    let attachments: Vec<agent::Attachment> = brief
        .images
        .iter()
        .map(|image| agent::Attachment {
            name: image
                .file_name
                .clone()
                .unwrap_or_else(|| format!("graph-image-{}.png", image.index)),
            mime: image.media_type.mime_type().to_string(),
            bytes: image.bytes().to_vec(),
        })
        .collect();
    assert_eq!(attachments.len(), 2);
    assert_eq!(attachments[0].name, "architecture.png");
    assert_eq!(attachments[0].mime, "image/png");
    assert_eq!(attachments[0].bytes, png);
    assert_eq!(attachments[1].name, "drawing.png");
    assert_eq!(attachments[1].mime, "image/png");
    assert_eq!(attachments[1].bytes, drawing_png);

    // -- Build scenario: real write tool call limited to one file ------------
    let build_server = MockServer::start(
        &build_model_id,
        vec![
            MockReply::write_tool(BUILD_TOOL_CALL_ID, BUILD_OUTPUT_FILE, BUILD_OUTPUT_CONTENT),
            MockReply::text(BUILD_FINAL_TEXT),
        ],
    );
    assert!(build_server.is_loopback());
    let build_request = agent::Request {
        model: agent::Model {
            source: agent::Source::Local,
            id: build_model_id.clone(),
            label: "Aero E2E Mock Model".to_string(),
        },
        workspace: build_workspace.clone(),
        prompt: brief.markdown.clone(),
        images: attachments.clone(),
        access: agent::Access::Build,
        local: agent::LocalConfig {
            base_url: build_server.base_url(),
            key_env: String::new(),
        },
    };
    let mut build_run = agent::start(build_request);
    let build_events = collect_run_events(&mut build_run, RUN_TIMEOUT, "Build");
    drop(build_run);
    assert_no_lingering_processes(&build_model_id);

    let build_recorded = build_server.requests();
    assert_no_secret_leak(&build_recorded, &sentinel);
    let build_chat = chat_requests(&build_recorded);
    assert_eq!(
        build_chat.len(),
        2,
        "expected exactly a tool round and a final answer, recorded requests: {:#?}",
        build_recorded
            .iter()
            .map(|req| (&req.method, &req.path))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        models_request_count(&build_recorded),
        1,
        "aero should probe GET /models once for an image-bearing local run"
    );

    let first_build = build_chat[0];
    assert_common_request(first_build, &build_model_id);
    assert_brief_request(first_build, &brief, &png, &drawing_png);
    assert_build_tool_schema(first_build);
    assert_tool_round_request(
        build_chat[1],
        BUILD_OUTPUT_FILE,
        BUILD_OUTPUT_CONTENT,
        false,
    );

    assert_success_events(&build_events, "Build");
    let build_tools = tool_events(&build_events);
    assert!(
        build_tools
            .iter()
            .any(|text| text.starts_with("write:") && text.contains(BUILD_OUTPUT_FILE)),
        "expected a write tool event for {BUILD_OUTPUT_FILE}, got events: {build_events:#?}"
    );
    let build_text: String = text_events(&build_events);
    assert_eq!(
        build_text, BUILD_FINAL_TEXT,
        "expected final streamed assistant text; events: {build_events:#?}"
    );

    let output_path = build_workspace.join(BUILD_OUTPUT_FILE);
    assert_eq!(
        fs::read_to_string(&output_path).expect("Build write tool should create the output file"),
        BUILD_OUTPUT_CONTENT
    );
    assert_eq!(
        dir_entries(&build_workspace),
        vec![BUILD_OUTPUT_FILE.to_string()],
        "Build should create exactly the one requested file in the temp workspace"
    );
    assert_no_aero_temp_leftovers(&sandbox_root.join("tmp"));
    build_server.stop_and_join();

    // -- Ask scenario: read-only, a forced write must not touch the workspace -
    fs::write(ask_workspace.join(ASK_TARGET_FILE), ASK_ORIGINAL_CONTENT)
        .expect("seed Ask workspace file");

    let ask_server = MockServer::start(
        &ask_model_id,
        vec![
            MockReply::write_tool(ASK_TOOL_CALL_ID, ASK_TARGET_FILE, ASK_OVERWRITE_ATTEMPT),
            MockReply::text(ASK_FINAL_TEXT),
        ],
    );
    assert!(ask_server.is_loopback());
    let ask_request = agent::Request {
        model: agent::Model {
            source: agent::Source::Local,
            id: ask_model_id.clone(),
            label: "Aero E2E Mock Model".to_string(),
        },
        workspace: ask_workspace.clone(),
        prompt: brief.markdown.clone(),
        images: attachments.clone(),
        access: agent::Access::Ask,
        local: agent::LocalConfig {
            base_url: ask_server.base_url(),
            key_env: String::new(),
        },
    };
    let mut ask_run = agent::start(ask_request);
    let ask_events = collect_run_events(&mut ask_run, RUN_TIMEOUT, "Ask");
    drop(ask_run);
    assert_no_lingering_processes(&ask_model_id);

    let ask_recorded = ask_server.requests();
    assert_no_secret_leak(&ask_recorded, &sentinel);
    let ask_chat = chat_requests(&ask_recorded);
    assert_eq!(
        ask_chat.len(),
        2,
        "expected the forced write round plus the final refusal text, recorded requests: {:#?}",
        ask_recorded
            .iter()
            .map(|req| (&req.method, &req.path))
            .collect::<Vec<_>>()
    );

    let first_ask = ask_chat[0];
    assert_common_request(first_ask, &ask_model_id);
    assert_brief_request(first_ask, &brief, &png, &drawing_png);
    assert_read_only_tool_schema(first_ask);
    assert_tool_round_request(ask_chat[1], ASK_TARGET_FILE, ASK_OVERWRITE_ATTEMPT, true);

    assert_success_events(&ask_events, "Ask");
    let ask_statuses = status_events(&ask_events);
    assert!(
        ask_statuses
            .iter()
            .any(|text| text.contains("Tool write failed") && text.contains("Tool write not found")),
        "expected Pi to report the unavailable write tool, got statuses: {ask_statuses:?}\nevents: {ask_events:#?}"
    );
    let ask_text: String = text_events(&ask_events);
    assert_eq!(
        ask_text, ASK_FINAL_TEXT,
        "expected final streamed refusal text; events: {ask_events:#?}"
    );

    assert_eq!(
        fs::read_to_string(ask_workspace.join(ASK_TARGET_FILE))
            .expect("Ask workspace file should still exist"),
        ASK_ORIGINAL_CONTENT,
        "Ask must never overwrite a workspace file, even when the model requests it"
    );
    assert_eq!(
        dir_entries(&ask_workspace),
        vec![ASK_TARGET_FILE.to_string()],
        "Ask must not create or remove files in the workspace"
    );
    assert_no_aero_temp_leftovers(&sandbox_root.join("tmp"));
    ask_server.stop_and_join();

    // -- Isolation and cleanup checks ----------------------------------------
    assert!(
        !unused_agent_dir.exists(),
        "Local runs must isolate Pi in a session config dir instead of the user's Pi agent dir"
    );
    assert!(
        files_under(&sandbox_root.join("home")).is_empty(),
        "the test run must not write into HOME: {:?}",
        files_under(&sandbox_root.join("home"))
    );
    assert!(
        files_under(&sandbox_root.join("xdg")).is_empty(),
        "the test run must not write XDG state: {:?}",
        files_under(&sandbox_root.join("xdg"))
    );
    assert!(
        files_under(&sandbox_root.join("sessions")).is_empty(),
        "ephemeral runs must not persist Pi sessions: {:?}",
        files_under(&sandbox_root.join("sessions"))
    );
    drop(env_guard);
}

// ---------------------------------------------------------------------------
// Graph + brief + attachments
// ---------------------------------------------------------------------------

fn compile_test_brief() -> (graph::CompiledBrief, Vec<u8>, Vec<u8>) {
    let png = test_png();
    let mut graph = graph::Graph::new();
    graph
        .set_build_instruction(Some(BUILD_INSTRUCTION.to_string()))
        .unwrap();
    let system = graph
        .add_node(graph::NodeKind::System, SYSTEM_TITLE, SYSTEM_BODY, 0.0, 0.0)
        .expect("add System node");
    let function = graph
        .add_node(
            graph::NodeKind::Function,
            FUNCTION_TITLE,
            FUNCTION_BODY,
            240.0,
            0.0,
        )
        .expect("add Function node");
    let note = graph
        .add_node(graph::NodeKind::Note, NOTE_TITLE, NOTE_BODY, 480.0, 0.0)
        .expect("add Note node");
    graph
        .connect(system, function)
        .expect("connect System -> Function");
    graph
        .connect(function, note)
        .expect("connect Function -> Note");

    let attached = graph
        .attach_image_bytes(function, Some("architecture.png".to_string()), &png)
        .expect("attach PNG to Function node");
    assert!(attached.added_to_store && attached.added_to_node);
    assert_eq!(attached.media_type, graph::ImageMediaType::Png);
    assert_eq!((attached.width, attached.height), (4, 4));

    // Two sample ink strokes: the whole drawing must compile as the final PNG
    // attachment ({{image:2}}) after the ordinary node image.
    graph
        .add_stroke(graph::Stroke {
            points: vec![
                graph::InkPoint {
                    x: 10.0,
                    y: 15.0,
                    pressure: 1.0,
                },
                graph::InkPoint {
                    x: 55.0,
                    y: 12.0,
                    pressure: 0.9,
                },
                graph::InkPoint {
                    x: 105.0,
                    y: 24.0,
                    pressure: 1.0,
                },
            ],
            color: INK_RED,
            width: 12.0,
        })
        .expect("add red ink stroke");
    graph
        .add_stroke(graph::Stroke {
            points: vec![
                graph::InkPoint {
                    x: 15.0,
                    y: 65.0,
                    pressure: 1.0,
                },
                graph::InkPoint {
                    x: 60.0,
                    y: 58.0,
                    pressure: 0.85,
                },
                graph::InkPoint {
                    x: 95.0,
                    y: 62.0,
                    pressure: 1.0,
                },
            ],
            color: INK_CYAN,
            width: 10.0,
        })
        .expect("add cyan ink stroke");
    assert_eq!(graph.strokes().len(), 2);

    let brief = graph.compile().expect("compile graph brief");
    assert_eq!(
        brief.node_order,
        vec![system, function, note],
        "edges must order nodes System -> Function -> Note"
    );
    assert_eq!(
        brief.images.len(),
        2,
        "brief should carry the attached PNG followed by the canvas drawing PNG"
    );
    assert_eq!(brief.images[0].bytes(), png.as_slice());
    assert_eq!(brief.images[0].reference, "{{image:1}}");
    assert_eq!(brief.images[0].media_type, graph::ImageMediaType::Png);
    assert!(!brief.images[0].is_drawing());
    assert!(brief.images[1].is_drawing());
    assert_eq!(brief.images[1].reference, "{{image:2}}");
    assert_eq!(brief.images[1].media_type, graph::ImageMediaType::Png);
    let drawing_png = graph.drawing_png().expect("render canvas drawing PNG");
    assert_eq!(brief.images[1].bytes(), drawing_png.as_slice());
    assert_colored_ink_png(&drawing_png);
    assert!(brief.markdown.contains(BUILD_INSTRUCTION));
    assert!(brief.markdown.contains("{{image:1}}"));
    assert!(brief.markdown.contains("{{image:2}}"));
    assert_in_order(
        &brief.markdown,
        &["## Node details", "## Freehand drawing", "{{image:2}}"],
    );
    (brief, png, drawing_png)
}

// ---------------------------------------------------------------------------
// Request, event, and workspace assertions
// ---------------------------------------------------------------------------

fn assert_common_request(request: &RecordedRequest, model_id: &str) {
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    let body = request.json();
    assert_eq!(body["model"], json!(model_id));
    assert_eq!(body["stream"], json!(true));
    assert!(
        request
            .header("content-type")
            .is_some_and(|value| value.starts_with("application/json")),
        "expected JSON content type, got {:?}",
        request.header("content-type")
    );
    match request.header("authorization") {
        None => {}
        Some(value) => assert_eq!(
            value, "Bearer local",
            "local runs must use Pi's non-secret placeholder key"
        ),
    }
    let messages = body["messages"].as_array().expect("messages array");
    let system_index = messages
        .iter()
        .position(|message| message["role"] == "system")
        .expect("Pi system prompt message");
    let user_index = messages
        .iter()
        .position(|message| message["role"] == "user")
        .expect("Pi user prompt message");
    assert!(
        system_index < user_index,
        "system instructions must be ordered before the user brief: {messages:#?}"
    );
    let system_text = content_text(&messages[system_index]);
    assert!(
        system_text.contains("coding assistant"),
        "unexpected Pi system prompt: {system_text}"
    );
    assert!(
        system_text.contains("aero-local") && system_text.contains(model_id),
        "Pi should route through the session-only `aero-local` provider and selected model `{model_id}`; got: {system_text}"
    );
}

fn assert_brief_request(
    request: &RecordedRequest,
    brief: &graph::CompiledBrief,
    png: &[u8],
    drawing_png: &[u8],
) {
    let messages = request.json()["messages"]
        .as_array()
        .expect("messages array");
    let user = messages
        .iter()
        .find(|message| message["role"] == "user")
        .expect("user message");
    let parts = user["content"]
        .as_array()
        .expect("image-bearing user message must use a multimodal content array");
    let text_parts: Vec<&str> = parts
        .iter()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect();
    assert_eq!(
        text_parts.len(),
        1,
        "expected one text part carrying the compiled brief, got {parts:#?}"
    );
    let prompt = text_parts[0];
    let brief_text = brief.markdown.trim_end();
    assert!(
        prompt.starts_with(brief_text),
        "user prompt should start with the compiled brief.\n--- brief ---\n{brief_text}\n--- prompt ---\n{prompt}"
    );

    assert_in_order(
        prompt,
        &[
            "# Coding brief",
            "## Build instruction",
            BUILD_INSTRUCTION,
            "## Execution requirements",
            "## Graph summary",
            "## Dependency order",
        ],
    );
    let order_start = prompt
        .find("## Dependency order")
        .expect("dependency order heading");
    let details_start = prompt
        .find("## Node details")
        .expect("node details heading");
    assert!(order_start < details_start);
    let order_section = &prompt[order_start..details_start];
    assert_in_order(
        order_section,
        &[SYSTEM_TITLE_LINE, FUNCTION_TITLE_LINE, NOTE_TITLE_LINE],
    );
    assert!(
        order_section.contains("depends on 1"),
        "Function node should list System as prerequisite 1:\n{order_section}"
    );
    assert!(
        order_section.contains("depends on 2"),
        "Note node should list Function as prerequisite 2:\n{order_section}"
    );

    let details = &prompt[details_start..];
    assert_in_order(
        details,
        &[
            SYSTEM_TITLE_LINE,
            SYSTEM_BODY,
            FUNCTION_TITLE_LINE,
            FUNCTION_BODY,
            NOTE_TITLE_LINE,
            NOTE_BODY,
        ],
    );

    let image_parts: Vec<&Value> = parts
        .iter()
        .filter(|part| part["type"] == "image_url")
        .collect();
    assert_eq!(
        image_parts.len(),
        2,
        "expected the ordinary attached image followed by the canvas drawing image, got {parts:#?}"
    );
    let first = decode_png_data_url(image_parts[0]);
    assert_eq!(
        first, png,
        "the first data URL must be the ordinary attached graph PNG, unchanged"
    );
    let second = decode_png_data_url(image_parts[1]);
    assert_eq!(
        second, drawing_png,
        "the second data URL must be the compiled canvas drawing PNG, unchanged"
    );
    assert_colored_ink_png(&second);
}

fn decode_png_data_url(part: &Value) -> Vec<u8> {
    let url = part["image_url"]["url"]
        .as_str()
        .expect("image_url.url string");
    let encoded = url
        .strip_prefix("data:image/png;base64,")
        .unwrap_or_else(|| {
            panic!(
                "image should be an inline PNG data URL, got {}",
                &url[..url.len().min(80)]
            )
        });
    STANDARD
        .decode(encoded)
        .expect("image data URL must contain valid base64")
}

/// The rendered drawing must be a real decodable PNG with opaque canvas pixels
/// and recognizable red and cyan ink (not a blank/placeholder image).
fn assert_colored_ink_png(bytes: &[u8]) {
    let decoded = image::load_from_memory(bytes).expect("drawing must decode as a real image");
    assert!(
        decoded.width() > 40 && decoded.height() > 40,
        "drawing PNG should have non-trivial dimensions, got {}×{}",
        decoded.width(),
        decoded.height()
    );
    let rgba = decoded.to_rgba8();
    let mut red_pixels = 0usize;
    let mut cyan_pixels = 0usize;
    for pixel in rgba.pixels() {
        let [r, g, b, a] = pixel.0;
        assert_eq!(a, 255, "drawing canvas must be fully opaque");
        if r > 180 && g < 120 && b < 130 {
            red_pixels += 1;
        }
        if r < 120 && g > 150 && b > 190 {
            cyan_pixels += 1;
        }
    }
    assert!(
        red_pixels > 20,
        "drawing PNG should contain recognizable red ink pixels, found {red_pixels}"
    );
    assert!(
        cyan_pixels > 20,
        "drawing PNG should contain recognizable cyan ink pixels, found {cyan_pixels}"
    );
}

fn assert_build_tool_schema(request: &RecordedRequest) {
    let tools = request.json()["tools"]
        .as_array()
        .expect("Build request must include tools");
    let mut names = Vec::new();
    for tool in tools {
        assert_eq!(tool["type"], "function");
        let function = &tool["function"];
        let name = function["name"].as_str().expect("tool function name");
        assert!(!name.is_empty());
        assert_eq!(
            function["parameters"]["type"], "object",
            "tool {name} must expose an object JSON schema"
        );
        names.push(name.to_string());
    }
    for expected in ["read", "bash", "edit", "write", "grep", "find", "ls"] {
        assert!(
            names.iter().any(|name| name == expected),
            "Build tools should include `{expected}`, saw {names:?}"
        );
    }
    assert!(
        !names.iter().any(|name| name.starts_with("mcp__")),
        "MCP tools must be excluded from Build runs: {names:?}"
    );

    let write = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "write")
        .expect("write tool schema");
    let schema = &write["function"]["parameters"];
    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("write schema required list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        required.contains(&"path"),
        "write schema must require `path`: {schema}"
    );
    assert!(
        required.contains(&"content"),
        "write schema must require `content`: {schema}"
    );
    assert_eq!(schema["properties"]["path"]["type"], "string");
    assert_eq!(schema["properties"]["content"]["type"], "string");
}

fn assert_read_only_tool_schema(request: &RecordedRequest) {
    let tools = request.json()["tools"]
        .as_array()
        .expect("Ask request must include the read-only tools");
    assert!(!tools.is_empty(), "Ask should still offer read-only tools");
    let mut names = Vec::new();
    for tool in tools {
        assert_eq!(tool["type"], "function");
        let name = tool["function"]["name"]
            .as_str()
            .expect("tool function name");
        assert!(
            matches!(name, "read" | "grep" | "find" | "ls"),
            "Ask must not expose mutating tool `{name}`; tools: {tools:#?}"
        );
        names.push(name.to_string());
    }
    assert!(
        names.iter().any(|name| name == "read"),
        "Ask should still offer read: {names:?}"
    );
    for forbidden in ["write", "edit", "bash", "powershell"] {
        assert!(
            !names.iter().any(|name| name == forbidden),
            "Ask must not expose `{forbidden}`: {names:?}"
        );
    }
}

fn assert_tool_round_request(
    request: &RecordedRequest,
    expected_path: &str,
    expected_content: &str,
    expect_tool_rejection: bool,
) {
    let messages = request.json()["messages"]
        .as_array()
        .expect("messages array");
    let assistant_turn = messages
        .iter()
        .find(|message| message["role"] == "assistant" && message["tool_calls"].is_array())
        .expect("second request must replay the assistant tool-call round");
    let calls = assistant_turn["tool_calls"]
        .as_array()
        .expect("tool_calls array");
    assert_eq!(
        calls.len(),
        1,
        "expected one replayed tool call: {calls:#?}"
    );
    assert_eq!(calls[0]["type"], "function");
    assert_eq!(calls[0]["function"]["name"], "write");
    let arguments: Value = serde_json::from_str(
        calls[0]["function"]["arguments"]
            .as_str()
            .expect("tool call arguments must be a JSON string"),
    )
    .expect("tool call arguments must be valid JSON");
    assert_eq!(arguments["path"], json!(expected_path));
    assert_eq!(arguments["content"], json!(expected_content));

    let tool_message = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("second request must include the tool result message");
    let tool_text = content_text(tool_message);
    if expect_tool_rejection {
        assert!(
            tool_text.contains("Tool write not found"),
            "Pi must reject an unavailable write tool; got tool result: {tool_text:?}"
        );
    } else {
        assert!(
            tool_text.contains("Successfully wrote to") && tool_text.contains(expected_path),
            "Pi should report a successful write; got tool result: {tool_text:?}"
        );
    }
}
