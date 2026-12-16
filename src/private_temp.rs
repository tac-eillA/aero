//! Shared atomic private temporary-file helpers.
//!
//! On Unix, directories are created atomically with mode `0700` and files with
//! mode `0600` via the creation syscall (rather than a world-accessible create
//! followed by `chmod`). The umask can only make these modes more restrictive.
//!
//! Repo-managed temporary directories also get an adjacent owner/lock marker
//! in their parent directory. The marker stays outside the workspace/work
//! directory itself (so a fresh proposal/selection cwd remains empty), proves
//! the directory is aero-managed, and stays advisory-locked while the owner is
//! alive. Startup crash recovery only removes stale, unlocked, app-owned roots
//! for the explicit managed prefixes below.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};

use tempfile::{Builder, NamedTempFile, TempDir};

const OWNER_MAGIC: &str = "aero-private-temp-v1";
const OWNER_SUFFIX: &str = ".aero-owner";
/// Temporary roots older than this (and unlocked + app-owned) may be reclaimed.
const ABANDONED_TEMP_MIN_AGE: Duration = Duration::from_secs(60 * 60);
/// Only directories created by aero for these temp workflows are ever eligible.
const MANAGED_TEMP_PREFIXES: &[&str] = &[
    "aero-proposal-",
    "aero-selection-",
    "aero-pi-",
    "aero-opencode-config-",
    "aero-opencode-",
    "aero-codex-",
];

fn apply_dir_permissions(builder: &mut Builder) {
    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = builder;
    }
}

fn apply_file_permissions(builder: &mut Builder) {
    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = builder;
    }
}

/// Create a temporary directory in the system temp directory with private
/// permissions from creation.
pub fn private_tempdir(prefix: &str) -> io::Result<TempDir> {
    let mut builder = Builder::new();
    builder.prefix(prefix);
    apply_dir_permissions(&mut builder);
    builder.tempdir()
}

/// Create a private temporary directory inside `parent`.
pub fn private_tempdir_in(parent: &Path, prefix: &str) -> io::Result<TempDir> {
    let mut builder = Builder::new();
    builder.prefix(prefix);
    apply_dir_permissions(&mut builder);
    builder.tempdir_in(parent)
}

/// Create a private temporary file inside `dir` with private permissions from
/// creation. `suffix` may be empty.
pub fn private_tempfile_in(dir: &Path, prefix: &str, suffix: &str) -> io::Result<NamedTempFile> {
    let mut builder = Builder::new();
    builder.prefix(prefix);
    if !suffix.is_empty() {
        builder.suffix(suffix);
    }
    apply_file_permissions(&mut builder);
    builder.tempfile_in(dir)
}

// ---------------------------------------------------------------------------
// Adjacent owner/lock marker for repo-managed temp roots
// ---------------------------------------------------------------------------

#[cfg(unix)]
unsafe extern "C" {
    fn geteuid() -> u32;
}

fn owned_by_current_user(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        let uid = unsafe { geteuid() };
        meta.uid() == uid
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn same_opened_file(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        before.dev() == after.dev() && before.ino() == after.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (before, after);
        true
    }
}

fn has_single_link(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        meta.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn has_private_dir_mode(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o777 == 0o700
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn has_private_file_mode(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o777 == 0o600
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

fn older_than(modified: io::Result<SystemTime>, now: SystemTime, min_age: Duration) -> bool {
    let Ok(modified) = modified else {
        return false;
    };
    now.duration_since(modified).is_ok_and(|age| age >= min_age)
}

/// Adjacent marker path for a temp root: `.<dir-name>.aero-owner` in the same
/// parent directory. Never placed inside the directory itself.
fn owner_marker_path(dir_path: &Path) -> Option<PathBuf> {
    let parent = dir_path.parent()?;
    let name = dir_path.file_name()?;
    let mut marker = OsString::from(".");
    marker.push(name);
    marker.push(OWNER_SUFFIX);
    Some(parent.join(marker))
}

fn managed_temp_name(name: &str) -> bool {
    MANAGED_TEMP_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix) && name.len() > prefix.len())
}

#[derive(Debug)]
struct OwnedMarker {
    path: PathBuf,
    file: Option<File>,
    cleanup_on_drop: bool,
}

impl OwnedMarker {
    fn create(path: &Path, magic: &str) -> io::Result<Self> {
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
                format!(
                    "could not lock private temporary owner marker {}",
                    path.display()
                ),
            ));
        }
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
            cleanup_on_drop: true,
        })
    }

    #[cfg(test)]
    fn abandon_for_test(mut self) {
        self.file.take();
        self.cleanup_on_drop = false;
    }
}

impl Drop for OwnedMarker {
    fn drop(&mut self) {
        // Close/release the advisory lock before unlinking.
        self.file.take();
        if self.cleanup_on_drop {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A private 0700 temporary directory with an adjacent 0600 locked owner
/// marker. Dropping removes the directory contents before releasing/removing
/// the marker, so a crash leaves a recognizable stale root for guarded cleanup
/// rather than an unmarked directory.
#[derive(Debug)]
pub struct OwnedTempDir {
    // Field order matters: TempDir removes the directory while the adjacent
    // marker is still locked; then the marker is released and removed.
    dir: TempDir,
    _marker: Option<OwnedMarker>,
}

impl OwnedTempDir {
    fn new(dir: TempDir) -> io::Result<Self> {
        let marker_path = owner_marker_path(dir.path()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "temporary directory has no parent for its owner marker",
            )
        })?;
        let marker = OwnedMarker::create(&marker_path, OWNER_MAGIC)?;
        Ok(Self {
            dir,
            _marker: Some(marker),
        })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    #[cfg(test)]
    fn abandon_for_test(self) -> PathBuf {
        let Self { dir, _marker } = self;
        if let Some(marker) = _marker {
            marker.abandon_for_test();
        }
        dir.keep()
    }

    #[cfg(test)]
    fn marker_path(&self) -> Option<PathBuf> {
        owner_marker_path(self.path())
    }
}

impl AsRef<Path> for OwnedTempDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

/// Create a repo-managed private temp directory with an adjacent owner/lock
/// marker while keeping the directory itself empty and 0700.
pub fn private_owned_tempdir(prefix: &str) -> io::Result<OwnedTempDir> {
    OwnedTempDir::new(private_tempdir(prefix)?)
}

/// Create a repo-managed private temp directory inside `parent`.
pub fn private_owned_tempdir_in(parent: &Path, prefix: &str) -> io::Result<OwnedTempDir> {
    OwnedTempDir::new(private_tempdir_in(parent, prefix)?)
}

// ---------------------------------------------------------------------------
// Guarded crash recovery for stale repo-managed temp roots
// ---------------------------------------------------------------------------

/// Validate an app-owned marker and acquire its advisory lock. Rejects
/// missing, symlinked, wrong-owner, wrong-mode, hardlinked, wrong-magic, or
/// currently locked markers so live/unrelated data is never touched.
fn try_lock_owned_marker(path: &Path, magic: &str) -> Option<(File, fs::Metadata)> {
    let before = fs::symlink_metadata(path).ok()?;
    if before.file_type().is_symlink()
        || !before.is_file()
        || !owned_by_current_user(&before)
        || !has_private_file_mode(&before)
        || !has_single_link(&before)
    {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || !same_opened_file(&before, &meta)
        || !owned_by_current_user(&meta)
        || !has_private_file_mode(&meta)
        || !has_single_link(&meta)
    {
        return None;
    }
    if file.try_lock().is_err() {
        return None;
    }
    let mut head = String::new();
    let mut reader = (&file).take(512);
    if reader.read_to_string(&mut head).is_err() || head.lines().next() != Some(magic) {
        drop(file);
        return None;
    }
    Some((file, meta))
}

/// Conservatively validate every entry under a locked temp root before
/// deleting anything. Rejects symlinks (never followed), special files,
/// foreign-owned entries, and hardlink aliases.
fn validate_removable_root(root: &Path) -> bool {
    fn visit(dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                return false;
            };
            if meta.file_type().is_symlink() || !owned_by_current_user(&meta) {
                return false;
            }
            if meta.is_dir() {
                if !visit(&path) {
                    return false;
                }
            } else if meta.is_file() {
                if !has_single_link(&meta) {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }
    visit(root)
}

/// Remove a validated tree without ever following symlinks.
fn remove_tree_no_follow(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow a symlink while cleaning a temp root",
        ));
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let child = entry.path();
            let child_meta = fs::symlink_metadata(&child)?;
            if child_meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow a symlink while cleaning a temp root",
                ));
            }
            if child_meta.is_dir() {
                remove_tree_no_follow(&child)?;
            } else if child_meta.is_file() {
                fs::remove_file(&child)?;
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to remove a special file while cleaning a temp root",
                ));
            }
        }
        fs::remove_dir(path)
    } else if meta.is_file() {
        fs::remove_file(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to remove a special file while cleaning a temp root",
        ))
    }
}

fn marker_dir_name(name: &str) -> Option<&str> {
    let inner = name.strip_prefix('.')?.strip_suffix(OWNER_SUFFIX)?;
    if inner.starts_with('.') || !managed_temp_name(inner) {
        return None;
    }
    Some(inner)
}

/// Remove stale, unlocked, app-owned temp roots under `root` and any orphan
/// owner markers left by an interrupted deletion. Best-effort; returns the
/// number of temp roots removed.
pub fn cleanup_abandoned_tempdirs_in(
    root: &Path,
    min_age: Duration,
    now: SystemTime,
) -> io::Result<usize> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut names: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        names.push((name, entry.path()));
    }

    let mut removed = 0usize;
    // First reclaim eligible directories.
    for (name, dir_path) in &names {
        if !managed_temp_name(name) {
            continue;
        }
        let Ok(dir_meta) = fs::symlink_metadata(dir_path) else {
            continue;
        };
        if dir_meta.file_type().is_symlink()
            || !dir_meta.is_dir()
            || !owned_by_current_user(&dir_meta)
            || !has_private_dir_mode(&dir_meta)
        {
            continue;
        }
        let Some(marker_path) = owner_marker_path(dir_path) else {
            continue;
        };
        let Some((lock_file, marker_meta)) = try_lock_owned_marker(&marker_path, OWNER_MAGIC)
        else {
            continue;
        };
        if !older_than(marker_meta.modified(), now, min_age) {
            drop(lock_file);
            continue;
        }
        let Ok(dir_meta_after) = fs::symlink_metadata(dir_path) else {
            drop(lock_file);
            continue;
        };
        if dir_meta_after.file_type().is_symlink()
            || !dir_meta_after.is_dir()
            || !same_opened_file(&dir_meta, &dir_meta_after)
            || !owned_by_current_user(&dir_meta_after)
            || !has_private_dir_mode(&dir_meta_after)
        {
            drop(lock_file);
            continue;
        }
        if !validate_removable_root(dir_path) {
            drop(lock_file);
            continue;
        }
        if remove_tree_no_follow(dir_path).is_ok() {
            drop(lock_file);
            let _ = fs::remove_file(&marker_path);
            removed += 1;
        } else {
            drop(lock_file);
        }
    }

    // Then remove orphan stale owner markers for managed names whose
    // directory is already gone. Existing entries are never touched here.
    for (name, marker_path) in &names {
        let Some(dir_name) = marker_dir_name(name) else {
            continue;
        };
        let dir_path = root.join(dir_name);
        if fs::symlink_metadata(&dir_path).is_ok() {
            continue;
        }
        let Some((lock_file, marker_meta)) = try_lock_owned_marker(marker_path, OWNER_MAGIC) else {
            continue;
        };
        if !older_than(marker_meta.modified(), now, min_age) {
            drop(lock_file);
            continue;
        }
        drop(lock_file);
        let _ = fs::remove_file(marker_path);
    }

    Ok(removed)
}

/// Reclaim stale, unlocked, app-owned repo temp roots in the system temp
/// directory (proposal/selection/agent adapter workspaces, Pi/OpenCode/Codex
/// staging dirs). Best-effort startup/exit crash recovery.
pub fn cleanup_abandoned_tempdirs() {
    let _ = cleanup_abandoned_tempdirs_in(
        &std::env::temp_dir(),
        ABANDONED_TEMP_MIN_AGE,
        SystemTime::now(),
    );
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn set_old_mtime(path: &Path, age: Duration) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        let old = SystemTime::now() - age;
        file.set_modified(old).unwrap();
    }

    #[test]
    fn private_temp_helpers_create_restricted_modes_atomically() {
        let dir = private_tempdir("aero-private-test-").unwrap();
        assert_eq!(
            dir.path().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let nested = private_tempdir_in(dir.path(), "aero-private-nested-").unwrap();
        assert_eq!(
            nested.path().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let file = private_tempfile_in(nested.path(), "aero-private-file-", ".txt").unwrap();
        assert_eq!(
            file.path().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn owned_tempdir_keeps_cwd_empty_and_marker_adjacent_private() {
        let parent = tempfile::tempdir().unwrap();
        let dir = private_owned_tempdir_in(parent.path(), "aero-proposal-").unwrap();
        let path = dir.path().to_path_buf();
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("aero-proposal-")
        );
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let marker = dir.marker_path().unwrap();
        assert_eq!(marker.parent(), Some(parent.path()));
        assert_ne!(marker.parent(), Some(path.as_path()));
        let marker_meta = fs::metadata(&marker).unwrap();
        assert_eq!(marker_meta.permissions().mode() & 0o777, 0o600);
        let body = fs::read_to_string(&marker).unwrap();
        assert!(body.starts_with(OWNER_MAGIC));
        assert!(!body.contains("prompt"));
        drop(dir);
        assert!(!path.exists());
        assert!(!marker.exists());
    }

    #[test]
    fn cleanup_reclaims_only_stale_owned_unlocked_managed_roots() {
        let root = tempfile::tempdir().unwrap();
        let old_age = ABANDONED_TEMP_MIN_AGE + Duration::from_secs(60);
        let now = SystemTime::now();

        // Every managed prefix, with nested data, is reclaimed once stale.
        let prefixes = [
            "aero-proposal-",
            "aero-selection-",
            "aero-pi-",
            "aero-pi-images-",
            "aero-opencode-",
            "aero-opencode-config-",
            "aero-codex-",
        ];
        let mut abandoned = Vec::new();
        for prefix in prefixes {
            let dir = private_owned_tempdir_in(root.path(), prefix).unwrap();
            fs::create_dir(dir.path().join("nested")).unwrap();
            fs::write(dir.path().join("nested").join("data.bin"), b"secret").unwrap();
            let marker = dir.marker_path().unwrap();
            let path = dir.abandon_for_test();
            set_old_mtime(&marker, old_age);
            abandoned.push((path, marker));
        }

        // Recent abandoned root: kept by age guard.
        let recent = private_owned_tempdir_in(root.path(), "aero-proposal-").unwrap();
        let recent_marker = recent.marker_path().unwrap();
        let recent_path = recent.abandon_for_test();

        // Live locked root with old marker mtime: kept by advisory lock.
        let live = private_owned_tempdir_in(root.path(), "aero-proposal-").unwrap();
        let live_marker = live.marker_path().unwrap();
        let live_path = live.path().to_path_buf();
        set_old_mtime(&live_marker, old_age);

        // Unmarked dir with managed prefix: never touched.
        let unmarked = private_tempdir_in(root.path(), "aero-selection-").unwrap();
        let unmarked_path = unmarked.keep();

        // Wrong magic marker: never touched.
        let wrong = private_tempdir_in(root.path(), "aero-pi-").unwrap();
        let wrong_path = wrong.path().to_path_buf();
        let wrong_marker_path = owner_marker_path(&wrong_path).unwrap();
        OwnedMarker::create(&wrong_marker_path, "some-other-app")
            .unwrap()
            .abandon_for_test();
        set_old_mtime(&wrong_marker_path, old_age);
        let wrong_path = wrong.keep();

        // Unknown prefix even with a valid old marker: never touched.
        let unknown = private_tempdir_in(root.path(), "aero-unknown-").unwrap();
        let unknown_path = unknown.path().to_path_buf();
        let unknown_marker_path = owner_marker_path(&unknown_path).unwrap();
        OwnedMarker::create(&unknown_marker_path, OWNER_MAGIC)
            .unwrap()
            .abandon_for_test();
        set_old_mtime(&unknown_marker_path, old_age);
        let unknown_path = unknown.keep();

        // Symlinked root: skipped without following; target preserved.
        let target = root.path().join("symlink-target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), b"keep").unwrap();
        let symlink_root = root.path().join("aero-proposal-symlink");
        std::os::unix::fs::symlink(&target, &symlink_root).unwrap();

        // Valid stale root containing a symlink: suspicious, left fully intact.
        let inside_target = root.path().join("inside-target");
        fs::write(&inside_target, b"outside").unwrap();
        let suspicious_dir = private_owned_tempdir_in(root.path(), "aero-codex-").unwrap();
        let suspicious_marker = suspicious_dir.marker_path().unwrap();
        let suspicious_path = suspicious_dir.path().to_path_buf();
        std::os::unix::fs::symlink(&inside_target, suspicious_path.join("link")).unwrap();
        let suspicious_path = suspicious_dir.abandon_for_test();
        set_old_mtime(&suspicious_marker, old_age);

        // Marker that is a symlink rather than a regular file: skipped.
        let marker_link_target = root.path().join("marker-target");
        fs::write(&marker_link_target, format!("{OWNER_MAGIC}\n")).unwrap();
        let marker_link_dir = private_tempdir_in(root.path(), "aero-codex-").unwrap();
        let marker_link_root = marker_link_dir.path().to_path_buf();
        let marker_link_path = owner_marker_path(&marker_link_root).unwrap();
        std::os::unix::fs::symlink(&marker_link_target, &marker_link_path).unwrap();
        drop(marker_link_dir);

        // Orphan old marker for a managed dir that no longer exists: removed.
        let orphan_base = root.path().join("aero-pi-orphan");
        let orphan_marker = owner_marker_path(&orphan_base).unwrap();
        OwnedMarker::create(&orphan_marker, OWNER_MAGIC)
            .unwrap()
            .abandon_for_test();
        set_old_mtime(&orphan_marker, old_age);

        let removed =
            cleanup_abandoned_tempdirs_in(root.path(), ABANDONED_TEMP_MIN_AGE, now).unwrap();
        assert_eq!(removed, prefixes.len());
        for (path, marker) in abandoned {
            assert!(
                !path.exists(),
                "stale managed root should be removed: {path:?}"
            );
            assert!(
                !marker.exists(),
                "stale managed marker should be removed: {marker:?}"
            );
        }
        assert!(recent_path.exists());
        assert!(recent_marker.exists());
        assert!(live_path.exists());
        assert!(live_marker.exists());
        assert!(unmarked_path.exists());
        assert!(wrong_path.exists());
        assert!(wrong_marker_path.exists());
        assert!(unknown_path.exists());
        assert!(unknown_marker_path.exists());
        assert!(
            symlink_root
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(target.join("keep.txt").exists());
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
        assert!(inside_target.exists());
        assert!(
            marker_link_path
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(marker_link_target.exists());
        assert!(!orphan_marker.exists());

        drop(live);
        assert!(!live_path.exists());
        assert!(!live_marker.exists());
    }
}
