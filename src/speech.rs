//! Local, offline speech-to-text backed by whisper.cpp.
//!
//! This module runs the `whisper-cli` binary (CPU only) against a pinned
//! Whisper large-v3-turbo Q5_0 GGML model. Nothing is sent over the network
//! during transcription; the only network operation is the explicit
//! [`provision`] call that downloads the pinned model over HTTPS into
//! `<local app data>/aero/models` with streaming SHA-256 verification and an
//! atomic temp-file rename.
//!
//! Platform support: Linux, macOS, and Windows use the same pure-Rust HTTPS
//! downloader (`ureq` + `rustls`, no curl or shell required), SHA-256
//! verification (`sha2`), WAV validator, and direct `Command` invocation. Nix
//! is optional; `shell.nix` only provides `whisper-cli` and bakes its path
//! into the binary when built inside `nix-shell`.
//!
//! Executable lookup order (`whisper-cli.exe` on Windows):
//! 1. `AERO_WHISPER_CLI` override.
//! 2. Packaged next to the app binary (on macOS also `Contents/Resources` and
//!    `Contents/Helpers`; on Windows/Linux the executable's directory, `bin/`,
//!    `resources/`, or `whisper/`), with or without `.exe`.
//! 3. Compile-time Nix store path from `shell.nix`, if that binary still
//!    exists.
//! 4. Executable `PATH` entries (absolute directories, explicitly joined with
//!    the platform executable name).
//! 5. Common per-user/system Nix profile locations and a `/nix/store` scan
//!    (NixOS fallback when the app was built outside `nix-shell`).
//!
//! Model lookup order: `AERO_WHISPER_MODEL` override; then the writable
//! app-data location `<local app data>/aero/models/ggml-large-v3-turbo-q5_0.bin`
//! (`%LOCALAPPDATA%` on Windows, `~/Library/Application Support` on macOS,
//! `~/.local/share` on Linux); then packaged copies next to the binary (also
//! macOS `Contents/Resources/models`, Windows/Linux `models/` beside the
//! executable).
//!
//! Environment overrides:
//! * `AERO_WHISPER_CLI` – executable to use instead of the resolved
//!   `whisper-cli`.
//! * `AERO_WHISPER_MODEL` – custom GGML/GGUF model file. When set, the pinned
//!   default model is neither required nor downloaded by [`provision`].
//!
//! [`transcribe`] accepts only canonical 16 kHz mono 16-bit little-endian PCM
//! WAV files (the format produced by [`crate::recording`]). Unsupported WAVs
//! are rejected with a clear message; converting audio is left to the caller
//! (for example with `ffmpeg -i in -ar 16000 -ac 1 -c:a pcm_s16le out.wav`).

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use tempfile::{Builder as TempBuilder, NamedTempFile, TempDir};

use crate::agent::host::{self, FallbackEnv, Platform};

/// File name of the pinned default model inside `<local app data>/aero/models`.
pub const DEFAULT_MODEL_FILE: &str = "ggml-large-v3-turbo-q5_0.bin";

/// Pinned commit URL for Whisper large-v3-turbo Q5_0 (MIT, ggerganov/whisper.cpp).
pub const DEFAULT_MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo-q5_0.bin";

/// Exact expected byte count of [`DEFAULT_MODEL_FILE`].
pub const DEFAULT_MODEL_BYTES: u64 = 574_041_195;

/// Exact expected lowercase SHA-256 digest of [`DEFAULT_MODEL_FILE`].
pub const DEFAULT_MODEL_SHA256: &str =
    "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2";

/// License of the pinned Whisper large-v3-turbo Q5_0 model (MIT).
pub const DEFAULT_MODEL_LICENSE: &str = "MIT";

/// Environment variable overriding the `whisper-cli` executable.
const ENV_CLI: &str = "AERO_WHISPER_CLI";
/// Environment variable overriding the model file.
const ENV_MODEL: &str = "AERO_WHISPER_MODEL";
/// Nix store `whisper-cli` path baked into the binary when built via
/// `nix-shell` (see `shell.nix`; `option_env!` reads `AERO_WHISPER_CLI_BUILD`
/// at compile time).
const BUILT_CLI: Option<&str> = option_env!("AERO_WHISPER_CLI_BUILD");

#[cfg(windows)]
const CLI_FILE_NAME: &str = "whisper-cli.exe";
#[cfg(not(windows))]
const CLI_FILE_NAME: &str = "whisper-cli";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_GLOBAL_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CANCEL_CLEANUP_WAIT: Duration = Duration::from_millis(250);
const DOWNLOAD_BUFFER_BYTES: usize = 64 * 1024;
const HASH_BUFFER_BYTES: usize = 128 * 1024;
const MAX_STDERR_CHARS: usize = 2000;
/// Hard byte cap for a Whisper transcript, both on disk (where supported) and
/// in memory. Oversized output terminates whisper-cli and fails the job.
const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;
/// Cap for diagnostic stderr kept in memory while still draining the pipe.
const MAX_STDERR_BYTES: usize = 16 * 1024;
/// Private temp records older than this (and unlocked) may be reclaimed.
const ABANDONED_ARTIFACT_MIN_AGE: Duration = Duration::from_secs(60 * 60);
const STT_TEMP_PREFIX: &str = "aero-stt-";
const STT_OWNER_FILE: &str = ".aero-stt-owner";
const STT_OWNER_MAGIC: &str = "aero-speech-temp-v1";
const PART_OWNER_SUFFIX: &str = ".aero-owner";
const PART_OWNER_MAGIC: &str = "aero-model-partial-v1";
const MAX_WHISPER_THREADS: usize = 8;
const MAX_WAV_CHUNKS: usize = 64;
const WAV_SAMPLE_RATE: u32 = 16_000;
const WAV_CHANNELS: u16 = 1;
const WAV_BITS_PER_SAMPLE: u16 = 16;
const WAV_BLOCK_ALIGN: u16 = 2;
const WAV_BYTE_RATE: u32 = 32_000;
/// Upper bound on a single WAV accepted for transcription/import.
const MAX_WAV_DURATION: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_WAV_DATA_BYTES: u64 = MAX_WAV_DURATION.as_secs() * WAV_BYTE_RATE as u64;
const MAX_WAV_FILE_BYTES: u64 = MAX_WAV_DATA_BYTES + 1024 * 1024;

/// Report whether local speech-to-text is ready without touching the network
/// or hashing the model.
///
/// Returns a short ready label such as `Ready - local Whisper
/// large-v3-turbo Q5_0 (CPU)`, or an error explaining what is missing (CLI
/// and/or model), including the expected model path and how to override it.
pub fn status() -> Result<String> {
    status_for(resolve_cli(), resolve_model())
}

/// Install the pinned Whisper large-v3-turbo Q5_0 model for the current user.
///
/// The model is written to `<local app data>/aero/models` (`%LOCALAPPDATA%`
/// on Windows, `~/Library/Application Support` on macOS, `~/.local/share` on
/// Linux) via a cross-platform, HTTPS-only, unauthenticated Rust download
/// (`ureq` + `rustls`; no curl or shell needed) into a temporary file in the
/// same directory. The temporary file is verified against the pinned byte
/// count and SHA-256 before being atomically renamed into place.
///
/// A valid model already installed there, or a verified model packaged next
/// to the app binary, is reused. Existing files are never overwritten or
/// deleted: a wrong-sized, corrupt, or non-regular file at the destination is
/// reported as an error instead. If `AERO_WHISPER_MODEL` is set, provisioning
/// validates that custom path instead of downloading the default model.
///
/// Checks `cancel` between download chunks and during integrity hashing; on
/// cancellation or any failure the temporary file is removed.
pub fn provision(cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel, "speech model provisioning")?;
    // Process-level guard: overlapping provision attempts (for example two
    // panels racing to install the model) share one pinned destination and
    // must not race temporary files, hashing, or the final rename.
    let _provision_guard = ProvisionGuard::acquire()?;

    if let Some(override_model) = env_nonempty(ENV_MODEL) {
        let path = PathBuf::from(override_model);
        if let Err(err) = resolve_model_with(Some(&path), Path::new(""), &[]) {
            bail!(
                "AERO_WHISPER_MODEL is set to {}; point it at a valid local model file or unset it to install the default model ({err:#})",
                path.display()
            );
        }
        return Ok(());
    }

    let dir = models_dir()?;
    let final_path = dir.join(DEFAULT_MODEL_FILE);
    let packaged = packaged_model_candidates();
    provision_default_model(&dir, &final_path, &packaged, cancel)
}

/// Transcribe a 16 kHz mono 16-bit little-endian PCM WAV file locally.
///
/// The WAV header is validated before any process is launched; other formats
/// fail with an actionable error. The pinned model is integrity-checked (with
/// a metadata-keyed cache so repeated calls are fast), then `whisper-cli` is
/// run on CPU only with timestamps and log chatter suppressed. Temporary
/// transcript files are removed on success, error, timeout, and cancellation.
///
/// `cancel` is polled while the subprocess runs; cancelling terminates and
/// reaps `whisper-cli` promptly. An empty transcript (for example silence) is
/// returned as an error rather than an empty string.
pub fn transcribe(path: &Path, cancel: &AtomicBool) -> Result<String> {
    check_cancel(cancel, "speech recognition")?;
    validate_wav(path)?;
    check_cancel(cancel, "speech recognition")?;

    let cli = resolve_cli()?;
    let model = resolve_model()?;
    match model.kind {
        ModelKind::Pinned | ModelKind::Packaged => verify_pinned_model(&model.path, cancel, true)?,
        ModelKind::Override => {}
    }
    check_cancel(cancel, "speech recognition")?;

    let temp_root = env::temp_dir();
    run_whisper_cli(
        &cli,
        &model.path,
        path,
        cancel,
        TRANSCRIBE_TIMEOUT,
        &temp_root,
    )
}

/// Validate a local WAV and return its duration.
///
/// Uses the same strict canonical WAV validation as [`transcribe`]: mono,
/// 16 kHz, 16-bit little-endian PCM (including WAVE_FORMAT_EXTENSIBLE with a
/// PCM subformat), with complete consistent headers/chunks. Truncated, empty,
/// oversized, or inconsistent files are rejected.
pub fn wav_duration(path: &std::path::Path) -> anyhow::Result<std::time::Duration> {
    let info = validate_wav(path)?;
    wav_duration_from_data_bytes(info.data_bytes)
}

// ---------------------------------------------------------------------------
// Cancellation and small helpers
// ---------------------------------------------------------------------------

fn check_cancel(cancel: &AtomicBool, what: &str) -> Result<()> {
    if cancel.load(Ordering::SeqCst) {
        bail!("{what} cancelled");
    }
    Ok(())
}

static PROVISION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Process-wide RAII guard for model provisioning. Holding it serializes
/// provisioning across all panels/threads in this process; dropping it (on
/// success, error, cancellation, or panic) releases the slot.
struct ProvisionGuard;

impl ProvisionGuard {
    fn acquire() -> Result<Self> {
        PROVISION_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| anyhow!("speech model provisioning is already in progress"))
    }
}

impl Drop for ProvisionGuard {
    fn drop(&mut self) {
        PROVISION_ACTIVE.store(false, Ordering::Release);
    }
}

fn env_nonempty(key: &str) -> Option<OsString> {
    env::var_os(key).filter(|value| !value.is_empty())
}

/// Create a temporary directory that is private from the moment it exists
/// (0700 on Unix, requested at mkdir time so umask 022 cannot expose it).
pub(crate) fn create_private_tempdir_in(prefix: &str, parent: &Path) -> io::Result<TempDir> {
    let mut builder = TempBuilder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    let dir = builder.tempdir_in(parent)?;
    #[cfg(unix)]
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Create/truncate a private file with mode 0600 from its first creation.
fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

// ---------------------------------------------------------------------------
// Private artifact ownership markers and abandoned-artifact cleanup
// ---------------------------------------------------------------------------

#[cfg(unix)]
unsafe extern "C" {
    fn geteuid() -> u32;
}

fn current_user_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(unsafe { geteuid() })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

pub(crate) fn metadata_owned_by_current_user(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        current_user_uid().is_some_and(|uid| meta.uid() == uid)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        // Temp/local-app-data directories are per-user on Windows/macOS.
        true
    }
}

#[cfg(unix)]
pub(crate) fn same_opened_file(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    before.dev() == after.dev() && before.ino() == after.ino()
}

#[cfg(not(unix))]
pub(crate) fn same_opened_file(_before: &fs::Metadata, _after: &fs::Metadata) -> bool {
    true
}

/// App-owned marker file holding an exclusive advisory lock for the lifetime
/// of a private speech artifact. The marker is created with `create_new` and a
/// fixed magic line so cleanup can prove the directory/file belongs to aero;
/// the unlocked-but-present state proves the owning process is gone.
#[derive(Debug)]
pub(crate) struct OwnedMarker {
    path: PathBuf,
    file: Option<File>,
    cleanup_on_drop: bool,
}

impl OwnedMarker {
    pub(crate) fn create(path: &Path, magic: &str) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(path)?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        let body = format!("{magic}\npid={}\n", std::process::id());
        if let Err(err) = file.write_all(body.as_bytes()).and_then(|()| file.flush()) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(err);
        }
        if file.try_lock().is_err() {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("could not lock private artifact marker {}", path.display()),
            ));
        }
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
            cleanup_on_drop: true,
        })
    }

    #[cfg(test)]
    pub(crate) fn abandon_for_test(mut self) {
        self.file.take();
        self.cleanup_on_drop = false;
    }
}

impl Drop for OwnedMarker {
    fn drop(&mut self) {
        // Close/release the advisory lock before unlinking (required on
        // Windows, harmless on Unix).
        self.file.take();
        if self.cleanup_on_drop {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) fn older_than(
    modified: io::Result<SystemTime>,
    now: SystemTime,
    min_age: Duration,
) -> bool {
    let Ok(modified) = modified else {
        return false;
    };
    now.duration_since(modified).is_ok_and(|age| age >= min_age)
}

/// Validate an app-owned marker and acquire its advisory lock. Returns `None`
/// for missing, symlinked, wrong-owner, wrong-magic, or currently locked
/// markers so live jobs and unrelated files are never touched.
pub(crate) fn try_lock_owned_marker(path: &Path, magic: &str) -> Option<(File, fs::Metadata)> {
    let before = fs::symlink_metadata(path).ok()?;
    if before.file_type().is_symlink()
        || !before.is_file()
        || !metadata_owned_by_current_user(&before)
    {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || !same_opened_file(&before, &meta)
        || !metadata_owned_by_current_user(&meta)
    {
        return None;
    }
    if file.try_lock().is_err() {
        return None;
    }
    let mut head = String::new();
    let mut reader = (&file).take(512);
    if reader.read_to_string(&mut head).is_err() || head.lines().next() != Some(magic) {
        let _ = file.unlock();
        return None;
    }
    Some((file, meta))
}

/// Whether a file metadata has exactly one directory entry (not a hardlink
/// alias of another file). On non-Unix platforms link aliases are not exposed.
pub(crate) fn has_single_link(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// Whether a directory metadata has the ordinary link count of an empty
/// private directory with no subdirectories or hardlink aliases.
pub(crate) fn directory_has_no_children_links(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.nlink() == 2
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// Whether a marker or private file has exact 0600 permission bits on Unix.
pub(crate) fn has_private_file_mode(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o777 == 0o600
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

struct SpeechTempDir {
    // Fields drop in declaration order: release/remove the marker first, then
    // let TempDir remove the private directory contents.
    _marker: OwnedMarker,
    dir: TempDir,
}

impl SpeechTempDir {
    fn create_in(parent: &Path) -> io::Result<Self> {
        let dir = create_private_tempdir_in(STT_TEMP_PREFIX, parent)?;
        let marker_path = dir.path().join(STT_OWNER_FILE);
        match OwnedMarker::create(&marker_path, STT_OWNER_MAGIC) {
            Ok(marker) => Ok(Self {
                _marker: marker,
                dir,
            }),
            Err(err) => {
                drop(dir);
                Err(err)
            }
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    #[cfg(test)]
    fn abandon_for_test(self) -> PathBuf {
        let Self { _marker, dir } = self;
        _marker.abandon_for_test();
        dir.keep()
    }
}

struct PartialDownload {
    // Field order: remove the partial model before deleting its marker/lock.
    temp: NamedTempFile,
    _owner: OwnedMarker,
}

impl PartialDownload {
    fn create_in(dir: &Path) -> Result<Self> {
        let prefix = format!(".{DEFAULT_MODEL_FILE}.part-");
        let mut builder = TempBuilder::new();
        builder.prefix(&prefix);
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o600));
        let temp = builder
            .tempfile_in(dir)
            .with_context(|| format!("create temporary download file in {}", dir.display()))?;
        let name = temp
            .path()
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| anyhow!("temporary download file name is not valid UTF-8"))?;
        let lock_path = dir.join(format!("{name}{PART_OWNER_SUFFIX}"));
        let owner = OwnedMarker::create(&lock_path, PART_OWNER_MAGIC).with_context(|| {
            format!(
                "create cleanup marker for temporary download file {}",
                temp.path().display()
            )
        })?;
        Ok(Self {
            temp,
            _owner: owner,
        })
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.temp.write_all(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.temp.as_file_mut().flush()
    }

    fn sync_all(&self) -> io::Result<()> {
        self.temp.as_file().sync_all()
    }
}

/// Reclaim private speech temp directories and partial model downloads that
/// are provably app-owned (marker magic + unlocked advisory lock + no symlink)
/// and older than [`ABANDONED_ARTIFACT_MIN_AGE`]. Best-effort and never
/// touches unmarked, locked/live, wrong-owner, symlinked, or recent entries.
pub fn cleanup_abandoned_artifacts() {
    let now = SystemTime::now();
    let temp_root = env::temp_dir();
    let _ = cleanup_abandoned_speech_dirs(&temp_root, ABANDONED_ARTIFACT_MIN_AGE, now);
    let _ =
        crate::recording::cleanup_abandoned_recordings(&temp_root, ABANDONED_ARTIFACT_MIN_AGE, now);
    if let Ok(dir) = models_dir() {
        let _ = cleanup_abandoned_model_parts(&dir, ABANDONED_ARTIFACT_MIN_AGE, now);
    }
}

fn cleanup_abandoned_speech_dirs(
    root: &Path,
    min_age: Duration,
    now: SystemTime,
) -> io::Result<usize> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !name.starts_with(STT_TEMP_PREFIX) || name.len() == STT_TEMP_PREFIX.len() {
            continue;
        }
        let dir_path = entry.path();
        let Ok(dir_meta) = fs::symlink_metadata(&dir_path) else {
            continue;
        };
        if dir_meta.file_type().is_symlink()
            || !dir_meta.is_dir()
            || !metadata_owned_by_current_user(&dir_meta)
        {
            continue;
        }
        let marker_path = dir_path.join(STT_OWNER_FILE);
        let Some((lock_file, marker_meta)) = try_lock_owned_marker(&marker_path, STT_OWNER_MAGIC)
        else {
            continue;
        };
        if !older_than(marker_meta.modified(), now, min_age) {
            drop(lock_file);
            continue;
        }
        let Ok(dir_entries) = fs::read_dir(&dir_path) else {
            drop(lock_file);
            continue;
        };
        let mut transcript_files = Vec::new();
        let mut valid = true;
        for entry in dir_entries.flatten() {
            let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
                valid = false;
                break;
            };
            if file_name != STT_OWNER_FILE && file_name != "transcript.txt" {
                valid = false;
                break;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                valid = false;
                break;
            };
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || !metadata_owned_by_current_user(&meta)
            {
                valid = false;
                break;
            }
            if file_name == "transcript.txt" {
                transcript_files.push(path);
            }
        }
        if !valid {
            drop(lock_file);
            continue;
        }
        let mut removed_all = true;
        for path in transcript_files {
            if fs::remove_file(&path).is_err() {
                removed_all = false;
                break;
            }
        }
        if !removed_all {
            drop(lock_file);
            continue;
        }
        drop(lock_file);
        let _ = fs::remove_file(&marker_path);
        if fs::remove_dir(&dir_path).is_ok() || fs::symlink_metadata(&dir_path).is_err() {
            removed += 1;
        }
    }
    Ok(removed)
}

fn cleanup_abandoned_model_parts(
    dir: &Path,
    min_age: Duration,
    now: SystemTime,
) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let prefix = format!(".{DEFAULT_MODEL_FILE}.part-");
    let mut removed = 0;
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(PART_OWNER_SUFFIX) {
            continue;
        }
        let part_name = &name[..name.len() - PART_OWNER_SUFFIX.len()];
        if !part_name.starts_with(&prefix) || part_name.len() <= prefix.len() {
            continue;
        }
        let marker_path = entry.path();
        let Some((lock_file, marker_meta)) = try_lock_owned_marker(&marker_path, PART_OWNER_MAGIC)
        else {
            continue;
        };
        if !older_than(marker_meta.modified(), now, min_age) {
            drop(lock_file);
            continue;
        }
        let part_path = dir.join(part_name);
        let part_meta = match fs::symlink_metadata(&part_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || !meta.is_file()
                    || !metadata_owned_by_current_user(&meta)
                    || !older_than(meta.modified(), now, min_age)
                {
                    drop(lock_file);
                    continue;
                }
                Some(meta)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(_) => {
                drop(lock_file);
                continue;
            }
        };
        if part_meta.is_some() && fs::remove_file(&part_path).is_err() && part_path.exists() {
            drop(lock_file);
            continue;
        }
        drop(lock_file);
        let _ = fs::remove_file(&marker_path);
        if fs::symlink_metadata(&part_path).is_err() && fs::symlink_metadata(&marker_path).is_err()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Make a path absolute without `canonicalize` (which yields `\\?\` paths on
/// Windows and can break external tools). Used so subprocesses can run with a
/// private working directory while still receiving absolute CLI arguments.
fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// Hash a file in bounded chunks, checking `cancel` before each read.
fn sha256_file(path: &Path, cancel: &AtomicBool) -> Result<String> {
    let mut file =
        File::open(path).with_context(|| format!("open {} for SHA-256 check", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_BUFFER_BYTES];
    loop {
        check_cancel(cancel, "model integrity check")?;
        let n = file
            .read(&mut buf)
            .with_context(|| format!("read {} for SHA-256 check", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_digest(&hasher.finalize()))
}

fn hex_digest(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Verify an existing file's exact byte count and SHA-256 without modifying it.
fn verify_file(
    path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    let meta = fs::metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() != expected_bytes {
        bail!(
            "{} has {} bytes, expected {}",
            path.display(),
            meta.len(),
            expected_bytes
        );
    }
    let actual = sha256_file(path, cancel)?;
    if actual != expected_sha256 {
        bail!(
            "{} failed SHA-256 verification (expected {}, got {})",
            path.display(),
            expected_sha256,
            actual
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// whisper-cli resolution
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &fs::Metadata) -> bool {
    true
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && is_executable(&meta))
        .unwrap_or(false)
}

/// Paths next to the executable where a packaged `whisper-cli` may live.
///
/// * Windows/Linux: beside the binary, in `bin/`, `resources/`, `whisper/`.
/// * macOS: the same, plus `Contents/Resources`, `Contents/Resources/bin`,
///   and `Contents/Helpers` when the executable is `Foo.app/Contents/MacOS/`.
fn packaged_cli_candidates_for_exe(exe: &Path) -> Vec<PathBuf> {
    let Some(dir) = exe.parent() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push = |path: PathBuf| {
        if !out.contains(&path) {
            out.push(path);
        }
    };

    push(dir.join(CLI_FILE_NAME));
    push(dir.join("bin").join(CLI_FILE_NAME));
    push(dir.join("resources").join(CLI_FILE_NAME));
    push(dir.join("whisper").join(CLI_FILE_NAME));

    // Generic Resources/Helpers sibling (e.g. `/opt/aero/MacOS/aero`).
    if let Some(parent) = dir.parent() {
        let resources = parent.join("Resources");
        push(resources.join(CLI_FILE_NAME));
        push(resources.join("bin").join(CLI_FILE_NAME));
    }

    // macOS app bundle: `Aero.app/Contents/MacOS/aero`.
    if dir.file_name().and_then(OsStr::to_str) == Some("MacOS")
        && let Some(contents) = dir.parent()
        && contents.file_name().and_then(OsStr::to_str) == Some("Contents")
    {
        push(contents.join("Resources").join(CLI_FILE_NAME));
        push(contents.join("Resources").join("bin").join(CLI_FILE_NAME));
        push(contents.join("Helpers").join(CLI_FILE_NAME));
    }

    out
}

fn packaged_cli_candidates() -> Vec<PathBuf> {
    env::current_exe()
        .map(|exe| packaged_cli_candidates_for_exe(&exe))
        .unwrap_or_default()
}

fn resolve_cli() -> Result<PathBuf> {
    let override_path = env_nonempty(ENV_CLI).map(PathBuf::from);
    let packaged = packaged_cli_candidates();
    let path_env = env::var_os("PATH");
    let home = dirs::home_dir();
    #[cfg(unix)]
    let nix_store = Some(Path::new("/nix/store"));
    #[cfg(not(unix))]
    let nix_store: Option<&Path> = None;
    resolve_cli_with(
        override_path,
        &packaged,
        BUILT_CLI,
        path_env.as_deref(),
        home.as_deref(),
        nix_store,
    )
}

/// Pure CLI resolution used by [`resolve_cli`] and tests.
///
/// Order: explicit `AERO_WHISPER_CLI` override (must be valid), packaged
/// locations next to the app binary, compile-time Nix store path from
/// `shell.nix`, first `whisper-cli` on `PATH`, common Nix profile/system
/// locations, then a scan of the Nix store (for binaries built outside the
/// Nix shell on a NixOS machine).
fn resolve_cli_with(
    override_path: Option<PathBuf>,
    packaged_candidates: &[PathBuf],
    build_path: Option<&str>,
    path_env: Option<&OsStr>,
    home: Option<&Path>,
    nix_store: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(path) = override_path {
        if !path.is_absolute() {
            bail!(
                "{ENV_CLI} is set to {} but must be an absolute path to an executable file",
                path.display()
            );
        }
        if is_executable_file(&path) {
            return Ok(path);
        }
        bail!(
            "{ENV_CLI} is set to {} but that is not an executable file",
            path.display()
        );
    }

    for candidate in packaged_candidates {
        if is_executable_file(candidate) {
            return Ok(candidate.clone());
        }
    }

    if let Some(built) = build_path.map(str::trim).filter(|p| !p.is_empty()) {
        let candidate = PathBuf::from(built);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }

    if let Some(path_env) = path_env {
        // Ignore empty/relative PATH entries to avoid accidentally picking up
        // an executable from the current working directory. Windows PATH
        // entries are sometimes quoted. Shared with the agent CLI resolver.
        for dir in host::split_absolute_path_entries(Platform::current(), path_env) {
            let candidate = dir.join(CLI_FILE_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    #[cfg(unix)]
    if let Some(home) = home {
        // Nix profiles are a primary install location for whisper-cli on any
        // Unix host (including Nix on macOS), independent of GUI PATH.
        for dir in [
            home.join(".nix-profile/bin"),
            home.join(".local/state/nix/profile/bin"),
        ] {
            let candidate = dir.join(CLI_FILE_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    if let Some(home) = home {
        // Align with agent CLI resolution: Nix profiles, ~/.local/bin and
        // standard JavaScript manager locations (and Homebrew/local binaries
        // on macOS when built for that platform).
        for dir in host::fallback_dirs(Platform::current(), Some(home), &FallbackEnv::current()) {
            let candidate = dir.join(CLI_FILE_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    } else {
        for dir in host::fallback_dirs(Platform::current(), None, &FallbackEnv::current()) {
            let candidate = dir.join(CLI_FILE_NAME);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    #[cfg(unix)]
    for candidate in [
        "/run/current-system/sw/bin/whisper-cli",
        "/run/wrappers/bin/whisper-cli",
        "/nix/var/nix/profiles/default/bin/whisper-cli",
    ] {
        let candidate = Path::new(candidate);
        if is_executable_file(candidate) {
            return Ok(candidate.to_path_buf());
        }
    }

    if let Some(store) = nix_store
        && let Ok(entries) = fs::read_dir(store)
    {
        let mut candidates: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.contains("whisper-cpp") {
                    let candidate = entry.path().join("bin").join(CLI_FILE_NAME);
                    if is_executable_file(&candidate) {
                        return Some(candidate);
                    }
                }
                None
            })
            .collect();
        candidates.sort();
        if let Some(found) = candidates.pop() {
            return Ok(found);
        }
    }

    bail!(
        "whisper-cli was not found. Place {CLI_FILE_NAME} next to the aero executable (on macOS also in Contents/Resources or Contents/MacOS; on Windows {CLI_FILE_NAME} beside aero.exe), install whisper.cpp on PATH, build with the project's Nix shell (shell.nix provides whisper-cpp), or set {ENV_CLI} to the executable"
    )
}

// ---------------------------------------------------------------------------
// Model path resolution, integrity, and provisioning
// ---------------------------------------------------------------------------

fn models_dir() -> Result<PathBuf> {
    let data =
        dirs::data_local_dir().ok_or_else(|| anyhow!("local app data directory is unavailable"))?;
    Ok(data.join("aero").join("models"))
}

fn default_model_path() -> Result<PathBuf> {
    Ok(models_dir()?.join(DEFAULT_MODEL_FILE))
}

/// Packaged model locations relative to the app executable.
///
/// * Windows/Linux: beside `aero.exe` / `aero`, and `models/`, `resources/`,
///   `resources/models/`, `whisper/` in the executable's directory.
/// * macOS: the same, plus `Contents/Resources` and `Contents/Resources/models`
///   for `Aero.app/Contents/MacOS/aero`.
fn packaged_model_candidates_for_exe(exe: &Path) -> Vec<PathBuf> {
    let Some(dir) = exe.parent() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push = |path: PathBuf| {
        if !out.contains(&path) {
            out.push(path);
        }
    };

    push(dir.join(DEFAULT_MODEL_FILE));
    push(dir.join("models").join(DEFAULT_MODEL_FILE));
    push(dir.join("resources").join(DEFAULT_MODEL_FILE));
    push(
        dir.join("resources")
            .join("models")
            .join(DEFAULT_MODEL_FILE),
    );
    push(dir.join("whisper").join(DEFAULT_MODEL_FILE));

    if let Some(parent) = dir.parent() {
        let resources = parent.join("Resources");
        push(resources.join(DEFAULT_MODEL_FILE));
        push(resources.join("models").join(DEFAULT_MODEL_FILE));
    }

    if dir.file_name().and_then(OsStr::to_str) == Some("MacOS")
        && let Some(contents) = dir.parent()
        && contents.file_name().and_then(OsStr::to_str) == Some("Contents")
    {
        let resources = contents.join("Resources");
        push(resources.join(DEFAULT_MODEL_FILE));
        push(resources.join("models").join(DEFAULT_MODEL_FILE));
        push(contents.join("Helpers").join(DEFAULT_MODEL_FILE));
    }

    out
}

fn packaged_model_candidates() -> Vec<PathBuf> {
    env::current_exe()
        .map(|exe| packaged_model_candidates_for_exe(&exe))
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelKind {
    Pinned,
    Packaged,
    Override,
}

#[derive(Debug, Clone)]
struct ResolvedModel {
    path: PathBuf,
    kind: ModelKind,
}

fn resolve_model() -> Result<ResolvedModel> {
    if let Some(override_model) = env_nonempty(ENV_MODEL) {
        return resolve_model_with(Some(Path::new(&override_model)), Path::new(""), &[]);
    }
    let default = default_model_path()?;
    let packaged = packaged_model_candidates();
    resolve_model_with(None, &default, &packaged)
}

fn resolve_model_with(
    override_path: Option<&Path>,
    default_path: &Path,
    packaged_candidates: &[PathBuf],
) -> Result<ResolvedModel> {
    if let Some(path) = override_path {
        let meta = fs::metadata(path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                anyhow!(
                    "{ENV_MODEL} is set to {} but the speech model file is missing: {err}. Point {ENV_MODEL} at a readable local model file, or unset it to use the default model",
                    path.display()
                )
            } else {
                anyhow!(
                    "{ENV_MODEL} is set to {} but the speech model file cannot be read: {err}. Point {ENV_MODEL} at a readable local model file, or unset it to use the default model",
                    path.display()
                )
            }
        })?;
        if !meta.is_file() {
            bail!(
                "{ENV_MODEL} points to {} which is not a regular file (corrupt or invalid override); refusing to modify it. Point {ENV_MODEL} at a compatible model file, or unset it to use the default model",
                path.display()
            );
        }
        if meta.len() == 0 {
            bail!(
                "{ENV_MODEL} points to {} which is empty (corrupt or incomplete override); replace it with a compatible model file, or unset {ENV_MODEL} to use the default model",
                path.display()
            );
        }
        return Ok(ResolvedModel {
            path: path.to_path_buf(),
            kind: ModelKind::Override,
        });
    }

    match fs::metadata(default_path) {
        Ok(meta) => {
            if !meta.is_file() {
                bail!(
                    "speech model path {} exists but is not a regular file (corrupt or invalid model path); refusing to modify it. Remove or replace the path manually, or set {ENV_MODEL} to a valid local model",
                    default_path.display()
                );
            }
            let len = meta.len();
            if len != DEFAULT_MODEL_BYTES {
                bail!(
                    "speech model at {} is corrupt or incomplete: it has {} bytes, expected {} bytes for Whisper large-v3-turbo Q5_0; refusing to overwrite it. Remove or replace the corrupt file manually and reinstall the model with provision(), or set {ENV_MODEL} to a valid local model",
                    default_path.display(),
                    len,
                    DEFAULT_MODEL_BYTES
                );
            }
            Ok(ResolvedModel {
                path: default_path.to_path_buf(),
                kind: ModelKind::Pinned,
            })
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut packaged_error: Option<anyhow::Error> = None;
            for candidate in packaged_candidates {
                match fs::metadata(candidate) {
                    Ok(meta) => {
                        if !meta.is_file() {
                            packaged_error.get_or_insert_with(|| {
                                anyhow!(
                                    "bundled speech model path {} is not a regular file (corrupt or invalid bundled model); replace it with a valid copy or set {ENV_MODEL} to a local model",
                                    candidate.display()
                                )
                            });
                            continue;
                        }
                        if meta.len() != DEFAULT_MODEL_BYTES {
                            packaged_error.get_or_insert_with(|| {
                                anyhow!(
                                    "bundled speech model at {} is corrupt or incomplete: it has {} bytes, expected {} bytes for Whisper large-v3-turbo Q5_0; replace the bundled copy or set {ENV_MODEL} to a valid local model",
                                    candidate.display(),
                                    meta.len(),
                                    DEFAULT_MODEL_BYTES
                                )
                            });
                            continue;
                        }
                        return Ok(ResolvedModel {
                            path: candidate.clone(),
                            kind: ModelKind::Packaged,
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        packaged_error.get_or_insert_with(|| {
                            anyhow!(
                                "inspect bundled speech model {} (corrupt or unreadable bundled model): {err}; replace the bundled copy or set {ENV_MODEL} to a valid local model",
                                candidate.display()
                            )
                        });
                    }
                }
            }
            if let Some(err) = packaged_error {
                return Err(err);
            }
            bail!(
                "speech model is not installed at {} (Whisper large-v3-turbo Q5_0, {} bytes) or next to the application executable. Install it with provision() or set {ENV_MODEL} to a compatible local model",
                default_path.display(),
                DEFAULT_MODEL_BYTES
            )
        }
        Err(err) => {
            Err(err).with_context(|| format!("inspect speech model {}", default_path.display()))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedStamp {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

fn verified_cache() -> &'static Mutex<Option<VerifiedStamp>> {
    static CACHE: OnceLock<Mutex<Option<VerifiedStamp>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn model_stamp(path: &Path) -> Result<VerifiedStamp> {
    let meta = fs::metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    Ok(VerifiedStamp {
        path: absolutize(path),
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

fn remember_verified(path: &Path) {
    if let Ok(stamp) = model_stamp(path)
        && let Ok(mut guard) = verified_cache().lock()
    {
        *guard = Some(stamp);
    }
}

fn verify_pinned_model(path: &Path, cancel: &AtomicBool, use_cache: bool) -> Result<()> {
    let stamp = model_stamp(path).map_err(|err| {
        anyhow!(
            "speech model at {} is corrupt or unreadable ({err:#}); replace it manually and reinstall with provision(), or set {ENV_MODEL} to a valid local model",
            path.display()
        )
    })?;
    if use_cache
        && let Ok(guard) = verified_cache().lock()
        && guard.as_ref() == Some(&stamp)
    {
        return Ok(());
    }
    if let Err(err) = verify_file(path, DEFAULT_MODEL_BYTES, DEFAULT_MODEL_SHA256, cancel) {
        if cancel.load(Ordering::SeqCst) {
            return Err(err);
        }
        bail!(
            "speech model at {} is corrupt or failed integrity verification ({err:#}); refusing to overwrite it. Remove the corrupt file manually and reinstall the model with provision(), or set {ENV_MODEL} to a valid local model",
            path.display()
        );
    }
    if let Ok(mut guard) = verified_cache().lock() {
        *guard = Some(stamp);
    }
    Ok(())
}

fn status_for(cli: Result<PathBuf>, model: Result<ResolvedModel>) -> Result<String> {
    match (cli, model) {
        (Ok(_), Ok(model)) => Ok(match model.kind {
            ModelKind::Pinned => "Ready - local Whisper large-v3-turbo Q5_0 (CPU)".to_string(),
            ModelKind::Packaged => {
                "Ready - local Whisper large-v3-turbo Q5_0 (CPU, bundled)".to_string()
            }
            ModelKind::Override => {
                let name = model
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| model.path.display().to_string());
                format!("Ready - local Whisper model {name}")
            }
        }),
        (cli, model) => {
            let mut reasons = Vec::new();
            if let Err(err) = cli {
                reasons.push(format!("{err:#}"));
            }
            if let Err(err) = model {
                reasons.push(format!("{err:#}"));
            }
            bail!("Speech-to-text is not ready: {}", reasons.join(" | "))
        }
    }
}

fn provision_default_model(
    dir: &Path,
    final_path: &Path,
    packaged_candidates: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<()> {
    check_cancel(cancel, "speech model provisioning")?;
    match fs::symlink_metadata(final_path) {
        Ok(_) => {
            verify_existing_pinned_model(final_path, cancel)?;
            return Ok(());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("inspect speech model path {}", final_path.display()));
        }
    }

    // A verified model bundled next to the app already satisfies provisioning;
    // reuse it without writing anything. Invalid bundled files are left alone.
    for candidate in packaged_candidates {
        if candidate == final_path {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(candidate) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != DEFAULT_MODEL_BYTES {
            continue;
        }
        match verify_file(candidate, DEFAULT_MODEL_BYTES, DEFAULT_MODEL_SHA256, cancel) {
            Ok(()) => {
                remember_verified(candidate);
                return Ok(());
            }
            Err(err) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(err);
                }
            }
        }
    }

    check_cancel(cancel, "speech model provisioning")?;
    fs::create_dir_all(dir)
        .with_context(|| format!("create speech model directory {}", dir.display()))?;
    check_cancel(cancel, "speech model provisioning")?;
    download_pinned_model(dir, final_path, cancel)
}

/// Validate a model file already present at the pinned destination. Never
/// modifies or removes it, even when invalid.
fn verify_existing_pinned_model(path: &Path, cancel: &AtomicBool) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("inspect existing speech model {}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!(
            "speech model path {} already exists and is not a regular file (corrupt or invalid model path); refusing to overwrite it. Remove or replace it manually, or set {ENV_MODEL} to a valid local model",
            path.display()
        );
    }
    let len = meta.len();
    if len != DEFAULT_MODEL_BYTES {
        bail!(
            "existing speech model at {} is corrupt or incomplete: it has {} bytes, expected {} bytes; refusing to overwrite it. Remove or replace the corrupt file manually and reinstall the model with provision(), or set {ENV_MODEL} to a valid local model",
            path.display(),
            len,
            DEFAULT_MODEL_BYTES
        );
    }
    if let Err(err) = verify_file(path, DEFAULT_MODEL_BYTES, DEFAULT_MODEL_SHA256, cancel) {
        if cancel.load(Ordering::SeqCst) {
            return Err(err);
        }
        bail!(
            "existing speech model at {} is corrupt or failed integrity verification ({err:#}); refusing to overwrite it. Remove the corrupt file manually and reinstall the model with provision(), or set {ENV_MODEL} to a valid local model",
            path.display()
        );
    }
    remember_verified(path);
    Ok(())
}

enum DownloadEvent {
    Start { content_length: Option<u64> },
    Data(Vec<u8>),
    Eof,
    Error(String),
}

fn begin_https_download(url: &str) -> Result<ureq::Agent> {
    if !url.starts_with("https://") {
        bail!("speech model download URL must use HTTPS: {url}");
    }
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(10)
        .max_redirects_will_error(true)
        .user_agent("aero/0.1 (local speech model download)")
        .timeout_resolve(Some(CONNECT_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(READ_TIMEOUT))
        .timeout_per_read(Some(READ_TIMEOUT))
        .timeout_per_write(Some(READ_TIMEOUT))
        .timeout_recv_body(Some(DOWNLOAD_GLOBAL_TIMEOUT))
        .timeout_global(Some(DOWNLOAD_GLOBAL_TIMEOUT))
        .build();
    Ok(config.into())
}

fn download_pinned_model(dir: &Path, final_path: &Path, cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel, "speech model download")?;
    let agent = begin_https_download(DEFAULT_MODEL_URL)?;
    download_model(
        agent,
        DEFAULT_MODEL_URL,
        dir,
        final_path,
        DEFAULT_MODEL_BYTES,
        DEFAULT_MODEL_SHA256,
        cancel,
        true,
    )
}

/// Stream an HTTP response body on a worker thread into a channel while the
/// caller owns the temporary file, hashes, and cancellation polling. Keeping
/// file ownership on the caller means cancel/error returns remove the temp
/// file immediately, even if a worker blocked in connect is still unwinding.
fn stream_download(
    agent: ureq::Agent,
    url: &str,
    expected_bytes: u64,
    tx: SyncSender<DownloadEvent>,
) -> std::result::Result<(), String> {
    let response = agent
        .get(url)
        .call()
        .map_err(|err| format!("download speech model from {url} failed: {err}"))?;
    let content_length = response.body().content_length();
    tx.send(DownloadEvent::Start { content_length })
        .map_err(|_| "speech model download cancelled".to_string())?;

    let (_, body) = response.into_parts();
    let mut reader = body.into_reader();
    let mut buf = vec![0u8; DOWNLOAD_BUFFER_BYTES];
    let mut sent: u64 = 0;
    loop {
        let n = reader.read(&mut buf).map_err(|err| {
            format!(
                "reading speech model download failed after {} of {} bytes: {err}",
                sent, expected_bytes
            )
        })?;
        if n == 0 {
            tx.send(DownloadEvent::Eof)
                .map_err(|_| "speech model download cancelled".to_string())?;
            return Ok(());
        }
        sent = sent.saturating_add(n as u64);
        tx.send(DownloadEvent::Data(buf[..n].to_vec()))
            .map_err(|_| "speech model download cancelled".to_string())?;
    }
}

fn wait_for_download_worker(worker: thread::JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if worker.is_finished() {
            let _ = worker.join();
            return;
        }
        if Instant::now() >= deadline {
            // The worker was told to shut down. If it is still in an
            // uninterruptible connect attempt, detaching lets cancellation
            // return promptly; it owns no files and is bounded by connect
            // timeouts.
            drop(worker);
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[allow(clippy::too_many_arguments)]
fn download_model(
    agent: ureq::Agent,
    url: &str,
    dir: &Path,
    final_path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    cancel: &AtomicBool,
    remember_pinned: bool,
) -> Result<()> {
    check_cancel(cancel, "speech model download")?;
    let (tx, rx) = mpsc::sync_channel::<DownloadEvent>(4);
    let worker_agent = agent.clone();
    let worker_url = url.to_string();
    let worker = thread::Builder::new()
        .name("aero-model-download".into())
        .spawn(move || {
            let result = stream_download(worker_agent, &worker_url, expected_bytes, tx.clone());
            if let Err(message) = result {
                let _ = tx.send(DownloadEvent::Error(message));
            }
        })
        .context("failed to start speech model download worker")?;

    let mut temp: Option<PartialDownload> = None;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let outcome: Result<()> = 'download: loop {
        if cancel.load(Ordering::SeqCst) {
            break Err(anyhow!("speech model download cancelled"));
        }
        match rx.recv_timeout(CANCEL_POLL_INTERVAL) {
            Ok(DownloadEvent::Start { content_length }) => {
                if cancel.load(Ordering::SeqCst) {
                    break Err(anyhow!("speech model download cancelled"));
                }
                if let Some(len) = content_length
                    && len != expected_bytes
                {
                    break Err(anyhow!(
                        "download server reported {} bytes for the speech model, expected {}; aborting before downloading",
                        len,
                        expected_bytes
                    ));
                }
                match PartialDownload::create_in(dir) {
                    Ok(file) => temp = Some(file),
                    Err(err) => break Err(err),
                }
            }
            Ok(DownloadEvent::Data(bytes)) => {
                if temp.is_none() {
                    break Err(anyhow!(
                        "speech model download sent body data before response headers"
                    ));
                }
                total = match total.checked_add(bytes.len() as u64) {
                    Some(total) => total,
                    None => break Err(anyhow!("speech model download size overflow")),
                };
                if total > expected_bytes {
                    break Err(anyhow!(
                        "speech model download exceeded the expected size ({} bytes); aborting",
                        expected_bytes
                    ));
                }
                hasher.update(&bytes);
                if let Some(file) = temp.as_mut()
                    && let Err(err) = file.write_all(&bytes)
                {
                    break Err(anyhow!(
                        "write temporary speech model in {}: {err}",
                        dir.display()
                    ));
                }
            }
            Ok(DownloadEvent::Eof) => {
                if temp.is_none() {
                    break Err(anyhow!(
                        "speech model download ended before response headers"
                    ));
                }
                break Ok(());
            }
            Ok(DownloadEvent::Error(message)) => break Err(anyhow!("{message}")),
            Err(RecvTimeoutError::Timeout) => continue 'download,
            Err(RecvTimeoutError::Disconnected) => {
                break Err(anyhow!(
                    "speech model download stopped unexpectedly before completion"
                ));
            }
        }
    };

    if let Err(err) = outcome {
        // Remove the temporary file before joining/returning so cancellation
        // and every failure leave no `.part-` file behind.
        drop(temp.take());
        agent.shutdown();
        drop(rx);
        wait_for_download_worker(worker, CANCEL_CLEANUP_WAIT);
        return Err(err);
    }

    // The worker sent Eof and exits immediately; join it before persisting.
    drop(rx);
    let _ = worker.join();

    check_cancel(cancel, "speech model download")?;
    if total != expected_bytes {
        bail!(
            "speech model download was incomplete: got {} bytes, expected {}",
            total,
            expected_bytes
        );
    }
    let actual_sha = hex_digest(&hasher.finalize());
    if actual_sha != expected_sha256 {
        bail!(
            "downloaded speech model failed SHA-256 verification (expected {}, got {}); temporary file discarded",
            expected_sha256,
            actual_sha
        );
    }

    let mut temp = temp.ok_or_else(|| anyhow!("speech model download had no temporary file"))?;
    temp.flush()
        .with_context(|| format!("flush temporary speech model in {}", dir.display()))?;
    temp.sync_all()
        .with_context(|| format!("sync temporary speech model in {}", dir.display()))?;

    check_cancel(cancel, "speech model download")?;
    persist_downloaded_model(temp, final_path, cancel, remember_pinned)
}

fn persist_downloaded_model(
    temp: PartialDownload,
    final_path: &Path,
    cancel: &AtomicBool,
    remember_pinned: bool,
) -> Result<()> {
    let PartialDownload { temp, _owner } = temp;
    let outcome = match temp.persist_noclobber(final_path) {
        Ok(_) => {
            if remember_pinned {
                remember_verified(final_path);
            }
            Ok(())
        }
        Err(err) => {
            let kind = err.error.kind();
            let message = err.error.to_string();
            // Dropping `err` also removes our temporary file.
            drop(err);
            if kind == io::ErrorKind::AlreadyExists {
                // Another process installed the model while we were downloading.
                // Reuse it only if it verifies; never clobber an existing file.
                verify_existing_pinned_model(final_path, cancel)?;
                Ok(())
            } else {
                bail!(
                    "could not save speech model to {}: {message}",
                    final_path.display()
                )
            }
        }
    };
    drop(_owner);
    outcome
}

// ---------------------------------------------------------------------------
// WAV validation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WavInfo {
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    data_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct FmtChunk {
    format: u16,
    channels: u16,
    sample_rate: u32,
    byte_rate: u32,
    block_align: u16,
    bits_per_sample: u16,
}

const CONVERT_HINT: &str =
    "Convert it first with: ffmpeg -i <input> -ar 16000 -ac 1 -c:a pcm_s16le <output.wav>";

const PCM_SUBFORMAT_GUID: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

fn wav_duration_from_data_bytes(data_bytes: u64) -> Result<Duration> {
    if data_bytes == 0 {
        bail!("WAV file contains no audio samples; expected 16 kHz mono 16-bit PCM WAV");
    }
    if !data_bytes.is_multiple_of(WAV_BLOCK_ALIGN as u64) {
        bail!(
            "WAV file has a truncated 16-bit sample ({data_bytes} data bytes); expected 16 kHz mono 16-bit PCM WAV"
        );
    }
    if data_bytes > MAX_WAV_DATA_BYTES {
        bail!(
            "WAV audio is too large: {} data bytes exceeds the maximum supported duration/size ({} seconds, {} bytes)",
            data_bytes,
            MAX_WAV_DURATION.as_secs(),
            MAX_WAV_DATA_BYTES
        );
    }
    let frames = data_bytes / WAV_BLOCK_ALIGN as u64;
    let secs = frames / WAV_SAMPLE_RATE as u64;
    let rem = frames % WAV_SAMPLE_RATE as u64;
    let nanos = (rem as u128 * 1_000_000_000u128 / WAV_SAMPLE_RATE as u128) as u32;
    Ok(Duration::new(secs, nanos))
}

/// Parse and strictly validate a canonical 16 kHz mono 16-bit PCM WAV file.
fn validate_wav(path: &Path) -> Result<WavInfo> {
    let meta =
        fs::metadata(path).with_context(|| format!("open speech audio {}", path.display()))?;
    if !meta.is_file() {
        bail!("speech audio {} is not a regular file", path.display());
    }
    let file_len = meta.len();
    if file_len < 12 {
        bail!(
            "{} is not a valid WAV file (too short). Supported input: 16 kHz mono 16-bit PCM WAV",
            path.display()
        );
    }
    if file_len > MAX_WAV_FILE_BYTES {
        bail!(
            "WAV file {} is too large ({} bytes; maximum supported is {} bytes / {} seconds)",
            path.display(),
            file_len,
            MAX_WAV_FILE_BYTES,
            MAX_WAV_DURATION.as_secs()
        );
    }
    let file = File::open(path).with_context(|| format!("open speech audio {}", path.display()))?;
    let mut reader = BufReader::new(file);

    let mut riff = [0u8; 12];
    reader
        .read_exact(&mut riff)
        .with_context(|| format!("read WAV header from {}", path.display()))?;
    if &riff[0..4] != b"RIFF" {
        bail!(
            "{} is not a supported WAV file (missing RIFF header; RF64 is not supported). Supported input: 16 kHz mono 16-bit PCM WAV. {CONVERT_HINT}",
            path.display()
        );
    }
    if &riff[8..12] != b"WAVE" {
        bail!(
            "{} is not a WAV file (missing WAVE signature). Supported input: 16 kHz mono 16-bit PCM WAV. {CONVERT_HINT}",
            path.display()
        );
    }

    let riff_size = u32::from_le_bytes([riff[4], riff[5], riff[6], riff[7]]) as u64;
    let riff_end = riff_size
        .checked_add(8)
        .ok_or_else(|| anyhow!("RIFF size overflow in {}", path.display()))?;
    if riff_end > file_len {
        bail!(
            "WAV file {} is truncated (RIFF header declares {} bytes, but the file is {} bytes)",
            path.display(),
            riff_size,
            file_len
        );
    }
    if riff_end < file_len {
        bail!(
            "WAV file {} has an inconsistent RIFF size (header declares {} bytes, but the file is {} bytes; unexpected trailing data)",
            path.display(),
            riff_size,
            file_len
        );
    }

    let mut fmt: Option<FmtChunk> = None;
    let mut data: Option<(u64, u64)> = None;
    let mut pos: u64 = 12;
    let mut chunks = 0usize;

    while pos < file_len {
        chunks += 1;
        if chunks > MAX_WAV_CHUNKS {
            bail!(
                "WAV file {} has too many chunks or is malformed; expected 16 kHz mono 16-bit PCM WAV",
                path.display()
            );
        }
        if file_len - pos < 8 {
            bail!(
                "WAV file {} is truncated or malformed: incomplete chunk header at offset {}",
                path.display(),
                pos
            );
        }
        reader
            .seek(SeekFrom::Start(pos))
            .with_context(|| format!("seek in WAV file {}", path.display()))?;
        let mut header = [0u8; 8];
        reader
            .read_exact(&mut header)
            .with_context(|| format!("read WAV chunk header in {}", path.display()))?;
        let id = [header[0], header[1], header[2], header[3]];
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as u64;
        let body = pos + 8;
        if &id == b"data" && size > MAX_WAV_DATA_BYTES {
            bail!(
                "WAV file {} is too large: data chunk declares {} bytes, exceeding the maximum supported duration/size ({} seconds, {} bytes)",
                path.display(),
                size,
                MAX_WAV_DURATION.as_secs(),
                MAX_WAV_DATA_BYTES
            );
        }
        let body_end = body
            .checked_add(size)
            .ok_or_else(|| anyhow!("WAV chunk size overflow in {}", path.display()))?;
        if body_end > file_len {
            bail!(
                "WAV file {} is truncated (chunk '{}' declares {} bytes past the end of the file)",
                path.display(),
                String::from_utf8_lossy(&id),
                size
            );
        }

        match &id {
            b"fmt " => {
                if fmt.is_some() {
                    bail!(
                        "WAV file {} has duplicate fmt chunks (inconsistent WAV structure)",
                        path.display()
                    );
                }
                if size < 16 {
                    bail!(
                        "WAV file {} has a truncated fmt chunk; expected 16 kHz mono 16-bit PCM WAV",
                        path.display()
                    );
                }
                let mut buf = [0u8; 40];
                let to_read = size.min(buf.len() as u64) as usize;
                reader
                    .read_exact(&mut buf[..to_read])
                    .with_context(|| format!("read WAV fmt chunk in {}", path.display()))?;
                let mut format = u16::from_le_bytes([buf[0], buf[1]]);
                let channels = u16::from_le_bytes([buf[2], buf[3]]);
                let sample_rate = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let byte_rate = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
                let block_align = u16::from_le_bytes([buf[12], buf[13]]);
                let bits_per_sample = u16::from_le_bytes([buf[14], buf[15]]);
                if format == 0xFFFE {
                    // WAVE_FORMAT_EXTENSIBLE: accept only when the subformat is PCM.
                    const SUBFORMAT_OFFSET: usize = 24;
                    if size < 40 || to_read < SUBFORMAT_OFFSET + PCM_SUBFORMAT_GUID.len() {
                        bail!(
                            "WAV file {} has a truncated WAVE_FORMAT_EXTENSIBLE fmt chunk. Supported input: 16 kHz mono 16-bit PCM WAV",
                            path.display()
                        );
                    }
                    let cb_size = u16::from_le_bytes([buf[16], buf[17]]) as u64;
                    if cb_size < 22 || size < 18 + cb_size {
                        bail!(
                            "WAV file {} has an invalid WAVE_FORMAT_EXTENSIBLE fmt chunk (cbSize {} in {} bytes)",
                            path.display(),
                            cb_size,
                            size
                        );
                    }
                    let valid_bits = u16::from_le_bytes([buf[18], buf[19]]);
                    if valid_bits != 0 && valid_bits != bits_per_sample {
                        bail!(
                            "WAV file {} has invalid valid-bits-per-sample {} (expected 16-bit PCM)",
                            path.display(),
                            valid_bits
                        );
                    }
                    if buf[SUBFORMAT_OFFSET..SUBFORMAT_OFFSET + PCM_SUBFORMAT_GUID.len()]
                        != PCM_SUBFORMAT_GUID
                    {
                        bail!(
                            "WAV file {} uses an unsupported WAVE_FORMAT_EXTENSIBLE subformat (not PCM). Supported input: 16 kHz mono 16-bit PCM WAV. {CONVERT_HINT}",
                            path.display()
                        );
                    }
                    format = 1;
                }
                fmt = Some(FmtChunk {
                    format,
                    channels,
                    sample_rate,
                    byte_rate,
                    block_align,
                    bits_per_sample,
                });
            }
            b"data" => {
                if data.is_some() {
                    bail!(
                        "WAV file {} has duplicate data chunks (inconsistent WAV structure)",
                        path.display()
                    );
                }
                if body_end != file_len {
                    bail!(
                        "WAV file {} has an inconsistent data chunk size (declared {} bytes, but the data chunk must be the final chunk and fill the rest of the file)",
                        path.display(),
                        size
                    );
                }
                if size == 0 {
                    bail!(
                        "WAV file {} contains no audio samples; expected 16 kHz mono 16-bit PCM WAV",
                        path.display()
                    );
                }
                if !size.is_multiple_of(WAV_BLOCK_ALIGN as u64) {
                    bail!(
                        "WAV file {} has a truncated 16-bit sample ({size} data bytes)",
                        path.display()
                    );
                }
                data = Some((body, size));
            }
            _ => {}
        }

        let padded_end = body_end
            .checked_add(size & 1)
            .ok_or_else(|| anyhow!("WAV chunk padding overflow in {}", path.display()))?;
        if padded_end > file_len {
            bail!(
                "WAV file {} is truncated (missing pad byte after chunk '{}')",
                path.display(),
                String::from_utf8_lossy(&id)
            );
        }
        pos = padded_end;
    }

    let fmt = fmt.ok_or_else(|| {
        anyhow!(
            "WAV file {} has no fmt chunk; expected 16 kHz mono 16-bit PCM WAV",
            path.display()
        )
    })?;
    let (_, data_size) = data.ok_or_else(|| {
        anyhow!(
            "WAV file {} has no data chunk; expected 16 kHz mono 16-bit PCM WAV",
            path.display()
        )
    })?;

    if fmt.format != 1 {
        bail!(
            "WAV file {} uses unsupported encoding (format tag {}; only PCM is supported). Supported input: 16 kHz mono 16-bit PCM WAV. {CONVERT_HINT}",
            path.display(),
            fmt.format
        );
    }
    if fmt.channels != WAV_CHANNELS
        || fmt.sample_rate != WAV_SAMPLE_RATE
        || fmt.bits_per_sample != WAV_BITS_PER_SAMPLE
    {
        bail!(
            "unsupported WAV format in {}: {} Hz, {} channel(s), {}-bit (expected 16 kHz, mono, 16-bit PCM s16le). {CONVERT_HINT}",
            path.display(),
            fmt.sample_rate,
            fmt.channels,
            fmt.bits_per_sample
        );
    }
    if fmt.block_align != WAV_BLOCK_ALIGN {
        bail!(
            "WAV file {} has invalid block alignment {} (expected 2 for 16-bit mono PCM)",
            path.display(),
            fmt.block_align
        );
    }
    if fmt.byte_rate != WAV_BYTE_RATE {
        bail!(
            "WAV file {} has invalid byte rate {} (expected 32000 for 16 kHz mono 16-bit PCM)",
            path.display(),
            fmt.byte_rate
        );
    }
    if data_size == 0 {
        bail!(
            "WAV file {} contains no audio samples; expected 16 kHz mono 16-bit PCM WAV",
            path.display()
        );
    }
    if data_size % WAV_BLOCK_ALIGN as u64 != 0 {
        bail!(
            "WAV file {} has a truncated 16-bit sample ({data_size} data bytes)",
            path.display()
        );
    }
    wav_duration_from_data_bytes(data_size)
        .map_err(|err| anyhow!("WAV file {}: {err:#}", path.display()))?;

    Ok(WavInfo {
        sample_rate: fmt.sample_rate,
        channels: fmt.channels,
        bits_per_sample: fmt.bits_per_sample,
        data_bytes: data_size,
    })
}

// ---------------------------------------------------------------------------
// whisper-cli subprocess
// ---------------------------------------------------------------------------

fn whisper_threads() -> usize {
    thread::available_parallelism()
        .map(|n| n.get().clamp(1, MAX_WHISPER_THREADS))
        .unwrap_or(4)
}

#[cfg(unix)]
fn is_text_file_busy(err: &io::Error) -> bool {
    // ETXTBSY on Linux/macOS: a transient race while a script/executable file
    // is still open for writing in another thread or process.
    err.raw_os_error() == Some(26)
}

#[cfg(not(unix))]
fn is_text_file_busy(_err: &io::Error) -> bool {
    false
}

fn spawn_whisper(command: &mut Command, cli: &Path, cancel: &AtomicBool) -> Result<Child> {
    let mut attempts = 0;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if is_text_file_busy(&err) && attempts < 10 => {
                attempts += 1;
                check_cancel(cancel, "speech recognition")?;
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "launch whisper-cli at {} (set {ENV_CLI} to override)",
                        cli.display()
                    )
                });
            }
        }
    }
}

struct BoundedOutput {
    bytes: Vec<u8>,
    limit: usize,
    total: u64,
    truncated: bool,
}

impl BoundedOutput {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            total: 0,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.total = self.total.saturating_add(chunk.len() as u64);
        let room = self.limit.saturating_sub(self.bytes.len());
        if room > 0 {
            let take = room.min(chunk.len());
            self.bytes.extend_from_slice(&chunk[..take]);
        }
        if self.total > self.limit as u64 {
            self.truncated = true;
        }
    }
}

struct PipeCollector {
    output: Arc<Mutex<BoundedOutput>>,
    thread: Option<thread::JoinHandle<()>>,
}

fn spawn_pipe_collector<R>(mut pipe: R, limit: usize, name: &str) -> io::Result<PipeCollector>
where
    R: Read + Send + 'static,
{
    let output = Arc::new(Mutex::new(BoundedOutput::new(limit)));
    let worker_output = Arc::clone(&output);
    let thread = thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let mut buffer = [0u8; 8192];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut guard = worker_output
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.push(&buffer[..n]);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })?;
    Ok(PipeCollector {
        output,
        thread: Some(thread),
    })
}

fn join_thread_bounded(handle: thread::JoinHandle<()>, grace: Duration) {
    if handle.is_finished() {
        let _ = handle.join();
        return;
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
    }
    // A descendant that escaped the killed process group may still hold the
    // pipe open; detach rather than block cancellation/exit. The reader only
    // writes bounded memory.
    drop(handle);
}

impl PipeCollector {
    fn finish(mut self, grace: Duration) -> (Vec<u8>, bool) {
        if let Some(handle) = self.thread.take() {
            join_thread_bounded(handle, grace);
        }
        let guard = self
            .output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (guard.bytes.clone(), guard.truncated)
    }
}

fn read_bounded_file(path: &Path, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    let mut limited = file.take(limit as u64 + 1);
    limited.read_to_end(&mut bytes)?;
    let overflow = bytes.len() > limit;
    if overflow {
        bytes.truncate(limit);
    }
    Ok((bytes, overflow))
}

fn transcript_exceeds_limit(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.len() > MAX_TRANSCRIPT_BYTES as u64)
        .unwrap_or(false)
}

#[cfg(all(unix, target_pointer_width = "64"))]
fn apply_child_file_size_limit(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    let limit = (MAX_TRANSCRIPT_BYTES as u64).saturating_add(1);
    // Cap transcript disk writes at the kernel level on Unix so a chatty
    // whisper-cli cannot grow the private transcript file between polls.
    unsafe {
        command.pre_exec(move || {
            #[repr(C)]
            struct Rlimit {
                current: u64,
                maximum: u64,
            }
            unsafe extern "C" {
                fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
            }
            let rlimit = Rlimit {
                current: limit,
                maximum: limit,
            };
            // RLIMIT_FSIZE is 1 on Linux, macOS, and the BSDs.
            if setrlimit(1, &rlimit) == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
}

#[cfg(not(all(unix, target_pointer_width = "64")))]
fn apply_child_file_size_limit(_command: &mut Command) {}

enum WhisperWaitOutcome {
    Exited(std::process::ExitStatus),
    Cancelled,
    TimedOut,
    TranscriptTooLarge,
    WaitError(io::Error),
}

fn truncate_chars(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= limit {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(limit).collect();
        out.push_str("...");
        out
    }
}

fn normalize_transcript(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let joined = normalized
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = joined.trim();
    if matches!(
        cleaned,
        "[BLANK_AUDIO]" | "(blank audio)" | "[silence]" | "(silence)"
    ) {
        String::new()
    } else {
        cleaned.to_string()
    }
}

fn run_whisper_cli(
    cli: &Path,
    model_path: &Path,
    wav_path: &Path,
    cancel: &AtomicBool,
    timeout: Duration,
    temp_root: &Path,
) -> Result<String> {
    check_cancel(cancel, "speech recognition")?;

    let temp_root = absolutize(temp_root);
    let temp = SpeechTempDir::create_in(&temp_root).with_context(|| {
        format!(
            "create temporary transcript directory in {}",
            temp_root.display()
        )
    })?;
    let prefix = temp.path().join("transcript");
    let txt_path = temp.path().join("transcript.txt");

    // Pre-create the transcript output with 0600 so whisper-cli's normal
    // create/truncate write keeps private permissions under umask 022 instead
    // of creating a fresh 0644 file.
    create_private_file(&txt_path).with_context(|| format!("create {}", txt_path.display()))?;

    // Absolute inputs let whisper-cli run with a private working directory so
    // it cannot drop stray output files into the caller's cwd.
    let cli = absolutize(cli);
    let model_abs = absolutize(model_path);
    let wav_abs = absolutize(wav_path);

    let mut command = Command::new(&cli);
    command
        .arg("--model")
        .arg(&model_abs)
        .arg("--file")
        .arg(&wav_abs)
        .arg("--language")
        .arg("auto")
        .arg("--threads")
        .arg(whisper_threads().to_string())
        .arg("--no-gpu")
        .arg("--no-timestamps")
        .arg("--no-prints")
        .arg("--output-txt")
        .arg("--output-file")
        .arg(&prefix)
        .current_dir(temp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    host::configure_spawn(&mut command);
    apply_child_file_size_limit(&mut command);
    let spawned = spawn_whisper(&mut command, &cli, cancel)?;
    let mut child = host::ManagedChild::from_spawned(spawned).with_context(|| {
        format!(
            "contain whisper-cli at {} in a process tree (set {ENV_CLI} to override)",
            cli.display()
        )
    })?;

    let stdout_pipe = child
        .child_mut()
        .stdout
        .take()
        .ok_or_else(|| anyhow!("whisper-cli did not expose a stdout pipe"))?;
    let stderr_pipe = child
        .child_mut()
        .stderr
        .take()
        .ok_or_else(|| anyhow!("whisper-cli did not expose a stderr pipe"))?;
    // Drain both pipes continuously into bounded memory so noisy output can
    // never fill a pipe, block the child, or grow files on disk.
    let stdout = spawn_pipe_collector(stdout_pipe, MAX_TRANSCRIPT_BYTES, "aero-whisper-stdout")?;
    let stderr = spawn_pipe_collector(stderr_pipe, MAX_STDERR_BYTES, "aero-whisper-stderr")?;

    let started = Instant::now();
    let outcome = loop {
        if cancel.load(Ordering::SeqCst) {
            break WhisperWaitOutcome::Cancelled;
        }
        match child.poll_exit() {
            Ok(Some(status)) => break WhisperWaitOutcome::Exited(status),
            Ok(None) => {
                if transcript_exceeds_limit(&txt_path) {
                    break WhisperWaitOutcome::TranscriptTooLarge;
                }
                if started.elapsed() >= timeout {
                    break WhisperWaitOutcome::TimedOut;
                }
                thread::sleep(CANCEL_POLL_INTERVAL);
            }
            Err(err) => break WhisperWaitOutcome::WaitError(err),
        }
    };

    if !matches!(outcome, WhisperWaitOutcome::Exited(_)) {
        let _ = child.terminate_and_reap();
    }
    let (stdout_bytes, stdout_truncated) = stdout.finish(CANCEL_CLEANUP_WAIT);
    let (stderr_bytes, _) = stderr.finish(CANCEL_CLEANUP_WAIT);

    let status = match outcome {
        WhisperWaitOutcome::Cancelled => bail!("speech recognition cancelled"),
        WhisperWaitOutcome::TimedOut => bail!(
            "speech recognition timed out after {:.1} seconds (whisper-cli was terminated)",
            timeout.as_secs_f64()
        ),
        WhisperWaitOutcome::TranscriptTooLarge => bail!(
            "speech recognition transcript exceeded the {} byte limit (whisper-cli was terminated)",
            MAX_TRANSCRIPT_BYTES
        ),
        WhisperWaitOutcome::WaitError(err) => {
            return Err(err).context("wait for whisper-cli");
        }
        WhisperWaitOutcome::Exited(status) => status,
    };

    if cancel.load(Ordering::SeqCst) {
        bail!("speech recognition cancelled");
    }
    if transcript_exceeds_limit(&txt_path) {
        bail!(
            "speech recognition transcript exceeded the {} byte limit (whisper-cli was terminated)",
            MAX_TRANSCRIPT_BYTES
        );
    }

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let stdout_text = String::from_utf8_lossy(&stdout_bytes);
        let detail = if !stderr_text.trim().is_empty() {
            stderr_text
        } else {
            stdout_text
        };
        let detail = truncate_chars(&detail, MAX_STDERR_CHARS);
        if detail.is_empty() {
            bail!("whisper-cli failed with {status} (no diagnostic output)");
        }
        bail!("whisper-cli failed with {status}: {detail}");
    }

    let (file_bytes, file_overflow) =
        read_bounded_file(&txt_path, MAX_TRANSCRIPT_BYTES).unwrap_or_else(|_| (Vec::new(), false));
    if file_overflow {
        bail!(
            "speech recognition transcript exceeded the {} byte limit",
            MAX_TRANSCRIPT_BYTES
        );
    }
    let file_text = String::from_utf8_lossy(&file_bytes).into_owned();
    let stdout_text = String::from_utf8_lossy(&stdout_bytes).into_owned();

    let transcript = normalize_transcript(&file_text);
    let transcript = if transcript.is_empty() {
        if stdout_truncated && !stdout_text.trim().is_empty() {
            bail!(
                "speech recognition transcript exceeded the {} byte limit",
                MAX_TRANSCRIPT_BYTES
            );
        }
        normalize_transcript(&stdout_text)
    } else {
        transcript
    };
    if transcript.is_empty() {
        bail!("speech recognition produced an empty transcript (no speech detected)");
    }
    Ok(transcript)
}

// ---------------------------------------------------------------------------
// Tests (no network; synthetic scripts and data only)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn never_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    /// Create a fake CLI file. On Unix it is a runnable `/bin/sh` script; on
    /// Windows it is a plain file used only for path-resolution tests (all
    /// shell-script subprocess tests are `cfg(unix)`).
    fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    #[cfg(unix)]
    fn fake_cli_script(dir: &Path, name: &str, output_body: &str) -> PathBuf {
        // Parses --output-file like whisper-cli and writes `<prefix>.txt`.
        let body = format!(
            "out=''\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    --output-file) out=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\n{output_body}\n"
        );
        write_executable(dir, name, &body)
    }

    /// Build a RIFF/WAVE file. `data` is raw PCM bytes.
    fn wav_bytes(format: u16, channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
        let block_align = channels * (bits / 8);
        let byte_rate = rate * block_align as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&format.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    fn write_valid_wav(path: &Path) {
        // 0.2 s of silence in canonical 16 kHz mono s16le format.
        let samples = vec![0u8; 16_000 / 5 * 2];
        fs::write(path, wav_bytes(1, 1, 16_000, 16, &samples)).unwrap();
    }

    // ----- SHA-256 and integrity -----

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            hex_digest(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_digest(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("abc.bin");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path, &never_cancel()).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verify_file_checks_size_digest_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("payload.bin");
        fs::write(&path, b"abc").unwrap();
        let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

        verify_file(&path, 3, sha, &never_cancel()).unwrap();

        let wrong_size = verify_file(&path, 4, sha, &never_cancel()).unwrap_err();
        assert!(format!("{wrong_size:#}").contains("expected 4"));

        let wrong_sha = verify_file(&path, 3, &"0".repeat(64), &never_cancel()).unwrap_err();
        assert!(format!("{wrong_sha:#}").contains("failed SHA-256"));

        let cancelled = verify_file(&path, 3, sha, &AtomicBool::new(true)).unwrap_err();
        assert!(format!("{cancelled:#}").contains("cancelled"));

        // Verification must never modify the file.
        assert_eq!(fs::read(&path).unwrap(), b"abc");
    }

    #[test]
    fn pinned_model_constants_are_consistent() {
        assert_eq!(DEFAULT_MODEL_FILE, "ggml-large-v3-turbo-q5_0.bin");
        assert_eq!(DEFAULT_MODEL_BYTES, 574_041_195);
        assert_eq!(DEFAULT_MODEL_SHA256.len(), 64);
        assert!(
            DEFAULT_MODEL_SHA256
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert!(DEFAULT_MODEL_URL.starts_with("https://huggingface.co/"));
        assert!(DEFAULT_MODEL_URL.contains("5359861c739e955e79d9a303bcbc70fb988958b1"));
    }

    // ----- CLI resolution -----

    #[test]
    fn cli_override_wins_and_must_be_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let override_cli = write_executable(tmp.path(), "custom-cli", "exit 0");
        let built_dir = tmp.path().join("built");
        fs::create_dir(&built_dir).unwrap();
        let built = write_executable(&built_dir, CLI_FILE_NAME, "exit 0");

        let resolved = resolve_cli_with(
            Some(override_cli.clone()),
            &[],
            built.to_str(),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(resolved, override_cli);

        let missing = tmp.path().join("does-not-exist");
        let err =
            resolve_cli_with(Some(missing), &[], built.to_str(), None, None, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("AERO_WHISPER_CLI"), "{msg}");

        // A directory is never an executable override (portable check).
        let dir_override = tmp.path().join("cli-dir");
        fs::create_dir(&dir_override).unwrap();
        let err = resolve_cli_with(Some(dir_override), &[], None, None, None, None).unwrap_err();
        assert!(format!("{err:#}").contains("not an executable file"));

        // Unix additionally requires an execute permission bit.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let not_exec = tmp.path().join("not-exec");
            fs::write(&not_exec, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(&not_exec).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&not_exec, perms).unwrap();
            let err = resolve_cli_with(Some(not_exec), &[], None, None, None, None).unwrap_err();
            assert!(format!("{err:#}").contains("not an executable file"));
        }
    }

    #[test]
    fn packaged_cli_locations_cover_app_bundle_and_side_by_side_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        // macOS bundle layout: Aero.app/Contents/MacOS/aero
        let mac_exe = tmp.path().join("Aero.app/Contents/MacOS/aero");
        let mac = packaged_cli_candidates_for_exe(&mac_exe);
        let mac_dir = mac_exe.parent().unwrap();
        let contents = mac_dir.parent().unwrap();
        for expected in [
            mac_dir.join(CLI_FILE_NAME),
            mac_dir.join("bin").join(CLI_FILE_NAME),
            mac_dir.join("resources").join(CLI_FILE_NAME),
            contents.join("Resources").join(CLI_FILE_NAME),
            contents.join("Resources").join("bin").join(CLI_FILE_NAME),
            contents.join("Helpers").join(CLI_FILE_NAME),
        ] {
            assert!(
                mac.contains(&expected),
                "missing {} in {:?}",
                expected.display(),
                mac
            );
        }

        // Windows/Linux: whisper-cli(.exe) beside the app binary and in
        // resources/, bin/, whisper/ subdirectories.
        let exe =
            tmp.path()
                .join("aero-install")
                .join(if cfg!(windows) { "aero.exe" } else { "aero" });
        let dir = exe.parent().unwrap();
        let candidates = packaged_cli_candidates_for_exe(&exe);
        for expected in [
            dir.join(CLI_FILE_NAME),
            dir.join("bin").join(CLI_FILE_NAME),
            dir.join("resources").join(CLI_FILE_NAME),
            dir.join("whisper").join(CLI_FILE_NAME),
        ] {
            assert!(
                candidates.contains(&expected),
                "missing {} in {:?}",
                expected.display(),
                candidates
            );
        }
    }

    #[test]
    fn cli_resolution_order_prefers_override_then_packaged_then_build_then_path() {
        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("install");
        let built_dir = tmp.path().join("built");
        let path_dir = tmp.path().join("pathbin");
        fs::create_dir_all(&install_dir).unwrap();
        fs::create_dir_all(&built_dir).unwrap();
        fs::create_dir_all(&path_dir).unwrap();
        let packaged_cli = write_executable(&install_dir, CLI_FILE_NAME, "exit 0");
        let override_cli = write_executable(&install_dir, "override-cli", "exit 0");
        let built = write_executable(&built_dir, CLI_FILE_NAME, "exit 0");
        let on_path = write_executable(&path_dir, CLI_FILE_NAME, "exit 0");
        let path_env = env::join_paths([&path_dir]).unwrap();
        let packaged = vec![packaged_cli.clone()];

        // Explicit override beats everything.
        let resolved = resolve_cli_with(
            Some(override_cli.clone()),
            &packaged,
            built.to_str(),
            Some(path_env.as_os_str()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(resolved, override_cli);

        // Packaged next-to-binary beats compile-time Nix path and PATH.
        let resolved = resolve_cli_with(
            None,
            &packaged,
            built.to_str(),
            Some(path_env.as_os_str()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(resolved, packaged_cli);

        // Compile-time Nix path is preferred when present and no packaged copy.
        let resolved = resolve_cli_with(
            None,
            &[],
            built.to_str(),
            Some(path_env.as_os_str()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(resolved, built);

        // Stale compile-time path falls through to PATH.
        let stale_build = tmp.path().join("missing/whisper-cli");
        let resolved = resolve_cli_with(
            None,
            &[],
            stale_build.to_str(),
            Some(path_env.as_os_str()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(resolved, on_path);
    }

    #[cfg(unix)]
    #[test]
    fn cli_resolution_falls_back_to_nix_profile_and_store() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let profile_bin = home.join(".nix-profile/bin");
        fs::create_dir_all(&profile_bin).unwrap();
        let profile_cli = write_executable(&profile_bin, CLI_FILE_NAME, "exit 0");
        let resolved = resolve_cli_with(None, &[], None, None, Some(&home), None).unwrap();
        assert_eq!(resolved, profile_cli);

        let store = tmp.path().join("store");
        let pkg_bin = store.join("abc123-whisper-cpp-1.9.5/bin");
        fs::create_dir_all(&pkg_bin).unwrap();
        let store_cli = write_executable(&pkg_bin, CLI_FILE_NAME, "exit 0");
        // Unrelated entries must be ignored.
        fs::create_dir_all(store.join("def456-other-1.0/bin")).unwrap();
        let resolved = resolve_cli_with(None, &[], None, None, None, Some(&store)).unwrap();
        assert_eq!(resolved, store_cli);

        // Relative PATH entries are ignored (no cwd executable pickup).
        let empty_store = tmp.path().join("empty-store");
        fs::create_dir(&empty_store).unwrap();
        let cwd = tmp.path().join("cwd");
        fs::create_dir(&cwd).unwrap();
        write_executable(&cwd, CLI_FILE_NAME, "exit 0");
        let err = resolve_cli_with(
            None,
            &[],
            None,
            Some(OsStr::new(".")),
            None,
            Some(&empty_store),
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("whisper-cli was not found"), "{msg}");
        assert!(msg.contains("Contents/Resources"), "{msg}");
        assert!(msg.contains("AERO_WHISPER_CLI"), "{msg}");
    }

    // ----- model path / status / provisioning guards -----

    #[test]
    fn model_resolution_reports_missing_and_wrong_sized_files() {
        let tmp = tempfile::tempdir().unwrap();
        let default_path = tmp.path().join(DEFAULT_MODEL_FILE);

        let err = resolve_model_with(None, &default_path, &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not installed"), "{msg}");
        assert!(msg.contains(DEFAULT_MODEL_FILE), "{msg}");
        assert!(msg.contains("next to the application executable"), "{msg}");

        // Wrong size: never treated as ready and never modified.
        fs::write(&default_path, b"partial").unwrap();
        let err = resolve_model_with(None, &default_path, &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("refusing to overwrite"), "{msg}");
        assert!(msg.contains("expected 574041195"), "{msg}");
        assert_eq!(fs::read(&default_path).unwrap(), b"partial");

        // Right size (sparse file): fast path accepts without hashing.
        let file = File::create(&default_path).unwrap();
        file.set_len(DEFAULT_MODEL_BYTES).unwrap();
        drop(file);
        let model = resolve_model_with(None, &default_path, &[]).unwrap();
        assert_eq!(model.kind, ModelKind::Pinned);
        assert_eq!(model.path, default_path);

        // A directory at the destination is rejected.
        let dir_path = tmp.path().join("dir-model");
        fs::create_dir(&dir_path).unwrap();
        let err = resolve_model_with(None, &dir_path, &[]).unwrap_err();
        assert!(format!("{err:#}").contains("not a regular file"));
    }

    #[test]
    fn corrupt_model_errors_are_distinct_from_missing_and_never_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let default_path = tmp.path().join(DEFAULT_MODEL_FILE);
        let missing = format!(
            "{:#}",
            resolve_model_with(None, &default_path, &[]).unwrap_err()
        );
        assert!(missing.contains("not installed"), "{missing}");
        assert!(!missing.contains("corrupt"), "{missing}");

        fs::write(&default_path, b"user data").unwrap();
        let corrupt = format!(
            "{:#}",
            resolve_model_with(None, &default_path, &[]).unwrap_err()
        );
        assert!(corrupt.contains("corrupt"), "{corrupt}");
        assert!(corrupt.contains("refusing to overwrite"), "{corrupt}");
        assert!(corrupt.contains("provision"), "{corrupt}");
        assert!(corrupt.contains("AERO_WHISPER_MODEL"), "{corrupt}");
        assert_eq!(fs::read(&default_path).unwrap(), b"user data");

        let verify = format!(
            "{:#}",
            verify_pinned_model(&default_path, &never_cancel(), false).unwrap_err()
        );
        assert!(verify.contains("corrupt"), "{verify}");
        assert!(verify.contains("refusing to overwrite"), "{verify}");
        assert!(verify.contains("provision"), "{verify}");
        assert_eq!(fs::read(&default_path).unwrap(), b"user data");

        let override_missing = tmp.path().join("missing-override.bin");
        let msg = format!(
            "{:#}",
            resolve_model_with(Some(&override_missing), Path::new(""), &[]).unwrap_err()
        );
        assert!(msg.contains("AERO_WHISPER_MODEL"), "{msg}");
        assert!(msg.contains("missing"), "{msg}");
        assert!(!msg.contains("corrupt"), "{msg}");
        assert!(!override_missing.exists());

        let override_empty = tmp.path().join("empty-override.bin");
        fs::write(&override_empty, b"").unwrap();
        let msg = format!(
            "{:#}",
            resolve_model_with(Some(&override_empty), Path::new(""), &[]).unwrap_err()
        );
        assert!(msg.contains("AERO_WHISPER_MODEL"), "{msg}");
        assert!(msg.contains("corrupt") || msg.contains("empty"), "{msg}");
        assert_eq!(fs::read(&override_empty).unwrap(), b"");
    }

    #[test]
    fn packaged_model_candidates_cover_app_bundle_and_side_by_side_layouts() {
        let tmp = tempfile::tempdir().unwrap();

        // macOS bundle layout: Aero.app/Contents/MacOS/aero
        let mac_exe = tmp.path().join("Aero.app/Contents/MacOS/aero");
        let mac = packaged_model_candidates_for_exe(&mac_exe);
        let mac_dir = mac_exe.parent().unwrap();
        let contents = mac_dir.parent().unwrap();
        for expected in [
            mac_dir.join(DEFAULT_MODEL_FILE),
            mac_dir.join("models").join(DEFAULT_MODEL_FILE),
            contents.join("Resources").join(DEFAULT_MODEL_FILE),
            contents
                .join("Resources")
                .join("models")
                .join(DEFAULT_MODEL_FILE),
        ] {
            assert!(
                mac.contains(&expected),
                "missing {} in {:?}",
                expected.display(),
                mac
            );
        }

        // Windows/Linux: beside aero(.exe) and in models/ next to it.
        let exe = tmp
            .path()
            .join("install")
            .join(if cfg!(windows) { "aero.exe" } else { "aero" });
        let dir = exe.parent().unwrap();
        let candidates = packaged_model_candidates_for_exe(&exe);
        for expected in [
            dir.join(DEFAULT_MODEL_FILE),
            dir.join("models").join(DEFAULT_MODEL_FILE),
            dir.join("resources")
                .join("models")
                .join(DEFAULT_MODEL_FILE),
        ] {
            assert!(
                candidates.contains(&expected),
                "missing {} in {:?}",
                expected.display(),
                candidates
            );
        }
    }

    #[test]
    fn model_resolution_uses_packaged_model_when_data_dir_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("Aero.app/Contents/MacOS/aero");
        let candidates = packaged_model_candidates_for_exe(&exe);
        let resources_model = tmp
            .path()
            .join("Aero.app/Contents/Resources/models")
            .join(DEFAULT_MODEL_FILE);
        fs::create_dir_all(resources_model.parent().unwrap()).unwrap();
        let file = File::create(&resources_model).unwrap();
        file.set_len(DEFAULT_MODEL_BYTES).unwrap();
        drop(file);

        let default_path = tmp.path().join("data/aero/models").join(DEFAULT_MODEL_FILE);
        let model = resolve_model_with(None, &default_path, &candidates).unwrap();
        assert_eq!(model.kind, ModelKind::Packaged);
        assert_eq!(model.path, resources_model);
        let ready = status_for(Ok(tmp.path().join("whisper-cli")), Ok(model)).unwrap();
        assert!(ready.contains("bundled"), "{ready}");

        // A wrong-sized bundled file is surfaced clearly instead of ignored.
        let bad_dir = tmp.path().join("bad-install/models");
        fs::create_dir_all(&bad_dir).unwrap();
        let bad_model = bad_dir.join(DEFAULT_MODEL_FILE);
        fs::write(&bad_model, b"truncated").unwrap();
        let err = resolve_model_with(None, &default_path, &[bad_model]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("bundled speech model"), "{msg}");
        assert!(msg.contains("expected 574041195"), "{msg}");
    }

    #[test]
    fn model_override_is_validated_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("custom.bin");
        fs::write(&custom, b"custom model bytes").unwrap();

        let model = resolve_model_with(Some(&custom), Path::new(""), &[]).unwrap();
        assert_eq!(model.kind, ModelKind::Override);
        assert_eq!(model.path, custom);

        let empty = tmp.path().join("empty.bin");
        fs::write(&empty, b"").unwrap();
        let err = resolve_model_with(Some(&empty), Path::new(""), &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("AERO_WHISPER_MODEL"), "{msg}");
        assert!(msg.contains("empty"), "{msg}");

        let missing = tmp.path().join("missing.bin");
        let err = resolve_model_with(Some(&missing), Path::new(""), &[]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("AERO_WHISPER_MODEL"), "{msg}");
        assert!(!missing.exists());
    }

    #[test]
    fn status_reports_ready_label_and_combines_missing_reasons() {
        let tmp = tempfile::tempdir().unwrap();
        let model_path = tmp.path().join(DEFAULT_MODEL_FILE);
        let file = File::create(&model_path).unwrap();
        file.set_len(DEFAULT_MODEL_BYTES).unwrap();
        drop(file);
        let model = resolve_model_with(None, &model_path, &[]).unwrap();
        let cli = tmp.path().join(CLI_FILE_NAME);

        let ready = status_for(Ok(cli.clone()), Ok(model.clone())).unwrap();
        assert!(ready.contains("Ready"), "{ready}");
        assert!(ready.contains("large-v3-turbo Q5_0"), "{ready}");

        let custom = tmp.path().join("my-model.ggml");
        fs::write(&custom, b"x").unwrap();
        let override_model = resolve_model_with(Some(&custom), Path::new(""), &[]).unwrap();
        let ready = status_for(Ok(cli.clone()), Ok(override_model)).unwrap();
        assert!(ready.contains("my-model.ggml"), "{ready}");

        let err = status_for(
            Err(anyhow!("whisper-cli was not found")),
            Err(anyhow!("speech model is not installed")),
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not ready"), "{msg}");
        assert!(msg.contains("whisper-cli was not found"), "{msg}");
        assert!(msg.contains("model is not installed"), "{msg}");
    }

    #[test]
    fn provision_honours_immediate_cancellation_without_network() {
        let cancel = AtomicBool::new(true);
        let err = provision(&cancel).unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"));
        let err = transcribe(Path::new("/nonexistent.wav"), &cancel).unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"));
    }

    #[test]
    fn provision_guard_serializes_and_releases_on_drop_or_error() {
        let guard = ProvisionGuard::acquire().expect("first provision acquires guard");
        let err = ProvisionGuard::acquire().err().expect("overlap rejected");
        assert!(
            format!("{err:#}").contains("already in progress"),
            "{err:#}"
        );
        let err = provision(&never_cancel()).expect_err("provision rejected while active");
        assert!(
            format!("{err:#}").contains("already in progress"),
            "{err:#}"
        );
        drop(guard);
        let guard = ProvisionGuard::acquire().expect("guard released after drop");
        drop(guard);
        let _guard = ProvisionGuard::acquire().expect("guard reusable");
    }

    fn http_test_agent(read_timeout: Duration, global_timeout: Duration) -> ureq::Agent {
        let config = ureq::Agent::config_builder()
            .https_only(false)
            .proxy(None)
            .max_redirects(2)
            .max_redirects_will_error(true)
            .timeout_connect(Some(read_timeout))
            .timeout_recv_response(Some(read_timeout))
            .timeout_per_read(Some(read_timeout))
            .timeout_global(Some(global_timeout))
            .build();
        config.into()
    }

    fn spawn_loopback_server(
        handler: impl FnOnce(std::net::TcpStream) + Send + 'static,
    ) -> (String, thread::JoinHandle<()>) {
        let listener =
            std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                handler(stream);
            }
        });
        (format!("http://{addr}/model.bin"), handle)
    }

    fn wait_for_dir_entries(dir: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if fs::read_dir(dir)
                .map(|mut it| it.next().is_some())
                .unwrap_or(false)
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn loopback_download_succeeds_and_persists_verified_file() {
        let payload: &'static [u8] = b"tiny loopback model payload";
        let sha = hex_digest(&Sha256::digest(payload));
        let (url, server) = spawn_loopback_server(move |mut stream| {
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(headers.as_bytes()).unwrap();
            stream.write_all(payload).unwrap();
            stream.flush().unwrap();
        });
        let tmp = tempfile::tempdir().unwrap();
        let final_path = tmp.path().join("installed-model.bin");
        download_model(
            http_test_agent(Duration::from_secs(5), Duration::from_secs(10)),
            &url,
            tmp.path(),
            &final_path,
            payload.len() as u64,
            &sha,
            &never_cancel(),
            false,
        )
        .expect("loopback download succeeds");
        assert_eq!(fs::read(&final_path).unwrap(), payload);
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
        server.join().unwrap();
    }

    #[test]
    fn stalled_download_cancels_promptly_and_removes_temp_file() {
        use std::sync::Arc;
        use std::sync::mpsc;

        let (headers_sent_tx, headers_sent_rx) = mpsc::channel::<()>();
        let (url, server) = spawn_loopback_server(move |mut stream| {
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhello",
                )
                .unwrap();
            stream.flush().unwrap();
            let _ = headers_sent_tx.send(());
            // Block until the client closes the socket on cancellation.
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte);
        });
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let final_path = dir.join("installed-model.bin");
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_url = url.clone();
        let worker_dir = dir.clone();
        let worker_final = final_path.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let outcome = download_model(
                http_test_agent(Duration::from_secs(30), Duration::from_secs(60)),
                &worker_url,
                &worker_dir,
                &worker_final,
                100,
                &"0".repeat(64),
                &worker_cancel,
                false,
            );
            let _ = done_tx.send(outcome);
        });

        headers_sent_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("server sent headers");
        assert!(
            wait_for_dir_entries(&dir, Duration::from_secs(3)),
            "temporary download file was not created"
        );
        let started = Instant::now();
        cancel.store(true, Ordering::SeqCst);
        let err = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("download worker finished after cancel")
            .expect_err("cancelled download must fail");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "cancel took too long: {elapsed:?}"
        );
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "temporary download file must be removed on cancel"
        );
        assert!(!final_path.exists());
        worker.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn stalled_headers_cancel_promptly_and_bounded_read_times_out() {
        use std::sync::Arc;
        use std::sync::mpsc;

        // Cancellation while waiting for response headers (before a temp file exists).
        let (request_seen_tx, request_seen_rx) = mpsc::channel::<()>();
        let (url, server) = spawn_loopback_server(move |mut stream| {
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            let _ = request_seen_tx.send(());
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte);
        });
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let final_path = dir.join("installed-model.bin");
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_url = url.clone();
        let worker_dir = dir.clone();
        let worker_final = final_path.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let outcome = download_model(
                http_test_agent(Duration::from_secs(30), Duration::from_secs(60)),
                &worker_url,
                &worker_dir,
                &worker_final,
                100,
                &"0".repeat(64),
                &worker_cancel,
                false,
            );
            let _ = done_tx.send(outcome);
        });
        request_seen_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("server saw request");
        let started = Instant::now();
        cancel.store(true, Ordering::SeqCst);
        let err = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("download returned after header cancel")
            .expect_err("cancelled download must fail");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        worker.join().unwrap();
        server.join().unwrap();

        // Bounded read wait without cancellation: a stalled server errors out
        // instead of hanging indefinitely, and leaves no temp file.
        let (url2, server2) = spawn_loopback_server(move |mut stream| {
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte);
        });
        let dir2 = tmp.path().join("bounded");
        fs::create_dir(&dir2).unwrap();
        let final2 = dir2.join("installed-model.bin");
        let started = Instant::now();
        let err = download_model(
            http_test_agent(Duration::from_millis(150), Duration::from_secs(5)),
            &url2,
            &dir2,
            &final2,
            100,
            &"0".repeat(64),
            &never_cancel(),
            false,
        )
        .expect_err("stalled server must time out");
        assert!(started.elapsed() < Duration::from_secs(3));
        let msg = format!("{err:#}");
        assert!(msg.contains("failed") || msg.contains("timed out"), "{msg}");
        assert_eq!(fs::read_dir(&dir2).unwrap().count(), 0);
        server2.join().unwrap();
    }

    #[test]
    fn provision_refuses_to_clobber_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("aero/models");
        let final_path = dir.join(DEFAULT_MODEL_FILE);
        fs::create_dir_all(&dir).unwrap();

        // Wrong-sized file: error, file untouched, no download attempted.
        fs::write(&final_path, b"user data").unwrap();
        let err = provision_default_model(&dir, &final_path, &[], &never_cancel()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("refusing to overwrite"), "{msg}");
        assert_eq!(fs::read(&final_path).unwrap(), b"user data");

        // Directory at destination: error, directory untouched.
        fs::remove_file(&final_path).unwrap();
        fs::create_dir(&final_path).unwrap();
        let err = provision_default_model(&dir, &final_path, &[], &never_cancel()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a regular file"), "{msg}");
        assert!(final_path.is_dir());

        // Cancellation is checked before touching the destination.
        fs::remove_dir(&final_path).unwrap();
        let err =
            provision_default_model(&dir, &final_path, &[], &AtomicBool::new(true)).unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"));
        assert!(!final_path.exists());
        // No temp files should be left behind.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn download_requires_https_and_never_uses_plain_http() {
        let err = begin_https_download("http://example.com/model.bin").unwrap_err();
        assert!(format!("{err:#}").contains("HTTPS"));
        assert!(begin_https_download(DEFAULT_MODEL_URL).is_ok());
    }

    // ----- WAV validation -----

    #[test]
    fn wav_accepts_canonical_16k_mono_s16le() {
        let tmp = tempfile::tempdir().unwrap();
        let wav = tmp.path().join("ok.wav");
        write_valid_wav(&wav);
        let info = validate_wav(&wav).unwrap();
        assert_eq!(info.sample_rate, 16_000);
        assert_eq!(info.channels, 1);
        assert_eq!(info.bits_per_sample, 16);
        assert_eq!(info.data_bytes, 6_400);
        assert_eq!(wav_duration(&wav).unwrap(), Duration::from_millis(200));
    }

    #[test]
    fn wav_duration_rejects_inconsistent_and_malformed_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let pcm = [0u8; 32];

        let block_align = tmp.path().join("block-align.wav");
        let mut bytes = wav_bytes(1, 1, 16_000, 16, &pcm);
        bytes[32..34].copy_from_slice(&4u16.to_le_bytes());
        fs::write(&block_align, &bytes).unwrap();
        let msg = format!("{:#}", wav_duration(&block_align).unwrap_err());
        assert!(msg.contains("block alignment"), "{msg}");

        let byte_rate = tmp.path().join("byte-rate.wav");
        let mut bytes = wav_bytes(1, 1, 16_000, 16, &pcm);
        bytes[28..32].copy_from_slice(&12_345u32.to_le_bytes());
        fs::write(&byte_rate, &bytes).unwrap();
        let msg = format!("{:#}", wav_duration(&byte_rate).unwrap_err());
        assert!(msg.contains("byte rate"), "{msg}");

        let odd = tmp.path().join("odd.wav");
        fs::write(&odd, wav_bytes(1, 1, 16_000, 16, &[0u8; 3])).unwrap();
        let msg = format!("{:#}", wav_duration(&odd).unwrap_err());
        assert!(msg.contains("truncated 16-bit sample"), "{msg}");

        let riff_too_small = tmp.path().join("riff-small.wav");
        let mut bytes = wav_bytes(1, 1, 16_000, 16, &pcm);
        bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
        fs::write(&riff_too_small, &bytes).unwrap();
        let msg = format!("{:#}", wav_duration(&riff_too_small).unwrap_err());
        assert!(msg.contains("inconsistent RIFF size"), "{msg}");

        let data_too_small = tmp.path().join("data-small.wav");
        let mut bytes = wav_bytes(1, 1, 16_000, 16, &pcm);
        bytes[40..44].copy_from_slice(&16u32.to_le_bytes());
        fs::write(&data_too_small, &bytes).unwrap();
        let msg = format!("{:#}", wav_duration(&data_too_small).unwrap_err());
        assert!(msg.contains("inconsistent data chunk size"), "{msg}");

        let riff_too_large = tmp.path().join("riff-large.wav");
        let mut bytes = wav_bytes(1, 1, 16_000, 16, &pcm);
        bytes[4..8].copy_from_slice(&999u32.to_le_bytes());
        fs::write(&riff_too_large, &bytes).unwrap();
        let msg = format!("{:#}", wav_duration(&riff_too_large).unwrap_err());
        assert!(msg.contains("truncated"), "{msg}");

        let oversized = tmp.path().join("oversized.wav");
        let mut bytes = wav_bytes(1, 1, 16_000, 16, &[]);
        assert_eq!(bytes.len(), 44);
        // Declare a data size beyond the maximum supported duration/size.
        bytes[40..44].copy_from_slice(&(u32::MAX).to_le_bytes());
        fs::write(&oversized, &bytes).unwrap();
        let msg = format!("{:#}", wav_duration(&oversized).unwrap_err());
        assert!(msg.contains("too large"), "{msg}");

        // Extensible PCM with invalid valid-bits fails; valid one is covered above.
        let extensible_bad = tmp.path().join("extensible-bad.wav");
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&16_000u32.to_le_bytes());
        out.extend_from_slice(&32_000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(&22u16.to_le_bytes());
        out.extend_from_slice(&12u16.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&PCM_SUBFORMAT_GUID);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        let riff = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff.to_le_bytes());
        fs::write(&extensible_bad, out).unwrap();
        let msg = format!("{:#}", wav_duration(&extensible_bad).unwrap_err());
        assert!(msg.contains("valid-bits-per-sample"), "{msg}");
    }

    #[test]
    fn wav_accepts_extensible_pcm_and_extra_chunks() {
        let tmp = tempfile::tempdir().unwrap();
        let wav = tmp.path().join("extensible.wav");
        let data = vec![0u8; 64];
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&0u32.to_le_bytes()); // patched below
        out.extend_from_slice(b"WAVE");
        // JUNK chunk before fmt (word-aligned).
        out.extend_from_slice(b"JUNK");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(b"abcd");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&0xFFFEu16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&16_000u32.to_le_bytes());
        out.extend_from_slice(&32_000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        out.extend_from_slice(&16u16.to_le_bytes()); // valid bits
        out.extend_from_slice(&4u32.to_le_bytes()); // channel mask
        out.extend_from_slice(&[
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38,
            0x9b, 0x71,
        ]);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        let riff_size = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff_size.to_le_bytes());
        fs::write(&wav, out).unwrap();

        let info = validate_wav(&wav).unwrap();
        assert_eq!(info.sample_rate, 16_000);
        assert_eq!(info.data_bytes, 64);
        assert_eq!(wav_duration(&wav).unwrap(), Duration::from_millis(2));
    }

    #[test]
    fn wav_rejects_unsupported_formats_with_clear_errors() {
        let tmp = tempfile::tempdir().unwrap();

        let stereo = tmp.path().join("stereo.wav");
        fs::write(&stereo, wav_bytes(1, 2, 16_000, 16, &[0u8; 16])).unwrap();
        let msg = format!("{:#}", validate_wav(&stereo).unwrap_err());
        assert!(msg.contains("2 channel(s)"), "{msg}");
        assert!(msg.contains("Convert it first"), "{msg}");

        let wrong_rate = tmp.path().join("44k.wav");
        fs::write(&wrong_rate, wav_bytes(1, 1, 44_100, 16, &[0u8; 16])).unwrap();
        let msg = format!("{:#}", validate_wav(&wrong_rate).unwrap_err());
        assert!(msg.contains("44100 Hz"), "{msg}");

        let eight_bit = tmp.path().join("8bit.wav");
        fs::write(&eight_bit, wav_bytes(1, 1, 16_000, 8, &[0u8; 16])).unwrap();
        let msg = format!("{:#}", validate_wav(&eight_bit).unwrap_err());
        assert!(msg.contains("8-bit"), "{msg}");

        let float = tmp.path().join("float.wav");
        fs::write(&float, wav_bytes(3, 1, 16_000, 32, &[0u8; 16])).unwrap();
        let msg = format!("{:#}", validate_wav(&float).unwrap_err());
        assert!(msg.contains("unsupported encoding"), "{msg}");

        let empty = tmp.path().join("empty.wav");
        fs::write(&empty, wav_bytes(1, 1, 16_000, 16, &[])).unwrap();
        let msg = format!("{:#}", validate_wav(&empty).unwrap_err());
        assert!(msg.contains("no audio samples"), "{msg}");

        let not_wav = tmp.path().join("notes.txt");
        fs::write(&not_wav, b"this is definitely not a wav file").unwrap();
        let msg = format!("{:#}", validate_wav(&not_wav).unwrap_err());
        assert!(msg.contains("RIFF"), "{msg}");

        let truncated = tmp.path().join("truncated.wav");
        let mut bytes = wav_bytes(1, 1, 16_000, 16, &[0u8; 32]);
        bytes.truncate(bytes.len() - 8);
        // Patch the declared data size so the header claims more than exists.
        let len = bytes.len();
        let data_size_pos = len - 24;
        bytes[data_size_pos..data_size_pos + 4].copy_from_slice(&32u32.to_le_bytes());
        fs::write(&truncated, bytes).unwrap();
        let err = validate_wav(&truncated).unwrap_err();
        assert!(format!("{err:#}").contains("truncated"));

        let missing = tmp.path().join("missing.wav");
        let err = validate_wav(&missing).unwrap_err();
        assert!(format!("{err:#}").contains("open speech audio"));
    }

    // ----- subprocess runner: output, errors, cancellation, timeout, cleanup -----

    /// On Linux, confirm a killed child is gone (reaped before returning).
    #[cfg(unix)]
    fn assert_process_exited(pid: &str) {
        #[cfg(target_os = "linux")]
        {
            let proc_path = PathBuf::from(format!("/proc/{}", pid.trim()));
            assert!(
                !proc_path.exists(),
                "whisper-cli process {} is still running",
                pid.trim()
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = pid;
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_returns_clean_transcript_and_cleans_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();
        let cli = fake_cli_script(
            tmp.path(),
            "whisper-cli",
            "printf '  Hello from a synthetic recording.  \\n\\n' > \"$out.txt\"\n\
             printf 'whisper_init: chatter that must not reach the transcript\\n' >&2",
        );

        let text = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &never_cancel(),
            Duration::from_secs(5),
            &temp_root,
        )
        .unwrap();
        assert_eq!(text, "Hello from a synthetic recording.");
        assert_eq!(
            fs::read_dir(&temp_root).unwrap().count(),
            0,
            "temporary transcript directory must be removed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_supports_stdout_only_and_multiline_text() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();
        let cli = write_executable(
            tmp.path(),
            "stdout-cli",
            "printf 'first line\\n\\nsecond line\\n'",
        );

        let text = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &never_cancel(),
            Duration::from_secs(5),
            &temp_root,
        )
        .unwrap();
        assert_eq!(text, "first line second line");
        assert_eq!(fs::read_dir(&temp_root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_reports_empty_output_as_error() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();
        let cli = fake_cli_script(tmp.path(), "empty-cli", "printf '' > \"$out.txt\"");

        let err = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &never_cancel(),
            Duration::from_secs(5),
            &temp_root,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("empty transcript"), "{msg}");
        assert_eq!(fs::read_dir(&temp_root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_reports_nonzero_exit_with_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();
        let cli = write_executable(
            tmp.path(),
            "failing-cli",
            "printf 'boom: invalid model data\\n' >&2\nexit 7",
        );

        let err = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &never_cancel(),
            Duration::from_secs(5),
            &temp_root,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("whisper-cli failed"), "{msg}");
        assert!(msg.contains("boom: invalid model data"), "{msg}");
        assert!(msg.contains("7"), "{msg}");
        assert_eq!(fs::read_dir(&temp_root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_reports_spawn_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();

        let err = run_whisper_cli(
            &tmp.path().join("missing-cli"),
            &model,
            &wav,
            &never_cancel(),
            Duration::from_secs(5),
            &temp_root,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("launch whisper-cli"), "{msg}");
        assert!(msg.contains("AERO_WHISPER_CLI"), "{msg}");
        assert_eq!(fs::read_dir(&temp_root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_cancellation_kills_child_and_cleans_up() {
        use std::sync::Arc;

        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();

        let pid_file = tmp.path().join("slow.pid");
        let cli = write_executable(
            tmp.path(),
            "slow-cli",
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let pid_wait = pid_file.clone();
        let setter = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !pid_wait.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            cancel_thread.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let err = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &cancel,
            Duration::from_secs(10),
            &temp_root,
        )
        .unwrap_err();
        setter.join().unwrap();
        let elapsed = started.elapsed();

        let msg = format!("{err:#}");
        assert!(msg.contains("cancelled"), "{msg}");
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
        assert!(pid_file.exists(), "fake CLI never started");
        let pid = fs::read_to_string(&pid_file).unwrap();
        assert_process_exited(&pid);
        assert_eq!(
            fs::read_dir(&temp_root).unwrap().count(),
            0,
            "temporary transcript directory must be removed after cancellation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_bounds_subprocess_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();

        let pid_file = tmp.path().join("timeout.pid");
        let cli = write_executable(
            tmp.path(),
            "hang-cli",
            &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        );

        let started = Instant::now();
        let err = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &never_cancel(),
            Duration::from_millis(200),
            &temp_root,
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        let msg = format!("{err:#}");
        assert!(msg.contains("timed out"), "{msg}");
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
        if let Ok(pid) = fs::read_to_string(&pid_file) {
            assert_process_exited(&pid);
        }
        assert_eq!(
            fs::read_dir(&temp_root).unwrap().count(),
            0,
            "temporary transcript directory must be removed after timeout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_private_permissions_observed_during_subprocess() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();
        let marker = tmp.path().join("started");
        let release = tmp.path().join("release");
        let cli = fake_cli_script(
            tmp.path(),
            "perm-cli",
            &format!(
                "printf started > '{}'\n\
                 while [ ! -f '{}' ]; do sleep 0.02; done\n\
                 printf 'private transcript' > \"$out.txt\"",
                marker.display(),
                release.display()
            ),
        );

        let thread_cli = cli.clone();
        let thread_model = model.clone();
        let thread_wav = wav.clone();
        let thread_root = temp_root.clone();
        let worker = thread::spawn(move || {
            run_whisper_cli(
                &thread_cli,
                &thread_model,
                &thread_wav,
                &AtomicBool::new(false),
                Duration::from_secs(10),
                &thread_root,
            )
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let stt_dir = loop {
            if marker.exists()
                && let Ok(entries) = fs::read_dir(&temp_root)
            {
                let found: Vec<_> = entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect();
                if let Some(dir) = found.first() {
                    break Some(dir.clone());
                }
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(10));
        };

        let observed = stt_dir.as_ref().map(|dir| {
            let dir_mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            let mut files = std::collections::BTreeMap::new();
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let mode = fs::symlink_metadata(entry.path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                files.insert(name, mode);
            }
            (dir_mode, files)
        });

        // Let the subprocess finish regardless of assertions below.
        fs::write(&release, b"go").unwrap();
        let outcome = worker.join().unwrap();
        let text = outcome.expect("fake CLI should succeed");
        assert_eq!(text, "private transcript");

        let (dir_mode, files) = observed.expect("transcript temp dir was not created");
        assert_eq!(dir_mode, 0o700, "transcript temp dir mode: {dir_mode:o}");
        assert_eq!(
            files.get(STT_OWNER_FILE),
            Some(&0o600),
            "cleanup marker must be created 0600: {files:?}"
        );
        assert_eq!(
            files.get("transcript.txt"),
            Some(&0o600),
            "transcript output must be pre-created 0600: {files:?}"
        );
        assert!(
            !files.contains_key("stdout.log") && !files.contains_key("stderr.log"),
            "pipe output must not be redirected to files: {files:?}"
        );
        assert_eq!(fs::read_dir(&temp_root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_drains_noisy_pipes_into_bounded_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();
        let cli = fake_cli_script(
            tmp.path(),
            "noisy-cli",
            "i=0\n\
             while [ \"$i\" -lt 6000 ]; do\n\
               printf 'stdout noise line %08d padding padding padding padding padding\\n' \"$i\"\n\
               printf 'stderr noise line %08d padding padding padding padding padding\\n' \"$i\" >&2\n\
               i=$((i+1))\n\
             done\n\
             printf 'Transcript survived the noise.' > \"$out.txt\"",
        );
        let started = Instant::now();
        let text = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &never_cancel(),
            Duration::from_secs(10),
            &temp_root,
        )
        .unwrap();
        assert_eq!(text, "Transcript survived the noise.");
        assert!(started.elapsed() < Duration::from_secs(8));
        assert_eq!(fs::read_dir(&temp_root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_rejects_oversized_transcript_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();
        let cli = fake_cli_script(
            tmp.path(),
            "huge-transcript-cli",
            "head -c 2000000 /dev/zero | tr '\\0' x > \"$out.txt\"",
        );
        let started = Instant::now();
        let err = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &never_cancel(),
            Duration::from_secs(10),
            &temp_root,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("exceeded"), "{msg}");
        assert!(msg.contains(&MAX_TRANSCRIPT_BYTES.to_string()), "{msg}");
        assert!(started.elapsed() < Duration::from_secs(8));
        assert_eq!(fs::read_dir(&temp_root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_whisper_cli_cancel_is_responsive_while_noisy_child_sleeps() {
        use std::sync::Arc;

        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("model.bin");
        fs::write(&model, b"fake model").unwrap();
        let wav = tmp.path().join("audio.wav");
        write_valid_wav(&wav);
        let temp_root = tmp.path().join("tmp");
        fs::create_dir(&temp_root).unwrap();
        let pid_file = tmp.path().join("noisy.pid");
        let cli = write_executable(
            tmp.path(),
            "noisy-sleep-cli",
            &format!(
                "echo $$ > '{}'\n\
                 (while true; do printf 'noise-noise-noise-noise-noise\\n' >&2; printf 'noise-noise-noise-noise-noise\\n'; done) &\n\
                 exec sleep 30",
                pid_file.display()
            ),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let pid_wait = pid_file.clone();
        let setter = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while (!pid_wait.exists()
                || fs::read_to_string(&pid_wait)
                    .map(|pid| pid.trim().is_empty())
                    .unwrap_or(true))
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(100));
            cancel_thread.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let err = run_whisper_cli(
            &cli,
            &model,
            &wav,
            &cancel,
            Duration::from_secs(10),
            &temp_root,
        )
        .unwrap_err();
        setter.join().unwrap();
        let elapsed = started.elapsed();
        let msg = format!("{err:#}");
        assert!(msg.contains("cancelled"), "{msg}");
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
        assert!(pid_file.exists(), "fake CLI never started");
        let pid = fs::read_to_string(&pid_file).unwrap();
        assert_process_exited(&pid);
        assert_eq!(fs::read_dir(&temp_root).unwrap().count(), 0);
    }

    #[cfg(unix)]
    fn set_old_mtime(path: &Path, age: Duration) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        let old = SystemTime::now() - age;
        file.set_modified(old).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_reclaims_only_proven_old_unlocked_speech_artifacts() {
        let root = tempfile::tempdir().unwrap();
        let old_age = ABANDONED_ARTIFACT_MIN_AGE + Duration::from_secs(60);
        let now = SystemTime::now();

        // Abandoned old app-owned temp dir with a transcript: removed.
        let abandoned = SpeechTempDir::create_in(root.path()).unwrap();
        fs::write(
            abandoned.path().join("transcript.txt"),
            b"private transcript",
        )
        .unwrap();
        let abandoned_path = abandoned.abandon_for_test();
        set_old_mtime(&abandoned_path.join(STT_OWNER_FILE), old_age);

        // Recent abandoned dir: kept by the age guard.
        let recent = SpeechTempDir::create_in(root.path()).unwrap();
        fs::write(recent.path().join("transcript.txt"), b"recent").unwrap();
        let recent_path = recent.abandon_for_test();

        // Live locked dir (even with old marker mtime): kept by the lock.
        let live = SpeechTempDir::create_in(root.path()).unwrap();
        set_old_mtime(&live.path().join(STT_OWNER_FILE), old_age);
        let live_path = live.path().to_path_buf();

        // Unmarked dir with the same prefix: never touched.
        let unmarked = create_private_tempdir_in(STT_TEMP_PREFIX, root.path()).unwrap();
        let unmarked_path = unmarked.keep();

        // Abandoned dir with an unexpected file: left intact (not broad delete).
        let unexpected = SpeechTempDir::create_in(root.path()).unwrap();
        fs::write(unexpected.path().join("keep-me.txt"), b"user data").unwrap();
        let unexpected_path = unexpected.abandon_for_test();
        set_old_mtime(&unexpected_path.join(STT_OWNER_FILE), old_age);

        // Symlinked dir name: skipped without following.
        let target = root.path().join("symlink-target");
        fs::create_dir(&target).unwrap();
        let symlink_path = root.path().join(format!("{STT_TEMP_PREFIX}symlink"));
        std::os::unix::fs::symlink(&target, &symlink_path).unwrap();

        let removed =
            cleanup_abandoned_speech_dirs(root.path(), ABANDONED_ARTIFACT_MIN_AGE, now).unwrap();
        assert_eq!(removed, 1);
        assert!(!abandoned_path.exists());
        assert!(recent_path.exists());
        assert!(live_path.exists());
        assert!(unmarked_path.exists());
        assert!(unexpected_path.exists());
        assert!(unexpected_path.join("keep-me.txt").exists());
        assert!(
            symlink_path
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(target.exists());
        drop(live);
        assert!(!live_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_reclaims_only_proven_old_unlocked_model_partials() {
        let dir = tempfile::tempdir().unwrap();
        let old_age = ABANDONED_ARTIFACT_MIN_AGE + Duration::from_secs(60);
        let now = SystemTime::now();
        let prefix = format!(".{DEFAULT_MODEL_FILE}.part-");

        // Abandoned old partial download + app-owned marker: removed.
        let mut abandoned = PartialDownload::create_in(dir.path()).unwrap();
        abandoned.write_all(b"partial model bytes").unwrap();
        let PartialDownload { temp, _owner } = abandoned;
        let (_file, abandoned_part) = temp.keep().map_err(|err| err.error).unwrap();
        let abandoned_lock = dir.path().join(format!(
            "{}{}",
            abandoned_part.file_name().unwrap().to_str().unwrap(),
            PART_OWNER_SUFFIX
        ));
        _owner.abandon_for_test();
        set_old_mtime(&abandoned_part, old_age);
        set_old_mtime(&abandoned_lock, old_age);

        // Recent abandoned partial: kept.
        let recent = PartialDownload::create_in(dir.path()).unwrap();
        let PartialDownload {
            temp,
            _owner: recent_owner,
        } = recent;
        let (_file, recent_part) = temp.keep().map_err(|err| err.error).unwrap();
        recent_owner.abandon_for_test();

        // Live locked partial (old mtimes): kept.
        let mut live = PartialDownload::create_in(dir.path()).unwrap();
        live.write_all(b"live partial").unwrap();
        let live_part = live.temp.path().to_path_buf();
        let live_lock = dir.path().join(format!(
            "{}{}",
            live_part.file_name().unwrap().to_str().unwrap(),
            PART_OWNER_SUFFIX
        ));
        set_old_mtime(&live_part, old_age);
        set_old_mtime(&live_lock, old_age);

        // Unmarked partial with matching prefix: kept.
        let unmarked_part = dir.path().join(format!("{prefix}unmarked"));
        fs::write(&unmarked_part, b"unmarked").unwrap();
        set_old_mtime(&unmarked_part, old_age);

        // Old partial with a wrong marker magic: kept.
        let wrong_part = dir.path().join(format!("{prefix}wrong"));
        let wrong_lock = dir.path().join(format!("{prefix}wrong{PART_OWNER_SUFFIX}"));
        fs::write(&wrong_part, b"wrong marker").unwrap();
        let wrong_marker = OwnedMarker::create(&wrong_lock, "some-other-app").unwrap();
        wrong_marker.abandon_for_test();
        set_old_mtime(&wrong_part, old_age);
        set_old_mtime(&wrong_lock, old_age);

        // Symlinked partial paired with a valid old marker: kept.
        let symlink_part = dir.path().join(format!("{prefix}symlink"));
        let symlink_target = dir.path().join("target.bin");
        fs::write(&symlink_target, b"target").unwrap();
        std::os::unix::fs::symlink(&symlink_target, &symlink_part).unwrap();
        let symlink_lock = dir
            .path()
            .join(format!("{prefix}symlink{PART_OWNER_SUFFIX}"));
        let symlink_marker = OwnedMarker::create(&symlink_lock, PART_OWNER_MAGIC).unwrap();
        symlink_marker.abandon_for_test();
        set_old_mtime(&symlink_lock, old_age);

        let removed =
            cleanup_abandoned_model_parts(dir.path(), ABANDONED_ARTIFACT_MIN_AGE, now).unwrap();
        assert_eq!(removed, 1);
        assert!(!abandoned_part.exists());
        assert!(!abandoned_lock.exists());
        assert!(recent_part.exists());
        assert!(live_part.exists());
        assert!(live_lock.exists());
        assert!(unmarked_part.exists());
        assert!(wrong_part.exists());
        assert!(wrong_lock.exists());
        assert!(
            symlink_part
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(symlink_target.exists());
        drop(live);
        assert!(!live_part.exists());
        assert!(!live_lock.exists());
    }

    // ----- manual real-model tests (ignored; no network in normal runs) -----

    #[test]
    #[ignore = "downloads the ~574 MB pinned model to the app data dir"]
    fn provision_real_default_model() {
        let cancel = AtomicBool::new(false);
        let path = default_model_path().unwrap();
        provision(&cancel).unwrap();
        verify_file(&path, DEFAULT_MODEL_BYTES, DEFAULT_MODEL_SHA256, &cancel).unwrap();
        let meta = fs::metadata(&path).unwrap();
        println!("model={} bytes={}", path.display(), meta.len());
        println!("status={}", status().unwrap());
    }

    #[test]
    #[ignore = "requires whisper-cli, the provisioned model, and AERO_STT_TEST_WAV pointing at a synthetic 16 kHz mono WAV"]
    fn transcribe_real_synthetic_wav() {
        let wav = env::var("AERO_STT_TEST_WAV")
            .expect("set AERO_STT_TEST_WAV to a 16 kHz mono s16le WAV file");
        let cancel = AtomicBool::new(false);
        println!("cli={}", resolve_cli().unwrap().display());
        println!("model={}", default_model_path().unwrap().display());
        println!("status={}", status().unwrap());
        let text = transcribe(Path::new(&wav), &cancel).unwrap();
        println!("transcript={text}");
        assert!(!text.trim().is_empty());
    }
}
