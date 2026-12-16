//! Zero-dependency CLI argument parser and boundary validator.
//!
//! Parses raw `OsString` flags once into `OrchestratorArgs`, `UserPhaseWorkerArgs` or
//! `TestDatabasesWorkerArgs` with validated Layer 3 types, rejecting cross-role
//! flag combinations at the edge.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use crate::constants::{CLI_ARGS_MAX, TARGET_FREE_GIB_MAX};
use crate::sys;
use crate::types::{
    AbsPath, AgeDurationNs, CleanupMode, CleanupStrategy, EmergencyFloor, NixGcAgeDays,
    NonRootAbsPath, SafeProjectsDir, TargetAgePolicy, TargetFreeGib, ThresholdPercent, TimestampNs,
    UserName,
};

pub const USAGE: &str = "\
usage: disk-cleanup [OPTIONS]

Clean safe Nix and Rust artifacts when free space falls below the target.
On Linux, every run also removes the test databases in /dev/shm that finished worktrees left.

options:
  -h, --help                    Show this help message and exit
  --threshold PERCENT           Disk usage percentage that triggers cleanup (default: 85, i.e. 15% free)
  --target-free-gib GIB         Minimum free-space target in GiB; triggers pressure cleanup whenever free space is below max(100-threshold%, GIB) (default: 0)
  --emergency-free-gib GIB      Hard floor in GiB: below it, also delete Rust target/ dirs with running lune flows, open shells or active Cargo builds, largest first, until free space is back at the floor (default: 0, disabled)
  --user USER                   Target user whose ~/Projects and Nix profile are cleaned
  --projects-dir PATH           Projects directory to scan (default: <user-home>/Projects)
  --result-age-days DAYS        Minimum age in days for Nix result/result-* symlinks (default: 7)
  --target-age-hours HOURS      Minimum idle time in hours for --force runs when disk is healthy (default: 24, or 2 above 90% usage)
  --nix-gc-age-days DAYS        Delete Nix profile generations older than N days (default: 14)
  --tmp-age-hours HOURS         Minimum idle time in hours for /tmp/nix-* dirs on Linux (default: 24)
  --mutants-tmp-age-hours HOURS Minimum idle time in hours for /tmp/*mutants* dirs on Linux when healthy (default: 3)
  --lock-file PATH              Override advisory lockfile path (default: host lockfile)
  --dry-run                     Report what would be cleaned without deleting anything
  --force                       Run cleanup regardless of current free space
  --no-notify                   Disable desktop notification
  --verbose                     Log even when free space is above the target
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratorArgs {
    pub threshold: ThresholdPercent,
    pub target_free_gib: TargetFreeGib,
    pub emergency_free_gib: TargetFreeGib,
    pub user: UserName,
    pub projects_dir: Option<SafeProjectsDir>,
    pub result_age: AgeDurationNs,
    pub target_age: TargetAgePolicy,
    pub nix_gc_age_days: NixGcAgeDays,
    pub tmp_age: AgeDurationNs,
    pub mutants_tmp_age: AgeDurationNs,
    pub tmp_dir: NonRootAbsPath,
    pub shm_dir: NonRootAbsPath,
    pub lock_file: Option<NonRootAbsPath>,
    pub mode: CleanupMode,
    pub force: bool,
    pub no_notify: bool,
    pub verbose: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPhaseWorkerArgs {
    pub user: UserName,
    pub projects_dir: SafeProjectsDir,
    pub watch_path: AbsPath,
    pub result_age: AgeDurationNs,
    pub strategy: CleanupStrategy,
    pub nix_gc_age_days: NixGcAgeDays,
    pub mode: CleanupMode,
    pub now_ns: TimestampNs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestDatabasesWorkerArgs {
    pub user: UserName,
    pub projects_dir: SafeProjectsDir,
    pub shm_dir: NonRootAbsPath,
    pub mode: CleanupMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Orchestrator(OrchestratorArgs),
    UserPhaseWorker(UserPhaseWorkerArgs),
    TestDatabasesWorker(TestDatabasesWorkerArgs),
}

// Built once per run, so the size of its largest variant doesn't matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq, Eq)]
pub enum ParseOutcome {
    Parsed(CliCommand),
    Help(&'static str),
    Error(String),
}

/// Parse CLI arguments (excluding `argv[0]`), resolving `--user` from the current UID if omitted.
pub fn parse_args(args: &[OsString]) -> ParseOutcome {
    parse_args_with_user_resolver(args, || {
        let uid = sys::real_uid();
        match sys::passwd_by_uid(uid) {
            Ok(Some(entry)) => Ok(entry.name),
            Ok(None) | Err(_) => {
                Err("current UID has no passwd entry; specify --user explicitly".to_string())
            }
        }
    })
}

/// Parse CLI arguments with an injectable current-user resolver (only called if `--user` is omitted).
pub fn parse_args_with_user_resolver<F>(args: &[OsString], resolve_current_user: F) -> ParseOutcome
where
    F: FnOnce() -> Result<UserName, String>,
{
    if args.len() > CLI_ARGS_MAX {
        return ParseOutcome::Error(format!("too many arguments (max {CLI_ARGS_MAX})"));
    }

    let mut threshold: Option<ThresholdPercent> = None;
    let mut target_free_gib: Option<TargetFreeGib> = None;
    let mut emergency_free_gib: Option<TargetFreeGib> = None;
    let mut user: Option<UserName> = None;
    let mut projects_dir: Option<SafeProjectsDir> = None;
    let mut watch_path: Option<AbsPath> = None;
    let mut result_age_days: Option<AgeDurationNs> = None;
    let mut result_age_ns: Option<AgeDurationNs> = None;
    let mut target_age_hours: Option<AgeDurationNs> = None;
    let mut target_age_ns: Option<AgeDurationNs> = None;
    let mut target_free_bytes: Option<u64> = None;
    let mut emergency_floor_bytes: Option<u64> = None;
    let mut pressure_threshold: Option<ThresholdPercent> = None;
    let mut nix_gc_age_days = NixGcAgeDays::DEFAULT;
    let mut tmp_age: Option<AgeDurationNs> = None;
    let mut mutants_tmp_age: Option<AgeDurationNs> = None;
    let mut tmp_dir: Option<NonRootAbsPath> = None;
    let mut shm_dir: Option<NonRootAbsPath> = None;
    let mut lock_file: Option<NonRootAbsPath> = None;
    let mut mode = CleanupMode::Apply;
    let mut force = false;
    let mut no_notify = false;
    let mut verbose = false;
    let mut user_phase = false;
    let mut test_databases = false;
    let mut now_ns: Option<TimestampNs> = None;

    let mut orchestrator_only_flag: Option<&'static str> = None;
    let mut worker_only_flag: Option<&'static str> = None;

    let mut index: usize = 0;
    // Bounded loop: at most `CLI_ARGS_MAX` iterations, index strictly increases each step.
    for _ in 0..args.len() {
        if index >= args.len() {
            break;
        }
        let raw_arg = match args.get(index) {
            Some(arg) => arg,
            None => break,
        };
        let (flag_name, inline_value) = split_flag_and_value(raw_arg);
        index += 1;

        match flag_name.as_str() {
            "-h" | "--help" => return ParseOutcome::Help(USAGE),
            "--dry-run" => {
                if inline_value.is_some() {
                    return ParseOutcome::Error("--dry-run does not take a value".to_string());
                }
                mode = CleanupMode::DryRun;
            }
            "--force" => {
                if inline_value.is_some() {
                    return ParseOutcome::Error("--force does not take a value".to_string());
                }
                orchestrator_only_flag.get_or_insert("--force");
                force = true;
            }
            "--no-notify" => {
                if inline_value.is_some() {
                    return ParseOutcome::Error("--no-notify does not take a value".to_string());
                }
                orchestrator_only_flag.get_or_insert("--no-notify");
                no_notify = true;
            }
            "--verbose" => {
                if inline_value.is_some() {
                    return ParseOutcome::Error("--verbose does not take a value".to_string());
                }
                orchestrator_only_flag.get_or_insert("--verbose");
                verbose = true;
            }
            "--_user-phase" => {
                if inline_value.is_some() {
                    return ParseOutcome::Error("--_user-phase does not take a value".to_string());
                }
                user_phase = true;
            }
            "--_test-databases" => {
                if inline_value.is_some() {
                    return ParseOutcome::Error(
                        "--_test-databases does not take a value".to_string(),
                    );
                }
                test_databases = true;
            }
            "--threshold" => {
                orchestrator_only_flag.get_or_insert("--threshold");
                let raw = match take_value("--threshold", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_i64_arg("--threshold", &raw)
                    .and_then(ThresholdPercent::try_from_i64)
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                threshold = Some(parsed);
            }
            "--target-free-gib" => {
                orchestrator_only_flag.get_or_insert("--target-free-gib");
                let raw = match take_value("--target-free-gib", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_i64_arg("--target-free-gib", &raw)
                    .and_then(TargetFreeGib::try_from_i64)
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                target_free_gib = Some(parsed);
            }
            "--emergency-free-gib" => {
                orchestrator_only_flag.get_or_insert("--emergency-free-gib");
                let raw = match take_value("--emergency-free-gib", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_i64_arg("--emergency-free-gib", &raw).and_then(|value| {
                    TargetFreeGib::try_from_i64(value).map_err(|_| {
                        format!(
                            "--emergency-free-gib must be an integer in [0, {TARGET_FREE_GIB_MAX}]"
                        )
                    })
                }) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                emergency_free_gib = Some(parsed);
            }
            "--_target-free-bytes" => {
                worker_only_flag.get_or_insert("--_target-free-bytes");
                let raw = match take_value("--_target-free-bytes", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_u64_arg("--_target-free-bytes", &raw) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                target_free_bytes = Some(parsed);
            }
            "--_emergency-floor-bytes" => {
                worker_only_flag.get_or_insert("--_emergency-floor-bytes");
                let raw =
                    match take_value("--_emergency-floor-bytes", inline_value, args, &mut index) {
                        Ok(val) => val,
                        Err(msg) => return ParseOutcome::Error(msg),
                    };
                let parsed = match parse_u64_arg("--_emergency-floor-bytes", &raw) {
                    Ok(0) => {
                        return ParseOutcome::Error(
                            "--_emergency-floor-bytes must be positive".to_string(),
                        );
                    }
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                emergency_floor_bytes = Some(parsed);
            }
            "--_pressure-threshold" => {
                worker_only_flag.get_or_insert("--_pressure-threshold");
                let raw = match take_value("--_pressure-threshold", inline_value, args, &mut index)
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_i64_arg("--_pressure-threshold", &raw)
                    .and_then(ThresholdPercent::try_from_i64)
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                pressure_threshold = Some(parsed);
            }
            "--_watch-path" => {
                worker_only_flag.get_or_insert("--_watch-path");
                let raw = match take_value("--_watch-path", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                if raw.is_empty() {
                    return ParseOutcome::Error("--_watch-path must be non-empty".to_string());
                }
                let parsed = match AbsPath::from_absolute(&PathBuf::from(raw)) {
                    Ok(path) => path,
                    Err(err) => {
                        return ParseOutcome::Error(format!("invalid --_watch-path: {err}"));
                    }
                };
                watch_path = Some(parsed);
            }
            "--user" => {
                let raw = match take_value("--user", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let text = match raw.into_string() {
                    Ok(val) => val,
                    Err(_) => return ParseOutcome::Error("--user must be valid UTF-8".to_string()),
                };
                let parsed = match UserName::try_new(text) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(format!("--user: {msg}")),
                };
                user = Some(parsed);
            }
            "--projects-dir" => {
                let raw = match take_value("--projects-dir", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                if raw.is_empty() {
                    return ParseOutcome::Error("--projects-dir must be non-empty".to_string());
                }
                let abs = match AbsPath::normalize(&PathBuf::from(raw)) {
                    Ok(path) => path,
                    Err(err) => {
                        return ParseOutcome::Error(format!("invalid --projects-dir: {err}"));
                    }
                };
                let safe = match SafeProjectsDir::try_from_abs(abs) {
                    Ok(path) => path,
                    Err(msg) => return ParseOutcome::Error(format!("--projects-dir {msg}")),
                };
                projects_dir = Some(safe);
            }
            "--result-age-days" => {
                let raw = match take_value("--result-age-days", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_f64_arg("--result-age-days", &raw)
                    .and_then(|v| AgeDurationNs::from_days_f64("--result-age-days", v))
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                result_age_days = Some(parsed);
            }
            "--_result-age-ns" => {
                worker_only_flag.get_or_insert("--_result-age-ns");
                let raw = match take_value("--_result-age-ns", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_u128_arg("--_result-age-ns", &raw)
                    .and_then(AgeDurationNs::try_from_ns)
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                result_age_ns = Some(parsed);
            }
            "--target-age-hours" => {
                let raw = match take_value("--target-age-hours", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_f64_arg("--target-age-hours", &raw)
                    .and_then(|v| AgeDurationNs::from_hours_f64("--target-age-hours", v))
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                target_age_hours = Some(parsed);
            }
            "--_target-age-ns" => {
                worker_only_flag.get_or_insert("--_target-age-ns");
                let raw = match take_value("--_target-age-ns", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_u128_arg("--_target-age-ns", &raw)
                    .and_then(AgeDurationNs::try_from_ns)
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                target_age_ns = Some(parsed);
            }
            "--nix-gc-age-days" => {
                let raw = match take_value("--nix-gc-age-days", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                nix_gc_age_days = match parse_i64_arg("--nix-gc-age-days", &raw)
                    .and_then(NixGcAgeDays::try_from_i64)
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
            }
            "--tmp-age-hours" => {
                orchestrator_only_flag.get_or_insert("--tmp-age-hours");
                let raw = match take_value("--tmp-age-hours", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_f64_arg("--tmp-age-hours", &raw)
                    .and_then(|v| AgeDurationNs::from_hours_f64("--tmp-age-hours", v))
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                tmp_age = Some(parsed);
            }
            "--mutants-tmp-age-hours" => {
                orchestrator_only_flag.get_or_insert("--mutants-tmp-age-hours");
                let raw =
                    match take_value("--mutants-tmp-age-hours", inline_value, args, &mut index) {
                        Ok(val) => val,
                        Err(msg) => return ParseOutcome::Error(msg),
                    };
                let parsed = match parse_f64_arg("--mutants-tmp-age-hours", &raw)
                    .and_then(|v| AgeDurationNs::from_hours_f64("--mutants-tmp-age-hours", v))
                {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                mutants_tmp_age = Some(parsed);
            }
            "--tmp-dir" => {
                orchestrator_only_flag.get_or_insert("--tmp-dir");
                let raw = match take_value("--tmp-dir", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                if raw.is_empty() {
                    return ParseOutcome::Error("--tmp-dir must be non-empty".to_string());
                }
                let parsed = match NonRootAbsPath::normalize(&PathBuf::from(raw)) {
                    Ok(path) => path,
                    Err(err) => return ParseOutcome::Error(format!("invalid --tmp-dir: {err}")),
                };
                tmp_dir = Some(parsed);
            }
            "--shm-dir" => {
                let raw = match take_value("--shm-dir", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                if raw.is_empty() {
                    return ParseOutcome::Error("--shm-dir must be non-empty".to_string());
                }
                let parsed = match NonRootAbsPath::normalize(&PathBuf::from(raw)) {
                    Ok(path) => path,
                    Err(err) => return ParseOutcome::Error(format!("invalid --shm-dir: {err}")),
                };
                shm_dir = Some(parsed);
            }
            "--lock-file" => {
                orchestrator_only_flag.get_or_insert("--lock-file");
                let raw = match take_value("--lock-file", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                if raw.is_empty() {
                    return ParseOutcome::Error("--lock-file must be non-empty".to_string());
                }
                let parsed = match NonRootAbsPath::normalize(&PathBuf::from(raw)) {
                    Ok(path) => path,
                    Err(err) => return ParseOutcome::Error(format!("invalid --lock-file: {err}")),
                };
                lock_file = Some(parsed);
            }
            "--_now-ns" => {
                worker_only_flag.get_or_insert("--_now-ns");
                let raw = match take_value("--_now-ns", inline_value, args, &mut index) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                let parsed = match parse_i128_arg("--_now-ns", &raw).and_then(|val| {
                    TimestampNs::try_new(val).map_err(|_| {
                        format!(
                            "--_now-ns must be an integer in [1, {}]",
                            crate::constants::NOW_NS_MAX
                        )
                    })
                }) {
                    Ok(val) => val,
                    Err(msg) => return ParseOutcome::Error(msg),
                };
                now_ns = Some(parsed);
            }
            unknown => {
                return ParseOutcome::Error(format!("unrecognized argument: {unknown}"));
            }
        }
    }

    if test_databases {
        if let Some(flag) = orchestrator_only_flag
            .or(worker_only_flag)
            .or(user_phase.then_some("--_user-phase"))
        {
            return ParseOutcome::Error(format!("{flag} is not valid with --_test-databases"));
        }
        let (Some(user), Some(projects_dir), Some(shm_dir)) = (user, projects_dir, shm_dir) else {
            return ParseOutcome::Error(
                "--_test-databases requires --user, --projects-dir and --shm-dir".to_string(),
            );
        };
        return ParseOutcome::Parsed(CliCommand::TestDatabasesWorker(TestDatabasesWorkerArgs {
            user,
            projects_dir,
            shm_dir,
            mode,
        }));
    }

    if user_phase {
        if shm_dir.is_some() {
            orchestrator_only_flag.get_or_insert("--shm-dir");
        }
        if let Some(flag) = orchestrator_only_flag {
            return ParseOutcome::Error(format!("{flag} is not valid with --_user-phase"));
        }
        if result_age_days.is_some() && result_age_ns.is_some() {
            return ParseOutcome::Error(
                "--result-age-days and --_result-age-ns cannot both be specified".to_string(),
            );
        }
        if target_age_hours.is_some() && target_age_ns.is_some() {
            return ParseOutcome::Error(
                "--target-age-hours and --_target-age-ns cannot both be specified".to_string(),
            );
        }
        let strategy = match (target_free_bytes, pressure_threshold) {
            (Some(free_bytes), Some(p_threshold)) => {
                if target_age_hours.is_some() || target_age_ns.is_some() {
                    return ParseOutcome::Error(
                        "--_target-free-bytes cannot be combined with target-age flags".to_string(),
                    );
                }
                CleanupStrategy::Pressure {
                    target_free_bytes: free_bytes,
                    threshold: p_threshold,
                    emergency: emergency_floor_bytes
                        .map_or(EmergencyFloor::Disarmed, |floor_free_bytes| {
                            EmergencyFloor::Armed { floor_free_bytes }
                        }),
                }
            }
            (Some(_), None) | (None, Some(_)) => {
                return ParseOutcome::Error(
                    "--_target-free-bytes and --_pressure-threshold must be specified together"
                        .to_string(),
                );
            }
            (None, None) if emergency_floor_bytes.is_some() => {
                return ParseOutcome::Error(
                    "--_emergency-floor-bytes requires --_target-free-bytes".to_string(),
                );
            }
            (None, None) => CleanupStrategy::AgeBased {
                target_age: target_age_ns
                    .or(target_age_hours)
                    .unwrap_or(AgeDurationNs::DEFAULT_TARGET),
            },
        };
        let Some(worker_projects_dir) = projects_dir else {
            return ParseOutcome::Error("--_user-phase requires --projects-dir".to_string());
        };
        let Some(worker_now_ns) = now_ns else {
            return ParseOutcome::Error("--_user-phase requires --_now-ns".to_string());
        };
        let resolved_user = match user {
            Some(name) => name,
            None => match resolve_current_user() {
                Ok(name) => name,
                Err(msg) => return ParseOutcome::Error(msg),
            },
        };
        let resolved_watch_path =
            watch_path.unwrap_or_else(|| worker_projects_dir.as_abs().clone());
        return ParseOutcome::Parsed(CliCommand::UserPhaseWorker(UserPhaseWorkerArgs {
            user: resolved_user,
            projects_dir: worker_projects_dir,
            watch_path: resolved_watch_path,
            result_age: result_age_ns
                .or(result_age_days)
                .unwrap_or(AgeDurationNs::DEFAULT_RESULT),
            strategy,
            nix_gc_age_days,
            mode,
            now_ns: worker_now_ns,
        }));
    }

    if let Some(flag) = worker_only_flag {
        return ParseOutcome::Error(format!("{flag} is only valid with --_user-phase"));
    }

    let resolved_user = match user {
        Some(name) => name,
        None => match resolve_current_user() {
            Ok(name) => name,
            Err(msg) => return ParseOutcome::Error(msg),
        },
    };
    let resolved_tmp_dir = match tmp_dir {
        Some(path) => path,
        None => NonRootAbsPath::from_absolute(std::path::Path::new("/tmp"))
            .expect("/tmp is a valid non-root absolute path"),
    };
    let resolved_shm_dir = match shm_dir {
        Some(path) => path,
        None => NonRootAbsPath::from_absolute(std::path::Path::new("/dev/shm"))
            .expect("/dev/shm is a valid non-root absolute path"),
    };

    ParseOutcome::Parsed(CliCommand::Orchestrator(OrchestratorArgs {
        threshold: threshold.unwrap_or(ThresholdPercent::DEFAULT),
        target_free_gib: target_free_gib.unwrap_or(TargetFreeGib::ZERO),
        emergency_free_gib: emergency_free_gib.unwrap_or(TargetFreeGib::ZERO),
        user: resolved_user,
        projects_dir,
        result_age: result_age_days.unwrap_or(AgeDurationNs::DEFAULT_RESULT),
        target_age: target_age_hours
            .map_or(TargetAgePolicy::AdaptiveDefault, TargetAgePolicy::Explicit),
        nix_gc_age_days,
        tmp_age: tmp_age.unwrap_or(AgeDurationNs::DEFAULT_TMP),
        mutants_tmp_age: mutants_tmp_age.unwrap_or(AgeDurationNs::DEFAULT_MUTANTS_TMP),
        tmp_dir: resolved_tmp_dir,
        shm_dir: resolved_shm_dir,
        lock_file,
        mode,
        force,
        no_notify,
        verbose,
    }))
}

fn split_flag_and_value(raw_arg: &OsString) -> (String, Option<OsString>) {
    let bytes = raw_arg.as_bytes();
    if bytes.starts_with(b"--")
        && let Some(eq_pos) = bytes.iter().position(|&b| b == b'=')
    {
        let name_bytes = bytes.get(..eq_pos).expect("eq_pos within slice");
        let val_bytes = bytes.get(eq_pos + 1..).expect("eq_pos + 1 within slice");
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        let value = std::ffi::OsStr::from_bytes(val_bytes).to_os_string();
        return (name, Some(value));
    }
    (raw_arg.to_string_lossy().into_owned(), None)
}

fn take_value(
    flag: &str,
    inline_value: Option<OsString>,
    args: &[OsString],
    index: &mut usize,
) -> Result<OsString, String> {
    assert!(!flag.is_empty(), "flag name must be non-empty");
    assert!(*index <= args.len(), "argument index out of bounds");
    if let Some(val) = inline_value {
        return Ok(val);
    }
    let Some(next) = args.get(*index) else {
        return Err(format!("option {flag} requires a value"));
    };
    *index += 1;
    assert!(*index <= args.len());
    Ok(next.clone())
}

fn parse_i64_arg(flag: &str, raw: &OsString) -> Result<i64, String> {
    let text = raw
        .to_str()
        .ok_or_else(|| format!("invalid integer for {flag}"))?;
    text.parse::<i64>()
        .map_err(|_| format!("invalid integer for {flag}: {text:?}"))
}

fn parse_i128_arg(flag: &str, raw: &OsString) -> Result<i128, String> {
    let text = raw
        .to_str()
        .ok_or_else(|| format!("invalid integer for {flag}"))?;
    text.parse::<i128>()
        .map_err(|_| format!("invalid integer for {flag}: {text:?}"))
}

fn parse_u64_arg(flag: &str, raw: &OsString) -> Result<u64, String> {
    let text = raw
        .to_str()
        .ok_or_else(|| format!("invalid integer for {flag}"))?;
    text.parse::<u64>()
        .map_err(|_| format!("invalid integer for {flag}: {text:?}"))
}

fn parse_u128_arg(flag: &str, raw: &OsString) -> Result<u128, String> {
    let text = raw
        .to_str()
        .ok_or_else(|| format!("invalid integer for {flag}"))?;
    text.parse::<u128>()
        .map_err(|_| format!("invalid integer for {flag}: {text:?}"))
}

fn parse_f64_arg(flag: &str, raw: &OsString) -> Result<f64, String> {
    let text = raw
        .to_str()
        .ok_or_else(|| format!("invalid number for {flag}"))?;
    text.parse::<f64>()
        .map_err(|_| format!("invalid number for {flag}: {text:?}"))
}
