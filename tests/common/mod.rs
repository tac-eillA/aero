//! Shared helpers for opt-in real-Pi end-to-end integration tests.
//!
//! Everything here is test-only infrastructure: a disposable environment
//! sandbox, a loopback OpenAI-compatible mock server, and small process/file
//! assertions. Each integration test binary compiles its own copy of this
//! module and uses only the helpers it needs.

#![allow(dead_code)]

use aero::agent;

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

pub const OPT_IN_ENV: &str = "AERO_PI_E2E";
pub const RUN_TIMEOUT: Duration = Duration::from_secs(45);

// ---------------------------------------------------------------------------
// Shared test image and run-event helpers
// ---------------------------------------------------------------------------

pub fn test_png() -> Vec<u8> {
    let image = image::RgbImage::from_fn(4, 4, |x, y| {
        image::Rgb([(x * 60) as u8, (y * 60) as u8, 0x80 + ((x + y) * 8) as u8])
    });
    let mut cursor = io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode valid PNG");
    let bytes = cursor.into_inner();
    let decoded = image::load_from_memory(&bytes).expect("generated PNG must decode");
    assert_eq!((decoded.width(), decoded.height()), (4, 4));
    bytes
}

pub fn collect_run_events(
    run: &mut agent::Run,
    timeout: Duration,
    label: &str,
) -> Vec<agent::Event> {
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            run.cancel();
            panic!(
                "{label}: timed out after {timeout:?} waiting for Pi; events so far: {events:#?}"
            );
        }
        match run.events.recv_timeout(remaining) {
            Ok(agent::Event::Done) => {
                assert!(
                    run.events.try_recv().is_err(),
                    "{label}: events must not follow Done"
                );
                break;
            }
            Ok(event) => events.push(event),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                run.cancel();
                panic!(
                    "{label}: timed out after {timeout:?} waiting for Pi Done; events so far: {events:#?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("{label}: event stream closed before Done; events so far: {events:#?}");
            }
        }
    }
    events
}

pub fn assert_success_events(events: &[agent::Event], label: &str) {
    let errors: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            agent::Event::Error(message) => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        errors.is_empty(),
        "{label}: Pi run reported errors: {errors:#?}\nevents: {events:#?}"
    );
}

pub fn text_events(events: &[agent::Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            agent::Event::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

pub fn tool_events(events: &[agent::Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            agent::Event::Tool(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

pub fn status_events(events: &[agent::Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            agent::Event::Status(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Environment isolation
// ---------------------------------------------------------------------------

const CHILD_SANDBOX_ENV: &str = "AERO_PI_E2E_CHILD_SANDBOX";
const CHILD_SENTINEL_ENV: &str = "AERO_PI_E2E_CHILD_SENTINEL";
const AMBIENT_SENTINEL_ENV: &str = "AERO_PI_E2E_AMBIENT_SENTINEL";
const SANDBOX_PREFIX_SENTINEL: &str = "aero-pi-e2e-secret-sentinel-";
const SANDBOX_PREFIX_AMBIENT: &str = "aero-pi-e2e-ambient-sentinel-";

const PROXY_ENV_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

pub const CANARY_ENV_KEYS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "DEEPSEEK_API_KEY",
    "MISTRAL_API_KEY",
    "GROQ_API_KEY",
    "XAI_API_KEY",
];

fn allowed_child_env_keys() -> Vec<&'static str> {
    let mut keys = vec![
        CHILD_SANDBOX_ENV,
        CHILD_SENTINEL_ENV,
        "HOME",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "PI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "PI_OFFLINE",
        "PI_SKIP_VERSION_CHECK",
        "NO_PROXY",
        "no_proxy",
        "TERM",
        "NO_COLOR",
        "PATH",
        "AERO_PI_CLI",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "RUST_BACKTRACE",
    ];
    keys.extend_from_slice(CANARY_ENV_KEYS);
    #[cfg(windows)]
    keys.extend(["SystemRoot", "ComSpec", "PATHEXT"]);
    keys
}

fn sanitized_absolute_path() -> Option<OsString> {
    let raw = std::env::var_os("PATH")?;
    let entries: Vec<PathBuf> = std::env::split_paths(&raw)
        .filter(|entry| !entry.as_os_str().is_empty() && entry.is_absolute())
        .collect();
    if entries.is_empty() {
        None
    } else {
        Some(std::env::join_paths(entries).expect("join sanitized PATH entries"))
    }
}

fn set_sandbox_environment(command: &mut Command, sandbox: &Path, sentinel: &str) {
    let home = sandbox.join("home");
    let tmp = sandbox.join("tmp");
    let sessions = sandbox.join("sessions");
    let xdg = sandbox.join("xdg");

    command.env("HOME", &home);
    command.env("TMPDIR", &tmp);
    command.env("XDG_CONFIG_HOME", xdg.join("config"));
    command.env("XDG_DATA_HOME", xdg.join("data"));
    command.env("XDG_CACHE_HOME", xdg.join("cache"));
    command.env("XDG_STATE_HOME", xdg.join("state"));
    command.env("PI_CODING_AGENT_DIR", sandbox.join("unused-agent-dir"));
    command.env("PI_CODING_AGENT_SESSION_DIR", &sessions);
    command.env("PI_OFFLINE", "1");
    command.env("PI_SKIP_VERSION_CHECK", "1");
    command.env("NO_PROXY", "127.0.0.1,localhost");
    command.env("no_proxy", "127.0.0.1,localhost");
    command.env("TERM", "dumb");
    command.env("NO_COLOR", "1");
    for key in CANARY_ENV_KEYS {
        command.env(key, sentinel);
    }
}

fn run_isolated_parent(test_name: &str, sandbox_prefix: &str) {
    // Resolve and validate Pi discovery without launching it in the parent.
    // The real Pi process is only launched by the isolated child below.
    let selected = pi_program();
    eprintln!(
        "aero opt-in test: selected Pi CLI {} ({})",
        selected.display(),
        if std::env::var_os("AERO_PI_CLI")
            .filter(|value| !value.is_empty())
            .is_some()
        {
            "absolute AERO_PI_CLI override"
        } else {
            "absolute PATH entry"
        }
    );

    let sandbox = tempfile::Builder::new()
        .prefix(sandbox_prefix)
        .tempdir()
        .expect("create sandbox directory");
    let root = sandbox.path().to_path_buf();
    for relative in [
        "home",
        "tmp",
        "sessions",
        "xdg/config",
        "xdg/data",
        "xdg/cache",
        "xdg/state",
    ] {
        fs::create_dir_all(root.join(relative)).expect("create sandbox subdirectory");
    }

    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let sentinel = format!("{SANDBOX_PREFIX_SENTINEL}{run_id}");
    let ambient_sentinel = format!("{SANDBOX_PREFIX_AMBIENT}{run_id}");
    let exe = std::env::current_exe().expect("resolve current test executable");
    let mut command = Command::new(&exe);
    command
        .arg("--exact")
        .arg(test_name)
        .arg("--ignored")
        .arg("--nocapture");

    // Plant an ambient-like sentinel before clearing the environment. The
    // child asserts that neither this variable name nor a real ambient value
    // reaches it; only the explicit allowlist below is inherited.
    command.env(AMBIENT_SENTINEL_ENV, &ambient_sentinel);
    command.env_clear();
    command.env(CHILD_SANDBOX_ENV, &root);
    command.env(CHILD_SENTINEL_ENV, &sentinel);
    set_sandbox_environment(&mut command, &root, &sentinel);
    if let Some(path) = sanitized_absolute_path() {
        command.env("PATH", path);
    }
    if let Some(override_path) = std::env::var_os("AERO_PI_CLI").filter(|value| !value.is_empty()) {
        command.env("AERO_PI_CLI", override_path);
    }
    command.env("RUST_BACKTRACE", "1");
    if let Some(value) = std::env::var_os("LD_LIBRARY_PATH") {
        command.env("LD_LIBRARY_PATH", value);
    }
    if let Some(value) = std::env::var_os("DYLD_LIBRARY_PATH") {
        command.env("DYLD_LIBRARY_PATH", value);
    }
    #[cfg(windows)]
    for key in ["SystemRoot", "ComSpec", "PATHEXT"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }

    let output = command.output().expect("spawn isolated child test process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        panic!(
            "isolated child test failed with {}\n--- child stdout ---\n{stdout}\n--- child stderr ---\n{stderr}\nsandbox: {}",
            output.status,
            root.display()
        );
    }
    eprintln!("{stdout}");
    eprintln!("{stderr}");
    drop(sandbox);
}

pub struct IsolatedTest {
    pub sandbox_root: PathBuf,
    pub sentinel: String,
    pub env_guard: TestEnv,
}

/// Run an opt-in Pi E2E test inside a freshly spawned child copy of the test
/// binary whose entire environment is an explicit allowlist. Returns `None`
/// in the parent after the child has completed (or when the switch is unset),
/// and `Some` only inside the isolated child.
pub fn opt_in_test(test_name: &str, sandbox_prefix: &str) -> Option<IsolatedTest> {
    if let Some(raw_root) = std::env::var_os(CHILD_SANDBOX_ENV) {
        let sandbox_root = PathBuf::from(raw_root);
        let sentinel = std::env::var(CHILD_SENTINEL_ENV)
            .expect("isolated child must receive the synthetic canary sentinel");
        let env_guard = TestEnv::new(&sandbox_root, &sentinel);
        return Some(IsolatedTest {
            sandbox_root,
            sentinel,
            env_guard,
        });
    }
    if std::env::var_os(OPT_IN_ENV).is_none() {
        eprintln!("skipping: set {OPT_IN_ENV}=1 to run the real Pi end-to-end test");
        return None;
    }
    run_isolated_parent(test_name, sandbox_prefix);
    None
}

/// Verification guard for the isolated child environment. The environment is
/// built by the parent allowlist before this process starts and is never
/// mutated here or restored from a real user environment.
pub struct TestEnv {
    sandbox: PathBuf,
    sentinel: String,
}

impl TestEnv {
    pub fn new(sandbox: &Path, sentinel: &str) -> Self {
        let guard = Self {
            sandbox: sandbox.to_path_buf(),
            sentinel: sentinel.to_string(),
        };
        guard.assert_isolated();
        guard
    }

    /// Inspect the environment exposed to the real Pi process: every
    /// user/account location must point into the disposable sandbox, proxies
    /// must be absent, the only visible provider keys must be canaries, and no
    /// ambient variable outside the explicit child allowlist may be present.
    fn assert_isolated(&self) {
        let sandbox = &self.sandbox;
        let sentinel = &self.sentinel;
        let allowed = allowed_child_env_keys();
        for (key, _) in std::env::vars_os() {
            let key = key.to_string_lossy().into_owned();
            let permitted = allowed.iter().any(|allowed| {
                if cfg!(windows) {
                    (*allowed).eq_ignore_ascii_case(&key)
                } else {
                    *allowed == key.as_str()
                }
            });
            assert!(
                permitted,
                "isolated Pi E2E child inherited ambient environment variable `{key}`"
            );
        }
        assert!(
            std::env::var_os(AMBIENT_SENTINEL_ENV).is_none(),
            "synthetic ambient sentinel leaked into the isolated Pi E2E child"
        );
        let actual_sandbox = std::env::var_os(CHILD_SANDBOX_ENV);
        assert_eq!(
            actual_sandbox.as_deref(),
            Some(sandbox.as_os_str()),
            "isolated child sandbox marker does not match the sandbox path"
        );
        assert_eq!(
            std::env::var(CHILD_SENTINEL_ENV).ok().as_deref(),
            Some(sentinel.as_str()),
            "isolated child canary sentinel mismatch"
        );
        assert!(
            sandbox.is_absolute(),
            "the disposable sandbox path must be absolute: {}",
            sandbox.display()
        );
        for (key, expected) in [
            ("HOME", sandbox.join("home")),
            ("TMPDIR", sandbox.join("tmp")),
            ("XDG_CONFIG_HOME", sandbox.join("xdg/config")),
            ("XDG_DATA_HOME", sandbox.join("xdg/data")),
            ("XDG_CACHE_HOME", sandbox.join("xdg/cache")),
            ("XDG_STATE_HOME", sandbox.join("xdg/state")),
            ("PI_CODING_AGENT_DIR", sandbox.join("unused-agent-dir")),
            ("PI_CODING_AGENT_SESSION_DIR", sandbox.join("sessions")),
        ] {
            assert!(
                expected.starts_with(sandbox),
                "sandbox path for {key} escaped {}: {}",
                sandbox.display(),
                expected.display()
            );
            let actual = std::env::var_os(key);
            assert_eq!(
                actual.as_deref(),
                Some(expected.as_os_str()),
                "opt-in isolation did not set {key} to {}",
                expected.display()
            );
        }
        for key in PROXY_ENV_KEYS {
            assert!(
                std::env::var_os(key).is_none(),
                "opt-in isolation did not remove ambient proxy {key}"
            );
        }
        assert_eq!(
            std::env::var("NO_PROXY").ok().as_deref(),
            Some("127.0.0.1,localhost"),
            "opt-in isolation must restrict NO_PROXY to loopback"
        );
        assert_eq!(
            std::env::var("no_proxy").ok().as_deref(),
            Some("127.0.0.1,localhost"),
            "opt-in isolation must restrict no_proxy to loopback"
        );
        assert_eq!(
            std::env::var("PI_OFFLINE").ok().as_deref(),
            Some("1"),
            "opt-in isolation must set PI_OFFLINE=1"
        );
        assert_eq!(
            std::env::var("PI_SKIP_VERSION_CHECK").ok().as_deref(),
            Some("1"),
            "opt-in isolation must set PI_SKIP_VERSION_CHECK=1"
        );
        for key in CANARY_ENV_KEYS {
            assert_eq!(
                std::env::var(key).ok().as_deref(),
                Some(sentinel.as_str()),
                "opt-in isolation did not replace {key} with the canary credential"
            );
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            for entry in std::env::split_paths(&path_env) {
                assert!(
                    !entry.as_os_str().is_empty() && entry.is_absolute(),
                    "isolated PATH entry must be absolute and non-empty, got {}",
                    entry.display()
                );
            }
        }
        if let Some(raw) = std::env::var_os("AERO_PI_CLI")
            && !raw.is_empty()
        {
            let path = PathBuf::from(raw);
            assert!(
                path.is_absolute(),
                "AERO_PI_CLI in the isolated child must be absolute, got {}",
                path.display()
            );
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.assert_isolated();
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn pi_program_candidates() -> Vec<&'static str> {
    #[cfg(windows)]
    {
        vec!["pi.exe", "pi.cmd", "pi.bat"]
    }
    #[cfg(not(windows))]
    {
        vec!["pi"]
    }
}

/// Resolve the real Pi executable using the same precedence as production:
/// an absolute `AERO_PI_CLI` override first, then absolute `PATH` entries only.
pub fn pi_program() -> PathBuf {
    if let Some(raw) = std::env::var_os("AERO_PI_CLI").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(raw);
        assert!(
            path.is_absolute(),
            "AERO_PI_CLI must be an absolute path to the Pi executable, got {}",
            path.display()
        );
        assert!(
            is_executable_file(&path),
            "AERO_PI_CLI points to {} which is not an executable file",
            path.display()
        );
        return path;
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            for name in pi_program_candidates() {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return candidate;
                }
            }
        }
    }
    panic!(
        "Pi CLI (`pi`) is required for this opt-in test but was not found. \
         Install Pi 1.10+ (for example `npm install -g @earendil-works/pi-coding-agent`) \
         on an absolute PATH directory, set AERO_PI_CLI to its absolute path, or run inside the repository's nix-shell environment."
    );
}

pub fn pi_version() -> String {
    let program = pi_program();
    eprintln!("aero opt-in test: resolved Pi CLI {}", program.display());
    let output = Command::new(&program).arg("--version").output();
    match output {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
            assert!(
                !version.is_empty(),
                "`pi --version` printed nothing; install the Pi coding agent CLI"
            );
            version
        }
        Ok(output) => panic!(
            "`{} --version` failed with {}: {}",
            program.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => panic!(
            "Pi CLI (`pi`) at {} is required for this opt-in test but could not be started: {error}. \
             Install Pi 1.10+ (for example `npm install -g @earendil-works/pi-coding-agent`) \
             or run inside the repository's nix-shell environment.",
            program.display()
        ),
    }
}

// ---------------------------------------------------------------------------
// Loopback OpenAI-compatible mock server
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub raw_body: String,
    pub json: Option<Value>,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> &Value {
        self.json.as_ref().expect("JSON request body")
    }
}

#[derive(Clone, Debug)]
pub enum MockReply {
    Text(String),
    ToolCall {
        call_id: String,
        name: String,
        arguments: String,
    },
}

impl MockReply {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub fn write_tool(call_id: impl Into<String>, path: &str, content: &str) -> Self {
        let arguments = serde_json::to_string(&json!({
            "path": path,
            "content": content,
        }))
        .expect("serialize write tool arguments");
        Self::ToolCall {
            call_id: call_id.into(),
            name: "write".to_string(),
            arguments,
        }
    }

    pub fn read_tool(call_id: impl Into<String>, path: &str) -> Self {
        let arguments =
            serde_json::to_string(&json!({ "path": path })).expect("serialize read tool arguments");
        Self::ToolCall {
            call_id: call_id.into(),
            name: "read".to_string(),
            arguments,
        }
    }
}

struct MockState {
    model_id: String,
    replies: Vec<MockReply>,
    recorded: Mutex<Vec<RecordedRequest>>,
    chat_count: AtomicUsize,
}

pub struct MockServer {
    addr: SocketAddr,
    state: Arc<MockState>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockServer {
    pub fn start(model_id: &str, replies: Vec<MockReply>) -> Self {
        assert!(
            !replies.is_empty(),
            "mock server needs at least one chat reply"
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback mock server");
        listener
            .set_nonblocking(true)
            .expect("set mock listener non-blocking");
        let addr = listener.local_addr().expect("mock server address");
        let state = Arc::new(MockState {
            model_id: model_id.to_string(),
            replies,
            recorded: Mutex::new(Vec::new()),
            chat_count: AtomicUsize::new(0),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("aero-e2e-mock-http".to_string())
            .spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => respond(stream, &thread_state),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) if thread_stop.load(Ordering::SeqCst) => break,
                        Err(_) => thread::sleep(Duration::from_millis(5)),
                    }
                }
            })
            .expect("spawn mock HTTP server thread");
        Self {
            addr,
            state,
            stop,
            thread: Some(thread),
        }
    }

    pub fn is_loopback(&self) -> bool {
        self.addr.ip().is_loopback()
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state
            .recorded
            .lock()
            .expect("mock request log lock")
            .clone()
    }

    pub fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let handle = self.thread.take().expect("mock server thread handle");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            handle.is_finished(),
            "mock HTTP server thread did not stop within 5s"
        );
        handle.join().expect("mock HTTP server thread panicked");
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

fn respond(mut stream: TcpStream, state: &MockState) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Some(raw) = read_http_request(&mut stream) else {
        return;
    };
    let parsed = if raw.method == "POST" {
        serde_json::from_str::<Value>(&raw.raw_body).ok()
    } else {
        None
    };
    let recorded = RecordedRequest {
        method: raw.method.clone(),
        path: raw.path.clone(),
        headers: raw.headers,
        raw_body: raw.raw_body,
        json: parsed.clone(),
    };
    state
        .recorded
        .lock()
        .expect("mock request log lock")
        .push(recorded);

    if raw.method == "GET" && raw.path.ends_with("/models") {
        let body = json!({
            "object": "list",
            "data": [{
                "id": state.model_id,
                "object": "model",
                "created": 0,
                "owned_by": "aero-e2e",
                "context_length": 32768,
                "input_modalities": ["text", "image"],
                "capabilities": { "vision": true }
            }]
        });
        write_json_response(&mut stream, "200 OK", &body.to_string());
        return;
    }

    if raw.method == "POST" && raw.path.ends_with("/chat/completions") {
        let index = state.chat_count.fetch_add(1, Ordering::SeqCst);
        let Some(reply) = state.replies.get(index) else {
            write_json_response(
                &mut stream,
                "500 Internal Server Error",
                r#"{"error":"unexpected extra mock chat request"}"#,
            );
            return;
        };
        let model = parsed
            .as_ref()
            .and_then(|body| body["model"].as_str())
            .filter(|model| !model.is_empty())
            .unwrap_or(&state.model_id)
            .to_string();
        let chunks = match reply {
            MockReply::Text(text) => final_text_chunks(&model, text),
            MockReply::ToolCall {
                call_id,
                name,
                arguments,
            } => tool_call_chunks(&model, call_id, name, arguments),
        };
        write_sse_response(&mut stream, &chunks);
        return;
    }

    write_json_response(
        &mut stream,
        "404 Not Found",
        r#"{"error":"unknown mock route"}"#,
    );
}

struct RawHttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    raw_body: String,
}

fn read_http_request(stream: &mut TcpStream) -> Option<RawHttpRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        if name == "content-length" {
            content_length = value.parse().unwrap_or(0);
        }
        headers.push((name, value));
    }

    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);

    Some(RawHttpRequest {
        method,
        path,
        headers,
        raw_body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn write_json_response(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn write_sse_response(stream: &mut TcpStream, chunks: &[Value]) {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    for chunk in chunks {
        let line = format!(
            "data: {}\n\n",
            serde_json::to_string(chunk).expect("serialize SSE chunk")
        );
        if stream.write_all(line.as_bytes()).is_err() {
            return;
        }
    }
    let _ = stream.write_all(b"data: [DONE]\n\n");
    let _ = stream.flush();
}

fn chunk(model: &str, id: &str, delta: Value, finish_reason: Option<&str>) -> Value {
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
    })
}

fn tool_call_chunks(model: &str, call_id: &str, name: &str, arguments: &str) -> Vec<Value> {
    let stream_id = format!("chatcmpl-aero-e2e-{call_id}");
    // Split the streamed arguments at a character boundary, like a real model.
    let mut split = arguments.len() / 2;
    while !arguments.is_char_boundary(split) {
        split += 1;
    }
    let (first, second) = arguments.split_at(split);
    vec![
        chunk(
            model,
            &stream_id,
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": { "name": name, "arguments": "" }
                }]
            }),
            None,
        ),
        chunk(
            model,
            &stream_id,
            json!({
                "tool_calls": [{
                    "index": 0,
                    "function": { "arguments": first }
                }]
            }),
            None,
        ),
        chunk(
            model,
            &stream_id,
            json!({
                "tool_calls": [{
                    "index": 0,
                    "function": { "arguments": second }
                }]
            }),
            None,
        ),
        chunk(model, &stream_id, json!({}), Some("tool_calls")),
    ]
}

fn final_text_chunks(model: &str, text: &str) -> Vec<Value> {
    let stream_id = "chatcmpl-aero-e2e-final";
    // Stream the final answer in two deltas so aero must reassemble text events.
    let mut split = text.len() / 2;
    while !text.is_char_boundary(split) {
        split += 1;
    }
    let (first, second) = text.split_at(split);
    vec![
        chunk(
            model,
            stream_id,
            json!({ "role": "assistant", "content": first }),
            None,
        ),
        chunk(model, stream_id, json!({ "content": second }), None),
        chunk(model, stream_id, json!({}), Some("stop")),
    ]
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

pub fn chat_requests(recorded: &[RecordedRequest]) -> Vec<&RecordedRequest> {
    recorded
        .iter()
        .filter(|request| request.method == "POST" && request.path.ends_with("/chat/completions"))
        .collect()
}

pub fn models_request_count(recorded: &[RecordedRequest]) -> usize {
    recorded
        .iter()
        .filter(|request| request.method == "GET" && request.path.ends_with("/models"))
        .count()
}

pub fn content_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub fn assert_in_order(haystack: &str, needles: &[&str]) {
    let mut cursor = 0usize;
    for needle in needles {
        let Some(offset) = haystack[cursor..].find(needle) else {
            panic!(
                "expected `{needle}` in order after byte {cursor}, but it was missing or out of order.\n--- text ---\n{haystack}"
            );
        };
        cursor += offset + needle.len();
    }
}

pub fn assert_no_secret_leak(recorded: &[RecordedRequest], sentinel: &str) {
    for request in recorded {
        assert!(
            !request.raw_body.contains(sentinel),
            "{} {} leaked an environment credential into the request body",
            request.method,
            request.path
        );
        assert!(
            !request.path.contains(sentinel),
            "{} leaked an environment credential into the request path",
            request.method
        );
        for (name, value) in &request.headers {
            assert!(
                !name.contains(sentinel) && !value.contains(sentinel),
                "{} {} leaked an environment credential in header `{name}`",
                request.method,
                request.path
            );
        }
    }
}

pub fn dir_entries(path: &Path) -> Vec<String> {
    let mut entries: Vec<String> = fs::read_dir(path)
        .unwrap_or_else(|error| panic!("read directory {}: {error}", path.display()))
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    entries
}

pub fn assert_no_aero_temp_leftovers(tmp: &Path) {
    // Pi runs on Node, which may leave its own `node-compile-cache` directory
    // in TMPDIR; only aero's own temp directories must be gone.
    let leftovers: Vec<String> = dir_entries(tmp)
        .into_iter()
        .filter(|name| {
            name.starts_with("aero-pi")
                || name.starts_with("aero-proposal")
                || name.starts_with("aero-selection")
                || name.starts_with("aero-opencode")
                || name.starts_with("aero-codex")
                // Adjacent owner/lock markers for repo-managed temp roots.
                || name.starts_with(".aero-pi-")
                || name.starts_with(".aero-proposal-")
                || name.starts_with(".aero-selection-")
                || name.starts_with(".aero-opencode-")
                || name.starts_with(".aero-codex-")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "aero's Pi/OpenCode/Codex/proposal/selection temp directories and owner markers must be removed, found: {leftovers:?}"
    );
}

pub fn files_under(path: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            match entry.file_type() {
                Ok(file_type) if file_type.is_dir() => pending.push(entry_path),
                Ok(_) => files.push(entry_path),
                Err(_) => {}
            }
        }
    }
    files.sort();
    files
}

#[cfg(target_os = "linux")]
pub fn pids_mentioning(marker: &str) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    let own_pid = std::process::id();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        let cmdline = String::from_utf8_lossy(&bytes).replace('\0', " ");
        if cmdline.contains(marker) {
            found.push((pid, cmdline));
        }
    }
    found
}

#[cfg(not(target_os = "linux"))]
pub fn pids_mentioning(_marker: &str) -> Vec<(u32, String)> {
    Vec::new()
}

pub fn assert_no_lingering_processes(marker: &str) {
    #[cfg(target_os = "linux")]
    {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let lingering = pids_mentioning(marker);
            if lingering.is_empty() {
                return;
            }
            if Instant::now() >= deadline {
                panic!("Pi process(es) still running for marker `{marker}`: {lingering:#?}");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!(
            "aero opt-in test: NOTICE: /proc is only available on Linux; process cleanup for marker `{marker}` was not independently validated on this platform"
        );
    }
}
