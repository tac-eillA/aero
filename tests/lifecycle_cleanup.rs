//! Isolated lifecycle tests for cancellation, bounded quit cleanup, and
//! guarded stale temp-root recovery. Uses only a fake Pi CLI script and
//! temporary directories; never contacts real providers, credentials, home
//! folders, audio devices, or the network.

#![cfg(unix)]

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use aero::agent::{self, LocalConfig, Model, Source};
use aero::private_temp::{cleanup_abandoned_tempdirs, private_owned_tempdir_in};
use aero::proposal;

static TEST_LOCK: Mutex<()> = Mutex::new(());

const OLD_AGE: Duration = Duration::from_secs(60 * 60 + 60);
const OWNER_MAGIC: &str = "aero-private-temp-v1";

struct EnvGuard {
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvGuard {
    fn new(keys: &[&str]) -> Self {
        let saved = keys
            .iter()
            .map(|key| ((*key).to_string(), std::env::var_os(key)))
            .collect();
        Self { saved }
    }

    fn set(&self, key: &str, value: impl AsRef<std::ffi::OsStr>) {
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
    }
}

fn set_old_mtime(path: &Path) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    let old = SystemTime::now() - OLD_AGE;
    file.set_modified(old).unwrap();
}

fn marker_path_for(dir: &Path) -> PathBuf {
    let parent = dir.parent().unwrap();
    let mut name = OsString::from(".");
    name.push(dir.file_name().unwrap());
    name.push(".aero-owner");
    parent.join(name)
}

fn write_private_file(path: &Path, bytes: &[u8]) {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    use std::io::Write as _;
    let mut file = options.open(path).unwrap();
    file.write_all(bytes).unwrap();
    file.flush().unwrap();
}

fn make_stale_raw_root(root: &Path, name: &str, magic: &str) -> (PathBuf, PathBuf) {
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let nested = dir.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
    write_private_file(&nested.join("prompt.tmp"), b"private prompt bytes");
    let marker = marker_path_for(&dir);
    write_private_file(&marker, format!("{magic}\npid=999999\n").as_bytes());
    set_old_mtime(&marker);
    (dir, marker)
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {}", path.display());
}

fn wait_for_absent(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    !path.exists()
}

fn proposal_workspaces(tmp_root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(tmp_root)
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name.starts_with("aero-proposal-")).then(|| entry.path())
        })
        .collect();
    out.sort();
    out
}

fn wait_for_text(
    run: &mut proposal::ProposalRun,
    timeout: Duration,
) -> (String, Vec<agent::Event>) {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for partial fake text; events: {seen:#?}"
        );
        match run.run.events.recv_timeout(remaining) {
            Ok(agent::Event::Text(text)) => {
                let partial = text.to_string();
                seen.push(agent::Event::Text(partial.clone()));
                if text.contains("partial fake text before cancel") {
                    return (text, seen);
                }
            }
            Ok(agent::Event::Done) => panic!("fake Pi finished before cancellation: {seen:#?}"),
            Ok(event) => seen.push(event),
            Err(err) => panic!("waiting for fake Pi text failed: {err}; events: {seen:#?}"),
        }
    }
}

fn drain_to_done(
    run: &mut proposal::ProposalRun,
    timeout: Duration,
    label: &str,
) -> Vec<agent::Event> {
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "{label}: timed out waiting for Done; events: {events:#?}"
        );
        match run.run.events.recv_timeout(remaining) {
            Ok(agent::Event::Done) => break,
            Ok(event) => events.push(event),
            Err(err) => panic!("{label}: waiting for Done failed: {err}; events: {events:#?}"),
        }
    }
    events
}

#[test]
fn slow_fake_cli_cancel_repeat_quit_and_guarded_cleanup() {
    let _lock = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let sandbox = tempfile::tempdir().expect("sandbox tempdir");
    let root = sandbox.path();
    let tmp_root = root.join("tmp");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let bin = root.join("bin");
    for dir in [
        tmp_root.clone(),
        home.clone(),
        xdg.join("config"),
        xdg.join("data"),
        xdg.join("cache"),
        xdg.join("state"),
        bin.clone(),
    ] {
        fs::create_dir_all(&dir).unwrap();
    }

    let script = bin.join("fake-pi");
    let observe = root.join("observe");
    let started = root.join("started");
    let survived = root.join("survived");
    let script_body = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf 'aero-fake-pi 0.0.1\n'
    exit 0
fi
printf '%s\n' "$PWD" > "$AERO_FAKE_OBSERVE"
ls -A . > "$AERO_FAKE_OBSERVE.entries"
printf 'started\n' > "$AERO_FAKE_STARTED"
printf '%s\n' '{"type":"message_start","message":{"role":"assistant","content":[]}}'
printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"partial fake text before cancel","contentIndex":0}}'
(sleep 1; printf 'late\n' > "$AERO_FAKE_SURVIVED") &
sleep 30
"#;
    fs::write(&script, script_body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let guard = EnvGuard::new(&[
        "HOME",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "PI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "AERO_PI_CLI",
        "AERO_FAKE_OBSERVE",
        "AERO_FAKE_STARTED",
        "AERO_FAKE_SURVIVED",
        "PATH",
    ]);
    guard.set("HOME", &home);
    guard.set("TMPDIR", &tmp_root);
    guard.set("XDG_CONFIG_HOME", xdg.join("config"));
    guard.set("XDG_DATA_HOME", xdg.join("data"));
    guard.set("XDG_CACHE_HOME", xdg.join("cache"));
    guard.set("XDG_STATE_HOME", xdg.join("state"));
    guard.set("PI_CODING_AGENT_DIR", root.join("unused-agent-dir"));
    guard.set("PI_CODING_AGENT_SESSION_DIR", root.join("sessions"));
    guard.set("AERO_PI_CLI", &script);
    guard.set("AERO_FAKE_OBSERVE", &observe);
    guard.set("AERO_FAKE_STARTED", &started);
    guard.set("AERO_FAKE_SURVIVED", &survived);
    let safe_path = format!("{}:/usr/bin:/bin", bin.display());
    guard.set("PATH", safe_path);

    // --- Phase 1: slow proposal job, empty cwd, repeated cancel -------------
    let model = Model {
        source: Source::Pi,
        id: "fake/vision".to_string(),
        label: "Fake vision".to_string(),
    };
    let local = LocalConfig {
        base_url: String::new(),
        key_env: String::new(),
    };
    let cancel = agent::CancellationHandle::new();
    let mut first = proposal::start_cancellable(
        "Private transcript that must never reach the cwd or marker",
        model.clone(),
        local.clone(),
        &cancel,
    )
    .expect("start slow fake proposal");
    let workspaces = proposal_workspaces(&tmp_root);
    assert_eq!(
        workspaces.len(),
        1,
        "expected one proposal workspace: {workspaces:?}"
    );
    let first_workspace = workspaces[0].clone();
    assert!(
        first_workspace
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("aero-proposal-"),
        "visible cwd must keep the managed proposal prefix: {first_workspace:?}"
    );
    assert_eq!(fs::read_dir(&first_workspace).unwrap().count(), 0);
    assert_eq!(
        fs::metadata(&first_workspace).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let first_marker = marker_path_for(&first_workspace);
    assert_eq!(
        first_marker.parent(),
        Some(tmp_root.as_path()),
        "owner marker must be adjacent, never inside the proposal cwd"
    );
    assert_eq!(
        fs::metadata(&first_marker).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let marker_body = fs::read_to_string(&first_marker).unwrap();
    assert!(marker_body.starts_with(OWNER_MAGIC));
    assert!(!marker_body.contains("Private transcript"));

    wait_for_file(&started, Duration::from_secs(3));
    let (partial, _) = wait_for_text(&mut first, Duration::from_secs(5));
    assert!(partial.contains("partial fake text before cancel"));
    assert_eq!(
        fs::read_to_string(&observe).unwrap().trim_end(),
        first_workspace.to_string_lossy(),
        "fake Pi must run with the isolated proposal workspace as cwd"
    );
    assert_eq!(
        fs::read_to_string(format!("{}.entries", observe.display()))
            .unwrap()
            .trim(),
        "",
        "fresh proposal cwd must remain empty (no owner marker inside)"
    );

    let repeated_start = Instant::now();
    first.run.cancel();
    first.run.cancel();
    let events = drain_to_done(&mut first, Duration::from_secs(5), "repeated cancel");
    assert!(
        repeated_start.elapsed() < Duration::from_secs(3),
        "repeated cancel took too long: {:?}",
        repeated_start.elapsed()
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, agent::Event::Error(_))),
        "user cancellation should not surface a spurious error: {events:#?}"
    );
    drop(first);
    assert!(
        agent::shutdown_workers_for_exit(Duration::from_secs(3)),
        "reaper/worker should finish promptly after cancellation"
    );
    assert!(
        wait_for_absent(&first_workspace, Duration::from_secs(2)),
        "proposal workspace leaked after cancel/drop"
    );
    assert!(
        !first_marker.exists(),
        "proposal owner marker leaked after drop"
    );
    std::thread::sleep(Duration::from_millis(1300));
    assert!(!survived.exists(), "fake child survived cancellation");

    // --- Phase 2: quit-style agent shutdown cancels a live run --------------
    let _ = fs::remove_file(&started);
    let _ = fs::remove_file(&observe);
    let mut second = proposal::start("Second private transcript", model.clone(), local.clone())
        .expect("start second slow fake proposal");
    let second_workspaces = proposal_workspaces(&tmp_root);
    assert_eq!(second_workspaces.len(), 1);
    let second_workspace = second_workspaces[0].clone();
    let second_marker = marker_path_for(&second_workspace);
    let (_partial, _) = wait_for_text(&mut second, Duration::from_secs(5));
    let quit_started = Instant::now();
    assert!(
        agent::shutdown_workers_for_exit(Duration::from_secs(3)),
        "bounded agent quit wait did not finish"
    );
    assert!(
        quit_started.elapsed() < Duration::from_secs(3),
        "agent quit wait was not bounded: {:?}",
        quit_started.elapsed()
    );
    assert!(
        wait_for_absent(&second_workspace, Duration::from_secs(2)),
        "quit-style cancellation must clean the retained proposal workspace"
    );
    assert!(!second_marker.exists());
    std::thread::sleep(Duration::from_millis(1300));
    assert!(!survived.exists(), "quit-cancelled fake child survived");
    second.run.cancel();
    drop(second);
    assert!(proposal_workspaces(&tmp_root).is_empty());
    assert!(agent::shutdown_workers_for_exit(Duration::from_secs(2)));

    // --- Phase 3: guarded stale cleanup under the isolated temp root --------
    let managed_prefixes = [
        "aero-proposal-",
        "aero-selection-",
        "aero-pi-",
        "aero-pi-images-",
        "aero-opencode-",
        "aero-opencode-config-",
        "aero-codex-",
    ];
    let mut stale = Vec::new();
    for (index, prefix) in managed_prefixes.iter().enumerate() {
        let name = format!("{prefix}stale{index}");
        stale.push(make_stale_raw_root(&tmp_root, &name, OWNER_MAGIC));
    }
    let recent_dir = tmp_root.join("aero-proposal-recent");
    fs::create_dir(&recent_dir).unwrap();
    fs::set_permissions(&recent_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let recent_marker = marker_path_for(&recent_dir);
    write_private_file(
        &recent_marker,
        format!("{OWNER_MAGIC}\npid=999999\n").as_bytes(),
    );

    let live = private_owned_tempdir_in(&tmp_root, "aero-selection-").unwrap();
    let live_path = live.path().to_path_buf();
    let live_marker = marker_path_for(&live_path);
    set_old_mtime(&live_marker);

    let unmarked = tmp_root.join("aero-pi-unmarked");
    fs::create_dir(&unmarked).unwrap();
    fs::set_permissions(&unmarked, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(unmarked.join("keep.txt"), b"user data").unwrap();

    let wrong_dir = tmp_root.join("aero-codex-wrongmagic");
    fs::create_dir(&wrong_dir).unwrap();
    fs::set_permissions(&wrong_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let wrong_marker = marker_path_for(&wrong_dir);
    write_private_file(&wrong_marker, b"not-aero\n");
    set_old_mtime(&wrong_marker);

    let unknown = make_stale_raw_root(&tmp_root, "aero-unknown-stale", OWNER_MAGIC);

    let symlink_target = tmp_root.join("symlink-target");
    fs::create_dir(&symlink_target).unwrap();
    fs::write(symlink_target.join("keep.txt"), b"keep").unwrap();
    let symlink_root = tmp_root.join("aero-proposal-symlink");
    std::os::unix::fs::symlink(&symlink_target, &symlink_root).unwrap();

    let suspicious_path = tmp_root.join("aero-codex-suspicious");
    fs::create_dir(&suspicious_path).unwrap();
    fs::set_permissions(&suspicious_path, fs::Permissions::from_mode(0o700)).unwrap();
    let outside = root.join("outside-target");
    fs::write(&outside, b"outside").unwrap();
    std::os::unix::fs::symlink(&outside, suspicious_path.join("link")).unwrap();
    let suspicious_marker = marker_path_for(&suspicious_path);
    write_private_file(
        &suspicious_marker,
        format!("{OWNER_MAGIC}\npid=999999\n").as_bytes(),
    );
    set_old_mtime(&suspicious_marker);

    let orphan_marker = tmp_root.join(".aero-pi-orphan.aero-owner");
    write_private_file(
        &orphan_marker,
        format!("{OWNER_MAGIC}\npid=999999\n").as_bytes(),
    );
    set_old_mtime(&orphan_marker);

    cleanup_abandoned_tempdirs();
    for (dir, marker) in stale {
        assert!(
            !dir.exists(),
            "stale managed root should be reclaimed: {dir:?}"
        );
        assert!(
            !marker.exists(),
            "stale managed marker should be reclaimed: {marker:?}"
        );
    }
    assert!(recent_dir.exists() && recent_marker.exists());
    assert!(live_path.exists() && live_marker.exists());
    assert!(unmarked.join("keep.txt").exists());
    assert!(wrong_dir.exists() && wrong_marker.exists());
    assert!(unknown.0.exists() && unknown.1.exists());
    assert!(symlink_target.join("keep.txt").exists());
    assert!(
        symlink_root
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(suspicious_path.exists());
    assert!(
        suspicious_path
            .join("link")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(suspicious_marker.exists());
    assert!(outside.exists());
    assert!(!orphan_marker.exists());

    drop(live);
    assert!(!live_path.exists());
    assert!(!live_marker.exists());
    drop(guard);
}
