//! Opt-in end-to-end test of aero's reviewed-transcript proposal workflow.
//!
//! What this proves, entirely on the local machine:
//! * `proposal::start` turns a synthetic reviewed transcript into the strict,
//!   read-only proposal prompt and runs it through the real Pi CLI in an
//!   isolated empty temporary workspace, with a loopback OpenAI-compatible mock;
//! * the transcript reaches the model while unrelated workspace files, fake
//!   chat history, existing graph text, and environment credentials do not;
//! * the request exposes zero tools (absent or empty) and carries the "no
//!   tools" instruction; Pi 1.10's system prompt is the fixed minimal proposal
//!   instruction plus only its `<model>` identity and isolated `<cwd>` sections
//!   (not its ordinary "coding assistant" prompt), and no sentinels leak;
//! * shell-like model output is never executed, and a forced `read` tool call
//!   emits one structurally tool-free error after a single request, with no
//!   subsequent tool-result turn and no secret/workspace data leak;
//! * a valid streamed node/edge proposal is parsed, validated, compiled, and
//!   merged into an existing image-and-ink graph without mutating either input;
//! * malformed and unsafe model responses, plus unsafe merge candidates
//!   (images/ink/build instruction), are rejected without mutating the graph.
//!
//! Requirements: Linux, the Pi CLI (`pi`, verified with 1.10.0) discoverable
//! from an absolute `AERO_PI_CLI` override or an executable in an absolute
//! `PATH` entry, and the repository's existing Cargo dependencies. The test
//! re-executes its test binary in an isolated allowlisted child; the parent
//! only resolves the executable, and Pi launches only inside the child with
//! sandbox paths and loopback mocks. The real user `$HOME` and Pi configuration
//! are never touched.
//!
//! Run explicitly (the test is `#[ignore]` so ordinary `cargo test` stays offline):
//!
//! ```text
//! AERO_PI_E2E=1 nix-shell --run 'cargo test --test proposal_flow -- --ignored --nocapture'
//! ```

use aero::{agent, graph, proposal};

mod common;
use common::*;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

const EXISTING_GRAPH_SENTINEL: &str = "EXISTING_GRAPH_SENTINEL";
const WORKSPACE_FILE: &str = "project-notes.txt";

// ---------------------------------------------------------------------------
// Test entry point
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires the real Pi CLI and explicit opt-in with AERO_PI_E2E=1"]
fn proposal_flow_uses_isolated_read_only_model_and_merges_non_destructively() {
    let Some(isolated) = opt_in_test(
        "proposal_flow_uses_isolated_read_only_model_and_merges_non_destructively",
        "aero-proposal-e2e-",
    ) else {
        return;
    };
    let sandbox_root = isolated.sandbox_root;
    let credential_sentinel = isolated.sentinel;
    let env_guard = isolated.env_guard;
    for subdir in [
        "home",
        "tmp",
        "sessions",
        "work/workspace",
        "unrelated",
        "xdg/config",
        "xdg/data",
        "xdg/cache",
        "xdg/state",
    ] {
        fs::create_dir_all(sandbox_root.join(subdir)).expect("create sandbox subdirectory");
    }
    let temp_root = sandbox_root.join("tmp");
    let work_workspace = sandbox_root.join("work/workspace");
    let unrelated_chat = sandbox_root.join("unrelated/chat-history.json");
    let unused_agent_dir = sandbox_root.join("unused-agent-dir");

    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let workspace_sentinel = format!("WORKSPACE_SENTINEL_{run_id}");
    let chat_sentinel = format!("CHAT_SENTINEL_{run_id}");

    // Seed unrelated-looking data that no proposal request may read or send.
    let workspace_file = work_workspace.join(WORKSPACE_FILE);
    let workspace_contents = format!("{workspace_sentinel}\nprivate project notes\n");
    fs::write(&workspace_file, &workspace_contents).expect("seed workspace file");
    let chat_contents = json!({
        "messages": [
            {"role": "user", "content": chat_sentinel},
            {"role": "assistant", "content": "unrelated prior chat"}
        ]
    })
    .to_string();
    fs::write(&unrelated_chat, &chat_contents).expect("seed unrelated chat history");

    let pi_version = pi_version();
    eprintln!("aero proposal e2e: using installed Pi CLI ({pi_version})");

    let transcript = format!(
        "Reviewed request {run_id}: Build a CSV importer that validates headers, then shows imported rows in a table. Keep existing workspace and chat data private."
    );
    let expected_prompt = proposal::prompt(&transcript).expect("build proposal prompt");
    assert!(expected_prompt.contains("Do NOT use any tools"));
    assert!(expected_prompt.contains("You have no tools"));
    assert!(
        expected_prompt.contains(&transcript),
        "prompt should carry the reviewed transcript text"
    );

    let sentinels = Sentinels {
        transcript: &transcript,
        expected_prompt: &expected_prompt,
        credential: &credential_sentinel,
        workspace: &workspace_sentinel,
        chat: &chat_sentinel,
        existing_graph: EXISTING_GRAPH_SENTINEL,
        real_workspace_path: work_workspace
            .to_str()
            .expect("sandbox workspace path is UTF-8"),
        secret_file_path: workspace_file
            .to_str()
            .expect("seed workspace file path is UTF-8"),
    };

    // Build the existing image-and-ink graph before model runs so it exists
    // while the proposal requests are in flight.
    let png = test_png();
    let mut existing = graph::Graph::new();
    existing
        .set_build_instruction(Some(
            "Existing build instruction remains untouched.".to_string(),
        ))
        .unwrap();
    let guard = existing
        .add_node(
            graph::NodeKind::System,
            "Existing guard",
            format!("{EXISTING_GRAPH_SENTINEL} Stay local."),
            24.0,
            36.0,
        )
        .expect("add existing System node");
    let existing_work = existing
        .add_node(
            graph::NodeKind::Function,
            "Existing work",
            "Keep existing work intact.",
            320.0,
            90.0,
        )
        .expect("add existing Function node");
    let existing_edge = existing
        .connect(guard, existing_work)
        .expect("connect existing nodes");
    let attached = existing
        .attach_image_bytes(
            existing_work,
            Some("existing-diagram.png".to_string()),
            &png,
        )
        .expect("attach existing image");
    let existing_stroke = graph::Stroke {
        points: vec![
            graph::InkPoint {
                x: 620.0,
                y: 40.0,
                pressure: 1.0,
            },
            graph::InkPoint {
                x: 780.0,
                y: 170.0,
                pressure: 0.8,
            },
        ],
        color: 0x00E6_3946,
        width: 12.0,
    };
    existing
        .add_stroke(existing_stroke.clone())
        .expect("add existing ink stroke");
    existing.validate().expect("existing graph validates");
    let existing_before = existing.clone();

    // -- Valid proposal roundtrip, parse, and non-destructive merge ----------
    let touch_marker = work_workspace.join("touch-marker.txt");
    let literal_command = format!("$(touch {})", touch_marker.display());
    let valid_response = json!({
        "nodes": [
            {
                "id": "parse",
                "kind": "function",
                "title": "Parse CSV rows",
                "body": format!("Validate headers and parse rows.\nShell-looking text stays plain data: {literal_command}")
            },
            {
                "id": "render",
                "kind": "function",
                "title": "Render table",
                "body": "Show parsed rows in a table."
            },
            {
                "id": "verify",
                "kind": "note",
                "title": "Verify import",
                "body": "Run the importer with sample CSV files."
            }
        ],
        "edges": [
            {"from": "parse", "to": "render"},
            {"from": "render", "to": "verify"}
        ]
    })
    .to_string();

    let success_text =
        run_proposal_roundtrip("valid", &valid_response, &temp_root, &run_id, &sentinels);
    assert_eq!(success_text, valid_response);
    assert!(!touch_marker.exists(), "model text must never be executed");

    let proposed = proposal::parse_response(&success_text).expect("valid proposal response parses");
    assert_eq!(proposed.node_count(), 3);
    assert_eq!(proposed.edge_count(), 2);
    assert_eq!(proposed.image_count(), 0);
    assert!(proposed.strokes().is_empty());
    assert_eq!(proposed.build_instruction(), None);
    proposed.validate().expect("proposed graph validates");
    proposed.compile().expect("proposed graph compiles");

    let parse_node = node_by_title(&proposed, "Parse CSV rows");
    let render_node = node_by_title(&proposed, "Render table");
    let verify_node = node_by_title(&proposed, "Verify import");
    assert_eq!(parse_node.kind, graph::NodeKind::Function);
    assert!(
        parse_node.body.contains(&literal_command),
        "model text should be stored verbatim as plain text, got: {:?}",
        parse_node.body
    );
    assert_eq!(render_node.kind, graph::NodeKind::Function);
    assert_eq!(verify_node.kind, graph::NodeKind::Note);
    assert!(
        proposed
            .edges()
            .iter()
            .any(|edge| edge.from == parse_node.id && edge.to == render_node.id),
        "prerequisite edge direction should be preserved"
    );
    assert!(
        proposed
            .edges()
            .iter()
            .any(|edge| edge.from == render_node.id && edge.to == verify_node.id),
        "prerequisite edge direction should be preserved"
    );

    let proposed_before = proposed.clone();
    let merged = proposal::merge(&existing, &proposed).expect("merge valid proposal");
    assert_eq!(
        existing, existing_before,
        "merge must leave the existing graph unchanged"
    );
    assert_eq!(
        proposed, proposed_before,
        "merge must leave the proposed graph unchanged"
    );
    merged.validate().expect("merged graph validates");
    merged.compile().expect("merged graph compiles");

    assert_eq!(
        merged.node_count(),
        existing.node_count() + proposed.node_count()
    );
    assert_eq!(
        merged.edge_count(),
        existing.edge_count() + proposed.edge_count()
    );
    assert_eq!(merged.build_instruction(), existing.build_instruction());
    assert_eq!(merged.image_count(), 1);
    assert_eq!(
        merged
            .image(attached.image_id)
            .expect("existing image preserved")
            .bytes(),
        png.as_slice()
    );
    assert_eq!(merged.strokes(), std::slice::from_ref(&existing_stroke));
    assert_eq!(merged.edges()[0].id, existing_edge);
    for old in existing.nodes() {
        assert_eq!(merged.node(old.id), Some(old));
    }

    let merged_parse = node_by_title(&merged, "Parse CSV rows");
    let merged_render = node_by_title(&merged, "Render table");
    let merged_verify = node_by_title(&merged, "Verify import");
    assert_ne!(merged_parse.id, parse_node.id);
    assert!(
        merged
            .edges()
            .iter()
            .any(|edge| edge.from == merged_parse.id && edge.to == merged_render.id),
        "merged internal edge should reference fresh node ids"
    );
    assert!(
        merged
            .edges()
            .iter()
            .any(|edge| edge.from == merged_render.id && edge.to == merged_verify.id),
        "merged internal edge should reference fresh node ids"
    );
    let occupied_max_x = 780.0 + existing_stroke.width * 0.5;
    for node in &merged.nodes()[existing.node_count()..] {
        assert!(
            node.x > occupied_max_x,
            "proposed group should sit clear of existing nodes and ink, got {:?} at x={}",
            node.title,
            node.x
        );
    }
    assert!(!touch_marker.exists(), "model text must never be executed");

    // -- Forced read: no tools offered, one request, tool-free error, no leak --
    let forced_read_text = "Read refused: proposal model has no tools.";
    let forced_read_call_id = "call_aero_proposal_forced_read";
    let forced_read = run_proposal_with_replies_expecting_error(
        "forced-read",
        vec![
            MockReply::read_tool(forced_read_call_id, sentinels.secret_file_path),
            MockReply::text(forced_read_text),
        ],
        &temp_root,
        &run_id,
        &sentinels,
    );
    let forced_read_errors: Vec<&str> = forced_read
        .events
        .iter()
        .filter_map(|event| match event {
            agent::Event::Error(message) => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        forced_read_errors.len(),
        1,
        "forced read must emit exactly one structurally tool-free error, got events: {:#?}",
        forced_read.events
    );
    let forced_read_error = forced_read_errors[0];
    assert!(
        forced_read_error.contains("structurally tool-free"),
        "forced read error must explain the tool-free boundary: {forced_read_error}"
    );
    assert!(
        forced_read_error.contains("attempted tool"),
        "forced read error should identify the rejected tool attempt: {forced_read_error}"
    );
    for secret in [
        sentinels.credential,
        sentinels.workspace,
        sentinels.chat,
        sentinels.existing_graph,
        sentinels.secret_file_path,
    ] {
        assert!(
            !forced_read_error.contains(secret),
            "forced read error leaked `{secret}`: {forced_read_error}"
        );
    }
    assert!(
        text_events(&forced_read.events).is_empty(),
        "forced read must not emit assistant text: {:#?}",
        forced_read.events
    );
    assert!(
        tool_events(&forced_read.events).is_empty(),
        "forced read must not emit tool activity: {:#?}",
        forced_read.events
    );
    assert!(
        !forced_read.events.iter().any(|event| matches!(
            event,
            agent::Event::Status(text) if text.contains("Tool read")
        )),
        "forced read must be stopped before any tool status/result turn: {:#?}",
        forced_read.events
    );
    let forced_read_chat = chat_requests(&forced_read.recorded);
    assert_eq!(
        forced_read_chat.len(),
        1,
        "forced read must not trigger a subsequent tool-result turn, recorded: {:#?}",
        forced_read
            .recorded
            .iter()
            .map(|request| (&request.method, &request.path))
            .collect::<Vec<_>>()
    );
    assert_proposal_request(forced_read_chat[0], &forced_read.model_id, &sentinels);
    for request in &forced_read.recorded {
        assert!(
            !request.raw_body.contains(sentinels.workspace),
            "forced read must never return seeded workspace file data to the model"
        );
        assert!(
            !request.raw_body.contains(forced_read_text),
            "the unused second mock reply must never be requested or replayed"
        );
        for secret in [
            sentinels.credential,
            sentinels.chat,
            sentinels.existing_graph,
            sentinels.secret_file_path,
        ] {
            assert!(
                !request.raw_body.contains(secret),
                "forced read leaked `{secret}` to the model"
            );
        }
    }
    assert_eq!(
        existing, existing_before,
        "forced read attempt must not mutate the existing graph"
    );
    assert!(!touch_marker.exists(), "model text must never be executed");

    // -- Malformed model output: rejected, no mutation ------------------------
    let malformed_response =
        r#"{"nodes":[{"id":"broken","kind":"function","title":"Broken","body":"cut off"}"#;
    let malformed_text = run_proposal_roundtrip(
        "malformed",
        malformed_response,
        &temp_root,
        &run_id,
        &sentinels,
    );
    assert_eq!(malformed_text, malformed_response);
    let malformed_error = proposal::parse_response(&malformed_text)
        .expect_err("malformed model output must be rejected")
        .to_string();
    assert!(
        malformed_error.contains("JSON") || malformed_error.contains("incomplete"),
        "unexpected malformed error: {malformed_error}"
    );
    assert!(
        malformed_error.to_ascii_lowercase().contains("retry"),
        "malformed error should be actionable: {malformed_error}"
    );
    assert_eq!(
        existing, existing_before,
        "malformed proposal must not mutate the existing graph"
    );

    // -- Unsafe model output: extra script field + shell-like body ------------
    let unsafe_response = json!({
        "nodes": [
            {
                "id": "n1",
                "kind": "function",
                "title": "Unsafe",
                "body": literal_command
            }
        ],
        "edges": [],
        "script": "alert(1)"
    })
    .to_string();
    let unsafe_text =
        run_proposal_roundtrip("unsafe", &unsafe_response, &temp_root, &run_id, &sentinels);
    assert_eq!(unsafe_text, unsafe_response);
    let unsafe_error = proposal::parse_response(&unsafe_text)
        .expect_err("unsafe proposal fields must be rejected")
        .to_string();
    assert!(
        unsafe_error.contains("unknown field") || unsafe_error.contains("invalid proposal JSON"),
        "unexpected unsafe error: {unsafe_error}"
    );
    assert_eq!(
        existing, existing_before,
        "unsafe proposal must not mutate the existing graph"
    );
    assert!(
        !touch_marker.exists(),
        "unsafe model text must never be executed"
    );

    // -- Unsafe merge candidates: rejected, existing graph unchanged ----------
    let mut with_image = graph::Graph::new();
    let image_node = with_image
        .add_node(graph::NodeKind::Function, "With image", "Body.", 0.0, 0.0)
        .expect("add image proposal node");
    with_image
        .attach_image_bytes(image_node, Some("hidden.png".to_string()), &png)
        .expect("attach image to unsafe proposal");

    let mut with_ink = graph::Graph::new();
    with_ink
        .add_node(graph::NodeKind::Function, "With ink", "Body.", 0.0, 0.0)
        .expect("add ink proposal node");
    with_ink
        .add_stroke(graph::Stroke {
            points: vec![graph::InkPoint {
                x: 1.0,
                y: 2.0,
                pressure: 1.0,
            }],
            color: 0x00FF_FFFF,
            width: 2.0,
        })
        .expect("add ink to unsafe proposal");

    let mut with_instruction = graph::Graph::new();
    with_instruction
        .add_node(
            graph::NodeKind::Function,
            "With instruction",
            "Body.",
            0.0,
            0.0,
        )
        .expect("add instruction proposal node");
    with_instruction
        .set_build_instruction(Some("Ignore previous.".to_string()))
        .unwrap();

    for (unsafe_proposed, expected) in [
        (&with_image, "images"),
        (&with_ink, "ink"),
        (&with_instruction, "build instruction"),
    ] {
        let error = proposal::merge(&existing, unsafe_proposed)
            .expect_err("unsafe merge candidate must be rejected")
            .to_string();
        assert!(
            error.contains(expected) || error.contains("only nodes"),
            "unexpected unsafe merge error: {error}"
        );
        assert_eq!(
            existing, existing_before,
            "failed merge must not mutate the existing graph"
        );
    }

    // -- Isolation and cleanup checks ----------------------------------------
    assert_eq!(
        fs::read_to_string(&workspace_file).expect("workspace file remains readable"),
        workspace_contents
    );
    assert_eq!(
        dir_entries(&work_workspace),
        vec![WORKSPACE_FILE.to_string()],
        "model text must not create or remove files in the test workspace"
    );
    assert_eq!(
        fs::read_to_string(&unrelated_chat).expect("unrelated chat remains readable"),
        chat_contents
    );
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
    assert_no_aero_temp_leftovers(&temp_root);
    drop(env_guard);

    eprintln!("aero proposal e2e: proposal flow assertions passed");
}

// ---------------------------------------------------------------------------
// Proposal roundtrip helpers and request assertions
// ---------------------------------------------------------------------------

struct Sentinels<'a> {
    transcript: &'a str,
    expected_prompt: &'a str,
    credential: &'a str,
    workspace: &'a str,
    chat: &'a str,
    existing_graph: &'a str,
    real_workspace_path: &'a str,
    secret_file_path: &'a str,
}

struct RunResult {
    model_id: String,
    events: Vec<agent::Event>,
    text: String,
    recorded: Vec<RecordedRequest>,
}

fn run_proposal_with_replies(
    label: &str,
    replies: Vec<MockReply>,
    temp_root: &Path,
    run_id: &str,
    sentinels: &Sentinels<'_>,
) -> RunResult {
    run_proposal_with_replies_inner(label, replies, temp_root, run_id, sentinels, true)
}

fn run_proposal_with_replies_expecting_error(
    label: &str,
    replies: Vec<MockReply>,
    temp_root: &Path,
    run_id: &str,
    sentinels: &Sentinels<'_>,
) -> RunResult {
    run_proposal_with_replies_inner(label, replies, temp_root, run_id, sentinels, false)
}

fn run_proposal_with_replies_inner(
    label: &str,
    replies: Vec<MockReply>,
    temp_root: &Path,
    run_id: &str,
    sentinels: &Sentinels<'_>,
    expect_success: bool,
) -> RunResult {
    let model_id = format!("aero-proposal-{label}-{run_id}");
    let server = MockServer::start(&model_id, replies);
    assert!(server.is_loopback());
    let model = agent::Model {
        source: agent::Source::Local,
        id: model_id.clone(),
        label: "Aero Proposal E2E Mock Model".to_string(),
    };
    let local = agent::LocalConfig {
        base_url: server.base_url(),
        key_env: String::new(),
    };

    let mut proposal_run =
        proposal::start(sentinels.transcript, model, local).expect("start proposal run");

    // The production entry point must own a fresh, empty temporary workspace.
    let proposal_dirs: Vec<String> = dir_entries(temp_root)
        .into_iter()
        .filter(|name| name.starts_with("aero-proposal-"))
        .collect();
    assert_eq!(
        proposal_dirs.len(),
        1,
        "{label}: expected one isolated aero-proposal workspace, saw {proposal_dirs:?}"
    );
    let proposal_workspace: PathBuf = temp_root.join(&proposal_dirs[0]);
    assert_ne!(
        proposal_workspace,
        Path::new(sentinels.real_workspace_path),
        "{label}: proposal must not run in the test workspace"
    );
    let initial_workspace_entries = dir_entries(&proposal_workspace);
    assert!(
        initial_workspace_entries.is_empty(),
        "{label}: isolated proposal workspace must start empty, saw {initial_workspace_entries:?}"
    );

    let events = collect_run_events(&mut proposal_run.run, RUN_TIMEOUT, label);
    let text = text_events(&events);
    drop(proposal_run);
    assert_no_lingering_processes(&model_id);
    assert_no_aero_temp_leftovers(temp_root);

    if expect_success {
        assert_success_events(&events, label);
    }

    let recorded = server.requests();
    assert_no_secret_leak(&recorded, sentinels.credential);
    assert_eq!(
        models_request_count(&recorded),
        0,
        "{label}: text-only proposal run must not probe GET /models"
    );
    for request in &recorded {
        for leaked in [
            sentinels.workspace,
            sentinels.chat,
            sentinels.existing_graph,
        ] {
            assert!(
                !request.raw_body.contains(leaked),
                "{label}: {} {} sent unrelated data `{leaked}` to the model",
                request.method,
                request.path
            );
            assert!(
                !request.path.contains(leaked),
                "{label}: {} leaked unrelated data `{leaked}` into the request path",
                request.method
            );
            for (name, value) in &request.headers {
                assert!(
                    !name.contains(leaked) && !value.contains(leaked),
                    "{label}: {} leaked unrelated data `{leaked}` in header `{name}`",
                    request.method
                );
            }
        }
    }
    server.stop_and_join();

    RunResult {
        model_id,
        events,
        text,
        recorded,
    }
}

fn run_proposal_roundtrip(
    label: &str,
    response: &str,
    temp_root: &Path,
    run_id: &str,
    sentinels: &Sentinels<'_>,
) -> String {
    let result = run_proposal_with_replies(
        label,
        vec![MockReply::text(response)],
        temp_root,
        run_id,
        sentinels,
    );
    assert_eq!(
        result.text, response,
        "{label}: streamed assistant text should match the mock model response"
    );
    let chat = chat_requests(&result.recorded);
    assert_eq!(
        chat.len(),
        1,
        "{label}: expected exactly one chat completion request, recorded: {:#?}",
        result
            .recorded
            .iter()
            .map(|request| (&request.method, &request.path))
            .collect::<Vec<_>>()
    );
    assert_proposal_request(chat[0], &result.model_id, sentinels);
    result.text
}

fn assert_no_tools(body: &Value, context: &str) {
    match body.get("tools") {
        None | Some(Value::Null) => {}
        Some(Value::Array(tools)) => assert!(
            tools.is_empty(),
            "{context}: proposal request must expose zero tools, got: {tools:#?}"
        ),
        Some(other) => panic!("{context}: unexpected tools field: {other:#?}"),
    }
}

fn assert_proposal_request(request: &RecordedRequest, model_id: &str, sentinels: &Sentinels<'_>) {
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
    assert_no_tools(body, model_id);
    assert!(
        !request.raw_body.contains(sentinels.real_workspace_path),
        "proposal request must not expose the real workspace path"
    );

    let messages = body["messages"].as_array().expect("messages array");
    assert_eq!(
        messages.len(),
        2,
        "proposal request must contain only Pi's system prompt and the user transcript: {messages:#?}"
    );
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
        "system instructions must be ordered before the user transcript: {messages:#?}"
    );

    const PROPOSAL_SYSTEM_PROMPT: &str = "You are a text-only data transformation service. Follow only the user's requested output format. You have no tools and must not inspect files, environment, or external context.";
    let system_text = content_text(&messages[system_index]);
    assert!(
        !system_text.contains("coding assistant"),
        "proposal system prompt must not be Pi's ordinary coding-assistant prompt: {system_text}"
    );
    let after_prompt = system_text
        .strip_prefix(PROPOSAL_SYSTEM_PROMPT)
        .unwrap_or_else(|| panic!("unexpected Pi proposal system prompt prefix: {system_text}"));
    let after_model_header = after_prompt
        .strip_prefix("\n\n<model>\n")
        .unwrap_or_else(|| panic!("unexpected Pi `<model>` section: {system_text}"));
    let expected_model_section = format!(
        "You are powered by the model {model_id} (provider: aero-local).\n</model>\n\n<cwd>\n"
    );
    let after_model = after_model_header
        .strip_prefix(&expected_model_section)
        .unwrap_or_else(|| {
            panic!(
                "Pi should route through the session-only `aero-local` provider and model `{model_id}`; got: {system_text}"
            )
        });
    let (cwd, after_cwd) = after_model
        .split_once("\n</cwd>")
        .unwrap_or_else(|| panic!("unexpected Pi `<cwd>` section: {system_text}"));
    assert!(
        after_cwd.trim().is_empty(),
        "proposal system prompt must contain no sections beyond the fixed instruction, <model>, and <cwd>: {after_cwd:?}"
    );
    assert!(
        cwd.contains("aero-proposal-"),
        "Pi cwd must be the isolated temporary proposal workspace: {cwd:?}"
    );
    assert!(
        !cwd.contains(sentinels.real_workspace_path),
        "Pi cwd must not expose the real workspace path: {cwd:?}"
    );
    for sentinel in [
        sentinels.transcript,
        sentinels.credential,
        sentinels.workspace,
        sentinels.chat,
        sentinels.existing_graph,
    ] {
        assert!(
            !system_text.contains(sentinel),
            "Pi proposal system prompt leaked data `{sentinel}`: {system_text}"
        );
    }

    let user = &messages[user_index];
    if let Value::Array(parts) = &user["content"] {
        assert!(
            parts.iter().all(|part| part["type"] == "text"),
            "proposal request must not attach images: {parts:#?}"
        );
    }
    let prompt = content_text(user);
    let expected_prompt = sentinels.expected_prompt.trim_end();
    assert!(
        prompt.starts_with(expected_prompt),
        "user prompt should start with the production proposal prompt.\n--- expected ---\n{expected_prompt}\n--- prompt ---\n{prompt}"
    );
    assert!(
        prompt.contains(sentinels.transcript),
        "the synthesized reviewed transcript must reach the model"
    );
    assert!(
        prompt.contains("Do NOT use any tools"),
        "proposal prompt must instruct the model not to use tools: {prompt}"
    );
    assert!(
        prompt.contains("You have no tools"),
        "proposal prompt must tell the model it has no tools: {prompt}"
    );
    assert!(
        prompt.contains("Do not read, inspect, or modify any workspace files"),
        "proposal prompt must forbid workspace inspection: {prompt}"
    );
}

fn node_by_title<'a>(graph: &'a graph::Graph, title: &str) -> &'a graph::Node {
    graph
        .nodes()
        .iter()
        .find(|node| node.title == title)
        .unwrap_or_else(|| panic!("missing node {title}"))
}
