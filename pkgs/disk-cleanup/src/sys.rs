//! Isolated POSIX system calls for Linux (`x86_64-linux`) and macOS (`aarch64-darwin`).
//!
//! All `unsafe` FFI interactions live in this module so the rest of the crate stays
//! safe Rust with strongly typed boundaries.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::ptr;

use crate::constants::{
    CANDIDATES_MAX, CARGO_LOCK_DEPTH_MAX, CARGO_LOCK_DIRS_MAX, CARGO_LOCK_FILE_NAMES,
    NANOS_PER_SECOND, PASSWD_BUFFER_BYTES_INITIAL, PASSWD_BUFFER_BYTES_MAX, RMDIR_BATCH_MAX,
    TARGET_TOMBSTONE_NAME, TREE_WALK_ENTRIES_MAX, USER_GROUPS_MAX, WALK_DEPTH_MAX,
};
use crate::types::{AbsPath, EntryName, NonRootAbsPath, UserName};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswdEntry {
    pub name: UserName,
    pub uid: u32,
    pub gid: u32,
    pub home_dir: AbsPath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonRootPasswdEntry {
    pub name: UserName,
    pub uid: NonZeroU32,
    pub gid: u32,
    pub home_dir: AbsPath,
}

/// Authorized execution privilege state resolved once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionPrivilege {
    RootTargetingUser { target: NonRootPasswdEntry },
    RootSelf { root: PasswdEntry },
    UnprivilegedSelf { user: PasswdEntry },
}

impl ExecutionPrivilege {
    pub fn resolve(target: PasswdEntry) -> Result<Self, String> {
        let euid = effective_uid();
        if euid == 0 {
            match NonZeroU32::new(target.uid) {
                Some(uid) => Ok(Self::RootTargetingUser {
                    target: NonRootPasswdEntry {
                        name: target.name,
                        uid,
                        gid: target.gid,
                        home_dir: target.home_dir,
                    },
                }),
                None => Ok(Self::RootSelf { root: target }),
            }
        } else if target.uid == euid {
            Ok(Self::UnprivilegedSelf { user: target })
        } else {
            Err(format!("--user {} requires root privileges", target.name))
        }
    }

    pub fn target_name(&self) -> &UserName {
        match self {
            Self::RootTargetingUser { target } => &target.name,
            Self::RootSelf { root } => &root.name,
            Self::UnprivilegedSelf { user } => &user.name,
        }
    }

    pub fn target_home(&self) -> &AbsPath {
        match self {
            Self::RootTargetingUser { target } => &target.home_dir,
            Self::RootSelf { root } => &root.home_dir,
            Self::UnprivilegedSelf { user } => &user.home_dir,
        }
    }

    pub fn target_uid(&self) -> u32 {
        match self {
            Self::RootTargetingUser { target } => target.uid.get(),
            Self::RootSelf { root } => root.uid,
            Self::UnprivilegedSelf { user } => user.uid,
        }
    }

    pub fn is_root(&self) -> bool {
        matches!(self, Self::RootTargetingUser { .. } | Self::RootSelf { .. })
    }

    pub fn drop_target(&self) -> Option<&NonRootPasswdEntry> {
        match self {
            Self::RootTargetingUser { target } => Some(target),
            Self::RootSelf { .. } | Self::UnprivilegedSelf { .. } => None,
        }
    }
}

/// Validated privilege-drop target guaranteed to target a non-root UID with bounded groups.
#[derive(Debug, Clone)]
pub struct PrivilegeDrop {
    user_uid: NonZeroU32,
    group_gid: u32,
    extra_groups: Vec<u32>,
}

impl PrivilegeDrop {
    pub fn for_target(target: &NonRootPasswdEntry, extra_groups: Vec<u32>) -> Result<Self, String> {
        let max_groups = platform_ngroups_max();
        if extra_groups.len() > max_groups {
            return Err(format!(
                "extra_groups ({}) exceeded platform limit ({max_groups})",
                extra_groups.len()
            ));
        }
        Ok(Self {
            user_uid: target.uid,
            group_gid: target.gid,
            extra_groups,
        })
    }
}

/// Platform maximum supplementary groups accepted by `setgroups(2)`, bounded by `USER_GROUPS_MAX`.
///
/// On macOS, XNU enforces `NGROUPS_MAX == 16` in `setgroups(2)` even though
/// `getgrouplist(3)` can return more entries from Directory Services.
pub fn platform_ngroups_max() -> usize {
    #[cfg(target_os = "macos")]
    const FALLBACK_MAX: usize = 16;
    #[cfg(not(target_os = "macos"))]
    const FALLBACK_MAX: usize = USER_GROUPS_MAX;

    // SAFETY: `sysconf(_SC_NGROUPS_MAX)` has no preconditions and is thread-safe.
    let raw = unsafe { libc::sysconf(libc::_SC_NGROUPS_MAX) };
    let reported = usize::try_from(raw)
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(FALLBACK_MAX);
    let capped = reported.clamp(1, USER_GROUPS_MAX);
    assert!(capped >= 1);
    assert!(capped <= USER_GROUPS_MAX);
    capped
}

/// Bound `groups` to `max_groups` for `setgroups(2)` while preserving `primary_gid`.
pub fn cap_groups_for_setgroups(groups: &mut Vec<u32>, max_groups: usize, primary_gid: u32) {
    assert!(max_groups >= 1, "max_groups must be positive");
    if groups.len() <= max_groups {
        return;
    }
    groups.truncate(max_groups);
    if !groups.contains(&primary_gid)
        && let Some(last) = groups.last_mut()
    {
        *last = primary_gid;
    }
    assert!(groups.len() <= max_groups);
    assert!(groups.contains(&primary_gid));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilesystemStat {
    pub device_id: u64,
    pub fragment_size_bytes: NonZeroU64,
    pub blocks_total: u64,
    pub blocks_free: u64,
    pub blocks_available: u64,
}

#[derive(Debug)]
pub enum RmtreeError {
    UnsafePath(UnsafeReason),
    Io(io::Error),
}

/// Why a tree delete refused to start or stopped partway.
#[derive(Debug)]
pub enum UnsafeReason {
    SystemPath(NonRootAbsPath),
    ResolvedSystemPath(AbsPath),
    OutsideAnchor {
        target: NonRootAbsPath,
        anchor: AbsPath,
    },
    SymlinkedParent(NonRootAbsPath),
    NotDirectoryOrSymlink(PathBuf),
    IterationsExceeded(NonRootAbsPath),
    DepthExceeded(NonRootAbsPath),
    EntriesExceeded(NonRootAbsPath),
    MountpointCrossed(EntryName),
    RootChangedBeforeRename(NonRootAbsPath),
    RootChangedBeforeRmdir(NonRootAbsPath),
    TombstoneExists(NonRootAbsPath),
}

impl fmt::Display for UnsafeReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SystemPath(path) => {
                write!(
                    formatter,
                    "refusing to rmtree system path: {}",
                    path.display()
                )
            }
            Self::ResolvedSystemPath(path) => write!(
                formatter,
                "refusing to rmtree resolved system path: {}",
                path.display()
            ),
            Self::OutsideAnchor { target, anchor } => write!(
                formatter,
                "refusing to rmtree {} outside anchor {}",
                target.display(),
                anchor.display()
            ),
            Self::SymlinkedParent(target) => write!(
                formatter,
                "refusing to traverse symlinked parent of {}",
                target.display()
            ),
            Self::NotDirectoryOrSymlink(path) => write!(
                formatter,
                "refusing to rmtree non-directory or symlink: {}",
                path.display()
            ),
            Self::IterationsExceeded(root) => write!(
                formatter,
                "safe_rmtree exceeded iteration limit on {}",
                root.display()
            ),
            Self::DepthExceeded(root) => write!(
                formatter,
                "safe_rmtree exceeded max depth {WALK_DEPTH_MAX} inside {}",
                root.display()
            ),
            Self::EntriesExceeded(root) => write!(
                formatter,
                "safe_rmtree exceeded {TREE_WALK_ENTRIES_MAX} entries limit on {}",
                root.display()
            ),
            Self::MountpointCrossed(entry) => {
                write!(
                    formatter,
                    "refusing to cross mountpoint during rmtree: {entry}"
                )
            }
            Self::RootChangedBeforeRename(root) => write!(
                formatter,
                "directory entry changed before rename: {}",
                root.display()
            ),
            Self::RootChangedBeforeRmdir(root) => write!(
                formatter,
                "directory entry changed before rmdir: {}",
                root.display()
            ),
            Self::TombstoneExists(tombstone) => write!(
                formatter,
                "refusing to replace existing tombstone: {}",
                tombstone.display()
            ),
        }
    }
}

impl fmt::Display for RmtreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafePath(reason) => reason.fmt(formatter),
            Self::Io(err) => err.fmt(formatter),
        }
    }
}

impl From<io::Error> for RmtreeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Exclusive advisory lockfile held via `flock(LOCK_EX | LOCK_NB)`.
///
/// Unlocks and closes the underlying file descriptor automatically on drop.
pub struct AdvisoryLock {
    fd: OwnedFd,
    path: NonRootAbsPath,
}

impl AdvisoryLock {
    /// Attempt to acquire a non-blocking exclusive advisory lock on `lock_path`.
    ///
    /// Opens an existing pre-provisioned regular file read-only first without `O_CREAT`
    /// (`flock(2)` accepts `O_RDONLY` on Linux and macOS, allowing `0640` group-readable
    /// lockfiles without granting write access) and falls back to creating the lockfile
    /// only on `ENOENT`.
    pub fn try_acquire(lock_path: &NonRootAbsPath) -> io::Result<Option<Self>> {
        match Self::try_acquire_existing(lock_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            outcome => return outcome,
        }
        fs::create_dir_all(lock_path.parent().as_path())?;
        Self::try_lock(
            lock_path,
            libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    }

    /// Same as `try_acquire` for a lockfile another program owns: `ENOENT` is an error, and
    /// neither the file nor its directory is created.
    pub fn try_acquire_existing(lock_path: &NonRootAbsPath) -> io::Result<Option<Self>> {
        Self::try_lock(
            lock_path,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    }

    fn try_lock(lock_path: &NonRootAbsPath, open_flags: libc::c_int) -> io::Result<Option<Self>> {
        let c_path = lock_path.as_abs().to_cstring();
        let mode: libc::c_uint = 0o600;
        // SAFETY: `c_path` is NUL-terminated; `mode`, which `open` reads only with `O_CREAT`,
        // is promoted `c_uint` for varargs.
        let raw_fd = unsafe { libc::open(c_path.as_ptr(), open_flags, mode) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `raw_fd` is a freshly opened owned file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let stat_buf = fstat_fd(fd.as_raw_fd())?;
        if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("lockfile is not a regular file: {}", lock_path.display()),
            ));
        }

        // SAFETY: `fd` is a valid open file descriptor.
        let lock_rc = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if lock_rc == 0 {
            return Ok(Some(Self {
                fd,
                path: lock_path.clone(),
            }));
        }

        let err = io::Error::last_os_error();
        let raw_errno = err.raw_os_error();
        if raw_errno == Some(libc::EWOULDBLOCK) || raw_errno == Some(libc::EAGAIN) {
            return Ok(None);
        }
        Err(err)
    }
}

impl Drop for AdvisoryLock {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is a valid open file descriptor owned by `self`.
        let unlock_rc = unsafe { libc::flock(self.fd.as_raw_fd(), libc::LOCK_UN) };
        if unlock_rc != 0 {
            let err = io::Error::last_os_error();
            eprintln!(
                "disk-cleanup: warning: failed to unlock {}: {err}",
                self.path.display()
            );
        }
    }
}

/// Exclusive advisory `flock` held on one Cargo lock file across re-check and deletion.
#[derive(Debug)]
struct HeldCargoLock {
    fd: OwnedFd,
    path: NonRootAbsPath,
}

impl Drop for HeldCargoLock {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is an open file descriptor owned exclusively by `self`.
        let unlock_rc = unsafe { libc::flock(self.fd.as_raw_fd(), libc::LOCK_UN) };
        if unlock_rc != 0 {
            let err = io::Error::last_os_error();
            eprintln!(
                "disk-cleanup: warning: failed to unlock {}: {err}",
                self.path.display()
            );
        }
    }
}

/// Every Cargo lock file found under one `target/`, each held exclusively until dropped.
///
/// May be empty: a `target/` with no lock file has no build that could hold one.
#[derive(Debug)]
pub struct HeldCargoLocks {
    // Read only by `Drop`: each guard releases its `flock` when this set is dropped.
    _locks: Vec<HeldCargoLock>,
}

#[cfg(test)]
impl HeldCargoLocks {
    pub fn len(&self) -> usize {
        self._locks.len()
    }
}

/// Outcome of locking every Cargo lock file under a `target/`.
#[derive(Debug)]
pub enum CargoTargetLocks {
    /// Every lock file found is held until the guard is dropped.
    Held(HeldCargoLocks),
    /// Another process (an active Cargo build) holds at least one lock.
    Locked,
    /// Opening a lock file or listing a build directory failed (`ELOOP`, `EACCES`, a FIFO or
    /// a directory in place of the file, etc.); fail closed.
    SymlinkOrUnreadable(io::Error),
    /// Unexpected `flock` error (e.g., `ENOLCK`); caller logs warning and fails closed.
    UnexpectedError(io::Error),
    /// More than `CARGO_LOCK_DIRS_MAX` directories to probe; fail closed.
    LimitExceeded,
}

/// Acquire every Cargo lock file in `target_dir` and in its directories up to
/// `CARGO_LOCK_DEPTH_MAX` levels down (`target/<profile>/`, `target/<triple>/<profile>/`).
///
/// Cargo locks each build directory, not `target/` itself, so holding only one lock leaves
/// every other profile free to start building during deletion. Returns as soon as one lock
/// is unavailable; the locks already taken are released on drop.
pub fn try_acquire_cargo_target_locks(target_dir: &NonRootAbsPath) -> CargoTargetLocks {
    let mut held = Vec::new();
    let mut level: Vec<NonRootAbsPath> = vec![target_dir.clone()];
    let mut dirs_count: usize = 1;

    for depth in 0..=CARGO_LOCK_DEPTH_MAX {
        let mut next_level = Vec::new();
        for dir in &level {
            for lock_name in CARGO_LOCK_FILE_NAMES {
                let lock_file = match dir.join_relative(Path::new(lock_name)) {
                    Ok(path) => path,
                    Err(err) => return CargoTargetLocks::SymlinkOrUnreadable(err),
                };
                match try_acquire_cargo_lock(&lock_file) {
                    CargoLockProbe::NoLockFile => {}
                    CargoLockProbe::Acquired(lock) => held.push(lock),
                    CargoLockProbe::Locked => return CargoTargetLocks::Locked,
                    CargoLockProbe::SymlinkOrUnreadable(err) => {
                        return CargoTargetLocks::SymlinkOrUnreadable(err);
                    }
                    CargoLockProbe::UnexpectedError(err) => {
                        return CargoTargetLocks::UnexpectedError(err);
                    }
                }
            }
            if depth == CARGO_LOCK_DEPTH_MAX {
                continue;
            }
            let entries = match fs::read_dir(dir.as_path()) {
                Ok(entries) => entries,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return CargoTargetLocks::SymlinkOrUnreadable(err),
            };
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => return CargoTargetLocks::SymlinkOrUnreadable(err),
                };
                // `DirEntry::file_type` does not follow symlinks, so a symlinked
                // directory is never probed.
                let is_dir = match entry.file_type() {
                    Ok(file_type) => file_type.is_dir(),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return CargoTargetLocks::SymlinkOrUnreadable(err),
                };
                if !is_dir {
                    continue;
                }
                dirs_count = dirs_count.saturating_add(1);
                if dirs_count > CARGO_LOCK_DIRS_MAX {
                    return CargoTargetLocks::LimitExceeded;
                }
                let child_name = match EntryName::try_from_os_str(&entry.file_name()) {
                    Ok(name) => name,
                    Err(err) => return CargoTargetLocks::SymlinkOrUnreadable(err),
                };
                match dir.join_entry(&child_name) {
                    Ok(child) => next_level.push(child),
                    Err(err) => return CargoTargetLocks::SymlinkOrUnreadable(err),
                }
            }
        }
        level = next_level;
    }

    CargoTargetLocks::Held(HeldCargoLocks { _locks: held })
}

/// Outcome of attempting to acquire an exclusive `flock` on one Cargo lock file.
#[derive(Debug)]
enum CargoLockProbe {
    /// The lock file does not exist.
    NoLockFile,
    /// Exclusive lock acquired and held until the guard is dropped.
    Acquired(HeldCargoLock),
    /// Another process (active Cargo build) holds the lock.
    Locked,
    /// Opening the lock file failed (`ELOOP` symlink, `EACCES` unreadable, etc.); fail closed.
    SymlinkOrUnreadable(io::Error),
    /// Unexpected `flock` error (e.g., `ENOLCK`); fail closed.
    UnexpectedError(io::Error),
}

/// Acquire an exclusive non-blocking `flock` on `lock_file` without following symlinks.
fn try_acquire_cargo_lock(lock_file: &NonRootAbsPath) -> CargoLockProbe {
    let c_path = lock_file.as_abs().to_cstring();
    // `O_NONBLOCK` prevents blocking indefinitely if `.cargo-lock` is replaced with a FIFO.
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `c_path` is a valid NUL-terminated path and `O_CREAT` is not set.
    let raw_fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return CargoLockProbe::NoLockFile;
        }
        return CargoLockProbe::SymlinkOrUnreadable(err);
    }
    assert!(raw_fd >= 0, "open returned negative fd");

    // SAFETY: `raw_fd` is a freshly opened owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let stat_buf = match fstat_fd(fd.as_raw_fd()) {
        Ok(stat) => stat,
        Err(err) => return CargoLockProbe::SymlinkOrUnreadable(err),
    };
    if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return CargoLockProbe::SymlinkOrUnreadable(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cargo lock is not a regular file: {}", lock_file.display()),
        ));
    }

    // SAFETY: `fd` is open and valid.
    let rc = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return CargoLockProbe::Acquired(HeldCargoLock {
            fd,
            path: lock_file.clone(),
        });
    }

    let err = io::Error::last_os_error();
    let raw_errno = err.raw_os_error();
    if raw_errno == Some(libc::EAGAIN)
        || raw_errno == Some(libc::EWOULDBLOCK)
        || raw_errno == Some(libc::EACCES)
    {
        return CargoLockProbe::Locked;
    }
    CargoLockProbe::UnexpectedError(err)
}

/// Outcome of `dirfd`-anchored verification and unlinking of a stale Nix `result*` symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlinkStaleLinkOutcome {
    Removed { mtime_ns: i128 },
    SkippedGone,
    SkippedNotSymlink,
    SkippedFresh,
    SkippedNonNixTarget,
}

/// Re-verify symlink type, mtime, and `/nix/store/...` target relative to an
/// `O_NOFOLLOW`-walked parent `dirfd`, then `unlinkat` the entry.
pub fn verify_and_unlink_stale_nix_symlink(
    projects_root: &AbsPath,
    link_path: &NonRootAbsPath,
    mtime_max_ns: i128,
) -> io::Result<UnlinkStaleLinkOutcome> {
    let parent_abs = link_path.parent();
    let rel_parent = parent_abs
        .as_path()
        .strip_prefix(projects_root.as_path())
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "symlink {} is outside projects root {}",
                    link_path.display(),
                    projects_root.display()
                ),
            )
        })?;

    let parent_fd = match open_dir_nofollow_from(projects_root, rel_parent) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(UnlinkStaleLinkOutcome::SkippedGone);
        }
        Err(err) => return Err(err),
    };
    let link_name = link_path.file_name();
    let link_stat = match fstatat_nofollow(parent_fd.as_raw_fd(), &link_name) {
        Ok(stat) => stat,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(UnlinkStaleLinkOutcome::SkippedGone);
        }
        Err(err) => return Err(err),
    };
    if (link_stat.st_mode & libc::S_IFMT) != libc::S_IFLNK {
        return Ok(UnlinkStaleLinkOutcome::SkippedNotSymlink);
    }

    let refreshed_mtime_ns = stat_mtime_ns(&link_stat);
    if refreshed_mtime_ns > mtime_max_ns {
        return Ok(UnlinkStaleLinkOutcome::SkippedFresh);
    }

    let mut target_prefix_buf = [0u8; 64];
    let target_len =
        match readlinkat_prefix(parent_fd.as_raw_fd(), &link_name, &mut target_prefix_buf) {
            Ok(len) => len,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(UnlinkStaleLinkOutcome::SkippedGone);
            }
            Err(err) => return Err(err),
        };
    let target_prefix = target_prefix_buf
        .get(..target_len)
        .expect("target_len <= target_prefix_buf.len()");
    if target_prefix.len() <= b"/nix/store/".len() || !target_prefix.starts_with(b"/nix/store/") {
        return Ok(UnlinkStaleLinkOutcome::SkippedNonNixTarget);
    }

    // SAFETY: `parent_fd` is open and `link_name` is a validated NUL-terminated component.
    let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), link_name.as_cstr().as_ptr(), 0) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(UnlinkStaleLinkOutcome::SkippedGone);
        }
        return Err(err);
    }
    Ok(UnlinkStaleLinkOutcome::Removed {
        mtime_ns: refreshed_mtime_ns,
    })
}

/// Read up to `buf.len()` bytes from a regular file without following symlinks.
///
/// Returns `Ok(None)` if the path does not exist, is a symlink, or is not a
/// regular file.
pub fn read_regular_prefix_nofollow(
    path: &NonRootAbsPath,
    buf: &mut [u8],
) -> io::Result<Option<usize>> {
    assert!(!buf.is_empty(), "read buffer must be non-empty");

    let c_path = path.as_abs().to_cstring();
    // `O_NONBLOCK` prevents blocking indefinitely on FIFOs before the `S_IFREG` check below.
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `c_path` is NUL-terminated and `O_CREAT` is not set.
    let raw_fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        let raw_errno = err.raw_os_error();
        if err.kind() == io::ErrorKind::NotFound
            || raw_errno == Some(libc::ELOOP)
            || raw_errno == Some(libc::EMLINK)
            || raw_errno == Some(libc::EISDIR)
            || raw_errno == Some(libc::ENXIO)
        {
            return Ok(None);
        }
        return Err(err);
    }

    // SAFETY: `raw_fd` is a freshly opened owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let stat_buf = fstat_fd(fd.as_raw_fd())?;
    if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Ok(None);
    }

    let mut bytes_read_total: usize = 0;
    // Bounded loop: at most `buf.len() * 2 + 16` iterations (allowing bounded EINTR retries).
    let iterations_max = buf.len().saturating_mul(2).saturating_add(16);
    for _ in 0..iterations_max {
        if bytes_read_total >= buf.len() {
            break;
        }
        let target_slice = match buf.get_mut(bytes_read_total..) {
            Some(slice) => slice,
            None => break,
        };
        // SAFETY: `fd` is valid and `target_slice` is valid writable memory.
        let read_rc = unsafe {
            libc::read(
                fd.as_raw_fd(),
                target_slice.as_mut_ptr().cast::<libc::c_void>(),
                target_slice.len(),
            )
        };
        if read_rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if read_rc == 0 {
            break;
        }
        let Ok(chunk_bytes) = usize::try_from(read_rc) else {
            panic!("non-negative read return fits usize");
        };
        let Some(next_total) = bytes_read_total.checked_add(chunk_bytes) else {
            panic!("bytes_read_total overflow");
        };
        bytes_read_total = next_total;
    }

    assert!(bytes_read_total <= buf.len());
    Ok(Some(bytes_read_total))
}

pub fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

pub fn real_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// Look up a user account by name via reentrant `getpwnam_r`.
pub fn passwd_by_name(user_name: &UserName) -> io::Result<Option<PasswdEntry>> {
    let c_name = user_name.to_cstring();
    lookup_passwd_with_retry(|pwd_ptr, buf_ptr, buf_len, result_ptr| {
        // SAFETY: `c_name` and all output pointers are valid with matching `buf_len`.
        unsafe { libc::getpwnam_r(c_name.as_ptr(), pwd_ptr, buf_ptr, buf_len, result_ptr) }
    })
}

/// Look up a user account by UID via reentrant `getpwuid_r`.
pub fn passwd_by_uid(uid: u32) -> io::Result<Option<PasswdEntry>> {
    lookup_passwd_with_retry(|pwd_ptr, buf_ptr, buf_len, result_ptr| {
        // SAFETY: All output pointers are valid with matching `buf_len`.
        unsafe { libc::getpwuid_r(uid, pwd_ptr, buf_ptr, buf_len, result_ptr) }
    })
}

fn lookup_passwd_with_retry<F>(mut call: F) -> io::Result<Option<PasswdEntry>>
where
    F: FnMut(*mut libc::passwd, *mut libc::c_char, usize, *mut *mut libc::passwd) -> libc::c_int,
{
    let mut buffer_size_bytes = PASSWD_BUFFER_BYTES_INITIAL;
    for _ in 0..8 {
        assert!(buffer_size_bytes > 0);
        assert!(buffer_size_bytes <= PASSWD_BUFFER_BYTES_MAX);
        let mut pwd = MaybeUninit::<libc::passwd>::uninit();
        let mut storage = vec![0u8; buffer_size_bytes];
        let mut result_ptr: *mut libc::passwd = ptr::null_mut();

        let rc = call(
            pwd.as_mut_ptr(),
            storage.as_mut_ptr().cast::<libc::c_char>(),
            storage.len(),
            &mut result_ptr,
        );

        if rc == libc::ERANGE {
            let next_size = buffer_size_bytes.saturating_mul(2);
            if next_size > PASSWD_BUFFER_BYTES_MAX {
                return Err(io::Error::from_raw_os_error(libc::ERANGE));
            }
            buffer_size_bytes = next_size;
            continue;
        }
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        if result_ptr.is_null() {
            return Ok(None);
        }

        // SAFETY: `result_ptr` is non-null and points to `pwd` populated by the lookup call.
        let entry = unsafe { extract_passwd_entry(&*result_ptr)? };
        return Ok(Some(entry));
    }

    Err(io::Error::from_raw_os_error(libc::ERANGE))
}

unsafe fn extract_passwd_entry(pwd: &libc::passwd) -> io::Result<PasswdEntry> {
    if pwd.pw_name.is_null() || pwd.pw_dir.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "passwd entry has null name or home directory",
        ));
    }
    // SAFETY: Checked non-null; `getpwnam_r`/`getpwuid_r` populate NUL-terminated C strings.
    let name_bytes = unsafe { CStr::from_ptr(pwd.pw_name) }.to_bytes();
    let dir_bytes = unsafe { CStr::from_ptr(pwd.pw_dir) }.to_bytes();
    let raw_name = String::from_utf8(name_bytes.to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "passwd username is not UTF-8"))?;
    let name = UserName::try_new(raw_name)
        .map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, format!("passwd: {msg}")))?;
    let raw_home = PathBuf::from(OsString::from_vec(dir_bytes.to_vec()));
    let home_dir = AbsPath::from_absolute(&raw_home).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("passwd entry has invalid home directory: {err}"),
        )
    })?;

    Ok(PasswdEntry {
        name,
        uid: pwd.pw_uid,
        gid: pwd.pw_gid,
        home_dir,
    })
}

/// Resolve supplementary group IDs for `user_name` via `getgrouplist`.
pub fn user_groups(user_name: &UserName, primary_gid: u32) -> io::Result<Vec<u32>> {
    let c_name = user_name.to_cstring();

    #[cfg(target_os = "macos")]
    type GroupElem = libc::c_int;
    #[cfg(not(target_os = "macos"))]
    type GroupElem = libc::gid_t;

    // On macOS, `getgrouplist` uses `c_int` (`i32`) to carry unsigned 32-bit `gid_t` values
    // (such as `nogroup` = 4294967294 = -2i32), so preserve the bit pattern via `cast_signed`/`cast_unsigned`.
    #[cfg(target_os = "macos")]
    let base_gid: GroupElem = primary_gid.cast_signed();
    #[cfg(not(target_os = "macos"))]
    let base_gid: GroupElem = primary_gid;

    let mut capacity: usize = 64;
    for _ in 0..2 {
        assert!(capacity > 0);
        assert!(capacity <= USER_GROUPS_MAX);
        let mut raw_groups: Vec<GroupElem> = vec![0; capacity];
        let Ok(mut count) = libc::c_int::try_from(capacity) else {
            panic!("capacity fits c_int");
        };

        // SAFETY: `c_name`, `raw_groups`, and `count` are valid and match `capacity`.
        let rc = unsafe {
            libc::getgrouplist(
                c_name.as_ptr(),
                base_gid,
                raw_groups.as_mut_ptr(),
                &mut count,
            )
        };

        if rc >= 0 {
            let actual_len = usize::try_from(count).unwrap_or(0).min(raw_groups.len());
            let mut result = Vec::with_capacity(actual_len);
            for raw_gid in raw_groups.into_iter().take(actual_len) {
                #[cfg(target_os = "macos")]
                result.push(raw_gid.cast_unsigned());
                #[cfg(not(target_os = "macos"))]
                result.push(raw_gid);
            }
            let max_groups = platform_ngroups_max();
            cap_groups_for_setgroups(&mut result, max_groups, primary_gid);
            assert!(result.len() <= max_groups);
            return Ok(result);
        }

        let needed = usize::try_from(count).unwrap_or(USER_GROUPS_MAX);
        capacity = needed.clamp(capacity.saturating_add(1), USER_GROUPS_MAX);
    }

    Err(io::Error::other(format!(
        "getgrouplist exceeded {USER_GROUPS_MAX} groups limit"
    )))
}

/// Configure a `Command`'s `pre_exec` hook to isolate the child in its own process
/// group (`setpgid(0, 0)`) and, when requested, drop privileges (`setgroups` ->
/// `setgid` -> `setuid`) atomically before `execve`.
pub fn configure_child_pre_exec(cmd: &mut Command, privilege_drop: Option<&PrivilegeDrop>) {
    let drop_spec =
        privilege_drop.map(|cfg| (cfg.user_uid.get(), cfg.group_gid, cfg.extra_groups.clone()));

    // SAFETY: The closure calls only async-signal-safe POSIX functions
    // (`setpgid`, `setgroups`, `setgid`, `setuid`) and performs no heap allocations.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }

            if let Some((user_uid, group_gid, ref groups)) = drop_spec {
                #[cfg(target_os = "macos")]
                let groups_rc = {
                    let len_cint = libc::c_int::try_from(groups.len())
                        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
                    libc::setgroups(len_cint, groups.as_ptr())
                };
                #[cfg(not(target_os = "macos"))]
                let groups_rc = libc::setgroups(groups.len(), groups.as_ptr());

                if groups_rc != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setgid(group_gid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setuid(user_uid) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

/// Send `SIGKILL` to the process group led by `child_pid` (ignoring `ESRCH`).
pub fn kill_process_group(child_pid: u32) -> io::Result<()> {
    let Ok(pid_t) = libc::pid_t::try_from(child_pid) else {
        return Ok(());
    };
    if pid_t <= 0 {
        return Ok(());
    }
    let Some(neg_pid) = pid_t.checked_neg() else {
        return Ok(());
    };
    // SAFETY: `neg_pid < 0` targets the dedicated process group created by `setpgid(0, 0)`.
    let rc = unsafe { libc::kill(neg_pid, libc::SIGKILL) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err);
        }
    }
    Ok(())
}

/// Query filesystem block statistics and device ID for `path`.
pub fn statvfs_path(path: &AbsPath) -> io::Result<FilesystemStat> {
    let metadata = fs::metadata(path.as_path())?;
    let device_id = std::os::unix::fs::MetadataExt::dev(&metadata);

    let c_path = path.to_cstring();
    let mut vfs = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c_path` is NUL-terminated and `vfs` is a valid out-pointer.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), vfs.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `statvfs` returned 0, so `vfs` is initialized.
    let vfs = unsafe { vfs.assume_init() };

    // `fsblkcnt_t` is `u32` on macOS and `u64` on Linux; `u64::from` handles both without `as`.
    #[allow(clippy::useless_conversion)]
    let raw_frsize = u64::from(vfs.f_frsize);
    #[allow(clippy::useless_conversion)]
    let raw_bsize = u64::from(vfs.f_bsize);
    let fragment_size_bytes = NonZeroU64::new(raw_frsize)
        .or_else(|| NonZeroU64::new(raw_bsize))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "statvfs returned zero block and fragment size",
            )
        })?;
    #[allow(clippy::useless_conversion)]
    let blocks_total = u64::from(vfs.f_blocks);
    #[allow(clippy::useless_conversion)]
    let blocks_free = u64::from(vfs.f_bfree);
    #[allow(clippy::useless_conversion)]
    let blocks_available = u64::from(vfs.f_bavail);

    Ok(FilesystemStat {
        device_id,
        fragment_size_bytes,
        blocks_total,
        blocks_free,
        blocks_available,
    })
}

/// Check whether a process with `pid` is alive.
pub fn is_pid_alive(pid: NonZeroU32) -> bool {
    if Path::new("/proc").is_dir() {
        return PathBuf::from(format!("/proc/{pid}")).exists();
    }
    let Ok(pid_t) = libc::pid_t::try_from(pid.get()) else {
        return false;
    };
    assert!(pid_t > 0, "pid_t must be positive before kill(pid, 0)");

    // SAFETY: `signal = 0` checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid_t, 0) };
    if rc == 0 {
        return true;
    }
    let err = io::Error::last_os_error();
    // `EPERM` means the process exists but belongs to another user.
    err.raw_os_error() == Some(libc::EPERM)
}

/// Set `O_NONBLOCK` on a file descriptor.
pub fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    assert!(fd >= 0, "fd must be non-negative");
    // SAFETY: `fd` is a valid open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is valid and `flags | O_NONBLOCK` preserves existing flags.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Wait for readiness on up to 2 file descriptors using POSIX `poll`.
pub fn poll_fds(fds: &mut [libc::pollfd], timeout_ms: i32) -> io::Result<usize> {
    assert!(!fds.is_empty(), "poll_fds requires at least one fd");
    assert!(fds.len() <= 2, "poll_fds only supports up to 2 streams");
    assert!(timeout_ms >= 0, "timeout_ms must be non-negative");

    let Ok(nfds) = libc::nfds_t::try_from(fds.len()) else {
        panic!("pollfd count fits nfds_t");
    };
    // SAFETY: `fds` points to `nfds` valid `pollfd` entries.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout_ms) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let Ok(ready) = usize::try_from(rc) else {
        panic!("non-negative poll return fits usize");
    };
    Ok(ready)
}

/// Non-blocking read from a raw file descriptor into `buf`.
pub fn read_fd_nonblocking(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    assert!(fd >= 0, "fd must be non-negative");
    assert!(!buf.is_empty(), "read buffer must be non-empty");

    // SAFETY: `fd` is valid and `buf` is valid writable memory.
    let rc = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let Ok(bytes_read) = usize::try_from(rc) else {
        panic!("non-negative read return fits usize");
    };
    assert!(bytes_read <= buf.len(), "read exceeded buffer length");
    Ok(bytes_read)
}

/// Format current local wall-clock time as `YYYY-MM-DD HH:MM:SS`.
pub fn format_local_timestamp() -> String {
    // SAFETY: `time(NULL)` returns current epoch seconds.
    let now: libc::time_t = unsafe { libc::time(ptr::null_mut()) };
    let mut tm = MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `now` and `tm` are valid pointers; `localtime_r` is thread-safe.
    let ptr = unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) };
    if ptr.is_null() {
        let fallback = format!("{now}");
        assert!(!fallback.is_empty());
        return fallback;
    }
    // SAFETY: `localtime_r` returned non-null, initializing `tm`.
    let tm = unsafe { tm.assume_init() };
    assert!((0..=11).contains(&tm.tm_mon), "tm_mon out of range");
    assert!((1..=31).contains(&tm.tm_mday), "tm_mday out of range");
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
    )
}

/// A directory pinned under a verified parent `dirfd` (`O_DIRECTORY | O_NOFOLLOW`),
/// allowing callers to inspect the exact opened inode before deleting it without
/// re-opening by pathname.
pub struct OpenedRmtreeDir {
    top_parent_fd: OwnedFd,
    root_fd: OwnedFd,
    root_name: EntryName,
    root_stat: DirEntryStat,
    display_root: NonRootAbsPath,
}

impl OpenedRmtreeDir {
    /// Open `target` under `anchor_root` with `O_DIRECTORY | O_NOFOLLOW`.
    ///
    /// Returns `Ok(None)` if `target` (or an intermediate parent) vanished (`ENOENT`),
    /// `Err(RmtreeError::UnsafePath(_))` on forbidden paths or symlink/non-directory swaps,
    /// and `Ok(Some(_))` with the pinned directory descriptor on success.
    pub fn open_under(
        anchor_root: &AbsPath,
        target: &NonRootAbsPath,
    ) -> Result<Option<Self>, RmtreeError> {
        check_not_forbidden_delete(target)?;

        let parent_abs = target.parent();
        let rel_parent = parent_abs
            .as_path()
            .strip_prefix(anchor_root.as_path())
            .map_err(|_| {
                RmtreeError::UnsafePath(UnsafeReason::OutsideAnchor {
                    target: target.clone(),
                    anchor: anchor_root.clone(),
                })
            })?;
        let top_parent_fd = match open_dir_nofollow_from(anchor_root, rel_parent) {
            Ok(fd) => fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err)
                if err.raw_os_error() == Some(libc::ELOOP)
                    || err.raw_os_error() == Some(libc::ENOTDIR) =>
            {
                return Err(RmtreeError::UnsafePath(UnsafeReason::SymlinkedParent(
                    target.clone(),
                )));
            }
            Err(err) => return Err(RmtreeError::Io(err)),
        };

        let root_name = target.file_name();
        let root_fd =
            match open_subdir_nofollow(top_parent_fd.as_raw_fd(), &root_name, target.as_path()) {
                Ok(fd) => fd,
                Err(RmtreeError::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };
        let raw_stat = fstat_fd(root_fd.as_raw_fd())?;
        let root_stat = stat_to_entry_stat(&raw_stat);

        Ok(Some(Self {
            top_parent_fd,
            root_fd,
            root_name,
            root_stat,
            display_root: target.clone(),
        }))
    }

    pub const fn stat(&self) -> DirEntryStat {
        self.root_stat
    }

    /// The path this directory had when opened, or its tombstone path after a rename.
    pub const fn display_path(&self) -> &NonRootAbsPath {
        &self.display_root
    }

    /// Rename this pinned `target/` to `TARGET_TOMBSTONE_NAME` beside it, never replacing an
    /// existing entry, and return the same pinned directory under its new name.
    ///
    /// `_locks` proves every Cargo lock under the directory is held, so no build is running
    /// at the moment of the rename. A build that starts afterwards creates a fresh `target/`
    /// instead of writing into the tree being deleted, and a delete that stops partway leaves
    /// a directory that the next scan reclaims by name, without needing any Cargo marker.
    pub fn rename_to_tombstone(self, _locks: &HeldCargoLocks) -> Result<Self, RmtreeError> {
        self.rename_to_tombstone_unchecked()
    }

    /// Emergency-floor variant of `rename_to_tombstone`: renames while a Cargo build may hold
    /// its locks. The build loses its `target/` and fails or rebuilds from scratch; files it
    /// still writes land in the tombstone, and a delete they interrupt is retried next run.
    pub fn rename_to_tombstone_during_build(self) -> Result<Self, RmtreeError> {
        self.rename_to_tombstone_unchecked()
    }

    fn rename_to_tombstone_unchecked(self) -> Result<Self, RmtreeError> {
        let tombstone_name = EntryName::try_from_bytes(TARGET_TOMBSTONE_NAME.as_bytes())?;
        let display_tombstone = self.display_root.parent().join_entry(&tombstone_name)?;
        let parent_fd = self.top_parent_fd.as_raw_fd();

        if !entry_is_pinned_dir(parent_fd, &self.root_name, self.root_stat)? {
            return Err(RmtreeError::UnsafePath(
                UnsafeReason::RootChangedBeforeRename(self.display_root),
            ));
        }
        if let Err(err) = rename_noreplace_at(parent_fd, &self.root_name, &tombstone_name) {
            if err.raw_os_error() == Some(libc::EEXIST) {
                return Err(RmtreeError::UnsafePath(UnsafeReason::TombstoneExists(
                    display_tombstone,
                )));
            }
            return Err(RmtreeError::Io(err));
        }
        // A rename swap between the check above and `rename` would have moved an uninspected
        // directory; move it back under its own name and refuse.
        if !entry_is_pinned_dir(parent_fd, &tombstone_name, self.root_stat)? {
            if let Err(err) = rename_noreplace_at(parent_fd, &tombstone_name, &self.root_name) {
                eprintln!(
                    "disk-cleanup: warning: could not rename {} back: {err}",
                    display_tombstone.display()
                );
            }
            return Err(RmtreeError::UnsafePath(
                UnsafeReason::RootChangedBeforeRename(self.display_root),
            ));
        }

        Ok(Self {
            root_name: tombstone_name,
            display_root: display_tombstone,
            ..self
        })
    }

    /// Open a fresh rewound `OpenDir` stream over this pinned directory descriptor.
    pub fn dup_open_dir(&self) -> io::Result<OpenDir> {
        OpenDir::from_dup_fd(self.root_fd.as_raw_fd())
    }

    /// Delete this exact pinned directory tree, verifying `(st_dev, st_ino)` before final `rmdir`.
    pub fn remove_all(self) -> Result<(), RmtreeError> {
        safe_rmtree_opened_dir(
            self.top_parent_fd,
            self.root_fd,
            self.root_name,
            self.root_stat,
            &self.display_root,
            RMDIR_BATCH_MAX,
        )
    }
}

/// Delete a real directory tree iteratively using `dirfd` and `O_NOFOLLOW`.
///
/// Never follows symlinks, never crosses filesystem mountpoints, never chmods
/// the parent directory of `root`, and bounds depth and total entry count.
#[cfg(test)]
pub fn safe_rmtree(root: &NonRootAbsPath) -> Result<(), RmtreeError> {
    safe_rmtree_with_batch_max(root, RMDIR_BATCH_MAX)
}

struct RmDirFrame {
    name: EntryName,
    dir_fd: OwnedFd,
    depth: usize,
    chmod_done: bool,
    pending_subdirs: Vec<EntryName>,
}

/// Same as `safe_rmtree` with an explicit per-scan batch cap (bounded by `RMDIR_BATCH_MAX`).
#[cfg(test)]
pub fn safe_rmtree_with_batch_max(
    root: &NonRootAbsPath,
    batch_max: usize,
) -> Result<(), RmtreeError> {
    assert!(batch_max > 0, "batch_max must be positive");
    assert!(
        batch_max <= RMDIR_BATCH_MAX,
        "batch_max exceeds RMDIR_BATCH_MAX"
    );

    check_not_forbidden_delete(root)?;
    let parent_path = root.parent();
    let top_parent_fd = open_dir_path(&parent_path)?;
    safe_rmtree_from_parent_fd(top_parent_fd, root.file_name(), root, batch_max)
}

fn check_not_forbidden_delete(target: &NonRootAbsPath) -> Result<(), RmtreeError> {
    if target.as_abs().is_forbidden_delete_path() {
        return Err(RmtreeError::UnsafePath(UnsafeReason::SystemPath(
            target.clone(),
        )));
    }
    let parent_path = target.parent();
    if let Ok(resolved_parent) = fs::canonicalize(parent_path.as_path()) {
        let resolved_target = resolved_parent.join(target.file_name().as_os_str());
        if let Ok(resolved_abs) = AbsPath::from_absolute(&resolved_target)
            && resolved_abs.is_forbidden_delete_path()
        {
            return Err(RmtreeError::UnsafePath(UnsafeReason::ResolvedSystemPath(
                resolved_abs,
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
fn safe_rmtree_from_parent_fd(
    top_parent_fd: OwnedFd,
    root_name: EntryName,
    display_root: &NonRootAbsPath,
    batch_max: usize,
) -> Result<(), RmtreeError> {
    let root_fd = open_subdir_nofollow(
        top_parent_fd.as_raw_fd(),
        &root_name,
        display_root.as_path(),
    )?;
    let root_stat = stat_to_entry_stat(&fstat_fd(root_fd.as_raw_fd())?);
    safe_rmtree_opened_dir(
        top_parent_fd,
        root_fd,
        root_name,
        root_stat,
        display_root,
        batch_max,
    )
}

fn safe_rmtree_opened_dir(
    top_parent_fd: OwnedFd,
    root_fd: OwnedFd,
    root_name: EntryName,
    root_stat: DirEntryStat,
    display_root: &NonRootAbsPath,
    batch_max: usize,
) -> Result<(), RmtreeError> {
    let root_device_id = root_stat.device_id;

    let mut stack: Vec<RmDirFrame> = Vec::with_capacity(WALK_DEPTH_MAX);
    stack.push(RmDirFrame {
        name: root_name,
        dir_fd: root_fd,
        depth: 0,
        chmod_done: false,
        pending_subdirs: Vec::new(),
    });

    let mut entries_processed_count: usize = 0;
    let mut iterations_count: usize = 0;
    let iterations_max = TREE_WALK_ENTRIES_MAX.saturating_mul(2).saturating_add(1024);

    while !stack.is_empty() {
        iterations_count = iterations_count.saturating_add(1);
        if iterations_count > iterations_max {
            return Err(RmtreeError::UnsafePath(UnsafeReason::IterationsExceeded(
                display_root.clone(),
            )));
        }
        assert!(
            stack.len() <= WALK_DEPTH_MAX,
            "safe_rmtree stack exceeded WALK_DEPTH_MAX"
        );

        let next_subdir = {
            let frame = stack.last_mut().expect("stack is non-empty");
            if !frame.chmod_done {
                ensure_dir_fd_writable(frame.dir_fd.as_raw_fd())?;
                frame.chmod_done = true;
            }
            frame.pending_subdirs.pop()
        };

        if let Some(subdir_name) = next_subdir {
            let (parent_dir_fd, next_depth) = {
                let frame = stack.last().expect("stack is non-empty");
                (frame.dir_fd.as_raw_fd(), frame.depth + 1)
            };
            if next_depth >= WALK_DEPTH_MAX {
                return Err(RmtreeError::UnsafePath(UnsafeReason::DepthExceeded(
                    display_root.clone(),
                )));
            }

            let subdir_fd = match open_subdir_nofollow(
                parent_dir_fd,
                &subdir_name,
                Path::new(subdir_name.as_os_str()),
            ) {
                Ok(fd) => fd,
                Err(RmtreeError::Io(err)) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let subdir_stat = fstat_fd(subdir_fd.as_raw_fd())?;
            if dev_to_u64(subdir_stat.st_dev) != root_device_id {
                return Err(RmtreeError::UnsafePath(UnsafeReason::MountpointCrossed(
                    subdir_name,
                )));
            }

            stack.push(RmDirFrame {
                name: subdir_name,
                dir_fd: subdir_fd,
                depth: next_depth,
                chmod_done: false,
                pending_subdirs: Vec::new(),
            });
            continue;
        }

        // Read one bounded batch with a duplicated DIR* stream and close it
        // BEFORE unlinking entries (safe on both ext4 and APFS).
        let current_fd = stack.last().expect("stack is non-empty").dir_fd.as_raw_fd();
        let batch = read_dir_batch(current_fd, root_device_id, batch_max)?;

        for file_name in &batch.files {
            count_rmtree_entry(&mut entries_processed_count, display_root)?;
            unlinkat_entry(current_fd, file_name, 0)?;
        }

        if !batch.subdirs.is_empty() {
            let frame = stack.last_mut().expect("stack is non-empty");
            frame.pending_subdirs = batch.subdirs;
            continue;
        }

        if batch.files.is_empty() {
            let popped = stack.pop().expect("stack is non-empty");
            // Close the directory fd explicitly before rmdir on its parent.
            drop(popped.dir_fd);

            count_rmtree_entry(&mut entries_processed_count, display_root)?;
            if stack.is_empty() {
                // Re-verify `(st_dev, st_ino)` on the top-level directory name before `rmdir`
                // so a concurrent rename swap cannot remove an uninspected replacement directory.
                match entry_is_pinned_dir(top_parent_fd.as_raw_fd(), &popped.name, root_stat) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(RmtreeError::UnsafePath(
                            UnsafeReason::RootChangedBeforeRmdir(display_root.clone()),
                        ));
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(err) => return Err(RmtreeError::Io(err)),
                }
                rmdirat_entry(top_parent_fd.as_raw_fd(), &popped.name)?;
            } else {
                let parent_fd = stack
                    .last()
                    .expect("stack verified non-empty")
                    .dir_fd
                    .as_raw_fd();
                rmdirat_entry(parent_fd, &popped.name)?;
            }
        }
    }

    Ok(())
}

fn count_rmtree_entry(
    entries_processed_count: &mut usize,
    display_root: &NonRootAbsPath,
) -> Result<(), RmtreeError> {
    *entries_processed_count = entries_processed_count.saturating_add(1);
    if *entries_processed_count > TREE_WALK_ENTRIES_MAX {
        return Err(RmtreeError::UnsafePath(UnsafeReason::EntriesExceeded(
            display_root.clone(),
        )));
    }
    Ok(())
}

/// Whether `name` under `parent_fd` is still the directory pinned as `pinned`
/// (same `st_dev` and `st_ino`, not followed if it is a symlink).
fn entry_is_pinned_dir(
    parent_fd: RawFd,
    name: &EntryName,
    pinned: DirEntryStat,
) -> io::Result<bool> {
    let current = stat_to_entry_stat(&fstatat_nofollow(parent_fd, name)?);
    Ok(current.is_dir && current.device_id == pinned.device_id && current.ino == pinned.ino)
}

/// Rename `from` to `to` inside `dir_fd`, failing with `EEXIST` instead of replacing `to`.
#[cfg(target_os = "macos")]
fn rename_noreplace_at(dir_fd: RawFd, from: &EntryName, to: &EntryName) -> io::Result<()> {
    assert!(dir_fd >= 0);
    // SAFETY: `dir_fd` is open and both names are validated NUL-terminated components.
    let rc = unsafe {
        libc::renameatx_np(
            dir_fd,
            from.as_cstr().as_ptr(),
            dir_fd,
            to.as_cstr().as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Rename `from` to `to` inside `dir_fd`, failing with `EEXIST` instead of replacing `to`.
#[cfg(not(target_os = "macos"))]
fn rename_noreplace_at(dir_fd: RawFd, from: &EntryName, to: &EntryName) -> io::Result<()> {
    assert!(dir_fd >= 0);
    // SAFETY: `dir_fd` is open and both names are validated NUL-terminated components.
    let rc = unsafe {
        libc::renameat2(
            dir_fd,
            from.as_cstr().as_ptr(),
            dir_fd,
            to.as_cstr().as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Safe stat summary for `dirfd`-anchored read-only directory inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntryStat {
    pub is_dir: bool,
    pub uid: u32,
    pub mtime_ns: i128,
    pub blocks: u64,
    pub nlink: u64,
    pub device_id: u64,
    pub ino: u64,
}

fn stat_to_entry_stat(stat_buf: &libc::stat) -> DirEntryStat {
    #[allow(clippy::useless_conversion)]
    let nlink = u64::from(stat_buf.st_nlink);
    #[allow(clippy::useless_conversion)]
    let ino = u64::from(stat_buf.st_ino);
    let blocks = u64::try_from(stat_buf.st_blocks).unwrap_or(0);
    DirEntryStat {
        is_dir: (stat_buf.st_mode & libc::S_IFMT) == libc::S_IFDIR,
        uid: stat_buf.st_uid,
        mtime_ns: stat_mtime_ns(stat_buf),
        blocks,
        nlink,
        device_id: dev_to_u64(stat_buf.st_dev),
        ino,
    }
}

/// Safe RAII directory stream anchored to a `dirfd` opened with `O_DIRECTORY | O_NOFOLLOW`.
pub struct OpenDir {
    stream: DirStream,
}

impl OpenDir {
    fn from_owned_fd(fd: OwnedFd) -> io::Result<Self> {
        let transferred_fd = fd.into_raw_fd();
        // SAFETY: `transferred_fd` transfers ownership into `fdopendir` on success.
        let raw_dir = unsafe { libc::fdopendir(transferred_fd) };
        if raw_dir.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so we still own `transferred_fd`; drop via RAII.
            let _reclaimed = unsafe { OwnedFd::from_raw_fd(transferred_fd) };
            return Err(err);
        }
        Ok(Self {
            stream: DirStream { ptr: raw_dir },
        })
    }

    /// Duplicate an open directory descriptor into a fresh rewound `OpenDir` stream
    /// without transferring ownership of `dir_fd`.
    pub fn from_dup_fd(dir_fd: RawFd) -> io::Result<Self> {
        assert!(dir_fd >= 0);
        // SAFETY: `dir_fd` is a valid open directory descriptor.
        let dup_raw_fd = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup_raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `dup_raw_fd` is a freshly duplicated owned file descriptor.
        let owned_dup = unsafe { OwnedFd::from_raw_fd(dup_raw_fd) };
        let dir = Self::from_owned_fd(owned_dup)?;
        // SAFETY: `dir.stream.ptr` is a valid open `DIR*`.
        unsafe {
            libc::rewinddir(dir.stream.ptr);
        }
        Ok(dir)
    }

    fn raw_fd(&self) -> io::Result<RawFd> {
        // SAFETY: `self.stream.ptr` is an open `DIR*`.
        let fd = unsafe { libc::dirfd(self.stream.ptr) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(fd)
    }

    /// Read the next entry name, skipping `.` and `..`.
    pub fn next_entry(&mut self) -> io::Result<Option<EntryName>> {
        // Bounded loop: skips at most `.` and `..` entries before returning a child name or EOF.
        for _ in 0..8 {
            clear_errno();
            // SAFETY: `self.stream.ptr` is an open `DIR*`.
            let entry_ptr = unsafe { libc::readdir(self.stream.ptr) };
            if entry_ptr.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) != 0 {
                    return Err(err);
                }
                return Ok(None);
            }
            // SAFETY: `entry_ptr` is non-null and `d_name` is NUL-terminated.
            let name_cstr = unsafe { CStr::from_ptr((*entry_ptr).d_name.as_ptr()) };
            let name_bytes = name_cstr.to_bytes();
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            return Ok(Some(EntryName::try_from_cstr(name_cstr)?));
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "directory stream yielded excessive dot entries",
        ))
    }

    /// Inspect a direct child of this open directory without following symlinks.
    pub fn fstatat_nofollow(&self, name: &EntryName) -> io::Result<DirEntryStat> {
        let dir_fd = self.raw_fd()?;
        let stat_buf = fstatat_nofollow(dir_fd, name)?;
        Ok(stat_to_entry_stat(&stat_buf))
    }

    /// Open a direct child subdirectory with `O_DIRECTORY | O_NOFOLLOW` and `fstat` the opened fd.
    pub fn open_subdir_nofollow(&self, name: &EntryName) -> io::Result<(Self, DirEntryStat)> {
        let dir_fd = self.raw_fd()?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `dir_fd` is valid and `name` is a validated NUL-terminated component.
        let raw_fd = unsafe { libc::openat(dir_fd, name.as_cstr().as_ptr(), flags) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw_fd` is a freshly opened owned directory descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let stat = stat_to_entry_stat(&fstat_fd(owned.as_raw_fd())?);
        let dir = Self::from_owned_fd(owned)?;
        Ok((dir, stat))
    }
}

/// Open `parent/name` as a real directory without following symlinks on `name`,
/// returning both the `OpenDir` stream and `fstat` metadata of the opened directory.
pub fn open_dir_entry_nofollow(
    parent: &AbsPath,
    name: &EntryName,
) -> io::Result<(OpenDir, DirEntryStat)> {
    let parent_fd = open_dir_path(parent)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is valid and `name` is a validated NUL-terminated component.
    let raw_fd = unsafe { libc::openat(parent_fd.as_raw_fd(), name.as_cstr().as_ptr(), flags) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a freshly opened owned directory descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let stat = stat_to_entry_stat(&fstat_fd(owned.as_raw_fd())?);
    let dir = OpenDir::from_owned_fd(owned)?;
    Ok((dir, stat))
}

/// RAII wrapper around POSIX `DIR*` returned by `fdopendir`.
struct DirStream {
    ptr: *mut libc::DIR,
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is a valid open `DIR*` owned exclusively by `self`.
        let rc = unsafe { libc::closedir(self.ptr) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            eprintln!("disk-cleanup: warning: closedir failed: {err}");
        }
    }
}

struct DirBatch {
    files: Vec<EntryName>,
    subdirs: Vec<EntryName>,
}

fn read_dir_batch(
    dir_fd: RawFd,
    root_device_id: u64,
    batch_max: usize,
) -> Result<DirBatch, RmtreeError> {
    assert!(dir_fd >= 0);
    assert!(batch_max > 0);
    assert!(batch_max <= RMDIR_BATCH_MAX);

    // Duplicate the directory descriptor so `closedir` never closes `dir_fd`.
    // SAFETY: `dir_fd` is a valid open directory descriptor.
    let dup_raw_fd = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_raw_fd < 0 {
        return Err(RmtreeError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `dup_raw_fd` is a freshly duplicated owned file descriptor.
    let owned_dup = unsafe { OwnedFd::from_raw_fd(dup_raw_fd) };
    let transferred_fd = owned_dup.into_raw_fd();

    // SAFETY: `transferred_fd` transfers ownership into `fdopendir` on success.
    let raw_dir = unsafe { libc::fdopendir(transferred_fd) };
    if raw_dir.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so we still own `transferred_fd`; drop via RAII.
        let _reclaimed = unsafe { OwnedFd::from_raw_fd(transferred_fd) };
        return Err(RmtreeError::Io(err));
    }
    let dir_stream = DirStream { ptr: raw_dir };
    // Rewind the shared directory stream using POSIX-standard `rewinddir`.
    // SAFETY: `dir_stream.ptr` is a valid open `DIR*`.
    unsafe {
        libc::rewinddir(dir_stream.ptr);
    }

    let mut batch_files = Vec::new();
    let mut batch_subdirs = Vec::new();

    // Bounded loop: handles `.`, `..`, and concurrent ENOENT races while capping work.
    for _ in 0..TREE_WALK_ENTRIES_MAX {
        if batch_files.len().saturating_add(batch_subdirs.len()) >= batch_max {
            break;
        }
        clear_errno();
        // SAFETY: `dir_stream.ptr` is an open `DIR*`.
        let entry_ptr = unsafe { libc::readdir(dir_stream.ptr) };
        if entry_ptr.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(RmtreeError::Io(err));
            }
            break;
        }

        // SAFETY: `entry_ptr` is non-null and `d_name` is NUL-terminated.
        let name_cstr = unsafe { CStr::from_ptr((*entry_ptr).d_name.as_ptr()) };
        let name_bytes = name_cstr.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let entry_name = EntryName::try_from_cstr(name_cstr)?;

        let child_stat = match fstatat_nofollow(dir_fd, &entry_name) {
            Ok(stat_buf) => stat_buf,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(RmtreeError::Io(err)),
        };

        if (child_stat.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            if dev_to_u64(child_stat.st_dev) != root_device_id {
                return Err(RmtreeError::UnsafePath(UnsafeReason::MountpointCrossed(
                    entry_name,
                )));
            }
            batch_subdirs.push(entry_name);
        } else {
            batch_files.push(entry_name);
        }
    }

    drop(dir_stream);
    assert!(batch_files.len().saturating_add(batch_subdirs.len()) <= batch_max);
    Ok(DirBatch {
        files: batch_files,
        subdirs: batch_subdirs,
    })
}

fn open_dir_nofollow_from(root: &AbsPath, rel_parent: &Path) -> io::Result<OwnedFd> {
    let mut current_fd = open_dir_path(root)?;
    let mut depth: usize = 0;
    for component in rel_parent.components() {
        depth = depth.saturating_add(1);
        if depth > WALK_DEPTH_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("parent path exceeded WALK_DEPTH_MAX ({WALK_DEPTH_MAX})"),
            ));
        }
        let part = match component {
            Component::Normal(os_name) => EntryName::try_from_os_str(os_name)?,
            Component::CurDir => continue,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unexpected non-normal path component during dirfd walk",
                ));
            }
        };
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `current_fd` is valid and `part` is a validated NUL-terminated component.
        let next_raw =
            unsafe { libc::openat(current_fd.as_raw_fd(), part.as_cstr().as_ptr(), flags) };
        if next_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `next_raw` is a freshly opened owned descriptor.
        current_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
    }
    Ok(current_fd)
}

fn open_dir_path(path: &AbsPath) -> io::Result<OwnedFd> {
    let c_path = path.to_cstring();
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: `c_path` is NUL-terminated and `O_CREAT` is not set.
    let raw_fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    assert!(raw_fd >= 0);
    // SAFETY: `raw_fd` is a freshly opened owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

fn open_subdir_nofollow(
    parent_fd: RawFd,
    name: &EntryName,
    display_path: &Path,
) -> Result<OwnedFd, RmtreeError> {
    assert!(parent_fd >= 0);
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is valid and `name` is a validated NUL-terminated component.
    let raw_fd = unsafe { libc::openat(parent_fd, name.as_cstr().as_ptr(), flags) };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        let raw_errno = err.raw_os_error();
        if raw_errno == Some(libc::ELOOP)
            || raw_errno == Some(libc::ENOTDIR)
            || raw_errno == Some(libc::EMLINK)
        {
            return Err(RmtreeError::UnsafePath(
                UnsafeReason::NotDirectoryOrSymlink(display_path.to_path_buf()),
            ));
        }
        return Err(RmtreeError::Io(err));
    }
    assert!(raw_fd >= 0);
    // SAFETY: `raw_fd` is a freshly opened owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

fn ensure_dir_fd_writable(dir_fd: RawFd) -> io::Result<()> {
    assert!(dir_fd >= 0, "dir_fd must be non-negative");
    let dir_stat = fstat_fd(dir_fd)?;
    assert_eq!(
        dir_stat.st_mode & libc::S_IFMT,
        libc::S_IFDIR,
        "dir_fd must refer to a directory"
    );
    let required_bits = libc::S_IRUSR | libc::S_IWUSR | libc::S_IXUSR;
    if (dir_stat.st_mode & required_bits) != required_bits {
        // SAFETY: `dir_fd` is an open directory descriptor verified by `fstat`.
        let rc = unsafe { libc::fchmod(dir_fd, dir_stat.st_mode | required_bits) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    assert!(fd >= 0);
    let mut stat_buf = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is open and `stat_buf` is a valid out-pointer.
    let rc = unsafe { libc::fstat(fd, stat_buf.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, initializing `stat_buf`.
    Ok(unsafe { stat_buf.assume_init() })
}

fn fstatat_nofollow(dir_fd: RawFd, name: &EntryName) -> io::Result<libc::stat> {
    assert!(dir_fd >= 0);
    let mut stat_buf = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `dir_fd` is open, `name` is NUL-terminated, and `stat_buf` is valid.
    let rc = unsafe {
        libc::fstatat(
            dir_fd,
            name.as_cstr().as_ptr(),
            stat_buf.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` succeeded, initializing `stat_buf`.
    Ok(unsafe { stat_buf.assume_init() })
}

fn readlinkat_prefix(dir_fd: RawFd, name: &EntryName, buf: &mut [u8]) -> io::Result<usize> {
    assert!(dir_fd >= 0);
    assert!(!buf.is_empty());
    // SAFETY: `dir_fd` is valid, `name` is NUL-terminated, and `buf` is valid writable memory.
    let rc = unsafe {
        libc::readlinkat(
            dir_fd,
            name.as_cstr().as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let Ok(len) = usize::try_from(rc) else {
        panic!("non-negative readlinkat return fits usize");
    };
    assert!(len <= buf.len());
    Ok(len)
}

fn stat_mtime_ns(stat_buf: &libc::stat) -> i128 {
    let secs = i128::from(stat_buf.st_mtime);
    let nsec = i128::from(stat_buf.st_mtime_nsec);
    assert!((0..NANOS_PER_SECOND).contains(&nsec));
    secs * NANOS_PER_SECOND + nsec
}

fn unlinkat_entry(dir_fd: RawFd, name: &EntryName, flags: libc::c_int) -> io::Result<()> {
    assert!(dir_fd >= 0);
    // SAFETY: `dir_fd` is open and `name` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(dir_fd, name.as_cstr().as_ptr(), flags) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

fn rmdirat_entry(dir_fd: RawFd, name: &EntryName) -> io::Result<()> {
    assert!(dir_fd >= 0);
    // SAFETY: `dir_fd` is open and `name` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(dir_fd, name.as_cstr().as_ptr(), libc::AT_REMOVEDIR) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn dev_to_u64(dev: libc::dev_t) -> u64 {
    u64::from(dev.cast_unsigned())
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::useless_conversion)]
fn dev_to_u64(dev: libc::dev_t) -> u64 {
    u64::from(dev)
}

#[cfg(target_os = "macos")]
fn clear_errno() {
    // SAFETY: `__error()` returns a valid thread-local errno pointer on macOS.
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(not(target_os = "macos"))]
fn clear_errno() {
    // SAFETY: `__errno_location()` returns a valid thread-local errno pointer on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

/// What the processes inside a directory say about whether anything there is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Occupancy {
    /// No process has its `cwd`, `exe` or an open file inside.
    Empty,
    /// Only `lune` views and shells at their prompt have their `cwd` inside.
    Idle,
    /// Anything else, such as an editor, an agent, a build, a test, git or postgres.
    Busy,
}

/// One live process: what started it, and what it was started as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRow {
    pub pid: u32,
    pub parent_pid: u32,
    pub argv: Vec<String>,
}

/// Which target directories, by index, the processes are in.
#[derive(Debug, Default)]
pub struct ProcessSnapshot {
    /// Targets some process has its `exe` or an open file in.
    pub open: HashSet<usize>,
    /// Targets each process has its `cwd` in.
    pub cwds: HashMap<u32, HashSet<usize>>,
    pub processes: Vec<ProcessRow>,
}

/// Where process inspection finds the processes. The program only has `LiveProcesses`; tests
/// bring their own, so that they don't depend on what else runs or on what a build sandbox
/// lets them see.
pub trait ProcessTable: fmt::Debug {
    /// Find which of `targets` the processes are in, leaving out the current process.
    fn snapshot(&self, targets: &[PathBuf]) -> io::Result<ProcessSnapshot>;
}

/// The processes running on this machine.
#[derive(Debug, Clone, Copy)]
pub struct LiveProcesses;

impl ProcessTable for LiveProcesses {
    fn snapshot(&self, targets: &[PathBuf]) -> io::Result<ProcessSnapshot> {
        snapshot_processes(targets)
    }
}

/// Whether a command is a `lune` view or a shell started to read commands at a prompt.
///
/// A shell with any other argument runs a command or a script (`bash /nix/store/.../bin/dev`).
fn is_view_or_prompt(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let name = program.rsplit('/').next().unwrap_or(program);
    match name.strip_prefix('-').unwrap_or(name) {
        "lune" => true,
        "bash" | "dash" | "fish" | "ksh" | "sh" | "zsh" => args.iter().all(|arg| {
            matches!(
                arg.as_str(),
                "-i" | "-l" | "-il" | "-li" | "--interactive" | "--login"
            )
        }),
        _ => false,
    }
}

/// The `lune` views and shells at their prompt that have nothing else running under them.
pub fn idle_pids(processes: &[ProcessRow]) -> HashSet<u32> {
    let parents: HashMap<u32, u32> = processes
        .iter()
        .map(|process| (process.pid, process.parent_pid))
        .collect();
    let mut working: HashSet<u32> = HashSet::new();
    for process in processes {
        if is_view_or_prompt(&process.argv) {
            continue;
        }
        // Every ancestor waits for it. Each step adds a PID, so a cycle ends the loop too.
        let mut pid = process.pid;
        while working.insert(pid) {
            match parents.get(&pid) {
                Some(&parent_pid) => pid = parent_pid,
                None => break,
            }
        }
    }
    parents
        .into_keys()
        .filter(|pid| !working.contains(pid))
        .collect()
}

/// Return whether any other process currently has its `cwd`, `exe`, or an open
/// file descriptor pointing to `dir` or any path beneath it.
pub fn is_dir_occupied(table: &dyn ProcessTable, dir: &NonRootAbsPath) -> io::Result<bool> {
    Ok(dir_occupancy(table, dir)? != Occupancy::Empty)
}

/// Inspect the processes and return what they say about `dir`.
pub fn dir_occupancy(table: &dyn ProcessTable, dir: &NonRootAbsPath) -> io::Result<Occupancy> {
    let occupancies = inspect_occupancies(table, std::slice::from_ref(dir))?;
    Ok(*occupancies.first().expect("one occupancy per dir"))
}

/// Return indices into `dirs` that are currently referenced by another process
/// (`cwd`, `exe`, or open `fd`).
pub fn find_occupied_directories(
    table: &dyn ProcessTable,
    dirs: &[NonRootAbsPath],
) -> io::Result<HashSet<usize>> {
    let occupancies = inspect_occupancies(table, dirs)?;
    Ok(occupancies
        .into_iter()
        .enumerate()
        .filter(|&(_, occupancy)| occupancy != Occupancy::Empty)
        .map(|(index, _)| index)
        .collect())
}

/// Inspect the processes in one pass and return the occupancy of each of `dirs`, in order.
///
/// Always skips the current process (`std::process::id()`) so descriptors opened
/// by `disk-cleanup` itself do not self-trigger. Fails closed with `Err` if the
/// OS process table cannot be inspected.
pub fn inspect_occupancies(
    table: &dyn ProcessTable,
    dirs: &[NonRootAbsPath],
) -> io::Result<Vec<Occupancy>> {
    assert!(
        dirs.len() <= CANDIDATES_MAX,
        "dirs count {} exceeds CANDIDATES_MAX ({CANDIDATES_MAX})",
        dirs.len()
    );
    if dirs.is_empty() {
        return Ok(Vec::new());
    }

    let mut targets = Vec::with_capacity(dirs.len());
    for dir in dirs {
        match fs::canonicalize(dir.as_path()) {
            Ok(canon) => targets.push(canon),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                targets.push(dir.as_path().to_path_buf());
            }
            Err(err) => return Err(err),
        }
    }

    let snapshot = table.snapshot(&targets)?;
    let idle = idle_pids(&snapshot.processes);
    let mut occupancies = vec![Occupancy::Empty; dirs.len()];
    for (pid, indices) in &snapshot.cwds {
        // A process missing from the table started or ended meanwhile, so it isn't idle.
        let occupancy = if idle.contains(pid) {
            Occupancy::Idle
        } else {
            Occupancy::Busy
        };
        for &index in indices {
            let slot = occupancies.get_mut(index).expect("index into targets");
            *slot = (*slot).max(occupancy);
        }
    }
    for &index in &snapshot.open {
        *occupancies.get_mut(index).expect("index into targets") = Occupancy::Busy;
    }
    Ok(occupancies)
}

#[cfg(target_os = "linux")]
fn snapshot_processes(targets: &[PathBuf]) -> io::Result<ProcessSnapshot> {
    use crate::constants::{PROC_FDS_PER_PID_MAX, PROC_PIDS_MAX};

    assert!(!targets.is_empty(), "targets must be non-empty");
    assert!(targets.len() <= CANDIDATES_MAX);

    let mut open: HashSet<usize> = HashSet::new();
    let mut cwds: HashMap<u32, HashSet<usize>> = HashMap::new();
    let mut processes: Vec<ProcessRow> = Vec::new();
    let self_pid = std::process::id();
    let self_exe = fs::read_link("/proc/self/exe").ok();
    let self_exe_clean = self_exe
        .as_ref()
        .map(|path| strip_deleted_suffix(path.as_os_str()));
    let proc_entries = fs::read_dir("/proc")?;

    let mut pids_seen_count: usize = 0;
    for entry_result in proc_entries {
        if open.len() == targets.len() {
            break;
        }
        pids_seen_count = pids_seen_count.saturating_add(1);
        if pids_seen_count > PROC_PIDS_MAX {
            return Err(io::Error::other(format!(
                "/proc exceeded {PROC_PIDS_MAX} entries limit"
            )));
        }
        let Ok(entry) = entry_result else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(pid) = parse_ascii_pid(file_name.as_os_str()) else {
            continue;
        };
        let pid_path = entry.path();
        processes.extend(read_process_row(pid, &pid_path));
        if pid == self_pid {
            continue;
        }

        if let Ok(exe) = fs::read_link(pid_path.join("exe")) {
            let exe_clean = strip_deleted_suffix(exe.as_os_str());
            // Skip mid-fork children before `execve` (which temporarily share our
            // executable and `O_CLOEXEC` descriptors) and any sibling `disk-cleanup`.
            if self_exe_clean.is_some_and(|own_exe| exe_clean == own_exe) {
                continue;
            }
            mark_matching_targets(exe_clean, targets, &mut open);
        }
        if let Ok(cwd) = fs::read_link(pid_path.join("cwd")) {
            let mut indices = HashSet::new();
            mark_matching_targets(strip_deleted_suffix(cwd.as_os_str()), targets, &mut indices);
            if !indices.is_empty() {
                cwds.insert(pid, indices);
            }
        }

        let Ok(fd_entries) = fs::read_dir(pid_path.join("fd")) else {
            continue;
        };
        let mut fds_seen_count: usize = 0;
        for fd_result in fd_entries {
            if open.len() == targets.len() {
                break;
            }
            fds_seen_count = fds_seen_count.saturating_add(1);
            if fds_seen_count > PROC_FDS_PER_PID_MAX {
                return Err(io::Error::other(format!(
                    "/proc/{pid}/fd exceeded {PROC_FDS_PER_PID_MAX} entries limit"
                )));
            }
            let Ok(fd_entry) = fd_result else {
                continue;
            };
            let Ok(fd_target) = fs::read_link(fd_entry.path()) else {
                continue;
            };
            if fd_target.as_os_str().as_bytes().first() != Some(&b'/') {
                continue;
            }
            mark_matching_targets(
                strip_deleted_suffix(fd_target.as_os_str()),
                targets,
                &mut open,
            );
        }
    }

    Ok(ProcessSnapshot {
        open,
        cwds,
        processes,
    })
}

/// Read a process's parent and arguments, or `None` if it is gone.
#[cfg(target_os = "linux")]
fn read_process_row(pid: u32, pid_path: &Path) -> Option<ProcessRow> {
    use std::io::Read;

    use crate::constants::PROCESS_ARGV_BYTES_MAX;

    // `pid (name) state ppid ...`, where the name can hold spaces and parentheses.
    let stat = fs::read(pid_path.join("stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    let (_, after_name) = stat.rsplit_once(')')?;
    let parent_pid = after_name.split_whitespace().nth(1)?.parse::<u32>().ok()?;

    let mut cmdline = Vec::new();
    fs::File::open(pid_path.join("cmdline"))
        .ok()?
        .take(PROCESS_ARGV_BYTES_MAX)
        .read_to_end(&mut cmdline)
        .ok()?;
    let argv = cmdline
        .strip_suffix(b"\0")
        .unwrap_or(&cmdline)
        .split(|&byte| byte == 0)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    Some(ProcessRow {
        pid,
        parent_pid,
        argv,
    })
}

#[cfg(target_os = "macos")]
fn snapshot_processes(targets: &[PathBuf]) -> io::Result<ProcessSnapshot> {
    use crate::constants::{LSOF_STREAM_LINES_MAX, LSOF_TIMEOUT_SECONDS};

    assert!(!targets.is_empty(), "targets must be non-empty");
    assert!(targets.len() <= CANDIDATES_MAX);

    let self_pid = std::process::id();
    let mut open: HashSet<usize> = HashSet::new();
    let mut cwds: HashMap<u32, HashSet<usize>> = HashMap::new();
    let mut current_pid: Option<u32> = None;
    let mut is_cwd = false;
    stream_lines(
        "/usr/sbin/lsof",
        &["-n", "-P", "-F", "pfn"],
        LSOF_TIMEOUT_SECONDS,
        LSOF_STREAM_LINES_MAX,
        |line| {
            if let Some(pid_text) = line.strip_prefix('p') {
                current_pid = pid_text.trim().parse::<u32>().ok();
                is_cwd = false;
            } else if let Some(descriptor) = line.strip_prefix('f') {
                is_cwd = descriptor == "cwd";
            } else if let Some(path_text) = line.strip_prefix('n')
                && current_pid != Some(self_pid)
                && path_text.starts_with('/')
            {
                let path = Path::new(path_text);
                match current_pid {
                    Some(pid) if is_cwd => {
                        let mut indices = HashSet::new();
                        mark_matching_targets(path, targets, &mut indices);
                        if !indices.is_empty() {
                            cwds.entry(pid).or_default().extend(indices);
                        }
                    }
                    _ => mark_matching_targets(path, targets, &mut open),
                }
            }
        },
    )?;

    // After lsof, so that a process started in between counts against its parents.
    let processes = read_process_rows()?;
    Ok(ProcessSnapshot {
        open,
        cwds,
        processes,
    })
}

/// Read the parent and arguments of every process.
///
/// Asks the kernel instead of `ps`, which is setuid root: Nix lets no build on macOS run such
/// a program, and the tests run in one. Only root can read the arguments of other users'
/// processes this way. A process without arguments counts as working, never as idle.
#[cfg(target_os = "macos")]
fn read_process_rows() -> io::Result<Vec<ProcessRow>> {
    let mut args_buffer = vec![0_u8; args_bytes_max()?];
    let mut rows = Vec::new();
    for pid in list_pids()? {
        let Some(parent_pid) = read_parent_pid(pid)? else {
            continue;
        };
        rows.push(ProcessRow {
            pid: pid.cast_unsigned(),
            parent_pid,
            argv: read_argv(pid, &mut args_buffer).unwrap_or_default(),
        });
    }
    Ok(rows)
}

#[cfg(target_os = "macos")]
fn list_pids() -> io::Result<Vec<libc::pid_t>> {
    use crate::constants::PROC_PIDS_MAX;

    let mut pids: Vec<libc::pid_t> = vec![0; PROC_PIDS_MAX];
    let buffer_bytes =
        libc::c_int::try_from(size_of_val(pids.as_slice())).map_err(io::Error::other)?;
    // SAFETY: `pids` is valid writable memory of `buffer_bytes` bytes.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), buffer_bytes) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    let count = usize::try_from(count).map_err(io::Error::other)?;
    if count >= PROC_PIDS_MAX {
        return Err(io::Error::other(format!(
            "process list reached {PROC_PIDS_MAX} entries limit"
        )));
    }
    pids.truncate(count);
    Ok(pids)
}

/// Read a process's parent, or `None` if the process is gone. Any other failure is an error:
/// without its parent, a command could run under a shell that looks idle.
#[cfg(target_os = "macos")]
fn read_parent_pid(pid: libc::pid_t) -> io::Result<Option<u32>> {
    /// Include processes that exited but that their parent hasn't collected.
    const WITH_ZOMBIES: u64 = 1;

    let mut info = MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
    let info_bytes =
        libc::c_int::try_from(size_of::<libc::proc_bsdshortinfo>()).map_err(io::Error::other)?;
    // SAFETY: `info` is valid writable memory of `info_bytes` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            WITH_ZOMBIES,
            info.as_mut_ptr().cast(),
            info_bytes,
        )
    };
    if written != info_bytes {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(io::Error::new(
            err.kind(),
            format!("parent of process {pid}: {err}"),
        ));
    }
    // SAFETY: `proc_pidinfo` filled all of `info`.
    Ok(Some(unsafe { info.assume_init() }.pbsi_ppid))
}

/// The most that `KERN_PROCARGS2` returns. It leaves out the start of a longer value, not the
/// end.
#[cfg(target_os = "macos")]
fn args_bytes_max() -> io::Result<usize> {
    let mut bytes = [0_u8; size_of::<libc::c_int>()];
    let len = sysctl_read(&mut [libc::CTL_KERN, libc::KERN_ARGMAX], &mut bytes)?;
    if len != bytes.len() {
        return Err(io::Error::other("kern.argmax is not an int"));
    }
    usize::try_from(libc::c_int::from_ne_bytes(bytes)).map_err(io::Error::other)
}

/// Read a process's arguments, or `None` if it exited, belongs to another user or has too long
/// a value to read whole.
#[cfg(target_os = "macos")]
fn read_argv(pid: libc::pid_t, buffer: &mut [u8]) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let len = sysctl_read(&mut mib, buffer).ok()?;
    // A value that fills the buffer may have lost its start, which holds the arguments.
    if len == buffer.len() {
        return None;
    }
    parse_procargs2(buffer.get(..len)?)
}

/// Read a `sysctl` value into `buffer` and return its length.
#[cfg(target_os = "macos")]
fn sysctl_read(mib: &mut [libc::c_int], buffer: &mut [u8]) -> io::Result<usize> {
    let mib_len = libc::c_uint::try_from(mib.len()).map_err(io::Error::other)?;
    let mut len = buffer.len();
    // SAFETY: `mib` holds `mib_len` integers, `buffer` is valid writable memory of `len`
    // bytes, and no new value is set.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib_len,
            buffer.as_mut_ptr().cast(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    assert!(len <= buffer.len());
    Ok(len)
}

/// Parse a `KERN_PROCARGS2` value: the number of arguments, the executable's path, NULs up to
/// an aligned address, the arguments and the environment, each ending in a NUL.
///
/// Nothing separates the arguments from the environment but their number, so they have to be
/// read from where they start. Skipping all the NULs after the path would skip an empty first
/// argument too, and make a variable such as `SHELL=/bin/zsh` the last one.
#[cfg(any(target_os = "macos", test))]
pub fn parse_procargs2(value: &[u8]) -> Option<Vec<String>> {
    /// The size of a pointer, which the kernel aligns the arguments to.
    const ARGS_ALIGNMENT_BYTES: usize = 8;

    let (args_count, strings) = value.split_first_chunk::<{ size_of::<libc::c_int>() }>()?;
    let args_count = usize::try_from(libc::c_int::from_ne_bytes(*args_count)).ok()?;
    let path_end = strings.iter().position(|&byte| byte == 0)?;
    let args_start = (path_end + 1).next_multiple_of(ARGS_ALIGNMENT_BYTES);
    let (path, args) = strings.split_at_checked(args_start)?;
    if path.iter().skip(path_end).any(|&byte| byte != 0) {
        return None;
    }
    let argv = args
        .split_inclusive(|&byte| byte == 0)
        .take(args_count)
        .map(|arg| {
            arg.strip_suffix(b"\0")
                .map(|text| String::from_utf8_lossy(text).into_owned())
        })
        .collect::<Option<Vec<String>>>()?;
    (argv.len() == args_count).then_some(argv)
}

/// Run a system tool and pass each line of its output to `on_line`. Fails unless the tool
/// succeeds with fewer than `lines_max` lines, so callers never act on part of its output.
#[cfg(target_os = "macos")]
fn stream_lines(
    program: &str,
    args: &[&str],
    timeout_seconds: u64,
    lines_max: u64,
    on_line: impl FnMut(&str),
) -> io::Result<()> {
    use std::time::Duration;

    use crate::process::{
        self, CommandOptions, CommandOutcome, StderrConfig, StdoutCapture, StdoutConfig,
    };

    let options = CommandOptions {
        program: OsString::from(program),
        args: args.iter().map(OsString::from).collect(),
        timeout: Duration::from_secs(timeout_seconds),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: NonZeroU64::new(lines_max).expect("lines_max > 0"),
    };
    let outcome = process::run_command_streaming(
        &options,
        StdoutConfig::StreamOnly {
            on_line: Some(on_line),
        },
        StderrConfig::<fn(&str)>::Piped {
            tail_bytes_max: 4096,
            on_line: None,
        },
    );
    if let Some(detail) = outcome.failure_detail() {
        return Err(io::Error::other(format!("{program} failed: {detail}")));
    }
    if let CommandOutcome::Completed {
        stdout: StdoutCapture::NotCaptured { lines_count },
        ..
    } = outcome
        && lines_count >= lines_max
    {
        return Err(io::Error::other(format!(
            "{program} output reached {lines_max} lines limit"
        )));
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn snapshot_processes(_targets: &[PathBuf]) -> io::Result<ProcessSnapshot> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process directory inspection is not supported on this platform",
    ))
}

#[cfg(target_os = "linux")]
fn parse_ascii_pid(name: &OsStr) -> Option<u32> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<u32>().ok()
}

#[cfg(target_os = "linux")]
fn strip_deleted_suffix(raw: &OsStr) -> &Path {
    let bytes = raw.as_bytes();
    let stripped = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
    Path::new(OsStr::from_bytes(stripped))
}

/// Add the index of each target that `candidate` is or is inside of.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn mark_matching_targets(candidate: &Path, targets: &[PathBuf], matched: &mut HashSet<usize>) {
    assert!(matched.len() <= targets.len());
    for (index, dir) in targets.iter().enumerate() {
        if matched.contains(&index) {
            continue;
        }
        if candidate == dir.as_path() || candidate.starts_with(dir.as_path()) {
            matched.insert(index);
        }
    }
    assert!(matched.len() <= targets.len());
}
