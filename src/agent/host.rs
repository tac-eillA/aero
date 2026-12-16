//! Host-platform helpers shared by the agent adapters (and speech).
//!
//! This module centralises:
//! - Executable lookup for the external CLIs: `AERO_*_CLI` overrides,
//!   absolute `PATH` entries only, and well-known user/system install dirs
//!   (Homebrew/local/bin and standard JavaScript version managers on macOS,
//!   npm/pnpm/Volta/nodejs locations on Windows, Nix profiles on Unix).
//! - Child `PATH` sanitisation and augmentation on every platform without
//!   mutating the parent's environment: inherited relative/empty entries are
//!   removed, explicit isolated child `PATH` overrides are preserved (minus
//!   unsafe entries), and existing common install locations plus the resolved
//!   executable's directory are appended for sparse GUI launch paths that do
//!   not already contain the resolved executable.
//! - Safe Windows `.cmd`/`.bat` invocation via `cmd.exe /d /v:off /s /c` with
//!   strict argument validation and std::process-style batch quoting, never
//!   unquoted shell-concatenated text.
//! - Cross-platform process-tree tracking: Unix process groups and Windows Job
//!   Objects with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, plus
//!   `CREATE_NO_WINDOW` so GUI launches never flash a console window.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
#[cfg(windows)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Result, bail};

pub(crate) const PI_CLI_ENV: &str = "AERO_PI_CLI";
pub(crate) const OPENCODE_CLI_ENV: &str = "AERO_OPENCODE_CLI";
pub(crate) const CODEX_CLI_ENV: &str = "AERO_CODEX_CLI";

/// Platform selector for pure resolution/PATH tests. `Unix` covers Linux and
/// other non-macOS Unix platforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    Unix,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    Macos,
    Windows,
}

impl Platform {
    pub(crate) fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Macos
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            Self::Unix
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        {
            Self::Unix
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FallbackEnv {
    pub(crate) appdata: Option<PathBuf>,
    pub(crate) local_appdata: Option<PathBuf>,
    pub(crate) program_files: Option<PathBuf>,
    pub(crate) nvm_symlink: Option<PathBuf>,
    pub(crate) nvm_home: Option<PathBuf>,
}

impl FallbackEnv {
    pub(crate) fn current() -> Self {
        let nonempty = |name: &str| {
            env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            appdata: nonempty("APPDATA"),
            local_appdata: nonempty("LOCALAPPDATA"),
            program_files: nonempty("ProgramFiles"),
            nvm_symlink: nonempty("NVM_SYMLINK"),
            nvm_home: nonempty("NVM_HOME"),
        }
    }
}

/// Resolve an external CLI executable for production.
pub(crate) fn resolve_cli(env_var: &str, command_name: &str) -> Result<PathBuf> {
    let platform = Platform::current();
    let override_path = env::var_os(env_var)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let path_env = env::var_os("PATH");
    let home = dirs::home_dir();
    let fallback_env = FallbackEnv::current();
    resolve_cli_with(
        platform,
        env_var,
        override_path.as_deref(),
        command_name,
        path_env.as_deref(),
        home.as_deref(),
        &fallback_env,
    )
}

/// Pure CLI resolution used by tests and by [`resolve_cli`].
///
/// Order: explicit override (must resolve to an executable file), absolute
/// entries of `PATH` (empty/relative entries are ignored so the current
/// directory is never searched), then well-known fallback directories.
pub(crate) fn resolve_cli_with(
    platform: Platform,
    env_var: &str,
    override_path: Option<&Path>,
    command_name: &str,
    path_env: Option<&OsStr>,
    home: Option<&Path>,
    fallback_env: &FallbackEnv,
) -> Result<PathBuf> {
    if let Some(path) = override_path {
        if !path.is_absolute() {
            bail!(
                "{env_var} is set to {} but must be an absolute path to an executable file",
                path.display()
            );
        }
        return resolve_override(platform, env_var, path, command_name);
    }

    let names = candidate_names(platform, command_name);
    if names.is_empty() {
        bail!(
            "`{command_name}` is not a supported executable name on Windows (use .exe, .cmd, or .bat), or set {env_var} explicitly"
        );
    }

    if let Some(path_env) = path_env {
        for dir in split_absolute_path_entries(platform, path_env) {
            if let Some(found) = find_in_dir(&dir, &names) {
                return Ok(found);
            }
        }
    }

    for dir in fallback_dirs(platform, home, fallback_env) {
        if let Some(found) = find_in_dir(&dir, &names) {
            return Ok(found);
        }
    }

    bail!(
        "`{command_name}` was not found on PATH or in common install locations; install it or set {env_var} to the absolute path of the executable"
    )
}

fn resolve_override(
    platform: Platform,
    env_var: &str,
    path: &Path,
    command_name: &str,
) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if platform == Platform::Windows {
        match windows_extension(path) {
            Some(ext) if is_windows_batch_extension(&ext) || ext.eq_ignore_ascii_case("exe") => {
                candidates.push(path.to_path_buf());
            }
            Some(_) => {
                bail!(
                    "{env_var} points to {}, but Windows CLIs must be .exe, .cmd, or .bat files",
                    path.display()
                );
            }
            None => {
                for ext in ["exe", "cmd", "bat"] {
                    let mut candidate = path.as_os_str().to_os_string();
                    candidate.push(".");
                    candidate.push(ext);
                    candidates.push(PathBuf::from(candidate));
                }
            }
        }
    } else {
        candidates.push(path.to_path_buf());
    }

    for candidate in &candidates {
        if is_executable_file(candidate) {
            return Ok(candidate.clone());
        }
    }
    bail!(
        "{env_var} is set to {} but that is not an executable file for `{command_name}`",
        path.display()
    )
}

fn windows_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(OsStr::to_str)
        .map(|ext| ext.to_ascii_lowercase())
}

fn is_windows_batch_extension(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
}

/// Candidate filenames for a command on the selected platform.
pub(crate) fn candidate_names(platform: Platform, command_name: &str) -> Vec<String> {
    if platform != Platform::Windows {
        return vec![command_name.to_string()];
    }
    if let Some(ext) = Path::new(command_name)
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
    {
        if ext == "exe" || ext == "cmd" || ext == "bat" {
            return vec![command_name.to_string()];
        }
        return Vec::new();
    }
    vec![
        format!("{command_name}.exe"),
        format!("{command_name}.cmd"),
        format!("{command_name}.bat"),
    ]
}

fn find_in_dir(dir: &Path, names: &[String]) -> Option<PathBuf> {
    for name in names {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Split `PATH` and keep only absolute, non-empty directories. On Windows,
/// surrounding quotes are stripped (PATH entries are often written quoted).
pub(crate) fn split_absolute_path_entries(platform: Platform, path_env: &OsStr) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for raw in env::split_paths(path_env) {
        let mut raw = raw;
        if platform == Platform::Windows {
            let text = raw.to_string_lossy();
            let trimmed = text.trim().trim_matches('"');
            raw = PathBuf::from(trimmed);
        }
        if raw.as_os_str().is_empty() || !raw.is_absolute() {
            continue;
        }
        if !dirs.contains(&raw) {
            dirs.push(raw);
        }
    }
    dirs
}

fn push_unique(out: &mut Vec<PathBuf>, path: PathBuf) {
    if !out.contains(&path) {
        out.push(path);
    }
}

fn push_unique_absolute(out: &mut Vec<PathBuf>, path: PathBuf) {
    if path.is_absolute() {
        push_unique(out, path);
    }
}

/// Common install locations checked after `PATH` and added to child `PATH` on
/// macOS/Windows. The returned directories are not required to exist.
pub(crate) fn fallback_dirs(
    platform: Platform,
    home: Option<&Path>,
    env_ctx: &FallbackEnv,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    match platform {
        Platform::Macos => {
            for dir in [
                "/opt/homebrew/bin",
                "/opt/homebrew/sbin",
                "/usr/local/bin",
                "/usr/local/sbin",
                "/opt/local/bin",
                "/opt/local/sbin",
                "/usr/bin",
                "/bin",
                "/usr/sbin",
                "/sbin",
            ] {
                push_unique(&mut dirs, PathBuf::from(dir));
            }
            if let Some(home) = home {
                let mut home_dirs = vec![
                    home.join(".nix-profile/bin"),
                    home.join(".local/state/nix/profile/bin"),
                    home.join(".local/bin"),
                    home.join(".npm-global/bin"),
                    home.join(".npm/bin"),
                    home.join(".yarn/bin"),
                    home.join(".bun/bin"),
                    home.join(".volta/bin"),
                    home.join(".local/share/pnpm"),
                    home.join("Library/pnpm"),
                    home.join(".asdf/shims"),
                    home.join(".local/share/asdf/shims"),
                    home.join(".local/share/mise/shims"),
                    home.join(".local/share/fnm/aliases/default/bin"),
                    home.join("Library/Application Support/fnm/aliases/default/bin"),
                    home.join(".fnm/aliases/default/bin"),
                    home.join(".local/share/fnm/node-versions"),
                ];
                // nvm stores each installed Node version under versions/node.
                home_dirs.extend(node_version_bin_dirs(&home.join(".nvm/versions/node")));
                for dir in home_dirs {
                    push_unique_absolute(&mut dirs, dir);
                }
            }
        }
        Platform::Windows => {
            if let Some(home) = home {
                push_unique_absolute(&mut dirs, home.join(".bun/bin"));
                push_unique_absolute(&mut dirs, home.join(".local/bin"));
            }
            if let Some(appdata) = &env_ctx.appdata {
                push_unique_absolute(&mut dirs, appdata.join("npm"));
                push_unique_absolute(&mut dirs, appdata.join("pnpm"));
                push_unique_absolute(&mut dirs, appdata.join("fnm/aliases/default/bin"));
            }
            if let Some(local) = &env_ctx.local_appdata {
                push_unique_absolute(&mut dirs, local.join("pnpm"));
                push_unique_absolute(&mut dirs, local.join("Volta/bin"));
                push_unique_absolute(&mut dirs, local.join("Programs/nodejs"));
            }
            if let Some(program_files) = &env_ctx.program_files {
                push_unique_absolute(&mut dirs, program_files.join("nodejs"));
            }
            if let Some(nvm_symlink) = &env_ctx.nvm_symlink {
                push_unique_absolute(&mut dirs, nvm_symlink.clone());
            }
            if let Some(nvm_home) = &env_ctx.nvm_home {
                push_unique_absolute(&mut dirs, nvm_home.clone());
            }
        }
        Platform::Unix => {
            for dir in [
                "/run/current-system/sw/bin",
                "/run/wrappers/bin",
                "/nix/var/nix/profiles/default/bin",
                "/usr/local/bin",
                "/usr/bin",
                "/bin",
            ] {
                push_unique(&mut dirs, PathBuf::from(dir));
            }
            if let Some(home) = home {
                let mut home_dirs = vec![
                    home.join(".nix-profile/bin"),
                    home.join(".local/state/nix/profile/bin"),
                    home.join(".local/bin"),
                    home.join(".npm-global/bin"),
                    home.join(".npm/bin"),
                    home.join(".yarn/bin"),
                    home.join(".bun/bin"),
                    home.join(".volta/bin"),
                    home.join(".local/share/pnpm"),
                    home.join(".asdf/shims"),
                    home.join(".local/share/asdf/shims"),
                    home.join(".local/share/mise/shims"),
                    home.join(".local/share/fnm/aliases/default/bin"),
                    home.join(".fnm/aliases/default/bin"),
                ];
                home_dirs.extend(node_version_bin_dirs(&home.join(".nvm/versions/node")));
                for dir in home_dirs {
                    push_unique_absolute(&mut dirs, dir);
                }
            }
        }
    }
    dirs
}

fn node_version_bin_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut versions: Vec<(String, PathBuf)> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, entry.path().join("bin"))
        })
        .collect();
    // Natural numeric ordering so nvm's v22 sorts newer than v9 (and v22.10
    // newer than v22.2) instead of plain lexicographic ordering.
    versions.sort_by(|(left, _), (right, _)| {
        natural_version_cmp(left, right).then_with(|| left.cmp(right))
    });
    versions.reverse();
    versions.into_iter().map(|(_, path)| path).collect()
}

/// Compare version-like directory names segment by segment, comparing digit
/// runs numerically and other characters case-insensitively. Falls back to a
/// stable bytewise comparison for names that compare equal (for example
/// leading-zero variants).
fn natural_version_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let left_lower = left.to_ascii_lowercase();
    let right_lower = right.to_ascii_lowercase();
    let left_bytes = left_lower.as_bytes();
    let right_bytes = right_lower.as_bytes();
    let mut left_index = 0usize;
    let mut right_index = 0usize;
    while left_index < left_bytes.len() && right_index < right_bytes.len() {
        let left_byte = left_bytes[left_index];
        let right_byte = right_bytes[right_index];
        if left_byte.is_ascii_digit() && right_byte.is_ascii_digit() {
            let left_start = left_index;
            while left_index < left_bytes.len() && left_bytes[left_index].is_ascii_digit() {
                left_index += 1;
            }
            let right_start = right_index;
            while right_index < right_bytes.len() && right_bytes[right_index].is_ascii_digit() {
                right_index += 1;
            }
            let left_number = left_lower[left_start..left_index].trim_start_matches('0');
            let right_number = right_lower[right_start..right_index].trim_start_matches('0');
            let ordering = left_number
                .len()
                .cmp(&right_number.len())
                .then_with(|| left_number.cmp(right_number));
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        } else {
            if left_byte != right_byte {
                return left_byte.cmp(&right_byte);
            }
            left_index += 1;
            right_index += 1;
        }
    }
    left_bytes
        .len()
        .cmp(&right_bytes.len())
        .then_with(|| left.cmp(right))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PathKey {
    Native(PathBuf),
    Windows(String),
}

fn push_unique_path(
    entries: &mut Vec<PathBuf>,
    seen: &mut Vec<PathKey>,
    platform: Platform,
    path: PathBuf,
) {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return;
    }
    let key = normalized_path_key(platform, &path);
    if !seen.contains(&key) {
        seen.push(key);
        entries.push(path);
    }
}

fn join_path_entries(platform: Platform, entries: &[PathBuf]) -> OsString {
    env::join_paths(entries.iter().map(|path| path.as_os_str())).unwrap_or_else(|_| {
        let separator = if platform == Platform::Windows {
            ";"
        } else {
            ":"
        };
        let mut joined = OsString::new();
        for (index, path) in entries.iter().enumerate() {
            if index > 0 {
                joined.push(separator);
            }
            joined.push(path.as_os_str());
        }
        joined
    })
}

/// Sanitize an inherited or explicit `PATH` value: keep only absolute, non-empty
/// entries in their original order and drop duplicates. Relative entries and
/// empty entries (which mean the current working directory) are never kept.
pub(crate) fn sanitized_child_path(platform: Platform, current: Option<&OsStr>) -> OsString {
    let mut entries = Vec::new();
    let mut seen = Vec::new();
    if let Some(current) = current {
        for dir in split_absolute_path_entries(platform, current) {
            push_unique_path(&mut entries, &mut seen, platform, dir);
        }
    }
    join_path_entries(platform, &entries)
}

/// Build a child `PATH` value containing the sanitized current entries plus any
/// missing resolved-executable directory and fallback dirs. Existing absolute
/// entries stay in order, and the process environment is never modified.
pub(crate) fn augmented_child_path(
    platform: Platform,
    current: Option<&OsStr>,
    home: Option<&Path>,
    fallback_env: &FallbackEnv,
) -> OsString {
    augmented_child_path_for_program(platform, current, home, fallback_env, None)
}

/// Like [`augmented_child_path`], also appending the directory of the resolved
/// executable (when absolute) before the fallback directories so sparse GUI
/// `PATH` values can still find sibling `node`/helper executables for npm shims.
///
/// If the resolved executable's directory is already present in the inherited
/// `PATH`, the inherited absolute entries are kept as-is and no unrelated
/// fallback directories are appended (so a fully isolated inherited `PATH`
/// containing the resolved CLI remains exact). Fallback directories are only
/// appended when they actually exist on disk.
pub(crate) fn augmented_child_path_for_program(
    platform: Platform,
    current: Option<&OsStr>,
    home: Option<&Path>,
    fallback_env: &FallbackEnv,
    program: Option<&Path>,
) -> OsString {
    let mut entries = Vec::new();
    let mut seen = Vec::new();
    if let Some(current) = current {
        for dir in split_absolute_path_entries(platform, current) {
            push_unique_path(&mut entries, &mut seen, platform, dir);
        }
    }
    let program_parent = program
        .filter(|program| program.is_absolute())
        .and_then(Path::parent)
        .filter(|parent| !parent.as_os_str().is_empty());
    let program_parent_in_current =
        program_parent.is_some_and(|parent| seen.contains(&normalized_path_key(platform, parent)));
    if let Some(parent) = program_parent {
        push_unique_path(&mut entries, &mut seen, platform, parent.to_path_buf());
    }
    if !program_parent_in_current {
        for dir in fallback_dirs(platform, home, fallback_env) {
            if dir.is_dir() {
                push_unique_path(&mut entries, &mut seen, platform, dir);
            }
        }
    }
    join_path_entries(platform, &entries)
}

fn normalized_path_key(platform: Platform, path: &Path) -> PathKey {
    if platform != Platform::Windows {
        // Native path equality on Unix: never coerce separators or lossily
        // decode bytes, since `\` is a valid filename byte and distinct
        // non-UTF-8 paths can collapse to the same replacement character.
        return PathKey::Native(path.to_path_buf());
    }
    let text = path.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_end_matches('/');
    let text = if trimmed.is_empty() { "/" } else { trimmed };
    PathKey::Windows(text.to_ascii_lowercase())
}

fn command_path_env(command: &Command) -> Option<Option<&OsStr>> {
    let platform = Platform::current();
    command.get_envs().find_map(|(key, value)| {
        let matches = if platform == Platform::Windows {
            key.to_string_lossy().eq_ignore_ascii_case("PATH")
        } else {
            key == "PATH"
        };
        matches.then_some(value)
    })
}

fn apply_child_path(command: &mut Command, program: Option<&Path>) {
    let platform = Platform::current();
    if let Some(explicit) = command_path_env(command) {
        // Explicit `PATH` (including isolated fake-CLI environments) keeps
        // its ordering and contents but drops relative/empty entries.
        // `env_remove("PATH")` is intentional: leave it removed.
        if let Some(value) = explicit {
            let sanitized = sanitized_child_path(platform, Some(value));
            command.env("PATH", sanitized);
        }
        return;
    }
    let current = env::var_os("PATH");
    let home = dirs::home_dir();
    let fallback_env = FallbackEnv::current();
    let program = program.map(Path::to_path_buf).or_else(|| {
        let program = PathBuf::from(command.get_program());
        program.is_absolute().then_some(program)
    });
    let augmented = match program.as_deref() {
        Some(program) => augmented_child_path_for_program(
            platform,
            current.as_deref(),
            home.as_deref(),
            &fallback_env,
            Some(program),
        ),
        None => augmented_child_path(platform, current.as_deref(), home.as_deref(), &fallback_env),
    };
    command.env("PATH", augmented);
}

/// Add the resolved executable directory and fallback install dirs to a child's
/// `PATH` on every platform without mutating the parent process environment.
/// An explicitly supplied isolated `PATH` is preserved (minus unsafe entries)
/// and not augmented (tests rely on isolated fake-CLI environments).
pub(crate) fn augment_child_command_path(command: &mut Command) {
    apply_child_path(command, None);
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// ---------------------------------------------------------------------------
// Command construction (including safe Windows batch shims)
// ---------------------------------------------------------------------------

/// Build a `Command` for `program` with an argument array. Prompts are never
/// passed through this helper; adapters stream prompts on stdin.
pub(crate) fn command_with_args<I, S>(program: &Path, args: I) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect();
    for arg in &args {
        if contains_nul(arg) {
            bail!("invalid command argument: cannot contain NUL characters");
        }
    }

    #[cfg(windows)]
    {
        if program
            .extension()
            .and_then(OsStr::to_str)
            .map(is_windows_batch_extension)
            .unwrap_or(false)
        {
            let shell_command = build_batch_invocation_line(program, &args)
                .map_err(|message| anyhow::anyhow!(message))?;
            let interpreter = windows_batch_interpreter()?;
            let mut command = Command::new(interpreter);
            command.arg("/d").arg("/v:off").arg("/s").arg("/c");
            {
                use std::os::windows::process::CommandExt;
                command.raw_arg(format!("\"{shell_command}\""));
            }
            // The spawned program is cmd.exe, so preserve the resolved shim's
            // own directory for node/helper lookup on sparse PATHs.
            apply_child_path(&mut command, Some(program));
            return Ok(command);
        }
    }

    let mut command = Command::new(program);
    command.args(args);
    Ok(command)
}

fn contains_nul(value: &OsStr) -> bool {
    if let Some(text) = value.to_str() {
        text.contains('\0')
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            value.as_bytes().contains(&0)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            value.encode_wide().any(|unit| unit == 0)
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }
}

/// Build the quoted inner command line wrapped in one outer quote pair for
/// `cmd.exe /d /v:off /s /c`.
///
/// Format follows `std::process`'s hardened Windows batch-file command line
/// (CVE-2024-24576): the script path and each argument are quoted without
/// caret-escaping, embedded quotes are doubled for batch parsing, backslashes
/// immediately before an embedded quote or closing quote are doubled, and
/// trailing backslashes force quoting. Quoting reaches both npm-style `%*`
/// forwarding shims and ordinary positional wrappers such as `"%~1"` with
/// the same argv, whereas caret double-escaping only survives `%*` and corrupts
/// positional wrappers. Verified supported wrapper shapes are npm/pnpm-style
/// `%*` forwarding shims and wrappers that forward positional parameters as
/// `"%~1"` ... `"%~9"`. Scripts with custom argument parsing (for example
/// unquoted `%~1`) cannot preserve arbitrary argv from outside; use the
/// package's native `.exe`, or a `%*`/quoted-positional `.cmd` shim, via the
/// corresponding `AERO_*_CLI` override instead. Arguments and paths containing
/// control characters (including CR/LF/NUL), quotes in the path, `%`, or
/// non-Unicode data are rejected; `%` would expand inside cmd even when quoted.
#[cfg(any(windows, test))]
pub(crate) fn build_batch_invocation_line(
    program: &Path,
    args: &[OsString],
) -> std::result::Result<String, String> {
    let program_text = program
        .to_str()
        .ok_or_else(|| "Windows batch command path is not valid Unicode".to_string())?;
    if program_text.chars().any(char::is_control)
        || program_text.contains('"')
        || program_text.contains('%')
    {
        return Err(
            "Windows batch command path contains invalid characters (control characters, quotes, or '%' are not allowed)"
                .to_string(),
        );
    }
    if windows_extension(program)
        .as_deref()
        .is_some_and(|ext| !is_windows_batch_extension(ext) && !ext.eq_ignore_ascii_case("exe"))
    {
        return Err("Windows command must be an .exe, .cmd, or .bat file".to_string());
    }
    let mut line = String::with_capacity(program_text.len() + args.len() * 8 + 2);
    line.push('"');
    line.push_str(program_text);
    line.push('"');
    for arg in args {
        let text = arg
            .to_str()
            .ok_or_else(|| "Windows batch argument is not valid Unicode".to_string())?;
        if text.chars().any(char::is_control) {
            return Err(
                "Windows batch argument contains a control character (newlines and NUL are not allowed)"
                    .to_string(),
            );
        }
        if text.contains('%') {
            return Err(
                "Windows batch argument contains '%' which cannot be passed safely to a batch shim"
                    .to_string(),
            );
        }
        line.push(' ');
        append_batch_argument(&mut line, text);
    }
    Ok(line)
}

#[cfg(any(windows, test))]
fn append_batch_argument(out: &mut String, arg: &str) {
    // Keep plain ASCII tokens unquoted for compatibility with wrappers that
    // compare `%1` directly; quote everything else, including cmd wildcards
    // `*`/`?`, whitespace, metacharacters, empty args, and trailing slashes.
    const UNQUOTED: &str = "#$+-./:@\\_";
    let mut quote = arg.is_empty() || arg.ends_with('\\');
    if !quote {
        quote = !arg
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || UNQUOTED.contains(ch));
    }
    if quote {
        out.push('"');
    }
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else {
            if ch == '"' {
                // Re-emit preceding backslashes to double them, then add an
                // extra quote so cmd's batch parser reads `""` as one quote.
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push('"');
            }
            backslashes = 0;
        }
        out.push(ch);
    }
    if quote {
        for _ in 0..backslashes {
            out.push('\\');
        }
        out.push('"');
    }
}

#[cfg(windows)]
fn windows_batch_interpreter() -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(comspec) = env::var_os("COMSPEC").filter(|value| !value.is_empty()) {
        candidates.push(PathBuf::from(comspec));
    }
    if let Some(root) = env::var_os("SystemRoot").filter(|value| !value.is_empty()) {
        candidates.push(PathBuf::from(root).join("System32").join("cmd.exe"));
    }
    for candidate in candidates {
        if candidate.is_absolute() && is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    bail!(
        "Windows command interpreter (cmd.exe) could not be located; set COMSPEC to an absolute path"
    )
}

// ---------------------------------------------------------------------------
// Process tree management
// ---------------------------------------------------------------------------

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
#[derive(Clone, Debug)]
pub(crate) struct ProcessTree {
    id: u32,
    shared: Arc<ProcessTreeShared>,
}

#[cfg(unix)]
#[derive(Debug)]
struct ProcessTreeShared {
    phase: Mutex<UnixTreePhase>,
    #[cfg(target_os = "linux")]
    linux: Mutex<LinuxDescendantLedger>,
    #[cfg(test)]
    signal_attempts: std::sync::atomic::AtomicUsize,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnixTreePhase {
    Live,
    Reaping,
    Reaped,
}

#[cfg(unix)]
impl ProcessTree {
    pub(crate) fn attach(child: &Child) -> io::Result<Self> {
        let id = child.id();
        #[cfg(target_os = "linux")]
        let linux = Mutex::new(linux_root_scope(id));
        Ok(Self {
            id,
            shared: Arc::new(ProcessTreeShared {
                phase: Mutex::new(UnixTreePhase::Live),
                #[cfg(target_os = "linux")]
                linux,
                #[cfg(test)]
                signal_attempts: std::sync::atomic::AtomicUsize::new(0),
            }),
        })
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    fn lock_phase(&self) -> MutexGuard<'_, UnixTreePhase> {
        self.shared
            .phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn phase(&self) -> UnixTreePhase {
        *self.lock_phase()
    }

    fn signal_group(&self) {
        if self.id == 0 {
            return;
        }
        let Ok(pid) = i32::try_from(self.id) else {
            return;
        };
        #[cfg(test)]
        self.shared
            .signal_attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // SIGKILL is 9 on every Unix target. Negative pid targets the whole
        // process group created by configure_spawn. Callers hold the phase
        // lock across this syscall so it is serialized with reaping.
        unsafe {
            kill(-pid, 9);
        }
    }

    pub(crate) fn terminate(&self) {
        {
            let phase = self.lock_phase();
            if *phase != UnixTreePhase::Live {
                return;
            }
        }
        #[cfg(target_os = "linux")]
        self.track_descendants();
        let phase = self.lock_phase();
        if *phase == UnixTreePhase::Live {
            #[cfg(target_os = "linux")]
            self.signal_detached_descendants();
            self.signal_group();
        }
    }

    /// Kill the process group while the leader is still guaranteed unreaped,
    /// then transition out of `Live` before the caller waits. After this point
    /// queued cancellation handles and drop paths cannot signal a numeric
    /// group ID that the kernel might recycle.
    fn begin_reap(&self) -> bool {
        {
            let phase = self.lock_phase();
            match *phase {
                UnixTreePhase::Reaped => return false,
                UnixTreePhase::Reaping => return true,
                UnixTreePhase::Live => {}
            }
        }
        #[cfg(target_os = "linux")]
        self.track_descendants();
        let mut phase = self.lock_phase();
        match *phase {
            UnixTreePhase::Reaped => false,
            UnixTreePhase::Reaping => true,
            UnixTreePhase::Live => {
                #[cfg(target_os = "linux")]
                self.signal_detached_descendants();
                self.signal_group();
                *phase = UnixTreePhase::Reaping;
                true
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn track_descendants(&self) {
        linux_track_descendants(self.id, &self.shared.linux);
    }

    #[cfg(target_os = "linux")]
    fn signal_detached_descendants(&self) {
        linux_signal_descendants(&self.shared.linux);
    }

    fn mark_reaped(&self) {
        let mut phase = self.lock_phase();
        *phase = UnixTreePhase::Reaped;
        #[cfg(target_os = "linux")]
        {
            let mut linux = self
                .shared
                .linux
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            linux.descendants.clear();
            linux.root_pidfd = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn signal_attempts(&self) -> usize {
        self.shared
            .signal_attempts
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct ProcessTree {
    id: u32,
    job: Arc<win_job::JobObject>,
}

#[cfg(windows)]
impl ProcessTree {
    /// Attach the suspended child to a kill-on-close job and only then resume
    /// its primary thread. Commands configured by [`configure_spawn`] create
    /// the child with `CREATE_SUSPENDED`, so no user code (including immediate
    /// descendant launches) can run before job assignment succeeds. Any
    /// failure is returned to the caller, which kills and reaps the child;
    /// dropping the local job handle also enforces `KILL_ON_JOB_CLOSE`.
    pub(crate) fn attach(child: &Child) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;

        let id = child.id();
        let job = Arc::new(win_job::JobObject::create()?);
        let thread = win_job::SuspendedPrimaryThread::open(id)?;
        job.assign(child.as_raw_handle())?;
        thread.resume()?;
        Ok(Self { id, job })
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.id == other.id && Arc::ptr_eq(&self.job, &other.job)
    }

    pub(crate) fn terminate(&self) {
        if self.id == 0 {
            return;
        }
        self.job.terminate(1);
    }
}

#[cfg(not(any(unix, windows)))]
#[derive(Clone, Debug)]
pub(crate) struct ProcessTree {
    id: u32,
}

#[cfg(not(any(unix, windows)))]
impl ProcessTree {
    pub(crate) fn attach(child: &Child) -> io::Result<Self> {
        Ok(Self { id: child.id() })
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.id == other.id
    }

    pub(crate) fn terminate(&self) {}
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::RawHandle;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    /// RAII wrapper for non-null Win32 kernel handles created by this module.
    struct OwnedHandle(HANDLE);

    impl OwnedHandle {
        fn from_raw(handle: HANDLE) -> io::Result<Self> {
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(handle))
            }
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) struct JobObject {
        handle: OwnedHandle,
    }

    // A Windows job handle is safe to share across threads for the Win32
    // operations used here (Assign/Terminate/Close are thread-safe).
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub(super) fn create() -> io::Result<Self> {
            let handle =
                OwnedHandle::from_raw(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) })?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    handle.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        pub(super) fn assign(&self, process: RawHandle) -> io::Result<()> {
            let ok = unsafe { AssignProcessToJobObject(self.handle.0, process as HANDLE) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        pub(super) fn terminate(&self, exit_code: u32) {
            unsafe {
                TerminateJobObject(self.handle.0, exit_code);
            }
        }
    }

    /// Handle to the sole (suspended) primary thread of a newly created child.
    /// The handle is closed on drop, including all error paths.
    pub(super) struct SuspendedPrimaryThread {
        handle: OwnedHandle,
    }

    impl SuspendedPrimaryThread {
        pub(super) fn open(process_id: u32) -> io::Result<Self> {
            let snapshot =
                OwnedHandle::from_raw(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
            let mut entry = THREADENTRY32 {
                dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            if unsafe { Thread32First(snapshot.0, &mut entry) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut thread_id = None;
            loop {
                if entry.th32OwnerProcessID == process_id {
                    if thread_id.replace(entry.th32ThreadID).is_some() {
                        // A child created with CREATE_SUSPENDED has exactly one
                        // thread. Fail closed if that invariant is ever broken
                        // instead of guessing which thread to resume.
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "suspended child unexpectedly has multiple threads",
                        ));
                    }
                }
                if unsafe { Thread32Next(snapshot.0, &mut entry) } == 0 {
                    break;
                }
            }
            let thread_id = thread_id.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "suspended child primary thread not found",
                )
            })?;
            let handle =
                OwnedHandle::from_raw(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) })?;
            Ok(Self { handle })
        }

        pub(super) fn resume(&self) -> io::Result<()> {
            let previous_suspend_count = unsafe { ResumeThread(self.handle.0) };
            if previous_suspend_count == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            if previous_suspend_count != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "expected suspended child primary thread (suspend count 1), got {previous_suspend_count}"
                    ),
                ));
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn prctl(option: i32, ...) -> i32;
}

#[cfg(target_os = "linux")]
const PR_SET_CHILD_SUBREAPER: i32 = 36;

/// Configure process-group / window / child-PATH settings on a command before
/// spawning. Unix creates a new process group; Windows hides the console and
/// starts the child suspended until [`ManagedChild::from_spawned`] has placed
/// it in its job object and resumed its primary thread.
pub(crate) fn configure_spawn(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // Scope a subreaper to the spawned leader so descendants that detach
        // via setsid or double-fork stay attached to this tree while the
        // leader lives. This does not alter process-wide or host config.
        unsafe {
            command.pre_exec(|| {
                let _ = prctl(PR_SET_CHILD_SUBREAPER, 1usize, 0usize, 0usize, 0usize);
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    }
    augment_child_command_path(command);
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// A spawned child plus its process tree, with RAII cleanup: dropping it
/// terminates the tree and reaps the leader. On Windows dropping the last job
/// handle additionally triggers `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
pub(crate) struct ManagedChild {
    child: Option<Child>,
    tree: ProcessTree,
    finished: bool,
    status: Option<ExitStatus>,
}

impl ManagedChild {
    pub(crate) fn spawn(mut command: Command) -> io::Result<Self> {
        configure_spawn(&mut command);
        let child = command.spawn()?;
        Self::from_spawned(child)
    }

    /// Wrap an already-spawned child (used where a caller retries `spawn` on
    /// a configured `Command`, e.g. speech's ETXTBSY retry loop).
    pub(crate) fn from_spawned(mut child: Child) -> io::Result<Self> {
        let tree = match ProcessTree::attach(&child) {
            Ok(tree) => tree,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };
        let managed = Self {
            child: Some(child),
            tree,
            finished: false,
            status: None,
        };
        #[cfg(target_os = "linux")]
        managed.tree.track_descendants();
        Ok(managed)
    }

    pub(crate) fn tree(&self) -> &ProcessTree {
        &self.tree
    }

    pub(crate) fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("managed child still alive")
    }

    pub(crate) fn poll_exit(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        #[cfg(unix)]
        {
            match self.tree.phase() {
                UnixTreePhase::Reaped => return Ok(self.status),
                UnixTreePhase::Reaping => return self.try_reap_after_tree_signal(),
                UnixTreePhase::Live => {}
            }
            #[cfg(target_os = "linux")]
            self.tree.track_descendants();
            match unix_process_exited(self.tree.id) {
                Ok(false) => Ok(None),
                Ok(true) => {
                    // The leader is still a zombie (not reaped), so its numeric
                    // group ID is reserved. Kill descendants while that is true,
                    // then reap the leader.
                    if self.tree.begin_reap() {
                        self.try_reap_after_tree_signal()
                    } else {
                        Ok(self.status)
                    }
                }
                Err(_) => {
                    // Without a non-reaping exit observation we must not signal
                    // the group after `try_wait`, which could reap and allow the
                    // numeric group ID to be reused. Reap directly and mark the
                    // tree reaped so queued cancellation handles stay inert.
                    let status = self
                        .child
                        .as_mut()
                        .expect("managed child still alive")
                        .try_wait()?;
                    if let Some(status) = status {
                        self.tree.mark_reaped();
                        self.finished = true;
                        self.status = Some(status);
                    }
                    Ok(status)
                }
            }
        }
        #[cfg(windows)]
        {
            let status = self
                .child
                .as_mut()
                .expect("managed child still alive")
                .try_wait()?;
            if let Some(status) = status {
                // Job objects are kernel handles, not reusable numeric IDs:
                // terminating after the leader is reaped still kills descendants
                // remaining in the job and matches existing Windows behavior.
                self.tree.terminate();
                self.finished = true;
                self.status = Some(status);
            }
            Ok(status)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let status = self
                .child
                .as_mut()
                .expect("managed child still alive")
                .try_wait()?;
            if let Some(status) = status {
                self.tree.terminate();
                self.finished = true;
                self.status = Some(status);
            }
            Ok(status)
        }
    }

    #[cfg(unix)]
    fn try_reap_after_tree_signal(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self
            .child
            .as_mut()
            .expect("managed child still alive")
            .try_wait()?;
        if let Some(status) = status {
            self.tree.mark_reaped();
            self.finished = true;
            self.status = Some(status);
        }
        Ok(status)
    }

    pub(crate) fn terminate_and_reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        #[cfg(unix)]
        {
            if !self.tree.begin_reap() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "managed child was already reaped",
                ));
            }
            // No phase lock is held across this (potentially blocking) wait;
            // queued cancellation observers see `Reaping` and become no-ops.
            let status = self
                .child
                .as_mut()
                .expect("managed child still alive")
                .wait();
            if let Ok(status) = status {
                self.tree.mark_reaped();
                self.finished = true;
                self.status = Some(status);
            }
            status
        }
        #[cfg(windows)]
        {
            self.tree.terminate();
            let child = self.child.as_mut().expect("managed child still alive");
            let _ = child.kill();
            let status = child.wait();
            if let Ok(status) = status {
                self.finished = true;
                self.status = Some(status);
            }
            status
        }
        #[cfg(not(any(unix, windows)))]
        {
            self.tree.terminate();
            let child = self.child.as_mut().expect("managed child still alive");
            let _ = child.kill();
            let status = child.wait();
            if let Ok(status) = status {
                self.finished = true;
                self.status = Some(status);
            }
            status
        }
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        #[cfg(unix)]
        {
            if self.tree.begin_reap() {
                if let Some(mut child) = self.child.take() {
                    // Lock is released before the wait; late cancellation sees
                    // `Reaping` and cannot signal after this child is reaped.
                    if let Ok(status) = child.wait() {
                        self.tree.mark_reaped();
                        self.status = Some(status);
                    }
                } else {
                    self.tree.mark_reaped();
                }
            } else {
                // Already reaped; never signal or wait on the numeric pid again.
                let _ = self.child.take();
            }
            self.finished = true;
        }
        #[cfg(windows)]
        {
            self.tree.terminate();
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            self.finished = true;
        }
        #[cfg(not(any(unix, windows)))]
        {
            self.tree.terminate();
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            self.finished = true;
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe extern "C" {
    #[link_name = "waitid"]
    fn unix_waitid(idtype: u32, id: u32, infop: *mut UnixSigInfo, options: i32) -> i32;
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[repr(C, align(8))]
struct UnixSigInfo {
    _si_signo: i32,
    _si_errno: i32,
    _si_code: i32,
    _pad: i32,
    si_pid: i32,
    _rest: [u8; 108],
}

#[cfg(all(target_os = "linux", target_pointer_width = "32"))]
#[repr(C)]
struct UnixSigInfo {
    _si_signo: i32,
    _si_errno: i32,
    _si_code: i32,
    si_pid: i32,
    _rest: [u8; 112],
}

#[cfg(all(target_os = "macos", target_pointer_width = "64"))]
#[repr(C)]
struct UnixSigInfo {
    _si_signo: i32,
    _si_errno: i32,
    _si_code: i32,
    si_pid: i32,
    _si_uid: u32,
    _si_status: i32,
    _si_addr: *mut std::ffi::c_void,
    _pad: [usize; 12],
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn waitid_process_exited(pid: u32) -> io::Result<bool> {
    const P_PID: u32 = 1;
    const WNOHANG: i32 = 1;
    const WEXITED: i32 = 4;
    #[cfg(target_os = "linux")]
    const WNOWAIT: i32 = 0x0100_0000;
    #[cfg(target_os = "macos")]
    const WNOWAIT: i32 = 0x0000_0020;

    let pid_i32 = i32::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    loop {
        let mut info = std::mem::MaybeUninit::<UnixSigInfo>::zeroed();
        let result =
            unsafe { unix_waitid(P_PID, pid, info.as_mut_ptr(), WEXITED | WNOHANG | WNOWAIT) };
        if result == 0 {
            let info = unsafe { info.assume_init() };
            return Ok(info.si_pid == pid_i32);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn unix_process_exited(pid: u32) -> io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        match waitid_process_exited(pid) {
            Ok(exited) => Ok(exited),
            Err(err) => {
                #[cfg(target_os = "linux")]
                if let Ok(exited) = linux_process_exited(pid) {
                    return Ok(exited);
                }
                Err(err)
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "non-reaping process observation is unavailable",
        ))
    }
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn syscall(number: std::ffi::c_long, ...) -> std::ffi::c_long;
}

#[cfg(target_os = "linux")]
const LINUX_SYS_PIDFD_SEND_SIGNAL: std::ffi::c_long = 424;
#[cfg(target_os = "linux")]
const LINUX_SYS_PIDFD_OPEN: std::ffi::c_long = 434;
#[cfg(target_os = "linux")]
const LINUX_MAX_TRACKED_DESCENDANTS: usize = 4096;

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct LinuxDescendant {
    pid: u32,
    start_time: u64,
    pidfd: OwnedFd,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct LinuxDescendantLedger {
    root_start_time: Option<u64>,
    // Holding a pidfd pins the numeric PID so /proc lookups cannot be
    // redirected to an unrelated recycled process while we scan or signal.
    root_pidfd: Option<OwnedFd>,
    descendants: Vec<LinuxDescendant>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct ProcStat {
    state: char,
    ppid: u32,
    start_time: u64,
}

#[cfg(target_os = "linux")]
fn read_proc_stat(pid: u32) -> Option<ProcStat> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    for _ in 0..17 {
        fields.next()?;
    }
    let start_time = fields.next()?.parse::<u64>().ok()?;
    Some(ProcStat {
        state,
        ppid,
        start_time,
    })
}

#[cfg(target_os = "linux")]
fn proc_children(pid: u32) -> Vec<u32> {
    let mut children = Vec::new();
    let Ok(threads) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return children;
    };
    for thread in threads.flatten() {
        let Ok(text) = fs::read_to_string(thread.path().join("children")) else {
            continue;
        };
        for token in text.split_whitespace() {
            if let Ok(child) = token.parse::<u32>() {
                children.push(child);
            }
        }
    }
    children
}

#[cfg(target_os = "linux")]
fn linux_pidfd_open(pid: i32) -> io::Result<OwnedFd> {
    let fd = unsafe { syscall(LINUX_SYS_PIDFD_OPEN, pid, 0i32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = i32::try_from(fd)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid pidfd"))?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn linux_pidfd_kill(pidfd: &OwnedFd) {
    unsafe {
        syscall(
            LINUX_SYS_PIDFD_SEND_SIGNAL,
            pidfd.as_raw_fd(),
            9i32,
            std::ptr::null::<std::ffi::c_void>(),
            0i32,
        );
    }
}

#[cfg(target_os = "linux")]
fn linux_root_scope(pid: u32) -> LinuxDescendantLedger {
    let Some(start_time) = read_proc_stat(pid).map(|stat| stat.start_time) else {
        return LinuxDescendantLedger::default();
    };
    let Ok(pid_i32) = i32::try_from(pid) else {
        return LinuxDescendantLedger::default();
    };
    let Ok(root_pidfd) = linux_pidfd_open(pid_i32) else {
        return LinuxDescendantLedger::default();
    };
    // Re-read after pinning so the recorded identity belongs to the pinned PID.
    let Some(pinned_start) = read_proc_stat(pid).map(|stat| stat.start_time) else {
        return LinuxDescendantLedger::default();
    };
    if pinned_start != start_time {
        return LinuxDescendantLedger::default();
    }
    LinuxDescendantLedger {
        root_start_time: Some(start_time),
        root_pidfd: Some(root_pidfd),
        descendants: Vec::new(),
    }
}

#[cfg(target_os = "linux")]
fn linux_track_descendants(root_pid: u32, ledger: &Mutex<LinuxDescendantLedger>) {
    let (root_start_time, known) = {
        let ledger = ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(root_start_time) = ledger.root_start_time else {
            return;
        };
        if ledger.root_pidfd.is_none() {
            return;
        }
        let known: Vec<(u32, u64)> = ledger
            .descendants
            .iter()
            .map(|descendant| (descendant.pid, descendant.start_time))
            .collect();
        (root_start_time, known)
    };
    let Some(root_stat) = read_proc_stat(root_pid) else {
        return;
    };
    if root_stat.start_time != root_start_time {
        return;
    }

    let mut candidates: Vec<LinuxDescendant> = Vec::new();
    let mut frontier: Vec<(u32, u64)> = vec![(root_pid, root_start_time)];
    let mut visited: Vec<u32> = vec![root_pid];
    while let Some((parent_pid, parent_start_time)) = frontier.pop() {
        let Some(parent_stat) = read_proc_stat(parent_pid) else {
            continue;
        };
        if parent_stat.start_time != parent_start_time {
            continue;
        }
        for child_pid in proc_children(parent_pid) {
            if visited.contains(&child_pid) {
                continue;
            }
            visited.push(child_pid);
            let Ok(child_i32) = i32::try_from(child_pid) else {
                continue;
            };
            let Ok(pidfd) = linux_pidfd_open(child_i32) else {
                continue;
            };
            let Some(child_stat) = read_proc_stat(child_pid) else {
                continue;
            };
            // The pidfd pins this exact process. Requiring its parent to be
            // the already-verified owned process proves ownership even if a
            // PID was recycled between reading the children file and opening
            // the pidfd.
            if child_stat.ppid != parent_pid || matches!(child_stat.state, 'Z' | 'X' | 'x') {
                continue;
            }
            let already_known = known
                .iter()
                .any(|&(pid, start)| pid == child_pid && start == child_stat.start_time);
            if !already_known
                && !candidates.iter().any(|candidate| {
                    candidate.pid == child_pid && candidate.start_time == child_stat.start_time
                })
            {
                candidates.push(LinuxDescendant {
                    pid: child_pid,
                    start_time: child_stat.start_time,
                    pidfd,
                });
            }
            frontier.push((child_pid, child_stat.start_time));
        }
    }

    if candidates.is_empty() {
        return;
    }
    let mut ledger = ledger
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for candidate in candidates {
        if ledger.descendants.len() >= LINUX_MAX_TRACKED_DESCENDANTS {
            break;
        }
        if !ledger.descendants.iter().any(|tracked| {
            tracked.pid == candidate.pid && tracked.start_time == candidate.start_time
        }) {
            ledger.descendants.push(candidate);
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_signal_descendants(ledger: &Mutex<LinuxDescendantLedger>) {
    let ledger = ledger
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for descendant in &ledger.descendants {
        linux_pidfd_kill(&descendant.pidfd);
    }
}

#[cfg(target_os = "linux")]
fn linux_process_exited(pid: u32) -> io::Result<bool> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let after_name = stat
        .rfind(')')
        .and_then(|index| stat.get(index + 1..))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed process stat"))?;
    let state = after_name
        .split_whitespace()
        .next()
        .and_then(|field| field.chars().next())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process state"))?;
    Ok(matches!(state, 'Z' | 'X' | 'x'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::tempdir;

    fn write_executable(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write fake executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).unwrap();
        }
        path
    }

    #[test]
    fn cli_override_wins_and_must_be_absolute_executable() {
        let tmp = tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let override_cli = write_executable(&bin, "custom-pi");
        let path_cli = write_executable(&bin, "pi");
        let path_env = env::join_paths([&bin]).unwrap();

        let resolved = resolve_cli_with(
            Platform::Unix,
            PI_CLI_ENV,
            Some(&override_cli),
            "pi",
            Some(path_env.as_os_str()),
            None,
            &FallbackEnv::default(),
        )
        .unwrap();
        assert_eq!(resolved, override_cli);

        let relative = Path::new("custom-pi");
        let err = resolve_cli_with(
            Platform::Unix,
            PI_CLI_ENV,
            Some(relative),
            "pi",
            Some(path_env.as_os_str()),
            None,
            &FallbackEnv::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains(PI_CLI_ENV));
        assert!(format!("{err:#}").contains("absolute"));

        let missing = tmp.path().join("missing");
        let err = resolve_cli_with(
            Platform::Unix,
            PI_CLI_ENV,
            Some(&missing),
            "pi",
            Some(path_env.as_os_str()),
            None,
            &FallbackEnv::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("not an executable file"));

        let resolved = resolve_cli_with(
            Platform::Unix,
            PI_CLI_ENV,
            None,
            "pi",
            Some(path_env.as_os_str()),
            None,
            &FallbackEnv::default(),
        )
        .unwrap();
        assert_eq!(resolved, path_cli);
    }

    #[test]
    fn path_resolution_ignores_empty_and_relative_entries() {
        let tmp = tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let unique = "aero-test-only-cli-7f3a";
        write_executable(&bin, unique);
        let mut path_list = vec![OsString::from("")];
        let cwd_relative = tmp.path().join("relative-bin");
        fs::create_dir(&cwd_relative).unwrap();
        write_executable(&cwd_relative, unique);
        // Construct a relative entry without relying on process cwd.
        let relative_entry = cwd_relative
            .strip_prefix(tmp.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        path_list.push(OsString::from(relative_entry));
        path_list.push(OsString::from("."));
        let path_env = env::join_paths(&path_list).unwrap();
        let err = resolve_cli_with(
            Platform::Unix,
            PI_CLI_ENV,
            None,
            unique,
            Some(path_env.as_os_str()),
            None,
            &FallbackEnv::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("was not found"));

        let path_env = env::join_paths([&bin]).unwrap();
        let found = resolve_cli_with(
            Platform::Unix,
            PI_CLI_ENV,
            None,
            unique,
            Some(path_env.as_os_str()),
            None,
            &FallbackEnv::default(),
        )
        .unwrap();
        assert_eq!(found, bin.join(unique));
    }

    #[test]
    fn windows_resolution_only_accepts_exe_cmd_and_bat() {
        assert_eq!(
            candidate_names(Platform::Windows, "pi"),
            vec!["pi.exe", "pi.cmd", "pi.bat"]
        );
        assert_eq!(candidate_names(Platform::Windows, "pi.cmd"), vec!["pi.cmd"]);
        assert!(candidate_names(Platform::Windows, "pi.ps1").is_empty());

        let tmp = tempdir().unwrap();
        let bin = tmp.path().join("npm-global");
        fs::create_dir(&bin).unwrap();
        write_executable(&bin, "pi.ps1");
        write_executable(&bin, "pi.cmd");
        let path_env = env::join_paths([&bin]).unwrap();
        let resolved = resolve_cli_with(
            Platform::Windows,
            PI_CLI_ENV,
            None,
            "pi",
            Some(path_env.as_os_str()),
            None,
            &FallbackEnv::default(),
        )
        .unwrap();
        assert_eq!(resolved, bin.join("pi.cmd"));

        let ps1 = bin.join("pi.ps1");
        let err = resolve_cli_with(
            Platform::Windows,
            PI_CLI_ENV,
            Some(&ps1),
            "pi",
            Some(path_env.as_os_str()),
            None,
            &FallbackEnv::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains(".exe, .cmd, or .bat"));

        // Windows-style explicit override without extension resolves .exe/.cmd/.bat.
        let bare = tmp.path().join("override-pi");
        write_executable(&bin, "override-pi.exe");
        fs::copy(bin.join("override-pi.exe"), bare.with_extension("exe")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                bare.with_extension("exe"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let resolved = resolve_cli_with(
            Platform::Windows,
            PI_CLI_ENV,
            Some(&bare),
            "pi",
            None,
            None,
            &FallbackEnv::default(),
        )
        .unwrap();
        assert_eq!(resolved, bare.with_extension("exe"));
    }

    #[test]
    fn macos_resolution_and_child_path_include_homebrew_and_js_managers() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let npm_bin = home.join(".npm-global/bin");
        let nvm_bin = home.join(".nvm/versions/node/v22.1.0/bin");
        let bun_bin = home.join(".bun/bin");
        for dir in [&npm_bin, &nvm_bin, &bun_bin] {
            fs::create_dir_all(dir).unwrap();
        }
        let pi_name = "aero-fake-pi-cli";
        let pi = write_executable(&npm_bin, pi_name);
        let node_cli = write_executable(&nvm_bin, "aero-fake-node-cli");
        let bun_cli = write_executable(&bun_bin, "aero-fake-bun-cli");

        let fallback_env = FallbackEnv::default();
        // Use real absolute temp directories as pre-existing PATH entries so
        // the test's delimiter semantics match the host OS as well as macOS.
        let existing_first = tmp.path().join("existing-bin");
        let existing_second = tmp.path().join("existing-sbin");
        fs::create_dir_all(&existing_first).unwrap();
        fs::create_dir_all(&existing_second).unwrap();
        let path_env = env::join_paths([&existing_first, &existing_second]).unwrap();
        let path_env = path_env.as_os_str();
        let resolved = resolve_cli_with(
            Platform::Macos,
            PI_CLI_ENV,
            None,
            pi_name,
            Some(path_env),
            Some(&home),
            &fallback_env,
        )
        .unwrap();
        assert_eq!(resolved, pi);

        let resolved = resolve_cli_with(
            Platform::Macos,
            PI_CLI_ENV,
            None,
            "aero-fake-node-cli",
            Some(path_env),
            Some(&home),
            &fallback_env,
        )
        .unwrap();
        assert_eq!(resolved, node_cli);

        let resolved = resolve_cli_with(
            Platform::Macos,
            PI_CLI_ENV,
            None,
            "aero-fake-bun-cli",
            Some(path_env),
            Some(&home),
            &fallback_env,
        )
        .unwrap();
        assert_eq!(resolved, bun_cli);

        let dirs = fallback_dirs(Platform::Macos, Some(&home), &fallback_env);
        for expected in [
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
            home.join(".volta/bin"),
            home.join(".local/share/pnpm"),
            home.join(".asdf/shims"),
            nvm_bin.clone(),
        ] {
            assert!(
                dirs.contains(&expected),
                "missing {} in {dirs:?}",
                expected.display()
            );
        }

        let child_path =
            augmented_child_path(Platform::Macos, Some(path_env), Some(&home), &fallback_env);
        let entries: Vec<PathBuf> = env::split_paths(&child_path).collect();
        assert_eq!(entries[0], existing_first);
        assert_eq!(entries[1], existing_second);
        for expected in [npm_bin.clone(), bun_bin.clone(), nvm_bin.clone()] {
            assert!(
                entries.contains(&expected),
                "missing existing {} in child PATH {entries:?}",
                expected.display()
            );
        }
        // Fallback directories that do not exist are not added to child PATH.
        for expected in [home.join(".volta/bin"), home.join(".local/share/pnpm")] {
            assert!(
                !entries.contains(&expected),
                "unexpected nonexistent {} in child PATH {entries:?}",
                expected.display()
            );
        }
        let homebrew_bin = PathBuf::from("/opt/homebrew/bin");
        assert_eq!(
            entries.contains(&homebrew_bin),
            homebrew_bin.is_dir(),
            "homebrew child PATH entry should track directory existence: {entries:?}"
        );
        // Existing entries are not duplicated when appended.
        let homebrew_entry = PathBuf::from("/opt/homebrew/bin");
        let homebrew_existing = env::join_paths([&homebrew_entry, &existing_first]).unwrap();
        let homebrew_present = augmented_child_path(
            Platform::Macos,
            Some(homebrew_existing.as_os_str()),
            Some(&home),
            &fallback_env,
        );
        let homebrew_entries: Vec<PathBuf> = env::split_paths(&homebrew_present).collect();
        assert_eq!(
            homebrew_entries
                .iter()
                .filter(|entry| **entry == homebrew_entry)
                .count(),
            1
        );
    }

    #[test]
    fn child_path_sanitizes_relative_and_empty_entries_preserving_order() {
        let tmp = tempdir().unwrap();
        let first = tmp.path().join("first-bin");
        let second = tmp.path().join("second-bin");
        let path_list = vec![
            OsString::from(""),
            OsString::from("relative-bin"),
            first.clone().into_os_string(),
            OsString::from("."),
            OsString::from(""),
            second.clone().into_os_string(),
            OsString::from("relative-bin"),
            first.clone().into_os_string(),
        ];
        let current = env::join_paths(&path_list).unwrap();
        let sanitized = sanitized_child_path(Platform::Unix, Some(current.as_os_str()));
        let entries: Vec<PathBuf> = env::split_paths(&sanitized).collect();
        assert_eq!(entries, vec![first.clone(), second.clone()]);

        let augmented = augmented_child_path_for_program(
            Platform::Unix,
            Some(current.as_os_str()),
            None,
            &FallbackEnv::default(),
            None,
        );
        let entries: Vec<PathBuf> = env::split_paths(&augmented).collect();
        assert_eq!(&entries[..2], &[first, second]);
        assert!(
            entries.iter().all(|entry| entry.is_absolute()),
            "{entries:?}"
        );
        assert!(
            entries.iter().all(|entry| !entry.as_os_str().is_empty()),
            "{entries:?}"
        );
    }

    #[test]
    fn sparse_child_path_includes_resolved_executable_and_sorts_node_versions_numerically() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let versions = ["v9.0.0", "v22.1.0", "v22.2.0", "v22.10.0"];
        for version in versions {
            fs::create_dir_all(home.join(".nvm/versions/node").join(version).join("bin")).unwrap();
        }
        let direct = node_version_bin_dirs(&home.join(".nvm/versions/node"));
        let expected_names = ["v22.10.0", "v22.2.0", "v22.1.0", "v9.0.0"];
        let actual_names: Vec<&str> = direct
            .iter()
            .map(|path| {
                path.parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(actual_names, expected_names);

        let resolved_dir = tmp.path().join("custom-npm/bin");
        fs::create_dir_all(&resolved_dir).unwrap();
        let program = resolved_dir.join("pi");
        let sparse = env::join_paths([Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        let augmented = augmented_child_path_for_program(
            Platform::Unix,
            Some(sparse.as_os_str()),
            Some(&home),
            &FallbackEnv::default(),
            Some(&program),
        );
        let entries: Vec<PathBuf> = env::split_paths(&augmented).collect();
        assert_eq!(entries[0], PathBuf::from("/usr/bin"));
        assert_eq!(entries[1], PathBuf::from("/bin"));
        assert_eq!(entries[2], resolved_dir);
        let nvm_entries: Vec<PathBuf> = entries
            .iter()
            .filter(|entry| entry.starts_with(home.join(".nvm/versions/node")))
            .cloned()
            .collect();
        let expected_nvm: Vec<PathBuf> = expected_names
            .iter()
            .map(|version| home.join(".nvm/versions/node").join(version).join("bin"))
            .collect();
        assert_eq!(nvm_entries, expected_nvm);
    }

    #[test]
    fn inherited_path_already_containing_resolved_program_is_not_fallback_augmented() {
        let tmp = tempdir().unwrap();
        let bin = tmp.path().join("isolated-bin");
        let home = tmp.path().join("home");
        fs::create_dir_all(&bin).unwrap();
        let program = write_executable(&bin, "pi");
        // Even existing HOME fallback dirs must not be appended when the
        // resolved executable already lives on the inherited absolute PATH.
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let current = env::join_paths([
            bin.as_os_str(),
            OsStr::new(""),
            OsStr::new("."),
            OsStr::new("relative-bin"),
        ])
        .unwrap();
        let augmented = augmented_child_path_for_program(
            Platform::Unix,
            Some(current.as_os_str()),
            Some(&home),
            &FallbackEnv::default(),
            Some(&program),
        );
        let expected = env::join_paths([bin.as_os_str()]).unwrap();
        assert_eq!(augmented, expected);
    }

    #[test]
    fn augmented_child_path_omits_nonexistent_fallback_dirs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let existing_home_bin = home.join(".local/bin");
        let missing_home_bin = home.join(".volta/bin");
        fs::create_dir_all(&existing_home_bin).unwrap();
        fs::create_dir_all(home.join(".npm-global/bin")).unwrap();
        let current_dir = tmp.path().join("current");
        fs::create_dir_all(&current_dir).unwrap();
        let current = env::join_paths([current_dir.as_os_str()]).unwrap();
        let augmented = augmented_child_path_for_program(
            Platform::Unix,
            Some(current.as_os_str()),
            Some(&home),
            &FallbackEnv::default(),
            None,
        );
        let entries: Vec<PathBuf> = env::split_paths(&augmented).collect();
        assert_eq!(entries[0], current_dir);
        assert!(entries.contains(&existing_home_bin), "{entries:?}");
        assert!(
            entries.contains(&home.join(".npm-global/bin")),
            "{entries:?}"
        );
        assert!(!entries.contains(&missing_home_bin), "{entries:?}");
        assert!(
            !entries.contains(&home.join(".nix-profile/bin")),
            "{entries:?}"
        );
    }

    #[test]
    fn explicit_isolated_command_path_is_preserved_without_fallback_augmentation() {
        let tmp = tempdir().unwrap();
        let isolated_a = tmp.path().join("isolated-a");
        let isolated_b = tmp.path().join("isolated-b");
        let explicit = env::join_paths([
            isolated_a.as_os_str(),
            OsStr::new("."),
            OsStr::new("relative"),
            OsStr::new(""),
            isolated_b.as_os_str(),
        ])
        .unwrap();
        let expected = env::join_paths([isolated_a.as_os_str(), isolated_b.as_os_str()]).unwrap();
        let mut command = Command::new("fake-cli");
        command.env("PATH", &explicit);
        augment_child_command_path(&mut command);
        let applied = command
            .get_envs()
            .find_map(|(key, value)| {
                if key == "PATH" {
                    value.map(OsStr::to_os_string)
                } else {
                    None
                }
            })
            .expect("explicit PATH should remain set");
        assert_eq!(applied, expected);
        let entries: Vec<PathBuf> = env::split_paths(&applied).collect();
        assert_eq!(entries, vec![isolated_a, isolated_b]);
    }

    #[test]
    fn windows_fallback_dirs_cover_npm_and_node_locations() {
        let tmp = tempdir().unwrap();
        let appdata = tmp.path().join("Roaming");
        let local = tmp.path().join("Local");
        let program_files = tmp.path().join("Program Files");
        let npm_bin = appdata.join("npm");
        fs::create_dir_all(&npm_bin).unwrap();
        let pi_cmd = write_executable(&npm_bin, "pi.cmd");
        let env_ctx = FallbackEnv {
            appdata: Some(appdata.clone()),
            local_appdata: Some(local.clone()),
            program_files: Some(program_files.clone()),
            nvm_symlink: None,
            nvm_home: None,
        };
        let resolved = resolve_cli_with(
            Platform::Windows,
            PI_CLI_ENV,
            None,
            "pi",
            Some(OsStr::new("")),
            None,
            &env_ctx,
        )
        .unwrap();
        assert_eq!(resolved, pi_cmd);
        let dirs = fallback_dirs(Platform::Windows, None, &env_ctx);
        for expected in [
            npm_bin,
            local.join("pnpm"),
            local.join("Volta/bin"),
            program_files.join("nodejs"),
        ] {
            assert!(dirs.contains(&expected), "missing {}", expected.display());
        }
    }

    #[test]
    fn windows_batch_arguments_are_quoted_and_reject_unsafe_input() {
        let program = Path::new(r"C:\Users\Test User\AppData\Roaming\npm\pi.cmd");
        let error = build_batch_invocation_line(
            program,
            &[
                OsString::from("--model"),
                OsString::from("a&b|c"),
                OsString::from("approval_policy=\"never\""),
                OsString::from("100% done"),
            ],
        )
        .unwrap_err();
        assert!(error.contains('%'), "{error}");

        let line = build_batch_invocation_line(
            program,
            &[
                OsString::from("--model"),
                OsString::from("a&b|c"),
                OsString::from("approval_policy=\"never\""),
                OsString::from("hello world"),
                OsString::from("x^y"),
                OsString::from("trailing\\"),
                OsString::from(""),
            ],
        )
        .unwrap();
        assert_eq!(
            line,
            r#""C:\Users\Test User\AppData\Roaming\npm\pi.cmd" --model "a&b|c" "approval_policy=""never""" "hello world" "x^y" "trailing\\" """#
        );
        // Carets are never used as cmd escape characters: quoting must work
        // unchanged for `%*` shims and `"%~1"` positional wrappers.
        assert!(line.contains(r#""x^y""#), "{line}");

        for bad in ["a\nb", "a\rb", "a\0b", "a\tb"] {
            let error = build_batch_invocation_line(program, &[OsString::from(bad)]).unwrap_err();
            assert!(error.contains("control character"), "{error}");
        }
        let percent_error =
            build_batch_invocation_line(program, &[OsString::from("%PATH%")]).unwrap_err();
        assert!(percent_error.contains('%'), "{percent_error}");
        let bad_quoted = Path::new("C:\\bad\"name.cmd");
        assert!(build_batch_invocation_line(bad_quoted, &[]).is_err());
    }

    #[test]
    fn command_with_args_rejects_nul_without_shell_concatenation() {
        let error = command_with_args(Path::new("fake-cli"), ["bad\0arg"]).unwrap_err();
        assert!(format!("{error:#}").contains("NUL"));
        let command =
            command_with_args(Path::new("fake-cli"), ["--model", "a b; rm -rf /"]).unwrap();
        assert_eq!(command.get_program(), "fake-cli");
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["--model", "a b; rm -rf /"]);
    }

    #[test]
    fn windows_path_keys_normalize_case_and_separators() {
        assert_eq!(
            normalized_path_key(Platform::Windows, Path::new(r"C:\Tools\Bin")),
            normalized_path_key(Platform::Windows, Path::new("c:/tools/bin/"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_path_keys_preserve_literal_backslash_and_non_utf8_paths() {
        use std::os::unix::ffi::OsStringExt;

        let backslash = Path::new(r"/tmp/a\b");
        let slash = Path::new("/tmp/a/b");
        assert_ne!(
            normalized_path_key(Platform::Unix, backslash),
            normalized_path_key(Platform::Unix, slash)
        );
        assert_eq!(
            normalized_path_key(Platform::Unix, Path::new("/tmp/a/")),
            normalized_path_key(Platform::Unix, Path::new("/tmp/a"))
        );
        let joined = env::join_paths([backslash, slash]).unwrap();
        let sanitized = sanitized_child_path(Platform::Unix, Some(joined.as_os_str()));
        let entries: Vec<PathBuf> = env::split_paths(&sanitized).collect();
        assert_eq!(entries, vec![backslash.to_path_buf(), slash.to_path_buf()]);

        let first = PathBuf::from(OsString::from_vec(b"/tmp/a\xff".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"/tmp/a\xfe".to_vec()));
        assert_eq!(first.to_string_lossy(), second.to_string_lossy());
        assert_ne!(
            normalized_path_key(Platform::Unix, &first),
            normalized_path_key(Platform::Unix, &second)
        );
        let joined = env::join_paths([first.as_os_str(), second.as_os_str()]).unwrap();
        let sanitized = sanitized_child_path(Platform::Unix, Some(joined.as_os_str()));
        let entries: Vec<PathBuf> = env::split_paths(&sanitized).collect();
        assert_eq!(entries, vec![first, second]);
    }
}

#[cfg(all(test, unix))]
mod unix_process_tree_tests {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn non_reaping_observation_sees_exit_but_leaves_child_waitable() {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("sleep 0.2; exit 0")
            .spawn()
            .expect("spawn observation child");
        assert!(
            !unix_process_exited(child.id()).expect("observe running child"),
            "running child reported exited"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while !unix_process_exited(child.id()).expect("observe exiting child") {
            assert!(Instant::now() < deadline, "child exit not observed");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            unix_process_exited(child.id()).expect("observe zombie"),
            "exited child must remain observable before reaping"
        );
        let status = child
            .try_wait()
            .expect("try_wait after observation")
            .expect("WNOWAIT observation must not reap the child");
        assert!(status.success());
    }

    #[test]
    fn natural_leader_exit_kills_remaining_group_before_reaping() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("descendant-survived");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("(sleep 0.7; printf alive > \"$1\") & printf 'leader-done\\n'; exit 0")
            .arg("sh")
            .arg(&marker)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = ManagedChild::spawn(command).expect("spawn tree");
        let started = Instant::now();
        let status = loop {
            match child.poll_exit().expect("poll tree exit") {
                Some(status) => break status,
                None => {
                    assert!(
                        started.elapsed() < Duration::from_secs(3),
                        "natural leader exit was not observed"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };
        assert!(status.success(), "leader exit status: {status:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "natural exit cleanup took too long: {:?}",
            started.elapsed()
        );
        let drop_started = Instant::now();
        drop(child);
        assert!(
            drop_started.elapsed() < Duration::from_millis(500),
            "dropping a naturally exited tree blocked: {:?}",
            drop_started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(800));
        assert!(
            !marker.exists(),
            "background descendant survived natural leader exit"
        );
    }

    #[test]
    fn late_terminate_after_reaping_is_inert() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("exit 0");
        let mut child = ManagedChild::spawn(command).expect("spawn tree");
        let tree = child.tree().clone();
        let deadline = Instant::now() + Duration::from_secs(3);
        while child.poll_exit().expect("poll exit").is_none() {
            assert!(Instant::now() < deadline, "child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        let attempts = tree.signal_attempts();
        for _ in 0..16 {
            tree.terminate();
        }
        assert_eq!(
            tree.signal_attempts(),
            attempts,
            "a queued ProcessTree clone signalled after its group was reaped"
        );
        let started = Instant::now();
        drop(child);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "drop after reap blocked: {:?}",
            started.elapsed()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn natural_leader_exit_kills_detached_setsid_descendant() {
        let dir = tempdir().expect("tempdir");
        let marker = dir.path().join("detached-survived");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(
                r#"(setsid sh -c 'sleep 0.6; printf alive > "$1"; sleep 2' sh "$1" &) & sleep 0.1"#,
            )
            .arg("sh")
            .arg(&marker)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = ManagedChild::spawn(command).expect("spawn tree");
        let started = Instant::now();
        let status = loop {
            match child.poll_exit().expect("poll tree exit") {
                Some(status) => break status,
                None => {
                    assert!(
                        started.elapsed() < Duration::from_secs(3),
                        "leader exit was not observed"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };
        assert!(status.success(), "leader exit status: {status:?}");
        drop(child);
        std::thread::sleep(Duration::from_millis(800));
        assert!(
            !marker.exists(),
            "setsid descendant survived natural leader exit"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    const RECORD_ENV: &str = "AERO_WINDOWS_BATCH_ARGV_RECORD";
    const IMMEDIATE_PARENT_ENV: &str = "AERO_WINDOWS_IMMEDIATE_PARENT_MARKER";
    const IMMEDIATE_PARENT_DONE_ENV: &str = "AERO_WINDOWS_IMMEDIATE_PARENT_DONE";
    const IMMEDIATE_CHILD_ENV: &str = "AERO_WINDOWS_IMMEDIATE_CHILD_MARKER";
    const IMMEDIATE_CHILD_MODE_ENV: &str = "AERO_WINDOWS_IMMEDIATE_CHILD_MODE";

    fn wait_for(path: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if path.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        path.exists()
    }

    /// Child-process mode used by the Windows batch-shim exact-argv fixtures:
    /// write every argument after `--` to the file named by [`RECORD_ENV`].
    /// Normal test runs do not set that variable and return immediately.
    /// Child-process modes for the Windows job-object launch tests.
    #[test]
    fn immediate_spawn_helper() {
        if env::var_os(IMMEDIATE_CHILD_MODE_ENV).is_some() {
            let marker = PathBuf::from(
                env::var_os(IMMEDIATE_CHILD_ENV).expect("immediate child marker env"),
            );
            std::thread::sleep(Duration::from_millis(400));
            fs::write(marker, b"survived").expect("write immediate child marker");
            return;
        }
        let Some(marker) = env::var_os(IMMEDIATE_PARENT_ENV) else {
            return;
        };
        let marker = PathBuf::from(marker);
        let done = PathBuf::from(
            env::var_os(IMMEDIATE_PARENT_DONE_ENV).expect("immediate parent done env"),
        );
        let exe = env::current_exe().expect("current test executable");
        let mut command = Command::new(exe);
        command
            .arg("immediate_spawn_helper")
            .arg("--exact")
            .arg("--nocapture")
            .env(IMMEDIATE_CHILD_MODE_ENV, "1")
            .env(IMMEDIATE_CHILD_ENV, &marker);
        let child = command.spawn().expect("spawn immediate descendant");
        // Deliberately do not wait for the child: the parent exits immediately
        // after launching it, which used to race Windows job assignment.
        drop(child);
        fs::write(&done, b"spawned").expect("write parent done marker");
    }

    #[test]
    fn immediate_descendant_spawn_is_contained_before_parent_runs() {
        let dir = tempdir().unwrap();
        let survived = dir.path().join("survived.txt");
        let parent_done = dir.path().join("spawned.txt");
        let exe = env::current_exe().unwrap();
        let mut command = Command::new(exe);
        command
            .arg("immediate_spawn_helper")
            .arg("--exact")
            .arg("--nocapture")
            .env(IMMEDIATE_PARENT_ENV, &survived)
            .env(IMMEDIATE_PARENT_DONE_ENV, &parent_done)
            .current_dir(dir.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = ManagedChild::spawn(command).unwrap();
        let status = loop {
            match child.poll_exit().unwrap() {
                Some(status) => break status,
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        };
        assert!(status.success(), "helper parent failed: {status:?}");
        assert!(
            parent_done.exists(),
            "helper parent never spawned its child"
        );
        std::thread::sleep(Duration::from_millis(800));
        assert!(
            !survived.exists(),
            "immediately-spawned descendant escaped the Windows job object"
        );
    }

    #[test]
    fn managed_child_launch_and_cleanup_closes_handles() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

        fn handle_count() -> u32 {
            let mut count = 0u32;
            let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
            assert_ne!(
                ok,
                0,
                "GetProcessHandleCount failed: {}",
                io::Error::last_os_error()
            );
            count
        }

        let exe = env::current_exe().unwrap();
        let run_once = |terminate: bool| {
            let mut command = Command::new(&exe);
            command
                .arg("argv_recorder_helper")
                .arg("--exact")
                .arg("--nocapture")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let mut child = ManagedChild::spawn(command).unwrap();
            if terminate {
                let _ = child.terminate_and_reap().unwrap();
            } else {
                drop(child);
            }
        };

        // Warm up once so one-time runtime handles are not counted as leaks.
        run_once(true);
        let baseline = handle_count();
        for index in 0..20 {
            run_once(index % 2 == 0);
        }
        let after = handle_count();
        assert!(
            after <= baseline + 16,
            "ManagedChild leaked handles: baseline {baseline}, after {after}"
        );
    }

    #[test]
    fn argv_recorder_helper() {
        let Some(output) = env::var_os(RECORD_ENV) else {
            return;
        };
        let mut after_separator = false;
        let mut encoded = Vec::new();
        for arg in env::args_os() {
            if !after_separator {
                if arg.to_str() == Some("--") {
                    after_separator = true;
                }
                continue;
            }
            let text = arg.to_string_lossy();
            let bytes = text.as_bytes();
            encoded.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            encoded.extend_from_slice(bytes);
        }
        fs::write(output, encoded).expect("write recorded argv");
    }

    fn decode_recorded_args(mut bytes: &[u8]) -> Vec<String> {
        let mut args = Vec::new();
        while !bytes.is_empty() {
            let length = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
            bytes = &bytes[4..];
            args.push(String::from_utf8(bytes[..length].to_vec()).unwrap());
            bytes = &bytes[length..];
        }
        args
    }

    fn assert_batch_wrapper_preserves_exact_argv(wrapper: &str) {
        let dir = tempdir().unwrap();
        let shim_dir = dir.path().join("dir with space");
        fs::create_dir_all(&shim_dir).unwrap();
        let exe = env::current_exe().unwrap();
        let exe_text = exe.to_str().expect("test executable path is Unicode");
        let shim = shim_dir.join("fake shim.cmd");
        let output = dir.path().join("argv.bin");
        let args = [
            "--config",
            "approval_policy=\"never\"",
            "project_doc_fallback_filenames=[]",
            "hello world",
            "a&b|c",
            "meta<>&|^!;()[]*?",
            "x & echo injected > injected.txt",
            "trailing\\",
            "",
        ];
        let invocation = match wrapper {
            "npm" => format!(
                "@echo off\r\nsetlocal DisableDelayedExpansion\r\n\"{exe_text}\" argv_recorder_helper --nocapture -- %*\r\n"
            ),
            "positional" => format!(
                "@echo off\r\nsetlocal DisableDelayedExpansion\r\n\"{exe_text}\" argv_recorder_helper --nocapture -- \"%~1\" \"%~2\" \"%~3\" \"%~4\" \"%~5\" \"%~6\" \"%~7\" \"%~8\" \"%~9\"\r\n"
            ),
            other => panic!("unknown batch wrapper fixture {other}"),
        };
        fs::write(&shim, invocation).unwrap();

        let mut command =
            command_with_args(&shim, args.iter().map(|arg| OsString::from(*arg))).unwrap();
        command.current_dir(&shim_dir);
        command.env(RECORD_ENV, &output);
        command.stdout(std::process::Stdio::null());
        command.stderr(std::process::Stdio::null());
        let status = command.status().unwrap();
        assert!(
            status.success(),
            "{wrapper} batch wrapper failed: {status:?}"
        );
        assert!(
            !shim_dir.join("injected.txt").exists() && !dir.path().join("injected.txt").exists(),
            "batch argument injected shell syntax and ran a command"
        );

        let recorded = decode_recorded_args(&fs::read(&output).unwrap());
        let expected: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        assert_eq!(recorded, expected, "{wrapper} wrapper mangled exact argv");
    }

    #[test]
    fn windows_batch_wrappers_preserve_exact_argv() {
        assert_batch_wrapper_preserves_exact_argv("npm");
        assert_batch_wrapper_preserves_exact_argv("positional");
    }

    #[test]
    fn cmd_shim_arguments_are_quoted_and_cannot_inject_commands() {
        let dir = tempdir().unwrap();
        let shim = dir.path().join("fake shim.cmd");
        let output_file = dir.path().join("args.txt");
        let injected = dir.path().join("injected.txt");
        fs::write(
            &shim,
            format!(
                "@echo off\r\nsetlocal DisableDelayedExpansion\r\n>\"{}\" echo %*\r\n",
                output_file.display()
            ),
        )
        .unwrap();
        let payload = format!("x & echo pwn > \"{}\"", injected.display());
        let mut command = command_with_args(
            &shim,
            [
                OsString::from("--model"),
                OsString::from("a&b|c"),
                OsString::from("approval_policy=\"never\""),
                OsString::from(payload.as_str()),
            ],
        )
        .unwrap();
        command.current_dir(dir.path());
        let status = command.status().unwrap();
        assert!(status.success(), "batch shim failed: {status:?}");
        assert!(
            !injected.exists(),
            "batch argument injected shell syntax and ran a command"
        );
        let recorded = fs::read_to_string(&output_file).unwrap_or_default();
        assert!(recorded.contains("--model"), "{recorded}");
        assert!(recorded.contains("a&b|c"), "{recorded}");
        assert!(recorded.contains("approval_policy"), "{recorded}");
    }

    #[test]
    fn job_object_kills_descendant_tree_on_cancel_and_raii_drop() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("spawn-tree.cmd");
        fs::write(
            &script,
            "@echo off\r\nstart \"\" /b cmd /d /s /c \"echo started>started.txt & ping -n 2 127.0.0.1 >nul & echo survived>survived.txt\"\r\nping -n 10 127.0.0.1 >nul\r\n",
        )
        .unwrap();
        let mut command = command_with_args(&script, std::iter::empty::<&str>()).unwrap();
        command.current_dir(dir.path());
        let mut child = ManagedChild::spawn(command).unwrap();
        assert!(
            wait_for(&dir.path().join("started.txt"), Duration::from_secs(5)),
            "descendant process did not start"
        );
        let tree = child.tree().clone();
        tree.terminate();
        let _ = child.terminate_and_reap();
        std::thread::sleep(Duration::from_millis(2500));
        assert!(
            !dir.path().join("survived.txt").exists(),
            "descendant survived Windows job-object cancellation"
        );

        // RAII drop path: dropping the ManagedChild without explicit terminate
        // must also kill the tree and close (KILL_ON_JOB_CLOSE) the job handle.
        let script2 = dir.path().join("spawn-tree-drop.cmd");
        fs::write(
            &script2,
            "@echo off\r\nstart \"\" /b cmd /d /s /c \"echo started>started2.txt & ping -n 2 127.0.0.1 >nul & echo survived>survived2.txt\"\r\nping -n 10 127.0.0.1 >nul\r\n",
        )
        .unwrap();
        let mut command2 = command_with_args(&script2, std::iter::empty::<&str>()).unwrap();
        command2.current_dir(dir.path());
        let child2 = ManagedChild::spawn(command2).unwrap();
        assert!(
            wait_for(&dir.path().join("started2.txt"), Duration::from_secs(5)),
            "descendant process did not start (drop test)"
        );
        drop(child2);
        std::thread::sleep(Duration::from_millis(2500));
        assert!(
            !dir.path().join("survived2.txt").exists(),
            "descendant survived RAII drop of Windows job object"
        );
    }
}
