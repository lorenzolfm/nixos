//! Pressure-driven cleanup for safe Nix and Rust build artifacts.
//!
//! Keeps a target amount of free disk space (by default 15% free, plus optional
//! `--target-free-gib`). When free space falls below the target, this binary
//! reclaims the largest least-recently-used build outputs first, whatever their
//! age, then stops once the target is met — never touching worktrees with a
//! running `lune` flow, an open editor/shell, or an active Cargo build lock.
//! `lune` views and idle shells left open after the work is done don't count.
//!
//! On Linux, every run first removes the test databases that finished worktrees left in
//! `/dev/shm`, however much disk space is free.
//!
//! When invoked as root (via systemd or launchd), all operations inside the
//! target user's home directory and desktop notifications run dropped to that
//! user's UID/GID.

mod cleanup;
mod cli;
mod constants;
mod git;
mod ipc;
mod lune;
mod process;
mod scan;
mod sys;
mod testdb;
mod types;

use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crate::cleanup::{
    NixGcOutcome, TmpCleanupStats, TriggerDecision, UserPhaseConfig, build_notification,
    build_summary_parts, clean_nix_tmp_dirs, decide_run_exit_code, decide_trigger,
    effective_target_age, format_bytes, log, log_errors, remaining_budget, run_nix_gc,
    run_test_databases_phase, run_user_phase, run_user_phase_in_process, send_notification,
};
use crate::cli::{
    CliCommand, OrchestratorArgs, ParseOutcome, TestDatabasesWorkerArgs, UserPhaseWorkerArgs,
};
use crate::constants::{
    HIGH_USAGE_THRESHOLD_PERCENT, NIX_GC_TIMEOUT_SECONDS, TOTAL_RUN_TIMEOUT_SECONDS,
};
use crate::scan::{default_lock_path, is_free_space_target_met, stat_filesystem, worst_disk_usage};
use crate::sys::{AdvisoryLock, ExecutionPrivilege, LiveProcesses};
use crate::types::{
    AbsPath, AgeDurationNs, BoundedErrors, CleanupMode, CleanupStrategy, EmergencyFloor,
    RunErrorSeverity, SafeProjectsDir, TargetAgePolicy, TimestampNs,
};

fn main() -> ExitCode {
    let args_os: Vec<OsString> = env::args_os().skip(1).collect();
    let code = run(&args_os);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn run(args_os: &[OsString]) -> i32 {
    let command = match cli::parse_args(args_os) {
        ParseOutcome::Parsed(parsed) => parsed,
        ParseOutcome::Help(text) => {
            print!("{text}");
            return 0;
        }
        ParseOutcome::Error(message) => {
            eprintln!("disk-cleanup: error: {message}");
            return 2;
        }
    };

    let target_user = match &command {
        CliCommand::Orchestrator(args) => &args.user,
        CliCommand::UserPhaseWorker(args) => &args.user,
        CliCommand::TestDatabasesWorker(args) => &args.user,
    };

    let passwd = match sys::passwd_by_name(target_user) {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            log(&format!("error: unknown user {:?}", target_user.as_str()));
            return 2;
        }
        Err(err) => {
            log(&format!(
                "error: failed to look up user {:?}: {err}",
                target_user.as_str()
            ));
            return 2;
        }
    };

    let privilege = match ExecutionPrivilege::resolve(passwd) {
        Ok(resolved) => resolved,
        Err(msg) => {
            log(&format!("error: {msg}"));
            return 2;
        }
    };

    let deadline = Instant::now() + Duration::from_secs(TOTAL_RUN_TIMEOUT_SECONDS);

    match command {
        CliCommand::UserPhaseWorker(worker_args) => {
            run_user_phase_entrypoint(&privilege, &worker_args, deadline)
        }
        CliCommand::TestDatabasesWorker(worker_args) => {
            run_test_databases_entrypoint(&privilege, &worker_args, deadline)
        }
        CliCommand::Orchestrator(orch_args) => {
            let projects_dir = match &orch_args.projects_dir {
                Some(custom) => custom.clone(),
                None => {
                    let default_abs =
                        match privilege.target_home().join_relative(Path::new("Projects")) {
                            Ok(path) => path,
                            Err(err) => {
                                log(&format!("error: invalid default Projects path: {err}"));
                                return 2;
                            }
                        };
                    match SafeProjectsDir::try_from_abs(default_abs) {
                        Ok(safe) => safe,
                        Err(msg) => {
                            log(&format!("error: invalid default Projects path: {msg}"));
                            return 2;
                        }
                    }
                }
            };

            let lock_path = orch_args
                .lock_file
                .clone()
                .unwrap_or_else(default_lock_path);

            let lock_guard = match AdvisoryLock::try_acquire(&lock_path) {
                Ok(Some(guard)) => guard,
                Ok(None) => {
                    if orch_args.verbose || orch_args.mode.is_dry_run() || orch_args.force {
                        log(&format!(
                            "another disk-cleanup run is already in progress ({}); skipping",
                            lock_path.display()
                        ));
                    }
                    return 0;
                }
                Err(err) => {
                    log(&format!(
                        "error: failed to acquire lockfile {}: {err}",
                        lock_path.display()
                    ));
                    return 1;
                }
            };

            // Before the disk cleanup, which can take most of an hour or have nothing to do.
            if cfg!(target_os = "linux") {
                run_test_databases_phase(
                    &privilege,
                    &projects_dir,
                    &orch_args.shm_dir,
                    orch_args.mode,
                    deadline,
                );
            }

            let now_ns = TimestampNs::now();
            run_cleanup_orchestrator(
                &orch_args,
                &privilege,
                &projects_dir,
                &lock_guard,
                now_ns,
                deadline,
            )
        }
    }
}

fn run_user_phase_entrypoint(
    privilege: &ExecutionPrivilege,
    args: &UserPhaseWorkerArgs,
    deadline: Instant,
) -> i32 {
    if privilege.drop_target().is_some() {
        log(&format!(
            "error: --_user-phase must not run as root targeting non-root user {:?}",
            privilege.target_name().as_str()
        ));
        return 2;
    }

    let config = UserPhaseConfig {
        projects_dir: &args.projects_dir,
        watch_path: &args.watch_path,
        result_age: args.result_age,
        strategy: args.strategy,
        nix_gc_age_days: args.nix_gc_age_days,
        mode: args.mode,
        now_ns: args.now_ns,
        deadline,
        processes: &LiveProcesses,
    };
    let stats =
        run_user_phase_in_process(privilege.target_name(), privilege.target_home(), &config);
    let encoded = ipc::encode_user_phase_stats_json(&stats);
    println!("{encoded}");
    0
}

fn run_test_databases_entrypoint(
    privilege: &ExecutionPrivilege,
    args: &TestDatabasesWorkerArgs,
    deadline: Instant,
) -> i32 {
    if privilege.drop_target().is_some() {
        log(&format!(
            "error: --_test-databases must not run as root targeting non-root user {:?}",
            privilege.target_name().as_str()
        ));
        return 2;
    }
    run_test_databases_phase(
        privilege,
        &args.projects_dir,
        &args.shm_dir,
        args.mode,
        deadline,
    );
    0
}

fn run_cleanup_orchestrator(
    args: &OrchestratorArgs,
    privilege: &ExecutionPrivilege,
    projects_dir: &SafeProjectsDir,
    _lock_guard: &AdvisoryLock,
    now_ns: TimestampNs,
    deadline: Instant,
) -> i32 {
    let primary_watch = if projects_dir.as_path().exists() {
        projects_dir.as_abs().clone()
    } else {
        privilege.target_home().clone()
    };
    let nix_path = AbsPath::from_absolute(Path::new("/nix")).expect("/nix is valid AbsPath");
    let watch_paths = [primary_watch, nix_path];
    let before = match worst_disk_usage(&watch_paths) {
        Ok(usage) => usage,
        Err(err) => {
            log(&format!("error: failed to inspect disk usage: {err}"));
            return 1;
        }
    };

    let (strategy, trigger) = match decide_trigger(
        &before,
        args.threshold,
        args.target_free_gib,
        args.force,
    ) {
        TriggerDecision::SkipAboveTarget { target_free_bytes } => {
            if args.verbose || args.mode.is_dry_run() {
                log(&format!(
                    "free space meets target ({} free >= {} target, {}% < {}% threshold on {}); nothing to do",
                    format_bytes(before.available_bytes),
                    format_bytes(target_free_bytes),
                    before.used_percent,
                    args.threshold,
                    before.path.display(),
                ));
            }
            return 0;
        }
        TriggerDecision::RunPressure {
            target_free_bytes,
            trigger_description,
        } => {
            let emergency = EmergencyFloor::arm(before.available_bytes, args.emergency_free_gib);
            if let EmergencyFloor::Armed { floor_free_bytes } = emergency {
                log(&format!(
                    "emergency: {} free < {} floor; active Rust target/ dirs (running lune flows, open shells, Cargo builds) are eligible as a last resort",
                    format_bytes(before.available_bytes),
                    format_bytes(floor_free_bytes),
                ));
            }
            (
                CleanupStrategy::Pressure {
                    target_free_bytes,
                    threshold: args.threshold,
                    emergency,
                },
                trigger_description,
            )
        }
        TriggerDecision::RunForced {
            trigger_description,
        } => {
            let target_age = effective_target_age(args.target_age, before.used_percent);
            if args.target_age == TargetAgePolicy::AdaptiveDefault
                && target_age == AgeDurationNs::HIGH_USAGE_TARGET
            {
                log(&format!(
                    "disk usage {}% > {HIGH_USAGE_THRESHOLD_PERCENT}%; reducing non-merged target idle threshold to 2h",
                    before.used_percent
                ));
            }
            (
                CleanupStrategy::AgeBased { target_age },
                trigger_description,
            )
        }
    };

    let mode_label = match args.mode {
        CleanupMode::DryRun => "dry-run",
        CleanupMode::Apply => "cleanup",
    };
    log(&format!(
        "starting {mode_label} ({trigger}, {} free on {})",
        format_bytes(before.available_bytes),
        before.path.display(),
    ));

    // Phase 1 (dropped to target user): unpin stale result* symlinks, delete
    // eligible Rust target/ dirs and frontend caches (largest LRU first under
    // pressure, stopping once the free-space target is reached), and prune
    // per-user Nix profile generations if still below target.
    let user_phase_config = UserPhaseConfig {
        projects_dir,
        watch_path: &before.path,
        result_age: args.result_age,
        strategy,
        nix_gc_age_days: args.nix_gc_age_days,
        mode: args.mode,
        now_ns,
        deadline,
        processes: &LiveProcesses,
    };
    let user_stats = run_user_phase(privilege, &user_phase_config);

    let user_freed_bytes = user_stats
        .targets_removed
        .freed_bytes()
        .saturating_add(user_stats.frontend_caches_removed.freed_bytes());

    let pressure_met_after_phase1 = match strategy {
        CleanupStrategy::Pressure {
            target_free_bytes,
            threshold,
            ..
        } => {
            let current = if args.mode.is_dry_run() {
                before.simulate_freed(user_freed_bytes)
            } else {
                match stat_filesystem(&before.path) {
                    Ok(usage) => usage,
                    Err(err) => {
                        log(&format!(
                            "warning: post-project statvfs failed for {}: {err}",
                            before.path.display()
                        ));
                        before.simulate_freed(user_freed_bytes)
                    }
                }
            };
            if is_free_space_target_met(&current, threshold, target_free_bytes) {
                log(&format!(
                    "free-space target reached after project cleanup ({} free >= {} target, {}% used); skipping /tmp cleanup and Nix GC",
                    format_bytes(current.available_bytes),
                    format_bytes(target_free_bytes),
                    current.used_percent,
                ));
                true
            } else {
                false
            }
        }
        CleanupStrategy::AgeBased { .. } => false,
    };

    // Phase 2a: clean stale /tmp/nix-* and /tmp/*mutants* dirs before GC.
    let owner_filter_uid = if privilege.is_root() {
        None
    } else {
        Some(privilege.target_uid())
    };
    let prior_simulated_freed_bytes = if args.mode.is_dry_run() {
        user_freed_bytes
    } else {
        0
    };
    let tmp_stats = if !pressure_met_after_phase1 {
        clean_nix_tmp_dirs(
            &args.tmp_dir,
            &before.path,
            args.tmp_age,
            args.mutants_tmp_age,
            strategy,
            args.mode,
            now_ns,
            owner_filter_uid,
            prior_simulated_freed_bytes,
            &LiveProcesses,
        )
    } else {
        TmpCleanupStats::default()
    };

    let pressure_met_after_phase2a = if pressure_met_after_phase1 {
        true
    } else {
        match strategy {
            CleanupStrategy::Pressure {
                target_free_bytes,
                threshold,
                ..
            } => {
                let cumulative_freed =
                    user_freed_bytes.saturating_add(tmp_stats.dirs_removed.freed_bytes());
                let current = if args.mode.is_dry_run() {
                    before.simulate_freed(cumulative_freed)
                } else {
                    match stat_filesystem(&before.path) {
                        Ok(usage) => usage,
                        Err(err) => {
                            log(&format!(
                                "warning: post-/tmp statvfs failed for {}: {err}",
                                before.path.display()
                            ));
                            before.simulate_freed(cumulative_freed)
                        }
                    }
                };
                if is_free_space_target_met(&current, threshold, target_free_bytes) {
                    log(&format!(
                        "free-space target reached after /tmp cleanup ({} free >= {} target, {}% used); skipping Nix GC",
                        format_bytes(current.available_bytes),
                        format_bytes(target_free_bytes),
                        current.used_percent,
                    ));
                    true
                } else {
                    false
                }
            }
            CleanupStrategy::AgeBased { .. } => false,
        }
    };

    // Phase 2b: prune system generations (when root) and collect dead store paths.
    let nix_gc_attempted = !pressure_met_after_phase2a;
    let nix_outcome = if nix_gc_attempted {
        let nix_gc_timeout =
            remaining_budget(deadline, Duration::from_secs(NIX_GC_TIMEOUT_SECONDS));
        run_nix_gc(
            args.nix_gc_age_days,
            args.mode,
            privilege.is_root(),
            nix_gc_timeout,
        )
    } else {
        NixGcOutcome::Skipped {
            errors: BoundedErrors::new(),
        }
    };

    let mut all_errors = BoundedErrors::new();
    all_errors.extend_from(&user_stats.errors);
    all_errors.extend_from(&tmp_stats.errors);
    all_errors.extend_from(nix_outcome.errors());

    log_errors(&all_errors);

    let tracked_freed_bytes = user_freed_bytes
        .saturating_add(tmp_stats.dirs_removed.freed_bytes())
        .saturating_add(nix_outcome.reclaimed().freed_bytes());

    let error_severity = if all_errors.is_empty() {
        RunErrorSeverity::None
    } else {
        let nix_gc_failed = nix_gc_attempted && !nix_outcome.errors().is_empty();
        if user_stats.has_phase_error
            && (!nix_gc_attempted || nix_gc_failed)
            && tracked_freed_bytes == 0
        {
            RunErrorSeverity::TotalFailure
        } else {
            RunErrorSeverity::PartialFailure
        }
    };

    if args.mode.is_dry_run() {
        let estimated_bytes = user_freed_bytes.saturating_add(tmp_stats.dirs_removed.freed_bytes());
        log(&format!(
            "[dry-run] summary: {} stale result link(s), {} Rust target/ dir(s) ({}), \
             {} frontend cache dir(s) ({}), {} /tmp dir(s) ({}), {} currently dead Nix store path(s); \
             skipped {} active/locked, {} recent, and {} unreadable artifact dir(s); \
             estimated non-GC reclaim: {}",
            user_stats.result_links_removed_count,
            user_stats.targets_removed.count(),
            format_bytes(user_stats.targets_removed.freed_bytes()),
            user_stats.frontend_caches_removed.count(),
            format_bytes(user_stats.frontend_caches_removed.freed_bytes()),
            tmp_stats.dirs_removed.count(),
            format_bytes(tmp_stats.dirs_removed.freed_bytes()),
            nix_outcome.dead_paths_count(),
            user_stats.targets_skipped_active_count,
            user_stats.targets_skipped_recent_count,
            user_stats.targets_skipped_unreadable_count,
            format_bytes(estimated_bytes),
        ));
        return decide_run_exit_code(error_severity);
    }

    let after = match stat_filesystem(&before.path) {
        Ok(usage) => usage,
        Err(err) => {
            log(&format!(
                "warning: post-cleanup statvfs failed for {}: {err}",
                before.path.display()
            ));
            before.clone()
        }
    };

    let net_freed_bytes = after.available_bytes.saturating_sub(before.available_bytes);
    let summary_parts = build_summary_parts(&user_stats, &nix_outcome, &tmp_stats);

    if summary_parts.is_empty() {
        log(&format!(
            "finished: nothing eligible to clean (disk still {}%, {} free)",
            after.used_percent,
            format_bytes(after.available_bytes),
        ));
    } else {
        log(&format!(
            "finished: {}% -> {}% (net freed {}, {} free); cleaned: {}",
            before.used_percent,
            after.used_percent,
            format_bytes(net_freed_bytes),
            format_bytes(after.available_bytes),
            summary_parts.join(", "),
        ));
    }

    if !args.no_notify
        && let Some(notification) =
            build_notification(&before, &after, tracked_freed_bytes, &summary_parts)
    {
        send_notification(privilege, &notification);
    }

    decide_run_exit_code(error_severity)
}

#[cfg(test)]
mod tests;
