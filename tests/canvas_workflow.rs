//! Opt-in end-to-end test of saved canvases, pinned actions, and the workflow
//! runner against the real Pi CLI and a loopback OpenAI-compatible mock.
//!
//! What this proves, entirely on the local machine:
//! * two named canvases plus a pinned Ask Function action and an explicit Build
//!   whole-canvas action persist across closing/reopening the canvas book,
//!   including the selected active canvas (the second one);
//! * resolving the pinned actions while the second canvas is active reloads
//!   the edited live source canvas, not the active canvas or a cached copy;
//! * `workflow::prepare` for the pinned Ask Function sends only the Function
//!   and its upstream node + image, substitutes `{{name}}` literally (Unicode,
//!   shell-like text) and excludes stale, unrelated, global, drawing, and
//!   active-canvas material;
//! * the scoped Ask run through `agent::start` exposes only read-only tools and
//!   cannot overwrite a seeded workspace file even when the mock model requests
//!   a `write`;
//! * the explicit Build action for the whole source canvas compiles through the
//!   same runner with the graph instruction, every node, node images followed
//!   by the rendered drawing in order, and a streamed `write` tool call creates
//!   exactly the expected file in an isolated workspace;
//! * deleting the source canvas removes its files and pins without touching the
//!   surviving canvas/metadata, and all temporary/isolated state is cleaned up.
//!
//! Requirements: Linux, the Pi CLI (`pi`, verified with 1.10.0) discoverable
//! from an absolute `AERO_PI_CLI` override or an executable in an absolute
//! `PATH` entry. The test re-executes its test binary in an isolated
//! allowlisted child; the parent only resolves the executable, and Pi launches
//! only inside the child with sandbox paths and loopback mocks. The real user
//! `$HOME` and Pi configuration are never touched.
//!
//! Run explicitly (the test is `#[ignore]` so ordinary `cargo test` stays offline):
//!
//! ```text
//! AERO_PI_E2E=1 nix-shell --run 'cargo test --test canvas_workflow -- --ignored --nocapture'
//! ```

use aero::{agent, canvases, graph, store::Store, workflow};

mod common;
use common::*;

use std::collections::BTreeMap;
use std::fs;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

const SOURCE_CANVAS_NAME: &str = "Source canvas";
const SECOND_CANVAS_NAME: &str = "Second canvas";
const UPSTREAM_TITLE: &str = "Upstream rules";
const UPSTREAM_BODY_SENTINEL: &str = "UPSTREAM_BODY_SENTINEL";
const TARGET_TITLE: &str = "Pinned Ask task";
const STALE_SOURCE_SENTINEL: &str = "SOURCE_VERSION_STALE_SENTINEL";
const FRESH_SOURCE_SENTINEL: &str = "SOURCE_VERSION_FRESH_SENTINEL";
const UNRELATED_TITLE_SENTINEL: &str = "UNRELATED_TITLE_SENTINEL";
const UNRELATED_BODY_SENTINEL: &str = "UNRELATED_BODY_SENTINEL";
const UNRELATED_IMAGE_NAME: &str = "unrelated-sentinel.png";
const GLOBAL_INSTRUCTION_SENTINEL: &str = "GLOBAL_BUILD_INSTRUCTION_SENTINEL";
const ACTIVE_CANVAS_SENTINEL: &str = "ACTIVE_CANVAS_SENTINEL";
const ACTIVE_IMAGE_NAME: &str = "active-canvas-sentinel.png";
const ASK_ACTION_NAME: &str = "Ask pinned function";
const BUILD_ACTION_NAME: &str = "Build whole source canvas";

const ASK_TARGET_FILE: &str = "keep.txt";
const ASK_ORIGINAL_CONTENT: &str = "original contents that Ask must not change\n";
const ASK_OVERWRITE_ATTEMPT: &str = "OVERWRITTEN BY THE MOCK MODEL\n";
const ASK_FINAL_TEXT: &str = "Write refused: keep.txt was left unchanged.";
const ASK_TOOL_CALL_ID: &str = "call_canvas_ask_forbidden_write";

const BUILD_OUTPUT_FILE: &str = "aero-workflow-build-output.txt";
const BUILD_OUTPUT_CONTENT: &str = "workflow build output\nfrom pinned build action\n";
const BUILD_FINAL_TEXT: &str =
    "Created aero-workflow-build-output.txt from the whole source canvas.";
const BUILD_TOOL_CALL_ID: &str = "call_canvas_build_write";

// ---------------------------------------------------------------------------
// Test entry point
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires the real Pi CLI and explicit opt-in with AERO_PI_E2E=1"]
fn canvas_pins_persist_and_run_scoped_ask_and_explicit_build_through_real_pi() {
    let Some(isolated) = opt_in_test(
        "canvas_pins_persist_and_run_scoped_ask_and_explicit_build_through_real_pi",
        "aero-canvas-e2e-",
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
        "data",
        "work/project",
        "work/ask",
        "work/build",
        "xdg/config",
        "xdg/data",
        "xdg/cache",
        "xdg/state",
    ] {
        fs::create_dir_all(sandbox_root.join(subdir)).expect("create sandbox subdirectory");
    }
    let project_workspace = sandbox_root.join("work/project");
    let ask_workspace = sandbox_root.join("work/ask");
    let build_workspace = sandbox_root.join("work/build");
    let unused_agent_dir = sandbox_root.join("unused-agent-dir");
    let canary_path = sandbox_root.join("name-injection-canary.txt");

    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let ask_model_id = format!("aero-canvas-ask-{run_id}");
    let build_model_id = format!("aero-canvas-build-{run_id}");

    let pi_version = pi_version();
    eprintln!("aero canvas workflow e2e: using installed Pi CLI ({pi_version})");

    let upstream_png = test_png();
    let unrelated_png = png_with_seed(0x5A);
    let active_png = png_with_seed(0xC3);
    assert_ne!(upstream_png, unrelated_png);
    let input_value = format!(
        "Zoë 🚀 $(touch {}) ; echo pwned `id`",
        canary_path.display()
    );
    let inputs = BTreeMap::from([("name".to_string(), input_value.clone())]);

    // -- Source canvas: upstream node+image, pinned Function, unrelated data --
    let mut source_graph = graph::Graph::new();
    source_graph
        .set_build_instruction(Some(format!(
            "{GLOBAL_INSTRUCTION_SENTINEL} Follow the whole saved source canvas."
        )))
        .unwrap();
    let upstream = source_graph
        .add_node(
            graph::NodeKind::System,
            UPSTREAM_TITLE,
            format!(
                "{UPSTREAM_BODY_SENTINEL} Use the attached upstream diagram when answering {{{{name}}}}."
            ),
            0.0,
            0.0,
        )
        .expect("add upstream System node");
    let target = source_graph
        .add_node(
            graph::NodeKind::Function,
            TARGET_TITLE,
            format!("{STALE_SOURCE_SENTINEL} Address {{{{name}}}} using the upstream attachment."),
            240.0,
            0.0,
        )
        .expect("add pinned Function node");
    let unrelated = source_graph
        .add_node(
            graph::NodeKind::Note,
            UNRELATED_TITLE_SENTINEL,
            format!("{UNRELATED_BODY_SENTINEL} Keep out of targeted runs."),
            480.0,
            0.0,
        )
        .expect("add unrelated Note node");
    source_graph
        .connect(upstream, target)
        .expect("connect upstream -> pinned Function");
    source_graph
        .attach_image_bytes(upstream, Some("upstream.png".to_string()), &upstream_png)
        .expect("attach upstream PNG");
    source_graph
        .attach_image_bytes(
            unrelated,
            Some(UNRELATED_IMAGE_NAME.to_string()),
            &unrelated_png,
        )
        .expect("attach unrelated PNG");
    source_graph
        .add_stroke(graph::Stroke {
            points: vec![
                graph::InkPoint {
                    x: 10.0,
                    y: 20.0,
                    pressure: 1.0,
                },
                graph::InkPoint {
                    x: 120.0,
                    y: 60.0,
                    pressure: 0.9,
                },
            ],
            color: 0x00E6_3946,
            width: 10.0,
        })
        .expect("add source canvas sketch stroke");

    // -- Second canvas: active-canvas sentinels that must never leak ----------
    let mut second_graph = graph::Graph::new();
    let active_node = second_graph
        .add_node(
            graph::NodeKind::Function,
            ACTIVE_CANVAS_SENTINEL,
            format!("{ACTIVE_CANVAS_SENTINEL} body living only on the active second canvas."),
            0.0,
            0.0,
        )
        .expect("add active canvas sentinel node");
    second_graph
        .attach_image_bytes(
            active_node,
            Some(ACTIVE_IMAGE_NAME.to_string()),
            &active_png,
        )
        .expect("attach active canvas sentinel PNG");

    // -- Persist two named canvases and both pinned actions -------------------
    let store = Store::open_at(sandbox_root.join("data")).expect("open isolated store");
    let book_dir = store
        .graph_path(&project_workspace)
        .expect("resolve workspace graph path")
        .parent()
        .expect("graph path parent")
        .to_path_buf();
    let metadata_path = book_dir.join("canvases.json");
    let mut book =
        canvases::CanvasBook::open(&store, &project_workspace).expect("open canvas book");
    let source_id = book.active_id();
    book.rename_canvas(source_id, SOURCE_CANVAS_NAME)
        .expect("rename first canvas");
    let second = book
        .create_canvas(SECOND_CANVAS_NAME)
        .expect("create second named canvas");
    let second_id = second.id;
    let source_path = book.canvas_path(source_id).expect("source canvas path");
    source_graph
        .save_to_path(&source_path)
        .expect("save source canvas graph");
    let second_path = book.canvas_path(second_id).expect("second canvas path");
    second_graph
        .save_to_path(&second_path)
        .expect("save second canvas graph");
    let second_bytes = fs::read(&second_path).expect("read second canvas bytes");

    let ask_action = book
        .pin_action(source_id, Some(target), ASK_ACTION_NAME)
        .expect("pin Ask action on Function");
    assert_eq!(ask_action.canvas_id, source_id);
    assert_eq!(ask_action.node_id, Some(target));
    assert!(!ask_action.build, "pin_action must default to Ask");
    let build_action = book
        .pin_build_action(source_id, None, BUILD_ACTION_NAME)
        .expect("pin explicit Build whole-canvas action");
    assert_eq!(build_action.canvas_id, source_id);
    assert_eq!(build_action.node_id, None);
    assert!(build_action.build);

    book.select_canvas(second_id)
        .expect("make second canvas active");
    assert_eq!(book.active_id(), second_id);
    drop(book);

    // -- Reopen (restart) with the second canvas still active -----------------
    let mut book =
        canvases::CanvasBook::open(&store, &project_workspace).expect("reopen canvas book");
    assert_eq!(
        book.canvases()
            .iter()
            .map(|canvas| canvas.name.as_str())
            .collect::<Vec<_>>(),
        vec![SOURCE_CANVAS_NAME, SECOND_CANVAS_NAME]
    );
    assert_eq!(
        book.active_id(),
        second_id,
        "selected active canvas must persist across restart"
    );
    assert_eq!(book.actions(), &[ask_action.clone(), build_action.clone()]);
    let persisted_meta: Value =
        serde_json::from_slice(&fs::read(&metadata_path).expect("read metadata"))
            .expect("metadata JSON");
    assert_eq!(persisted_meta["active"], json!(second_id.to_string()));
    assert_eq!(
        persisted_meta["canvases"][0]["name"],
        json!(SOURCE_CANVAS_NAME)
    );
    assert_eq!(
        persisted_meta["canvases"][1]["name"],
        json!(SECOND_CANVAS_NAME)
    );
    assert_eq!(persisted_meta["actions"][0]["name"], json!(ASK_ACTION_NAME));
    assert_eq!(persisted_meta["actions"][0]["build"], json!(false));
    assert_eq!(
        persisted_meta["actions"][0]["node_id"],
        json!(target.to_string())
    );
    assert_eq!(
        persisted_meta["actions"][1]["name"],
        json!(BUILD_ACTION_NAME)
    );
    assert_eq!(persisted_meta["actions"][1]["build"], json!(true));
    assert!(persisted_meta["actions"][1]["node_id"].is_null());

    // -- Edit saved source while the second canvas is active ------------------
    let mut edited_source =
        graph::Graph::load_from_path(&source_path).expect("load saved source graph");
    assert!(
        edited_source
            .node(target)
            .expect("pinned Function exists")
            .body
            .contains(STALE_SOURCE_SENTINEL)
    );
    let fresh_body =
        format!("{FRESH_SOURCE_SENTINEL} Address {{{{name}}}} using the upstream attachment.");
    edited_source
        .edit_node(
            target,
            graph::NodeEdit {
                body: Some(fresh_body),
                ..Default::default()
            },
        )
        .expect("edit saved source target");
    edited_source
        .save_to_path(&source_path)
        .expect("save edited source graph");

    assert_eq!(book.active_id(), second_id);
    let (resolved_ask, ask_graph) = book
        .resolve_action(ask_action.id)
        .expect("resolve pinned Ask action from active second canvas");
    assert_eq!(resolved_ask, ask_action);
    assert_eq!(
        book.active_id(),
        second_id,
        "resolving a pin must not change the active canvas"
    );
    assert_eq!(
        ask_graph, edited_source,
        "resolve_action must reload the edited live source graph, not the active canvas"
    );
    assert!(
        ask_graph
            .node(target)
            .expect("edited Function exists")
            .body
            .contains(FRESH_SOURCE_SENTINEL)
    );
    assert!(
        !ask_graph
            .node(target)
            .expect("edited Function exists")
            .body
            .contains(STALE_SOURCE_SENTINEL)
    );
    assert_eq!(
        fs::read(&second_path).expect("second canvas still exists"),
        second_bytes
    );

    // -- Prepare scoped Ask: only target + upstream node and one attachment ---
    assert_eq!(
        workflow::parameters(&ask_graph, Some(target)).expect("parameters"),
        vec!["name".to_string()]
    );
    let prepared_ask = workflow::prepare(&ask_graph, Some(target), &inputs, agent::Access::Ask)
        .expect("prepare scoped Ask workflow");
    assert_eq!(prepared_ask.node_count, 2);
    assert_eq!(
        prepared_ask.images.len(),
        1,
        "targeted Ask must attach only the upstream image"
    );
    assert_eq!(prepared_ask.images[0].name, "upstream.png");
    assert_eq!(prepared_ask.images[0].mime, "image/png");
    assert_eq!(
        prepared_ask.images[0].bytes.as_slice(),
        upstream_png.as_slice()
    );
    let ask_prompt = &prepared_ask.prompt;
    assert!(ask_prompt.contains("Mode: Ask (read-only)"));
    assert!(ask_prompt.contains("Target: Function \"Pinned Ask task\""));
    assert_in_order(
        ask_prompt,
        &[
            UPSTREAM_TITLE,
            TARGET_TITLE,
            UPSTREAM_BODY_SENTINEL,
            FRESH_SOURCE_SENTINEL,
        ],
    );
    assert!(
        ask_prompt.contains(&input_value),
        "parameter value must be inserted literally:\n{ask_prompt}"
    );
    assert!(!ask_prompt.contains("{{name}}"));
    for forbidden in [
        STALE_SOURCE_SENTINEL,
        UNRELATED_TITLE_SENTINEL,
        UNRELATED_BODY_SENTINEL,
        UNRELATED_IMAGE_NAME,
        GLOBAL_INSTRUCTION_SENTINEL,
        ACTIVE_CANVAS_SENTINEL,
        ACTIVE_IMAGE_NAME,
        "Canvas drawing",
        "drawing.png",
        "Mode: Build",
    ] {
        assert!(
            !ask_prompt.contains(forbidden),
            "scoped Ask prompt must not contain forbidden material `{forbidden}`:\n{ask_prompt}"
        );
    }

    // -- Ask scenario through real Pi: forced write must be refused -----------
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
    let mut ask_run = agent::start(agent::Request {
        model: agent::Model {
            source: agent::Source::Local,
            id: ask_model_id.clone(),
            label: "Aero Canvas E2E Mock Model".to_string(),
        },
        workspace: ask_workspace.clone(),
        prompt: prepared_ask.prompt.clone(),
        images: prepared_ask.images.clone(),
        access: agent::Access::Ask,
        local: agent::LocalConfig {
            base_url: ask_server.base_url(),
            key_env: String::new(),
        },
    });
    let ask_events = collect_run_events(&mut ask_run, RUN_TIMEOUT, "Canvas Ask");
    drop(ask_run);
    assert_no_lingering_processes(&ask_model_id);

    let ask_recorded = ask_server.requests();
    assert_no_secret_leak(&ask_recorded, &credential_sentinel);
    let ask_chat = chat_requests(&ask_recorded);
    assert_eq!(
        ask_chat.len(),
        2,
        "expected the forced write round plus the final refusal text, recorded: {:#?}",
        ask_recorded
            .iter()
            .map(|request| (&request.method, &request.path))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        models_request_count(&ask_recorded),
        1,
        "expected one local /models capability probe for the image-bearing Ask run"
    );
    let ask_expected_images: [&[u8]; 1] = [&upstream_png];
    assert_request_matches_prepared(
        ask_chat[0],
        &ask_model_id,
        &prepared_ask,
        &ask_expected_images,
    );
    assert_read_only_tools(ask_chat[0]);
    assert_write_tool_round(ask_chat[1], ASK_TARGET_FILE, ASK_OVERWRITE_ATTEMPT, true);
    for request in &ask_recorded {
        for forbidden in [
            STALE_SOURCE_SENTINEL,
            UNRELATED_TITLE_SENTINEL,
            UNRELATED_BODY_SENTINEL,
            UNRELATED_IMAGE_NAME,
            GLOBAL_INSTRUCTION_SENTINEL,
            ACTIVE_CANVAS_SENTINEL,
            ACTIVE_IMAGE_NAME,
            "drawing.png",
        ] {
            assert!(
                !request.raw_body.contains(forbidden),
                "Ask wire request {} {} leaked `{forbidden}`",
                request.method,
                request.path
            );
        }
    }
    assert_success_events(&ask_events, "Canvas Ask");
    let ask_statuses = status_events(&ask_events);
    assert!(
        ask_statuses
            .iter()
            .any(|text| text.contains("Tool write failed") && text.contains("Tool write not found")),
        "expected Pi to report the unavailable write tool, got statuses: {ask_statuses:?}\nevents: {ask_events:#?}"
    );
    assert_eq!(text_events(&ask_events), ASK_FINAL_TEXT);
    assert_eq!(
        fs::read_to_string(ask_workspace.join(ASK_TARGET_FILE)).expect("Ask file still exists"),
        ASK_ORIGINAL_CONTENT,
        "Ask must never overwrite a workspace file, even when the model requests it"
    );
    assert_eq!(
        dir_entries(&ask_workspace),
        vec![ASK_TARGET_FILE.to_string()],
        "Ask must not create or remove files in the workspace"
    );
    assert!(
        !canary_path.exists(),
        "shell-like parameter value must stay inert and never execute"
    );
    assert_no_aero_temp_leftovers(&sandbox_root.join("tmp"));
    ask_server.stop_and_join();

    // -- Explicit Build action: whole source canvas through the same runner ---
    let (resolved_build, build_graph) = book
        .resolve_action(build_action.id)
        .expect("resolve explicit Build action from active second canvas");
    assert_eq!(resolved_build, build_action);
    assert!(resolved_build.build);
    assert_eq!(resolved_build.node_id, None);
    assert_eq!(build_graph, edited_source);
    let prepared_build = workflow::prepare(&build_graph, None, &inputs, agent::Access::Build)
        .expect("prepare whole-canvas Build workflow");
    assert_eq!(prepared_build.node_count, 3);
    let drawing_png = build_graph
        .drawing_png()
        .expect("render source canvas drawing PNG");
    let build_prompt = &prepared_build.prompt;
    assert!(build_prompt.contains("Mode: Build (workspace-authorized)"));
    assert!(build_prompt.contains("Target: entire saved workflow canvas."));
    assert!(build_prompt.contains(GLOBAL_INSTRUCTION_SENTINEL));
    assert!(build_prompt.contains(UNRELATED_BODY_SENTINEL));
    assert!(build_prompt.contains(&input_value));
    assert!(!build_prompt.contains("{{name}}"));
    assert_in_order(
        build_prompt,
        &[
            UPSTREAM_TITLE,
            TARGET_TITLE,
            UNRELATED_TITLE_SENTINEL,
            "Canvas drawing",
            "{{image:3}}",
        ],
    );
    for forbidden in [
        STALE_SOURCE_SENTINEL,
        ACTIVE_CANVAS_SENTINEL,
        ACTIVE_IMAGE_NAME,
    ] {
        assert!(
            !build_prompt.contains(forbidden),
            "whole-canvas Build prompt must not contain `{forbidden}`:\n{build_prompt}"
        );
    }
    assert_eq!(
        prepared_build.images.len(),
        3,
        "whole canvas must attach node images in order followed by the drawing"
    );
    for (image, name) in
        prepared_build
            .images
            .iter()
            .zip(["upstream.png", UNRELATED_IMAGE_NAME, "drawing.png"])
    {
        assert_eq!(image.name, name);
        assert_eq!(image.mime, "image/png");
    }
    assert_eq!(
        prepared_build.images[0].bytes.as_slice(),
        upstream_png.as_slice()
    );
    assert_eq!(
        prepared_build.images[1].bytes.as_slice(),
        unrelated_png.as_slice()
    );
    assert_eq!(
        prepared_build.images[2].bytes.as_slice(),
        drawing_png.as_slice()
    );
    let decoded_drawing = image::load_from_memory(&prepared_build.images[2].bytes)
        .expect("drawing attachment must decode as a real PNG");
    assert!(
        decoded_drawing.width() > 40 && decoded_drawing.height() > 40,
        "drawing PNG should have non-trivial dimensions, got {}×{}",
        decoded_drawing.width(),
        decoded_drawing.height()
    );

    let build_server = MockServer::start(
        &build_model_id,
        vec![
            MockReply::write_tool(BUILD_TOOL_CALL_ID, BUILD_OUTPUT_FILE, BUILD_OUTPUT_CONTENT),
            MockReply::text(BUILD_FINAL_TEXT),
        ],
    );
    assert!(build_server.is_loopback());
    let mut build_run = agent::start(agent::Request {
        model: agent::Model {
            source: agent::Source::Local,
            id: build_model_id.clone(),
            label: "Aero Canvas E2E Mock Model".to_string(),
        },
        workspace: build_workspace.clone(),
        prompt: prepared_build.prompt.clone(),
        images: prepared_build.images.clone(),
        access: agent::Access::Build,
        local: agent::LocalConfig {
            base_url: build_server.base_url(),
            key_env: String::new(),
        },
    });
    let build_events = collect_run_events(&mut build_run, RUN_TIMEOUT, "Canvas Build");
    drop(build_run);
    assert_no_lingering_processes(&build_model_id);

    let build_recorded = build_server.requests();
    assert_no_secret_leak(&build_recorded, &credential_sentinel);
    let build_chat = chat_requests(&build_recorded);
    assert_eq!(
        build_chat.len(),
        2,
        "expected the write tool round plus the final answer, recorded: {:#?}",
        build_recorded
            .iter()
            .map(|request| (&request.method, &request.path))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        models_request_count(&build_recorded),
        1,
        "expected one local /models capability probe for the image-bearing Build run"
    );
    let build_expected_images: [&[u8]; 3] = [&upstream_png, &unrelated_png, &drawing_png];
    assert_request_matches_prepared(
        build_chat[0],
        &build_model_id,
        &prepared_build,
        &build_expected_images,
    );
    assert_build_tools(build_chat[0]);
    assert_write_tool_round(
        build_chat[1],
        BUILD_OUTPUT_FILE,
        BUILD_OUTPUT_CONTENT,
        false,
    );
    for request in &build_recorded {
        for forbidden in [
            STALE_SOURCE_SENTINEL,
            ACTIVE_CANVAS_SENTINEL,
            ACTIVE_IMAGE_NAME,
        ] {
            assert!(
                !request.raw_body.contains(forbidden),
                "Build wire request {} {} leaked `{forbidden}`",
                request.method,
                request.path
            );
        }
    }
    assert_success_events(&build_events, "Canvas Build");
    let build_tools = tool_events(&build_events);
    assert!(
        build_tools
            .iter()
            .any(|text| text.starts_with("write:") && text.contains(BUILD_OUTPUT_FILE)),
        "expected a write tool event for {BUILD_OUTPUT_FILE}, got events: {build_events:#?}"
    );
    assert_eq!(text_events(&build_events), BUILD_FINAL_TEXT);
    let output_path = build_workspace.join(BUILD_OUTPUT_FILE);
    assert_eq!(
        fs::read_to_string(&output_path).expect("Build write tool should create the output file"),
        BUILD_OUTPUT_CONTENT
    );
    assert_eq!(
        dir_entries(&build_workspace),
        vec![BUILD_OUTPUT_FILE.to_string()],
        "Build should create exactly the one requested file in the isolated workspace"
    );
    assert!(
        !canary_path.exists(),
        "shell-like parameter value must stay inert and never execute"
    );
    assert_no_aero_temp_leftovers(&sandbox_root.join("tmp"));
    build_server.stop_and_join();

    // -- Stale pin resolution and deletion metadata cleanup -------------------
    let mut stale_source =
        graph::Graph::load_from_path(&source_path).expect("load source graph for stale edit");
    stale_source
        .remove_node(target)
        .expect("remove pinned Function to make the pin stale");
    stale_source
        .save_to_path(&source_path)
        .expect("save source graph with target removed");
    let stale_error = book
        .resolve_action(ask_action.id)
        .expect_err("pin to a removed Function must be rejected as stale");
    let stale_message = format!("{stale_error:#}");
    assert!(
        stale_message.contains("stale"),
        "expected stale pin error, got: {stale_message}"
    );
    assert!(
        book.action(ask_action.id).is_some(),
        "stale pin must remain in metadata until removed or its canvas is deleted"
    );
    let (_, still_build_graph) = book
        .resolve_action(build_action.id)
        .expect("whole-canvas Build pin remains resolvable while its canvas exists");
    assert_eq!(still_build_graph, stale_source);

    book.delete_canvas(source_id)
        .expect("delete source canvas and its pins");
    assert!(
        !source_path.exists(),
        "source graph file must be deleted with its canvas"
    );
    assert!(book.canvas_path(source_id).is_err());
    assert_eq!(
        book.active_id(),
        second_id,
        "deleting a non-active source canvas must keep second canvas active"
    );
    assert!(book.canvases().iter().all(|canvas| canvas.id == second_id));
    assert!(
        book.actions().is_empty(),
        "pins sourced from the deleted canvas must be removed"
    );
    assert_eq!(
        fs::read(&second_path).expect("second canvas remains"),
        second_bytes
    );
    let meta_after: Value =
        serde_json::from_slice(&fs::read(&metadata_path).expect("read metadata after delete"))
            .expect("metadata JSON after delete");
    assert_eq!(
        meta_after["canvases"]
            .as_array()
            .expect("canvases array")
            .len(),
        1
    );
    assert_eq!(
        meta_after["canvases"][0]["id"],
        json!(second_id.to_string())
    );
    assert_eq!(meta_after["canvases"][0]["name"], json!(SECOND_CANVAS_NAME));
    assert_eq!(meta_after["active"], json!(second_id.to_string()));
    assert!(
        meta_after["actions"]
            .as_array()
            .expect("actions array")
            .is_empty()
    );
    let meta_text = fs::read_to_string(&metadata_path).expect("read metadata text");
    assert!(!meta_text.contains(&ask_action.id.to_string()));
    assert!(!meta_text.contains(&build_action.id.to_string()));
    assert!(!meta_text.contains(&source_id.to_string()));
    drop(book);
    let reopened = canvases::CanvasBook::open(&store, &project_workspace)
        .expect("reopen canvas book after deletion");
    assert_eq!(reopened.active_id(), second_id);
    assert_eq!(
        reopened
            .canvases()
            .iter()
            .map(|canvas| canvas.name.as_str())
            .collect::<Vec<_>>(),
        vec![SECOND_CANVAS_NAME]
    );
    assert!(reopened.actions().is_empty());
    assert_eq!(
        reopened.canvas_path(second_id).expect("second canvas path"),
        second_path
    );
    assert_eq!(
        graph::Graph::load_from_path(&second_path).expect("second graph loads"),
        second_graph
    );

    // -- Isolation and cleanup checks -----------------------------------------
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
    assert_no_aero_temp_leftovers(&sandbox_root.join("tmp"));
    assert!(!canary_path.exists());
    assert_eq!(
        fs::read_to_string(ask_workspace.join(ASK_TARGET_FILE)).expect("Ask file still exists"),
        ASK_ORIGINAL_CONTENT
    );
    assert_eq!(
        dir_entries(&ask_workspace),
        vec![ASK_TARGET_FILE.to_string()]
    );
    assert_eq!(
        fs::read_to_string(build_workspace.join(BUILD_OUTPUT_FILE))
            .expect("Build output file still exists"),
        BUILD_OUTPUT_CONTENT
    );
    assert_eq!(
        dir_entries(&build_workspace),
        vec![BUILD_OUTPUT_FILE.to_string()]
    );
    drop(env_guard);
    eprintln!(
        "aero canvas workflow e2e: all persistence, scoped Ask, and explicit Build assertions passed"
    );
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn png_with_seed(seed: u8) -> Vec<u8> {
    let image = image::RgbImage::from_fn(4, 4, |x, y| {
        image::Rgb([
            seed.wrapping_add((x * 17) as u8),
            seed.wrapping_add((y * 29) as u8),
            seed.wrapping_mul(3)
                .wrapping_add(0x40)
                .wrapping_add((x + y) as u8),
        ])
    });
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode valid PNG");
    let bytes = cursor.into_inner();
    let decoded = image::load_from_memory(&bytes).expect("generated PNG must decode");
    assert_eq!((decoded.width(), decoded.height()), (4, 4));
    bytes
}

fn assert_request_matches_prepared(
    request: &RecordedRequest,
    model_id: &str,
    prepared: &workflow::Prepared,
    expected_images: &[&[u8]],
) {
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    let body = request.json();
    assert_eq!(body["model"], json!(model_id));
    assert_eq!(body["stream"], json!(true));
    match request.header("authorization") {
        None => {}
        Some(value) => assert_eq!(
            value, "Bearer local",
            "local runs must use Pi's non-secret placeholder key"
        ),
    }

    let messages = body["messages"].as_array().expect("messages array");
    let user = messages
        .iter()
        .find(|message| message["role"] == "user")
        .expect("user prompt message");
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
        "expected one text part carrying the prepared workflow prompt, got {parts:#?}"
    );
    let prompt = text_parts[0];
    let expected = prepared.prompt.trim_end();
    assert!(
        prompt.starts_with(expected),
        "user prompt should start with the prepared workflow prompt.\n--- prepared ---\n{expected}\n--- actual ---\n{prompt}"
    );

    let image_parts: Vec<&Value> = parts
        .iter()
        .filter(|part| part["type"] == "image_url")
        .collect();
    assert_eq!(
        image_parts.len(),
        expected_images.len(),
        "expected exactly {} attachment(s), got {parts:#?}",
        expected_images.len()
    );
    for (part, expected) in image_parts.iter().copied().zip(expected_images) {
        let decoded = decode_png_data_url(part);
        assert_eq!(
            decoded.as_slice(),
            *expected,
            "attachment bytes must match in order"
        );
    }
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

fn assert_read_only_tools(request: &RecordedRequest) {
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

fn assert_build_tools(request: &RecordedRequest) {
    let tools = request.json()["tools"]
        .as_array()
        .expect("Build request must include tools");
    let mut names = Vec::new();
    for tool in tools {
        assert_eq!(tool["type"], "function");
        let name = tool["function"]["name"]
            .as_str()
            .expect("tool function name");
        assert!(
            !name.is_empty(),
            "Build tool names must be non-empty: {tools:#?}"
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
}

fn assert_write_tool_round(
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
