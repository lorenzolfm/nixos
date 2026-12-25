//! Filesystem usage calculation, lock probing, and bounded tree inspection.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::cleanup::log;
use crate::constants::{
    CACHEDIR_TAG_SIGNATURE_BYTES, CANDIDATES_MAX, CARGO_TARGET_REL_PATHS,
    CARGO_TOMBSTONE_REL_PATHS, ERRORS_MAX, FRONTEND_CACHE_REL_PATHS, GIT_REPOS_MAX,
    INODES_TRACKED_MAX, MUTANTS_TMP_PREFIX, MUTANTS_TMP_SUFFIX, NANOS_PER_SECOND,
    NANOS_PER_SECOND_U128, NIX_TMP_PREFIXES, PROJECTS_DISCOVERY_DEPTH_MAX,
    PROJECTS_WALK_ENTRIES_MAX, SKIP_WALK_DIRS, TARGET_MTIME_DEPTH_MAX, TARGET_SKIP_MTIME_CHILDREN,
    TARGET_TOMBSTONE_NAME, TMP_DIR_ENTRIES_MAX, TREE_WALK_ENTRIES_MAX, WALK_DEPTH_MAX,
    WATCH_PATHS_MAX,
};
use crate::git::{self, GitWorktree, RepoBranchState};
use crate::lune::{self, ClearReason, LuneFlows, LuneProtection};
use crate::process;
use crate::sys::{self, CargoTargetLocks, FilesystemStat, Occupancy, ProcessTable};
use crate::types::{
    AbsPath, AgeDurationNs, BoundedErrors, CleanupStrategy, DiskPercent, EntryName, MtimeCutoff,
    NonRootAbsPath, SafeProjectsDir, TargetFreeGib, ThresholdPercent, TimestampNs, UserName,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskUsage {
    pub path: AbsPath,
    pub device_id: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub used_percent: DiskPercent,
}

impl DiskUsage {
    pub const fn usable_bytes(&self) -> u64 {
        self.used_bytes.saturating_add(self.available_bytes)
    }

    /// Project filesystem usage after reclaiming `freed_bytes` (used for dry-run
    /// target simulation and fallback when post-delete `statvfs` is unavailable).
    ///
    /// Clamps `freed_bytes` to `self.used_bytes` so simulated free space never
    /// exceeds the filesystem's total usable capacity.
    pub fn simulate_freed(&self, freed_bytes: u64) -> Self {
        let usable_before = self.usable_bytes();
        let reclaimed = freed_bytes.min(self.used_bytes);
        let new_used = self.used_bytes - reclaimed;
        let new_avail = self.available_bytes.saturating_add(reclaimed);
        let usable = new_used.saturating_add(new_avail);
        assert!(new_used <= self.used_bytes);
        assert!(new_avail >= self.available_bytes);
        assert_eq!(usable, usable_before);
        let used_percent = if usable == 0 {
            DiskPercent::FULL
        } else {
            let numerator = u128::from(new_used) * 100;
            let ceiling_percent = numerator.div_ceil(u128::from(usable)).min(100);
            let pct_u8 = u8::try_from(ceiling_percent).expect("clamped percentage fits u8");
            DiskPercent::try_new(pct_u8).expect("clamped percentage fits DiskPercent")
        };
        Self {
            path: self.path.clone(),
            device_id: self.device_id,
            used_bytes: new_used,
            available_bytes: new_avail,
            used_percent,
        }
    }
}

/// Compute the target free-space floor in bytes from the percentage threshold
/// (`100 - threshold`) and optional absolute `--target-free-gib` floor.
pub fn compute_target_free_bytes(
    usage: &DiskUsage,
    threshold: ThresholdPercent,
    target_free_gib: TargetFreeGib,
) -> u64 {
    let usable = usage.usable_bytes();
    let min_free_percent = 100u8.saturating_sub(threshold.get());
    let pct_bytes_u128 = (u128::from(usable) * u128::from(min_free_percent)).div_ceil(100);
    let pct_bytes = u64::try_from(pct_bytes_u128).unwrap_or(u64::MAX);
    let target = pct_bytes.max(target_free_gib.as_bytes()).min(usable);
    assert!(target <= usable);
    target
}

/// Return whether `usage` satisfies both the free-space byte floor and the
/// percentage threshold (`available_bytes >= target_free_bytes && used_percent < threshold`).
pub fn is_free_space_target_met(
    usage: &DiskUsage,
    threshold: ThresholdPercent,
    target_free_bytes: u64,
) -> bool {
    usage.available_bytes >= target_free_bytes && usage.used_percent.is_below(threshold)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectScanConfig {
    pub now_ns: TimestampNs,
    pub result_age: AgeDurationNs,
    pub strategy: CleanupStrategy,
}

impl ProjectScanConfig {
    pub fn result_mtime_max_ns(&self) -> i128 {
        self.result_age.cutoff_before(self.now_ns)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildArtifactKind {
    CargoTarget,
    FrontendCache,
}

impl BuildArtifactKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::CargoTarget => "Rust target/",
            Self::FrontendCache => "frontend cache",
        }
    }

    pub const fn skip_mtime_children(self) -> &'static [&'static str] {
        match self {
            Self::CargoTarget => TARGET_SKIP_MTIME_CHILDREN,
            Self::FrontendCache => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupReason {
    /// Merged into the repo's default branch (or deleted upstream), clean `git status`,
    /// no running `lune` flow, and no process currently inside the worktree.
    MergedWorktree {
        worktree: NonRootAbsPath,
        branch: String,
        head_oid: String,
        mtime_latest_ns: i128,
    },
    /// Free space is below target: eligible regardless of age once verified to have
    /// no running `lune` flow, no open editor/shell, and no active Cargo lock.
    PressureLru {
        scope_dir: NonRootAbsPath,
        mtime_latest_ns: i128,
    },
    /// Idle longer than the configured target age cutoff (`--force` on a healthy disk).
    Idle {
        scope_dir: NonRootAbsPath,
        mtime_latest_ns: i128,
        cutoff_ns: i128,
    },
    /// Free space is below the emergency floor: a Rust `target/` deleted despite an
    /// activity protection (running `lune` flow, open shell, active Cargo build), so the
    /// disk never fills. Deleted last, largest first, only while still below the floor.
    Emergency {
        scope_dir: NonRootAbsPath,
        protection: String,
    },
}

/// Largest least-recently-used eviction score (`size_bytes * idle_seconds.max(1)`).
///
/// Computes in `u128` so `u64 * u64` never overflows.
fn compute_pressure_priority_score(
    size_bytes: u64,
    mtime_latest_ns: i128,
    now_ns: TimestampNs,
) -> u128 {
    let idle_secs = now_ns
        .age_since(mtime_latest_ns)
        .div_euclid(NANOS_PER_SECOND_U128);
    u128::from(size_bytes).saturating_mul(idle_secs.max(1))
}

impl CleanupReason {
    pub fn scope_dir(&self) -> &NonRootAbsPath {
        match self {
            Self::MergedWorktree { worktree, .. } => worktree,
            Self::PressureLru { scope_dir, .. }
            | Self::Idle { scope_dir, .. }
            | Self::Emergency { scope_dir, .. } => scope_dir,
        }
    }

    /// Latest mtime seen inside the artifact; `None` for emergency candidates, which are
    /// active by definition and ranked by size alone.
    pub const fn mtime_latest_ns(&self) -> Option<i128> {
        match self {
            Self::MergedWorktree {
                mtime_latest_ns, ..
            }
            | Self::PressureLru {
                mtime_latest_ns, ..
            }
            | Self::Idle {
                mtime_latest_ns, ..
            } => Some(*mtime_latest_ns),
            Self::Emergency { .. } => None,
        }
    }

    /// Eviction tier: merged worktrees first, then idle/LRU candidates, emergency last.
    const fn tier(&self) -> u8 {
        match self {
            Self::MergedWorktree { .. } => 0,
            Self::PressureLru { .. } | Self::Idle { .. } => 1,
            Self::Emergency { .. } => 2,
        }
    }

    pub const fn is_emergency(&self) -> bool {
        matches!(self, Self::Emergency { .. })
    }
}

/// Why a build artifact must not be deleted right now.
enum ArtifactProtection {
    Clear,
    /// Something is (or may be) using it; overridable below the emergency floor.
    Active(String),
    /// Its Cargo locks cannot be inspected safely; never overridden.
    Unverifiable(String),
}

/// Why the `lune` views and idle shells in a candidate's scope protect it, or `None` if they
/// don't.
///
/// They stay open long after the work is done, so they protect nothing once the worktree's
/// flow merged, or when it has no flow and the artifact has been untouched for an hour.
/// A flow that stopped before merging may resume, and without `luned` there is no telling.
pub fn idle_session_protection(
    clear_reason: ClearReason,
    artifact: &NonRootAbsPath,
    kind: BuildArtifactKind,
    now_ns: TimestampNs,
) -> Option<&'static str> {
    match clear_reason {
        ClearReason::Merged => None,
        ClearReason::NoFlow => {
            let cutoff = MtimeCutoff::AtMost(AgeDurationNs::IDLE_SESSION.cutoff_before(now_ns));
            match latest_artifact_mtime_ns(
                artifact,
                cutoff,
                TARGET_MTIME_DEPTH_MAX,
                kind.skip_mtime_children(),
            ) {
                TreeFreshness::Stale(_) => None,
                TreeFreshness::Recent => Some("open lune view or shell, used within the hour"),
                TreeFreshness::Unreadable(_) | TreeFreshness::LimitExceeded => {
                    Some("open lune view or shell, last use unreadable")
                }
            }
        }
        ClearReason::Stopped | ClearReason::NoDaemon => Some("open lune view or shell"),
    }
}

/// Evaluate the activity protections for one candidate, failing closed when a probe failed.
fn artifact_protection(
    pending: &PendingArtifact,
    occupied_scopes: Option<&HashMap<NonRootAbsPath, Occupancy>>,
    flows: &LuneFlows,
    now_ns: TimestampNs,
) -> ArtifactProtection {
    let Some(occupied) = occupied_scopes else {
        return ArtifactProtection::Active("active-process inspection failed".to_string());
    };

    let canon_scope = fs::canonicalize(pending.scope_dir.as_path()).ok();
    let canon_candidate = fs::canonicalize(pending.path.as_path()).ok();
    let clear_reason = match flows.protection_for(
        &pending.scope_dir,
        canon_scope.as_deref(),
        Some(&pending.path),
        canon_candidate.as_deref(),
    ) {
        LuneProtection::Clear(clear_reason) => clear_reason,
        LuneProtection::ActiveFlow(badge) => {
            return ArtifactProtection::Active(format!("running lune flow: {badge}"));
        }
        LuneProtection::ProbeUnavailable(_) => {
            return ArtifactProtection::Active("lune flow list unavailable".to_string());
        }
    };

    let occupancy = occupied
        .get(&pending.scope_dir)
        .expect("every pending scope was inspected");
    match occupancy {
        Occupancy::Empty => {}
        Occupancy::Busy => {
            return ArtifactProtection::Active(format!(
                "open editor/shell or active process in {}",
                pending.scope_dir.display()
            ));
        }
        Occupancy::Idle => {
            if let Some(why) =
                idle_session_protection(clear_reason, &pending.path, pending.kind, now_ns)
            {
                return ArtifactProtection::Active(format!(
                    "{why} in {}",
                    pending.scope_dir.display()
                ));
            }
        }
    }

    if pending.kind == BuildArtifactKind::CargoTarget {
        match probe_cargo_target_locks(&pending.path) {
            CargoTargetLocks::Held(_) => {}
            CargoTargetLocks::Locked => {
                return ArtifactProtection::Active("active Cargo build lock".to_string());
            }
            CargoTargetLocks::SymlinkOrUnreadable(_)
            | CargoTargetLocks::UnexpectedError(_)
            | CargoTargetLocks::LimitExceeded => {
                return ArtifactProtection::Unverifiable(
                    "Cargo lock unreadable or limit exceeded".to_string(),
                );
            }
        }
    }

    ArtifactProtection::Clear
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetCandidate {
    pub path: NonRootAbsPath,
    pub kind: BuildArtifactKind,
    pub reason: CleanupReason,
    pub size_bytes: u64,
}

impl TargetCandidate {
    /// Largest least-recently-used eviction score (`size_bytes * idle_seconds.max(1)`).
    pub fn pressure_priority_score(&self, now_ns: TimestampNs) -> u128 {
        let mtime_latest_ns = self.reason.mtime_latest_ns().unwrap_or(now_ns.as_i128());
        compute_pressure_priority_score(self.size_bytes, mtime_latest_ns, now_ns)
    }
}

/// A `target/` renamed to `TARGET_TOMBSTONE_NAME` whose delete did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetTombstoneCandidate {
    pub path: NonRootAbsPath,
    pub size_bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProjectScanResult {
    pub stale_results: Vec<(NonRootAbsPath, i128)>,
    pub target_candidates: Vec<TargetCandidate>,
    pub target_tombstones: Vec<TargetTombstoneCandidate>,
    pub targets_skipped_active_count: u64,
    pub targets_skipped_recent_count: u64,
    pub targets_skipped_unreadable_count: u64,
    pub errors: BoundedErrors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TmpTreeSummary {
    pub mtime_latest_ns: i128,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmpDirKind {
    Nix,
    Mutants,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmpCandidate {
    pub path: NonRootAbsPath,
    pub size_bytes: u64,
    pub mtime_latest_ns: i128,
    pub kind: TmpDirKind,
}

impl TmpCandidate {
    pub fn pressure_priority_score(&self, now_ns: TimestampNs) -> u128 {
        compute_pressure_priority_score(self.size_bytes, self.mtime_latest_ns, now_ns)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TmpScanResult {
    pub stale_dirs: Vec<TmpCandidate>,
    pub dirs_skipped_active_count: u64,
    pub dirs_skipped_recent_count: u64,
    pub dirs_skipped_unreadable_count: u64,
    pub errors: BoundedErrors,
}

/// Distinct fail-closed outcomes for inspecting a directory tree against a recency cutoff.
#[derive(Debug)]
pub enum TreeFreshness<T> {
    /// Every entry in the inspected tree is at or older than `cutoff_ns`.
    Stale(T),
    /// At least one entry was modified more recently than `cutoff_ns`.
    Recent,
    /// An entry or subdirectory could not be read/stat-ed (or changed type).
    Unreadable(io::Error),
    /// The walk hit `WALK_DEPTH_MAX` or `TREE_WALK_ENTRIES_MAX`.
    LimitExceeded,
}

/// Extract exact modification timestamp in nanoseconds since Unix epoch.
pub fn metadata_mtime_ns(metadata: &fs::Metadata) -> i128 {
    let secs = i128::from(metadata.mtime());
    let nsec = i128::from(metadata.mtime_nsec());
    assert!(nsec >= 0, "mtime_nsec must be non-negative: {nsec}");
    assert!(nsec < NANOS_PER_SECOND, "mtime_nsec out of range: {nsec}");
    secs * NANOS_PER_SECOND + nsec
}

/// Return the single canonical host lockfile path shared by root daemons and manual runs.
pub fn default_lock_path() -> NonRootAbsPath {
    #[cfg(target_os = "linux")]
    let raw = Path::new("/run/disk-cleanup/lock");
    #[cfg(not(target_os = "linux"))]
    let raw = Path::new("/var/db/disk-cleanup/lock");

    NonRootAbsPath::from_absolute(raw).expect("canonical default lockfile path is valid")
}

/// Pure calculation of filesystem usage matching `df`'s non-root usable percentage.
///
/// Uses exact `u128` ceiling division (`div_ceil`) so large block counts (`> 2^53`)
/// never suffer floating-point precision loss or integer overflow.
pub fn compute_disk_usage(path: &AbsPath, fs_stat: FilesystemStat) -> DiskUsage {
    let used_blocks = fs_stat.blocks_total.saturating_sub(fs_stat.blocks_free);
    let available_blocks = fs_stat.blocks_available;
    let usable_blocks_total = used_blocks.saturating_add(available_blocks);

    let used_percent = if usable_blocks_total == 0 {
        DiskPercent::FULL
    } else {
        let numerator = u128::from(used_blocks) * 100;
        let ceiling_percent = numerator.div_ceil(u128::from(usable_blocks_total)).min(100);
        let pct_u8 = u8::try_from(ceiling_percent).expect("clamped percentage in 0..=100 fits u8");
        DiskPercent::try_new(pct_u8).expect("clamped percentage fits DiskPercent")
    };

    let frag_bytes = fs_stat.fragment_size_bytes.get();
    let used_bytes = used_blocks.saturating_mul(frag_bytes);
    let available_bytes = available_blocks.saturating_mul(frag_bytes);

    DiskUsage {
        path: path.clone(),
        device_id: fs_stat.device_id,
        used_bytes,
        available_bytes,
        used_percent,
    }
}

/// Query filesystem usage via `statvfs` + `stat`.
pub fn stat_filesystem(path: &AbsPath) -> io::Result<DiskUsage> {
    let fs_stat = sys::statvfs_path(path)?;
    Ok(compute_disk_usage(path, fs_stat))
}

/// Return the highest-usage filesystem among existing candidate paths.
pub fn worst_disk_usage(paths: &[AbsPath]) -> io::Result<DiskUsage> {
    assert!(
        paths.len() <= WATCH_PATHS_MAX,
        "watch paths count {} exceeds WATCH_PATHS_MAX ({WATCH_PATHS_MAX})",
        paths.len()
    );

    let mut seen_devices = HashSet::with_capacity(paths.len());
    let mut usages = Vec::with_capacity(paths.len());

    for path in paths {
        if !path.as_path().exists() {
            continue;
        }
        let usage = match stat_filesystem(path) {
            Ok(val) => val,
            Err(err) => {
                log(&format!(
                    "warning: statvfs failed for {}: {err}",
                    path.display()
                ));
                continue;
            }
        };
        if !seen_devices.insert(usage.device_id) {
            continue;
        }
        usages.push(usage);
    }

    match usages
        .into_iter()
        .max_by_key(|usage| (usage.used_percent, Reverse(usage.available_bytes)))
    {
        Some(val) => Ok(val),
        None => stat_filesystem(&AbsPath::root()),
    }
}

/// Measure allocated disk bytes of a directory tree without following links.
pub fn dir_disk_usage(root: &NonRootAbsPath) -> u64 {
    let mut total_bytes: u64 = fs::symlink_metadata(root.as_path())
        .map(|meta| meta.blocks().saturating_mul(512))
        .unwrap_or(0);
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut entries_visited_count: usize = 0;
    let mut stack: Vec<(PathBuf, usize)> = Vec::with_capacity(WALK_DEPTH_MAX);
    stack.push((root.as_path().to_path_buf(), 0));

    let mut dirs_popped_count: usize = 0;
    while let Some((current, depth)) = stack.pop() {
        dirs_popped_count = dirs_popped_count.saturating_add(1);
        if dirs_popped_count > TREE_WALK_ENTRIES_MAX {
            return total_bytes;
        }
        if depth >= WALK_DEPTH_MAX {
            continue;
        }
        let read_dir = match fs::read_dir(&current) {
            Ok(iter) => iter,
            Err(_) => continue,
        };
        for entry_result in read_dir {
            entries_visited_count = entries_visited_count.saturating_add(1);
            if entries_visited_count > TREE_WALK_ENTRIES_MAX {
                return total_bytes;
            }
            let Ok(entry) = entry_result else {
                continue;
            };
            let entry_path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if meta.nlink() > 1 {
                let inode_key = (meta.dev(), meta.ino());
                if seen_inodes.contains(&inode_key) {
                    continue;
                }
                if seen_inodes.len() < INODES_TRACKED_MAX {
                    seen_inodes.insert(inode_key);
                }
            }
            // `st_blocks` is always in 512-byte units on POSIX.
            total_bytes = total_bytes.saturating_add(meta.blocks().saturating_mul(512));
            if meta.file_type().is_dir() && depth + 1 < WALK_DEPTH_MAX {
                stack.push((entry_path, depth + 1));
            }
        }
    }

    assert!(entries_visited_count <= TREE_WALK_ENTRIES_MAX);
    total_bytes
}

/// Verify `target_dir` is genuinely a Cargo build output directory.
pub fn is_cargo_target_dir(target_dir: &NonRootAbsPath) -> bool {
    let parent_dir = target_dir.parent();

    let Ok(dir_meta) = fs::symlink_metadata(target_dir.as_path()) else {
        return false;
    };
    if !dir_meta.file_type().is_dir() {
        return false;
    }

    let cargo_toml = parent_dir.as_path().join("Cargo.toml");
    let Ok(cargo_meta) = fs::symlink_metadata(&cargo_toml) else {
        return false;
    };
    if !cargo_meta.file_type().is_file() {
        return false;
    }

    if let Ok(cachedir_tag) = target_dir.join_relative(Path::new("CACHEDIR.TAG")) {
        let mut header_buf = [0u8; CACHEDIR_TAG_SIGNATURE_BYTES.len()];
        if let Ok(Some(bytes_read)) =
            sys::read_regular_prefix_nofollow(&cachedir_tag, &mut header_buf)
            && bytes_read == CACHEDIR_TAG_SIGNATURE_BYTES.len()
            && header_buf == CACHEDIR_TAG_SIGNATURE_BYTES
        {
            return true;
        }
    }

    for marker in [".cargo-lock", ".rustc_info.json"] {
        if let Ok(marker_meta) = fs::symlink_metadata(target_dir.as_path().join(marker))
            && marker_meta.file_type().is_file()
        {
            return true;
        }
    }

    false
}

/// Whether `dir` is a `target/` this tool renamed for deletion: a real directory named
/// `TARGET_TOMBSTONE_NAME` beside a `Cargo.toml`. Nothing else writes under that name,
/// so no Cargo marker, lock, or mtime check applies.
pub fn is_target_tombstone(dir: &NonRootAbsPath) -> bool {
    if dir.file_name().as_os_str().as_bytes() != TARGET_TOMBSTONE_NAME.as_bytes() {
        return false;
    }
    let Ok(dir_meta) = fs::symlink_metadata(dir.as_path()) else {
        return false;
    };
    if !dir_meta.file_type().is_dir() {
        return false;
    }
    let cargo_toml = dir.parent().as_path().join("Cargo.toml");
    fs::symlink_metadata(cargo_toml).is_ok_and(|meta| meta.file_type().is_file())
}

/// Verify `cache_dir` is a safe frontend build cache (`.svelte-kit` beside `package.json`
/// or `node_modules/.vite` beside `package.json`), never following symlinks.
pub fn is_frontend_cache_dir(cache_dir: &NonRootAbsPath) -> bool {
    let Ok(dir_meta) = fs::symlink_metadata(cache_dir.as_path()) else {
        return false;
    };
    if !dir_meta.file_type().is_dir() {
        return false;
    }

    let name = cache_dir.file_name();
    match name.as_os_str().as_bytes() {
        b".svelte-kit" => {
            let pkg_json = cache_dir.parent().as_path().join("package.json");
            fs::symlink_metadata(pkg_json).is_ok_and(|meta| meta.file_type().is_file())
        }
        b".vite" => {
            let Ok(parent_non_root) = NonRootAbsPath::try_from_abs(cache_dir.parent()) else {
                return false;
            };
            if parent_non_root.file_name().as_os_str().as_bytes() != b"node_modules" {
                return false;
            }
            if !fs::symlink_metadata(parent_non_root.as_path())
                .is_ok_and(|meta| meta.file_type().is_dir())
            {
                return false;
            }
            let pkg_json = parent_non_root.parent().as_path().join("package.json");
            fs::symlink_metadata(pkg_json).is_ok_and(|meta| meta.file_type().is_file())
        }
        _ => false,
    }
}

/// Acquire every Cargo lock file under `target_dir`, returning the full probe state so
/// callers can hold the locks across re-verification and the rename to a tombstone,
/// and log warnings on symlink/unreadable/unexpected errors.
pub fn probe_cargo_target_locks(target_dir: &NonRootAbsPath) -> CargoTargetLocks {
    let probe = sys::try_acquire_cargo_target_locks(target_dir);
    match &probe {
        CargoTargetLocks::SymlinkOrUnreadable(err) => {
            log(&format!(
                "warning: cannot safely open Cargo locks under {}: {err}; treating target as locked",
                target_dir.display()
            ));
        }
        CargoTargetLocks::UnexpectedError(err) => {
            log(&format!(
                "warning: flock check failed under {}: {err}; treating target as locked",
                target_dir.display()
            ));
        }
        CargoTargetLocks::LimitExceeded => {
            log(&format!(
                "warning: too many directories to probe for Cargo locks under {}; treating target as locked",
                target_dir.display()
            ));
        }
        CargoTargetLocks::Held(_) | CargoTargetLocks::Locked => {}
    }
    probe
}

/// Find the most recent mtime inside a build artifact directory (`CargoTarget` or
/// `FrontendCache`) using `dirfd`-anchored `O_DIRECTORY | O_NOFOLLOW` traversal.
///
/// Skips recursing into directory names listed in `skip_children` (e.g. Cargo's
/// `deps/` and `examples/`, while inspecting all subdirectories for Vite/SvelteKit
/// caches where `node_modules/.vite/deps/` holds the cache itself).
pub fn latest_artifact_mtime_ns(
    artifact_dir: &NonRootAbsPath,
    cutoff: MtimeCutoff,
    depth_max: usize,
    skip_children: &[&str],
) -> TreeFreshness<i128> {
    assert!(depth_max >= 1, "depth_max must be at least 1");
    assert!(
        depth_max <= WALK_DEPTH_MAX,
        "depth_max exceeds WALK_DEPTH_MAX"
    );

    let parent_abs = artifact_dir.parent();
    let root_name = artifact_dir.file_name();
    let (root_dir, root_stat) = match sys::open_dir_entry_nofollow(&parent_abs, &root_name) {
        Ok(opened) => opened,
        Err(err) => return TreeFreshness::Unreadable(err),
    };
    let mut newest_ns = root_stat.mtime_ns;
    if cutoff.is_recent(newest_ns) {
        return TreeFreshness::Recent;
    }

    let root_device_id = root_stat.device_id;
    let mut entries_visited_count: usize = 0;
    let mut iterations_count: usize = 0;
    let iterations_max = TREE_WALK_ENTRIES_MAX.saturating_mul(2).saturating_add(1024);

    let mut stack: Vec<(sys::OpenDir, usize)> = Vec::with_capacity(depth_max);
    stack.push((root_dir, 0));

    while !stack.is_empty() {
        iterations_count = iterations_count.saturating_add(1);
        if iterations_count > iterations_max {
            return TreeFreshness::LimitExceeded;
        }
        assert!(
            stack.len() <= depth_max,
            "latest_artifact_mtime_ns stack exceeded depth_max"
        );

        let next_step = {
            let (current_dir, depth) = stack.last_mut().expect("stack is non-empty");
            (current_dir.next_entry(), *depth)
        };

        let (entry_name, depth) = match next_step {
            (Ok(Some(name)), depth) => (name, depth),
            (Ok(None), _) => {
                stack.pop();
                continue;
            }
            (Err(err), _) => return TreeFreshness::Unreadable(err),
        };

        entries_visited_count = entries_visited_count.saturating_add(1);
        if entries_visited_count > TREE_WALK_ENTRIES_MAX {
            return TreeFreshness::LimitExceeded;
        }

        // Fail closed: disappearing/unreadable child could belong to an active build.
        let entry_stat = {
            let (current_dir, _) = stack.last().expect("stack is non-empty");
            match current_dir.fstatat_nofollow(&entry_name) {
                Ok(stat) => stat,
                Err(err) => return TreeFreshness::Unreadable(err),
            }
        };
        if cutoff.is_recent(entry_stat.mtime_ns) {
            return TreeFreshness::Recent;
        }
        if entry_stat.mtime_ns > newest_ns {
            newest_ns = entry_stat.mtime_ns;
        }

        if entry_stat.is_dir {
            let is_skipped_child = entry_name
                .to_str()
                .is_some_and(|name| skip_children.contains(&name));
            if !is_skipped_child && depth + 1 < depth_max {
                if entry_stat.device_id != root_device_id {
                    return TreeFreshness::Unreadable(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing to cross mountpoint during target inspect: {entry_name}"),
                    ));
                }
                let opened_sub = {
                    let (current_dir, _) = stack.last().expect("stack is non-empty");
                    current_dir.open_subdir_nofollow(&entry_name)
                };
                let (subdir, opened_stat) = match opened_sub {
                    Ok(pair) => pair,
                    Err(err) => return TreeFreshness::Unreadable(err),
                };
                if opened_stat.device_id != root_device_id {
                    return TreeFreshness::Unreadable(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing to cross mountpoint during target inspect: {entry_name}"),
                    ));
                }
                if cutoff.is_recent(opened_stat.mtime_ns) {
                    return TreeFreshness::Recent;
                }
                if opened_stat.mtime_ns > newest_ns {
                    newest_ns = opened_stat.mtime_ns;
                }
                stack.push((subdir, depth + 1));
            }
        }
    }

    assert!(
        cutoff.accepts(newest_ns),
        "returned mtime must satisfy cutoff"
    );
    TreeFreshness::Stale(newest_ns)
}

/// Single-pass `dirfd`-anchored mtime + disk-usage inspection for a `/tmp/nix-*` tree.
///
/// Opens the root and every subdirectory with `O_DIRECTORY | O_NOFOLLOW`, refuses
/// mountpoint crossings, and distinguishes recent modifications from unreadable
/// entries and walk depth/entry limits.
pub fn inspect_tmp_tree(
    root: &NonRootAbsPath,
    cutoff: MtimeCutoff,
) -> TreeFreshness<TmpTreeSummary> {
    let parent_abs = root.parent();
    let root_name = root.file_name();
    let (root_dir, root_stat) = match sys::open_dir_entry_nofollow(&parent_abs, &root_name) {
        Ok(opened) => opened,
        Err(err) => return TreeFreshness::Unreadable(err),
    };
    inspect_open_tmp_tree(root_dir, root_stat, cutoff)
}

/// Inspect an already-opened `O_DIRECTORY | O_NOFOLLOW` directory stream without
/// re-opening the root by pathname.
pub fn inspect_open_tmp_tree(
    root_dir: sys::OpenDir,
    root_stat: sys::DirEntryStat,
    cutoff: MtimeCutoff,
) -> TreeFreshness<TmpTreeSummary> {
    let mut newest_ns = root_stat.mtime_ns;
    if cutoff.is_recent(newest_ns) {
        return TreeFreshness::Recent;
    }

    let root_device_id = root_stat.device_id;
    let mut total_bytes: u64 = root_stat.blocks.saturating_mul(512);
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut entries_visited_count: usize = 0;
    let mut iterations_count: usize = 0;
    let iterations_max = TREE_WALK_ENTRIES_MAX.saturating_mul(2).saturating_add(1024);

    let mut stack: Vec<(sys::OpenDir, usize)> = Vec::with_capacity(WALK_DEPTH_MAX);
    stack.push((root_dir, 0));

    while !stack.is_empty() {
        iterations_count = iterations_count.saturating_add(1);
        if iterations_count > iterations_max {
            return TreeFreshness::LimitExceeded;
        }
        assert!(
            stack.len() <= WALK_DEPTH_MAX,
            "inspect_tmp_tree stack exceeded WALK_DEPTH_MAX"
        );

        let next_step = {
            let (current_dir, depth) = stack.last_mut().expect("stack is non-empty");
            (current_dir.next_entry(), *depth)
        };

        let (entry_name, depth) = match next_step {
            (Ok(Some(name)), depth) => (name, depth),
            (Ok(None), _) => {
                stack.pop();
                continue;
            }
            (Err(err), _) => return TreeFreshness::Unreadable(err),
        };

        entries_visited_count = entries_visited_count.saturating_add(1);
        if entries_visited_count > TREE_WALK_ENTRIES_MAX {
            return TreeFreshness::LimitExceeded;
        }

        let entry_stat = {
            let (current_dir, _) = stack.last().expect("stack is non-empty");
            match current_dir.fstatat_nofollow(&entry_name) {
                Ok(stat) => stat,
                Err(err) => return TreeFreshness::Unreadable(err),
            }
        };
        if cutoff.is_recent(entry_stat.mtime_ns) {
            return TreeFreshness::Recent;
        }
        if entry_stat.mtime_ns > newest_ns {
            newest_ns = entry_stat.mtime_ns;
        }

        let count_blocks = if entry_stat.nlink > 1 {
            let inode_key = (entry_stat.device_id, entry_stat.ino);
            if seen_inodes.contains(&inode_key) {
                false
            } else {
                if seen_inodes.len() < INODES_TRACKED_MAX {
                    seen_inodes.insert(inode_key);
                }
                true
            }
        } else {
            true
        };
        if count_blocks {
            total_bytes = total_bytes.saturating_add(entry_stat.blocks.saturating_mul(512));
        }

        if entry_stat.is_dir {
            if depth + 1 >= WALK_DEPTH_MAX {
                return TreeFreshness::LimitExceeded;
            }
            if entry_stat.device_id != root_device_id {
                return TreeFreshness::Unreadable(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to cross mountpoint during inspect: {entry_name}"),
                ));
            }
            let opened_sub = {
                let (current_dir, _) = stack.last().expect("stack is non-empty");
                current_dir.open_subdir_nofollow(&entry_name)
            };
            let (subdir, opened_stat) = match opened_sub {
                Ok(pair) => pair,
                Err(err) => return TreeFreshness::Unreadable(err),
            };
            if opened_stat.device_id != root_device_id {
                return TreeFreshness::Unreadable(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to cross mountpoint during inspect: {entry_name}"),
                ));
            }
            if cutoff.is_recent(opened_stat.mtime_ns) {
                return TreeFreshness::Recent;
            }
            if opened_stat.mtime_ns > newest_ns {
                newest_ns = opened_stat.mtime_ns;
            }
            stack.push((subdir, depth + 1));
        }
    }

    assert!(
        cutoff.accepts(newest_ns),
        "returned tmp tree must satisfy cutoff"
    );
    TreeFreshness::Stale(TmpTreeSummary {
        mtime_latest_ns: newest_ns,
        size_bytes: total_bytes,
    })
}

struct PendingArtifact {
    path: NonRootAbsPath,
    kind: BuildArtifactKind,
    worktree: Option<NonRootAbsPath>,
    /// Directory checked for open editors/shells and running `lune` flows
    /// (the Git worktree root when inside a worktree, otherwise the project root).
    scope_dir: NonRootAbsPath,
}

/// Discover stale Nix `result*` symlinks, Cargo `target/` dirs, and frontend caches
/// under `projects_dir` using fixed-depth enumeration (`<= 3` levels) plus
/// `git worktree list` per discovered repository.
///
/// Never descends into `node_modules`, `target`, tombstones, or hidden directories.
/// Protects any worktree with a running `lune` flow, open editor/shell, or active
/// Cargo build lock, except that an idle session no longer in use doesn't count (see
/// `idle_session_protection`), and logs why each skipped candidate was skipped.
pub fn scan_projects(
    projects_dir: &SafeProjectsDir,
    config: &ProjectScanConfig,
    processes: &dyn ProcessTable,
) -> ProjectScanResult {
    let flows = lune::query_flows();
    scan_projects_with_flows(projects_dir, config, &flows, processes)
}

/// Same as `scan_projects` with an injected `LuneFlows` snapshot (for deterministic tests).
pub fn scan_projects_with_flows(
    projects_dir: &SafeProjectsDir,
    config: &ProjectScanConfig,
    flows: &LuneFlows,
    processes: &dyn ProcessTable,
) -> ProjectScanResult {
    let mut result = ProjectScanResult::default();
    if !projects_dir.as_path().is_dir() {
        return result;
    }

    let result_mtime_max_ns = config.result_mtime_max_ns();
    let git_bin = process::find_executable_in_path("git");
    let canon_projects_dir = fs::canonicalize(projects_dir.as_path()).ok();

    let mut entries_visited_count: usize = 0;
    let mut entries_limit_warned = false;
    let mut candidates_limit_warned = false;
    let mut git_repos_queried_count: usize = 0;

    let mut seen_result_paths: HashSet<NonRootAbsPath> = HashSet::new();
    let mut seen_roots: HashSet<NonRootAbsPath> = HashSet::new();
    let mut discovered_roots: Vec<NonRootAbsPath> = Vec::new();
    let mut visited_for_results: HashSet<AbsPath> = HashSet::new();
    let mut known_git_dirs: HashSet<PathBuf> = HashSet::new();
    let mut worktree_map: HashMap<NonRootAbsPath, GitWorktree> = HashMap::new();

    // Level-order discovery up to `PROJECTS_DISCOVERY_DEPTH_MAX` so parent repos
    // (e.g. `~/Projects/misc/<repo>`) call `git worktree list` once before depth 3
    // visits each worktree inside them.
    let mut queue: VecDeque<(AbsPath, usize)> = VecDeque::new();
    queue.push_back((projects_dir.as_abs().clone(), 0));

    let mut dirs_popped_count: usize = 0;
    'discover: while let Some((current, depth)) = queue.pop_front() {
        dirs_popped_count = dirs_popped_count.saturating_add(1);
        if dirs_popped_count > PROJECTS_WALK_ENTRIES_MAX {
            if !entries_limit_warned {
                entries_limit_warned = true;
                log(&format!(
                    "warning: scan {}: exceeded {PROJECTS_WALK_ENTRIES_MAX} entries limit; continuing with discovered candidates",
                    projects_dir.display()
                ));
            }
            break;
        }
        visited_for_results.insert(current.clone());

        let read_dir = match fs::read_dir(current.as_path()) {
            Ok(iter) => iter,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(err) => {
                result
                    .errors
                    .push_truncated(format!("scan {}: {err}", current.display()));
                continue;
            }
        };

        for entry_result in read_dir {
            entries_visited_count = entries_visited_count.saturating_add(1);
            if entries_visited_count > PROJECTS_WALK_ENTRIES_MAX {
                if !entries_limit_warned {
                    entries_limit_warned = true;
                    log(&format!(
                        "warning: scan {}: exceeded {PROJECTS_WALK_ENTRIES_MAX} entries limit; continuing with discovered candidates",
                        projects_dir.display()
                    ));
                }
                break 'discover;
            }

            let Ok(entry) = entry_result else {
                continue;
            };
            let file_name_os = entry.file_name();
            let Ok(entry_name) = EntryName::try_from_os_str(&file_name_os) else {
                continue;
            };
            let Ok(entry_path) = current.join_entry(&entry_name) else {
                continue;
            };
            let Ok(entry_meta) = fs::symlink_metadata(entry_path.as_path()) else {
                continue;
            };
            let file_name_lossy = file_name_os.to_string_lossy();
            let file_type = entry_meta.file_type();

            if file_type.is_symlink() {
                maybe_collect_stale_result_symlink(
                    projects_dir,
                    &entry_path,
                    &file_name_lossy,
                    &entry_meta,
                    result_mtime_max_ns,
                    &mut seen_result_paths,
                    &mut result.stale_results,
                    &mut candidates_limit_warned,
                );
                continue;
            }

            if !file_type.is_dir() {
                continue;
            }

            if file_name_lossy.starts_with('.')
                || SKIP_WALK_DIRS.contains(&file_name_lossy.as_ref())
                || file_name_lossy == "target"
                || file_name_lossy == TARGET_TOMBSTONE_NAME
            {
                continue;
            }

            if seen_roots.len() < CANDIDATES_MAX {
                if seen_roots.insert(entry_path.clone()) {
                    discovered_roots.push(entry_path.clone());
                }
            } else {
                warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
            }

            if let Some(git_path) = git_bin.as_deref()
                && git_repos_queried_count < GIT_REPOS_MAX
                && git::is_git_repo_dir(&entry_path)
            {
                let canon_entry = fs::canonicalize(entry_path.as_path())
                    .unwrap_or_else(|_| entry_path.as_path().to_path_buf());
                if known_git_dirs.insert(canon_entry) {
                    git_repos_queried_count = git_repos_queried_count.saturating_add(1);
                    let repo_worktrees = git::list_repo_worktrees(
                        git_path,
                        &entry_path,
                        projects_dir,
                        canon_projects_dir.as_deref(),
                    );
                    for wt in repo_worktrees {
                        if worktree_map.len() >= CANDIDATES_MAX {
                            warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
                            break;
                        }
                        let canon_wt = fs::canonicalize(wt.path.as_path())
                            .unwrap_or_else(|_| wt.path.as_path().to_path_buf());
                        known_git_dirs.insert(canon_wt);
                        if seen_roots.len() < CANDIDATES_MAX && seen_roots.insert(wt.path.clone()) {
                            discovered_roots.push(wt.path.clone());
                        }
                        worktree_map.entry(wt.path.clone()).or_insert(wt);
                    }
                }
            }

            let next_depth = depth.saturating_add(1);
            if next_depth < PROJECTS_DISCOVERY_DEPTH_MAX {
                queue.push_back((entry_path.as_abs().clone(), next_depth));
            }
        }
    }

    // Order Git worktree roots deepest-first (tie-breaking lexicographically for
    // determinism) so nested Git repos/submodules claim their own artifacts before
    // any enclosing worktree, and worktrees claim `backend/target` before non-worktree
    // child roots visit the same directory.
    let mut sorted_worktree_roots: Vec<NonRootAbsPath> = worktree_map.keys().cloned().collect();
    sorted_worktree_roots.sort_by(|left, right| {
        let left_depth = left.as_path().components().count();
        let right_depth = right.as_path().components().count();
        right_depth.cmp(&left_depth).then_with(|| {
            left.as_os_str()
                .as_bytes()
                .cmp(right.as_os_str().as_bytes())
        })
    });

    let mut ordered_roots: Vec<(NonRootAbsPath, Option<NonRootAbsPath>)> = Vec::with_capacity(
        sorted_worktree_roots
            .len()
            .saturating_add(discovered_roots.len()),
    );
    for wt_path in sorted_worktree_roots {
        ordered_roots.push((wt_path.clone(), Some(wt_path)));
    }
    for root in &discovered_roots {
        if !worktree_map.contains_key(root) {
            ordered_roots.push((root.clone(), None));
        }
    }
    assert!(ordered_roots.len() <= CANDIDATES_MAX.saturating_mul(2));

    // Also inspect direct `result` / `result-*` symlinks inside worktree roots discovered
    // at depth >= `PROJECTS_DISCOVERY_DEPTH_MAX` (or via `git worktree list`) that were
    // not enumerated as parent directories during BFS above.
    for (root, _) in &ordered_roots {
        if visited_for_results.contains(root.as_abs()) {
            continue;
        }
        if entries_visited_count > PROJECTS_WALK_ENTRIES_MAX {
            break;
        }
        visited_for_results.insert(root.as_abs().clone());
        let Ok(read_dir) = fs::read_dir(root.as_path()) else {
            continue;
        };
        for entry_result in read_dir {
            entries_visited_count = entries_visited_count.saturating_add(1);
            if entries_visited_count > PROJECTS_WALK_ENTRIES_MAX {
                if !entries_limit_warned {
                    entries_limit_warned = true;
                    log(&format!(
                        "warning: scan {}: exceeded {PROJECTS_WALK_ENTRIES_MAX} entries limit; continuing with discovered candidates",
                        projects_dir.display()
                    ));
                }
                break;
            }
            let Ok(entry) = entry_result else {
                continue;
            };
            let file_name_os = entry.file_name();
            let file_name_lossy = file_name_os.to_string_lossy();
            if file_name_lossy != "result" && !file_name_lossy.starts_with("result-") {
                continue;
            }
            let Ok(entry_name) = EntryName::try_from_os_str(&file_name_os) else {
                continue;
            };
            let Ok(entry_path) = root.join_entry(&entry_name) else {
                continue;
            };
            let Ok(entry_meta) = fs::symlink_metadata(entry_path.as_path()) else {
                continue;
            };
            if entry_meta.file_type().is_symlink() {
                maybe_collect_stale_result_symlink(
                    projects_dir,
                    &entry_path,
                    &file_name_lossy,
                    &entry_meta,
                    result_mtime_max_ns,
                    &mut seen_result_paths,
                    &mut result.stale_results,
                    &mut candidates_limit_warned,
                );
            }
        }
    }

    let mut seen_tombstones: HashSet<NonRootAbsPath> = HashSet::new();
    let mut seen_artifacts: HashSet<NonRootAbsPath> = HashSet::new();
    let mut pending_artifacts: Vec<PendingArtifact> = Vec::new();

    for (root, worktree) in &ordered_roots {
        for rel_str in CARGO_TOMBSTONE_REL_PATHS {
            let Some(path) = probe_real_subdir_no_symlinks(root, Path::new(rel_str)) else {
                continue;
            };
            if !seen_tombstones.insert(path.clone()) {
                continue;
            }
            if is_target_tombstone(&path) {
                if result.target_tombstones.len() < CANDIDATES_MAX {
                    let size_bytes = dir_disk_usage(&path);
                    result
                        .target_tombstones
                        .push(TargetTombstoneCandidate { path, size_bytes });
                } else {
                    warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
                }
            }
        }

        for rel_str in CARGO_TARGET_REL_PATHS {
            let Some(path) = probe_real_subdir_no_symlinks(root, Path::new(rel_str)) else {
                continue;
            };
            if !seen_artifacts.insert(path.clone()) {
                continue;
            }
            if is_cargo_target_dir(&path) {
                if pending_artifacts.len() < CANDIDATES_MAX {
                    let scope_dir = worktree.clone().unwrap_or_else(|| root.clone());
                    pending_artifacts.push(PendingArtifact {
                        path,
                        kind: BuildArtifactKind::CargoTarget,
                        worktree: worktree.clone(),
                        scope_dir,
                    });
                } else {
                    warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
                }
            }
        }

        for rel_str in FRONTEND_CACHE_REL_PATHS {
            let Some(path) = probe_real_subdir_no_symlinks(root, Path::new(rel_str)) else {
                continue;
            };
            if !seen_artifacts.insert(path.clone()) {
                continue;
            }
            if is_frontend_cache_dir(&path) {
                if pending_artifacts.len() < CANDIDATES_MAX {
                    let scope_dir = worktree.clone().unwrap_or_else(|| root.clone());
                    pending_artifacts.push(PendingArtifact {
                        path,
                        kind: BuildArtifactKind::FrontendCache,
                        worktree: worktree.clone(),
                        scope_dir,
                    });
                } else {
                    warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
                }
            }
        }
    }

    // Check active processes (open editors, shells, agents, compilers) across every
    // candidate worktree/project root in one `/proc` or `lsof` pass. Fail closed if
    // process inspection itself fails so we never delete under an active session.
    let mut unique_scopes: Vec<NonRootAbsPath> = Vec::new();
    let mut seen_scopes: HashSet<NonRootAbsPath> = HashSet::new();
    for artifact in &pending_artifacts {
        if seen_scopes.insert(artifact.scope_dir.clone()) {
            unique_scopes.push(artifact.scope_dir.clone());
        }
    }
    let occupied_scopes: Option<HashMap<NonRootAbsPath, Occupancy>> = match sys::inspect_occupancies(
        processes,
        &unique_scopes,
    ) {
        Ok(occupancies) => Some(unique_scopes.into_iter().zip(occupancies).collect()),
        Err(err) => {
            log(&format!(
                "warning: failed to inspect active processes for build candidates: {err}; failing closed"
            ));
            None
        }
    };

    if let LuneFlows::ProbeFailed(err) = flows {
        log(&format!(
            "warning: lune flow list failed ({err}); failing closed and skipping build artifacts"
        ));
    }

    // Evaluate merged + clean eligibility only for worktrees that hold verified
    // build artifacts and are not already protected by a running flow or open session.
    let merged_clean_worktrees = find_merged_clean_worktrees(
        git_bin.as_deref(),
        &pending_artifacts,
        &worktree_map,
        flows,
        occupied_scopes.as_ref(),
    );

    let emergency_armed = matches!(
        config.strategy,
        CleanupStrategy::Pressure { emergency, .. } if emergency.is_armed()
    );

    for pending in pending_artifacts {
        let label = pending.kind.label();

        // 1-4. Activity protections: running `lune` flow, open editor/shell, active Cargo
        //      build, or an activity probe that failed (fail closed). Below the emergency
        //      floor, a protected Rust `target/` becomes a last-resort candidate instead.
        let protection =
            match artifact_protection(&pending, occupied_scopes.as_ref(), flows, config.now_ns) {
                ArtifactProtection::Clear => None,
                ArtifactProtection::Unverifiable(why) => {
                    result.targets_skipped_active_count += 1;
                    log(&format!(
                        "skipped {label} ({why}): {}",
                        pending.path.display()
                    ));
                    continue;
                }
                ArtifactProtection::Active(why) => Some(why),
            };
        if let Some(why) = protection {
            if emergency_armed && pending.kind == BuildArtifactKind::CargoTarget {
                if result.target_candidates.len() < CANDIDATES_MAX {
                    let size_bytes = dir_disk_usage(&pending.path);
                    result.target_candidates.push(TargetCandidate {
                        path: pending.path,
                        kind: pending.kind,
                        reason: CleanupReason::Emergency {
                            scope_dir: pending.scope_dir,
                            protection: why,
                        },
                        size_bytes,
                    });
                } else {
                    warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
                }
            } else {
                result.targets_skipped_active_count += 1;
                log(&format!(
                    "skipped {label} ({why}): {}",
                    pending.path.display()
                ));
            }
            continue;
        }

        // 5. Tier 0: clean, idle worktree whose branch is already merged or deleted upstream.
        if let Some(wt_path) = &pending.worktree
            && let Some((branch, head_oid)) = merged_clean_worktrees.get(wt_path)
        {
            match latest_artifact_mtime_ns(
                &pending.path,
                MtimeCutoff::Unbounded,
                TARGET_MTIME_DEPTH_MAX,
                pending.kind.skip_mtime_children(),
            ) {
                TreeFreshness::Stale(mtime_latest_ns) => {
                    if result.target_candidates.len() < CANDIDATES_MAX {
                        let size_bytes = dir_disk_usage(&pending.path);
                        result.target_candidates.push(TargetCandidate {
                            path: pending.path,
                            kind: pending.kind,
                            reason: CleanupReason::MergedWorktree {
                                worktree: wt_path.clone(),
                                branch: branch.clone(),
                                head_oid: head_oid.clone(),
                                mtime_latest_ns,
                            },
                            size_bytes,
                        });
                    } else {
                        warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
                    }
                }
                TreeFreshness::Recent => {
                    unreachable!("MtimeCutoff::Unbounded cannot report TreeFreshness::Recent")
                }
                TreeFreshness::Unreadable(err) => {
                    result.targets_skipped_unreadable_count += 1;
                    log(&format!(
                        "warning: skipped {label} (unreadable): {} ({err})",
                        pending.path.display()
                    ));
                }
                TreeFreshness::LimitExceeded => {
                    result.targets_skipped_unreadable_count += 1;
                    log(&format!(
                        "warning: skipped {label} (walk limit exceeded): {}",
                        pending.path.display()
                    ));
                }
            }
            continue;
        }

        // 6. Tier 1: pressure mode (any age, ranked largest LRU first) or age-based (`--force`).
        match config.strategy {
            CleanupStrategy::Pressure { .. } => {
                match latest_artifact_mtime_ns(
                    &pending.path,
                    MtimeCutoff::Unbounded,
                    TARGET_MTIME_DEPTH_MAX,
                    pending.kind.skip_mtime_children(),
                ) {
                    TreeFreshness::Stale(mtime_latest_ns) => {
                        if result.target_candidates.len() < CANDIDATES_MAX {
                            let size_bytes = dir_disk_usage(&pending.path);
                            result.target_candidates.push(TargetCandidate {
                                path: pending.path,
                                kind: pending.kind,
                                reason: CleanupReason::PressureLru {
                                    scope_dir: pending.scope_dir,
                                    mtime_latest_ns,
                                },
                                size_bytes,
                            });
                        } else {
                            warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
                        }
                    }
                    TreeFreshness::Recent => {
                        unreachable!("MtimeCutoff::Unbounded cannot report TreeFreshness::Recent")
                    }
                    TreeFreshness::Unreadable(err) => {
                        result.targets_skipped_unreadable_count += 1;
                        log(&format!(
                            "warning: skipped {label} (unreadable): {} ({err})",
                            pending.path.display()
                        ));
                    }
                    TreeFreshness::LimitExceeded => {
                        result.targets_skipped_unreadable_count += 1;
                        log(&format!(
                            "warning: skipped {label} (walk limit exceeded): {}",
                            pending.path.display()
                        ));
                    }
                }
            }
            CleanupStrategy::AgeBased { target_age } => {
                let target_mtime_max_ns = target_age.cutoff_before(config.now_ns);
                match latest_artifact_mtime_ns(
                    &pending.path,
                    MtimeCutoff::AtMost(target_mtime_max_ns),
                    TARGET_MTIME_DEPTH_MAX,
                    pending.kind.skip_mtime_children(),
                ) {
                    TreeFreshness::Stale(mtime_latest_ns) => {
                        if result.target_candidates.len() < CANDIDATES_MAX {
                            let size_bytes = dir_disk_usage(&pending.path);
                            result.target_candidates.push(TargetCandidate {
                                path: pending.path,
                                kind: pending.kind,
                                reason: CleanupReason::Idle {
                                    scope_dir: pending.scope_dir,
                                    mtime_latest_ns,
                                    cutoff_ns: target_mtime_max_ns,
                                },
                                size_bytes,
                            });
                        } else {
                            warn_candidates_limit_once(projects_dir, &mut candidates_limit_warned);
                        }
                    }
                    TreeFreshness::Recent => {
                        result.targets_skipped_recent_count += 1;
                        log(&format!(
                            "skipped {label} (modified within idle window): {}",
                            pending.path.display()
                        ));
                    }
                    TreeFreshness::Unreadable(err) => {
                        result.targets_skipped_unreadable_count += 1;
                        log(&format!(
                            "warning: skipped {label} (unreadable): {} ({err})",
                            pending.path.display()
                        ));
                    }
                    TreeFreshness::LimitExceeded => {
                        result.targets_skipped_unreadable_count += 1;
                        log(&format!(
                            "warning: skipped {label} (walk limit exceeded): {}",
                            pending.path.display()
                        ));
                    }
                }
            }
        }
    }

    result.stale_results.sort_by_key(|&(_, mtime_ns)| mtime_ns);
    result.target_tombstones.sort_by(|left, right| {
        right.size_bytes.cmp(&left.size_bytes).then_with(|| {
            left.path
                .as_os_str()
                .as_bytes()
                .cmp(right.path.as_os_str().as_bytes())
        })
    });
    let now_ns = config.now_ns;
    result.target_candidates.sort_by(|left, right| {
        let left_tier = left.reason.tier();
        let right_tier = right.reason.tier();
        left_tier
            .cmp(&right_tier)
            .then_with(|| {
                if left_tier == 0 || left_tier == 2 {
                    right.size_bytes.cmp(&left.size_bytes).then_with(|| {
                        left.reason
                            .mtime_latest_ns()
                            .cmp(&right.reason.mtime_latest_ns())
                    })
                } else {
                    right
                        .pressure_priority_score(now_ns)
                        .cmp(&left.pressure_priority_score(now_ns))
                        .then_with(|| right.size_bytes.cmp(&left.size_bytes))
                        .then_with(|| {
                            left.reason
                                .mtime_latest_ns()
                                .cmp(&right.reason.mtime_latest_ns())
                        })
                }
            })
            .then_with(|| {
                left.path
                    .as_os_str()
                    .as_bytes()
                    .cmp(right.path.as_os_str().as_bytes())
            })
    });

    assert!(result.stale_results.len() <= CANDIDATES_MAX);
    assert!(result.target_candidates.len() <= CANDIDATES_MAX);
    assert!(result.target_tombstones.len() <= CANDIDATES_MAX);
    assert!(result.errors.len() <= ERRORS_MAX);
    result
}

fn warn_candidates_limit_once(projects_dir: &SafeProjectsDir, warned: &mut bool) {
    if !*warned {
        *warned = true;
        log(&format!(
            "warning: scan {}: exceeded {CANDIDATES_MAX} candidate limit; continuing with discovered candidates",
            projects_dir.display()
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn maybe_collect_stale_result_symlink(
    projects_dir: &SafeProjectsDir,
    entry_path: &NonRootAbsPath,
    file_name_lossy: &str,
    entry_meta: &fs::Metadata,
    result_mtime_max_ns: i128,
    seen_result_paths: &mut HashSet<NonRootAbsPath>,
    stale_results: &mut Vec<(NonRootAbsPath, i128)>,
    candidates_limit_warned: &mut bool,
) {
    if (file_name_lossy == "result" || file_name_lossy.starts_with("result-"))
        && let Ok(link_target) = fs::read_link(entry_path.as_path())
    {
        let mtime_ns = metadata_mtime_ns(entry_meta);
        let target_bytes = link_target.as_os_str().as_bytes();
        let is_stale_nix_link = target_bytes.len() > b"/nix/store/".len()
            && target_bytes.starts_with(b"/nix/store/")
            && mtime_ns <= result_mtime_max_ns;
        if is_stale_nix_link && seen_result_paths.insert(entry_path.clone()) {
            if stale_results.len() < CANDIDATES_MAX {
                stale_results.push((entry_path.clone(), mtime_ns));
            } else {
                warn_candidates_limit_once(projects_dir, candidates_limit_warned);
            }
        }
    }
}

/// Resolve `root/<rel>` only if every component along `rel` is a real directory
/// (never traversing a symlink).
fn probe_real_subdir_no_symlinks(root: &NonRootAbsPath, rel: &Path) -> Option<NonRootAbsPath> {
    assert!(!rel.as_os_str().is_empty(), "rel path must be non-empty");
    let mut current = root.clone();
    let mut depth: usize = 0;
    for component in rel.components() {
        depth = depth.saturating_add(1);
        if depth > WALK_DEPTH_MAX {
            return None;
        }
        let Component::Normal(part) = component else {
            return None;
        };
        let name = EntryName::try_from_os_str(part).ok()?;
        let next = current.join_entry(&name).ok()?;
        let meta = fs::symlink_metadata(next.as_path()).ok()?;
        if !meta.file_type().is_dir() {
            return None;
        }
        current = next;
    }
    assert!(depth > 0);
    Some(current)
}

fn find_merged_clean_worktrees(
    git_bin: Option<&Path>,
    pending_artifacts: &[PendingArtifact],
    worktree_map: &HashMap<NonRootAbsPath, GitWorktree>,
    flows: &LuneFlows,
    occupied_scopes: Option<&HashMap<NonRootAbsPath, Occupancy>>,
) -> HashMap<NonRootAbsPath, (String, String)> {
    assert!(pending_artifacts.len() <= CANDIDATES_MAX);
    let Some(git_path) = git_bin else {
        return HashMap::new();
    };
    let Some(occupied) = occupied_scopes else {
        return HashMap::new();
    };
    if matches!(flows, LuneFlows::ProbeFailed(_)) {
        return HashMap::new();
    }

    let mut candidate_wts: Vec<NonRootAbsPath> = Vec::new();
    let mut seen_wts: HashSet<NonRootAbsPath> = HashSet::new();
    for artifact in pending_artifacts {
        let Some(wt_path) = &artifact.worktree else {
            continue;
        };
        let occupancy = occupied
            .get(wt_path)
            .expect("every pending worktree was inspected");
        if *occupancy != Occupancy::Busy && seen_wts.insert(wt_path.clone()) {
            let canon_wt = fs::canonicalize(wt_path.as_path()).ok();
            let canon_artifact = fs::canonicalize(artifact.path.as_path()).ok();
            if matches!(
                flows.protection_for(
                    wt_path,
                    canon_wt.as_deref(),
                    Some(&artifact.path),
                    canon_artifact.as_deref(),
                ),
                LuneProtection::Clear(_)
            ) {
                candidate_wts.push(wt_path.clone());
            }
        }
    }
    if candidate_wts.is_empty() {
        return HashMap::new();
    }

    let mut repo_states: HashMap<NonRootAbsPath, RepoBranchState> = HashMap::new();
    let mut cleanable: HashMap<NonRootAbsPath, (String, String)> =
        HashMap::with_capacity(candidate_wts.len());

    for wt_path in candidate_wts {
        let Some(wt) = worktree_map.get(&wt_path) else {
            continue;
        };
        let Some(branch) = wt.branch.as_deref() else {
            continue;
        };
        let Some(head_oid) = wt.head_oid.as_deref() else {
            continue;
        };
        let branch_state = repo_states
            .entry(wt.repo_dir.clone())
            .or_insert_with(|| git::inspect_repo_branches(git_path, &wt.repo_dir));
        if !branch_state.is_branch_merged_or_gone(branch) {
            continue;
        }
        if !git::is_worktree_clean(git_path, &wt_path) {
            continue;
        }
        cleanable.insert(wt_path, (branch.to_string(), head_oid.to_string()));
    }

    cleanable
}

/// Pure discovery of stale `/tmp/nix-*`, `/tmp/cargo-mutants-*`, and
/// `/tmp/*-mutants-target` directories using single-pass inspection.
///
/// When `pressure_mode` is true, unoccupied `/tmp/*mutants*` directories are eligible
/// regardless of age (sorted largest least-recently-used first), while `/tmp/nix-*`
/// directories still require both a dead PID and age beyond `tmp_age`.
pub fn scan_stale_nix_tmp_dirs(
    tmp_dir: &NonRootAbsPath,
    tmp_age: AgeDurationNs,
    mutants_tmp_age: AgeDurationNs,
    pressure_mode: bool,
    now_ns: TimestampNs,
    owner_filter_uid: Option<u32>,
    processes: &dyn ProcessTable,
) -> TmpScanResult {
    let mut result = TmpScanResult::default();
    if !tmp_dir.as_path().is_dir() {
        return result;
    }

    let nix_cutoff = MtimeCutoff::AtMost(tmp_age.cutoff_before(now_ns));
    let mutants_cutoff = if pressure_mode {
        MtimeCutoff::Unbounded
    } else {
        MtimeCutoff::AtMost(mutants_tmp_age.cutoff_before(now_ns))
    };

    let read_dir = match fs::read_dir(tmp_dir.as_path()) {
        Ok(iter) => iter,
        Err(err) => {
            result
                .errors
                .push_truncated(format!("scan {}: {err}", tmp_dir.display()));
            return result;
        }
    };

    let mut mutants_candidates: Vec<NonRootAbsPath> = Vec::new();
    let mut entries_seen_count: usize = 0;
    let mut candidates_limit_warned = false;

    for entry_result in read_dir {
        entries_seen_count = entries_seen_count.saturating_add(1);
        if entries_seen_count > TMP_DIR_ENTRIES_MAX {
            log(&format!(
                "warning: scan {}: exceeded {TMP_DIR_ENTRIES_MAX} entries limit; continuing with discovered candidates",
                tmp_dir.display()
            ));
            break;
        }

        let Ok(entry) = entry_result else {
            continue;
        };
        let Ok(entry_name) = EntryName::try_from_os_str(&entry.file_name()) else {
            continue;
        };
        let Some(kind) = classify_tmp_dir_name(&entry_name) else {
            continue;
        };

        let Ok(entry_path) = tmp_dir.join_entry(&entry_name) else {
            continue;
        };
        let Ok(entry_meta) = fs::symlink_metadata(entry_path.as_path()) else {
            continue;
        };
        if !entry_meta.file_type().is_dir() {
            continue;
        }
        assert!(
            !entry_meta.file_type().is_symlink(),
            "is_dir on symlink_metadata must exclude symlinks"
        );
        if let Some(required_uid) = owner_filter_uid
            && entry_meta.uid() != required_uid
        {
            continue;
        }

        match kind {
            TmpDirKind::Nix => {
                if let Some(pid) = parse_nix_tmp_pid(&entry_name)
                    && sys::is_pid_alive(pid)
                {
                    result.dirs_skipped_active_count += 1;
                    log(&format!(
                        "skipped {} (owning nix PID {pid} is still alive)",
                        entry_path.display()
                    ));
                    continue;
                }
                inspect_and_collect_tmp_dir(
                    tmp_dir,
                    entry_path,
                    TmpDirKind::Nix,
                    nix_cutoff,
                    &mut result,
                    &mut candidates_limit_warned,
                );
            }
            TmpDirKind::Mutants => {
                if mutants_candidates.len() < CANDIDATES_MAX {
                    mutants_candidates.push(entry_path);
                } else if !candidates_limit_warned {
                    candidates_limit_warned = true;
                    log(&format!(
                        "warning: scan {}: exceeded {CANDIDATES_MAX} candidate limit; continuing with discovered candidates",
                        tmp_dir.display()
                    ));
                }
            }
        }
    }

    if !mutants_candidates.is_empty() {
        match sys::find_occupied_directories(processes, &mutants_candidates) {
            Ok(occupied_indices) => {
                for (index, entry_path) in mutants_candidates.into_iter().enumerate() {
                    if occupied_indices.contains(&index) {
                        result.dirs_skipped_active_count += 1;
                        log(&format!(
                            "skipped {} (open files or active process inside mutants dir)",
                            entry_path.display()
                        ));
                        continue;
                    }
                    inspect_and_collect_tmp_dir(
                        tmp_dir,
                        entry_path,
                        TmpDirKind::Mutants,
                        mutants_cutoff,
                        &mut result,
                        &mut candidates_limit_warned,
                    );
                }
            }
            Err(err) => {
                let skipped = u64::try_from(mutants_candidates.len()).unwrap_or(u64::MAX);
                result.dirs_skipped_active_count =
                    result.dirs_skipped_active_count.saturating_add(skipped);
                log(&format!(
                    "warning: failed to inspect open files for /tmp mutants dirs: {err}; skipping {skipped} dir(s)"
                ));
            }
        }
    }

    if result.dirs_skipped_recent_count > 0 {
        log(&format!(
            "skipped {} {} dir(s) (modified within idle window)",
            result.dirs_skipped_recent_count,
            tmp_dir.display()
        ));
    }

    result.stale_dirs.sort_by(|left, right| {
        right
            .pressure_priority_score(now_ns)
            .cmp(&left.pressure_priority_score(now_ns))
            .then_with(|| right.size_bytes.cmp(&left.size_bytes))
            .then_with(|| left.mtime_latest_ns.cmp(&right.mtime_latest_ns))
            .then_with(|| {
                left.path
                    .as_os_str()
                    .as_bytes()
                    .cmp(right.path.as_os_str().as_bytes())
            })
    });

    assert!(result.stale_dirs.len() <= CANDIDATES_MAX);
    assert!(result.errors.len() <= ERRORS_MAX);
    result
}

fn inspect_and_collect_tmp_dir(
    tmp_dir: &NonRootAbsPath,
    entry_path: NonRootAbsPath,
    kind: TmpDirKind,
    cutoff: MtimeCutoff,
    result: &mut TmpScanResult,
    candidates_limit_warned: &mut bool,
) {
    match inspect_tmp_tree(&entry_path, cutoff) {
        TreeFreshness::Stale(tree) => {
            if result.stale_dirs.len() < CANDIDATES_MAX {
                result.stale_dirs.push(TmpCandidate {
                    path: entry_path,
                    size_bytes: tree.size_bytes,
                    mtime_latest_ns: tree.mtime_latest_ns,
                    kind,
                });
            } else if !*candidates_limit_warned {
                *candidates_limit_warned = true;
                log(&format!(
                    "warning: scan {}: exceeded {CANDIDATES_MAX} candidate limit; continuing with discovered candidates",
                    tmp_dir.display()
                ));
            }
        }
        TreeFreshness::Recent => {
            // Counted, not logged one by one: a Mac can hold thousands of recent dev shell dirs.
            result.dirs_skipped_recent_count += 1;
        }
        TreeFreshness::Unreadable(err) => {
            result.dirs_skipped_unreadable_count += 1;
            log(&format!(
                "warning: skipped {} (unreadable): {err}",
                entry_path.display()
            ));
        }
        TreeFreshness::LimitExceeded => {
            result.dirs_skipped_unreadable_count += 1;
            log(&format!(
                "warning: skipped {} (walk depth or entry limit exceeded)",
                entry_path.display()
            ));
        }
    }
}

/// Return existing per-user Nix profile paths to prune generations on.
pub fn user_nix_profiles(user_name: &UserName, user_home: &AbsPath) -> Vec<NonRootAbsPath> {
    let mut candidates = Vec::with_capacity(2);
    if let Ok(xdg_profile) = user_home.join_relative(Path::new(".local/state/nix/profiles/profile"))
        && let Ok(non_root) = NonRootAbsPath::try_from_abs(xdg_profile)
    {
        candidates.push(non_root);
    }
    let per_user_raw = Path::new("/nix/var/nix/profiles/per-user")
        .join(user_name.as_str())
        .join("profile");
    if let Ok(non_root) = NonRootAbsPath::from_absolute(&per_user_raw) {
        candidates.push(non_root);
    }

    let mut profiles = Vec::with_capacity(candidates.len());
    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(candidates.len());

    for path in candidates {
        // `symlink_metadata` succeeds for both existing targets and dangling symlinks.
        if fs::symlink_metadata(path.as_path()).is_err() {
            continue;
        }
        let parent = path.parent();
        let file_name = path.file_name();
        let resolved = match fs::canonicalize(parent.as_path()) {
            Ok(canon_parent) => canon_parent.join(file_name.as_os_str()),
            Err(_) => path.as_path().to_path_buf(),
        };
        if seen.insert(resolved) {
            profiles.push(path);
        }
    }

    profiles
}

pub fn classify_tmp_dir_name(name: &EntryName) -> Option<TmpDirKind> {
    let text = name.to_str()?;
    if NIX_TMP_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
    {
        return Some(TmpDirKind::Nix);
    }
    if text.starts_with(MUTANTS_TMP_PREFIX) && text.len() > MUTANTS_TMP_PREFIX.len() {
        return Some(TmpDirKind::Mutants);
    }
    if text.ends_with(MUTANTS_TMP_SUFFIX) && text.len() > MUTANTS_TMP_SUFFIX.len() {
        return Some(TmpDirKind::Mutants);
    }
    None
}

/// Extract non-zero PID from `nix-develop-<pid>-...` and `nix-shell-<pid>-...` directory names.
pub fn parse_nix_tmp_pid(name: &EntryName) -> Option<NonZeroU32> {
    let text = name.to_str()?;
    let rest = text
        .strip_prefix("nix-develop-")
        .or_else(|| text.strip_prefix("nix-shell-"))?;
    let dash_index = rest.find('-')?;
    let digits = rest.get(..dash_index)?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid = digits.parse::<u32>().ok()?;
    NonZeroU32::new(pid)
}
