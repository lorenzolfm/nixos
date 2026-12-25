//! Phase execution (test databases, user phase, `/tmp/nix-*`, Nix GC), notifications, and formatting.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::{Duration, Instant};

use crate::constants::{
    CANDIDATES_MAX, DEAD_PATHS_COUNT_MAX, ENV_VARS_MAX, HIGH_USAGE_THRESHOLD_PERCENT,
    NANOS_PER_SECOND_U128, NIX_ENV_LOG_LINES_MAX, NIX_ENV_TIMEOUT_SECONDS, NOTIFY_FREED_BYTES_MIN,
    NOTIFY_TIMEOUT_SECONDS, SECONDS_PER_DAY, SECONDS_PER_HOUR, SUBPROCESS_LINE_BYTES_MAX,
    SUBPROCESS_OUTPUT_BYTES_MAX, SUBPROCESS_STDERR_BYTES_MAX, TARGET_MTIME_DEPTH_MAX,
    TEST_DATABASES_PHASE_TIMEOUT_SECONDS, USER_PHASE_TIMEOUT_SECONDS, USER_PROFILES_MAX,
};
use crate::git;
use crate::ipc::{self, UserPhaseStats};
use crate::lune::{self, LuneProtection};
use crate::process::{
    self, CommandOptions, CommandOutcome, PrivilegeDrop, ProcessExit, StderrConfig, StdoutCapture,
    StdoutConfig,
};
use crate::scan::{
    BuildArtifactKind, CleanupReason, DiskUsage, ProjectScanConfig, ProjectScanResult,
    TmpCandidate, TmpDirKind, TreeFreshness, compute_target_free_bytes, idle_session_protection,
    inspect_open_tmp_tree, is_cargo_target_dir, is_free_space_target_met, is_frontend_cache_dir,
    is_target_tombstone, latest_artifact_mtime_ns, parse_nix_tmp_pid, probe_cargo_target_locks,
    scan_projects, scan_stale_nix_tmp_dirs, stat_filesystem, user_nix_profiles,
};
use crate::sys::{
    self, CargoTargetLocks, ExecutionPrivilege, NonRootPasswdEntry, Occupancy, OpenedRmtreeDir,
    ProcessTable, UnlinkStaleLinkOutcome,
};
use crate::testdb;
use crate::types::{
    AbsPath, AgeDurationNs, BoundedErrors, CleanupMode, CleanupStrategy, DiskPercent,
    EmergencyFloor, MtimeCutoff, NixGcAgeDays, NonRootAbsPath, RemovedBatch, RunErrorSeverity,
    SafeProjectsDir, TargetAgePolicy, TargetFreeGib, ThresholdPercent, TimestampNs, UserName,
};

/// `2^64` in `f64` (exact); any non-negative `f64` strictly below this fits in `u64`.
const U64_UPPER_BOUND_F64: f64 = 18_446_744_073_709_551_616.0;

const DEAD_PATHS_STREAM_LINES_MAX: NonZeroU64 =
    NonZeroU64::new(DEAD_PATHS_COUNT_MAX).expect("DEAD_PATHS_COUNT_MAX > 0");
const NOTIFY_STREAM_LINES_MAX: NonZeroU64 = NonZeroU64::new(64).expect("64 > 0");
const IPC_STDOUT_BYTES_MAX: NonZeroUsize =
    NonZeroUsize::new(SUBPROCESS_OUTPUT_BYTES_MAX).expect("SUBPROCESS_OUTPUT_BYTES_MAX > 0");

/// Distinct outcome of Phase 2b (`nix-store --gc --print-dead` or `nix-collect-garbage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NixGcOutcome {
    DryRun {
        dead_paths_count: u64,
        errors: BoundedErrors,
    },
    Executed {
        pruned_system_profiles: bool,
        reclaimed: RemovedBatch,
        errors: BoundedErrors,
    },
    Skipped {
        errors: BoundedErrors,
    },
}

impl NixGcOutcome {
    pub fn errors(&self) -> &BoundedErrors {
        match self {
            Self::DryRun { errors, .. }
            | Self::Executed { errors, .. }
            | Self::Skipped { errors } => errors,
        }
    }

    pub const fn reclaimed(&self) -> RemovedBatch {
        match self {
            Self::Executed { reclaimed, .. } => *reclaimed,
            Self::DryRun { .. } | Self::Skipped { .. } => RemovedBatch::None,
        }
    }

    pub const fn dead_paths_count(&self) -> u64 {
        match self {
            Self::DryRun {
                dead_paths_count, ..
            } => *dead_paths_count,
            Self::Executed { .. } | Self::Skipped { .. } => 0,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TmpCleanupStats {
    pub dirs_removed: RemovedBatch,
    pub dirs_skipped_active_count: u64,
    pub dirs_skipped_recent_count: u64,
    pub dirs_skipped_unreadable_count: u64,
    pub errors: BoundedErrors,
}

#[derive(Debug, Clone)]
pub struct UserPhaseConfig<'a> {
    pub projects_dir: &'a SafeProjectsDir,
    pub watch_path: &'a AbsPath,
    pub result_age: AgeDurationNs,
    pub strategy: CleanupStrategy,
    pub nix_gc_age_days: NixGcAgeDays,
    pub mode: CleanupMode,
    pub now_ns: TimestampNs,
    pub deadline: Instant,
    pub processes: &'a dyn ProcessTable,
}

/// Verified pre-delete cutoff for stale Nix `result*` symlinks (`result_mtime_max_ns <= now_ns`).
///
/// Build artifact idle cutoffs travel inside `CleanupReason::Idle`, so pressure mode
/// never leaves an unused `Option` field or `unreachable!()` branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserCleanupCutoffs {
    now_ns: TimestampNs,
    result_mtime_max_ns: i128,
}

impl UserCleanupCutoffs {
    pub fn new(now_ns: TimestampNs, result_age: AgeDurationNs) -> Self {
        let result_mtime_max_ns = result_age.cutoff_before(now_ns);
        assert!(result_mtime_max_ns <= now_ns.as_i128());
        Self {
            now_ns,
            result_mtime_max_ns,
        }
    }

    pub const fn now_ns(self) -> TimestampNs {
        self.now_ns
    }

    pub const fn result_mtime_max_ns(self) -> i128 {
        self.result_mtime_max_ns
    }
}

/// Verified pre-delete cutoffs for `/tmp/nix-*` and `/tmp/*mutants*` cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TmpCleanupCutoffs {
    nix_cutoff: MtimeCutoff,
    mutants_cutoff: MtimeCutoff,
}

impl TmpCleanupCutoffs {
    pub fn new(
        now_ns: TimestampNs,
        tmp_age: AgeDurationNs,
        mutants_tmp_age: AgeDurationNs,
        pressure_mode: bool,
    ) -> Self {
        let nix_max_ns = tmp_age.cutoff_before(now_ns);
        assert!(nix_max_ns <= now_ns.as_i128());
        let mutants_cutoff = if pressure_mode {
            MtimeCutoff::Unbounded
        } else {
            let mutants_max_ns = mutants_tmp_age.cutoff_before(now_ns);
            assert!(mutants_max_ns <= now_ns.as_i128());
            MtimeCutoff::AtMost(mutants_max_ns)
        };
        Self {
            nix_cutoff: MtimeCutoff::AtMost(nix_max_ns),
            mutants_cutoff,
        }
    }

    pub const fn cutoff_for(self, kind: TmpDirKind) -> MtimeCutoff {
        match kind {
            TmpDirKind::Nix => self.nix_cutoff,
            TmpDirKind::Mutants => self.mutants_cutoff,
        }
    }
}

fn stat_watch_path_once(watch_path: &AbsPath, warned: &mut bool) -> Option<DiskUsage> {
    match stat_filesystem(watch_path) {
        Ok(usage) => Some(usage),
        Err(err) => {
            if !*warned {
                *warned = true;
                log(&format!(
                    "warning: statvfs failed for {}: {err}",
                    watch_path.display()
                ));
            }
            None
        }
    }
}

fn current_watch_usage(
    watch_path: &AbsPath,
    baseline_usage: Option<&DiskUsage>,
    tracked_freed_bytes: u64,
    stat_warned: &mut bool,
) -> Option<DiskUsage> {
    stat_watch_path_once(watch_path, stat_warned)
        .or_else(|| baseline_usage.map(|base| base.simulate_freed(tracked_freed_bytes)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerDecision {
    SkipAboveTarget {
        target_free_bytes: u64,
    },
    RunPressure {
        target_free_bytes: u64,
        trigger_description: String,
    },
    RunForced {
        trigger_description: String,
    },
}

/// Validated non-empty notification payload produced only by `build_notification`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationMessage {
    title: String,
    body: String,
}

impl NotificationMessage {
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn body(&self) -> &str {
        &self.body
    }
}

/// Closed set of recognized Nix GC size units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeUnit {
    B,
    KB,
    KiB,
    MB,
    MiB,
    GB,
    GiB,
    TB,
    TiB,
}

impl SizeUnit {
    fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("B") {
            Some(Self::B)
        } else if raw.eq_ignore_ascii_case("KB") {
            Some(Self::KB)
        } else if raw.eq_ignore_ascii_case("KIB") {
            Some(Self::KiB)
        } else if raw.eq_ignore_ascii_case("MB") {
            Some(Self::MB)
        } else if raw.eq_ignore_ascii_case("MIB") {
            Some(Self::MiB)
        } else if raw.eq_ignore_ascii_case("GB") {
            Some(Self::GB)
        } else if raw.eq_ignore_ascii_case("GIB") {
            Some(Self::GiB)
        } else if raw.eq_ignore_ascii_case("TB") {
            Some(Self::TB)
        } else if raw.eq_ignore_ascii_case("TIB") {
            Some(Self::TiB)
        } else {
            None
        }
    }

    const fn multiplier(self) -> u64 {
        match self {
            Self::B => 1,
            Self::KB => 1_000,
            Self::KiB => 1_024,
            Self::MB => 1_000_u64.pow(2),
            Self::MiB => 1_024_u64.pow(2),
            Self::GB => 1_000_u64.pow(3),
            Self::GiB => 1_024_u64.pow(3),
            Self::TB => 1_000_u64.pow(4),
            Self::TiB => 1_024_u64.pow(4),
        }
    }
}

/// Compute remaining wall-clock budget clamped to `cap`, or `None` if exhausted.
pub fn remaining_budget(deadline: Instant, cap: Duration) -> Option<Duration> {
    assert!(!cap.is_zero(), "cap duration must be positive");
    let now = Instant::now();
    if now >= deadline {
        return None;
    }
    let remaining = deadline.saturating_duration_since(now);
    let clamped = remaining.min(cap);
    if clamped.is_zero() {
        None
    } else {
        assert!(clamped <= cap);
        Some(clamped)
    }
}

/// Emit a log line to stderr; add local timestamps when not running under journald.
pub fn log(message: &str) {
    assert!(!message.is_empty(), "log message must be non-empty");
    let under_journald = env::var_os("JOURNAL_STREAM").is_some_and(|val| !val.is_empty());
    if under_journald {
        eprintln!("disk-cleanup: {message}");
    } else {
        let timestamp = sys::format_local_timestamp();
        eprintln!("{timestamp} disk-cleanup: {message}");
    }
}

/// Decide whether free space is below target (pressure mode), forced while healthy,
/// or above target (exit quietly).
pub fn decide_trigger(
    before: &DiskUsage,
    threshold: ThresholdPercent,
    target_free_gib: TargetFreeGib,
    force: bool,
) -> TriggerDecision {
    let target_free_bytes = compute_target_free_bytes(before, threshold, target_free_gib);
    if !is_free_space_target_met(before, threshold, target_free_bytes) {
        let trigger_description = if before.available_bytes < target_free_bytes {
            format!(
                "pressure: {} free < {} target ({}% used, threshold {}%)",
                format_bytes(before.available_bytes),
                format_bytes(target_free_bytes),
                before.used_percent,
                threshold,
            )
        } else {
            format!(
                "pressure: {}% used >= {}% threshold ({} free, target {})",
                before.used_percent,
                threshold,
                format_bytes(before.available_bytes),
                format_bytes(target_free_bytes),
            )
        };
        TriggerDecision::RunPressure {
            target_free_bytes,
            trigger_description,
        }
    } else if force {
        TriggerDecision::RunForced {
            trigger_description: format!(
                "forced at {}% ({} free >= {} target)",
                before.used_percent,
                format_bytes(before.available_bytes),
                format_bytes(target_free_bytes),
            ),
        }
    } else {
        TriggerDecision::SkipAboveTarget { target_free_bytes }
    }
}

/// Resolve the effective idle duration for non-merged worktrees/projects on `--force`
/// runs when free space already meets the target: default 24h, dropping to 2h above
/// 90% usage (unless the caller explicitly overrode `--target-age-hours`).
pub const fn effective_target_age(
    policy: TargetAgePolicy,
    used_percent: DiskPercent,
) -> AgeDurationNs {
    match policy {
        TargetAgePolicy::AdaptiveDefault => {
            if used_percent.get() > HIGH_USAGE_THRESHOLD_PERCENT {
                AgeDurationNs::HIGH_USAGE_TARGET
            } else {
                AgeDurationNs::DEFAULT_TARGET
            }
        }
        TargetAgePolicy::Explicit(configured) => configured,
    }
}

/// Compute the process exit code: exit 0 on clean runs and partial failures
/// (all errors are logged), and exit 1 only on total phase failure.
pub const fn decide_run_exit_code(error_severity: RunErrorSeverity) -> i32 {
    match error_severity {
        RunErrorSeverity::None | RunErrorSeverity::PartialFailure => 0,
        RunErrorSeverity::TotalFailure => 1,
    }
}

/// Build the desktop notification payload if at least `NOTIFY_FREED_BYTES_MIN` was freed.
pub fn build_notification(
    before: &DiskUsage,
    after: &DiskUsage,
    tracked_freed_bytes: u64,
    summary_parts: &[String],
) -> Option<NotificationMessage> {
    let net_freed_bytes = after.available_bytes.saturating_sub(before.available_bytes);
    let reported_freed_bytes = if net_freed_bytes >= NOTIFY_FREED_BYTES_MIN {
        net_freed_bytes
    } else if tracked_freed_bytes >= NOTIFY_FREED_BYTES_MIN {
        tracked_freed_bytes
    } else {
        0
    };

    if reported_freed_bytes < NOTIFY_FREED_BYTES_MIN {
        return None;
    }

    let title = format!("Disk cleanup freed {}", format_bytes(reported_freed_bytes));
    let mut body = format!(
        "Disk: {}% → {}% ({} free)",
        before.used_percent,
        after.used_percent,
        format_bytes(after.available_bytes),
    );
    if !summary_parts.is_empty() {
        body.push_str("\nCleaned: ");
        body.push_str(&summary_parts.join(", "));
    }
    Some(NotificationMessage { title, body })
}

/// Run Phase 1 directly or in a privilege-dropped subprocess when invoked as root
/// targeting a non-root user.
pub fn run_user_phase(
    privilege: &ExecutionPrivilege,
    config: &UserPhaseConfig<'_>,
) -> UserPhaseStats {
    let Some(target) = privilege.drop_target() else {
        return run_user_phase_in_process(privilege.target_name(), privilege.target_home(), config);
    };

    let Some(timeout) = remaining_budget(
        config.deadline,
        Duration::from_secs(USER_PHASE_TIMEOUT_SECONDS),
    ) else {
        let mut stats = UserPhaseStats::new(config.mode);
        stats.record_phase_error("user phase skipped: total run timeout exhausted");
        return stats;
    };

    let mut args: Vec<OsString> = vec![
        OsString::from("--_user-phase"),
        OsString::from("--user"),
        OsString::from(target.name.as_str()),
        OsString::from("--projects-dir"),
        config.projects_dir.as_os_str().to_os_string(),
        OsString::from("--_watch-path"),
        config.watch_path.as_os_str().to_os_string(),
        OsString::from("--_result-age-ns"),
        OsString::from(format!("{}", config.result_age.as_ns())),
        OsString::from("--nix-gc-age-days"),
        OsString::from(format!("{}", config.nix_gc_age_days)),
        OsString::from("--_now-ns"),
        OsString::from(format!("{}", config.now_ns)),
    ];
    match config.strategy {
        CleanupStrategy::Pressure {
            target_free_bytes,
            threshold,
            emergency,
        } => {
            args.push(OsString::from("--_target-free-bytes"));
            args.push(OsString::from(format!("{target_free_bytes}")));
            args.push(OsString::from("--_pressure-threshold"));
            args.push(OsString::from(format!("{threshold}")));
            if let EmergencyFloor::Armed { floor_free_bytes } = emergency {
                args.push(OsString::from("--_emergency-floor-bytes"));
                args.push(OsString::from(format!("{floor_free_bytes}")));
            }
        }
        CleanupStrategy::AgeBased { target_age } => {
            args.push(OsString::from("--_target-age-ns"));
            args.push(OsString::from(format!("{}", target_age.as_ns())));
        }
    }
    if config.mode.is_dry_run() {
        args.push(OsString::from("--dry-run"));
    }

    let outcome = match run_worker(target, args, timeout) {
        Ok(outcome) => outcome,
        Err(message) => {
            let mut stats = UserPhaseStats::new(config.mode);
            stats.record_phase_error(format!("user phase {message}"));
            return stats;
        }
    };

    match outcome {
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::Complete { text, .. },
            ..
        } => match ipc::parse_user_phase_stats_json(&text, config.mode) {
            Ok(stats) => stats,
            Err(err) => {
                let mut stats = UserPhaseStats::new(config.mode);
                stats.record_phase_error(format!("failed to parse user phase output: {err}"));
                stats
            }
        },
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::Truncated { .. },
            ..
        } => {
            let mut stats = UserPhaseStats::new(config.mode);
            stats.record_phase_error("user phase IPC output exceeded byte limit");
            stats
        }
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::NotCaptured { .. },
            ..
        } => unreachable!("run_user_phase requested StdoutConfig::Capture"),
        other => {
            let detail = other
                .failure_detail()
                .expect("non-success CommandOutcome always has failure_detail");
            let mut stats = UserPhaseStats::new(config.mode);
            stats.record_phase_error(format!("user phase failed: {detail}"));
            stats
        }
    }
}

/// Run this executable as `target` with a worker's `args`, capturing its stdout and letting
/// it log to stderr. `Err` says why it never started.
fn run_worker(
    target: &NonRootPasswdEntry,
    args: Vec<OsString>,
    timeout: Duration,
) -> Result<CommandOutcome, String> {
    let current_exe = env::current_exe()
        .and_then(|path| AbsPath::from_absolute(&path))
        .map_err(|err| format!("failed to locate executable: {err}"))?;

    let mut env_pairs: Vec<(OsString, OsString)> = vec![
        (
            OsString::from("PATH"),
            env::var_os("PATH").unwrap_or_default(),
        ),
        (
            OsString::from("HOME"),
            target.home_dir.as_os_str().to_os_string(),
        ),
        (OsString::from("USER"), OsString::from(target.name.as_str())),
        (
            OsString::from("LOGNAME"),
            OsString::from(target.name.as_str()),
        ),
    ];
    #[cfg(target_os = "linux")]
    {
        let runtime_dir = format!("/run/user/{}", target.uid);
        if std::path::Path::new(&runtime_dir).is_dir() {
            env_pairs.push((
                OsString::from("XDG_RUNTIME_DIR"),
                OsString::from(runtime_dir),
            ));
        }
    }
    for key in [
        "NIX_REMOTE",
        "NIX_CONF_DIR",
        "JOURNAL_STREAM",
        "TZ",
        "TZDIR",
        "LOCALE_ARCHIVE",
    ] {
        if let Some(val) = env::var_os(key) {
            env_pairs.push((OsString::from(key), val));
        }
    }

    let extra_groups = match sys::user_groups(&target.name, target.gid) {
        Ok(groups) => groups,
        Err(err) => {
            log(&format!(
                "warning: getgrouplist failed for {}: {err}; using primary GID",
                target.name
            ));
            vec![target.gid]
        }
    };
    let privilege_drop = PrivilegeDrop::for_target(target, extra_groups)
        .map_err(|err| format!("privilege drop setup failed: {err}"))?;

    let options = CommandOptions {
        program: current_exe.as_os_str().to_os_string(),
        args,
        timeout,
        env_override: Some(env_pairs),
        privilege_drop: Some(privilege_drop),
        stream_lines_max: DEAD_PATHS_STREAM_LINES_MAX,
    };

    Ok(process::run_command_streaming::<fn(&str), fn(&str)>(
        &options,
        StdoutConfig::Capture {
            bytes_max: IPC_STDOUT_BYTES_MAX,
            on_line: None,
        },
        StderrConfig::Inherit,
    ))
}

/// Remove the test databases of finished worktrees, as the user that owns them.
///
/// Logs its own results and errors: nothing in them decides what the disk cleanup does.
pub fn run_test_databases_phase(
    privilege: &ExecutionPrivilege,
    projects_dir: &SafeProjectsDir,
    shm_dir: &NonRootAbsPath,
    mode: CleanupMode,
    deadline: Instant,
) {
    let cap = Duration::from_secs(TEST_DATABASES_PHASE_TIMEOUT_SECONDS);
    let Some(timeout) = remaining_budget(deadline, cap) else {
        log("error: test database cleanup skipped: total run timeout exhausted");
        return;
    };
    let Some(target) = privilege.drop_target() else {
        let phase_deadline = Instant::now() + timeout;
        let stats = testdb::clean_test_databases(shm_dir, projects_dir, mode, phase_deadline);
        log_errors(&stats.errors);
        return;
    };

    let mut args = vec![
        OsString::from("--_test-databases"),
        OsString::from("--user"),
        OsString::from(target.name.as_str()),
        OsString::from("--projects-dir"),
        projects_dir.as_os_str().to_os_string(),
        OsString::from("--shm-dir"),
        shm_dir.as_os_str().to_os_string(),
    ];
    if mode.is_dry_run() {
        args.push(OsString::from("--dry-run"));
    }
    let failure = match run_worker(target, args, timeout) {
        Ok(outcome) => outcome.failure_detail(),
        Err(message) => Some(message),
    };
    if let Some(detail) = failure {
        log(&format!("error: test database cleanup failed: {detail}"));
    }
}

pub fn log_errors(errors: &BoundedErrors) {
    for error_text in errors.iter() {
        log(&format!("error: {error_text}"));
    }
    if errors.dropped_count() > 0 {
        log(&format!(
            "warning: {} additional error(s) omitted after reaching cap",
            errors.dropped_count()
        ));
    }
}

/// Discover and clean stale Nix `result*` links, Rust `target/` dirs, and user profiles.
pub fn run_user_phase_in_process(
    user_name: &UserName,
    user_home: &AbsPath,
    config: &UserPhaseConfig<'_>,
) -> UserPhaseStats {
    let scan_config = ProjectScanConfig {
        now_ns: config.now_ns,
        result_age: config.result_age,
        strategy: config.strategy,
    };
    let scan = scan_projects(config.projects_dir, &scan_config, config.processes);
    let profiles = user_nix_profiles(user_name, user_home);

    match config.mode {
        CleanupMode::DryRun => log_user_dry_run(
            config.watch_path,
            &scan,
            &profiles,
            config.nix_gc_age_days,
            config.strategy,
            config.now_ns,
        ),
        CleanupMode::Apply => {
            let cutoffs = UserCleanupCutoffs::new(config.now_ns, config.result_age);
            apply_user_cleanup(
                config.projects_dir,
                config.watch_path,
                &scan,
                &profiles,
                config.nix_gc_age_days,
                config.strategy,
                cutoffs,
                config.deadline,
                config.processes,
            )
        }
    }
}

/// Report what Phase 1 would remove without mutating the filesystem.
pub fn log_user_dry_run(
    watch_path: &AbsPath,
    scan: &ProjectScanResult,
    profiles: &[NonRootAbsPath],
    nix_gc_age_days: NixGcAgeDays,
    strategy: CleanupStrategy,
    now_ns: TimestampNs,
) -> UserPhaseStats {
    assert!(scan.stale_results.len() <= CANDIDATES_MAX);
    assert!(scan.target_candidates.len() <= CANDIDATES_MAX);
    assert!(scan.target_tombstones.len() <= CANDIDATES_MAX);
    assert!(profiles.len() <= USER_PROFILES_MAX);

    let mut stats = UserPhaseStats::new(CleanupMode::DryRun);
    stats.targets_skipped_active_count = scan.targets_skipped_active_count;
    stats.targets_skipped_recent_count = scan.targets_skipped_recent_count;
    stats.targets_skipped_unreadable_count = scan.targets_skipped_unreadable_count;
    stats.errors.extend_from(&scan.errors);

    let mut stat_warned = false;
    let baseline_usage = if matches!(strategy, CleanupStrategy::Pressure { .. }) {
        stat_watch_path_once(watch_path, &mut stat_warned)
    } else {
        None
    };
    let mut simulated_freed_bytes: u64 = 0;

    for (link_path, mtime_ns) in &scan.stale_results {
        let age = format_age(now_ns.age_since(*mtime_ns));
        log(&format!(
            "[dry-run] would remove stale Nix result symlink: {} (age {age})",
            link_path.display()
        ));
        stats.result_links_removed_count += 1;
    }

    for tombstone in &scan.target_tombstones {
        log(&format!(
            "[dry-run] would remove leftover Rust target/ tombstone: {} ({})",
            tombstone.path.display(),
            format_bytes(tombstone.size_bytes)
        ));
        stats.targets_removed.record(tombstone.size_bytes);
        simulated_freed_bytes = simulated_freed_bytes.saturating_add(tombstone.size_bytes);
    }

    let mut target_reached = false;
    let mut emergency_floor_reached = false;
    for candidate in &scan.target_candidates {
        let label = candidate.kind.label();
        if target_reached {
            log(&format!(
                "[dry-run] would skip {label} (free-space target reached): {}",
                candidate.path.display()
            ));
            count_skipped_emergency(&mut stats, &candidate.reason);
            continue;
        }
        if candidate.reason.is_emergency() && !emergency_floor_reached {
            emergency_floor_reached = match (strategy, baseline_usage.as_ref()) {
                (CleanupStrategy::Pressure { emergency, .. }, Some(base)) => {
                    emergency.is_met(base.simulate_freed(simulated_freed_bytes).available_bytes)
                }
                _ => true,
            };
        }
        if candidate.reason.is_emergency() && emergency_floor_reached {
            log(&format!(
                "[dry-run] would skip {label} (emergency floor reached; {}): {}",
                emergency_protection(&candidate.reason),
                candidate.path.display()
            ));
            stats.targets_skipped_active_count += 1;
            continue;
        }
        if let CleanupStrategy::Pressure {
            target_free_bytes,
            threshold,
            ..
        } = strategy
            && let Some(ref base) = baseline_usage
        {
            let projected = base.simulate_freed(simulated_freed_bytes);
            if is_free_space_target_met(&projected, threshold, target_free_bytes) {
                target_reached = true;
                log(&format!(
                    "[dry-run] would reach free-space target ({} free >= {} target, {}% used); stopping build artifact cleanup",
                    format_bytes(projected.available_bytes),
                    format_bytes(target_free_bytes),
                    projected.used_percent,
                ));
                log(&format!(
                    "[dry-run] would skip {label} (free-space target reached): {}",
                    candidate.path.display()
                ));
                count_skipped_emergency(&mut stats, &candidate.reason);
                continue;
            }
        }

        let size_text = format_bytes(candidate.size_bytes);
        let reason_text = format_candidate_reason(&candidate.reason, now_ns);
        log(&format!(
            "[dry-run] would remove {label}: {} ({size_text}, {reason_text})",
            candidate.path.display()
        ));
        match candidate.kind {
            BuildArtifactKind::CargoTarget => stats.targets_removed.record(candidate.size_bytes),
            BuildArtifactKind::FrontendCache => {
                stats.frontend_caches_removed.record(candidate.size_bytes)
            }
        }
        simulated_freed_bytes = simulated_freed_bytes.saturating_add(candidate.size_bytes);
    }

    let skip_profiles_target_met = match (strategy, baseline_usage.as_ref()) {
        (
            CleanupStrategy::Pressure {
                target_free_bytes,
                threshold,
                ..
            },
            Some(base),
        ) => {
            let projected = base.simulate_freed(simulated_freed_bytes);
            is_free_space_target_met(&projected, threshold, target_free_bytes)
        }
        _ => false,
    };

    if !profiles.is_empty() && !skip_profiles_target_met {
        if process::find_executable_in_path("nix-env").is_none() {
            stats.record_phase_error("nix-env not found on PATH");
        } else {
            for profile in profiles {
                log(&format!(
                    "[dry-run] would prune Nix profile generations older than {nix_gc_age_days}d: {}",
                    profile.display()
                ));
                stats.user_profiles_pruned_count += 1;
            }
        }
    }

    stats
}

fn format_candidate_reason(reason: &CleanupReason, now_ns: TimestampNs) -> String {
    match reason {
        CleanupReason::MergedWorktree { .. } => "merged worktree".to_string(),
        CleanupReason::PressureLru {
            mtime_latest_ns, ..
        } => {
            format!(
                "idle {}, pressure",
                format_age(now_ns.age_since(*mtime_latest_ns))
            )
        }
        CleanupReason::Idle {
            mtime_latest_ns, ..
        } => {
            format!("idle {}", format_age(now_ns.age_since(*mtime_latest_ns)))
        }
        CleanupReason::Emergency { protection, .. } => emergency_reason_text(protection),
    }
}

/// An emergency candidate left in place is still a protected `target/`: count it as
/// skipped-active, as the scan would have without the emergency floor.
fn count_skipped_emergency(stats: &mut UserPhaseStats, reason: &CleanupReason) {
    if reason.is_emergency() {
        stats.targets_skipped_active_count += 1;
    }
}

fn emergency_reason_text(protection: &str) -> String {
    format!("EMERGENCY below free-space floor, despite {protection}")
}

fn emergency_protection(reason: &CleanupReason) -> &str {
    match reason {
        CleanupReason::Emergency { protection, .. } => protection,
        CleanupReason::MergedWorktree { .. }
        | CleanupReason::PressureLru { .. }
        | CleanupReason::Idle { .. } => "not an emergency candidate",
    }
}

/// Delete a `target/` tombstone left by an earlier run whose delete stopped partway.
fn remove_target_tombstone(
    projects_dir: &SafeProjectsDir,
    path: &NonRootAbsPath,
    size_bytes: u64,
    stats: &mut UserPhaseStats,
) {
    if !is_target_tombstone(path) {
        return;
    }
    let opened = match OpenedRmtreeDir::open_under(projects_dir.as_abs(), path) {
        Ok(Some(opened)) => opened,
        Ok(None) => return,
        Err(err) => {
            stats
                .errors
                .push_truncated(format!("rmtree {}: {err}", path.display()));
            return;
        }
    };
    match opened.remove_all() {
        Ok(()) => {
            log(&format!(
                "removed leftover Rust target/ tombstone: {} ({})",
                path.display(),
                format_bytes(size_bytes)
            ));
            stats.targets_removed.record(size_bytes);
        }
        Err(err) => {
            stats
                .errors
                .push_truncated(format!("rmtree {}: {err}", path.display()));
        }
    }
}

/// Apply Phase 1 deletions after re-verifying safety preconditions at use time.
#[allow(clippy::too_many_arguments)]
pub fn apply_user_cleanup(
    projects_dir: &SafeProjectsDir,
    watch_path: &AbsPath,
    scan: &ProjectScanResult,
    profiles: &[NonRootAbsPath],
    nix_gc_age_days: NixGcAgeDays,
    strategy: CleanupStrategy,
    cutoffs: UserCleanupCutoffs,
    deadline: Instant,
    processes: &dyn ProcessTable,
) -> UserPhaseStats {
    assert!(scan.stale_results.len() <= CANDIDATES_MAX);
    assert!(scan.target_candidates.len() <= CANDIDATES_MAX);
    assert!(scan.target_tombstones.len() <= CANDIDATES_MAX);
    assert!(profiles.len() <= USER_PROFILES_MAX);

    let mut stats = UserPhaseStats::new(CleanupMode::Apply);
    stats.targets_skipped_active_count = scan.targets_skipped_active_count;
    stats.targets_skipped_recent_count = scan.targets_skipped_recent_count;
    stats.targets_skipped_unreadable_count = scan.targets_skipped_unreadable_count;
    stats.errors.extend_from(&scan.errors);

    let mut stat_warned = false;
    let baseline_usage = if matches!(strategy, CleanupStrategy::Pressure { .. }) {
        stat_watch_path_once(watch_path, &mut stat_warned)
    } else {
        None
    };

    for (link_path, _scanned_mtime_ns) in &scan.stale_results {
        match sys::verify_and_unlink_stale_nix_symlink(
            projects_dir.as_abs(),
            link_path,
            cutoffs.result_mtime_max_ns(),
        ) {
            Ok(UnlinkStaleLinkOutcome::Removed { mtime_ns }) => {
                let age = format_age(cutoffs.now_ns().age_since(mtime_ns));
                log(&format!(
                    "removed stale Nix result symlink: {} (age {age})",
                    link_path.display()
                ));
                stats.result_links_removed_count += 1;
            }
            Ok(UnlinkStaleLinkOutcome::SkippedFresh) => {
                log(&format!(
                    "skipped Nix result symlink (replaced during scan): {}",
                    link_path.display()
                ));
            }
            Ok(
                UnlinkStaleLinkOutcome::SkippedGone
                | UnlinkStaleLinkOutcome::SkippedNotSymlink
                | UnlinkStaleLinkOutcome::SkippedNonNixTarget,
            ) => {}
            Err(err) => {
                stats
                    .errors
                    .push_truncated(format!("unlink {}: {err}", link_path.display()));
            }
        }
    }

    // Leftover tombstones first, so a `target/` rebuilt beside one can be renamed below.
    for tombstone in &scan.target_tombstones {
        remove_target_tombstone(
            projects_dir,
            &tombstone.path,
            tombstone.size_bytes,
            &mut stats,
        );
    }

    let git_bin = process::find_executable_in_path("git");
    let mut target_reached = false;
    let mut emergency_floor_reached = false;

    for candidate in &scan.target_candidates {
        let label = candidate.kind.label();
        if Instant::now() >= deadline {
            stats.record_phase_error(
                "user phase build artifact cleanup stopped: timeout budget exhausted",
            );
            break;
        }
        if target_reached {
            log(&format!(
                "skipped {label} (free-space target reached): {}",
                candidate.path.display()
            ));
            count_skipped_emergency(&mut stats, &candidate.reason);
            continue;
        }
        if let CleanupStrategy::Pressure {
            target_free_bytes,
            threshold,
            ..
        } = strategy
        {
            let tracked_freed = stats
                .targets_removed
                .freed_bytes()
                .saturating_add(stats.frontend_caches_removed.freed_bytes());
            let live_usage = current_watch_usage(
                watch_path,
                baseline_usage.as_ref(),
                tracked_freed,
                &mut stat_warned,
            );
            if let Some(current) = live_usage
                && is_free_space_target_met(&current, threshold, target_free_bytes)
            {
                target_reached = true;
                log(&format!(
                    "reached free-space target ({} free >= {} target, {}% used); stopping build artifact cleanup",
                    format_bytes(current.available_bytes),
                    format_bytes(target_free_bytes),
                    current.used_percent,
                ));
                log(&format!(
                    "skipped {label} (free-space target reached): {}",
                    candidate.path.display()
                ));
                count_skipped_emergency(&mut stats, &candidate.reason);
                continue;
            }
        }
        if candidate.reason.is_emergency() {
            if !emergency_floor_reached {
                let tracked_freed = stats
                    .targets_removed
                    .freed_bytes()
                    .saturating_add(stats.frontend_caches_removed.freed_bytes());
                let live_usage = current_watch_usage(
                    watch_path,
                    baseline_usage.as_ref(),
                    tracked_freed,
                    &mut stat_warned,
                );
                // Fail closed: without a reading, never break an active build.
                emergency_floor_reached = match (strategy, live_usage) {
                    (CleanupStrategy::Pressure { emergency, .. }, Some(current)) => {
                        emergency.is_met(current.available_bytes)
                    }
                    _ => true,
                };
                if emergency_floor_reached {
                    log(
                        "free space is at or above the emergency floor; stopping emergency cleanup",
                    );
                }
            }
            if emergency_floor_reached {
                log(&format!(
                    "skipped {label} (emergency floor reached; {}): {}",
                    emergency_protection(&candidate.reason),
                    candidate.path.display()
                ));
                stats.targets_skipped_active_count += 1;
                continue;
            }
        }

        let size_text = format_bytes(candidate.size_bytes);

        match candidate.kind {
            BuildArtifactKind::CargoTarget => {
                // Acquire and HOLD every Cargo lock under `target/` across marker re-verification,
                // eligibility re-check, and the rename to a tombstone, so no build is running when
                // `target/` leaves Cargo's path. A build that starts afterwards gets a fresh `target/`.
                // Below the emergency floor, an active build does not stop the delete.
                let held_cargo_locks = match probe_cargo_target_locks(&candidate.path) {
                    CargoTargetLocks::Held(locks) => Some(locks),
                    CargoTargetLocks::Locked if candidate.reason.is_emergency() => None,
                    CargoTargetLocks::Locked
                    | CargoTargetLocks::SymlinkOrUnreadable(_)
                    | CargoTargetLocks::UnexpectedError(_)
                    | CargoTargetLocks::LimitExceeded => {
                        stats.targets_skipped_active_count += 1;
                        log(&format!(
                            "skipped Rust target/ (build started or lock unreadable): {}",
                            candidate.path.display()
                        ));
                        continue;
                    }
                };

                if !is_cargo_target_dir(&candidate.path) {
                    log(&format!(
                        "skipped Rust target/ (no longer a Cargo target): {}",
                        candidate.path.display()
                    ));
                    continue;
                }

                let Some(reason_text) = recheck_candidate_eligibility(
                    &candidate.path,
                    candidate.kind,
                    &candidate.reason,
                    git_bin.as_deref(),
                    cutoffs,
                    processes,
                    &mut stats,
                ) else {
                    continue;
                };

                let opened =
                    match OpenedRmtreeDir::open_under(projects_dir.as_abs(), &candidate.path) {
                        Ok(Some(opened)) => opened,
                        Ok(None) => continue,
                        Err(err) => {
                            stats.errors.push_truncated(format!(
                                "rmtree {}: {err}",
                                candidate.path.display()
                            ));
                            continue;
                        }
                    };
                let renamed = match &held_cargo_locks {
                    Some(locks) => opened.rename_to_tombstone(locks),
                    None => opened.rename_to_tombstone_during_build(),
                };
                let tombstone = match renamed {
                    Ok(tombstone) => tombstone,
                    Err(err) => {
                        stats.errors.push_truncated(format!(
                            "rename {} to tombstone: {err}",
                            candidate.path.display()
                        ));
                        continue;
                    }
                };
                let tombstone_path = tombstone.display_path().clone();
                match tombstone.remove_all() {
                    Ok(()) => {
                        log(&format!(
                            "removed Rust target/: {} ({size_text}, {reason_text})",
                            candidate.path.display()
                        ));
                        stats.targets_removed.record(candidate.size_bytes);
                    }
                    Err(err) => {
                        stats.errors.push_truncated(format!(
                            "rmtree {}: {err} (left for the next run)",
                            tombstone_path.display()
                        ));
                    }
                }
                drop(held_cargo_locks);
            }
            BuildArtifactKind::FrontendCache => {
                if !is_frontend_cache_dir(&candidate.path) {
                    log(&format!(
                        "skipped frontend cache (no longer a valid cache dir): {}",
                        candidate.path.display()
                    ));
                    continue;
                }

                let Some(reason_text) = recheck_candidate_eligibility(
                    &candidate.path,
                    candidate.kind,
                    &candidate.reason,
                    git_bin.as_deref(),
                    cutoffs,
                    processes,
                    &mut stats,
                ) else {
                    continue;
                };

                let opened =
                    match OpenedRmtreeDir::open_under(projects_dir.as_abs(), &candidate.path) {
                        Ok(Some(opened)) => opened,
                        Ok(None) => continue,
                        Err(err) => {
                            stats.errors.push_truncated(format!(
                                "rmtree {}: {err}",
                                candidate.path.display()
                            ));
                            continue;
                        }
                    };
                match opened.remove_all() {
                    Ok(()) => {
                        log(&format!(
                            "removed frontend cache: {} ({size_text}, {reason_text})",
                            candidate.path.display()
                        ));
                        stats.frontend_caches_removed.record(candidate.size_bytes);
                    }
                    Err(err) => {
                        stats
                            .errors
                            .push_truncated(format!("rmtree {}: {err}", candidate.path.display()));
                    }
                }
            }
        }
    }

    let skip_profiles_target_met = target_reached
        || match strategy {
            CleanupStrategy::Pressure {
                target_free_bytes,
                threshold,
                ..
            } => {
                let tracked_freed = stats
                    .targets_removed
                    .freed_bytes()
                    .saturating_add(stats.frontend_caches_removed.freed_bytes());
                current_watch_usage(
                    watch_path,
                    baseline_usage.as_ref(),
                    tracked_freed,
                    &mut stat_warned,
                )
                .is_some_and(|cur| is_free_space_target_met(&cur, threshold, target_free_bytes))
            }
            CleanupStrategy::AgeBased { .. } => false,
        };

    if !profiles.is_empty() && !skip_profiles_target_met {
        let Some(nix_env) = process::find_executable_in_path("nix-env") else {
            stats.record_phase_error("nix-env not found on PATH");
            return stats;
        };

        for profile in profiles {
            let Some(timeout) =
                remaining_budget(deadline, Duration::from_secs(NIX_ENV_TIMEOUT_SECONDS))
            else {
                stats.record_phase_error(format!(
                    "nix-env {}: timeout budget exhausted",
                    profile.display()
                ));
                break;
            };

            let profile_name = profile.file_name();
            let mut logged_lines_count: usize = 0;

            let options = CommandOptions {
                program: nix_env.as_os_str().to_os_string(),
                args: vec![
                    OsString::from("--profile"),
                    profile.as_os_str().to_os_string(),
                    OsString::from("--delete-generations"),
                    OsString::from(format!("{nix_gc_age_days}d")),
                ],
                timeout,
                env_override: None,
                privilege_drop: None,
                stream_lines_max: DEAD_PATHS_STREAM_LINES_MAX,
            };

            let outcome = process::run_command_streaming(
                &options,
                StdoutConfig::StreamOnly {
                    on_line: Some(|line: &str| {
                        let stripped = line.trim();
                        if !stripped.is_empty() && logged_lines_count < NIX_ENV_LOG_LINES_MAX {
                            log(&format!("nix-env ({profile_name}): {stripped}"));
                            logged_lines_count += 1;
                        }
                    }),
                },
                StderrConfig::<fn(&str)>::Piped {
                    tail_bytes_max: SUBPROCESS_STDERR_BYTES_MAX,
                    on_line: None,
                },
            );

            if let Some(detail) = outcome.failure_detail() {
                stats.record_phase_error(format!("nix-env {}: {detail}", profile.display()));
            } else {
                stats.user_profiles_pruned_count += 1;
            }
        }
    }

    stats
}

fn recheck_candidate_eligibility(
    candidate_path: &NonRootAbsPath,
    kind: BuildArtifactKind,
    reason: &CleanupReason,
    git_bin: Option<&std::path::Path>,
    cutoffs: UserCleanupCutoffs,
    processes: &dyn ProcessTable,
    stats: &mut UserPhaseStats,
) -> Option<String> {
    let label = kind.label();
    let scope_dir = reason.scope_dir();

    // Emergency candidates are active by definition: the activity re-checks below would
    // only re-confirm the protection the emergency floor is overriding.
    if let CleanupReason::Emergency { protection, .. } = reason {
        return Some(emergency_reason_text(protection));
    }

    // Always re-verify active processes (open editor/shell) right before deletion.
    let occupancy = match sys::dir_occupancy(processes, scope_dir) {
        Ok(occupancy @ (Occupancy::Empty | Occupancy::Idle)) => occupancy,
        Ok(Occupancy::Busy) => {
            stats.targets_skipped_active_count += 1;
            log(&format!(
                "skipped {label} (open editor/shell or active process entered {} during scan): {}",
                scope_dir.display(),
                candidate_path.display()
            ));
            return None;
        }
        Err(err) => {
            stats.targets_skipped_active_count += 1;
            log(&format!(
                "warning: skipped {label} (process check failed during re-check): {} ({err})",
                candidate_path.display()
            ));
            return None;
        }
    };

    // Re-verify active `lune` flows right before deletion to close the scan-to-delete window.
    let flows = lune::query_flows();
    let canon_scope = fs::canonicalize(scope_dir.as_path()).ok();
    let canon_candidate = fs::canonicalize(candidate_path.as_path()).ok();
    let clear_reason = match flows.protection_for(
        scope_dir,
        canon_scope.as_deref(),
        Some(candidate_path),
        canon_candidate.as_deref(),
    ) {
        LuneProtection::Clear(clear_reason) => clear_reason,
        LuneProtection::ActiveFlow(badge) => {
            stats.targets_skipped_active_count += 1;
            log(&format!(
                "skipped {label} (lune flow started during scan: {badge}): {}",
                candidate_path.display()
            ));
            return None;
        }
        LuneProtection::ProbeUnavailable(err) => {
            stats.targets_skipped_active_count += 1;
            log(&format!(
                "warning: skipped {label} (lune flow list failed during re-check: {err}): {}",
                candidate_path.display()
            ));
            return None;
        }
    };
    if occupancy == Occupancy::Idle
        && let Some(why) =
            idle_session_protection(clear_reason, candidate_path, kind, cutoffs.now_ns())
    {
        stats.targets_skipped_active_count += 1;
        log(&format!(
            "skipped {label} ({why} in {} during re-check): {}",
            scope_dir.display(),
            candidate_path.display()
        ));
        return None;
    }

    match reason {
        CleanupReason::MergedWorktree {
            worktree,
            branch,
            head_oid,
            ..
        } => {
            let Some(git_path) = git_bin else {
                stats.targets_skipped_active_count += 1;
                log(&format!(
                    "skipped {label} (git unavailable during re-check): {}",
                    candidate_path.display()
                ));
                return None;
            };
            if !git::verify_worktree_head(git_path, worktree, branch, head_oid) {
                stats.targets_skipped_active_count += 1;
                log(&format!(
                    "skipped {label} (worktree branch or HEAD changed during scan): {}",
                    candidate_path.display()
                ));
                return None;
            }
            if !git::is_worktree_clean(git_path, worktree) {
                stats.targets_skipped_active_count += 1;
                log(&format!(
                    "skipped {label} (worktree became dirty during scan): {}",
                    candidate_path.display()
                ));
                return None;
            }
            Some("merged worktree".to_string())
        }
        CleanupReason::PressureLru {
            mtime_latest_ns, ..
        } => {
            let age = format_age(cutoffs.now_ns().age_since(*mtime_latest_ns));
            Some(format!("idle {age}, pressure"))
        }
        CleanupReason::Emergency { protection, .. } => Some(emergency_reason_text(protection)),
        CleanupReason::Idle { cutoff_ns, .. } => {
            match latest_artifact_mtime_ns(
                candidate_path,
                MtimeCutoff::AtMost(*cutoff_ns),
                TARGET_MTIME_DEPTH_MAX,
                kind.skip_mtime_children(),
            ) {
                TreeFreshness::Stale(mtime_ns) => {
                    let age = format_age(cutoffs.now_ns().age_since(mtime_ns));
                    Some(format!("idle {age}"))
                }
                TreeFreshness::Recent => {
                    stats.targets_skipped_recent_count += 1;
                    log(&format!(
                        "skipped {label} (modified during scan): {}",
                        candidate_path.display()
                    ));
                    None
                }
                TreeFreshness::Unreadable(err) => {
                    stats.targets_skipped_unreadable_count += 1;
                    log(&format!(
                        "warning: skipped {label} (unreadable during re-check): {} ({err})",
                        candidate_path.display()
                    ));
                    None
                }
                TreeFreshness::LimitExceeded => {
                    stats.targets_skipped_unreadable_count += 1;
                    log(&format!(
                        "warning: skipped {label} (walk limit exceeded during re-check): {}",
                        candidate_path.display()
                    ));
                    None
                }
            }
        }
    }
}

/// Remove stale `/tmp/nix-*`, `/tmp/cargo-mutants-*`, and `/tmp/*-mutants-target`
/// directories.
///
/// `prior_simulated_freed_bytes` carries Phase 1's projected dry-run savings into
/// Phase 2a's pressure target simulation (`0` in `Apply` mode).
#[allow(clippy::too_many_arguments)]
pub fn clean_nix_tmp_dirs(
    tmp_dir: &NonRootAbsPath,
    watch_path: &AbsPath,
    tmp_age: AgeDurationNs,
    mutants_tmp_age: AgeDurationNs,
    strategy: CleanupStrategy,
    mode: CleanupMode,
    now_ns: TimestampNs,
    owner_filter_uid: Option<u32>,
    prior_simulated_freed_bytes: u64,
    processes: &dyn ProcessTable,
) -> TmpCleanupStats {
    let pressure_mode = matches!(strategy, CleanupStrategy::Pressure { .. });
    let cutoffs = TmpCleanupCutoffs::new(now_ns, tmp_age, mutants_tmp_age, pressure_mode);
    let scan = scan_stale_nix_tmp_dirs(
        tmp_dir,
        tmp_age,
        mutants_tmp_age,
        pressure_mode,
        now_ns,
        owner_filter_uid,
        processes,
    );
    let mut stats = TmpCleanupStats {
        dirs_removed: RemovedBatch::None,
        dirs_skipped_active_count: scan.dirs_skipped_active_count,
        dirs_skipped_recent_count: scan.dirs_skipped_recent_count,
        dirs_skipped_unreadable_count: scan.dirs_skipped_unreadable_count,
        errors: scan.errors,
    };

    remove_stale_tmp_dirs(
        tmp_dir,
        watch_path,
        &scan.stale_dirs,
        strategy,
        mode,
        cutoffs,
        now_ns,
        owner_filter_uid,
        prior_simulated_freed_bytes,
        processes,
        &mut stats,
    );

    if let RemovedBatch::Some { count, freed_bytes } = stats.dirs_removed {
        let verb = match mode {
            CleanupMode::DryRun => "[dry-run] would remove",
            CleanupMode::Apply => "removed",
        };
        log(&format!(
            "{verb} {count} stale {} dir(s) ({})",
            tmp_dir.display(),
            format_bytes(freed_bytes)
        ));
    }

    stats
}

/// Apply deletion (or dry-run tally) over discovered stale `/tmp` directories.
#[allow(clippy::too_many_arguments)]
pub fn remove_stale_tmp_dirs(
    tmp_root: &NonRootAbsPath,
    watch_path: &AbsPath,
    stale_dirs: &[TmpCandidate],
    strategy: CleanupStrategy,
    mode: CleanupMode,
    cutoffs: TmpCleanupCutoffs,
    now_ns: TimestampNs,
    owner_filter_uid: Option<u32>,
    prior_simulated_freed_bytes: u64,
    processes: &dyn ProcessTable,
    stats: &mut TmpCleanupStats,
) {
    assert!(stale_dirs.len() <= CANDIDATES_MAX);
    let mut stat_warned = false;
    let baseline_usage = if matches!(strategy, CleanupStrategy::Pressure { .. }) {
        stat_watch_path_once(watch_path, &mut stat_warned)
    } else {
        None
    };
    let mut target_reached = false;

    if mode.is_dry_run() {
        let mut simulated_freed_bytes: u64 = prior_simulated_freed_bytes;
        for candidate in stale_dirs {
            if target_reached {
                log(&format!(
                    "[dry-run] would skip {} (free-space target reached)",
                    candidate.path.display()
                ));
                continue;
            }
            if let CleanupStrategy::Pressure {
                target_free_bytes,
                threshold,
                ..
            } = strategy
                && let Some(ref base) = baseline_usage
            {
                let projected = base.simulate_freed(simulated_freed_bytes);
                if is_free_space_target_met(&projected, threshold, target_free_bytes) {
                    target_reached = true;
                    log(&format!(
                        "[dry-run] would reach free-space target ({} free >= {} target, {}% used); stopping /tmp cleanup",
                        format_bytes(projected.available_bytes),
                        format_bytes(target_free_bytes),
                        projected.used_percent,
                    ));
                    log(&format!(
                        "[dry-run] would skip {} (free-space target reached)",
                        candidate.path.display()
                    ));
                    continue;
                }
            }
            let age = format_age(now_ns.age_since(candidate.mtime_latest_ns));
            log(&format!(
                "[dry-run] would remove {} ({}, idle {age})",
                candidate.path.display(),
                format_bytes(candidate.size_bytes),
            ));
            stats.dirs_removed.record(candidate.size_bytes);
            simulated_freed_bytes = simulated_freed_bytes.saturating_add(candidate.size_bytes);
        }
        return;
    }

    for candidate in stale_dirs {
        let entry_path = &candidate.path;
        if target_reached {
            log(&format!(
                "skipped {} (free-space target reached)",
                entry_path.display()
            ));
            continue;
        }
        if let CleanupStrategy::Pressure {
            target_free_bytes,
            threshold,
            ..
        } = strategy
        {
            let live_usage = current_watch_usage(
                watch_path,
                baseline_usage.as_ref(),
                stats.dirs_removed.freed_bytes(),
                &mut stat_warned,
            );
            if let Some(current) = live_usage
                && is_free_space_target_met(&current, threshold, target_free_bytes)
            {
                target_reached = true;
                log(&format!(
                    "reached free-space target ({} free >= {} target, {}% used); stopping /tmp cleanup",
                    format_bytes(current.available_bytes),
                    format_bytes(target_free_bytes),
                    current.used_percent,
                ));
                log(&format!(
                    "skipped {} (free-space target reached)",
                    entry_path.display()
                ));
                continue;
            }
        }

        let entry_name = entry_path.file_name();
        match candidate.kind {
            TmpDirKind::Nix => {
                if let Some(pid) = parse_nix_tmp_pid(&entry_name)
                    && sys::is_pid_alive(pid)
                {
                    stats.dirs_skipped_active_count += 1;
                    log(&format!(
                        "skipped {} (owning nix PID {pid} became active)",
                        entry_path.display()
                    ));
                    continue;
                }
            }
            TmpDirKind::Mutants => match sys::is_dir_occupied(processes, entry_path) {
                Ok(false) => {}
                Ok(true) => {
                    stats.dirs_skipped_active_count += 1;
                    log(&format!(
                        "skipped {} (open files or active process during re-check)",
                        entry_path.display()
                    ));
                    continue;
                }
                Err(err) => {
                    stats.dirs_skipped_active_count += 1;
                    log(&format!(
                        "warning: skipped {} (process check failed during re-check): {err}",
                        entry_path.display()
                    ));
                    continue;
                }
            },
        }
        let cutoff = cutoffs.cutoff_for(candidate.kind);

        // Pin the candidate directory via `O_DIRECTORY | O_NOFOLLOW`, verify ownership
        // and recency on that exact `dirfd`, then delete the same pinned inode without
        // re-opening by pathname (closes TOCTOU swap/re-check bypass gaps).
        let opened = match OpenedRmtreeDir::open_under(tmp_root.as_abs(), entry_path) {
            Ok(Some(dir)) => dir,
            Ok(None) => continue,
            Err(err) => {
                stats
                    .errors
                    .push_truncated(format!("rmtree {}: {err}", entry_path.display()));
                continue;
            }
        };

        let root_stat = opened.stat();
        if let Some(required_uid) = owner_filter_uid
            && root_stat.uid != required_uid
        {
            continue;
        }

        let inspect_stream = match opened.dup_open_dir() {
            Ok(stream) => stream,
            Err(err) => {
                stats.dirs_skipped_unreadable_count += 1;
                log(&format!(
                    "warning: skipped {} (unreadable during re-check): {err}",
                    entry_path.display()
                ));
                continue;
            }
        };
        match inspect_open_tmp_tree(inspect_stream, root_stat, cutoff) {
            TreeFreshness::Stale(_) => {}
            TreeFreshness::Recent => {
                stats.dirs_skipped_recent_count += 1;
                log(&format!(
                    "skipped {} (modified during scan)",
                    entry_path.display()
                ));
                continue;
            }
            TreeFreshness::Unreadable(err) => {
                stats.dirs_skipped_unreadable_count += 1;
                log(&format!(
                    "warning: skipped {} (unreadable during re-check): {err}",
                    entry_path.display()
                ));
                continue;
            }
            TreeFreshness::LimitExceeded => {
                stats.dirs_skipped_unreadable_count += 1;
                log(&format!(
                    "warning: skipped {} (walk limit exceeded during re-check)",
                    entry_path.display()
                ));
                continue;
            }
        }

        if candidate.kind == TmpDirKind::Mutants {
            match sys::is_dir_occupied(processes, entry_path) {
                Ok(false) => {}
                Ok(true) => {
                    stats.dirs_skipped_active_count += 1;
                    log(&format!(
                        "skipped {} (process entered mutants dir before delete)",
                        entry_path.display()
                    ));
                    continue;
                }
                Err(err) => {
                    stats.dirs_skipped_active_count += 1;
                    log(&format!(
                        "warning: skipped {} (process check failed before delete): {err}",
                        entry_path.display()
                    ));
                    continue;
                }
            }
        }

        match opened.remove_all() {
            Ok(()) => {
                let age = format_age(now_ns.age_since(candidate.mtime_latest_ns));
                log(&format!(
                    "removed {}: {} ({}, idle {age})",
                    match candidate.kind {
                        TmpDirKind::Nix => "stale /tmp nix dir",
                        TmpDirKind::Mutants => "/tmp mutants dir",
                    },
                    entry_path.display(),
                    format_bytes(candidate.size_bytes),
                ));
                stats.dirs_removed.record(candidate.size_bytes);
            }
            Err(err) => {
                stats
                    .errors
                    .push_truncated(format!("rmtree {}: {err}", entry_path.display()));
            }
        }
    }
}

/// Prune old Nix generations and collect unreferenced `/nix/store` paths.
pub fn run_nix_gc(
    nix_gc_age_days: NixGcAgeDays,
    mode: CleanupMode,
    is_root: bool,
    timeout: Option<Duration>,
) -> NixGcOutcome {
    let mut errors = BoundedErrors::new();
    let Some(timeout) = timeout else {
        errors.push_truncated("nix GC skipped: total run timeout exhausted");
        return NixGcOutcome::Skipped { errors };
    };

    if mode.is_dry_run() {
        let Some(nix_store) = process::find_executable_in_path("nix-store") else {
            errors.push_truncated("nix-store not found on PATH");
            return NixGcOutcome::DryRun {
                dead_paths_count: 0,
                errors,
            };
        };

        let mut dead_paths_count: u64 = 0;
        let options = CommandOptions {
            program: nix_store.into_os_string(),
            args: vec![OsString::from("--gc"), OsString::from("--print-dead")],
            timeout,
            env_override: None,
            privilege_drop: None,
            stream_lines_max: DEAD_PATHS_STREAM_LINES_MAX,
        };
        let outcome = process::run_command_streaming(
            &options,
            StdoutConfig::StreamOnly {
                on_line: Some(|line: &str| {
                    if !line.trim().is_empty() && dead_paths_count < DEAD_PATHS_COUNT_MAX {
                        dead_paths_count += 1;
                    }
                }),
            },
            StderrConfig::<fn(&str)>::Piped {
                tail_bytes_max: SUBPROCESS_STDERR_BYTES_MAX,
                on_line: None,
            },
        );

        if let Some(detail) = outcome.failure_detail() {
            errors.push_truncated(format!("nix-store --gc --print-dead: {detail}"));
            return NixGcOutcome::DryRun {
                dead_paths_count: 0,
                errors,
            };
        }

        log(&format!(
            "[dry-run] would run nix-collect-garbage --delete-older-than {nix_gc_age_days}d \
             ({dead_paths_count} currently dead store paths; additional paths will become \
             dead after pruning result* links and generations)"
        ));
        return NixGcOutcome::DryRun {
            dead_paths_count,
            errors,
        };
    }

    let Some(nix_gc) = process::find_executable_in_path("nix-collect-garbage") else {
        errors.push_truncated("nix-collect-garbage not found on PATH");
        return NixGcOutcome::Skipped { errors };
    };

    if !is_root {
        log("running non-root: system profile generations will not be pruned");
    }

    let options = CommandOptions {
        program: nix_gc.into_os_string(),
        args: vec![
            OsString::from("--delete-older-than"),
            OsString::from(format!("{nix_gc_age_days}d")),
        ],
        timeout,
        env_override: None,
        privilege_drop: None,
        stream_lines_max: DEAD_PATHS_STREAM_LINES_MAX,
    };

    // Inspect both stdout and stderr because different Nix versions emit the GC
    // summary on either stream.
    let mut stdout_match: Option<RemovedBatch> = None;
    let mut stderr_match: Option<RemovedBatch> = None;
    let outcome = process::run_command_streaming(
        &options,
        StdoutConfig::StreamOnly {
            on_line: Some(|line: &str| {
                if let Some(parsed) = parse_nix_gc_freed_line(line) {
                    stdout_match = Some(parsed);
                }
            }),
        },
        StderrConfig::Piped {
            tail_bytes_max: SUBPROCESS_STDERR_BYTES_MAX,
            on_line: Some(|line: &str| {
                if let Some(parsed) = parse_nix_gc_freed_line(line) {
                    stderr_match = Some(parsed);
                }
            }),
        },
    );

    if matches!(outcome, CommandOutcome::Failed { .. }) {
        let detail = outcome
            .failure_detail()
            .expect("Failed outcome always has failure_detail");
        errors.push_truncated(format!("nix-collect-garbage: {detail}"));
        return NixGcOutcome::Skipped { errors };
    }

    let matched_summary = stderr_match.or(stdout_match);
    let failure_detail = outcome.failure_detail();

    let reclaimed = match matched_summary {
        Some(batch) => {
            log(&format!(
                "nix-collect-garbage: {} store paths deleted, {} freed",
                batch.count(),
                format_bytes(batch.freed_bytes())
            ));
            batch
        }
        None => {
            if failure_detail.is_none() {
                log(
                    "warning: nix-collect-garbage succeeded without a recognized freed-bytes summary line",
                );
            }
            RemovedBatch::None
        }
    };

    let succeeded = failure_detail.is_none();
    if let Some(detail) = failure_detail {
        errors.push_truncated(format!("nix-collect-garbage: {detail}"));
    }

    NixGcOutcome::Executed {
        pruned_system_profiles: is_root && succeeded,
        reclaimed,
        errors,
    }
}

/// Best-effort desktop notification on NixOS (`notify-send`) and macOS (`terminal-notifier` / `osascript`).
pub fn send_notification(privilege: &ExecutionPrivilege, notification: &NotificationMessage) {
    let Some(options) = build_notification_command(privilege, notification) else {
        return;
    };

    let outcome = process::run_command_streaming::<fn(&str), fn(&str)>(
        &options,
        StdoutConfig::StreamOnly { on_line: None },
        StderrConfig::Piped {
            tail_bytes_max: 4096,
            on_line: None,
        },
    );
    if let Some(detail) = outcome.failure_detail() {
        log(&format!("warning: desktop notification failed: {detail}"));
    }
}

#[cfg(target_os = "linux")]
fn build_notification_command(
    privilege: &ExecutionPrivilege,
    notification: &NotificationMessage,
) -> Option<CommandOptions> {
    let notify_send = process::find_executable_in_path("notify-send")?;
    let bus_path = std::path::PathBuf::from(format!("/run/user/{}/bus", privilege.target_uid()));

    let (env_override, privilege_drop) = match privilege.drop_target() {
        Some(target) => {
            if !bus_path.exists() {
                return None;
            }
            let env_pairs = vec![
                (
                    OsString::from("PATH"),
                    env::var_os("PATH").unwrap_or_default(),
                ),
                (
                    OsString::from("HOME"),
                    target.home_dir.as_os_str().to_os_string(),
                ),
                (OsString::from("USER"), OsString::from(target.name.as_str())),
                (
                    OsString::from("XDG_RUNTIME_DIR"),
                    OsString::from(format!("/run/user/{}", target.uid)),
                ),
                (
                    OsString::from("DBUS_SESSION_BUS_ADDRESS"),
                    OsString::from(format!("unix:path={}", bus_path.display())),
                ),
            ];
            let drop_cfg = PrivilegeDrop::for_target(target, vec![target.gid]).ok()?;
            (Some(env_pairs), Some(drop_cfg))
        }
        None => {
            let mut env_pairs: Vec<(OsString, OsString)> =
                env::vars_os().take(ENV_VARS_MAX).collect();
            let has_dbus = env_pairs
                .iter()
                .any(|(key, _)| key == "DBUS_SESSION_BUS_ADDRESS");
            if !has_dbus {
                if !bus_path.exists() {
                    return None;
                }
                env_pairs.push((
                    OsString::from("DBUS_SESSION_BUS_ADDRESS"),
                    OsString::from(format!("unix:path={}", bus_path.display())),
                ));
            }
            (Some(env_pairs), None)
        }
    };

    Some(CommandOptions {
        program: notify_send.into_os_string(),
        args: vec![
            OsString::from("--app-name=disk-cleanup"),
            OsString::from(notification.title()),
            OsString::from(notification.body()),
        ],
        timeout: Duration::from_secs(NOTIFY_TIMEOUT_SECONDS),
        env_override,
        privilege_drop,
        stream_lines_max: NOTIFY_STREAM_LINES_MAX,
    })
}

#[cfg(target_os = "macos")]
fn build_notification_command(
    privilege: &ExecutionPrivilege,
    notification: &NotificationMessage,
) -> Option<CommandOptions> {
    let base_command: Vec<OsString> = if let Some(notifier) =
        process::find_executable_in_path("terminal-notifier")
    {
        vec![
            notifier.into_os_string(),
            OsString::from("-title"),
            OsString::from(notification.title()),
            OsString::from("-message"),
            OsString::from(notification.body()),
            OsString::from("-group"),
            OsString::from("disk-cleanup"),
        ]
    } else {
        vec![
            OsString::from("/usr/bin/osascript"),
            OsString::from("-e"),
            OsString::from(
                "on run argv\ndisplay notification (item 1 of argv) with title (item 2 of argv)\nend run",
            ),
            OsString::from("--"),
            OsString::from(notification.body()),
            OsString::from(notification.title()),
        ]
    };

    let (program, args) = match privilege.drop_target() {
        Some(target) => {
            let mut wrapped = vec![
                OsString::from("asuser"),
                OsString::from(format!("{}", target.uid)),
                OsString::from("/usr/bin/sudo"),
                OsString::from("--non-interactive"),
                OsString::from("--user"),
                OsString::from(target.name.as_str()),
            ];
            wrapped.extend(base_command);
            (OsString::from("/bin/launchctl"), wrapped)
        }
        None => {
            let mut iter = base_command.into_iter();
            let prog = iter.next().expect("base_command is non-empty");
            (prog, iter.collect())
        }
    };

    Some(CommandOptions {
        program,
        args,
        timeout: Duration::from_secs(NOTIFY_TIMEOUT_SECONDS),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: NOTIFY_STREAM_LINES_MAX,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn build_notification_command(
    _privilege: &ExecutionPrivilege,
    _notification: &NotificationMessage,
) -> Option<CommandOptions> {
    None
}

pub fn build_summary_parts(
    user_stats: &UserPhaseStats,
    nix_outcome: &NixGcOutcome,
    tmp_stats: &TmpCleanupStats,
) -> Vec<String> {
    let mut parts = Vec::with_capacity(5);
    if user_stats.result_links_removed_count > 0 {
        parts.push(format!(
            "{} stale result link(s)",
            user_stats.result_links_removed_count
        ));
    }
    if let RemovedBatch::Some { count, freed_bytes } = user_stats.targets_removed {
        parts.push(format!(
            "{count} Rust target/ dir(s) ({})",
            format_bytes(freed_bytes)
        ));
    }
    if let RemovedBatch::Some { count, freed_bytes } = user_stats.frontend_caches_removed {
        parts.push(format!(
            "{count} frontend cache dir(s) ({})",
            format_bytes(freed_bytes)
        ));
    }
    if let RemovedBatch::Some { count, freed_bytes } = tmp_stats.dirs_removed {
        parts.push(format!(
            "{count} /tmp dir(s) ({})",
            format_bytes(freed_bytes)
        ));
    }
    if let RemovedBatch::Some { freed_bytes, .. } = nix_outcome.reclaimed() {
        parts.push(format!("Nix GC ({})", format_bytes(freed_bytes)));
    }
    assert!(parts.len() <= 5);
    parts
}

pub fn format_bytes(size_bytes: u64) -> String {
    if size_bytes < 1024 {
        return format!("{size_bytes} B");
    }
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    #[allow(clippy::as_conversions, clippy::cast_precision_loss)]
    let mut value = size_bytes as f64;
    for (index, unit) in UNITS.iter().enumerate() {
        value /= 1024.0;
        if value < 1024.0 || index + 1 == UNITS.len() {
            return format!("{value:.1} {unit}");
        }
    }
    unreachable!("UNITS is non-empty and the final iteration always returns")
}

pub fn format_age(age_ns: u128) -> String {
    let age_seconds_whole = age_ns.div_euclid(NANOS_PER_SECOND_U128);
    if age_seconds_whole < 3600 {
        let minutes = age_seconds_whole.div_euclid(60);
        return format!("{minutes}m");
    }
    #[allow(clippy::as_conversions, clippy::cast_precision_loss)]
    let age_seconds = (age_ns as f64) / (NANOS_PER_SECOND_U128 as f64);
    if age_seconds < SECONDS_PER_DAY {
        return format!("{:.1}h", age_seconds / SECONDS_PER_HOUR);
    }
    format!("{:.1}d", age_seconds / SECONDS_PER_DAY)
}

/// Fallible conversion of a Nix GC size value + unit string (`B`..`TiB`) to bytes.
///
/// Rejects non-finite values, negative values, unknown units, and products that
/// overflow `u64` instead of panicking or saturating.
pub fn try_parse_size_to_bytes(value: f64, unit: &str) -> Option<u64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let multiplier = SizeUnit::parse(unit)?.multiplier();
    #[allow(clippy::as_conversions, clippy::cast_precision_loss)]
    let product = value * (multiplier as f64);
    if !product.is_finite() || product < 0.0 || product >= U64_UPPER_BOUND_F64 {
        return None;
    }
    #[allow(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let bytes = product as u64;
    Some(bytes)
}

/// Parse a `nix-collect-garbage` summary line such as:
/// `"42 store paths deleted, 12.50 MiB freed"` -> `Some(RemovedBatch::Some { count: 42, freed_bytes: 13_107_200 })`.
///
/// Rejects inconsistent lines where `0` store paths claim `> 0` freed bytes.
/// Uses a zero-allocation 7-token stack sliding window on the per-line hot path.
pub fn parse_nix_gc_freed_line(line: &str) -> Option<RemovedBatch> {
    if line.len() > SUBPROCESS_LINE_BYTES_MAX {
        return None;
    }

    let mut window: [&str; 7] = [""; 7];
    let mut filled: usize = 0;

    for token in line.split_whitespace() {
        if filled < 7 {
            if let Some(slot) = window.get_mut(filled) {
                *slot = token;
            }
            filled += 1;
        } else {
            let [_, w1, w2, w3, w4, w5, w6] = window;
            window = [w1, w2, w3, w4, w5, w6, token];
        }

        if filled == 7
            && let Some(parsed) = parse_gc_summary_window(window)
        {
            return Some(parsed);
        }
    }

    None
}

fn parse_gc_summary_window(window: [&str; 7]) -> Option<RemovedBatch> {
    let [
        count_tok,
        store_tok,
        paths_tok,
        deleted_tok,
        amount_tok,
        unit_tok,
        freed_tok,
    ] = window;

    let keywords_match = store_tok.eq_ignore_ascii_case("store")
        && paths_tok.eq_ignore_ascii_case("paths")
        && deleted_tok.eq_ignore_ascii_case("deleted,");
    if !keywords_match {
        return None;
    }

    // Allow trailing punctuation like `freed.` or `freed` cleanly.
    let freed_matches = freed_tok
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("freed"))
        && freed_tok.get(5..).is_some_and(|tail| {
            tail.is_empty() || tail.chars().next().is_some_and(|c| !c.is_alphanumeric())
        });
    if !freed_matches {
        return None;
    }

    let valid_count = !count_tok.is_empty() && count_tok.bytes().all(|b| b.is_ascii_digit());
    if !valid_count {
        return None;
    }
    let paths_deleted = count_tok.parse::<u64>().ok()?;

    let valid_amount =
        !amount_tok.is_empty() && amount_tok.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if !valid_amount {
        return None;
    }
    let amount = amount_tok.parse::<f64>().ok()?;
    let freed_bytes = try_parse_size_to_bytes(amount, unit_tok)?;
    RemovedBatch::from_parts(paths_deleted, freed_bytes).ok()
}
