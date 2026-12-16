//! Cross-platform filesystem helpers for durable local persistence.
//!
//! State files are replaced through a unique sibling temporary file that is
//! written, flushed and synced before an atomic replacement. On Windows the
//! replacement uses `MoveFileExW` with replace-existing and write-through
//! semantics, retrying transient sharing/lock violations a bounded number of
//! times. On Unix, files are created with mode `0600` and private directories
//! are created with mode `0700`, and the parent directory is synced after a
//! replacement.

use std::fmt;
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Error as AnyhowError};
use uuid::Uuid;

/// Maximum number of unique temporary filenames to try after a collision.
const TEMP_NAME_ATTEMPTS: usize = 16;

/// Abandoned atomic-write snapshots younger than this are treated as possibly
/// belonging to a live writer and are never reaped.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

/// Bound the number of stale snapshots removed by one directory scan.
const MAX_REAPED_TEMPS_PER_SCAN: usize = 256;

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const O_NOFOLLOW_FLAG: i32 = 0o400000;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const O_NOFOLLOW_FLAG: i32 = 0x0100;

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const O_NONBLOCK_FLAG: i32 = 0o4000;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const O_NONBLOCK_FLAG: i32 = 0x0004;

/// Maximum number of attempts to replace a file while Windows reports a
/// transient sharing or lock violation.
#[cfg(windows)]
const REPLACE_ATTEMPTS: u32 = 10;

#[cfg(windows)]
const REPLACE_RETRY_BASE_MS: u64 = 10;
#[cfg(windows)]
const REPLACE_RETRY_MAX_MS: u64 = 80;

/// Failure while preparing or committing an atomic file replacement.
///
/// `committed()` distinguishes a failure before replacement (the old target is
/// untouched and any temporary file was removed) from a failure syncing the
/// parent directory after the replacement already happened. Callers that keep
/// in-memory state in sync with on-disk metadata must inspect this flag before
/// attempting rollback or cleanup.
#[derive(Debug)]
pub struct WriteError {
    committed: bool,
    error: AnyhowError,
}

impl WriteError {
    /// Wrap an error that happened before the target was replaced.
    pub fn uncommitted(error: impl Into<AnyhowError>) -> Self {
        Self {
            committed: false,
            error: error.into(),
        }
    }

    /// Wrap an error that happened after the target was already replaced.
    pub fn after_commit(error: impl Into<AnyhowError>) -> Self {
        Self {
            committed: true,
            error: error.into(),
        }
    }

    /// Whether the target file was already replaced when this error occurred.
    pub fn committed(&self) -> bool {
        self.committed
    }

    /// Attach additional context while preserving the commit state.
    pub fn context(self, context: impl fmt::Display + Send + Sync + 'static) -> Self {
        Self {
            committed: self.committed,
            error: self.error.context(context.to_string()),
        }
    }
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for WriteError {}

impl From<AnyhowError> for WriteError {
    fn from(error: AnyhowError) -> Self {
        Self::uncommitted(error)
    }
}

/// Canonicalize a path, avoiding Windows verbatim `\\?\` prefixes when the
/// path can be represented in the regular Win32 form. Use this for external
/// workspace paths passed to tools/subprocesses and shown in the UI.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// Normalize a path read from persisted convenience/settings state.
///
/// Existing paths are canonicalized with `dunce` (so legacy Windows `\\?\`
/// entries are upgraded to compatible paths). Missing paths keep their
/// simplified form without turning a stale entry into an error.
pub fn normalize_loaded_path(path: &Path) -> PathBuf {
    match dunce::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) => dunce::simplified(path).to_path_buf(),
    }
}

/// Canonical path used for persisted workspace identity hashes.
///
/// This intentionally keeps the historical `std::fs::canonicalize`
/// representation on every platform—including the Windows verbatim prefix—so
/// existing workspace directory hashes and their conversations/memory keep
/// resolving after the switch to `dunce` for user-facing workspace paths.
pub fn workspace_identity_path(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path)
}

/// Ensure `path` exists as a private directory tree (mode `0700` for newly
/// created directories on Unix). Existing directories are left as they are.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn describe_file_type(meta: &fs::Metadata) -> &'static str {
    let kind = meta.file_type();
    if kind.is_symlink() {
        "a symlink"
    } else if kind.is_dir() {
        "a directory"
    } else if kind.is_file() {
        "a regular file"
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if kind.is_fifo() {
                return "a FIFO";
            }
            if kind.is_socket() {
                return "a socket";
            }
            if kind.is_block_device() {
                return "a block device";
            }
            if kind.is_char_device() {
                return "a character device";
            }
        }
        "a non-regular file"
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

#[cfg(unix)]
fn validate_private_dir_meta(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "managed directory {} is not a real directory (found {})",
                path.display(),
                describe_file_type(meta)
            ),
        ));
    }
    if meta.uid() != current_euid() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "managed directory {} is owned by uid {}, not the current user ({}); refusing to change permissions",
                path.display(),
                meta.uid(),
                current_euid()
            ),
        ));
    }
    if meta.mode() & 0o1000 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "managed directory {} is a shared/sticky directory; refusing to change its permissions",
                path.display()
            ),
        ));
    }
    if path.parent().is_none()
        || Some(path) == dirs::home_dir().as_deref()
        || matches!(
            path.to_str(),
            Some("/" | "/home" | "/tmp" | "/var" | "/usr" | "/etc")
        )
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "refusing to change permissions of shared/system directory {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_private_dir_meta(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "managed directory {} is not a real directory (found {})",
                path.display(),
                describe_file_type(meta)
            ),
        ));
    }
    Ok(())
}

/// Ensure `path` exists as a single managed private directory, rejecting
/// symlinks, non-directories, foreign-owned or shared/system directories.
/// On Unix existing owned private app-data directories are tightened to `0700`.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => validate_private_dir_meta(path, &meta)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "create managed private directory {}: {error}",
                            path.display()
                        ),
                    ));
                }
            }
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("inspect managed directory {}: {error}", path.display()),
            ));
        }
    }

    #[cfg(unix)]
    {
        let mut options = OpenOptions::new();
        options.read(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG);
        }
        let handle = options.open(path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("open managed directory {}: {error}", path.display()),
            )
        })?;
        let meta = handle.metadata()?;
        validate_private_dir_meta(path, &meta)?;
        {
            use std::os::unix::fs::PermissionsExt;
            let current = meta.permissions().mode() & 0o7777;
            let hardened = current & 0o700;
            if hardened != current {
                handle
                    .set_permissions(fs::Permissions::from_mode(hardened))
                    .map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!(
                                "tighten managed directory {} permissions: {error}",
                                path.display()
                            ),
                        )
                    })?;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path)?;
        validate_private_dir_meta(path, &meta)?;
    }
    Ok(())
}

/// Whether `path` is a real directory owned by the current user (on Unix),
/// without following symlinks. Used before traversing managed storage trees.
pub(crate) fn is_owned_real_dir(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != current_euid() || meta.mode() & 0o1000 != 0 {
            return false;
        }
    }
    true
}

fn validate_opened_private_file(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "managed file {} is not a regular file (found {})",
                path.display(),
                describe_file_type(meta)
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != current_euid() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "managed file {} is owned by uid {}, not the current user ({}); refusing to use it",
                    path.display(),
                    meta.uid(),
                    current_euid()
                ),
            ));
        }
        if meta.nlink() != 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "managed file {} has {} hard links; refusing to use a hard-linked state file",
                    path.display(),
                    meta.nlink()
                ),
            ));
        }
    }
    Ok(())
}

/// Open an existing managed private file for reading, rejecting managed
/// symlinks, FIFOs and other non-regular files, validating ownership and
/// single-link state, and tightening historical Unix modes to `0600`.
pub(crate) fn open_private_file_if_exists(path: &Path) -> io::Result<Option<fs::File>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "managed state file {} is a symlink; refusing to traverse a managed symlink",
                        path.display()
                    ),
                ));
            }
            if !meta.file_type().is_file() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "managed state file {} is not a regular file (found {}); refusing to use it",
                        path.display(),
                        describe_file_type(&meta)
                    ),
                ));
            }
            validate_opened_private_file(path, &meta)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("inspect managed state file {}: {error}", path.display()),
            ));
        }
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("open managed state file {}: {error}", path.display()),
            ));
        }
    };
    let meta = file.metadata()?;
    validate_opened_private_file(path, &meta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let current = meta.permissions().mode() & 0o7777;
        let hardened = current & 0o600;
        if hardened != current {
            file.set_permissions(fs::Permissions::from_mode(hardened))
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "tighten managed state file {} permissions: {error}",
                            path.display()
                        ),
                    )
                })?;
        }
    }
    Ok(Some(file))
}

/// Open (or create) a managed lock file with the same private-file validation
/// and historical Unix mode tightening as state files.
pub(crate) fn open_private_lock_file(path: &Path) -> io::Result<fs::File> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "state lock path {} is a symlink; refusing to traverse it",
                        path.display()
                    ),
                ));
            }
            if !meta.file_type().is_file() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "state lock path {} is not a regular file (found {})",
                        path.display(),
                        describe_file_type(&meta)
                    ),
                ));
            }
            validate_opened_private_file(path, &meta)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("inspect state lock file {}: {error}", path.display()),
            ));
        }
    }

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG);
    }
    let file = options.open(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("open state lock file {}: {error}", path.display()),
        )
    })?;
    let meta = file.metadata()?;
    validate_opened_private_file(path, &meta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let current = meta.permissions().mode() & 0o7777;
        let hardened = current & 0o600;
        if hardened != current {
            file.set_permissions(fs::Permissions::from_mode(hardened))
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "tighten state lock file {} permissions: {error}",
                            path.display()
                        ),
                    )
                })?;
        }
    }
    Ok(file)
}

fn atomic_temp_prefix(file_name: &str) -> String {
    file_name.chars().take(64).collect()
}

fn atomic_temp_name(file_name: &str) -> String {
    format!(
        ".{}.{}.tmp",
        atomic_temp_prefix(file_name),
        Uuid::new_v4().simple()
    )
}

/// Whether `name` matches the exact atomic temporary filename scheme
/// `.<up-to-64-char target name>.<32 lowercase hex uuid>.tmp`.
pub(crate) fn is_atomic_temp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    let Some(body) = rest.strip_suffix(".tmp") else {
        return false;
    };
    let Some((prefix, id)) = body.rsplit_once('.') else {
        return false;
    };
    !prefix.is_empty()
        && prefix.chars().count() <= 64
        && id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Safely reap abandoned private atomic-write snapshots in one managed
/// directory. Only old, regular, single-link files owned by the current user
/// whose names exactly match the atomic temp scheme are removed; live temps,
/// unrelated files, symlinks, directories and other users' files are ignored.
pub(crate) fn reap_stale_atomic_temps(dir: &Path) -> io::Result<usize> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Ok(0);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != current_euid() || meta.mode() & 0o1000 != 0 {
            return Ok(0);
        }
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_atomic_temp_name(name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != current_euid() || meta.nlink() != 1 {
                continue;
            }
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let is_stale = now
            .duration_since(modified)
            .map(|age| age >= STALE_TEMP_AGE)
            .unwrap_or(false);
        if !is_stale {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
            if removed >= MAX_REAPED_TEMPS_PER_SCAN {
                break;
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
std::thread_local! {
    static FAIL_DIR_SYNC_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Test-only fault injection: let the next `successful_syncs` directory syncs
/// succeed, then fail the following one. Used to exercise post-commit
/// durability-warning handling in metadata callers.
#[cfg(test)]
pub(crate) fn fail_dir_sync_after(successful_syncs: usize) {
    FAIL_DIR_SYNC_AFTER.with(|state| state.set(Some(successful_syncs)));
}

#[cfg(test)]
fn consume_dir_sync_failure() -> bool {
    FAIL_DIR_SYNC_AFTER.with(|state| match state.get() {
        None => false,
        Some(0) => {
            state.set(None);
            true
        }
        Some(remaining) => {
            state.set(Some(remaining - 1));
            false
        }
    })
}

/// Sync a directory entry table where the platform supports it.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    if consume_dir_sync_failure() {
        return Err(io::Error::other("simulated directory sync failure"));
    }
    sync_dir_impl(dir)
}

#[cfg(unix)]
fn sync_dir_impl(dir: &Path) -> io::Result<()> {
    match File::open(dir).and_then(|handle| handle.sync_all()) {
        Ok(()) => Ok(()),
        // Some filesystems do not support fsync on a directory handle.
        Err(error) if error.kind() == ErrorKind::InvalidInput => Ok(()),
        Err(error) => Err(error),
    }
}

/// On Windows durability is provided by `MOVEFILE_WRITE_THROUGH` on the
/// replacement; opening directories for flush is not generally permitted.
#[cfg(not(unix))]
fn sync_dir_impl(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// A fully written and synced temporary file waiting to replace its target.
///
/// Keeping preparation separate from [`PreparedWrite::commit`] lets callers
/// such as the autosave gate write outside a lock, discard stale output
/// without touching the destination, and only then atomically replace it.
#[derive(Debug)]
pub struct PreparedWrite {
    temp_path: Option<PathBuf>,
    target_path: PathBuf,
    parent: PathBuf,
}

/// Create a unique sibling temporary file next to `path`, write `bytes`,
/// flush and sync it. The target is not touched until [`PreparedWrite::commit`].
pub fn prepare_atomic_write(path: &Path, bytes: &[u8]) -> Result<PreparedWrite, WriteError> {
    prepare_atomic_write_inner(path, bytes).map_err(WriteError::uncommitted)
}

fn prepare_atomic_write_inner(path: &Path, bytes: &[u8]) -> Result<PreparedWrite, AnyhowError> {
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("state path has no file name: {}", path.display()))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => {
            return Err(anyhow::anyhow!(
                "state path has no parent: {}",
                path.display()
            ));
        }
    };
    create_private_dir_all(&parent)
        .with_context(|| format!("create directory {}", parent.display()))?;

    let name = file_name.to_string_lossy();
    let mut last_collision = None;

    for _ in 0..TEMP_NAME_ATTEMPTS {
        // Keep the temporary component comfortably below common filename limits
        // while still making it recognizable as belonging to the target file.
        let temp_path = parent.join(atomic_temp_name(&name));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&temp_path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                last_collision = Some(error);
                continue;
            }
            Err(error) => {
                return Err(AnyhowError::new(error)
                    .context(format!("create temporary file {}", temp_path.display())));
            }
        };

        let write_result = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        // Close the handle before replacement or cleanup (important on Windows
        // where an open handle can block deletion/replacement).
        drop(file);

        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(AnyhowError::new(error)
                .context(format!("write temporary file {}", temp_path.display())));
        }

        return Ok(PreparedWrite {
            temp_path: Some(temp_path),
            target_path: path.to_path_buf(),
            parent,
        });
    }

    let detail = last_collision
        .map(|error| format!(": {error}"))
        .unwrap_or_default();
    Err(anyhow::anyhow!(
        "could not allocate a unique temporary file in {}{detail}",
        parent.display()
    ))
}

impl PreparedWrite {
    /// Atomically move the synced temporary file over the destination and
    /// sync the parent directory. On failure before replacement the temporary
    /// file is removed and the previous destination is left untouched.
    pub fn commit(mut self) -> Result<(), WriteError> {
        let temp_path = self
            .temp_path
            .take()
            .expect("prepared write always owns a temporary path");
        if let Err(error) = replace_file(&temp_path, &self.target_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(WriteError::uncommitted(AnyhowError::new(error).context(
                format!(
                    "replace {} with temporary file {}",
                    self.target_path.display(),
                    temp_path.display()
                ),
            )));
        }
        if let Err(error) = sync_dir(&self.parent) {
            return Err(WriteError::after_commit(AnyhowError::new(error).context(
                format!(
                    "replaced {} but syncing directory {} failed",
                    self.target_path.display(),
                    self.parent.display()
                ),
            )));
        }
        Ok(())
    }

    /// Discard the prepared temporary file without touching the destination.
    pub fn discard(mut self) {
        self.remove_temp();
    }

    fn remove_temp(&mut self) {
        if let Some(temp_path) = self.temp_path.take() {
            let _ = fs::remove_file(temp_path);
        }
    }
}

impl Drop for PreparedWrite {
    fn drop(&mut self) {
        self.remove_temp();
    }
}

/// Atomically replace `path` with `bytes` through a unique sibling temporary
/// file. See [`PreparedWrite`] for the durability and cleanup guarantees.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    prepare_atomic_write(path, bytes)?.commit()
}

#[cfg(not(windows))]
fn replace_file(temp_path: &Path, target_path: &Path) -> io::Result<()> {
    fs::rename(temp_path, target_path)
}

#[cfg(windows)]
fn replace_file(temp_path: &Path, target_path: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match move_file_replace_windows(temp_path, target_path) {
            Ok(()) => return Ok(()),
            Err(error) if is_transient_replace_error(&error) && attempt + 1 < REPLACE_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(replace_retry_delay(attempt));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(windows)]
fn replace_retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(3);
    Duration::from_millis((REPLACE_RETRY_BASE_MS << shift).min(REPLACE_RETRY_MAX_MS))
}

#[cfg(windows)]
fn is_transient_replace_error(error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
    matches!(
        error.raw_os_error(),
        Some(code)
            if code == ERROR_SHARING_VIOLATION as i32 || code == ERROR_LOCK_VIOLATION as i32
    )
}

#[cfg(windows)]
fn move_file_replace_windows(temp_path: &Path, target_path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let source = wide(temp_path);
    let destination = wide(target_path);
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    let result = unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn temp_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("tmp"))
            .collect()
    }

    #[test]
    fn canonicalize_and_loaded_path_normalization() {
        let dir = tempdir().unwrap();
        let canonical = canonicalize(dir.path()).unwrap();
        assert_eq!(canonical, canonicalize(dir.path().join(".")).unwrap());
        assert_eq!(normalize_loaded_path(&dir.path().join(".")), canonical);
        let missing = dir.path().join("missing");
        assert_eq!(normalize_loaded_path(&missing), missing);
        assert_eq!(
            workspace_identity_path(dir.path()).unwrap(),
            fs::canonicalize(dir.path()).unwrap()
        );

        #[cfg(windows)]
        assert!(
            !canonical.as_os_str().to_string_lossy().starts_with(r"\\?\"),
            "dunce must remove safe Windows verbatim prefixes: {}",
            canonical.display()
        );
    }

    #[test]
    fn atomic_write_replaces_existing_file_and_leaves_no_temp_files() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("nested").join("state.json");
        atomic_write(&target, b"first\n").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first\n");
        assert!(temp_files(target.parent().unwrap()).is_empty());

        atomic_write(&target, b"second\n").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second\n");
        assert!(temp_files(target.parent().unwrap()).is_empty());
    }

    #[test]
    fn discarded_prepared_write_never_touches_destination() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("state.json");
        atomic_write(&target, b"old").unwrap();

        let prepared = prepare_atomic_write(&target, b"new").unwrap();
        assert!(temp_files(dir.path()).len() == 1);
        prepared.discard();

        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert!(temp_files(dir.path()).is_empty());
    }

    #[test]
    fn failed_replacement_cleans_temp_and_preserves_existing_files() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("blocked");
        fs::create_dir_all(target.join("child")).unwrap();
        let sibling = dir.path().join("keep.json");
        fs::write(&sibling, b"keep").unwrap();

        let error = atomic_write(&target, b"new").unwrap_err();
        assert!(!error.committed());
        assert!(error.to_string().contains("blocked"), "{error}");
        assert!(target.join("child").is_dir());
        assert_eq!(fs::read(&sibling).unwrap(), b"keep");
        assert!(temp_files(dir.path()).is_empty());
    }

    #[test]
    fn concurrent_replacements_never_leave_torn_or_stale_contents() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("shared.json");
        atomic_write(&target, b"initial").unwrap();

        let payloads: Vec<Vec<u8>> = (0..8)
            .map(|index| format!("writer-{index}-{}", "x".repeat(4096)).into_bytes())
            .collect();
        let mut handles = Vec::new();
        for payload in payloads.clone() {
            let target = target.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..8 {
                    atomic_write(&target, &payload).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let final_bytes = fs::read(&target).unwrap();
        assert!(
            final_bytes == b"initial" || payloads.iter().any(|payload| payload == &final_bytes),
            "final target must be one complete write"
        );
        assert!(temp_files(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unix_state_files_and_new_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let target = dir.path().join("private").join("nested").join("state.json");
        atomic_write(&target, b"secret").unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&target), 0o600);
        assert_eq!(mode(target.parent().unwrap()), 0o700);
        assert_eq!(mode(target.parent().unwrap().parent().unwrap()), 0o700);

        // Replacing an existing file with looser permissions must not revert
        // to umask defaults (the new file is created 0600 before replacement).
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode(&target), 0o644);
        atomic_write(&target, b"updated").unwrap();
        assert_eq!(mode(&target), 0o600);
        assert_eq!(fs::read(&target).unwrap(), b"updated");
    }

    #[test]
    fn parent_sync_failure_is_reported_as_already_committed() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("state.json");
        atomic_write(&target, b"old").unwrap();

        fail_dir_sync_after(0);
        let error = atomic_write(&target, b"new").unwrap_err();
        assert!(error.committed());
        assert!(error.to_string().contains("syncing directory"), "{error}");
        // The replacement did happen; callers must not roll back/delete state
        // that metadata now references.
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(temp_files(dir.path()).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn transient_windows_lock_errors_are_classified() {
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
        };

        assert!(is_transient_replace_error(&io::Error::from_raw_os_error(
            ERROR_SHARING_VIOLATION as i32
        )));
        assert!(is_transient_replace_error(&io::Error::from_raw_os_error(
            ERROR_LOCK_VIOLATION as i32
        )));
        assert!(!is_transient_replace_error(&io::Error::from_raw_os_error(
            ERROR_ACCESS_DENIED as i32
        )));
    }

    #[cfg(windows)]
    #[test]
    fn transient_sharing_violation_is_retried_until_release() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::sync::mpsc;

        let dir = tempdir().unwrap();
        let target = dir.path().join("locked.json");
        atomic_write(&target, b"old").unwrap();

        // Hold the destination without delete sharing so MoveFileExW sees a
        // sharing violation until the other thread closes the handle.
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&target)
            .unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let releaser = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(locked);
        });
        started_rx.recv().unwrap();

        atomic_write(&target, b"new").unwrap();
        releaser.join().unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(temp_files(dir.path()).is_empty());
    }

    fn set_modified(path: &Path, modified: SystemTime) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }

    fn old_time() -> SystemTime {
        SystemTime::now() - Duration::from_secs(2 * 60 * 60)
    }

    #[cfg(unix)]
    #[test]
    fn existing_external_directories_are_not_repermissioned() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let external = dir.path().join("shared-save-dir");
        fs::create_dir(&external).unwrap();
        fs::set_permissions(&external, fs::Permissions::from_mode(0o755)).unwrap();
        let target = external.join("rescue.json");

        atomic_write(&target, b"rescued").unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&external), 0o755);
        assert_eq!(mode(&target), 0o600);
        assert_eq!(fs::read(&target).unwrap(), b"rescued");
    }

    #[test]
    fn atomic_temp_names_are_exact_and_reaper_skips_live_or_unrelated_files() {
        let dir = tempdir().unwrap();
        let stale_name = ".settings.json.0123456789abcdef0123456789abcdef.tmp";
        let live_name = ".memory.md.fedcba9876543210fedcba9876543210.tmp";
        let stale = dir.path().join(stale_name);
        let live = dir.path().join(live_name);

        fs::write(&stale, b"stale").unwrap();
        set_modified(&stale, old_time());
        fs::write(&live, b"live").unwrap();

        let unrelated_old = vec![
            "settings.json.tmp".to_string(),
            ".settings.json.tmp".to_string(),
            ".settings.json.not-a-uuid.tmp".to_string(),
            format!(".settings.json.{}.tmp.bak", "0".repeat(32)),
            format!(".settings.json.{}.tmp", "G".repeat(32)),
            format!(".{}.{}.tmp", "a".repeat(65), "0".repeat(32)),
            "plain-old.json".to_string(),
        ];
        for name in &unrelated_old {
            let path = dir.path().join(name);
            fs::write(&path, b"unrelated").unwrap();
            set_modified(&path, old_time());
        }

        let exact_directory = dir
            .path()
            .join(format!(".settings.json.{}.tmp", "1".repeat(32)));
        fs::create_dir(&exact_directory).unwrap();

        #[cfg(unix)]
        let (symlink_path, hardlink_path, external_file) = {
            use std::os::unix::fs::symlink;

            let external = dir.path().join("external-live.json");
            fs::write(&external, b"external").unwrap();
            set_modified(&external, old_time());

            let link = dir
                .path()
                .join(format!(".memory.md.{}.tmp", "2".repeat(32)));
            symlink(&external, &link).unwrap();
            let hardlink = dir
                .path()
                .join(format!(".graph.json.{}.tmp", "3".repeat(32)));
            fs::hard_link(&external, &hardlink).unwrap();
            (link, hardlink, external)
        };

        assert!(is_atomic_temp_name(stale_name));
        assert!(is_atomic_temp_name(live_name));
        for name in &unrelated_old {
            assert!(!is_atomic_temp_name(name), "{name}");
        }

        let removed = reap_stale_atomic_temps(dir.path()).unwrap();
        assert_eq!(removed, 1);
        assert!(!stale.exists());
        assert!(live.exists());
        assert_eq!(fs::read(&live).unwrap(), b"live");
        assert!(exact_directory.is_dir());
        for name in &unrelated_old {
            assert!(
                dir.path().join(name).exists(),
                "unrelated file removed: {name}"
            );
        }
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(&symlink_path).is_ok());
            assert!(hardlink_path.exists());
            assert_eq!(fs::read(&external_file).unwrap(), b"external");
        }
    }

    #[test]
    fn reaper_only_runs_on_managed_real_directories() {
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let name = ".settings.json.0123456789abcdef0123456789abcdef.tmp";
        let stale = dir.path().join(name);
        let outside_stale = outside.path().join(name);
        fs::write(&stale, b"stale").unwrap();
        set_modified(&stale, old_time());
        fs::write(&outside_stale, b"outside").unwrap();
        set_modified(&outside_stale, old_time());

        assert_eq!(
            reap_stale_atomic_temps(&outside.path().join("missing")).unwrap(),
            0
        );
        assert!(outside_stale.exists());
    }
}
