use super::*;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TestEvent {
    Text(String),
    Tool(String),
    Status(String),
    Error(String),
    Done,
}

impl From<Event> for TestEvent {
    fn from(event: Event) -> Self {
        match event {
            Event::Text(text) => TestEvent::Text(text),
            Event::Tool(text) => TestEvent::Tool(text),
            Event::Status(text) => TestEvent::Status(text),
            Event::Error(text) => TestEvent::Error(text),
            Event::Done => TestEvent::Done,
        }
    }
}

fn feed(parser: &mut PiStreamParser, lines: &[&str]) -> Vec<TestEvent> {
    let mut events = Vec::new();
    let mut emit = |event: Event| events.push(TestEvent::from(event));
    for line in lines {
        parser.on_line(line, &mut emit);
    }
    events
}

fn text_events(events: &[TestEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            TestEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

const REAL_PI_LIST_OUTPUT: &str = "\
provider      model               context  max-out  thinking  images
loom-inkling  Inkling-2-Mini      32.8K    8.2K     no        no    
loom-qwen     Qwen/Qwen4-35B-A3B  32.8K    8.2K     no        no    
";

const LOOM_MODELS_JSON: &str = r#"{
  "object": "list",
  "data": [
    {
      "object": "model",
      "id": "Inkling-2-Mini",
      "created": 1797375851,
      "owned_by": "local",
      "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
      "input_modalities": ["text", "image"],
      "output_modalities": ["text"],
      "reasoning": true,
      "context_length": 32768,
      "limits": {"max_output_tokens": 32768}
    },
    {
      "object": "model",
      "id": "Qwen/Qwen4-35B-A3B",
      "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
      "context_length": 32768,
      "limits": {"max_output_tokens": 32768}
    }
  ]
}"#;

// ---------------------------------------------------------------------------
// Pi model discovery parsing
// ---------------------------------------------------------------------------

#[test]
fn parses_real_pi_list_models_output_and_preserves_slashes() {
    let models = parse_pi_models(REAL_PI_LIST_OUTPUT);
    assert_eq!(
        models,
        vec![
            PiModel {
                provider: "loom-inkling".to_string(),
                id: "Inkling-2-Mini".to_string(),
                images: false,
            },
            PiModel {
                provider: "loom-qwen".to_string(),
                id: "Qwen/Qwen4-35B-A3B".to_string(),
                images: false,
            },
        ]
    );

    let discovered = pi_models_to_models(models);
    assert_eq!(discovered.len(), 3);
    assert_eq!(discovered[0].id, "default");
    assert_eq!(discovered[0].label, "Pi default");
    assert_eq!(discovered[1].id, "loom-inkling/Inkling-2-Mini");
    // The provider/model separator is the first slash only; the model's own slash is preserved.
    assert_eq!(discovered[2].id, "loom-qwen/Qwen/Qwen4-35B-A3B");
    assert_eq!(discovered[2].label, "loom-qwen/Qwen/Qwen4-35B-A3B");
}

#[test]
fn parses_pi_models_with_ansi_and_image_capability() {
    let output = "\u{1b}[1mprovider\u{1b}[0m  model  context  max-out  thinking  images\r\n\
                  openrouter  anthropic/claude-sonnet-4  200K  64K  yes  yes\r\n\
                  local       my model with spaces      8K    4K   no   no\r\n";
    let models = parse_pi_models(output);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].provider, "openrouter");
    assert_eq!(models[0].id, "anthropic/claude-sonnet-4");
    assert!(models[0].images);
    assert_eq!(models[1].id, "my model with spaces");
    assert!(!models[1].images);
}

#[test]
fn ignores_pi_no_models_guidance_output() {
    let output = "No models available. Use /login to log into a provider via OAuth or API key. See:\n  /docs/providers.md\n";
    assert!(parse_pi_models(output).is_empty());
}

#[test]
fn splits_pi_model_reference_at_only_the_first_slash() {
    assert_eq!(
        split_pi_model_ref("loom-qwen/Qwen/Qwen4-35B-A3B").unwrap(),
        (Some("loom-qwen"), "Qwen/Qwen4-35B-A3B")
    );
    assert_eq!(
        split_pi_model_ref("openrouter/anthropic/claude-sonnet-4").unwrap(),
        (Some("openrouter"), "anthropic/claude-sonnet-4")
    );
    assert_eq!(
        split_pi_model_ref("bare-model").unwrap(),
        (None, "bare-model")
    );
    assert!(split_pi_model_ref("/missing-provider").is_err());
    assert!(split_pi_model_ref("missing-model/").is_err());
}

// ---------------------------------------------------------------------------
// Local endpoint URL and model metadata handling
// ---------------------------------------------------------------------------

#[test]
fn normalizes_local_base_urls_including_v1() {
    assert_eq!(
        normalize_local_base("http://127.0.0.1:18551/v1").unwrap(),
        "http://127.0.0.1:18551/v1"
    );
    assert_eq!(
        normalize_local_base("http://127.0.0.1:18551/v1/").unwrap(),
        "http://127.0.0.1:18551/v1"
    );
    assert_eq!(
        normalize_local_base("http://127.0.0.1:18551").unwrap(),
        "http://127.0.0.1:18551/v1"
    );
    assert_eq!(
        normalize_local_base("  http://127.0.0.1:18551/api/v1/// ").unwrap(),
        "http://127.0.0.1:18551/api/v1"
    );
    assert_eq!(
        normalize_local_base("https://localhost:8443").unwrap(),
        "https://localhost:8443/v1"
    );
}

#[test]
fn rejects_unsafe_or_endpoint_specific_local_base_urls_without_echoing_secrets() {
    let embedded = normalize_local_base("http://user:sk-secret@127.0.0.1:8080/v1").unwrap_err();
    assert!(embedded.contains("embedded credentials"));
    assert!(!embedded.contains("sk-secret"));

    let query = normalize_local_base("http://127.0.0.1:8080/v1?key=sk-secret").unwrap_err();
    assert!(query.contains("query string"));
    assert!(!query.contains("sk-secret"));

    assert!(normalize_local_base("").unwrap_err().contains("empty"));
    assert!(
        normalize_local_base("127.0.0.1:8080/v1")
            .unwrap_err()
            .contains("http://")
    );
    assert!(
        normalize_local_base("http://127.0.0.1:8080/v1/chat/completions")
            .unwrap_err()
            .contains("/chat/completions")
    );
    assert!(
        normalize_local_base("http:///v1")
            .unwrap_err()
            .contains("host")
    );
}

#[test]
fn redacts_server_echoed_secrets_from_diagnostic_snippets() {
    let body = "bad key sk-test-secret-123 rejected";
    assert_eq!(
        redact_secret(body, Some("sk-test-secret-123")),
        "bad key [redacted] rejected"
    );
    assert_eq!(redact_secret(body, None), body);
    assert_eq!(redact_secret(body, Some("")), body);
    let shaped = redact_secret(
        "GET https://x.invalid/v1?api_key=query-secret&x=1 failed {\"token\":\"json-secret\"} Authorization: Bearer token-secret",
        None,
    );
    assert!(!shaped.contains("query-secret"), "{shaped}");
    assert!(!shaped.contains("json-secret"), "{shaped}");
    assert!(!shaped.contains("token-secret"), "{shaped}");
    assert!(shaped.contains("x=1"), "{shaped}");
}

#[test]
fn detects_loopback_hosts() {
    assert!(is_loopback_url("http://127.0.0.1:18551/v1"));
    assert!(is_loopback_url("http://127.0.0.2/v1"));
    assert!(is_loopback_url("http://localhost:8080/v1"));
    assert!(is_loopback_url("http://[::1]:8080/v1"));
    assert!(is_loopback_url("https://LOCALHOST/v1"));
    assert!(!is_loopback_url("http://192.168.1.20:8080/v1"));
    assert!(!is_loopback_url("http://localhost.example.com/v1"));
    assert!(!is_loopback_url("https://api.openai.com/v1"));
    assert!(!is_loopback_url("not a url"));
}

#[test]
fn parses_loom_models_payload_with_live_image_capabilities() {
    let infos = parse_local_models(LOOM_MODELS_JSON).unwrap();
    assert_eq!(infos.len(), 2);
    let qwen = find_local_model(&infos, "Qwen/Qwen4-35B-A3B").unwrap();
    assert_eq!(qwen.id, "Qwen/Qwen4-35B-A3B");
    assert_eq!(qwen.supports_image, Some(true));
    assert_eq!(qwen.context_window, Some(32768));
    assert_eq!(qwen.max_tokens, Some(32768));
    let inkling = find_local_model(&infos, "Inkling-2-Mini").unwrap();
    assert_eq!(inkling.supports_image, Some(true));
}

#[test]
fn parses_other_openai_model_list_shapes_and_capabilities() {
    let plain = parse_local_models(r#"{"data":[{"id":"a"},{"id":"b"},{"id":"a"}]}"#).unwrap();
    assert_eq!(plain.len(), 2);
    assert_eq!(plain[0].id, "a");
    assert_eq!(plain[0].supports_image, None);
    assert_eq!(plain[1].id, "b");

    let list = parse_local_models(r#"["x", "y"]"#).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[1].id, "y");

    let variants = parse_local_models(
        r#"{"models":[
            {"id":"text-only","architecture":{"input_modalities":["text"]}},
            {"id":"vision-bool","capabilities":{"vision":true}},
            {"id":"modality","architecture":{"modality":"text+image->text"}},
            {"id":"modality-text","modality":"text->text"},
            {"id":"ctx","context_window":8192,"max_completion_tokens":1024}
        ]}"#,
    )
    .unwrap();
    assert_eq!(variants[0].supports_image, Some(false));
    assert_eq!(variants[1].supports_image, Some(true));
    assert_eq!(variants[2].supports_image, Some(true));
    assert_eq!(variants[3].supports_image, Some(false));
    assert_eq!(variants[4].supports_image, None);
    assert_eq!(variants[4].context_window, Some(8192));
    assert_eq!(variants[4].max_tokens, Some(1024));
}

#[test]
fn rejects_malformed_model_lists() {
    assert!(parse_local_models("not json").is_err());
    assert!(parse_local_models("{}").is_err());
    assert!(parse_local_models(r#"{"data":"nope"}"#).is_err());
}

#[test]
fn validates_key_env_names_without_echoing_input() {
    assert!(is_valid_env_name("LOCAL_API_KEY"));
    assert!(is_valid_env_name("_key2"));
    assert!(!is_valid_env_name(""));
    assert!(!is_valid_env_name("1KEY"));
    assert!(!is_valid_env_name("BAD-NAME"));
    assert!(!is_valid_env_name("sk-secret-value"));

    let missing = LocalConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        key_env: "AERO_TEST_KEY_ENV_THAT_IS_NOT_SET_7F3A".to_string(),
    };
    let error = validate_local_key_env(&missing).unwrap_err();
    assert!(error.contains("not set"));
    assert!(!error.contains("AERO_TEST_KEY_ENV_THAT_IS_NOT_SET_7F3A"));

    for pasted_name in [
        "abcdef0123456789abcdef0123456789",
        "0123456789abcdef0123456789abcdef01234567",
        "dGhpcyBpcyBhIHNlY3JldCB0b2tlbg==",
    ] {
        let pasted = LocalConfig {
            base_url: "http://127.0.0.1:1/v1".to_string(),
            key_env: pasted_name.to_string(),
        };
        let error = validate_local_key_env(&pasted).unwrap_err();
        assert!(error.contains("invalid"), "{error}");
        assert!(!error.contains(pasted_name), "{error}");
        assert!(!error.contains(&pasted_name[..8]), "{error}");
    }

    let invalid = LocalConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        key_env: "sk-secret-value!".to_string(),
    };
    let error = validate_local_key_env(&invalid).unwrap_err();
    assert!(error.contains("invalid"));
    assert!(!error.contains("sk-secret-value"));

    // Shared validation also rejects secret-shaped stored names when present.
    let stored_shape = LocalConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        key_env: "ghp_abcdef1234567890".to_string(),
    };
    let error = validate_local_key_env(&stored_shape).unwrap_err();
    assert!(error.contains("invalid"), "{error}");
    assert!(!error.contains("ghp_abcdef"), "{error}");

    let empty = LocalConfig {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        key_env: "   ".to_string(),
    };
    assert_eq!(validate_local_key_env(&empty).unwrap(), None);
}

#[test]
fn extracts_only_single_env_references_never_literal_keys() {
    assert_eq!(single_env_ref_name("$MY_KEY").as_deref(), Some("MY_KEY"));
    assert_eq!(single_env_ref_name("${MY_KEY}").as_deref(), Some("MY_KEY"));
    assert_eq!(single_env_ref_name("local"), None);
    assert_eq!(single_env_ref_name("sk-live-secret"), None);
    assert_eq!(single_env_ref_name("!pass show key"), None);
    assert_eq!(single_env_ref_name("prefix$MY_KEY"), None);
    assert_eq!(single_env_ref_name("$BAD-NAME"), None);
    assert_eq!(
        single_env_ref_name("$abcdef0123456789abcdef0123456789"),
        None
    );
}

fn serve_redirect_once(
    status: u16,
    location: String,
    expected_path: &'static str,
) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let request = String::from_utf8_lossy(&request).to_string();
        let first_line = request.lines().next().unwrap_or("").to_string();
        assert!(
            first_line.starts_with(&format!("GET {expected_path} HTTP/")),
            "unexpected request line: {first_line}"
        );
        let reason = if status == 200 { "OK" } else { "Found" };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        request
    });
    (format!("http://{addr}"), handle)
}

fn serve_once(
    status: u16,
    body: &'static str,
    expected_path: &'static str,
) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let request = String::from_utf8_lossy(&request).to_string();
        let first_line = request.lines().next().unwrap_or("").to_string();
        assert!(
            first_line.starts_with(&format!("GET {expected_path} HTTP/")),
            "unexpected request line: {first_line}"
        );
        let reason = if status == 200 { "OK" } else { "Error" };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        request
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn discover_local_gets_v1_models_and_returns_models_without_requiring_v1_in_input() {
    let (base, handle) = serve_once(200, LOOM_MODELS_JSON, "/v1/models");
    let local = LocalConfig {
        base_url: base,
        key_env: String::new(),
    };
    let models = discover(Source::Local, &local).unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].source, Source::Local);
    assert_eq!(models[0].id, "Inkling-2-Mini");
    assert_eq!(models[0].label, "Inkling-2-Mini");
    assert_eq!(models[1].id, "Qwen/Qwen4-35B-A3B");
    let request = handle.join().unwrap();
    assert!(request.starts_with("GET /v1/models HTTP/"));
    assert!(!request.to_ascii_lowercase().contains("authorization:"));
}

#[test]
fn discover_local_keeps_existing_v1_path_and_reports_http_errors_actionably() {
    let (base, handle) = serve_once(
        200,
        r#"{"data":[{"id":"custom/vision-model"}]}"#,
        "/v1/models",
    );
    let local = LocalConfig {
        base_url: format!("{base}/v1/"),
        key_env: String::new(),
    };
    let models = discover(Source::Local, &local).unwrap();
    assert_eq!(models[0].id, "custom/vision-model");
    handle.join().unwrap();

    let (base, handle) = serve_once(401, r#"{"error":{"message":"bad key"}}"#, "/v1/models");
    let local = LocalConfig {
        base_url: format!("{base}/v1"),
        key_env: String::new(),
    };
    let error = discover(Source::Local, &local).unwrap_err().to_string();
    assert!(error.contains("rejected authentication (HTTP 401)"));
    assert!(error.contains("API key environment variable"));
    assert!(!error.contains("bad key") || error.contains("Server response"));
    handle.join().unwrap();

    let (base, handle) = serve_once(404, "not found", "/v1/models");
    let local = LocalConfig {
        base_url: format!("{base}/v1"),
        key_env: String::new(),
    };
    let error = discover(Source::Local, &local).unwrap_err().to_string();
    assert!(error.contains("HTTP 404"));
    assert!(error.contains("ends in /v1"));
    handle.join().unwrap();
}

#[test]
fn discover_local_sends_key_env_value_as_bearer_without_storing_it() {
    // Use an environment variable that always exists so the test never mutates env.
    let expected = std::env::var("PATH").expect("PATH should be set for tests");
    let (base, handle) = serve_once(200, r#"{"data":[{"id":"authed-model"}]}"#, "/v1/models");
    let local = LocalConfig {
        base_url: format!("{base}/v1"),
        key_env: "PATH".to_string(),
    };
    let models = discover(Source::Local, &local).unwrap();
    assert_eq!(models[0].id, "authed-model");
    let request = handle.join().unwrap();
    let lower = request.to_ascii_lowercase();
    assert!(
        lower.contains(&format!(
            "authorization: bearer {}",
            expected.to_ascii_lowercase()
        )),
        "request did not carry bearer from key_env"
    );
}

#[test]
fn local_models_redirect_does_not_forward_key_to_another_origin() {
    let expected = std::env::var("PATH").expect("PATH should be set for tests");
    let (target_base, target_handle) = serve_once(
        200,
        r#"{"data":[{"id":"redirected-model"}]}"#,
        "/redirected/models",
    );
    let (base, redirect_handle) = serve_redirect_once(
        302,
        format!("{target_base}/redirected/models"),
        "/v1/models",
    );
    let local = LocalConfig {
        base_url: format!("{base}/v1"),
        key_env: "PATH".to_string(),
    };
    let models = discover(Source::Local, &local).unwrap();
    assert_eq!(models[0].id, "redirected-model");

    let first = redirect_handle.join().unwrap();
    let second = target_handle.join().unwrap();
    assert!(
        first.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}",
            expected.to_ascii_lowercase()
        )),
        "initial loopback request should carry the configured bearer"
    );
    assert!(
        !second.to_ascii_lowercase().contains("authorization:"),
        "redirected request must not carry the API key"
    );
    assert!(
        !second.contains(&expected),
        "redirected request leaked the API key value"
    );
}

#[test]
fn loopback_model_probe_refuses_redirect_to_non_loopback_target() {
    for target in [
        "http://192.0.2.1:9/v1/models",
        "https://example.invalid/v1/models",
    ] {
        let (base, handle) = serve_redirect_once(302, target.to_string(), "/v1/models");
        let error = fetch_local_models(
            &format!("{base}/v1/models"),
            None,
            Duration::from_millis(500),
        )
        .unwrap_err();
        assert!(
            error.contains("Refusing to follow a redirect") && error.contains("loopback"),
            "unexpected redirect error: {error}"
        );
        handle.join().unwrap();
    }
}

#[test]
fn redirect_validation_rejects_downgrade_and_external_targets() {
    let loopback = parse_http_url("http://127.0.0.1:8080/v1/models").unwrap();
    let loopback_other = parse_http_url("http://127.0.0.2:8080/v1/models").unwrap();
    assert!(validate_redirect(&loopback, &loopback_other).is_ok());

    let external = parse_http_url("https://example.invalid/v1/models").unwrap();
    let error = validate_redirect(&loopback, &external).unwrap_err();
    assert!(error.contains("loopback"));
    assert!(error.contains("non-loopback"));

    let https = parse_http_url("https://127.0.0.1:8443/v1/models").unwrap();
    let downgraded = parse_http_url("http://127.0.0.1:8443/v1/models").unwrap();
    let error = validate_redirect(&https, &downgraded).unwrap_err();
    assert!(error.contains("downgrades HTTPS to HTTP"));

    assert!(parse_http_url("http://user:secret@127.0.0.1:8080/v1/models").is_none());
}

#[test]
fn resolves_relative_redirect_locations() {
    let base = parse_http_url("http://127.0.0.1:18551/v1/models").unwrap();
    assert_eq!(
        resolve_redirect_url(&base, "/v2/models")
            .unwrap()
            .as_string(),
        "http://127.0.0.1:18551/v2/models"
    );
    assert_eq!(
        resolve_redirect_url(&base, "models2").unwrap().as_string(),
        "http://127.0.0.1:18551/v1/models2"
    );
    assert_eq!(
        resolve_redirect_url(&base, "../v2/models")
            .unwrap()
            .as_string(),
        "http://127.0.0.1:18551/v2/models"
    );
}

#[test]
fn discover_local_errors_when_no_models_are_listed() {
    let (base, handle) = serve_once(200, r#"{"data":[]}"#, "/v1/models");
    let local = LocalConfig {
        base_url: format!("{base}/v1"),
        key_env: String::new(),
    };
    let error = discover(Source::Local, &local).unwrap_err().to_string();
    assert!(error.contains("returned no models"));
    assert!(error.contains("custom model ID"));
    handle.join().unwrap();
}

// ---------------------------------------------------------------------------
// Session-only Pi provider configuration
// ---------------------------------------------------------------------------

#[test]
fn local_compat_has_reliable_defaults_and_preserves_configured_overrides() {
    let defaults = local_compat(&[]);
    let object = defaults.as_object().unwrap();
    assert_eq!(object["supportsStore"], json!(false));
    assert_eq!(object["supportsDeveloperRole"], json!(false));
    assert_eq!(object["supportsReasoningEffort"], json!(false));
    assert_eq!(object["supportsUsageInStreaming"], json!(false));
    assert_eq!(object["supportsFinishReason"], json!(false));
    assert_eq!(object["maxTokensField"], json!("max_tokens"));
    assert_eq!(object["requiresNonNullAssistantContent"], json!(true));
    assert_eq!(object["supportsStrictMode"], json!(false));
    assert_eq!(object["supportsOpenAIGrammarTools"], json!(false));

    let configured = json!({"maxTokensField": "max_completion_tokens", "supportsStore": true});
    let merged = local_compat(&[Some(&configured)]);
    assert_eq!(merged["maxTokensField"], json!("max_completion_tokens"));
    assert_eq!(merged["supportsStore"], json!(true));
    assert_eq!(merged["supportsFinishReason"], json!(false));
}

#[test]
fn builds_private_session_provider_json_with_exact_model_id_and_env_key_reference() {
    let spec = ProviderModelSpec {
        model_id: "Qwen/Qwen4-35B-A3B",
        display_name: "Qwen/Qwen4-35B-A3B",
        base_url: "http://127.0.0.1:18552/v1",
        api: "openai-completions",
        api_key: "$LOCAL_LOOM_KEY",
        compat: local_compat(&[]),
        images: true,
        context_window: 32768,
        max_tokens: 8192,
        reasoning: false,
        extra_fields: None,
    };
    let value = build_session_models_json(&spec);
    let provider = &value["providers"][LOCAL_PROVIDER_ID];
    assert_eq!(provider["baseUrl"], json!("http://127.0.0.1:18552/v1"));
    assert_eq!(provider["api"], json!("openai-completions"));
    // Only the environment variable reference is stored, never a resolved secret.
    assert_eq!(provider["apiKey"], json!("$LOCAL_LOOM_KEY"));
    assert_eq!(provider["models"][0]["id"], json!("Qwen/Qwen4-35B-A3B"));
    assert_eq!(provider["models"][0]["input"], json!(["text", "image"]));
    assert_eq!(provider["models"][0]["contextWindow"], json!(32768));
    assert_eq!(provider["models"][0]["maxTokens"], json!(8192));
    assert!(provider.get("headers").is_none());
}

#[test]
fn session_provider_never_copies_headers_or_extra_credentials_from_model_fields() {
    let mut extra = Map::new();
    extra.insert(
        "headers".to_string(),
        json!({"Authorization": "Bearer sk-secret"}),
    );
    extra.insert("apiKey".to_string(), json!("sk-secret"));
    extra.insert("name".to_string(), json!("ignored name"));
    extra.insert("samplingParams".to_string(), json!({"temperature": 0}));
    let spec = ProviderModelSpec {
        model_id: "m",
        display_name: "m",
        base_url: "http://127.0.0.1:9/v1",
        api: "openai-completions",
        api_key: "local",
        compat: local_compat(&[]),
        images: true,
        context_window: 4096,
        max_tokens: 1024,
        reasoning: false,
        extra_fields: Some(&extra),
    };
    let value = build_session_models_json(&spec);
    let serialized = serde_json::to_string(&value).unwrap();
    assert!(!serialized.contains("sk-secret"));
    assert!(!serialized.contains("Authorization"));
    assert_eq!(
        value["providers"][LOCAL_PROVIDER_ID]["models"][0]["samplingParams"]["temperature"],
        json!(0)
    );
}

#[test]
fn session_temp_root_and_models_file_are_private() {
    let temp = create_private_tempdir("aero-pi-test-").unwrap();
    let agent_dir = write_session_agent_dir(temp.path(), &json!({"providers": {}})).unwrap();
    assert!(agent_dir.join("models.json").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(temp.path()), 0o700, "session temp root must be 0700");
        assert_eq!(mode(&agent_dir), 0o700, "session agent dir must be 0700");
        assert_eq!(
            mode(&agent_dir.join("models.json")),
            0o600,
            "session models.json must be 0600"
        );
    }
}

#[cfg(unix)]
#[test]
fn write_private_file_forces_0600_on_an_existing_permissive_file() {
    use std::os::unix::fs::PermissionsExt;
    let temp = create_private_tempdir("aero-pi-test-").unwrap();
    let path = temp.path().join("existing.json");
    fs::write(&path, b"old").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    write_private_file(&path, b"new").unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read(&path).unwrap(), b"new");
}

#[test]
fn strips_json_comments_without_touching_strings() {
    let raw = r#"{
      // a comment
      "providers": {
        "p": {"baseUrl": "http://127.0.0.1:1/v1", "note": "keep // and /* text */"}
        /* block
           comment */
      }
    }"#;
    let parsed = parse_json_with_comments(raw).unwrap();
    assert_eq!(
        parsed["providers"]["p"]["note"],
        json!("keep // and /* text */")
    );
    assert_eq!(
        parsed["providers"]["p"]["baseUrl"],
        json!("http://127.0.0.1:1/v1")
    );
}

// ---------------------------------------------------------------------------
// Image validation and temp files
// ---------------------------------------------------------------------------

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00, 0x00, 0xb5, 0x1c, 0x0c,
    0x02, 0x00, 0x00, 0x00, 0x0b, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x64, 0xf8, 0x0f, 0x00,
    0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xe3, 0x66, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44,
    0xae, 0x42, 0x60, 0x82,
];

const TINY_JPEG: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x01, 0x00, 0x60,
    0x00, 0x60, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x08, 0x06, 0x06, 0x07, 0x06, 0x05, 0x08,
    0x07, 0x07, 0x07, 0x09, 0x09, 0x08, 0x0a, 0x0c, 0x14, 0x0d, 0x0c, 0x0b, 0x0b, 0x0c, 0x19, 0x12,
    0x13, 0x0f, 0x14, 0x1d, 0x1a, 0x1f, 0x1e, 0x1d, 0x1a, 0x1c, 0x1c, 0x20, 0x24, 0x2e, 0x27, 0x20,
    0x22, 0x2c, 0x23, 0x1c, 0x1c, 0x28, 0x37, 0x29, 0x2c, 0x30, 0x31, 0x34, 0x34, 0x34, 0x1f, 0x27,
    0x39, 0x3d, 0x38, 0x32, 0x3c, 0x2e, 0x33, 0x34, 0x32, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x01,
    0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xff, 0xc4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0xff, 0xc4, 0x00, 0x14,
    0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00, 0x54, 0xdf, 0xff, 0xd9,
];

fn animated_png() -> Vec<u8> {
    // Insert an acTL chunk between IHDR and IDAT of the valid tiny PNG above.
    let mut bytes = TINY_PNG[..33].to_vec();
    bytes.extend_from_slice(&[
        0, 0, 0, 8, b'a', b'c', b'T', b'L', 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    bytes.extend_from_slice(&TINY_PNG[33..]);
    bytes
}

#[test]
fn sniffs_supported_static_images_and_rejects_animated_or_unknown_data() {
    assert_eq!(
        sniff_image_extension(TINY_PNG),
        ImageSniff::Supported("png")
    );
    assert_eq!(
        sniff_image_extension(&[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10]),
        ImageSniff::Supported("jpg")
    );
    assert_eq!(
        sniff_image_extension(b"GIF89a1234"),
        ImageSniff::Supported("gif")
    );
    assert_eq!(
        sniff_image_extension(b"RIFF\x10\x00\x00\x00WEBPVP8 "),
        ImageSniff::Supported("webp")
    );
    assert_eq!(
        sniff_image_extension(b"<svg></svg>"),
        ImageSniff::Unsupported
    );
    assert_eq!(
        sniff_image_extension(b"BM\x00\x00"),
        ImageSniff::Unsupported
    );
    assert_eq!(
        sniff_image_extension(b"\xff\xd8\xff\xf7rest"),
        ImageSniff::Unsupported
    );
    assert_eq!(
        sniff_image_extension(b"not an image"),
        ImageSniff::Unsupported
    );

    // PNG signature + IHDR then an acTL chunk before IDAT: animated PNG.
    assert_eq!(
        sniff_image_extension(&animated_png()),
        ImageSniff::AnimatedPng
    );
}

#[test]
fn prepare_images_writes_exact_bytes_to_private_temp_files() {
    let images = vec![
        Attachment {
            name: "tiny.png".to_string(),
            mime: "image/png".to_string(),
            bytes: TINY_PNG.to_vec(),
        },
        Attachment {
            name: "shot.jpg".to_string(),
            mime: "image/jpeg".to_string(),
            bytes: TINY_JPEG.to_vec(),
        },
    ];
    let prepared = prepare_images(&images).unwrap();
    assert_eq!(prepared.paths.len(), 2);
    assert_eq!(prepared.paths[0].file_name().unwrap(), "image-0.png");
    assert_eq!(prepared.paths[1].file_name().unwrap(), "image-1.jpg");
    assert_eq!(fs::read(&prepared.paths[0]).unwrap(), TINY_PNG);
    assert_eq!(fs::read(&prepared.paths[1]).unwrap(), TINY_JPEG);
    assert!(prepared.paths[0].is_absolute());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let root = prepared.paths[0].parent().unwrap();
        assert_eq!(
            fs::metadata(root).unwrap().permissions().mode() & 0o777,
            0o700,
            "image temp root must be 0700"
        );
        for path in &prepared.paths {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600,
                "image temp file must be 0600"
            );
        }
    }
}

#[test]
fn prepare_images_rejects_empty_unsupported_and_animated_attachments() {
    let empty = prepare_images(&[Attachment {
        name: "empty.png".to_string(),
        mime: "image/png".to_string(),
        bytes: vec![],
    }])
    .unwrap_err()
    .to_string();
    assert!(empty.contains("empty.png"));
    assert!(empty.contains("empty"));

    let unsupported = prepare_images(&[Attachment {
        name: "notes.txt".to_string(),
        mime: "text/plain".to_string(),
        bytes: b"hello".to_vec(),
    }])
    .unwrap_err()
    .to_string();
    assert!(unsupported.contains("notes.txt"));
    assert!(unsupported.contains("not a supported image"));
    assert!(unsupported.contains("PNG, JPEG, WebP, or GIF"));

    let animated = prepare_images(&[Attachment {
        name: "anim.png".to_string(),
        mime: "image/png".to_string(),
        bytes: animated_png(),
    }])
    .unwrap_err()
    .to_string();
    assert!(animated.contains("anim.png"));
    assert!(animated.contains("animated PNG"));

    let prepared = prepare_images(&[]).unwrap();
    assert!(prepared.paths.is_empty());
}

// ---------------------------------------------------------------------------
// Command construction and read-only/build access separation
// ---------------------------------------------------------------------------

fn args_of(cmd: &Command) -> Vec<String> {
    cmd.get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

#[test]
fn ask_command_is_read_only_and_build_command_trusts_workspace_tools() {
    let image_path = PathBuf::from("/tmp/aero-pi-images-test/image-0.png");
    let invocation = PiInvocation {
        provider: Some("loom-qwen".to_string()),
        model: Some("Qwen/Qwen4-35B-A3B".to_string()),
        agent_dir: None,
    };
    let ask = build_run_command(
        Path::new("/tmp/aero-workspace"),
        &Access::Ask,
        &invocation,
        std::slice::from_ref(&image_path),
    );
    let ask_args = args_of(&ask);
    assert_eq!(
        &ask_args[0..5],
        ["--mode", "json", "--print", "--no-session", "--offline"]
    );
    for flag in [
        "--no-extensions",
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--no-approve",
    ] {
        assert!(
            ask_args.iter().any(|arg| arg == flag),
            "missing {flag} in {ask_args:?}"
        );
    }
    assert!(!ask_args.iter().any(|arg| arg == "--approve"));
    assert_eq!(arg_after(&ask_args, "--tools"), Some("read,grep,find,ls"));
    assert_eq!(
        arg_after(&ask_args, "--exclude-tools"),
        Some("mcp__*,bash,edit,write,powershell")
    );
    assert_eq!(arg_after(&ask_args, "--provider"), Some("loom-qwen"));
    assert_eq!(arg_after(&ask_args, "--model"), Some("Qwen/Qwen4-35B-A3B"));
    assert_eq!(
        ask_args.last().map(String::as_str),
        Some("@/tmp/aero-pi-images-test/image-0.png")
    );
    assert!(!ask_args.iter().any(|arg| arg == "--api-key"));

    let build = build_run_command(
        Path::new("/tmp/aero-workspace"),
        &Access::Build,
        &invocation,
        &[],
    );
    let build_args = args_of(&build);
    assert!(build_args.iter().any(|arg| arg == "--approve"));
    assert!(!build_args.iter().any(|arg| arg == "--no-approve"));
    assert_eq!(
        arg_after(&build_args, "--tools"),
        Some("read,bash,edit,write,grep,find,ls")
    );
    assert_eq!(arg_after(&build_args, "--exclude-tools"), Some("mcp__*"));
    // Build also avoids loading arbitrary extensions/skills/MCP servers.
    for flag in [
        "--no-extensions",
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
    ] {
        assert!(
            build_args.iter().any(|arg| arg == flag),
            "missing {flag} in {build_args:?}"
        );
    }
    assert!(!build_args.iter().any(|arg| arg == "--api-key"));
}

#[test]
fn default_model_invocation_omits_provider_and_model_flags() {
    let invocation = PiInvocation {
        provider: None,
        model: None,
        agent_dir: None,
    };
    let cmd = build_run_command(
        Path::new("/tmp/aero-workspace"),
        &Access::Ask,
        &invocation,
        &[],
    );
    let args = args_of(&cmd);
    assert!(!args.iter().any(|arg| arg == "--provider"));
    assert!(!args.iter().any(|arg| arg == "--model"));
    assert!(args.iter().any(|arg| arg == "--mode"));
}

#[test]
fn isolated_invocation_sets_private_agent_dir_env_not_arguments() {
    let invocation = PiInvocation {
        provider: Some(LOCAL_PROVIDER_ID.to_string()),
        model: Some("Qwen/Qwen4-35B-A3B".to_string()),
        agent_dir: Some(PathBuf::from("/tmp/aero-pi-agent-123/agent")),
    };
    let cmd = build_run_command(
        Path::new("/tmp/aero-workspace"),
        &Access::Ask,
        &invocation,
        &[],
    );
    let envs: Vec<(String, Option<String>)> = cmd
        .get_envs()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    let agent_dir = envs
        .iter()
        .find(|(key, _)| key == "PI_CODING_AGENT_DIR")
        .and_then(|(_, value)| value.as_deref());
    assert_eq!(agent_dir, Some("/tmp/aero-pi-agent-123/agent"));
    let offline = envs
        .iter()
        .find(|(key, _)| key == "PI_OFFLINE")
        .and_then(|(_, value)| value.as_deref());
    assert_eq!(offline, Some("1"));
    let args = args_of(&cmd);
    assert!(!args.iter().any(|arg| arg.contains("PI_CODING_AGENT_DIR")));
    assert!(
        !args
            .iter()
            .any(|arg| arg.contains("apiKey") || arg.contains("api-key"))
    );
}

// ---------------------------------------------------------------------------
// Streaming event parsing
// ---------------------------------------------------------------------------

#[test]
fn streams_text_deltas_without_duplicating_final_message_text() {
    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"session","version":3,"id":"s","timestamp":"t","cwd":"/w"}"#,
        r#"{"type":"agent_start"}"#,
        r#"{"type":"message_start","message":{"role":"assistant","content":[],"stopReason":"pending"}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_start","contentIndex":0}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hello "}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"world"}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_end","contentIndex":0,"content":"Hello world"}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Hello world"}],"stopReason":"stop"}}"#,
        r#"{"type":"agent_end","messages":[],"willRetry":false}"#,
        r#"{"type":"agent_settled","aborted":false}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(
        events,
        vec![
            TestEvent::Text("Hello ".to_string()),
            TestEvent::Text("world".to_string())
        ]
    );
    assert_eq!(parser.finish(), Ok(()));
}

#[test]
fn falls_back_to_final_message_text_only_when_no_text_was_streamed() {
    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hidden"},{"type":"text","text":"Final answer."}],"stopReason":"stop"}}"#,
        r#"{"type":"agent_settled","aborted":false}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(events, vec![TestEvent::Text("Final answer.".to_string())]);
    assert_eq!(parser.finish(), Ok(()));
}

#[test]
fn text_end_without_deltas_is_used_once() {
    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_end","contentIndex":0,"content":"From text_end"}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"From text_end"}],"stopReason":"stop"}}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(events, vec![TestEvent::Text("From text_end".to_string())]);
    assert_eq!(parser.finish(), Ok(()));
}

#[test]
fn agent_end_messages_are_a_last_resort_fallback() {
    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"agent_start"}"#,
        r#"{"type":"agent_end","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":[{"type":"text","text":"Recovered final text"}],"stopReason":"stop"}],"willRetry":false}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(
        events,
        vec![TestEvent::Text("Recovered final text".to_string())]
    );
    assert_eq!(parser.finish(), Ok(()));
}

#[test]
fn parses_tool_execution_events_and_errors() {
    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"tool_execution_start","toolCallId":"call_1","toolName":"bash","args":{"command":"echo hi > tool.txt"}}"#,
        r#"{"type":"tool_execution_start","toolCallId":"call_2","toolName":"read","args":{"path":"src/main.rs"}}"#,
        r#"{"type":"tool_execution_start","toolCallId":"call_3","toolName":"grep","args":{"pattern":"TODO","path":"src"}}"#,
        r#"{"type":"tool_execution_start","toolCallId":"call_4","toolName":"custom_tool","args":{"a":1}}"#,
        r#"{"type":"tool_execution_end","toolCallId":"call_4","toolName":"custom_tool","args":{"a":1},"result":{"content":[{"type":"text","text":"boom\n  happened"}]},"isError":true}"#,
        r#"{"type":"tool_execution_end","toolCallId":"call_1","toolName":"bash","result":{"content":[{"type":"text","text":"ok"}]},"isError":false}"#,
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Done"}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Done"}],"stopReason":"stop"}}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(
        events,
        vec![
            TestEvent::Tool("bash: echo hi > tool.txt".to_string()),
            TestEvent::Tool("read: src/main.rs".to_string()),
            TestEvent::Tool("grep: TODO in src".to_string()),
            TestEvent::Tool("custom_tool: {\"a\":1}".to_string()),
            TestEvent::Status("Tool custom_tool failed: boom happened".to_string()),
            TestEvent::Text("Done".to_string()),
        ]
    );
    assert_eq!(parser.finish(), Ok(()));
}

#[test]
fn failure_exiting_zero_is_detected_and_classified_as_auth_error() {
    let mut parser = PiStreamParser::default();
    // This is the real Pi event sequence for a 401 response: Pi exits 0, stderr is empty,
    // and the only failure signal is message_end.stopReason == "error".
    let lines = [
        r#"{"type":"session","version":3,"id":"s","timestamp":"t","cwd":"/w"}"#,
        r#"{"type":"agent_start"}"#,
        r#"{"type":"message_start","message":{"role":"assistant","content":[],"stopReason":"pending"}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"401: {\"message\":\"Invalid API key\"}"}}"#,
        r#"{"type":"turn_end","message":{"role":"assistant","content":[],"stopReason":"error"},"toolResults":[]}"#,
        r#"{"type":"agent_end","messages":[],"willRetry":false}"#,
        r#"{"type":"agent_settled","aborted":false}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert!(events.is_empty());
    let failure = parser.terminal_failure().unwrap();
    assert_eq!(
        failure,
        PiStreamError::Provider("401: {\"message\":\"Invalid API key\"}".to_string())
    );
    let message = format_pi_failure("loom-qwen/Qwen/Qwen4-35B-A3B", failure, false);
    assert!(message.contains("Authentication failed"));
    assert!(message.contains("pi auth check"));
    assert!(message.contains("401"));
}

#[test]
fn image_rejection_errors_include_actionable_vision_guidance() {
    let failure = PiStreamError::Provider(
        "400: {\"error\":{\"message\":\"image input is not supported by this model\"}}".to_string(),
    );
    let message = format_pi_failure("local-model", failure, true);
    assert!(message.contains("could not accept the attached image"));
    assert!(message.contains("vision-capable"));
}

#[test]
fn rate_limit_retries_emit_status_and_eventual_failure_is_reported() {
    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"429: rate limit"}}"#,
        r#"{"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":2000,"errorMessage":"429: rate limit"}"#,
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"429: rate limit"}}"#,
        r#"{"type":"auto_retry_end","success":false,"attempt":3,"finalError":"429: rate limit"}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(events.len(), 1);
    assert!(
        matches!(&events[0], TestEvent::Status(text) if text.contains("retrying (attempt 1/3)") && text.contains("429: rate limit"))
    );
    let failure = parser.terminal_failure().unwrap();
    assert_eq!(
        failure,
        PiStreamError::Provider("429: rate limit".to_string())
    );
    let message = format_pi_failure("m", failure, false);
    assert!(message.contains("rate-limiting"));
    assert!(message.contains("Wait and retry"));
}

#[test]
fn successful_retry_clears_prior_failure_and_streams_final_text() {
    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"429: rate limit"}}"#,
        r#"{"type":"agent_end","messages":[],"willRetry":true}"#,
        r#"{"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":2000,"errorMessage":"429: rate limit"}"#,
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Recovered"}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Recovered"}],"stopReason":"stop"}}"#,
        r#"{"type":"auto_retry_end","success":true,"attempt":1}"#,
        r#"{"type":"agent_settled","aborted":false}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(text_events(&events), "Recovered");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, TestEvent::Status(_)))
    );
    assert_eq!(parser.terminal_failure(), None);
    assert_eq!(parser.finish(), Ok(()));
}

#[test]
fn length_and_abort_stop_reasons_become_errors_but_partial_text_is_kept() {
    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Partial"}],"stopReason":"length"}}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(text_events(&events), "Partial");
    let failure = parser.terminal_failure().unwrap();
    let message = format_pi_failure("m", failure, false);
    assert!(message.contains("output token limit"));
    assert!(message.contains("incomplete"));

    let mut parser = PiStreamParser::default();
    let lines = [
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"aborted","errorMessage":"Request was aborted"}}"#,
    ];
    let _ = feed(&mut parser, &lines);
    let failure = parser.terminal_failure().unwrap();
    assert_eq!(
        failure,
        PiStreamError::Aborted("Request was aborted".to_string())
    );
    assert!(format_pi_failure("m", failure, false).contains("was aborted"));
}

#[test]
fn non_json_or_empty_output_is_reported_as_unexpected_or_no_response() {
    let mut parser = PiStreamParser::default();
    let events = feed(&mut parser, &["Error: something printed to stdout"]);
    assert!(events.is_empty());
    let failure = parser.finish().unwrap_err();
    assert!(
        matches!(&failure, PiStreamError::UnexpectedOutput(text) if text.contains("Error: something"))
    );
    let message = format_pi_failure("m", failure, false);
    assert!(message.contains("unexpected non-JSON output"));
    assert!(message.contains("--mode json"));

    let parser = PiStreamParser::default();
    let failure = parser.finish().unwrap_err();
    assert!(matches!(failure, PiStreamError::NoResponse(_)));
    let message = format_pi_failure("m", failure, false);
    assert!(message.contains("without returning a usable assistant response"));
    assert!(message.contains("pi --list-models"));
}

#[test]
fn ignores_malformed_or_unrelated_lines_when_a_json_response_exists() {
    let mut parser = PiStreamParser::default();
    let lines = [
        "some extension noise",
        r#"{"type":"session","version":3,"id":"s"}"#,
        r#"{"type":"message_start","message":{"role":"user","content":"hi"}}"#,
        r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"secret thought"}}"#,
        r#"{"type":"message_update","usage":{},"assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"Answer"}}"#,
        r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"secret thought"},{"type":"text","text":"Answer"}],"stopReason":"stop"}}"#,
    ];
    let events = feed(&mut parser, &lines);
    assert_eq!(events, vec![TestEvent::Text("Answer".to_string())]);
    assert_eq!(parser.finish(), Ok(()));
}

// ---------------------------------------------------------------------------
// Error and tool-activity formatting
// ---------------------------------------------------------------------------

#[test]
fn classifies_common_pi_failure_messages() {
    let network = classify_pi_error("m", "Connection error: fetch failed (ECONNREFUSED)", false);
    assert!(network.contains("Could not reach the model server"));
    assert!(network.contains("/v1"));

    let model = classify_pi_error("m", "404: model not found", false);
    assert!(model.contains("was not found"));
    assert!(model.contains("model ID"));

    let context = classify_pi_error("m", "maximum context length exceeded", false);
    assert!(context.contains("context window"));

    let flags = classify_pi_error("m", "Unknown option: --no-session", false);
    assert!(flags.contains("rejected the command-line flags"));
    assert!(flags.contains("Pi 1.10"));

    let generic = classify_pi_error("m", "something odd", false);
    assert_eq!(generic, "Pi reported an error for model 'm': something odd");
}

#[test]
fn formats_tool_activity_without_dumping_file_contents() {
    assert_eq!(
        format_tool_activity(
            "write",
            Some(&json!({"path": "a.txt", "content": "huge secret body"}))
        ),
        "write: a.txt"
    );
    assert_eq!(
        format_tool_activity("edit", Some(&json!({"path": "src/lib.rs"}))),
        "edit: src/lib.rs"
    );
    assert_eq!(
        format_tool_activity("bash", Some(&json!({"command": "echo  hi\n> out"}))),
        "bash: echo hi > out"
    );
    assert_eq!(format_tool_activity("ls", Some(&json!({}))), "ls: .");
    assert_eq!(format_tool_activity("read", None), "read");
}

#[test]
fn prepare_images_rejects_truncated_image_data_that_pi_would_silently_omit() {
    // Signature + IHDR only: magic sniff succeeds, but the PNG has no IDAT/IEND and
    // would be dropped by Pi's image normalization if passed through.
    let truncated = &TINY_PNG[..33];
    assert_eq!(
        sniff_image_extension(truncated),
        ImageSniff::Supported("png")
    );
    let error = prepare_images(&[Attachment {
        name: "broken.png".to_string(),
        mime: "image/png".to_string(),
        bytes: truncated.to_vec(),
    }])
    .unwrap_err()
    .to_string();
    assert!(error.contains("broken.png"));
    assert!(error.contains("not a valid PNG image"));
}

// ---------------------------------------------------------------------------
// Tool-free proposal path
// ---------------------------------------------------------------------------

#[test]
fn proposal_command_structurally_disables_tools_and_ambient_context() {
    let invocation = PiInvocation {
        provider: Some("loom-qwen".to_string()),
        model: Some("Qwen/Qwen4-35B-A3B".to_string()),
        agent_dir: None,
    };
    let cmd = build_run_command_with_mode(
        Path::new("/tmp/aero-proposal-workspace"),
        PiRunMode::Proposal,
        &invocation,
        &[],
    );
    let args = args_of(&cmd);
    assert_eq!(
        &args[0..5],
        ["--mode", "json", "--print", "--no-session", "--offline"]
    );
    for flag in [
        "--no-extensions",
        "--no-mcp",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--no-approve",
        "--no-context-files",
        "--no-tools",
    ] {
        assert!(
            args.iter().any(|arg| arg == flag),
            "missing proposal flag {flag} in {args:?}"
        );
    }
    assert_eq!(arg_after(&args, "--exclude-tools"), Some("*"));
    assert_eq!(
        arg_after(&args, "--system-prompt"),
        Some(PROPOSAL_SYSTEM_PROMPT)
    );
    assert_eq!(arg_after(&args, "--append-system-prompt"), Some(""));
    assert!(!args.iter().any(|arg| arg == "--approve"));
    assert!(!args.iter().any(|arg| arg == "--tools"));
    assert!(
        !args
            .iter()
            .any(|arg| arg.contains("read,grep") || arg.contains("bash,edit")),
        "proposal command must not expose Ask/Build tool allowlists: {args:?}"
    );
    assert_eq!(arg_after(&args, "--provider"), Some("loom-qwen"));
    assert_eq!(arg_after(&args, "--model"), Some("Qwen/Qwen4-35B-A3B"));

    // Typical terminal-event modes stay independent of access profiles by
    // construction: `PiRunMode::Proposal` has no Access variant.
    let ask_cmd = build_run_command(
        Path::new("/tmp/aero-proposal-workspace"),
        &Access::Ask,
        &invocation,
        &[],
    );
    assert_ne!(args_of(&ask_cmd), args);
}

#[test]
fn proposal_parser_rejects_tool_execution_and_tool_call_events() {
    let mut parser = PiStreamParser::proposal();
    let events = feed(
        &mut parser,
        &[
            r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"bash","args":{"command":"touch /tmp/x"}}"#,
        ],
    );
    assert!(
        events.is_empty(),
        "tool execution must not emit: {events:?}"
    );
    assert_eq!(parser.proposal_tool_violation(), Some("bash"));
    assert!(matches!(
        parser.terminal_failure(),
        Some(PiStreamError::ToolBlocked(_))
    ));
    let message = format_pi_failure(
        "provider/model",
        parser.terminal_failure().expect("tool failure"),
        false,
    );
    assert!(message.contains("structurally tool-free"), "{message}");
    assert!(message.contains("bash"), "{message}");

    let mut parser = PiStreamParser::proposal();
    let events = feed(
        &mut parser,
        &[
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read","arguments":{"path":"secret.txt"}}],"stopReason":"toolUse"}}"#,
        ],
    );
    assert!(events.is_empty());
    assert_eq!(parser.proposal_tool_violation(), Some("tool call"));
    assert!(parser.finish().is_err());

    // Ordinary Ask/Build parsing still accepts tool activity.
    let mut ordinary = PiStreamParser::default();
    let events = feed(
        &mut ordinary,
        &[
            r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"read","args":{"path":"a.txt"}}"#,
        ],
    );
    assert_eq!(events, vec![TestEvent::Tool("read: a.txt".to_string())]);
}

#[test]
fn proposal_parser_rejects_tool_use_stop_reason_without_tool_call_content() {
    for (label, line) in [
        (
            "missing content",
            r#"{"type":"message_end","message":{"role":"assistant","stopReason":"toolUse"}}"#,
        ),
        (
            "empty content",
            r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"toolUse"}}"#,
        ),
        (
            "text only content with toolUse",
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"I will read the file first."}],"stopReason":"toolUse"}}"#,
        ),
        (
            "snake case equivalent",
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Calling a tool."}],"stopReason":"tool_use"}}"#,
        ),
        (
            "plural equivalent",
            r#"{"type":"message_end","message":{"role":"assistant","content":"Plain text","stopReason":"tool_calls"}}"#,
        ),
    ] {
        let mut parser = PiStreamParser::proposal();
        let events = feed(&mut parser, &[line]);
        assert!(
            events.is_empty(),
            "{label}: tool-use stop reason must not emit text or tool events: {events:?}"
        );
        assert_eq!(
            parser.proposal_tool_violation(),
            Some("tool call"),
            "{label}"
        );
        let failure = parser.terminal_failure().expect("tool violation failure");
        assert!(matches!(failure, PiStreamError::ToolBlocked(_)), "{label}");
        assert!(parser.finish().is_err(), "{label}");

        // The ordinary Ask/Build parser still accepts the same message.
        let mut ordinary = PiStreamParser::default();
        let _ = feed(&mut ordinary, &[line]);
        assert_eq!(ordinary.proposal_tool_violation(), None, "{label}");
        assert_eq!(ordinary.finish(), Ok(()), "{label}");
    }
}

// ---------------------------------------------------------------------------
// Authenticated loopback image capability probe
// ---------------------------------------------------------------------------

const LOOPBACK_VISION_MODELS: &str = r#"{
  "data": [{
    "id": "vision-model",
    "architecture": {"input_modalities": ["text", "image"]},
    "context_length": 8192,
    "limits": {"max_output_tokens": 2048}
  }]
}"#;

#[test]
fn resolve_pi_loopback_for_images_sends_named_env_key_only_when_configured() {
    let temp = create_private_tempdir("aero-pi-loopback-auth-test-").unwrap();
    let expected = std::env::var("PATH").expect("PATH should be set for tests");

    let (base, handle) = serve_once(200, LOOPBACK_VISION_MODELS, "/v1/models");
    let configured = json!({
        "providers": {
            "acme": {
                "baseUrl": base.as_str(),
                "apiKey": "$PATH",
                "models": [{
                    "id": "vision-model",
                    "name": "Vision Model",
                    "input": ["text", "image"]
                }]
            }
        }
    });
    fs::write(
        temp.path().join("models.json"),
        serde_json::to_vec(&configured).unwrap(),
    )
    .unwrap();
    let value = resolve_pi_loopback_for_images_in(temp.path(), "acme", "vision-model")
        .expect("authenticated loopback probe should succeed");
    let request = handle.join().unwrap();
    let lower = request.to_ascii_lowercase();
    assert!(
        lower.contains(&format!(
            "authorization: bearer {}",
            expected.to_ascii_lowercase()
        )),
        "authenticated loopback /models probe should use the named key env var; request:\n{request}"
    );
    assert_eq!(
        value["providers"][LOCAL_PROVIDER_ID]["baseUrl"],
        json!(format!("{base}/v1"))
    );
    assert_eq!(
        value["providers"][LOCAL_PROVIDER_ID]["apiKey"],
        json!("$PATH"),
        "resolved session config must keep only the env var reference"
    );

    // When no named env reference is configured, no Authorization is sent.
    let (base, handle) = serve_once(200, LOOPBACK_VISION_MODELS, "/v1/models");
    let unconfigured = json!({
        "providers": {
            "acme": {
                "baseUrl": base.as_str(),
                "models": [{
                    "id": "vision-model",
                    "name": "Vision Model",
                    "input": ["text", "image"]
                }]
            }
        }
    });
    fs::write(
        temp.path().join("models.json"),
        serde_json::to_vec(&unconfigured).unwrap(),
    )
    .unwrap();
    resolve_pi_loopback_for_images_in(temp.path(), "acme", "vision-model")
        .expect("unauthenticated loopback probe should succeed");
    let request = handle.join().unwrap();
    assert!(
        !request.to_ascii_lowercase().contains("authorization:"),
        "unconfigured loopback probe must not send Authorization; request:\n{request}"
    );
}

#[test]
fn resolve_pi_loopback_for_images_keeps_redirect_protections_with_env_key() {
    let temp = create_private_tempdir("aero-pi-loopback-redirect-test-").unwrap();
    let (base, handle) = serve_redirect_once(
        302,
        "https://example.invalid/v1/models".to_string(),
        "/v1/models",
    );
    let configured = json!({
        "providers": {
            "acme": {
                "baseUrl": format!("{base}/v1"),
                "apiKey": "$PATH",
                "models": [{
                    "id": "vision-model",
                    "name": "Vision Model",
                    "input": ["text", "image"]
                }]
            }
        }
    });
    fs::write(
        temp.path().join("models.json"),
        serde_json::to_vec(&configured).unwrap(),
    )
    .unwrap();
    let failure = resolve_pi_loopback_for_images_in(temp.path(), "acme", "vision-model")
        .expect_err("loopback redirect to non-loopback must be refused");
    assert!(
        failure.reason.contains("Refusing to follow a redirect"),
        "{failure:?}"
    );
    assert!(failure.reason.contains("loopback"), "{failure:?}");
    let request = handle.join().unwrap();
    let lower = request.to_ascii_lowercase();
    assert!(
        lower.contains("authorization: bearer "),
        "initial authenticated loopback request should carry bearer; request:\n{request}"
    );
}

// ---------------------------------------------------------------------------
// Cancellation of blocking preflights / probes
// ---------------------------------------------------------------------------

fn test_pi_context() -> (RunContext, std::sync::Arc<super::super::Shared>) {
    let (tx, _rx) = std::sync::mpsc::channel();
    let shared = std::sync::Arc::new(super::super::Shared::new(tx, Vec::new()));
    (
        RunContext {
            shared: shared.clone(),
        },
        shared,
    )
}

#[cfg(unix)]
fn wait_for_test_marker(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    path.exists()
}

#[cfg(unix)]
fn write_fake_pi_script(dir: &Path, started: &Path, marker: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-pi-preflight");
    let body = format!(
        "#!/bin/sh\nprintf started > \"{}\"\n(sleep 0.7; printf alive > \"{}\") &\nwait\n",
        started.display(),
        marker.display()
    );
    fs::write(&script, body).unwrap();
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    script
}

#[cfg(unix)]
#[test]
fn cancel_during_pi_version_preflight_kills_blocking_process() {
    let dir = create_private_tempdir("aero-pi-version-cancel-").unwrap();
    let started = dir.path().join("started");
    let marker = dir.path().join("survived");
    let program = write_fake_pi_script(dir.path(), &started, &marker);
    let (ctx, shared) = test_pi_context();
    let worker_ctx = ctx.clone();
    let worker_program = program.clone();
    let handle = thread::spawn(move || ensure_pi_installed(&worker_program, Some(&worker_ctx)));
    assert!(
        wait_for_test_marker(&started, Duration::from_secs(3)),
        "fake pi --version did not start"
    );
    let cancel_at = Instant::now();
    shared.cancel();
    let result = handle.join().unwrap();
    assert!(result.is_err(), "cancelled version preflight must fail");
    assert!(
        cancel_at.elapsed() < Duration::from_secs(2),
        "version preflight cancellation took too long: {:?}",
        cancel_at.elapsed()
    );
    thread::sleep(Duration::from_millis(800));
    assert!(
        !marker.exists(),
        "pi --version process group survived cancel"
    );
}

#[cfg(unix)]
#[test]
fn cancel_during_pi_list_models_preflight_kills_blocking_process() {
    let dir = create_private_tempdir("aero-pi-list-cancel-").unwrap();
    let started = dir.path().join("started");
    let marker = dir.path().join("survived");
    let program = write_fake_pi_script(dir.path(), &started, &marker);
    let (ctx, shared) = test_pi_context();
    let worker_ctx = ctx.clone();
    let worker_program = program.clone();
    let handle = thread::spawn(move || list_pi_models(&worker_program, Some(&worker_ctx)));
    assert!(
        wait_for_test_marker(&started, Duration::from_secs(3)),
        "fake pi --list-models did not start"
    );
    let cancel_at = Instant::now();
    shared.cancel();
    let result = handle.join().unwrap();
    assert!(result.is_err(), "cancelled list preflight must fail");
    assert!(
        cancel_at.elapsed() < Duration::from_secs(2),
        "list preflight cancellation took too long: {:?}",
        cancel_at.elapsed()
    );
    thread::sleep(Duration::from_millis(800));
    assert!(
        !marker.exists(),
        "pi --list-models process group survived cancel"
    );
}

#[test]
fn cancel_during_http_probe_returns_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = accepted_tx.send(());
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
        thread::sleep(Duration::from_millis(600));
    });
    let (ctx, shared) = test_pi_context();
    let worker_ctx = ctx.clone();
    let url = format!("http://{addr}/v1/models");
    let handle =
        thread::spawn(move || http_get_text(&url, None, Duration::from_secs(5), Some(&worker_ctx)));
    accepted_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("probe request did not reach the loopback server");
    let cancel_at = Instant::now();
    shared.cancel();
    let result = handle.join().unwrap();
    assert_eq!(result.unwrap_err(), "cancelled");
    assert!(
        cancel_at.elapsed() < Duration::from_millis(600),
        "HTTP probe cancellation took too long: {:?}",
        cancel_at.elapsed()
    );
    let _ = server.join();
}

#[cfg(unix)]
#[test]
fn cancelled_probe_does_not_launch_pi() {
    let dir = create_private_tempdir("aero-pi-probe-cancel-run-").unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let ran_marker = dir.path().join("pi-ran");
    use std::os::unix::fs::PermissionsExt;
    let program = dir.path().join("fake-pi-run");
    fs::write(
        &program,
        format!(
            "#!/bin/sh\nprintf ran > \"{}\"\nexit 0\n",
            ran_marker.display()
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&program).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&program, permissions).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = accepted_tx.send(());
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
        thread::sleep(Duration::from_millis(700));
    });

    let mut png = Vec::new();
    let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let request = Request {
        model: Model {
            source: Source::Local,
            id: "vision-model".to_string(),
            label: "vision-model".to_string(),
        },
        workspace,
        prompt: "Describe the image".to_string(),
        images: vec![Attachment {
            name: "shot.png".to_string(),
            mime: "image/png".to_string(),
            bytes: png,
        }],
        access: Access::Ask,
        local: LocalConfig {
            base_url: format!("http://{addr}/v1"),
            key_env: String::new(),
        },
    };
    let (ctx, shared) = test_pi_context();
    let worker_ctx = ctx.clone();
    let worker_program = program.clone();
    let handle = thread::spawn(move || {
        run_local(
            &request,
            &worker_ctx,
            PiRunMode::Access(Access::Ask),
            &worker_program,
        )
    });
    accepted_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("probe did not reach server");
    let cancel_at = Instant::now();
    shared.cancel();
    let result = handle.join().unwrap();
    assert!(result.is_err(), "cancelled run must fail");
    let message = format!("{:#}", result.unwrap_err());
    assert!(
        message.to_lowercase().contains("cancel"),
        "unexpected cancellation error: {message}"
    );
    assert!(
        cancel_at.elapsed() < Duration::from_secs(1),
        "cancelled probe run took too long: {:?}",
        cancel_at.elapsed()
    );
    assert!(
        !ran_marker.exists(),
        "cancelled HTTP probe still launched Pi"
    );
    let _ = server.join();
}

#[test]
fn cancellable_local_discovery_honors_cancel_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = accepted_tx.send(());
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
        thread::sleep(Duration::from_millis(700));
    });
    let local = LocalConfig {
        base_url: format!("http://{addr}/v1"),
        key_env: String::new(),
    };
    let cancel = CancellationHandle::new();
    let worker_cancel = cancel.clone();
    let handle =
        thread::spawn(move || discover_cancellable(Source::Local, &local, Some(&worker_cancel)));
    accepted_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("local discovery probe did not reach server");
    let cancel_at = Instant::now();
    cancel.cancel();
    let error = handle
        .join()
        .expect("discovery worker panicked")
        .expect_err("cancelled local discovery must fail");
    let message = format!("{error:#}");
    assert!(
        message.to_ascii_lowercase().contains("cancel"),
        "unexpected cancellation error: {message}"
    );
    assert!(
        cancel_at.elapsed() < Duration::from_millis(500),
        "local discovery cancellation took too long: {:?}",
        cancel_at.elapsed()
    );
    let _ = server.join();
}

#[test]
fn parser_bounds_tracked_content_indices_per_assistant_message() {
    let mut parser = PiStreamParser::default();
    feed(
        &mut parser,
        &[r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#],
    );
    let lines: Vec<String> = (0..(MAX_TRACKED_CONTENT_INDICES + 50))
        .map(|index| {
            format!(
                r#"{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","contentIndex":{index},"delta":"x"}}}}"#
            )
        })
        .collect();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let events = feed(&mut parser, &refs);
    assert_eq!(events.len(), MAX_TRACKED_CONTENT_INDICES + 50);
    assert!(
        parser.assistant_text_delta_indices.len() <= MAX_TRACKED_CONTENT_INDICES,
        "indices were not bounded"
    );
    assert_eq!(
        parser.assistant_text_delta_indices.len(),
        MAX_TRACKED_CONTENT_INDICES
    );
    assert_eq!(
        parser.assistant_text_delta_order.len(),
        MAX_TRACKED_CONTENT_INDICES
    );

    // A new assistant message clears the per-message index history.
    feed(
        &mut parser,
        &[r#"{"type":"message_start","message":{"role":"assistant","content":[]}}"#],
    );
    assert!(parser.assistant_text_delta_indices.is_empty());
    assert!(parser.assistant_text_delta_order.is_empty());
}

#[test]
fn cancellable_local_http_enforces_overall_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
        thread::sleep(Duration::from_millis(700));
    });
    let cancel = CancellationHandle::new();
    let url = format!("http://{addr}/v1/models");
    let started = Instant::now();
    let error = http_get_text(&url, None, Duration::from_millis(200), Some(&cancel))
        .expect_err("stalled local HTTP probe must hit its deadline");
    let elapsed = started.elapsed();
    assert!(
        error.contains("timed out"),
        "unexpected deadline error: {error}"
    );
    assert!(
        elapsed >= Duration::from_millis(120) && elapsed < Duration::from_millis(600),
        "local HTTP deadline not enforced promptly: {elapsed:?}"
    );
    let _ = server.join();
}

#[test]
fn cancelled_local_http_handle_refuses_late_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let cancel = CancellationHandle::new();
    cancel.cancel();
    let url = format!("http://{addr}/v1/models");
    let error = http_get_text(&url, None, Duration::from_secs(2), Some(&cancel))
        .expect_err("cancelled handle must refuse a late HTTP probe");
    assert!(error.contains("cancelled"), "unexpected error: {error}");
    thread::sleep(Duration::from_millis(100));
    assert!(
        listener.accept().is_err(),
        "cancelled HTTP probe still connected to the local server"
    );
}

#[cfg(target_os = "linux")]
fn active_local_probe_threads() -> usize {
    let entries = match fs::read_dir("/proc/self/task") {
        Ok(entries) => entries,
        Err(_) => return 0,
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            fs::read_to_string(entry.path().join("comm"))
                .map(|name| name.trim().starts_with("aero-local-prob"))
                .unwrap_or(false)
        })
        .count()
}

#[cfg(not(target_os = "linux"))]
fn active_local_probe_threads() -> usize {
    0
}

fn spawn_hanging_loopback_server(
    connections: usize,
) -> (
    std::net::SocketAddr,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Receiver<()>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        for _ in 0..connections {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = accepted_tx.send(());
            let closed_tx = closed_tx.clone();
            thread::spawn(move || {
                let mut buf = [0u8; 1024];
                // Wait for the request, then keep the connection open without
                // responding until the client closes it.
                let _ = stream.read(&mut buf);
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                let _ = closed_tx.send(());
            });
        }
    });
    (addr, accepted_rx, closed_rx, server)
}

#[test]
fn repeated_cancelled_local_probes_close_connections_and_bound_workers() {
    let baseline = active_local_probe_threads();
    let (addr, accepted_rx, closed_rx, server) = spawn_hanging_loopback_server(5);
    let url = format!("http://{addr}/v1/models");
    for _ in 0..5 {
        let cancel = CancellationHandle::new();
        let worker_cancel = cancel.clone();
        let worker_url = url.clone();
        let handle = thread::spawn(move || {
            http_get_text(
                &worker_url,
                None,
                Duration::from_secs(5),
                Some(&worker_cancel),
            )
        });
        accepted_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("hanging local probe did not connect");
        let cancel_at = Instant::now();
        cancel.cancel();
        let result = handle.join().expect("local probe thread panicked");
        assert_eq!(result.unwrap_err(), "cancelled");
        assert!(
            cancel_at.elapsed() < Duration::from_millis(300),
            "cancelled probe returned too slowly: {:?}",
            cancel_at.elapsed()
        );
        closed_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("cancelled probe did not close its local connection");
    }
    server.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while active_local_probe_threads() > baseline && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        active_local_probe_threads() <= baseline,
        "cancelled local probe workers lingered: {} active (baseline {baseline})",
        active_local_probe_threads()
    );
}

#[test]
fn timed_out_local_probe_closes_connection_and_bounds_workers() {
    let baseline = active_local_probe_threads();
    let (addr, accepted_rx, closed_rx, server) = spawn_hanging_loopback_server(1);
    let url = format!("http://{addr}/v1/models");
    let cancel = CancellationHandle::new();
    let started = Instant::now();
    let error = http_get_text(&url, None, Duration::from_millis(200), Some(&cancel))
        .expect_err("hanging local probe must time out");
    let elapsed = started.elapsed();
    assert!(error.contains("timed out"), "unexpected error: {error}");
    assert!(
        elapsed >= Duration::from_millis(120) && elapsed < Duration::from_millis(700),
        "probe deadline not enforced: {elapsed:?}"
    );
    accepted_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("probe never connected");
    closed_rx
        .recv_timeout(Duration::from_millis(500))
        .expect("timed out probe did not close its local connection");
    server.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while active_local_probe_threads() > baseline && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        active_local_probe_threads() <= baseline,
        "timed out local probe workers lingered: {} active (baseline {baseline})",
        active_local_probe_threads()
    );
}
