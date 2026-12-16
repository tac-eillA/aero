//! Opt-in isolated end-to-end test for speech-to-graph.
//!
//! What is real in this test:
//! * synthetic speech is generated with a locally resolved `espeak-ng` and
//!   `ffmpeg` into a disposable sandbox (no audio is committed to the
//!   repository), or an existing canonical WAV can be supplied instead;
//! * `speech::transcribe` runs the locally resolved `whisper-cli` against a
//!   read-only Whisper model (`AERO_WHISPER_MODEL` or the default per-user
//!   app-data model discovered before the isolated child environment is built);
//! * `proposal::prompt`, `proposal::start`, `proposal::parse_response`,
//!   `proposal::merge`, and `graph::Graph` JSON persistence are the genuine
//!   production implementations.
//!
//! What is deterministic and mocked:
//! * the Pi CLI executable is a fixture (`tests/speech_graph/fake_pi.py`)
//!   installed in `<sandbox>/bin` and selected through both `PATH` and the
//!   absolute `AERO_PI_CLI` override. It never reads user configuration, never
//!   touches the network, and records the exact argv/stdin/cwd/environment it
//!   received before emitting scripted Pi JSONL events (valid, malformed,
//!   failed, or suspended for cancellation). The captured argv is also checked
//!   for the structurally tool-free proposal flags (`--no-tools`,
//!   `--exclude-tools *`, `--no-context-files`) from `agent::start_proposal`.
//!
//! Tool/model resolution (all overrides must be absolute paths):
//! * `AERO_WHISPER_MODEL` – local GGML/GGUF model file, read only. When unset,
//!   the default app-data model (`<local app data>/aero/models/<pinned file>`)
//!   is discovered from the parent environment before isolating the child.
//! * `AERO_WHISPER_CLI` – `whisper-cli` executable. If unset, the Nix build
//!   variable `AERO_WHISPER_CLI_BUILD` is used when valid, otherwise
//!   `whisper-cli` is detected from absolute `PATH` entries only.
//! * `AERO_TEST_ESPEAK_NG` – `espeak-ng` executable (default: absolute `PATH`).
//! * `AERO_TEST_FFMPEG` – `ffmpeg` executable (default: absolute `PATH`).
//! * `AERO_TEST_PYTHON3` – Python 3 executable used only for the fake Pi
//!   fixture (default: `python3` from absolute `PATH`).
//! * `AERO_SPEECH_GRAPH_WAV` – optional existing canonical 16 kHz mono PCM16
//!   WAV of the phrase below; skips `espeak-ng`/`ffmpeg` synthesis entirely.
//!   Without it, the model still transcribes the real synthetic phrase and
//!   the test asserts the key words were recognized.
//!
//! Reproduction (from the repository root):
//!
//! ```text
//! AERO_SPEECH_GRAPH_E2E=1 nix-shell --run \
//!   'cargo test --locked --test speech_graph -- --ignored --nocapture'
//! ```
//!
//! `shell.nix` adds the opt-in test tools only when `AERO_SPEECH_GRAPH_E2E`
//! is set. Outside Nix, put `whisper-cli`, `espeak-ng`, `ffmpeg`, and `python3`
//! on `PATH` (or set the absolute overrides above) and provide the Whisper
//! model via app-data or `AERO_WHISPER_MODEL`.
//!
//! The test does not mutate its own process environment. The outer test starts
//! an isolated child copy of the test binary with a cleared environment that
//! contains only sandbox paths, canary credentials, the resolved read-only
//! model/CLI/WAV paths, and the fake Pi override. The real microphone, user
//! HOME/Pi/XDG settings, providers, auth, and hardware capture are never
//! touched.

use aero::{agent, graph, proposal, speech};

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

const OPT_IN_ENV: &str = "AERO_SPEECH_GRAPH_E2E";
const CHILD_SANDBOX_ENV: &str = "AERO_SPEECH_GRAPH_CHILD_SANDBOX";
const CHILD_WAV_ENV: &str = "AERO_SPEECH_GRAPH_CHILD_WAV";
const CONTROL_ENV: &str = "AERO_FAKE_PI_CONTROL";
const ENV_WHISPER_MODEL: &str = "AERO_WHISPER_MODEL";
const ENV_WHISPER_CLI: &str = "AERO_WHISPER_CLI";
const ENV_WHISPER_CLI_BUILD: &str = "AERO_WHISPER_CLI_BUILD";
const ENV_ESPEAK_NG: &str = "AERO_TEST_ESPEAK_NG";
const ENV_FFMPEG: &str = "AERO_TEST_FFMPEG";
const ENV_PYTHON3: &str = "AERO_TEST_PYTHON3";
const ENV_TEST_WAV: &str = "AERO_SPEECH_GRAPH_WAV";
const ENV_PI_CLI: &str = "AERO_PI_CLI";
const CANARY_CREDENTIAL: &str = "CANARY_CREDENTIAL_SPEECH_GRAPH_E2E_DO_NOT_SEND";
const PHRASE: &str = "Create a simple note taking workflow. First add a note editor. Then save notes to local files. Finally add a search box to find saved notes.";
const CANARY_ENV_KEYS: &[&str] = &[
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

// ---------------------------------------------------------------------------
// Entry point: outer opt-in test spawns one isolated child process
// ---------------------------------------------------------------------------

#[test]
#[ignore = "opt-in real local Whisper + isolated fake Pi end-to-end test; set AERO_SPEECH_GRAPH_E2E=1"]
fn speech_graph_e2e() {
    if env::var_os(CHILD_SANDBOX_ENV).is_some() {
        run_isolated_scenario();
        return;
    }
    if env::var_os(OPT_IN_ENV).is_none() {
        eprintln!("skipping: set {OPT_IN_ENV}=1 to run the speech-to-graph end-to-end test");
        return;
    }
    run_parent();
}

fn run_parent() {
    let sandbox = tempfile::Builder::new()
        .prefix("aero-speech-graph-e2e-")
        .tempdir()
        .expect("create sandbox directory");
    let root = sandbox.path().to_path_buf();

    for relative in [
        "home/.pi/agent",
        "tmp",
        "xdg/config",
        "xdg/data",
        "xdg/cache",
        "xdg/state",
        "workspace",
        "history",
        "memory",
        "control",
        "bin",
        "audio",
    ] {
        fs::create_dir_all(root.join(relative)).expect("create sandbox subdirectory");
    }

    let python3 = resolve_tool_path(ENV_PYTHON3, "python3").unwrap_or_else(|error| {
        panic!(
            "{error}\nPython 3 is required to run the fake Pi fixture; set {ENV_PYTHON3} to an absolute python3 executable or expose python3 on an absolute PATH directory"
        )
    });
    let fake_pi = install_fake_pi(&root, &python3);
    let model = resolve_model_for_test();
    let whisper_cli = resolve_whisper_cli();
    let wav_path = prepare_audio(&root);

    eprintln!(
        "aero speech-graph e2e: model={} whisper-cli={} python3={} fake-pi={} wav={}",
        model.display(),
        whisper_cli.display(),
        python3.display(),
        fake_pi.display(),
        wav_path.display()
    );

    let exe = env::current_exe().expect("resolve current test executable");
    let mut command = Command::new(&exe);
    command
        .arg("--exact")
        .arg("speech_graph_e2e")
        .arg("--ignored")
        .arg("--nocapture");
    command.env_clear();
    command.env(CHILD_SANDBOX_ENV, &root);
    command.env(CHILD_WAV_ENV, &wav_path);
    command.env(CONTROL_ENV, root.join("control"));
    command.env("HOME", root.join("home"));
    command.env("TMPDIR", root.join("tmp"));
    command.env("XDG_CONFIG_HOME", root.join("xdg/config"));
    command.env("XDG_DATA_HOME", root.join("xdg/data"));
    command.env("XDG_CACHE_HOME", root.join("xdg/cache"));
    command.env("XDG_STATE_HOME", root.join("xdg/state"));
    // The fixture directory is the entire PATH; the absolute override is set
    // too so production's AERO_PI_CLI precedence can never fall through to an
    // installed real Pi or user account configuration.
    command.env("PATH", root.join("bin"));
    command.env(ENV_WHISPER_MODEL, &model);
    command.env(ENV_WHISPER_CLI, &whisper_cli);
    command.env(ENV_PI_CLI, &fake_pi);
    command.env("PI_OFFLINE", "1");
    command.env("NO_PROXY", "127.0.0.1,localhost");
    command.env("no_proxy", "127.0.0.1,localhost");
    command.env("TERM", "dumb");
    command.env("NO_COLOR", "1");
    command.env("RUST_BACKTRACE", "1");
    for key in CANARY_ENV_KEYS {
        command.env(key, CANARY_CREDENTIAL);
    }
    if let Some(ld_library_path) = env::var_os("LD_LIBRARY_PATH") {
        command.env("LD_LIBRARY_PATH", ld_library_path);
    }
    #[cfg(windows)]
    for key in ["SystemRoot", "ComSpec", "PATHEXT"] {
        if let Some(value) = env::var_os(key) {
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
    eprintln!("aero speech-graph e2e: all child assertions passed");
}

// ---------------------------------------------------------------------------
// Portable tool, model, audio, and fixture resolution (parent process)
// ---------------------------------------------------------------------------

fn nonempty_env(key: &str) -> Option<OsString> {
    env::var_os(key).filter(|value| !value.is_empty())
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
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

fn program_candidates(name: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        if Path::new(name).extension().is_some() {
            vec![name.to_string()]
        } else {
            vec![
                format!("{name}.exe"),
                format!("{name}.cmd"),
                format!("{name}.bat"),
            ]
        }
    }
    #[cfg(not(windows))]
    {
        vec![name.to_string()]
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_env = env::var_os("PATH")?;
    for dir in env::split_paths(&path_env) {
        // Ignore relative and empty entries so the current directory is never
        // searched for a test tool.
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        for candidate in program_candidates(name) {
            let path = dir.join(candidate);
            if is_executable_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

fn validate_absolute_executable(env_name: &str, raw: &OsStr) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(format!(
            "{env_name} must be set to an absolute path, got {}",
            path.display()
        ));
    }
    if !is_executable_file(&path) {
        return Err(format!(
            "{env_name} points to {} which is not an executable file",
            path.display()
        ));
    }
    Ok(path)
}

fn resolve_tool_path(env_name: &str, command: &str) -> Result<PathBuf, String> {
    if let Some(raw) = nonempty_env(env_name) {
        return validate_absolute_executable(env_name, &raw);
    }
    find_on_path(command).ok_or_else(|| {
        format!(
            "`{command}` was not found in absolute PATH directories; install it or set {env_name} to its absolute path"
        )
    })
}

fn resolve_whisper_cli() -> PathBuf {
    if let Some(raw) = nonempty_env(ENV_WHISPER_CLI) {
        return validate_absolute_executable(ENV_WHISPER_CLI, &raw)
            .unwrap_or_else(|error| panic!("{error}"));
    }
    if let Some(raw) = nonempty_env(ENV_WHISPER_CLI_BUILD) {
        match validate_absolute_executable(ENV_WHISPER_CLI_BUILD, &raw) {
            Ok(path) => return path,
            Err(error) => eprintln!(
                "aero speech-graph e2e: ignoring {ENV_WHISPER_CLI_BUILD} from the current environment: {error}"
            ),
        }
    }
    let command = if cfg!(windows) {
        "whisper-cli.exe"
    } else {
        "whisper-cli"
    };
    find_on_path(command).unwrap_or_else(|| {
        panic!(
            "`{command}` was not found in absolute PATH directories and {ENV_WHISPER_CLI} is unset. Run inside nix-shell (which provides whisper-cli), put whisper-cli on PATH, or set {ENV_WHISPER_CLI} to its absolute path"
        )
    })
}

fn resolve_model_for_test() -> PathBuf {
    if let Some(raw) = nonempty_env(ENV_WHISPER_MODEL) {
        let path = absolutize(Path::new(&raw));
        let metadata = fs::metadata(&path).unwrap_or_else(|error| {
            panic!(
                "{ENV_WHISPER_MODEL} points to {} which cannot be read: {error}",
                path.display()
            )
        });
        assert!(
            metadata.is_file(),
            "{ENV_WHISPER_MODEL} must point to a regular Whisper model file, got {}",
            path.display()
        );
        assert!(
            metadata.len() > 0,
            "{ENV_WHISPER_MODEL} points to an empty file: {}",
            path.display()
        );
        return path;
    }

    let data_dir = dirs::data_local_dir().unwrap_or_else(|| {
        panic!(
            "local app-data directory is unavailable; set {ENV_WHISPER_MODEL} to an existing local Whisper model file"
        )
    });
    let path = absolutize(
        &data_dir
            .join("aero")
            .join("models")
            .join(speech::DEFAULT_MODEL_FILE),
    );
    let metadata = fs::metadata(&path).unwrap_or_else(|error| {
        panic!(
            "no Whisper model found at the default app-data path {} ({error}). Install the model or set {ENV_WHISPER_MODEL} to an existing local model file (read only)",
            path.display()
        )
    });
    assert!(
        metadata.is_file(),
        "default Whisper model path {} is not a regular file; set {ENV_WHISPER_MODEL} to override it",
        path.display()
    );
    assert_eq!(
        metadata.len(),
        speech::DEFAULT_MODEL_BYTES,
        "default Whisper model at {} has {} bytes, expected {}; set {ENV_WHISPER_MODEL} to a valid local model file",
        path.display(),
        metadata.len(),
        speech::DEFAULT_MODEL_BYTES
    );
    path
}

fn prepare_audio(root: &Path) -> PathBuf {
    let wav_path = root.join("audio/workflow_phrase.wav");
    if let Some(raw) = nonempty_env(ENV_TEST_WAV) {
        let source = absolutize(Path::new(&raw));
        let metadata = fs::metadata(&source).unwrap_or_else(|error| {
            panic!(
                "{ENV_TEST_WAV} points to {} which cannot be read: {error}",
                source.display()
            )
        });
        assert!(
            metadata.is_file(),
            "{ENV_TEST_WAV} must point to a regular WAV file, got {}",
            source.display()
        );
        assert_canonical_wav(&source);
        fs::copy(&source, &wav_path).unwrap_or_else(|error| {
            panic!(
                "copy test WAV {} into sandbox {}: {error}",
                source.display(),
                wav_path.display()
            )
        });
        assert_canonical_wav(&wav_path);
        eprintln!(
            "aero speech-graph e2e: using existing canonical test WAV {} (skipping espeak-ng/ffmpeg)",
            source.display()
        );
        return wav_path;
    }

    let espeak =
        resolve_tool_path(ENV_ESPEAK_NG, "espeak-ng").unwrap_or_else(|error| panic!("{error}"));
    let ffmpeg = resolve_tool_path(ENV_FFMPEG, "ffmpeg").unwrap_or_else(|error| panic!("{error}"));
    let tmp = root.join("tmp");
    let raw_wav = tmp.join("espeak-raw.wav");
    let espeak_output = Command::new(&espeak)
        .env("TMPDIR", &tmp)
        .arg("-s")
        .arg("145")
        .arg("-v")
        .arg("en-us")
        .arg("-w")
        .arg(&raw_wav)
        .arg(PHRASE)
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "start espeak-ng at {} ({ENV_ESPEAK_NG}): {error}",
                espeak.display()
            )
        });
    assert!(
        espeak_output.status.success(),
        "synthetic speech generation with {} failed: {}\nstdout: {}\nstderr: {}",
        espeak.display(),
        espeak_output.status,
        String::from_utf8_lossy(&espeak_output.stdout),
        String::from_utf8_lossy(&espeak_output.stderr)
    );
    let ffmpeg_output = Command::new(&ffmpeg)
        .env("TMPDIR", &tmp)
        .arg("-y")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(&raw_wav)
        .arg("-ar")
        .arg("16000")
        .arg("-ac")
        .arg("1")
        .arg("-c:a")
        .arg("pcm_s16le")
        .arg(&wav_path)
        .output()
        .unwrap_or_else(|error| {
            panic!(
                "start ffmpeg at {} ({ENV_FFMPEG}): {error}",
                ffmpeg.display()
            )
        });
    let _ = fs::remove_file(&raw_wav);
    assert!(
        ffmpeg_output.status.success(),
        "ffmpeg 16 kHz mono PCM16 conversion with {} failed: {}\nstdout: {}\nstderr: {}",
        ffmpeg.display(),
        ffmpeg_output.status,
        String::from_utf8_lossy(&ffmpeg_output.stdout),
        String::from_utf8_lossy(&ffmpeg_output.stderr)
    );
    assert_canonical_wav(&wav_path);
    eprintln!(
        "aero speech-graph e2e: synthesized canonical WAV with {} and {}",
        espeak.display(),
        ffmpeg.display()
    );
    wav_path
}

fn fake_pi_launcher_path(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        root.join("bin/pi.cmd")
    }
    #[cfg(not(windows))]
    {
        root.join("bin/pi")
    }
}

fn install_fake_pi(root: &Path, python3: &Path) -> PathBuf {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/speech_graph/fake_pi.py");
    let source = fs::read_to_string(&fixture).expect("read fake pi fixture");
    let body = source
        .split_once('\n')
        .map(|(_, rest)| rest)
        .unwrap_or(&source);
    let launcher = fake_pi_launcher_path(root);

    #[cfg(windows)]
    {
        let script = root.join("bin/fake_pi.py");
        fs::write(&script, &source).expect("write fake pi fixture");
        let content = format!(
            "@echo off\r\n\"{}\" \"{}\" %*\r\n",
            python3.display(),
            script.display()
        );
        fs::write(&launcher, content).expect("write fake pi launcher");
    }
    #[cfg(not(windows))]
    {
        // Use the resolved absolute Python interpreter in the shebang so the
        // fixture needs neither a shell wrapper nor python3 on child PATH.
        let content = format!("#!{}\n{}", python3.display(), body);
        fs::write(&launcher, content).expect("write fake pi launcher");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755))
                .expect("make fake pi launcher executable");
        }
    }
    assert!(
        is_executable_file(&launcher),
        "fake pi launcher {} is not executable",
        launcher.display()
    );
    launcher
}

// ---------------------------------------------------------------------------
// Child scenario: genuine local Whisper + fake Pi request capture
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
struct CaptureRecord {
    argv: Vec<String>,
    stdin: String,
    stdin_bytes: usize,
    cwd: String,
    cwd_entries: Vec<String>,
    pid: i32,
    scenario: String,
    env: HashMap<String, Option<String>>,
    env_keys: Vec<String>,
}

struct Sentinels {
    workspace: String,
    chat: String,
    memory: String,
    graph: String,
    home_config: String,
}

fn run_isolated_scenario() {
    let sandbox =
        PathBuf::from(env::var_os(CHILD_SANDBOX_ENV).expect("child sandbox environment variable"));
    let control = PathBuf::from(env::var_os(CONTROL_ENV).expect("fake pi control directory"));
    let workspace = sandbox.join("workspace");
    let history = sandbox.join("history");
    let memory = sandbox.join("memory");
    let home = sandbox.join("home");
    let xdg = sandbox.join("xdg");

    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let sentinels = Sentinels {
        workspace: format!("WORKSPACE_SENTINEL_{run_id}"),
        chat: format!("CHAT_HISTORY_SENTINEL_{run_id}"),
        memory: format!("WORKSPACE_MEMORY_SENTINEL_{run_id}"),
        graph: format!("EXISTING_GRAPH_SENTINEL_{run_id}"),
        home_config: format!("PRIVATE_PI_CONFIG_SENTINEL_{run_id}"),
    };
    let workspace_contents = format!("{}\nprivate local project notes\n", sentinels.workspace);
    let history_contents = json!({
        "messages": [
            {"role": "user", "content": sentinels.chat},
            {"role": "assistant", "content": "unrelated history"}
        ]
    })
    .to_string();
    let memory_contents = format!("{}\nremember only the sandbox\n", sentinels.memory);
    let home_config_contents = json!({
        "sentinel": sentinels.home_config,
        "auth": CANARY_CREDENTIAL
    })
    .to_string();
    fs::write(workspace.join("notes.txt"), &workspace_contents).unwrap();
    fs::write(history.join("chat.json"), &history_contents).unwrap();
    fs::write(memory.join("workspace.md"), &memory_contents).unwrap();
    fs::write(home.join(".pi/agent/settings.json"), &home_config_contents).unwrap();

    // -- Step 1: transcribe the sandboxed synthetic WAV with real Whisper ----
    let wav_path = PathBuf::from(
        env::var_os(CHILD_WAV_ENV).expect("child synthetic/override WAV path environment variable"),
    );
    assert!(
        wav_path.starts_with(&sandbox) && wav_path.is_file(),
        "child WAV {} must be staged inside the disposable sandbox {}",
        wav_path.display(),
        sandbox.display()
    );
    assert_canonical_wav(&wav_path);

    let started = Instant::now();
    let cancel = AtomicBool::new(false);
    let raw_transcript = speech::transcribe(&wav_path, &cancel)
        .expect("real local whisper-cli transcription must succeed");
    let elapsed = started.elapsed();
    eprintln!(
        "aero speech-graph e2e: real Whisper transcript ({} ms): {raw_transcript}",
        elapsed.as_millis()
    );
    let raw_lower = raw_transcript.to_ascii_lowercase();
    for keyword in ["note", "editor", "save", "search"] {
        assert!(
            raw_lower.contains(keyword),
            "raw transcript should contain {keyword:?}, got: {raw_transcript:?}"
        );
    }
    let raw_reviewed = raw_transcript.trim();
    assert!(!raw_reviewed.is_empty());

    // Review/edit step: the human-reviewed, corrected transcript actually sent
    // onward is visibly different from the raw recognizer output.
    let corrected = "Create a simple note taking workflow.\nFirst add a note editor with Markdown preview.\nThen save notes to local JSON files.\nFinally add a search field that filters saved notes by title.";
    assert_ne!(corrected.trim(), raw_reviewed);
    assert!(!corrected.contains(raw_reviewed));
    let expected_prompt = proposal::prompt(corrected).expect("production proposal prompt");
    assert_ne!(expected_prompt, proposal::prompt(raw_reviewed).unwrap());
    assert!(expected_prompt.contains("Do NOT use any tools"));

    // -- Step 2: valid multi-node proposal through proposal::start -------------
    let valid_response = serde_json::to_string_pretty(&json!({
        "nodes": [
            {
                "id": "guard",
                "kind": "system",
                "title": "Keep notes local",
                "body": "Store all notes on this device and never send them over the network."
            },
            {
                "id": "editor",
                "kind": "function",
                "title": "Add note editor",
                "body": "Create a plain-text note editor with Markdown preview."
            },
            {
                "id": "save",
                "kind": "function",
                "title": "Save notes locally",
                "body": "Persist notes as JSON files in the local app data folder."
            },
            {
                "id": "search",
                "kind": "function",
                "title": "Add note search",
                "body": "Filter saved notes by title and tag."
            },
            {
                "id": "check",
                "kind": "note",
                "title": "Verify notes workflow",
                "body": "Create, edit, save, reopen, and search a note."
            }
        ],
        "edges": [
            {"from": "guard", "to": "editor"},
            {"from": "editor", "to": "save"},
            {"from": "save", "to": "search"},
            {"from": "search", "to": "check"}
        ]
    }))
    .expect("serialize valid deterministic reply");
    write_control(&control, "valid", &valid_response, "unused error");

    let model = agent::Model {
        source: agent::Source::Local,
        id: "isolated-mock-model".to_string(),
        label: "Isolated Mock Model".to_string(),
    };
    let local = agent::LocalConfig {
        base_url: "http://127.0.0.1:9/v1".to_string(),
        key_env: String::new(),
    };
    let forbidden = forbidden_needles(
        &sandbox, &workspace, &history, &memory, &wav_path, &sentinels,
    );

    let (events, text, new_captures) = run_proposal_scenario(
        "valid",
        corrected,
        &model,
        &local,
        &control,
        Duration::from_secs(20),
    );
    assert_success_events(&events, "valid");
    assert_eq!(text, valid_response);
    assert_eq!(new_captures.len(), 1);
    assert_exact_request(
        &new_captures[0],
        "valid",
        &expected_prompt,
        &sandbox,
        &forbidden,
    );

    let proposed = proposal::parse_response(&text).expect("valid multi-node response parses");
    assert_eq!(proposed.node_count(), 5);
    assert_eq!(proposed.edge_count(), 4);
    assert_eq!(proposed.image_count(), 0);
    assert!(proposed.strokes().is_empty());
    assert!(proposed.build_instruction().is_none());
    proposed.validate().expect("proposed graph validates");
    proposed.compile().expect("proposed graph compiles");
    let proposed_before = proposed.clone();

    // -- Step 3: non-destructive merge preserving existing strokes -------------
    let mut existing = graph::Graph::new();
    existing
        .set_build_instruction(Some(
            "Existing build instruction remains untouched.".to_string(),
        ))
        .unwrap();
    let existing_guard = existing
        .add_node(
            graph::NodeKind::System,
            "Existing guard",
            format!("{} Keep existing work.", sentinels.graph),
            24.0,
            36.0,
        )
        .expect("add existing system node");
    let existing_work = existing
        .add_node(
            graph::NodeKind::Function,
            "Existing work",
            "Keep existing work intact.",
            320.0,
            90.0,
        )
        .expect("add existing function node");
    let existing_edge = existing
        .connect(existing_guard, existing_work)
        .expect("connect existing nodes");
    let existing_strokes = vec![
        graph::Stroke {
            points: vec![
                graph::InkPoint {
                    x: 600.0,
                    y: 40.0,
                    pressure: 1.0,
                },
                graph::InkPoint {
                    x: 740.0,
                    y: 120.0,
                    pressure: 0.8,
                },
            ],
            color: 0x00E6_3946,
            width: 12.0,
        },
        graph::Stroke {
            points: vec![
                graph::InkPoint {
                    x: 650.0,
                    y: 260.0,
                    pressure: 0.6,
                },
                graph::InkPoint {
                    x: 790.0,
                    y: 300.0,
                    pressure: 1.0,
                },
            ],
            color: 0x0012_7A5A,
            width: 8.0,
        },
    ];
    for stroke in &existing_strokes {
        existing
            .add_stroke(stroke.clone())
            .expect("add existing ink stroke");
    }
    existing.validate().expect("existing graph validates");
    let existing_before = existing.clone();

    let merged = proposal::merge(&existing, &proposed).expect("merge valid proposal");
    assert_eq!(existing, existing_before, "merge must not mutate existing");
    assert_eq!(proposed, proposed_before, "merge must not mutate proposed");
    assert_eq!(
        merged.node_count(),
        existing.node_count() + proposed.node_count()
    );
    assert_eq!(
        merged.edge_count(),
        existing.edge_count() + proposed.edge_count()
    );
    assert_eq!(merged.build_instruction(), existing.build_instruction());
    assert_eq!(merged.image_count(), existing.image_count());
    assert_eq!(
        merged.strokes(),
        existing_strokes.as_slice(),
        "existing freehand strokes must survive merge exactly"
    );
    for old_node in existing.nodes() {
        assert_eq!(merged.node(old_node.id), Some(old_node));
    }
    assert_eq!(merged.edges()[0].id, existing_edge);
    merged.validate().expect("merged graph validates");
    merged.compile().expect("merged graph compiles");
    merged.dependency_order().expect("merged graph is acyclic");

    let merged_editor = node_by_title(&merged, "Add note editor");
    let merged_save = node_by_title(&merged, "Save notes locally");
    let merged_search = node_by_title(&merged, "Add note search");
    let merged_check = node_by_title(&merged, "Verify notes workflow");
    assert!(has_edge(&merged, merged_editor.id, merged_save.id));
    assert!(has_edge(&merged, merged_save.id, merged_search.id));
    assert!(has_edge(&merged, merged_search.id, merged_check.id));
    for node in &merged.nodes()[existing.node_count()..] {
        assert!(
            node.x > 790.0 + existing_strokes[1].width * 0.5,
            "merged proposal group should sit clear of existing strokes, got {:?} at x={}",
            node.title,
            node.x
        );
    }

    // -- Step 4: JSON persistence roundtrip -----------------------------------
    let json_text = merged.to_json().expect("serialize merged graph");
    let from_json = graph::Graph::from_json(&json_text).expect("parse merged JSON");
    assert_eq!(from_json, merged);
    let graph_path = sandbox.join("persisted/speech-graph.json");
    merged.save_to_path(&graph_path).expect("save merged graph");
    let loaded = graph::Graph::load_from_path(&graph_path).expect("load persisted graph");
    assert_eq!(loaded, merged);
    assert_eq!(loaded.strokes(), existing_strokes.as_slice());
    let persisted: Value = serde_json::from_str(&fs::read_to_string(&graph_path).unwrap()).unwrap();
    assert_eq!(
        persisted["nodes"].as_array().unwrap().len(),
        merged.node_count()
    );
    assert_eq!(
        persisted["edges"].as_array().unwrap().len(),
        merged.edge_count()
    );
    assert_eq!(persisted["strokes"].as_array().unwrap().len(), 2);

    // -- Step 5: malformed reply is rejected without graph mutation ------------
    let malformed_response =
        r#"{"nodes":[{"id":"broken","kind":"function","title":"Broken","body":"cut off"}"#;
    write_control(&control, "malformed", malformed_response, "unused error");
    let (malformed_events, malformed_text, malformed_captures) = run_proposal_scenario(
        "malformed",
        corrected,
        &model,
        &local,
        &control,
        Duration::from_secs(20),
    );
    assert_success_events(&malformed_events, "malformed");
    assert_eq!(malformed_text, malformed_response);
    assert_eq!(malformed_captures.len(), 1);
    assert_exact_request(
        &malformed_captures[0],
        "malformed",
        &expected_prompt,
        &sandbox,
        &forbidden,
    );
    let malformed_error = proposal::parse_response(&malformed_text)
        .expect_err("truncated JSON reply must be rejected")
        .to_string();
    assert!(
        malformed_error.contains("JSON") || malformed_error.contains("incomplete"),
        "unexpected malformed reply error: {malformed_error}"
    );
    assert!(
        malformed_error.to_ascii_lowercase().contains("retry"),
        "malformed reply error should be actionable: {malformed_error}"
    );
    assert_eq!(
        merged, loaded,
        "malformed reply must not change merged graph"
    );

    // -- Step 6: failed provider reply surfaces an error, no graph mutation ----
    let failure_text = format!("simulated isolated provider failure {run_id}");
    write_control(&control, "failed", "unused response", &failure_text);
    let (failed_events, failed_text, failed_captures) = run_proposal_scenario(
        "failed",
        corrected,
        &model,
        &local,
        &control,
        Duration::from_secs(20),
    );
    assert_eq!(failed_text, "");
    assert!(
        failed_events.iter().any(|event| matches!(
            event,
            agent::Event::Error(message)
                if message.contains("simulated isolated provider failure")
        )),
        "failed provider reply should emit an Error event, got: {failed_events:#?}"
    );
    assert_eq!(failed_captures.len(), 1);
    assert_exact_request(
        &failed_captures[0],
        "failed",
        &expected_prompt,
        &sandbox,
        &forbidden,
    );
    assert_eq!(merged, loaded, "failed reply must not change merged graph");

    // -- Step 7: cancellation terminates the fake Pi promptly ------------------
    write_control(&control, "cancel", "unused response", "unused error");
    let before_cancel = read_captures(&control);
    let proposal_run = proposal::start(corrected, model.clone(), local.clone())
        .expect("start cancellable proposal run");
    let mut observed_events = Vec::new();
    let partial_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = partial_deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for partial fake response; events: {observed_events:#?}"
        );
        match proposal_run.run.events.recv_timeout(remaining) {
            Ok(agent::Event::Text(text))
                if text.contains("partial fake response before cancel") =>
            {
                break;
            }
            Ok(agent::Event::Done) => panic!("run finished before cancellation could be tested"),
            Ok(agent::Event::Error(message)) => {
                panic!("unexpected error before cancellation: {message}")
            }
            Ok(event) => observed_events.push(event),
            Err(error) => panic!("failed waiting for partial response: {error}"),
        }
    }
    let cancel_started = Instant::now();
    proposal_run.run.cancel();
    loop {
        let remaining = Duration::from_secs(5).saturating_sub(cancel_started.elapsed());
        assert!(
            !remaining.is_zero(),
            "cancelled proposal run did not finish promptly; events: {observed_events:#?}"
        );
        match proposal_run.run.events.recv_timeout(remaining) {
            Ok(agent::Event::Done) => {
                assert!(
                    proposal_run.run.events.try_recv().is_err(),
                    "events must not follow Done after cancellation"
                );
                break;
            }
            Ok(agent::Event::Error(message)) => {
                panic!("cancellation should not surface a spurious error: {message}")
            }
            Ok(event) => observed_events.push(event),
            Err(error) => panic!("failed waiting for Done after cancellation: {error}"),
        }
    }
    let cancel_elapsed = cancel_started.elapsed();
    assert!(
        cancel_elapsed < Duration::from_secs(5),
        "cancellation took too long: {cancel_elapsed:?}"
    );
    eprintln!(
        "aero speech-graph e2e: cancellation settled in {} ms",
        cancel_elapsed.as_millis()
    );
    drop(proposal_run);
    let after_cancel = read_captures(&control);
    assert_eq!(
        after_cancel.len(),
        before_cancel.len() + 1,
        "cancel scenario should have exactly one captured request"
    );
    let cancel_capture = after_cancel.last().unwrap();
    assert_exact_request(
        cancel_capture,
        "cancel",
        &expected_prompt,
        &sandbox,
        &forbidden,
    );
    #[cfg(target_os = "linux")]
    {
        let proc_path = Path::new("/proc").join(cancel_capture.pid.to_string());
        let reap_deadline = Instant::now() + Duration::from_secs(3);
        while proc_path.exists() && Instant::now() < reap_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !proc_path.exists(),
            "fake pi process {} still exists after cancellation",
            cancel_capture.pid
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!(
            "aero speech-graph e2e: NOTICE: /proc is only available on Linux; process cleanup for fake pi pid {} was not independently validated on this platform",
            cancel_capture.pid
        );
    }

    // -- Step 8: final isolation, cleanup, and persisted-state assertions ------
    let all_captures = read_captures(&control);
    let scenarios: Vec<&str> = all_captures
        .iter()
        .map(|record| record.scenario.as_str())
        .collect();
    assert_eq!(
        scenarios,
        vec!["valid", "malformed", "failed", "cancel"],
        "unexpected fake pi invocation sequence"
    );
    for record in &all_captures {
        assert_exact_request(
            record,
            &record.scenario,
            &expected_prompt,
            &sandbox,
            &forbidden,
        );
    }
    assert!(
        dir_entries(&sandbox.join("tmp")).is_empty(),
        "sandbox TMPDIR should be clean: {:?}",
        dir_entries(&sandbox.join("tmp"))
    );
    assert_eq!(
        fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        workspace_contents
    );
    assert_eq!(dir_entries(&workspace), vec!["notes.txt".to_string()]);
    assert_eq!(
        fs::read_to_string(history.join("chat.json")).unwrap(),
        history_contents
    );
    assert_eq!(
        fs::read_to_string(memory.join("workspace.md")).unwrap(),
        memory_contents
    );
    assert_eq!(
        fs::read_to_string(home.join(".pi/agent/settings.json")).unwrap(),
        home_config_contents
    );
    assert_eq!(
        files_under(&home),
        vec![home.join(".pi/agent/settings.json")],
        "the test must not create or change files in the sandbox HOME"
    );
    assert!(
        files_under(&xdg).is_empty(),
        "the test must not write XDG state: {:?}",
        files_under(&xdg)
    );
    let persisted_again =
        graph::Graph::load_from_path(&graph_path).expect("persisted graph still loads");
    assert_eq!(persisted_again, merged);
    assert_eq!(persisted_again.strokes(), existing_strokes.as_slice());
    eprintln!(
        "aero speech-graph e2e: transcript reviewed, exact request captured, graph merged, persisted strokes preserved, failure/cancel paths verified"
    );
}

// ---------------------------------------------------------------------------
// Scenario helpers
// ---------------------------------------------------------------------------

fn write_control(control: &Path, scenario: &str, response: &str, error: &str) {
    fs::write(control.join("scenario.txt"), scenario).expect("write fake pi scenario");
    fs::write(control.join("response.txt"), response).expect("write fake pi response");
    fs::write(control.join("error.txt"), error).expect("write fake pi error");
}

fn read_captures(control: &Path) -> Vec<CaptureRecord> {
    let path = control.join("capture.jsonl");
    if !path.exists() {
        return Vec::new();
    }
    fs::read_to_string(&path)
        .expect("read fake pi capture log")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("parse fake pi capture JSONL"))
        .collect()
}

fn run_proposal_scenario(
    label: &str,
    corrected: &str,
    model: &agent::Model,
    local: &agent::LocalConfig,
    control: &Path,
    timeout: Duration,
) -> (Vec<agent::Event>, String, Vec<CaptureRecord>) {
    let before = read_captures(control).len();
    let mut proposal_run = proposal::start(corrected, model.clone(), local.clone())
        .unwrap_or_else(|error| panic!("{label}: proposal::start failed: {error:#}"));
    let events = collect_run_events(&mut proposal_run.run, timeout, label);
    let text = text_events(&events);
    drop(proposal_run);
    let captures = read_captures(control);
    assert_eq!(
        captures.len(),
        before + 1,
        "{label}: expected one new fake pi capture, got {}",
        captures.len() - before
    );
    let new_capture = captures.last().unwrap().clone();
    (events, text, vec![new_capture])
}

fn collect_run_events(run: &mut agent::Run, timeout: Duration, label: &str) -> Vec<agent::Event> {
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            run.cancel();
            panic!("{label}: timed out after {timeout:?}; events so far: {events:#?}");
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
                panic!("{label}: timed out after {timeout:?}; events so far: {events:#?}");
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("{label}: event stream closed before Done; events so far: {events:#?}");
            }
        }
    }
    events
}

fn assert_success_events(events: &[agent::Event], label: &str) {
    let errors: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            agent::Event::Error(message) => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        errors.is_empty(),
        "{label}: expected no errors, got {errors:#?}\nevents: {events:#?}"
    );
}

fn text_events(events: &[agent::Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            agent::Event::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn forbidden_needles(
    sandbox: &Path,
    workspace: &Path,
    history: &Path,
    memory: &Path,
    wav_path: &Path,
    sentinels: &Sentinels,
) -> Vec<String> {
    let mut needles = vec![
        sentinels.workspace.clone(),
        sentinels.chat.clone(),
        sentinels.memory.clone(),
        sentinels.graph.clone(),
        sentinels.home_config.clone(),
        CANARY_CREDENTIAL.to_string(),
        sandbox.to_string_lossy().into_owned(),
        workspace.to_string_lossy().into_owned(),
        history.to_string_lossy().into_owned(),
        memory.to_string_lossy().into_owned(),
        wav_path.to_string_lossy().into_owned(),
    ];
    for key in [ENV_WHISPER_MODEL, ENV_WHISPER_CLI] {
        if let Some(value) = nonempty_env(key) {
            needles.push(PathBuf::from(value).to_string_lossy().into_owned());
        }
    }
    needles.sort();
    needles.dedup();
    needles
}

fn assert_exact_request(
    record: &CaptureRecord,
    label: &str,
    expected_prompt: &str,
    sandbox: &Path,
    forbidden: &[String],
) {
    assert_eq!(
        record.stdin, expected_prompt,
        "{label}: stdin must be exactly the reviewed/corrected proposal prompt"
    );
    assert_eq!(
        record.stdin_bytes,
        expected_prompt.len(),
        "{label}: captured byte length must match the exact prompt"
    );

    let cwd = PathBuf::from(&record.cwd);
    assert!(
        cwd.starts_with(sandbox.join("tmp")),
        "{label}: proposal cwd {} must be an isolated temporary workspace",
        cwd.display()
    );
    assert_ne!(
        cwd,
        sandbox.join("workspace"),
        "{label}: proposal must not run in the seeded real workspace"
    );
    assert!(
        record.cwd_entries.is_empty(),
        "{label}: isolated proposal workspace must start empty, saw {:?}",
        record.cwd_entries
    );

    let expected_home = sandbox.join("home").to_string_lossy().into_owned();
    assert_eq!(
        record.env.get("HOME").and_then(|value| value.as_deref()),
        Some(expected_home.as_str()),
        "{label}: fake pi HOME must be the disposable sandbox"
    );
    if let Some(Some(agent_dir)) = record.env.get("PI_CODING_AGENT_DIR") {
        assert!(
            Path::new(agent_dir).starts_with(sandbox.join("tmp")),
            "{label}: PI_CODING_AGENT_DIR must be session-local under sandbox tmp, got {agent_dir}"
        );
    }
    let expected_fake_pi = fake_pi_launcher_path(sandbox)
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        record
            .env
            .get(ENV_PI_CLI)
            .and_then(|value| value.as_deref()),
        Some(expected_fake_pi.as_str()),
        "{label}: fake pi must be selected through the absolute AERO_PI_CLI override"
    );
    let captured_path = record
        .env
        .get("PATH")
        .and_then(|value| value.as_deref())
        .expect("fake pi must capture its PATH");
    let first_path_entry = env::split_paths(OsStr::new(captured_path)).next();
    assert_eq!(
        first_path_entry,
        Some(sandbox.join("bin")),
        "{label}: fake pi PATH must prioritize only the sandbox fixture bin, got {captured_path:?}"
    );
    let allowed_env = allowed_child_env_keys();
    for key in &record.env_keys {
        assert!(
            allowed_env.iter().any(|allowed| allowed == key),
            "{label}: unexpected environment variable {key:?} exposed to fake pi; allowed keys: {allowed_env:?}"
        );
    }
    for required in [
        CHILD_SANDBOX_ENV,
        CHILD_WAV_ENV,
        CONTROL_ENV,
        "HOME",
        "TMPDIR",
        "PATH",
        "AERO_PI_CLI",
        "AERO_WHISPER_CLI",
        "AERO_WHISPER_MODEL",
        "PI_CODING_AGENT_DIR",
    ] {
        assert!(
            record.env_keys.iter().any(|key| key == required),
            "{label}: fake pi did not observe required isolated environment variable {required}"
        );
    }
    for forbidden_key in [
        "SSH_AUTH_SOCK",
        "GIT_ASKPASS",
        "AERO_OPENCODE_CLI",
        "AERO_CODEX_CLI",
    ] {
        assert!(
            !record.env_keys.iter().any(|key| key == forbidden_key),
            "{label}: ambient environment variable {forbidden_key} leaked into the isolated fake pi process"
        );
    }

    let combined = format!("{}\n{}", record.argv.join("\n"), record.stdin);
    for needle in forbidden {
        assert!(
            !combined.contains(needle),
            "{label}: request leaked forbidden local data {needle:?}"
        );
    }
    for marker in [
        "data:audio",
        "audio/wav",
        "audio/wave",
        "RIFF",
        "pcm_s16le",
        ";base64,",
    ] {
        assert!(
            !combined.contains(marker),
            "{label}: request must not carry audio/base64 marker {marker:?}"
        );
    }
    assert!(
        !contains_base64_blob(&combined),
        "{label}: request appears to contain a large base64 payload"
    );
    assert!(
        record
            .argv
            .iter()
            .all(|arg| !arg.starts_with('@') && !arg.ends_with(".wav")),
        "{label}: argv must not attach files or audio: {:?}",
        record.argv
    );
    assert!(
        record
            .argv
            .iter()
            .all(|arg| !arg.contains("Create a simple note")),
        "{label}: prompt text must be delivered via stdin, not argv: {:?}",
        record.argv
    );
    assert!(
        record.argv.iter().any(|arg| arg == "--no-tools"),
        "{label}: proposal run must be structurally tool-free (--no-tools), got: {:?}",
        record.argv
    );
    assert!(
        !record.argv.iter().any(|arg| arg == "--tools"),
        "{label}: proposal run must not expose an allowed-tools list, got: {:?}",
        record.argv
    );
    assert!(
        record
            .argv
            .windows(2)
            .any(|pair| pair[0] == "--exclude-tools" && pair[1] == "*"),
        "{label}: proposal run should exclude every tool class, got: {:?}",
        record.argv
    );
    assert!(
        record.argv.iter().any(|arg| arg == "--no-context-files"),
        "{label}: proposal run must not load ambient context files, got: {:?}",
        record.argv
    );
}

fn contains_base64_blob(text: &str) -> bool {
    text.split(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'
            )
    })
    .any(|token| {
        token.len() >= 128
            && token
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '='))
    })
}

fn assert_canonical_wav(path: &Path) {
    let bytes = fs::read(path).expect("read synthesized WAV");
    assert!(bytes.len() > 44, "WAV is too short");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let mut offset = 12usize;
    let mut saw_fmt = false;
    let mut saw_data = false;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(
            bytes[offset + 4..offset + 8]
                .try_into()
                .expect("WAV chunk size"),
        ) as usize;
        let body = offset + 8;
        assert!(body + size <= bytes.len(), "truncated WAV chunk");
        if id == b"fmt " {
            assert!(size >= 16);
            let format = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
            let channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
            let sample_rate =
                u32::from_le_bytes(bytes[body + 4..body + 8].try_into().expect("sample rate"));
            let bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
            assert_eq!(format, 1, "WAV must be PCM");
            assert_eq!(channels, 1, "WAV must be mono");
            assert_eq!(sample_rate, 16_000, "WAV must be 16 kHz");
            assert_eq!(bits, 16, "WAV must be PCM16");
            saw_fmt = true;
        } else if id == b"data" {
            assert!(
                size > 0 && size.is_multiple_of(2),
                "WAV data chunk must contain PCM16 samples"
            );
            saw_data = true;
        }
        offset = body + size + (size % 2);
    }
    assert!(saw_fmt && saw_data, "WAV missing fmt or data chunk");
}

fn node_by_title<'a>(graph: &'a graph::Graph, title: &str) -> &'a graph::Node {
    graph
        .nodes()
        .iter()
        .find(|node| node.title == title)
        .unwrap_or_else(|| panic!("missing node {title:?}"))
}

fn has_edge(graph: &graph::Graph, from: graph::NodeId, to: graph::NodeId) -> bool {
    graph
        .edges()
        .iter()
        .any(|edge| edge.from == from && edge.to == to)
}

fn dir_entries(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .unwrap_or_else(|error| panic!("read directory {}: {error}", path.display()))
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn files_under(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !path.exists() {
        return out;
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("read directory") {
            let entry = entry.expect("directory entry");
            let file_type = entry.file_type().expect("entry type");
            if file_type.is_dir() {
                stack.push(entry.path());
            } else {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    out
}

fn allowed_child_env_keys() -> Vec<&'static str> {
    let mut keys = vec![
        CHILD_SANDBOX_ENV,
        CHILD_WAV_ENV,
        CONTROL_ENV,
        "HOME",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "PATH",
        ENV_WHISPER_MODEL,
        ENV_WHISPER_CLI,
        ENV_PI_CLI,
        "PI_OFFLINE",
        "PI_CODING_AGENT_DIR",
        "NO_PROXY",
        "no_proxy",
        "TERM",
        "NO_COLOR",
        "RUST_BACKTRACE",
        "LD_LIBRARY_PATH",
        // CPython 3.7+ may coerce the C locale by setting LC_CTYPE in its own
        // process at startup; the child environment itself is cleared first.
        "LC_CTYPE",
    ];
    keys.extend_from_slice(CANARY_ENV_KEYS);
    #[cfg(windows)]
    keys.extend(["SystemRoot", "ComSpec", "PATHEXT"]);
    keys
}
