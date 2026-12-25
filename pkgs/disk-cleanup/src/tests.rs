//! Unit tests for disk-cleanup core safety invariants, scanners, IPC, and subprocess bounds.

use std::collections::HashSet;
use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::num::{NonZeroI32, NonZeroU32, NonZeroU64, NonZeroUsize};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::cleanup::{
    NixGcOutcome, TmpCleanupCutoffs, TmpCleanupStats, TriggerDecision, UserCleanupCutoffs,
    UserPhaseConfig, apply_user_cleanup, build_notification, build_summary_parts,
    clean_nix_tmp_dirs, decide_run_exit_code, decide_trigger, effective_target_age, format_age,
    format_bytes, log_user_dry_run, parse_nix_gc_freed_line, remove_stale_tmp_dirs,
    run_user_phase_in_process, try_parse_size_to_bytes,
};
use crate::cli::{CliCommand, ParseOutcome, UserPhaseWorkerArgs, parse_args_with_user_resolver};
use crate::constants::{
    AGE_DAYS_MAX, CACHEDIR_TAG_SIGNATURE_BYTES, CLI_ARGS_MAX, ERROR_MESSAGE_BYTES_MAX, ERRORS_MAX,
    LUNE_FLOWS_MAX, NANOS_PER_SECOND, SUBPROCESS_LINE_BYTES_MAX, SUBPROCESS_OUTPUT_BYTES_MAX,
    TARGET_MTIME_DEPTH_MAX, TARGET_SKIP_MTIME_CHILDREN, TARGET_TOMBSTONE_NAME, USER_GROUPS_MAX,
    WALK_DEPTH_MAX,
};
use crate::git;
use crate::ipc::{UserPhaseStats, encode_user_phase_stats_json, parse_user_phase_stats_json};
use crate::lune::{
    FlowState, LuneFlows, LuneProtection, is_flow_badge_running, parse_lune_flow_list,
};
use crate::process::{
    CommandOptions, CommandOutcome, PrivilegeDrop, ProcessExit, StderrConfig, StdoutCapture,
    StdoutConfig, run_command_streaming,
};
use crate::scan::{
    CleanupReason, DiskUsage, ProjectScanConfig, TmpCandidate, TmpDirKind, TreeFreshness,
    compute_disk_usage, compute_target_free_bytes, default_lock_path, inspect_tmp_tree,
    is_cargo_target_dir, is_free_space_target_met, latest_artifact_mtime_ns, parse_nix_tmp_pid,
    probe_cargo_target_locks, scan_projects, scan_projects_with_flows, scan_stale_nix_tmp_dirs,
};
use crate::sys::{
    self, AdvisoryLock, CargoTargetLocks, ExecutionPrivilege, FilesystemStat, LiveProcesses,
    NonRootPasswdEntry, Occupancy, OpenedRmtreeDir, ProcessRow, ProcessSnapshot, ProcessTable,
    RmtreeError, UnsafeReason, mark_matching_targets, parse_procargs2, safe_rmtree,
    safe_rmtree_with_batch_max,
};
use crate::testdb::{parse_test_database_name, posix_cksum};
use crate::types::{
    AbsPath, AgeDurationNs, BoundedErrors, CleanupMode, CleanupStrategy, DiskPercent,
    EmergencyFloor, EntryName, MtimeCutoff, NixGcAgeDays, NonRootAbsPath, RemovedBatch,
    RunErrorSeverity, SafeProjectsDir, TargetAgePolicy, TargetFreeGib, ThresholdPercent,
    TimestampNs, UserName, finite_non_negative_seconds_to_ns,
};

const DEFAULT_AGE_STRATEGY: CleanupStrategy = CleanupStrategy::AgeBased {
    target_age: AgeDurationNs::DEFAULT_TARGET,
};

/// One process of a `FakeProcesses`.
#[derive(Debug)]
struct FakeProcess {
    row: ProcessRow,
    cwd: PathBuf,
    open_file: Option<PathBuf>,
}

/// The only processes a test's cleanup sees, whatever runs on the machine that tests it.
#[derive(Debug)]
struct FakeProcesses(Vec<FakeProcess>);

const NO_PROCESSES: FakeProcesses = FakeProcesses(Vec::new());

impl FakeProcesses {
    /// Add a process running `command` in `cwd`, started by the PID `parent_pid`.
    fn with(mut self, pid: u32, parent_pid: u32, command: &str, cwd: &Path) -> Self {
        self.0.push(FakeProcess {
            row: process_row(pid, parent_pid, command),
            cwd: cwd.to_path_buf(),
            open_file: None,
        });
        self
    }

    /// Have the process added last hold `path` open.
    fn holding(mut self, path: &Path) -> Self {
        self.0.last_mut().expect("a process to hold it").open_file = Some(path.to_path_buf());
        self
    }
}

impl ProcessTable for FakeProcesses {
    fn snapshot(&self, targets: &[PathBuf]) -> io::Result<ProcessSnapshot> {
        let mut snapshot = ProcessSnapshot::default();
        for process in &self.0 {
            let mut indices = HashSet::new();
            mark_matching_targets(&process.cwd, targets, &mut indices);
            snapshot.cwds.insert(process.row.pid, indices);
            if let Some(path) = &process.open_file {
                mark_matching_targets(path, targets, &mut snapshot.open);
            }
            snapshot.processes.push(process.row.clone());
        }
        Ok(snapshot)
    }
}

/// A machine whose processes can't be inspected, as when `lsof` times out.
#[derive(Debug)]
struct UnreadableProcesses;

impl ProcessTable for UnreadableProcesses {
    fn snapshot(&self, _targets: &[PathBuf]) -> io::Result<ProcessSnapshot> {
        Err(io::Error::other("processes unreadable"))
    }
}

/// A process whose arguments are the words of `command`.
fn process_row(pid: u32, parent_pid: u32, command: &str) -> ProcessRow {
    ProcessRow {
        pid,
        parent_pid,
        argv: command.split_whitespace().map(str::to_owned).collect(),
    }
}

static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestFixture {
    root: NonRootAbsPath,
    now_ns: TimestampNs,
}

impl TestFixture {
    fn new(name: &str) -> Self {
        let id = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir_name = format!("disk-cleanup-test-{}-{}-{id}", std::process::id(), name);
        let raw_path = std::env::temp_dir().join(dir_name);
        fs::create_dir_all(&raw_path).expect("create test fixture dir");
        let canon = fs::canonicalize(&raw_path).expect("canonicalize test fixture dir");
        let root = NonRootAbsPath::from_absolute(&canon).expect("fixture root is NonRootAbsPath");
        Self {
            root,
            now_ns: TimestampNs::now(),
        }
    }

    fn projects_dir(&self) -> SafeProjectsDir {
        let path = self
            .root
            .as_abs()
            .join_relative(Path::new("Projects"))
            .expect("join Projects");
        SafeProjectsDir::try_from_abs(path).expect("valid SafeProjectsDir")
    }

    fn make_cargo_project(
        &self,
        rel_path: &str,
        age_hours: f64,
        marker: Option<&str>,
        with_cargo_toml: bool,
    ) -> NonRootAbsPath {
        let project = self.root.as_path().join("Projects").join(rel_path);
        let target_raw = project.join("target");
        fs::create_dir_all(target_raw.join("debug").join("deps"))
            .expect("create cargo target tree");
        if with_cargo_toml {
            fs::write(project.join("Cargo.toml"), "[package]\nname = \"demo\"\n")
                .expect("write Cargo.toml");
        }
        if let Some(marker_name) = marker {
            if marker_name == "CACHEDIR.TAG" {
                let mut content = CACHEDIR_TAG_SIGNATURE_BYTES.to_vec();
                content.push(b'\n');
                fs::write(target_raw.join("CACHEDIR.TAG"), content).expect("write CACHEDIR.TAG");
            } else if !marker_name.is_empty() {
                fs::write(target_raw.join(marker_name), "").expect("write cargo marker");
            }
        }
        fs::write(
            target_raw.join("debug").join("deps").join("artifact.rlib"),
            vec![b'x'; 8192],
        )
        .expect("write artifact");
        // Cargo locks each build directory (`target/<profile>/`), never `target/` itself.
        fs::write(target_raw.join("debug").join(".cargo-lock"), "").expect("write .cargo-lock");

        let delta_ns = i128::try_from(finite_non_negative_seconds_to_ns(age_hours * 3600.0))
            .expect("delta fits i128");
        let mtime_ns = self.now_ns.as_i128() - delta_ns;
        set_tree_mtime_ns(&target_raw, mtime_ns);
        NonRootAbsPath::from_absolute(&target_raw).expect("target path is NonRootAbsPath")
    }
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        if self.root.as_path().exists() {
            restore_tree_permissions(self.root.as_path());
            let _ = safe_rmtree(&self.root);
        }
    }
}

fn tester_user() -> UserName {
    UserName::try_new("tester".to_string()).expect("valid test user")
}

fn set_mtime_ns(path: &Path, mtime_ns: i128) {
    let secs = i64::try_from(mtime_ns.div_euclid(NANOS_PER_SECOND)).expect("mtime secs fit i64");
    let nsec = i64::try_from(mtime_ns.rem_euclid(NANOS_PER_SECOND)).expect("mtime nsec fit i64");
    let ts = libc::timespec {
        tv_sec: libc::time_t::try_from(secs).expect("tv_sec fits time_t"),
        tv_nsec: libc::c_long::try_from(nsec).expect("tv_nsec fits c_long"),
    };
    let times = [ts, ts];
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("path has no NUL");
    // SAFETY: `c_path` is NUL-terminated and `times` holds 2 valid `timespec` structs.
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    assert_eq!(
        rc,
        0,
        "utimensat failed on {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

fn set_tree_mtime_ns(root: &Path, mtime_ns: i128) {
    // Collect entries iteratively and apply mtime bottom-up so parent dirs keep `mtime_ns`.
    let mut visited = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        visited.push(dir.clone());
        if let Ok(read_dir) = fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                let p = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if meta.file_type().is_dir() {
                        stack.push(p);
                    } else {
                        visited.push(p);
                    }
                }
            }
        }
    }
    for path in visited.into_iter().rev() {
        set_mtime_ns(&path, mtime_ns);
    }
}

fn restore_tree_permissions(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        if let Ok(read_dir) = fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                let p = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if meta.file_type().is_dir() {
                        stack.push(p);
                    } else if !meta.file_type().is_symlink() {
                        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o644));
                    }
                }
            }
        }
    }
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod failed");
}

fn os_args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

#[test]
fn stale_nix_result_symlink_safety() {
    let fx = TestFixture::new("result-symlinks");
    let projects = fx.projects_dir();
    let proj = projects.as_path().join("demo");
    fs::create_dir_all(&proj).expect("mkdir proj");

    // 1. Old Nix result symlinks (even if dangling -> /nix/store/...) => remove.
    let old_result = proj.join("result");
    symlink("/nix/store/aaaa-demo", &old_result).expect("symlink old_result");
    set_mtime_ns(
        &old_result,
        fx.now_ns.as_i128() - 10 * 86_400 * NANOS_PER_SECOND,
    );

    let old_result_named = proj.join("result-fmt");
    symlink("/nix/store/bbbb-fmt", &old_result_named).expect("symlink old_result_named");
    set_mtime_ns(
        &old_result_named,
        fx.now_ns.as_i128() - 8 * 86_400 * NANOS_PER_SECOND,
    );

    // 2. Fresh Nix result symlink => MUST NOT remove.
    let fake_store_target = fx.root.as_path().join("fake-store-item");
    fs::write(&fake_store_target, "store").expect("write fake target");
    set_mtime_ns(&fake_store_target, NANOS_PER_SECOND);
    let fresh_result = proj.join("result-fresh");
    symlink("/nix/store/cccc-fresh", &fresh_result).expect("symlink fresh");
    set_mtime_ns(
        &fresh_result,
        fx.now_ns.as_i128() - 2 * 86_400 * NANOS_PER_SECOND,
    );

    // 3. Old symlink pointing OUTSIDE /nix/store/ (including bare /nix/store and /nix/store/) => MUST NOT remove.
    let non_nix_result = proj.join("result-local");
    symlink(&fake_store_target, &non_nix_result).expect("symlink non_nix");
    set_mtime_ns(
        &non_nix_result,
        fx.now_ns.as_i128() - 30 * 86_400 * NANOS_PER_SECOND,
    );

    let bare_store_result = proj.join("result-bare");
    symlink("/nix/store", &bare_store_result).expect("symlink bare store");
    set_mtime_ns(
        &bare_store_result,
        fx.now_ns.as_i128() - 30 * 86_400 * NANOS_PER_SECOND,
    );

    let trailing_slash_store = proj.join("result-slash");
    symlink("/nix/store/", &trailing_slash_store).expect("symlink bare store slash");
    set_mtime_ns(
        &trailing_slash_store,
        fx.now_ns.as_i128() - 30 * 86_400 * NANOS_PER_SECOND,
    );

    // 4. Old regular file named `result` => MUST NOT remove.
    let regular_dir = projects.as_path().join("other");
    fs::create_dir_all(&regular_dir).expect("mkdir other");
    let regular_result = regular_dir.join("result");
    fs::write(&regular_result, "important").expect("write regular result");
    set_mtime_ns(
        &regular_result,
        fx.now_ns.as_i128() - 30 * 86_400 * NANOS_PER_SECOND,
    );

    let config = UserPhaseConfig {
        projects_dir: &projects,
        watch_path: projects.as_abs(),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::Apply,
        now_ns: fx.now_ns,
        deadline: Instant::now() + Duration::from_secs(60),
        processes: &NO_PROCESSES,
    };
    let stats = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);

    assert_eq!(stats.result_links_removed_count, 2);
    assert!(fs::symlink_metadata(&old_result).is_err());
    assert!(fs::symlink_metadata(&old_result_named).is_err());
    assert!(fs::symlink_metadata(&fresh_result).is_ok());
    assert!(fs::symlink_metadata(&non_nix_result).is_ok());
    assert!(fs::symlink_metadata(&bare_store_result).is_ok());
    assert!(fs::symlink_metadata(&trailing_slash_store).is_ok());
    assert!(regular_result.is_file());
}

#[test]
fn rust_target_cleanup_order_recency_and_markers() {
    let fx = TestFixture::new("rust-targets");
    let projects = fx.projects_dir();

    let older = fx.make_cargo_project("repo-old", 96.0, Some("CACHEDIR.TAG"), true);
    let middle = fx.make_cargo_project("repo-mid", 48.0, Some(".rustc_info.json"), true);
    let recent = fx.make_cargo_project("repo-recent", 2.0, Some("CACHEDIR.TAG"), true);
    let no_toml = fx.make_cargo_project("not-rust", 96.0, Some("CACHEDIR.TAG"), false);
    let no_marker = fx.make_cargo_project("src-target", 96.0, None, true);

    // Symlink named `target` inside a Cargo project must never be followed/removed.
    let symlink_proj = projects.as_path().join("repo-symlink");
    fs::create_dir_all(&symlink_proj).expect("mkdir symlink_proj");
    fs::write(symlink_proj.join("Cargo.toml"), "[package]\n").expect("write Cargo.toml");
    let real_outside = fx.root.as_path().join("outside-keep");
    fs::create_dir_all(&real_outside).expect("mkdir real_outside");
    symlink(&real_outside, symlink_proj.join("target")).expect("symlink target");

    let scan = scan_projects(
        &projects,
        &ProjectScanConfig {
            now_ns: fx.now_ns,
            result_age: AgeDurationNs::DEFAULT_RESULT,
            strategy: DEFAULT_AGE_STRATEGY,
        },
        &NO_PROCESSES,
    );
    let candidate_paths: Vec<NonRootAbsPath> = scan
        .target_candidates
        .iter()
        .map(|c| c.path.clone())
        .collect();
    // Oldest first!
    assert_eq!(candidate_paths, vec![older.clone(), middle.clone()]);
    assert_eq!(scan.targets_skipped_recent_count, 1);

    let config = UserPhaseConfig {
        projects_dir: &projects,
        watch_path: projects.as_abs(),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::Apply,
        now_ns: fx.now_ns,
        deadline: Instant::now() + Duration::from_secs(60),
        processes: &NO_PROCESSES,
    };
    let stats = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);
    assert_eq!(stats.targets_removed.count(), 2);
    assert!(!older.as_path().exists());
    assert!(!middle.as_path().exists());
    assert!(recent.as_path().exists());
    assert!(no_toml.as_path().exists());
    assert!(no_marker.as_path().exists());
    assert!(real_outside.exists());
    assert!(
        fs::symlink_metadata(symlink_proj.join("target"))
            .expect("symlink remains")
            .file_type()
            .is_symlink()
    );
}

#[test]
fn rust_target_holds_and_skips_active_cargo_lock() {
    let fx = TestFixture::new("cargo-lock");
    let projects = fx.projects_dir();
    let locked_target = fx.make_cargo_project("repo-building", 72.0, Some("CACHEDIR.TAG"), true);
    // Cargo locks every build directory: `target/debug/.cargo-lock` (from the fixture) and,
    // for a cross build, `target/<triple>/<profile>/`.
    let debug_lock_path = locked_target
        .join_relative(Path::new("debug/.cargo-lock"))
        .expect("debug lock path");
    let cross_dir = locked_target
        .as_path()
        .join("x86_64-unknown-linux-gnu")
        .join("release");
    fs::create_dir_all(&cross_dir).expect("mkdir cross profile");
    let lock_path = locked_target
        .join_relative(Path::new(
            "x86_64-unknown-linux-gnu/release/.cargo-build-lock",
        ))
        .expect("cross lock path");
    fs::write(lock_path.as_path(), "").expect("write .cargo-build-lock");
    set_tree_mtime_ns(
        locked_target.as_path(),
        fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND,
    );

    // A build in the cross profile holds only its own lock; the debug lock is free.
    let guard = AdvisoryLock::try_acquire(&lock_path)
        .expect("acquire flock")
        .expect("lock should succeed");
    assert!(matches!(
        probe_cargo_target_locks(&locked_target),
        CargoTargetLocks::Locked
    ));
    assert!(
        AdvisoryLock::try_acquire(&debug_lock_path)
            .expect("contend debug lock")
            .is_some(),
        "a failed probe must release the locks it already took"
    );

    let config = UserPhaseConfig {
        projects_dir: &projects,
        watch_path: projects.as_abs(),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::Apply,
        now_ns: fx.now_ns,
        deadline: Instant::now() + Duration::from_secs(60),
        processes: &NO_PROCESSES,
    };
    let stats = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);
    assert_eq!(stats.targets_removed, RemovedBatch::None);
    assert_eq!(stats.targets_skipped_active_count, 1);
    assert!(locked_target.as_path().exists());

    drop(guard);

    // Acquiring via `probe_cargo_target_locks` keeps every lock held until dropped.
    let held = match probe_cargo_target_locks(&locked_target) {
        CargoTargetLocks::Held(locks) => locks,
        other => panic!("expected Held, got {other:?}"),
    };
    assert_eq!(held.len(), 2);
    for path in [&lock_path, &debug_lock_path] {
        assert!(
            AdvisoryLock::try_acquire(path)
                .expect("contend lock")
                .is_none(),
            "HeldCargoLocks must keep {} locked until dropped",
            path.display()
        );
    }
    drop(held);

    // Now that every lock is free, cleanup holds them, renames `target/` to a tombstone,
    // and deletes the tombstone.
    let stats_after = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);
    assert_eq!(stats_after.targets_removed.count(), 1);
    assert!(stats_after.errors.is_empty(), "{:?}", stats_after.errors);
    assert!(!locked_target.as_path().exists());
    assert!(
        !locked_target
            .parent()
            .as_path()
            .join(TARGET_TOMBSTONE_NAME)
            .exists()
    );
}

#[test]
fn tmp_nix_cleanup_handles_readonly_age_and_active_pid() {
    let fx = TestFixture::new("tmp-nix");
    let tmp_dir = fx
        .root
        .join_relative(Path::new("fake-tmp"))
        .expect("fake-tmp path");
    fs::create_dir_all(tmp_dir.as_path()).expect("mkdir fake-tmp");
    let old_mtime_ns = fx.now_ns.as_i128() - 48 * 3600 * NANOS_PER_SECOND;

    // 1. Stale nix-shell dir with read-only nested dir & file => remove.
    let stale_shell = tmp_dir.as_path().join("nix-shell.abc123");
    let nested = stale_shell.join("sub");
    fs::create_dir_all(&nested).expect("mkdir nested");
    let ro_file = nested.join("readonly.txt");
    fs::write(&ro_file, "store copy").expect("write ro_file");
    set_mtime_ns(&ro_file, old_mtime_ns);
    set_mtime_ns(&nested, old_mtime_ns);
    set_mtime_ns(&stale_shell, old_mtime_ns);
    chmod(&ro_file, 0o444);
    chmod(&nested, 0o555);

    // 2. Old top-level dir whose child was touched 1h ago => MUST NOT remove.
    let active_build = tmp_dir.as_path().join("nix-build-demo.drv-0");
    fs::create_dir_all(&active_build).expect("mkdir active_build");
    let recent_file = active_build.join("progress.log");
    fs::write(&recent_file, "building").expect("write progress.log");
    set_mtime_ns(&active_build, old_mtime_ns);
    set_mtime_ns(&recent_file, fx.now_ns.as_i128() - 3600 * NANOS_PER_SECOND);

    // 3. Old nix-develop and nix-shell-<pid> dirs belonging to our own live PID => MUST NOT remove.
    let live_develop = tmp_dir
        .as_path()
        .join(format!("nix-develop-{}-999999", std::process::id()));
    fs::create_dir_all(&live_develop).expect("mkdir live_develop");
    set_mtime_ns(&live_develop, old_mtime_ns);

    let live_shell = tmp_dir
        .as_path()
        .join(format!("nix-shell-{}-0", std::process::id()));
    fs::create_dir_all(&live_shell).expect("mkdir live_shell");
    set_mtime_ns(&live_shell, old_mtime_ns);

    // 4. Old non-nix dir => MUST NOT remove.
    let unrelated = tmp_dir.as_path().join("claude-other");
    fs::create_dir_all(&unrelated).expect("mkdir unrelated");
    set_mtime_ns(&unrelated, old_mtime_ns);

    // 5. Symlink named nix-shell.link => MUST NOT remove.
    let symlink_entry = tmp_dir.as_path().join("nix-shell.link");
    symlink(&unrelated, &symlink_entry).expect("symlink nix-shell.link");
    set_mtime_ns(&symlink_entry, old_mtime_ns);

    let stats = clean_nix_tmp_dirs(
        &tmp_dir,
        tmp_dir.as_abs(),
        AgeDurationNs::DEFAULT_TMP,
        AgeDurationNs::DEFAULT_MUTANTS_TMP,
        DEFAULT_AGE_STRATEGY,
        CleanupMode::Apply,
        fx.now_ns,
        None,
        0,
        &NO_PROCESSES,
    );
    assert_eq!(stats.dirs_removed.count(), 1);
    assert_eq!(stats.dirs_skipped_active_count, 2);
    assert_eq!(stats.dirs_skipped_recent_count, 1);
    assert_eq!(stats.dirs_skipped_unreadable_count, 0);
    assert!(!stale_shell.exists());
    assert!(active_build.exists());
    assert!(live_develop.exists());
    assert!(live_shell.exists());
    assert!(unrelated.exists());
    assert!(
        fs::symlink_metadata(&symlink_entry)
            .expect("symlink kept")
            .file_type()
            .is_symlink()
    );

    assert_eq!(
        parse_nix_tmp_pid(&EntryName::try_from_bytes(b"nix-develop-12345-abc").expect("name")),
        NonZeroU32::new(12345)
    );
    assert_eq!(
        parse_nix_tmp_pid(&EntryName::try_from_bytes(b"nix-shell-12345-0").expect("name")),
        NonZeroU32::new(12345)
    );
    assert_eq!(
        parse_nix_tmp_pid(&EntryName::try_from_bytes(b"nix-develop-0-abc").expect("name")),
        None
    );
    assert_eq!(
        parse_nix_tmp_pid(&EntryName::try_from_bytes(b"nix-develop-notapid-abc").expect("name")),
        None
    );
    assert_eq!(
        parse_nix_tmp_pid(&EntryName::try_from_bytes(b"nix-shell.123").expect("name")),
        None
    );
}

#[test]
fn dry_run_preserves_everything() {
    let fx = TestFixture::new("dry-run");
    let projects = fx.projects_dir();
    let target = fx.make_cargo_project("dry-run-app", 72.0, Some("CACHEDIR.TAG"), true);
    let result_link = target.parent().as_path().join("result");
    symlink("/nix/store/dddd-demo", &result_link).expect("symlink result");
    set_mtime_ns(
        &result_link,
        fx.now_ns.as_i128() - 10 * 86_400 * NANOS_PER_SECOND,
    );

    let config = UserPhaseConfig {
        projects_dir: &projects,
        watch_path: projects.as_abs(),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::DryRun,
        now_ns: fx.now_ns,
        deadline: Instant::now() + Duration::from_secs(60),
        processes: &NO_PROCESSES,
    };
    let stats = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);
    assert_eq!(stats.mode, CleanupMode::DryRun);
    assert_eq!(stats.result_links_removed_count, 1);
    assert_eq!(stats.targets_removed.count(), 1);
    assert!(target.as_path().exists());
    assert!(
        fs::symlink_metadata(&result_link)
            .expect("result link preserved")
            .file_type()
            .is_symlink()
    );
}

#[test]
fn skips_hidden_and_unreadable_directories() {
    let fx = TestFixture::new("hidden-unreadable");
    let projects = fx.projects_dir();
    let hidden_dir = projects.as_path().join("repo").join(".volumes");
    fs::create_dir_all(&hidden_dir).expect("mkdir .volumes");
    let hidden_result = hidden_dir.join("result");
    symlink("/nix/store/eeee-hidden", &hidden_result).expect("symlink hidden");
    set_mtime_ns(
        &hidden_result,
        fx.now_ns.as_i128() - 30 * 86_400 * NANOS_PER_SECOND,
    );

    let unreadable = projects.as_path().join("repo").join("locked-data");
    fs::create_dir_all(&unreadable).expect("mkdir locked-data");
    chmod(&unreadable, 0o000);

    let config = UserPhaseConfig {
        projects_dir: &projects,
        watch_path: projects.as_abs(),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::Apply,
        now_ns: fx.now_ns,
        deadline: Instant::now() + Duration::from_secs(60),
        processes: &NO_PROCESSES,
    };
    let stats = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);
    assert_eq!(stats.result_links_removed_count, 0);
    assert!(stats.errors.is_empty());
    assert!(fs::symlink_metadata(&hidden_result).is_ok());
}

#[test]
fn safe_rmtree_refuses_symlinks_forbidden_paths_preserves_parent_perms_and_batches() {
    let fx = TestFixture::new("safe-rmtree");
    let outside = fx.root.as_path().join("keep-outside");
    fs::create_dir_all(&outside).expect("mkdir outside");
    let sentinel = outside.join("precious.txt");
    fs::write(&sentinel, "keep").expect("write sentinel");

    // Forbidden system path returns Err(UnsafePath) instead of panicking.
    let tmp_system_path = NonRootAbsPath::from_absolute(Path::new("/tmp")).expect("/tmp");
    assert!(matches!(
        safe_rmtree(&tmp_system_path),
        Err(RmtreeError::UnsafePath(UnsafeReason::SystemPath(_)))
    ));

    let link_path = fx
        .root
        .join_relative(Path::new("sneaky-link"))
        .expect("link path");
    symlink(&outside, link_path.as_path()).expect("symlink sneaky-link");
    assert!(matches!(
        safe_rmtree(&link_path),
        Err(RmtreeError::UnsafePath(
            UnsafeReason::NotDirectoryOrSymlink(_)
        ))
    ));
    assert!(sentinel.exists());

    let regular_file = fx
        .root
        .join_relative(Path::new("not-a-dir"))
        .expect("file path");
    fs::write(regular_file.as_path(), "file").expect("write regular_file");
    assert!(matches!(
        safe_rmtree(&regular_file),
        Err(RmtreeError::UnsafePath(
            UnsafeReason::NotDirectoryOrSymlink(_)
        ))
    ));
    assert!(regular_file.as_path().exists());

    // Multi-batch deletion + read-only nested files must never chmod parent.
    let parent = fx.root.as_path().join("parent-box");
    fs::create_dir_all(&parent).expect("mkdir parent");
    chmod(&parent, 0o750);
    let parent_mode_before = fs::symlink_metadata(&parent)
        .expect("lstat parent")
        .permissions()
        .mode()
        & 0o7777;

    let victim = NonRootAbsPath::from_absolute(&parent.join("victim")).expect("victim path");
    let nested = victim.as_path().join("a").join("b");
    fs::create_dir_all(&nested).expect("mkdir nested");
    for index in 0..10 {
        let file_path = victim.as_path().join(format!("f{index}.txt"));
        fs::write(&file_path, "data").expect("write victim file");
        chmod(&file_path, 0o444);
    }
    let leaf = nested.join("leaf.txt");
    fs::write(&leaf, "leaf").expect("write leaf");
    chmod(&leaf, 0o444);
    chmod(&nested, 0o555);
    chmod(&victim.as_path().join("a"), 0o555);

    safe_rmtree_with_batch_max(&victim, 3).expect("safe_rmtree_with_batch_max");

    assert!(!victim.as_path().exists());
    let parent_mode_after = fs::symlink_metadata(&parent)
        .expect("lstat parent after")
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(parent_mode_after, parent_mode_before);
}

#[test]
fn safe_rmtree_unsafe_path_error_is_recorded_without_aborting_phase() {
    let fx = TestFixture::new("rmtree-race");
    let tmp_dir = fx
        .root
        .join_relative(Path::new("race-tmp"))
        .expect("race-tmp");
    fs::create_dir_all(tmp_dir.as_path()).expect("mkdir race-tmp");

    let outside = fx.root.as_path().join("outside-target");
    fs::create_dir_all(&outside).expect("mkdir outside");
    // Simulate a TOCTOU swap: first entry became a symlink before deletion.
    let first_swapped = tmp_dir
        .join_relative(Path::new("nix-shell.first"))
        .expect("first");
    symlink(&outside, first_swapped.as_path()).expect("symlink swapped");
    let second_real = tmp_dir
        .join_relative(Path::new("nix-shell.second"))
        .expect("second");
    fs::create_dir_all(second_real.as_path()).expect("mkdir second");

    let mut stats = TmpCleanupStats::default();
    let future_now =
        TimestampNs::try_new(fx.now_ns.as_i128() + NANOS_PER_SECOND).expect("future_now");
    let zero_age = AgeDurationNs::try_from_ns(0).expect("zero age");
    let cutoffs = TmpCleanupCutoffs::new(future_now, zero_age, zero_age, false);
    remove_stale_tmp_dirs(
        &tmp_dir,
        tmp_dir.as_abs(),
        &[
            TmpCandidate {
                path: first_swapped.clone(),
                size_bytes: 4096,
                mtime_latest_ns: fx.now_ns.as_i128(),
                kind: TmpDirKind::Nix,
            },
            TmpCandidate {
                path: second_real.clone(),
                size_bytes: 4096,
                mtime_latest_ns: fx.now_ns.as_i128(),
                kind: TmpDirKind::Nix,
            },
        ],
        DEFAULT_AGE_STRATEGY,
        CleanupMode::Apply,
        cutoffs,
        future_now,
        None,
        0,
        &NO_PROCESSES,
        &mut stats,
    );

    assert_eq!(stats.dirs_removed.count(), 1);
    assert_eq!(stats.errors.len(), 1);
    assert!(
        stats
            .errors
            .iter()
            .next()
            .is_some_and(|e| e.as_str().contains("non-directory or symlink"))
    );
    assert!(fs::symlink_metadata(first_swapped.as_path()).is_ok());
    assert!(outside.exists());
    assert!(!second_real.as_path().exists());
}

#[test]
fn parse_args_rejects_invalid_bounds_cross_role_flags_and_system_roots() {
    let max_days_plus_one = format!("{}", AGE_DAYS_MAX + 1);
    let invalid_invocations: Vec<Vec<&str>> = vec![
        vec!["--user", "tester", "--target-age-hours", "nan"],
        vec!["--user", "tester", "--result-age-days", "inf"],
        vec!["--user", "tester", "--tmp-age-hours", "-inf"],
        vec!["--user", "tester", "--tmp-age-hours", "-1"],
        vec!["--user", "tester", "--nix-gc-age-days", "0"],
        vec!["--user", "tester", "--nix-gc-age-days", &max_days_plus_one],
        vec!["--user", "tester", "--threshold", "0"],
        vec!["--user", "tester", "--threshold", "101"],
        vec!["--user", "tester", "--projects-dir", "/"],
        vec!["--user", "tester", "--tmp-dir", "/"],
        vec!["--user", "../root"],
        vec!["--user", "foo/bar"],
        // Worker-only internal flags rejected in Orchestrator mode.
        vec!["--user", "tester", "--_now-ns", "1764322500123456789"],
        vec!["--user", "tester", "--_result-age-ns", "1000"],
        // Invalid `--_now-ns` values in worker mode.
        vec![
            "--_user-phase",
            "--user",
            "tester",
            "--projects-dir",
            "/tmp/p",
            "--_now-ns",
            "0",
        ],
        vec![
            "--_user-phase",
            "--user",
            "tester",
            "--projects-dir",
            "/tmp/p",
            "--_now-ns",
            "-1",
        ],
        vec![
            "--_user-phase",
            "--user",
            "tester",
            "--projects-dir",
            "/tmp/p",
            "--_now-ns",
            "nan",
        ],
        // Worker mode requires `--projects-dir` and `--_now-ns`.
        vec![
            "--_user-phase",
            "--user",
            "tester",
            "--_now-ns",
            "1764322500123456789",
        ],
        vec![
            "--_user-phase",
            "--user",
            "tester",
            "--projects-dir",
            "/tmp/p",
        ],
        // Orchestrator-only flags rejected in Worker mode (in either flag order).
        vec![
            "--_user-phase",
            "--user",
            "tester",
            "--projects-dir",
            "/tmp/p",
            "--_now-ns",
            "100",
            "--force",
        ],
        vec![
            "--threshold",
            "90",
            "--_user-phase",
            "--user",
            "tester",
            "--projects-dir",
            "/tmp/p",
            "--_now-ns",
            "100",
        ],
        vec![
            "--_user-phase",
            "--user",
            "tester",
            "--projects-dir",
            "/tmp/p",
            "--_now-ns",
            "100",
            "--lock-file",
            "/tmp/x",
        ],
    ];

    for argv in invalid_invocations {
        let outcome = parse_args_with_user_resolver(&os_args(&argv), || Ok(tester_user()));
        assert!(
            matches!(outcome, ParseOutcome::Error(_)),
            "expected error for argv={argv:?}, got {outcome:?}"
        );
    }

    // Excessive argument counts are rejected by CLI_ARGS_MAX.
    let too_many_args: Vec<OsString> = vec![OsString::from("--force"); CLI_ARGS_MAX + 1];
    assert!(matches!(
        parse_args_with_user_resolver(&too_many_args, || Ok(tester_user())),
        ParseOutcome::Error(_)
    ));

    // Explicit `--user` must not require current UID passwd lookup to succeed.
    let orch = parse_args_with_user_resolver(
        &os_args(&["--user=tester", "--force", "--threshold", "90"]),
        || Err("missing uid".to_string()),
    );
    match orch {
        ParseOutcome::Parsed(CliCommand::Orchestrator(args)) => {
            assert_eq!(args.user.as_str(), "tester");
            assert!(args.force);
            assert_eq!(args.threshold.get(), 90);
        }
        other => panic!("expected Parsed(Orchestrator), got {other:?}"),
    }

    // Worker mode preserves exact nanosecond `TimestampNs` and `AgeDurationNs`.
    let worker = parse_args_with_user_resolver(
        &os_args(&[
            "--_user-phase",
            "--user=tester",
            "--projects-dir",
            "/tmp/test-projects",
            "--_now-ns",
            "1764322500123456789",
            "--_result-age-ns",
            "86400000000000",
        ]),
        || Err("missing uid".to_string()),
    );
    match worker {
        ParseOutcome::Parsed(CliCommand::UserPhaseWorker(args)) => {
            assert_eq!(args.user.as_str(), "tester");
            assert_eq!(args.now_ns.as_i128(), 1_764_322_500_123_456_789);
            assert_eq!(args.result_age.as_ns(), 86_400_000_000_000);
        }
        other => panic!("expected Parsed(UserPhaseWorker), got {other:?}"),
    }
}

#[test]
fn fail_closed_on_flock_and_mtime_errors_with_distinct_outcomes() {
    let fx = TestFixture::new("fail-closed");
    let projects = fx.projects_dir();
    let target = fx.make_cargo_project("repo-err", 72.0, Some("CACHEDIR.TAG"), true);

    // Symlink `.cargo-lock` must fail closed AND report `SymlinkOrUnreadable` (not silent `Locked`).
    let lock_path = target.as_path().join("debug").join(".cargo-lock");
    fs::remove_file(&lock_path).expect("remove lock file");
    symlink("/etc/passwd", &lock_path).expect("symlink .cargo-lock");
    assert!(matches!(
        probe_cargo_target_locks(&target),
        CargoTargetLocks::SymlinkOrUnreadable(_)
    ));
    fs::remove_file(&lock_path).expect("remove symlink");
    fs::write(&lock_path, "").expect("restore regular .cargo-lock");
    set_mtime_ns(
        &lock_path,
        fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND,
    );
    set_mtime_ns(
        target.as_path(),
        fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND,
    );

    if sys::effective_uid() != 0 {
        // Unreadable `.cargo-lock` must fail closed as `SymlinkOrUnreadable`.
        chmod(&lock_path, 0o000);
        assert!(matches!(
            probe_cargo_target_locks(&target),
            CargoTargetLocks::SymlinkOrUnreadable(_)
        ));
        chmod(&lock_path, 0o644);
        set_mtime_ns(
            &lock_path,
            fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND,
        );
        set_mtime_ns(
            target.as_path(),
            fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND,
        );

        // Unreadable inner subdirectory inside target/ must fail closed as `Unreadable`
        // and count under `targets_skipped_unreadable_count` (NOT `recent`). It sits below
        // the levels probed for Cargo locks, so only the mtime walk reaches it.
        let locked_subdir = target
            .as_path()
            .join("debug")
            .join("build")
            .join("unreadable-sub");
        fs::create_dir_all(&locked_subdir).expect("mkdir unreadable-sub");
        for dir in [
            locked_subdir.clone(),
            target.as_path().join("debug").join("build"),
            target.as_path().join("debug"),
        ] {
            set_mtime_ns(&dir, fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND);
        }
        chmod(&locked_subdir, 0o000);

        assert!(matches!(
            latest_artifact_mtime_ns(
                &target,
                MtimeCutoff::AtMost(fx.now_ns.as_i128()),
                TARGET_MTIME_DEPTH_MAX,
                TARGET_SKIP_MTIME_CHILDREN,
            ),
            TreeFreshness::Unreadable(_)
        ));
        let scan = scan_projects(
            &projects,
            &ProjectScanConfig {
                now_ns: fx.now_ns,
                result_age: AgeDurationNs::DEFAULT_RESULT,
                strategy: CleanupStrategy::AgeBased {
                    target_age: AgeDurationNs::try_from_ns(0).expect("0ns"),
                },
            },
            &NO_PROCESSES,
        );
        assert!(scan.target_candidates.is_empty());
        assert_eq!(scan.targets_skipped_recent_count, 0);
        assert_eq!(scan.targets_skipped_unreadable_count, 1);

        // Same distinct `Unreadable` behavior for unreadable subdirectory inside `/tmp/nix-*`.
        let tmp_dir = fx
            .root
            .join_relative(Path::new("tmp-unreadable"))
            .expect("tmp-unreadable");
        let stale = tmp_dir
            .join_relative(Path::new("nix-shell.unreadable"))
            .expect("stale");
        let inner = stale.as_path().join("blocked");
        fs::create_dir_all(&inner).expect("mkdir inner");
        let old_mtime_ns = fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND;
        set_mtime_ns(&inner, old_mtime_ns);
        set_mtime_ns(stale.as_path(), old_mtime_ns);
        chmod(&inner, 0o000);

        assert!(matches!(
            inspect_tmp_tree(
                &stale,
                MtimeCutoff::AtMost(fx.now_ns.as_i128() - 24 * 3600 * NANOS_PER_SECOND)
            ),
            TreeFreshness::Unreadable(_)
        ));
        let tmp_scan = scan_stale_nix_tmp_dirs(
            &tmp_dir,
            AgeDurationNs::DEFAULT_TMP,
            AgeDurationNs::DEFAULT_MUTANTS_TMP,
            false,
            fx.now_ns,
            None,
            &NO_PROCESSES,
        );
        assert!(tmp_scan.stale_dirs.is_empty());
        assert_eq!(tmp_scan.dirs_skipped_recent_count, 0);
        assert_eq!(tmp_scan.dirs_skipped_unreadable_count, 1);
    }
}

#[test]
fn pocpou_skips_target_result_symlink_and_tmp_dir_modified_between_scan_and_delete() {
    let fx = TestFixture::new("pocpou");
    let projects = fx.projects_dir();
    let target = fx.make_cargo_project("repo-race", 72.0, Some("CACHEDIR.TAG"), true);
    let result_link = target.parent().as_path().join("result");
    symlink("/nix/store/aaaa-old", &result_link).expect("symlink old result");
    set_mtime_ns(
        &result_link,
        fx.now_ns.as_i128() - 10 * 86_400 * NANOS_PER_SECOND,
    );

    let scan_config = ProjectScanConfig {
        now_ns: fx.now_ns,
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
    };
    let scan = scan_projects(&projects, &scan_config, &NO_PROCESSES);
    assert_eq!(scan.stale_results.len(), 1);
    assert_eq!(scan.target_candidates.len(), 1);

    // 1. Simulate a fresh `nix build` replacing `result` between scan and unlink.
    fs::remove_file(&result_link).expect("remove old result");
    symlink("/nix/store/bbbb-new", &result_link).expect("symlink new result");
    let recent_mtime_ns = fx.now_ns.as_i128() - 10 * NANOS_PER_SECOND;
    set_mtime_ns(&result_link, recent_mtime_ns);

    // 2. Simulate a Cargo build running and finishing after `scan_projects` returned.
    let fresh_artifact = target.as_path().join("debug").join("fresh-bin");
    fs::write(&fresh_artifact, "just built").expect("write fresh-bin");
    set_mtime_ns(&fresh_artifact, recent_mtime_ns);
    set_mtime_ns(&target.as_path().join("debug"), recent_mtime_ns);

    let stats = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &scan,
        &[],
        NixGcAgeDays::DEFAULT,
        DEFAULT_AGE_STRATEGY,
        UserCleanupCutoffs::new(fx.now_ns, AgeDurationNs::DEFAULT_RESULT),
        Instant::now() + Duration::from_secs(60),
        &NO_PROCESSES,
    );
    assert_eq!(stats.result_links_removed_count, 0);
    assert_eq!(stats.targets_removed, RemovedBatch::None);
    assert_eq!(stats.targets_skipped_recent_count, 1);
    assert!(fs::symlink_metadata(&result_link).is_ok());
    assert!(target.as_path().exists());

    // 3. Simulate a `/tmp/nix-*` directory modified between scan and deletion.
    let tmp_dir = fx
        .root
        .join_relative(Path::new("pocpou-tmp"))
        .expect("pocpou-tmp");
    let stale_tmp = tmp_dir
        .join_relative(Path::new("nix-shell.race"))
        .expect("stale_tmp");
    fs::create_dir_all(stale_tmp.as_path()).expect("mkdir stale_tmp");
    let old_mtime_ns = fx.now_ns.as_i128() - 48 * 3600 * NANOS_PER_SECOND;
    set_mtime_ns(stale_tmp.as_path(), old_mtime_ns);

    let tmp_scan = scan_stale_nix_tmp_dirs(
        &tmp_dir,
        AgeDurationNs::DEFAULT_TMP,
        AgeDurationNs::DEFAULT_MUTANTS_TMP,
        false,
        fx.now_ns,
        None,
        &NO_PROCESSES,
    );
    assert_eq!(tmp_scan.stale_dirs.len(), 1);

    let fresh_tmp_file = stale_tmp.as_path().join("active.log");
    fs::write(&fresh_tmp_file, "active").expect("write active.log");
    set_mtime_ns(&fresh_tmp_file, recent_mtime_ns);

    let mut tmp_stats = TmpCleanupStats::default();
    let cutoffs = TmpCleanupCutoffs::new(
        fx.now_ns,
        AgeDurationNs::DEFAULT_TMP,
        AgeDurationNs::DEFAULT_TMP,
        false,
    );
    remove_stale_tmp_dirs(
        &tmp_dir,
        tmp_dir.as_abs(),
        &tmp_scan.stale_dirs,
        DEFAULT_AGE_STRATEGY,
        CleanupMode::Apply,
        cutoffs,
        fx.now_ns,
        None,
        0,
        &NO_PROCESSES,
        &mut tmp_stats,
    );
    assert_eq!(tmp_stats.dirs_removed, RemovedBatch::None);
    assert_eq!(tmp_stats.dirs_skipped_recent_count, 1);
    assert!(stale_tmp.as_path().exists());
}

#[test]
fn ipc_json_pair_validation_rejects_empty_errors_mode_mismatch_and_tracks_drops() {
    let mut valid = UserPhaseStats::new(CleanupMode::Apply);
    valid.result_links_removed_count = 2;
    valid.targets_removed.record(4096);
    valid.targets_skipped_active_count = 1;
    valid.targets_skipped_unreadable_count = 3;
    valid.user_profiles_pruned_count = 1;
    valid.errors.push_truncated("minor \"quoted\"\nerror\\path");

    let encoded = encode_user_phase_stats_json(&valid);
    let parsed =
        parse_user_phase_stats_json(&encoded, CleanupMode::Apply).expect("round-trip JSON");
    assert_eq!(parsed, valid);

    // Mode mismatch must be rejected at the IPC boundary.
    assert!(parse_user_phase_stats_json(&encoded, CleanupMode::DryRun).is_err());

    // Worst-case error budget: ERRORS_MAX oversized UTF-8 + control-char error strings + drops
    // must truncate cleanly, track `dropped_count`, fit within `SUBPROCESS_OUTPUT_BYTES_MAX`, and round-trip.
    let mut worst_case = UserPhaseStats::new(CleanupMode::Apply);
    let noisy_message = format!("{}\u{0001}\"\\é", "é".repeat(ERROR_MESSAGE_BYTES_MAX));
    for _ in 0..(ERRORS_MAX + 10) {
        worst_case.errors.push_truncated(noisy_message.clone());
    }
    assert_eq!(worst_case.errors.len(), ERRORS_MAX);
    assert_eq!(worst_case.errors.dropped_count(), 10);
    assert!(
        worst_case
            .errors
            .iter()
            .all(|msg| !msg.as_str().is_empty() && msg.as_str().len() <= ERROR_MESSAGE_BYTES_MAX)
    );
    let worst_encoded = encode_user_phase_stats_json(&worst_case);
    assert!(worst_encoded.len() <= SUBPROCESS_OUTPUT_BYTES_MAX);
    let worst_parsed = parse_user_phase_stats_json(&worst_encoded, CleanupMode::Apply)
        .expect("round-trip worst-case JSON");
    assert_eq!(worst_parsed, worst_case);

    // Cross-privilege semantic mismatches (including empty error string `""`) must return Err, never panic root.
    let invalid_payloads = [
        "[]",
        "{\"unexpected\": 1}",
        // Empty error string previously panicked root in `append_error`:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":false,\"errors_dropped_count\":0,\"errors\":[\"\"]}",
        // `targets_removed_count == 0` with `targets_freed_bytes > 0`:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":1024,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":false,\"errors_dropped_count\":0,\"errors\":[]}",
        // `frontend_caches_removed_count == 0` with `frontend_caches_freed_bytes > 0`:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":1024,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":false,\"errors_dropped_count\":0,\"errors\":[]}",
        // `errors_dropped_count > 0` when `errors` is not full:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":false,\"errors_dropped_count\":1,\"errors\":[]}",
        // Invalid mode string:
        "{\"mode\":\"other\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":false,\"errors_dropped_count\":0,\"errors\":[]}",
        // Negative integer:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":-1,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":false,\"errors_dropped_count\":0,\"errors\":[]}",
        // Non-bool `has_phase_error`:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":1,\"errors_dropped_count\":0,\"errors\":[]}",
        // `has_phase_error == true` with empty `errors`:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":true,\"errors_dropped_count\":0,\"errors\":[]}",
        // Non-string error item:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":false,\"errors_dropped_count\":0,\"errors\":[123]}",
        // Trailing data:
        "{\"mode\":\"apply\",\"result_links_removed_count\":0,\"targets_removed_count\":0,\"targets_freed_bytes\":0,\"frontend_caches_removed_count\":0,\"frontend_caches_freed_bytes\":0,\"targets_skipped_active_count\":0,\"targets_skipped_recent_count\":0,\"targets_skipped_unreadable_count\":0,\"user_profiles_pruned_count\":0,\"has_phase_error\":false,\"errors_dropped_count\":0,\"errors\":[]} trailing",
    ];
    for raw in invalid_payloads {
        assert!(
            parse_user_phase_stats_json(raw, CleanupMode::Apply).is_err(),
            "expected Err for payload: {raw}"
        );
    }
}

#[test]
fn streaming_subprocess_outcomes_timeout_truncation_and_signal_separation() {
    let lines_max = NonZeroU64::new(1000).expect("1000 > 0");

    // 1. Timeout enforcement produces `CommandOutcome::TimedOut` (no overlapping fields).
    let timed_opts = CommandOptions {
        program: OsString::from("/bin/sh"),
        args: os_args(&["-c", "sleep 30"]),
        timeout: Duration::from_millis(250),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: lines_max,
    };
    let timed = run_command_streaming::<fn(&str), fn(&str)>(
        &timed_opts,
        StdoutConfig::StreamOnly { on_line: None },
        StderrConfig::Piped {
            tail_bytes_max: 0,
            on_line: None,
        },
    );
    assert!(matches!(timed, CommandOutcome::TimedOut { .. }));

    // 2. Byte capture cap produces `StdoutCapture::Truncated` distinctly from `Complete`.
    let capped_opts = CommandOptions {
        program: OsString::from("/bin/sh"),
        args: os_args(&["-c", "printf '%0500d\\n' 0"]),
        timeout: Duration::from_secs(5),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: lines_max,
    };
    let capped = run_command_streaming::<fn(&str), fn(&str)>(
        &capped_opts,
        StdoutConfig::Capture {
            bytes_max: NonZeroUsize::new(32).expect("32 > 0"),
            on_line: None,
        },
        StderrConfig::Piped {
            tail_bytes_max: 0,
            on_line: None,
        },
    );
    match capped {
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::Truncated { text, .. },
            ..
        } => assert_eq!(text.len(), 32),
        other => panic!("expected Completed(Success, Truncated), got {other:?}"),
    }

    // 3. Line streaming callback works with `StdoutCapture::NotCaptured`.
    let mut seen_lines: Vec<String> = Vec::new();
    let stream_opts = CommandOptions {
        program: OsString::from("/bin/sh"),
        args: os_args(&["-c", "for i in 0 1 2 3 4; do echo line-$i; done"]),
        timeout: Duration::from_secs(5),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: lines_max,
    };
    let streamed = run_command_streaming(
        &stream_opts,
        StdoutConfig::StreamOnly {
            on_line: Some(|line: &str| seen_lines.push(line.to_string())),
        },
        StderrConfig::<fn(&str)>::Piped {
            tail_bytes_max: 0,
            on_line: None,
        },
    );
    assert!(matches!(
        streamed,
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::NotCaptured { lines_count: 5 },
            ..
        }
    ));
    assert_eq!(
        seen_lines,
        vec!["line-0", "line-1", "line-2", "line-3", "line-4"]
    );

    // 4. SIGHUP (signal 1) maps to `ProcessExit::Signaled(1)`, distinct from `CommandOutcome::Failed`.
    let sighup_opts = CommandOptions {
        program: OsString::from("/bin/sh"),
        args: os_args(&["-c", "kill -HUP $$"]),
        timeout: Duration::from_secs(5),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: lines_max,
    };
    let sighup = run_command_streaming::<fn(&str), fn(&str)>(
        &sighup_opts,
        StdoutConfig::StreamOnly { on_line: None },
        StderrConfig::Piped {
            tail_bytes_max: 256,
            on_line: None,
        },
    );
    assert!(matches!(
        sighup,
        CommandOutcome::Completed {
            exit: ProcessExit::Signaled(sig),
            ..
        } if sig == NonZeroI32::new(libc::SIGHUP).expect("SIGHUP != 0")
    ));

    let missing_opts = CommandOptions {
        program: OsString::from("/nonexistent/disk-cleanup-test-binary"),
        args: Vec::new(),
        timeout: Duration::from_secs(5),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: lines_max,
    };
    let missing = run_command_streaming::<fn(&str), fn(&str)>(
        &missing_opts,
        StdoutConfig::StreamOnly { on_line: None },
        StderrConfig::Piped {
            tail_bytes_max: 256,
            on_line: None,
        },
    );
    assert!(matches!(missing, CommandOutcome::Failed { .. }));
}

#[test]
fn advisory_lock_contention_regular_file_and_size_parsing_invariants() {
    let fx = TestFixture::new("lock-size");
    let lock_file = fx
        .root
        .join_relative(Path::new("sub/disk.lock"))
        .expect("lock_file");

    // Canonical default lock path is single and deterministic.
    #[cfg(target_os = "linux")]
    assert_eq!(
        default_lock_path().as_path(),
        Path::new("/run/disk-cleanup/lock")
    );
    #[cfg(not(target_os = "linux"))]
    assert_eq!(
        default_lock_path().as_path(),
        Path::new("/var/db/disk-cleanup/lock")
    );

    let first = AdvisoryLock::try_acquire(&lock_file).expect("first acquire");
    assert!(first.is_some());
    let second = AdvisoryLock::try_acquire(&lock_file).expect("second acquire");
    assert!(second.is_none());
    drop(first);

    let third = AdvisoryLock::try_acquire(&lock_file).expect("third acquire after drop");
    assert!(third.is_some());
    drop(third);

    // Directory or symlink as lockfile must be rejected.
    assert!(AdvisoryLock::try_acquire(&fx.root).is_err());

    assert_eq!(
        try_parse_size_to_bytes(2.0, "GiB"),
        Some(2 * 1024_u64.pow(3))
    );
    assert_eq!(try_parse_size_to_bytes(500.0, "B"), Some(500));
    assert_eq!(try_parse_size_to_bytes(10.0, "iB"), None);
    assert_eq!(try_parse_size_to_bytes(f64::NAN, "MiB"), None);
    assert_eq!(try_parse_size_to_bytes(-1.0, "MiB"), None);
    assert_eq!(try_parse_size_to_bytes(1.0e305, "TiB"), None);
    assert_eq!(
        parse_nix_gc_freed_line("1 store paths deleted, 5.0 iB freed"),
        None
    );
    // Inconsistent `0 paths` claiming `> 0` bytes must be rejected.
    assert_eq!(
        parse_nix_gc_freed_line("0 store paths deleted, 5.0 MiB freed"),
        None
    );
    assert_eq!(
        parse_nix_gc_freed_line("0 store paths deleted, 0.00 MiB freed"),
        Some(RemovedBatch::None)
    );
    // Overflowing floats from external stdout must return None (never panic or saturate).
    assert_eq!(
        parse_nix_gc_freed_line("1 store paths deleted, 999999999999999999999999999999 TiB freed"),
        None
    );
    assert_eq!(
        parse_nix_gc_freed_line("1 store paths deleted, 18446744073709551616 B freed"),
        None
    );
    assert_eq!(
        parse_nix_gc_freed_line("1 store paths deleted, 5.0 MiB freed"),
        RemovedBatch::from_parts(1, 5 * 1024 * 1024).ok()
    );
    assert_eq!(
        parse_nix_gc_freed_line("42 store paths deleted, 50.0 GiB freed"),
        RemovedBatch::from_parts(42, 50 * 1024_u64.pow(3)).ok()
    );
}

#[test]
fn stat_filesystem_exact_integer_ceiling() {
    // Large block count (> 2^53) where IEEE-754 float division loses precision.
    let huge: u64 = 1_u64 << 54;
    let usage = compute_disk_usage(
        &AbsPath::root(),
        FilesystemStat {
            device_id: 42,
            fragment_size_bytes: NonZeroU64::new(4096).expect("4096 > 0"),
            blocks_total: huge,
            blocks_free: huge - 1,
            blocks_available: huge - 1,
        },
    );
    assert_eq!(usage.used_percent, DiskPercent::try_new(1).expect("1%"));
    assert_eq!(usage.used_bytes, 4096);
    assert_eq!(usage.device_id, 42);
}

/// `df -k` on the MacBook on 2026-12-25, when the garimpo gate read 80% and kept the worker
/// out. macOS's own `df` said 76%: it leaves out the other volumes of the APFS container.
#[test]
fn disk_percentage_matches_the_garimpo_gate_and_triggers_below_its_lease_limit() {
    let usage_with_free_kib = |free_kib: u64| {
        compute_disk_usage(
            &AbsPath::root(),
            FilesystemStat {
                device_id: 1,
                fragment_size_bytes: NonZeroU64::new(4096).expect("4096 > 0"),
                blocks_total: 482_797_652 / 4,
                blocks_free: free_kib / 4,
                blocks_available: free_kib / 4,
            },
        )
    };
    assert_eq!(usage_with_free_kib(100_928_104).used_percent.get(), 80);

    // The macbook host cleans from 78%, two points before the gate stops the worker.
    let threshold = ThresholdPercent::try_from_i64(78).expect("78%");
    let triggers = |used_percent: u64| {
        let usage = usage_with_free_kib(482_797_652 * (100 - used_percent) / 100 + 4);
        assert_eq!(u64::from(usage.used_percent.get()), used_percent);
        matches!(
            decide_trigger(&usage, threshold, TargetFreeGib::ZERO, false),
            TriggerDecision::RunPressure { .. }
        )
    };
    assert!(!triggers(77));
    assert!(triggers(78));
    assert!(triggers(79));
}

#[test]
fn threshold_trigger_and_notification_decisions() {
    let gib = 1024_u64.pow(3);
    let below = DiskUsage {
        path: AbsPath::root(),
        device_id: 1,
        used_bytes: 500 * gib,
        available_bytes: 500 * gib,
        used_percent: DiskPercent::try_new(50).expect("50%"),
    };
    assert_eq!(
        decide_trigger(
            &below,
            ThresholdPercent::DEFAULT,
            TargetFreeGib::ZERO,
            false
        ),
        TriggerDecision::SkipAboveTarget {
            target_free_bytes: 150 * gib,
        }
    );
    assert!(matches!(
        decide_trigger(&below, ThresholdPercent::DEFAULT, TargetFreeGib::ZERO, true),
        TriggerDecision::RunForced { ref trigger_description }
            if trigger_description.contains("forced at 50%")
    ));

    let before = DiskUsage {
        path: AbsPath::root(),
        device_id: 1,
        used_bytes: 900 * gib,
        available_bytes: 100 * gib,
        used_percent: DiskPercent::try_new(90).expect("90%"),
    };
    let after = DiskUsage {
        path: AbsPath::root(),
        device_id: 1,
        used_bytes: 800 * gib,
        available_bytes: 200 * gib,
        used_percent: DiskPercent::try_new(80).expect("80%"),
    };
    assert!(matches!(
        decide_trigger(&before, ThresholdPercent::DEFAULT, TargetFreeGib::ZERO, false),
        TriggerDecision::RunPressure {
            target_free_bytes,
            ..
        } if target_free_bytes == 150 * gib
    ));

    let mut user_stats = UserPhaseStats::new(CleanupMode::Apply);
    user_stats.targets_removed.record(8192);
    let nix_outcome = NixGcOutcome::Executed {
        pruned_system_profiles: true,
        reclaimed: RemovedBatch::from_parts(42, 50 * gib).expect("valid batch"),
        errors: BoundedErrors::new(),
    };
    let summary_parts = build_summary_parts(&user_stats, &nix_outcome, &TmpCleanupStats::default());
    let notification = build_notification(&before, &after, 50 * gib, &summary_parts)
        .expect("notification should fire");
    assert!(notification.title().contains("100.0 GiB"));
    assert!(notification.body().contains("90% → 80%"));
    assert!(notification.body().contains("1 Rust target/"));
    assert!(notification.body().contains("Nix GC"));

    // Nothing freed -> no notification.
    assert_eq!(build_notification(&before, &before, 0, &[]), None);

    assert_eq!(format_bytes(512), "512 B");
    assert_eq!(format_bytes(2048), "2.0 KiB");
    assert_eq!(format_age(300 * 1_000_000_000), "5m");
    assert_eq!(format_age(7200 * 1_000_000_000), "2.0h");
    assert_eq!(format_age(172_800 * 1_000_000_000), "2.0d");
}

#[test]
fn validated_domain_types_reject_illegal_constructions() {
    assert!(AbsPath::from_absolute(Path::new("relative/path")).is_err());
    assert!(AbsPath::from_absolute(Path::new("")).is_err());
    assert!(NonRootAbsPath::from_absolute(Path::new("/")).is_err());
    assert!(ThresholdPercent::try_from_i64(0).is_err());
    assert!(ThresholdPercent::try_from_i64(101).is_err());
    assert!(DiskPercent::try_new(101).is_err());
    assert!(NixGcAgeDays::try_from_i64(-1).is_err());
    assert!(NixGcAgeDays::try_from_i64(0).is_err());
    assert!(NixGcAgeDays::try_from_i64(1).is_ok());
    assert!(TimestampNs::try_new(0).is_err());
    assert!(RemovedBatch::from_parts(0, 1).is_err());
    assert!(EntryName::try_from_bytes(b".").is_err());
    assert!(EntryName::try_from_bytes(b"..").is_err());
    assert!(EntryName::try_from_bytes(b"a/b").is_err());
}

#[test]
fn setgroups_cap_preserves_primary_gid_and_enforces_platform_limit() {
    let max_groups = sys::platform_ngroups_max();
    assert!((1..=USER_GROUPS_MAX).contains(&max_groups));

    // Truncating a macOS-sized over-limit list (> 16 groups) preserves primary_gid at index 0.
    let mut groups: Vec<u32> = (20..45).collect();
    sys::cap_groups_for_setgroups(&mut groups, 16, 20);
    assert_eq!(groups.len(), 16);
    assert!(groups.contains(&20));

    // When primary_gid lies past the cap, capping still guarantees primary_gid is retained.
    let mut displaced: Vec<u32> = (100..125).collect();
    sys::cap_groups_for_setgroups(&mut displaced, 16, 120);
    assert_eq!(displaced.len(), 16);
    assert!(displaced.contains(&120));

    // Lists already within the cap are untouched.
    let mut short = vec![20, 80, 12];
    sys::cap_groups_for_setgroups(&mut short, 16, 20);
    assert_eq!(short, vec![20, 80, 12]);

    // `PrivilegeDrop::for_target` rejects group lists exceeding the platform limit.
    let target = NonRootPasswdEntry {
        name: tester_user(),
        uid: NonZeroU32::new(1000).expect("1000 > 0"),
        gid: 100,
        home_dir: AbsPath::from_absolute(Path::new("/home/tester")).expect("valid home"),
    };
    let oversized = vec![100; max_groups + 1];
    assert!(PrivilegeDrop::for_target(&target, oversized).is_err());
    assert!(PrivilegeDrop::for_target(&target, vec![100]).is_ok());
}

#[test]
fn subprocess_timeout_kills_entire_process_group() {
    let lines_max = NonZeroU64::new(64).expect("64 > 0");
    let mut grandchild_pid: Option<NonZeroU32> = None;

    let opts = CommandOptions {
        program: OsString::from("/bin/sh"),
        args: os_args(&["-c", "sleep 30 >/dev/null 2>&1 & echo $!; wait"]),
        timeout: Duration::from_millis(250),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: lines_max,
    };
    let outcome = run_command_streaming(
        &opts,
        StdoutConfig::StreamOnly {
            on_line: Some(|line: &str| {
                if let Ok(raw) = line.trim().parse::<u32>() {
                    grandchild_pid = NonZeroU32::new(raw);
                }
            }),
        },
        StderrConfig::<fn(&str)>::Piped {
            tail_bytes_max: 256,
            on_line: None,
        },
    );
    assert!(matches!(outcome, CommandOutcome::TimedOut { .. }));

    let pid = grandchild_pid.expect("shell should have printed grandchild sleep PID");
    // Give the kernel a brief window to reap/tear down the SIGKILLed grandchild.
    let mut alive = true;
    for _ in 0..50 {
        if !sys::is_pid_alive(pid) {
            alive = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !alive,
        "grandchild process {pid} survived parent timeout instead of being killed with its process group"
    );
}

#[test]
fn fifos_non_regular_locks_readonly_lockfile_and_dirfd_tmp_inspection() {
    let fx = TestFixture::new("fifo-dirfd-lock");

    // 1. Existing read-only (`0440`) regular lockfile supports `flock` contention via `O_RDONLY`.
    let ro_lock = fx
        .root
        .join_relative(Path::new("preprovisioned.lock"))
        .expect("ro_lock");
    fs::write(ro_lock.as_path(), "").expect("create preprovisioned lockfile");
    chmod(ro_lock.as_path(), 0o440);
    let first = AdvisoryLock::try_acquire(&ro_lock)
        .expect("acquire 0440 lockfile")
        .expect("lock should succeed");
    assert!(
        AdvisoryLock::try_acquire(&ro_lock)
            .expect("contend 0440 lockfile")
            .is_none(),
        "second acquire must contend on the same 0440 inode"
    );
    drop(first);
    assert!(
        AdvisoryLock::try_acquire(&ro_lock)
            .expect("re-acquire after drop")
            .is_some()
    );

    // 2. FIFOs at `CACHEDIR.TAG`, `.cargo-lock`, or lockfile must fail fast without blocking.
    let make_fifo = |path: &Path| {
        let c_path = CString::new(path.as_os_str().as_bytes()).expect("no NUL");
        // SAFETY: `c_path` is a valid NUL-terminated path.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed on {}", path.display());
    };

    let fifo_lock = fx
        .root
        .join_relative(Path::new("fifo.lock"))
        .expect("fifo_lock");
    make_fifo(fifo_lock.as_path());
    assert!(AdvisoryLock::try_acquire(&fifo_lock).is_err());

    let fifo_target = fx.make_cargo_project("repo-fifo", 72.0, None, true);
    let fifo_tag = fifo_target.as_path().join("CACHEDIR.TAG");
    make_fifo(&fifo_tag);
    assert!(!is_cargo_target_dir(&fifo_target));

    let fifo_cargo_lock = fifo_target.as_path().join("debug").join(".cargo-lock");
    fs::remove_file(&fifo_cargo_lock).expect("remove fixture .cargo-lock");
    make_fifo(&fifo_cargo_lock);
    assert!(matches!(
        probe_cargo_target_locks(&fifo_target),
        CargoTargetLocks::SymlinkOrUnreadable(_)
    ));

    // Directory named `.cargo-lock` must also fail closed as non-regular.
    fs::remove_file(&fifo_cargo_lock).expect("remove fifo .cargo-lock");
    fs::create_dir(&fifo_cargo_lock).expect("mkdir .cargo-lock");
    assert!(matches!(
        probe_cargo_target_locks(&fifo_target),
        CargoTargetLocks::SymlinkOrUnreadable(_)
    ));

    // 3. `inspect_tmp_tree` anchors with `O_NOFOLLOW`: refuses root symlinks and never follows nested symlinks.
    let outside_fresh = fx.root.as_path().join("outside-fresh");
    fs::create_dir_all(&outside_fresh).expect("mkdir outside_fresh");
    let fresh_file = outside_fresh.join("recent.txt");
    fs::write(&fresh_file, "fresh").expect("write fresh_file");

    let root_symlink = fx
        .root
        .join_relative(Path::new("nix-shell.rootlink"))
        .expect("root_symlink");
    symlink(&outside_fresh, root_symlink.as_path()).expect("symlink root_symlink");
    assert!(matches!(
        inspect_tmp_tree(&root_symlink, MtimeCutoff::AtMost(fx.now_ns.as_i128())),
        TreeFreshness::Unreadable(_)
    ));

    let stale_dir = fx
        .root
        .join_relative(Path::new("nix-shell.nestedlink"))
        .expect("stale_dir");
    fs::create_dir_all(stale_dir.as_path()).expect("mkdir stale_dir");
    let nested_link = stale_dir.as_path().join("escape");
    symlink(&outside_fresh, &nested_link).expect("symlink escape");
    let old_mtime_ns = fx.now_ns.as_i128() - 48 * 3600 * NANOS_PER_SECOND;
    set_mtime_ns(&nested_link, old_mtime_ns);
    set_mtime_ns(stale_dir.as_path(), old_mtime_ns);
    let cutoff_ns = fx.now_ns.as_i128() - 24 * 3600 * NANOS_PER_SECOND;
    assert!(matches!(
        inspect_tmp_tree(&stale_dir, MtimeCutoff::AtMost(cutoff_ns)),
        TreeFreshness::Stale(_)
    ));
}

#[test]
fn deep_cargo_layout_recency_tombstone_reclaim_and_vanished_entries() {
    let fx = TestFixture::new("deep-cargo-tombstone-vanish");
    let projects = fx.projects_dir();
    let cutoff_ns = fx.now_ns.as_i128() - 24 * 3600 * NANOS_PER_SECOND;
    let old_mtime_ns = fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND;
    let recent_mtime_ns = fx.now_ns.as_i128() - 60 * NANOS_PER_SECOND;

    // 1. Modern Cargo cross-target build-dir layout (`<triple>/release/build/<crate>/<hash>/fingerprint/invoked.timestamp`
    //    at depth 7) must be detected as recent even when shallow directories remain old.
    let deep_target = fx.make_cargo_project("repo-deep", 72.0, Some("CACHEDIR.TAG"), true);
    let fingerprint_dir = deep_target
        .as_path()
        .join("x86_64-unknown-linux-gnu")
        .join("release")
        .join("build")
        .join("demo_lib")
        .join("abcdef0123456789")
        .join("fingerprint");
    fs::create_dir_all(&fingerprint_dir).expect("mkdir deep fingerprint");
    let invoked_ts = fingerprint_dir.join("invoked.timestamp");
    fs::write(&invoked_ts, "").expect("write invoked.timestamp");
    set_tree_mtime_ns(deep_target.as_path(), old_mtime_ns);
    set_mtime_ns(&invoked_ts, recent_mtime_ns);

    assert!(matches!(
        latest_artifact_mtime_ns(
            &deep_target,
            MtimeCutoff::AtMost(cutoff_ns),
            TARGET_MTIME_DEPTH_MAX,
            TARGET_SKIP_MTIME_CHILDREN,
        ),
        TreeFreshness::Recent
    ));
    let scan = scan_projects(
        &projects,
        &ProjectScanConfig {
            now_ns: fx.now_ns,
            result_age: AgeDurationNs::DEFAULT_RESULT,
            strategy: DEFAULT_AGE_STRATEGY,
        },
        &NO_PROCESSES,
    );
    assert!(scan.target_candidates.is_empty());
    assert_eq!(scan.targets_skipped_recent_count, 1);

    // Symlink root passed to `latest_target_mtime_ns` must fail closed without following.
    let link_target = fx
        .root
        .join_relative(Path::new("target-link"))
        .expect("link_target");
    symlink(deep_target.as_path(), link_target.as_path()).expect("symlink target-link");
    assert!(matches!(
        latest_artifact_mtime_ns(
            &link_target,
            MtimeCutoff::AtMost(cutoff_ns),
            TARGET_MTIME_DEPTH_MAX,
            TARGET_SKIP_MTIME_CHILDREN,
        ),
        TreeFreshness::Unreadable(_)
    ));

    // 2. A delete that stops partway (max depth exceeded) leaves the renamed tombstone, not a
    //    `target/` that has lost its Cargo markers. The next scan finds the tombstone by name
    //    and reclaims it without needing any marker, lock, or mtime check.
    let abort_target = fx.make_cargo_project("repo-abort", 72.0, Some("CACHEDIR.TAG"), true);
    let tombstone_path = abort_target.parent().as_path().join(TARGET_TOMBSTONE_NAME);
    let mut deep_chain = abort_target.as_path().join("debug").join("build");
    for level in 0..=WALK_DEPTH_MAX {
        deep_chain.push(format!("d{level}"));
    }
    fs::create_dir_all(&deep_chain).expect("mkdir over-deep chain");
    set_tree_mtime_ns(abort_target.as_path(), old_mtime_ns);

    let cutoffs = UserCleanupCutoffs::new(fx.now_ns, AgeDurationNs::DEFAULT_RESULT);
    let scan_config = ProjectScanConfig {
        now_ns: fx.now_ns,
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let aborted = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &scan_projects(&projects, &scan_config, &NO_PROCESSES),
        &[],
        NixGcAgeDays::DEFAULT,
        DEFAULT_AGE_STRATEGY,
        cutoffs,
        deadline,
        &NO_PROCESSES,
    );
    assert_eq!(aborted.targets_removed, RemovedBatch::None);
    assert_eq!(aborted.errors.len(), 1);
    assert!(
        aborted.errors.iter().next().is_some_and(|e| {
            e.as_str().contains(TARGET_TOMBSTONE_NAME) && e.as_str().contains("exceeded max depth")
        }),
        "{:?}",
        aborted.errors
    );
    assert!(!abort_target.as_path().exists());
    assert!(tombstone_path.is_dir());

    let rescan = scan_projects(&projects, &scan_config, &NO_PROCESSES);
    assert!(rescan.target_candidates.is_empty());
    assert_eq!(rescan.target_tombstones.len(), 1);
    assert!(
        rescan
            .target_tombstones
            .first()
            .is_some_and(|tombstone| tombstone.path.as_path() == tombstone_path)
    );

    // Once the over-deep chain is gone, the sweep removes the tombstone.
    fs::remove_dir_all(tombstone_path.join("debug").join("build").join("d0"))
        .expect("trim over-deep chain");
    let swept = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &rescan,
        &[],
        NixGcAgeDays::DEFAULT,
        DEFAULT_AGE_STRATEGY,
        cutoffs,
        deadline,
        &NO_PROCESSES,
    );
    assert!(swept.errors.is_empty(), "{:?}", swept.errors);
    assert_eq!(swept.targets_removed.count(), 1);
    assert!(!tombstone_path.exists());

    // The rename never replaces an existing tombstone, and leaves `target/` in place.
    let blocked_target = fx.make_cargo_project("repo-blocked", 72.0, Some("CACHEDIR.TAG"), true);
    let blocking_tombstone = blocked_target
        .parent()
        .as_path()
        .join(TARGET_TOMBSTONE_NAME);
    fs::create_dir(&blocking_tombstone).expect("mkdir existing tombstone");
    fs::write(blocking_tombstone.join("keep.o"), "obj").expect("write keep.o");
    let locks = match probe_cargo_target_locks(&blocked_target) {
        CargoTargetLocks::Held(locks) => locks,
        other => panic!("expected Held, got {other:?}"),
    };
    assert_eq!(locks.len(), 1);
    let opened = OpenedRmtreeDir::open_under(projects.as_abs(), &blocked_target)
        .expect("open blocked target")
        .expect("blocked target exists");
    assert!(matches!(
        opened.rename_to_tombstone(&locks),
        Err(RmtreeError::UnsafePath(UnsafeReason::TombstoneExists(_)))
    ));
    drop(locks);
    assert!(blocked_target.as_path().join("CACHEDIR.TAG").exists());
    assert!(blocking_tombstone.join("keep.o").exists());

    // A full run sweeps the old tombstone first, then renames and removes `target/`.
    let both = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &scan_projects(&projects, &scan_config, &NO_PROCESSES),
        &[],
        NixGcAgeDays::DEFAULT,
        DEFAULT_AGE_STRATEGY,
        cutoffs,
        deadline,
        &NO_PROCESSES,
    );
    assert!(both.errors.is_empty(), "{:?}", both.errors);
    assert_eq!(both.targets_removed.count(), 2);
    assert!(!blocked_target.as_path().exists());
    assert!(!blocking_tombstone.exists());

    // 3. Vanished `/tmp/nix-*` dir and vanished `result` symlink skip cleanly without errors,
    //    and `owner_filter_uid` mismatch skips deletion cleanly.
    let tmp_dir = fx
        .root
        .join_relative(Path::new("vanish-tmp"))
        .expect("vanish-tmp");
    fs::create_dir_all(tmp_dir.as_path()).expect("mkdir vanish-tmp");
    let gone_dir = tmp_dir
        .join_relative(Path::new("nix-shell.vanished"))
        .expect("gone_dir");
    let wrong_owner_dir = tmp_dir
        .join_relative(Path::new("nix-shell.otherowner"))
        .expect("wrong_owner_dir");
    fs::create_dir_all(wrong_owner_dir.as_path()).expect("mkdir wrong_owner_dir");
    set_mtime_ns(wrong_owner_dir.as_path(), old_mtime_ns);

    let mut tmp_stats = TmpCleanupStats::default();
    let other_uid = sys::effective_uid().wrapping_add(1);
    let cutoffs = TmpCleanupCutoffs::new(
        fx.now_ns,
        AgeDurationNs::DEFAULT_TMP,
        AgeDurationNs::DEFAULT_TMP,
        false,
    );
    remove_stale_tmp_dirs(
        &tmp_dir,
        tmp_dir.as_abs(),
        &[
            TmpCandidate {
                path: gone_dir,
                size_bytes: 4096,
                mtime_latest_ns: old_mtime_ns,
                kind: TmpDirKind::Nix,
            },
            TmpCandidate {
                path: wrong_owner_dir.clone(),
                size_bytes: 4096,
                mtime_latest_ns: old_mtime_ns,
                kind: TmpDirKind::Nix,
            },
        ],
        DEFAULT_AGE_STRATEGY,
        CleanupMode::Apply,
        cutoffs,
        fx.now_ns,
        Some(other_uid),
        0,
        &NO_PROCESSES,
        &mut tmp_stats,
    );
    assert!(
        tmp_stats.errors.is_empty(),
        "vanished or non-matching-owner tmp dir must not record errors: {:?}",
        tmp_stats.errors
    );
    assert_eq!(tmp_stats.dirs_removed, RemovedBatch::None);
    assert!(wrong_owner_dir.as_path().exists());

    let gone_link = projects
        .as_abs()
        .join_relative(Path::new("repo-deep/result"))
        .expect("gone_link");
    let gone_link_non_root = NonRootAbsPath::try_from_abs(gone_link).expect("non-root");
    let fake_scan = crate::scan::ProjectScanResult {
        stale_results: vec![(gone_link_non_root, old_mtime_ns)],
        ..Default::default()
    };
    let user_stats = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &fake_scan,
        &[],
        NixGcAgeDays::DEFAULT,
        DEFAULT_AGE_STRATEGY,
        UserCleanupCutoffs::new(fx.now_ns, AgeDurationNs::DEFAULT_RESULT),
        Instant::now() + Duration::from_secs(60),
        &NO_PROCESSES,
    );
    assert!(user_stats.errors.is_empty());
    assert_eq!(user_stats.result_links_removed_count, 0);
}

#[test]
fn oversized_lossy_utf8_subprocess_line_never_panics_and_worker_rejects_root_drop() {
    let fx = TestFixture::new("lossy-line");

    // 1. `parse_nix_gc_freed_line` returns `None` instead of panicking on oversized input.
    let oversized = "x".repeat(SUBPROCESS_LINE_BYTES_MAX + 16);
    assert_eq!(parse_nix_gc_freed_line(&oversized), None);

    // 2. Streaming a 64 KiB+ line containing a multi-byte UTF-8 char split across
    //    `SUBPROCESS_LINE_BYTES_MAX` plus invalid UTF-8 bytes must stay `<= SUBPROCESS_LINE_BYTES_MAX`
    //    and never panic when forwarded into `parse_nix_gc_freed_line`.
    let mut payload = vec![b'a'; SUBPROCESS_LINE_BYTES_MAX - 1];
    payload.extend_from_slice("…".as_bytes());
    payload.extend_from_slice(&[0xff; 32]);
    payload.push(b'\n');
    payload.extend_from_slice(b"42 store paths deleted, 1.0 MiB freed\n");
    let payload_file = fx.root.as_path().join("stream-payload.bin");
    fs::write(&payload_file, &payload).expect("write stream payload");

    let opts = CommandOptions {
        program: OsString::from("/bin/sh"),
        args: vec![
            OsString::from("-c"),
            OsString::from("cat \"$1\""),
            OsString::from("_"),
            payload_file.into_os_string(),
        ],
        timeout: Duration::from_secs(5),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: NonZeroU64::new(64).expect("64 > 0"),
    };
    let mut lines_seen: u64 = 0;
    let mut parsed_gc = None;
    let outcome = run_command_streaming(
        &opts,
        StdoutConfig::StreamOnly {
            on_line: Some(|line: &str| {
                lines_seen += 1;
                assert!(line.len() <= SUBPROCESS_LINE_BYTES_MAX);
                if let Some(batch) = parse_nix_gc_freed_line(line) {
                    parsed_gc = Some(batch);
                }
            }),
        },
        StderrConfig::<fn(&str)>::Piped {
            tail_bytes_max: 256,
            on_line: None,
        },
    );
    assert!(matches!(
        outcome,
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            ..
        }
    ));
    assert_eq!(lines_seen, 2);
    assert_eq!(parsed_gc, RemovedBatch::from_parts(42, 1024 * 1024).ok());

    // 3. `run_user_phase_entrypoint` fails closed (exit 2) if invoked under `RootTargetingUser`.
    let root_targeting_user = ExecutionPrivilege::RootTargetingUser {
        target: NonRootPasswdEntry {
            name: tester_user(),
            uid: NonZeroU32::new(1000).expect("1000 > 0"),
            gid: 100,
            home_dir: AbsPath::from_absolute(Path::new("/home/tester")).expect("valid home"),
        },
    };
    let worker_args = UserPhaseWorkerArgs {
        user: tester_user(),
        projects_dir: SafeProjectsDir::try_from_abs(
            AbsPath::from_absolute(Path::new("/home/tester/Projects")).expect("valid path"),
        )
        .expect("safe projects dir"),
        watch_path: AbsPath::from_absolute(Path::new("/home/tester/Projects")).expect("watch path"),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::DryRun,
        now_ns: TimestampNs::now(),
    };
    let exit_code = crate::run_user_phase_entrypoint(
        &root_targeting_user,
        &worker_args,
        Instant::now() + Duration::from_secs(60),
    );
    assert_eq!(exit_code, 2);
}

fn run_git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        status.status.success(),
        "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr),
    );
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn populate_cargo_target(parent: &Path, mtime_ns: i128) -> std::path::PathBuf {
    let target = parent.join("target");
    let debug = target.join("debug");
    fs::create_dir_all(&debug).expect("mkdir target/debug");
    let cargo_toml = parent.join("Cargo.toml");
    if !cargo_toml.exists() {
        fs::write(&cargo_toml, "[package]\nname = \"demo\"\n").expect("write Cargo.toml");
    }
    let tag = target.join("CACHEDIR.TAG");
    fs::write(&tag, CACHEDIR_TAG_SIGNATURE_BYTES).expect("write CACHEDIR.TAG");
    let artifact = debug.join("demo-bin");
    fs::write(&artifact, vec![b'x'; 4096]).expect("write artifact");
    set_mtime_ns(&artifact, mtime_ns);
    set_mtime_ns(&debug, mtime_ns);
    set_mtime_ns(&tag, mtime_ns);
    set_mtime_ns(&target, mtime_ns);
    target
}

fn populate_frontend_caches(worktree: &Path, mtime_ns: i128) -> [std::path::PathBuf; 3] {
    let root_pkg = worktree.join("package.json");
    if !root_pkg.exists() {
        fs::write(&root_pkg, "{}\n").expect("write root package.json");
    }
    let root_svelte = worktree.join(".svelte-kit");
    fs::create_dir_all(&root_svelte).expect("mkdir .svelte-kit");
    let root_svelte_file = root_svelte.join("ambient.d.ts");
    fs::write(&root_svelte_file, "export {};\n").expect("write .svelte-kit file");
    set_mtime_ns(&root_svelte_file, mtime_ns);
    set_mtime_ns(&root_svelte, mtime_ns);

    let frontend = worktree.join("frontend");
    fs::create_dir_all(&frontend).expect("mkdir frontend");
    let fe_pkg = frontend.join("package.json");
    if !fe_pkg.exists() {
        fs::write(&fe_pkg, "{}\n").expect("write frontend package.json");
    }
    let fe_svelte = frontend.join(".svelte-kit");
    fs::create_dir_all(&fe_svelte).expect("mkdir frontend/.svelte-kit");
    let fe_svelte_file = fe_svelte.join("output.js");
    fs::write(&fe_svelte_file, "export {};\n").expect("write frontend/.svelte-kit file");
    set_mtime_ns(&fe_svelte_file, mtime_ns);
    set_mtime_ns(&fe_svelte, mtime_ns);

    let fe_vite = frontend.join("node_modules").join(".vite");
    fs::create_dir_all(&fe_vite).expect("mkdir frontend/node_modules/.vite");
    let fe_vite_file = fe_vite.join("deps.js");
    fs::write(&fe_vite_file, "export {};\n").expect("write .vite file");
    set_mtime_ns(&fe_vite_file, mtime_ns);
    set_mtime_ns(&fe_vite, mtime_ns);

    [root_svelte, fe_svelte, fe_vite]
}

#[test]
fn merged_worktree_cleaned_immediately_while_dirty_busy_and_default_preserved() {
    let fx = TestFixture::new("merged-worktrees");
    let projects = fx.projects_dir();
    let one_hour_ago_ns = fx.now_ns.as_i128() - 3600 * NANOS_PER_SECOND;

    // Create a bare remote (`origin`) outside Projects so we can test `[gone]` upstream branches.
    let remote_dir = fx.root.as_path().join("origin.git");
    fs::create_dir_all(&remote_dir).expect("mkdir origin.git");
    run_git(&remote_dir, &["init", "--bare"]);

    // Mirror the real `~/Projects/misc/<repo>/<worktree>` bare-repo layout.
    let repo_container = projects.as_path().join("misc").join("app");
    let bare_dir = repo_container.join(".bare");
    fs::create_dir_all(&bare_dir).expect("mkdir .bare");
    run_git(&bare_dir, &["init", "--bare"]);
    fs::write(repo_container.join(".git"), "gitdir: ./.bare\n").expect("write .git file");
    run_git(
        &repo_container,
        &[
            "remote",
            "add",
            "origin",
            remote_dir.to_str().expect("utf8"),
        ],
    );

    // Seed `main` worktree with `.gitignore`, Cargo manifests, and package.json.
    let main_wt = repo_container.join("main");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "--orphan",
            "-b",
            "main",
            main_wt.to_str().expect("utf8"),
        ],
    );
    fs::write(
        main_wt.join(".gitignore"),
        "target/\nbackend/target/\nfuzz/target/\n.svelte-kit/\nfrontend/.svelte-kit/\nnode_modules/\nfrontend/node_modules/\n",
    )
    .expect("write .gitignore");
    fs::write(main_wt.join("Cargo.toml"), "[package]\nname = \"app\"\n").expect("write Cargo.toml");
    fs::create_dir_all(main_wt.join("backend")).expect("mkdir backend");
    fs::write(
        main_wt.join("backend/Cargo.toml"),
        "[package]\nname = \"backend\"\n",
    )
    .expect("write backend/Cargo.toml");
    fs::create_dir_all(main_wt.join("fuzz")).expect("mkdir fuzz");
    fs::write(
        main_wt.join("fuzz/Cargo.toml"),
        "[package]\nname = \"fuzz\"\n",
    )
    .expect("write fuzz/Cargo.toml");
    fs::write(main_wt.join("package.json"), "{}\n").expect("write package.json");
    fs::create_dir_all(main_wt.join("frontend")).expect("mkdir frontend");
    fs::write(main_wt.join("frontend/package.json"), "{}\n").expect("write frontend/package.json");
    run_git(&main_wt, &["add", "."]);
    run_git(&main_wt, &["commit", "-m", "initial"]);
    run_git(&main_wt, &["push", "-u", "origin", "main"]);
    run_git(
        &repo_container,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );

    // 1. Merged, clean, idle worktree created 1h ago => all targets + frontend caches removed.
    let wt_merged_clean = repo_container.join("wt-merged-clean");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "-b",
            "feat-merged-clean",
            wt_merged_clean.to_str().expect("utf8"),
            "main",
        ],
    );
    fs::write(wt_merged_clean.join("merged.txt"), "done\n").expect("write merged.txt");
    run_git(&wt_merged_clean, &["add", "merged.txt"]);
    run_git(&wt_merged_clean, &["commit", "-m", "merged work"]);
    run_git(&main_wt, &["merge", "--ff-only", "feat-merged-clean"]);
    run_git(&main_wt, &["push", "origin", "main"]);

    let mc_target = populate_cargo_target(&wt_merged_clean, one_hour_ago_ns);
    let mc_backend_target =
        populate_cargo_target(&wt_merged_clean.join("backend"), one_hour_ago_ns);
    let mc_fuzz_target = populate_cargo_target(&wt_merged_clean.join("fuzz"), one_hour_ago_ns);
    let [mc_svelte, mc_fe_svelte, mc_fe_vite] =
        populate_frontend_caches(&wt_merged_clean, one_hour_ago_ns);

    // 2. Merged but dirty worktree (1h ago) => MUST be left alone.
    let wt_dirty = repo_container.join("wt-merged-dirty");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "-b",
            "feat-merged-dirty",
            wt_dirty.to_str().expect("utf8"),
            "main",
        ],
    );
    fs::write(wt_dirty.join("untracked.rs"), "fn wip() {}\n").expect("write dirty file");
    let dirty_target = populate_cargo_target(&wt_dirty, one_hour_ago_ns);

    // 3. Merged and clean, but a live process has cwd inside it (1h ago) => MUST be left alone.
    let wt_busy = repo_container.join("wt-merged-busy");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "-b",
            "feat-merged-busy",
            wt_busy.to_str().expect("utf8"),
            "main",
        ],
    );
    let busy_target = populate_cargo_target(&wt_busy, one_hour_ago_ns);
    let processes = NO_PROCESSES.with(100, 1, "sh -c build", &wt_busy);

    // 4. Branch deleted upstream (`[gone]`, not ancestor of main due to squash-merge), clean, idle => removed.
    let wt_gone = repo_container.join("wt-gone-upstream");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "-b",
            "feat-squashed",
            wt_gone.to_str().expect("utf8"),
            "main",
        ],
    );
    fs::write(wt_gone.join("squashed.txt"), "squash\n").expect("write squashed.txt");
    run_git(&wt_gone, &["add", "squashed.txt"]);
    run_git(&wt_gone, &["commit", "-m", "squash commit"]);
    run_git(&wt_gone, &["push", "-u", "origin", "feat-squashed"]);
    run_git(&remote_dir, &["branch", "-D", "feat-squashed"]);
    run_git(&repo_container, &["fetch", "--prune", "origin"]);
    let gone_target = populate_cargo_target(&wt_gone, one_hour_ago_ns);

    // 5. Unmerged branch (1h ago) => MUST be left alone.
    let wt_unmerged = repo_container.join("wt-unmerged");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "-b",
            "feat-unmerged",
            wt_unmerged.to_str().expect("utf8"),
            "main",
        ],
    );
    fs::write(wt_unmerged.join("wip.txt"), "wip\n").expect("write wip.txt");
    run_git(&wt_unmerged, &["add", "wip.txt"]);
    run_git(&wt_unmerged, &["commit", "-m", "unmerged work"]);
    let unmerged_target = populate_cargo_target(&wt_unmerged, one_hour_ago_ns);

    // 6. Default branch (`main`) worktree (1h ago) => MUST be left alone (uses idle rule).
    let main_target = populate_cargo_target(&main_wt, one_hour_ago_ns);

    // 7. Nested worktree at depth 4 discovered via `git worktree list` => removed.
    let wt_deep = repo_container.join("nested").join("wt-deep");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "-b",
            "feat-deep",
            wt_deep.to_str().expect("utf8"),
            "main",
        ],
    );
    let deep_target = populate_cargo_target(&wt_deep, one_hour_ago_ns);

    let config = UserPhaseConfig {
        projects_dir: &projects,
        watch_path: projects.as_abs(),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::Apply,
        now_ns: fx.now_ns,
        deadline: Instant::now() + Duration::from_secs(60),
        processes: &processes,
    };
    let stats = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);
    assert!(
        stats.errors.is_empty(),
        "unexpected errors: {:?}",
        stats.errors
    );

    // Cleaned right away (1h old, merged or deleted upstream, clean, no process inside).
    assert!(
        !mc_target.exists(),
        "merged clean target/ should be removed"
    );
    assert!(
        !mc_backend_target.exists(),
        "backend/target/ should be removed"
    );
    assert!(!mc_fuzz_target.exists(), "fuzz/target/ should be removed");
    assert!(!mc_svelte.exists(), ".svelte-kit/ should be removed");
    assert!(
        !mc_fe_svelte.exists(),
        "frontend/.svelte-kit/ should be removed"
    );
    assert!(
        !mc_fe_vite.exists(),
        "frontend/node_modules/.vite/ should be removed"
    );
    assert!(
        !gone_target.exists(),
        "deleted-upstream target/ should be removed"
    );
    assert!(
        !deep_target.exists(),
        "git-worktree-list depth-4 target/ should be removed"
    );
    assert_eq!(stats.targets_removed.count(), 5);
    assert_eq!(stats.frontend_caches_removed.count(), 3);

    // Left alone (dirty, busy, unmerged, or default branch; all 1h old < 24h idle).
    assert!(
        dirty_target.exists(),
        "dirty merged worktree must be left alone"
    );
    assert!(
        busy_target.exists(),
        "busy merged worktree must be left alone"
    );
    assert!(
        unmerged_target.exists(),
        "unmerged worktree must be left alone"
    );
    assert!(
        main_target.exists(),
        "default branch worktree must be left alone"
    );
}

#[test]
fn node_modules_over_500k_entries_still_cleans_merged_worktree_target() {
    let fx = TestFixture::new("huge-node-modules");
    let projects = fx.projects_dir();
    let one_hour_ago_ns = fx.now_ns.as_i128() - 3600 * NANOS_PER_SECOND;

    let repo_container = projects.as_path().join("misc").join("huge-repo");
    let bare_dir = repo_container.join(".bare");
    fs::create_dir_all(&bare_dir).expect("mkdir .bare");
    run_git(&bare_dir, &["init", "--bare"]);
    fs::write(repo_container.join(".git"), "gitdir: ./.bare\n").expect("write .git");

    let main_wt = repo_container.join("main");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "--orphan",
            "-b",
            "main",
            main_wt.to_str().expect("utf8"),
        ],
    );
    fs::write(main_wt.join(".gitignore"), "target/\nnode_modules/\n").expect("write .gitignore");
    fs::write(main_wt.join("Cargo.toml"), "[package]\nname = \"huge\"\n")
        .expect("write Cargo.toml");
    run_git(&main_wt, &["add", "."]);
    run_git(&main_wt, &["commit", "-m", "init"]);

    let wt_merged = repo_container.join("wt-merged");
    run_git(
        &repo_container,
        &[
            "worktree",
            "add",
            "-b",
            "feat-huge",
            wt_merged.to_str().expect("utf8"),
            "main",
        ],
    );
    let target = populate_cargo_target(&wt_merged, one_hour_ago_ns);

    // Populate > 500,000 real directory entries inside `node_modules/` using 500 subdirs
    // x 1,001 hardlinks each (500,500 file entries + 500 subdirs = 501,000 entries, only 1,000 inodes).
    let node_modules = wt_merged.join("node_modules");
    fs::create_dir_all(&node_modules).expect("mkdir node_modules");
    for dir_idx in 0..500u32 {
        let pkg_dir = node_modules.join(format!("pkg-{dir_idx:03}"));
        fs::create_dir(&pkg_dir).expect("mkdir pkg");
        let seed = pkg_dir.join("f0");
        fs::write(&seed, b"").expect("write seed");
        for file_idx in 1..1001u32 {
            fs::hard_link(&seed, pkg_dir.join(format!("f{file_idx}"))).expect("hardlink");
        }
    }

    let config = UserPhaseConfig {
        projects_dir: &projects,
        watch_path: projects.as_abs(),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::Apply,
        now_ns: fx.now_ns,
        deadline: Instant::now() + Duration::from_secs(60),
        processes: &NO_PROCESSES,
    };
    let stats = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);

    assert!(
        stats.errors.is_empty(),
        "expected no scan errors: {:?}",
        stats.errors
    );
    assert!(
        !target.exists(),
        "merged worktree target/ must be removed despite >500k node_modules entries"
    );
    assert!(
        node_modules.is_dir(),
        "node_modules itself must remain untouched"
    );
    assert_eq!(stats.targets_removed.count(), 1);
}

#[test]
fn tmp_mutants_cleanup_respects_3h_age_and_open_files() {
    let fx = TestFixture::new("tmp-mutants");
    let tmp_dir = fx
        .root
        .join_relative(Path::new("fake-tmp"))
        .expect("fake-tmp");
    fs::create_dir_all(tmp_dir.as_path()).expect("mkdir fake-tmp");

    let four_hours_ago_ns = fx.now_ns.as_i128() - 4 * 3600 * NANOS_PER_SECOND;
    let one_hour_ago_ns = fx.now_ns.as_i128() - 3600 * NANOS_PER_SECOND;

    // 1. Old `/tmp/cargo-mutants-*` (4h old, not open) => remove.
    let old_mutants = tmp_dir.as_path().join("cargo-mutants-abc123");
    fs::create_dir_all(&old_mutants).expect("mkdir old_mutants");
    let old_mutants_file = old_mutants.join("out.log");
    fs::write(&old_mutants_file, "mutant output").expect("write out.log");
    set_mtime_ns(&old_mutants_file, four_hours_ago_ns);
    set_mtime_ns(&old_mutants, four_hours_ago_ns);

    // 2. Old `/tmp/*-mutants-target` (4h old, not open) => remove.
    let old_mutants_target = tmp_dir.as_path().join("elo-mutants-target");
    fs::create_dir_all(&old_mutants_target).expect("mkdir old_mutants_target");
    let old_target_file = old_mutants_target.join("artifact.rlib");
    fs::write(&old_target_file, vec![b'm'; 4096]).expect("write artifact");
    set_mtime_ns(&old_target_file, four_hours_ago_ns);
    set_mtime_ns(&old_mutants_target, four_hours_ago_ns);

    // 3. Recent `/tmp/cargo-mutants-*` (1h old < 3h) => keep.
    let fresh_mutants = tmp_dir.as_path().join("cargo-mutants-fresh");
    fs::create_dir_all(&fresh_mutants).expect("mkdir fresh_mutants");
    set_mtime_ns(&fresh_mutants, one_hour_ago_ns);

    // 4. Old `/tmp/*-mutants-target` (4h old) with an open file held by another process => keep.
    let open_mutants = tmp_dir.as_path().join("lune-mutants-target");
    fs::create_dir_all(&open_mutants).expect("mkdir open_mutants");
    let held_file = open_mutants.join("lock.fd");
    fs::write(&held_file, "open").expect("write lock.fd");
    set_mtime_ns(&held_file, four_hours_ago_ns);
    set_mtime_ns(&open_mutants, four_hours_ago_ns);

    // Its `cwd` is elsewhere, so only the open file says that the directory is in use.
    let processes = NO_PROCESSES
        .with(100, 1, "cargo mutants", fx.root.as_path())
        .holding(&held_file);

    // 5. Unrelated old directory => keep.
    let unrelated = tmp_dir.as_path().join("other-cache");
    fs::create_dir_all(&unrelated).expect("mkdir unrelated");
    set_mtime_ns(&unrelated, four_hours_ago_ns);

    let stats = clean_nix_tmp_dirs(
        &tmp_dir,
        tmp_dir.as_abs(),
        AgeDurationNs::DEFAULT_TMP,
        AgeDurationNs::DEFAULT_MUTANTS_TMP,
        DEFAULT_AGE_STRATEGY,
        CleanupMode::Apply,
        fx.now_ns,
        None,
        0,
        &processes,
    );

    assert!(
        stats.errors.is_empty(),
        "unexpected errors: {:?}",
        stats.errors
    );
    assert_eq!(stats.dirs_removed.count(), 2);
    assert_eq!(stats.dirs_skipped_recent_count, 1);
    assert_eq!(stats.dirs_skipped_active_count, 1);
    assert!(!old_mutants.exists());
    assert!(!old_mutants_target.exists());
    assert!(fresh_mutants.exists());
    assert!(open_mutants.exists());
    assert!(unrelated.exists());
}

#[test]
fn high_usage_idle_drop_and_partial_failure_exit_code() {
    let pct_85 = DiskPercent::try_new(85).expect("85%");
    let pct_90 = DiskPercent::try_new(90).expect("90%");
    let pct_91 = DiskPercent::try_new(91).expect("91%");
    let pct_100 = DiskPercent::try_new(100).expect("100%");
    let explicit_48h = AgeDurationNs::from_hours_f64("--target-age-hours", 48.0).expect("48h");

    assert_eq!(
        effective_target_age(TargetAgePolicy::AdaptiveDefault, pct_85),
        AgeDurationNs::DEFAULT_TARGET
    );
    assert_eq!(
        effective_target_age(TargetAgePolicy::AdaptiveDefault, pct_90),
        AgeDurationNs::DEFAULT_TARGET
    );
    assert_eq!(
        effective_target_age(TargetAgePolicy::AdaptiveDefault, pct_91),
        AgeDurationNs::HIGH_USAGE_TARGET
    );
    assert_eq!(
        effective_target_age(TargetAgePolicy::AdaptiveDefault, pct_100),
        AgeDurationNs::HIGH_USAGE_TARGET
    );
    assert_eq!(
        effective_target_age(TargetAgePolicy::Explicit(explicit_48h), pct_100),
        explicit_48h
    );

    // Clean runs and partial failures exit 0 (failures are logged); only total failure exits 1.
    assert_eq!(decide_run_exit_code(RunErrorSeverity::None), 0);
    assert_eq!(decide_run_exit_code(RunErrorSeverity::PartialFailure), 0);
    assert_eq!(decide_run_exit_code(RunErrorSeverity::TotalFailure), 1);
}

#[test]
fn git_worktree_anchoring_rejects_parent_escape_and_symlinked_ancestors() {
    let fx = TestFixture::new("git-anchor-security");
    let projects = fx.projects_dir();
    let repo_dir = NonRootAbsPath::from_absolute(&projects.as_path().join("repo")).expect("repo");
    fs::create_dir_all(repo_dir.as_path()).expect("mkdir repo");

    // Outside directory reachable via `..` or via a symlink inside `Projects`.
    let outside = fx.root.as_path().join("outside-secret");
    fs::create_dir_all(&outside).expect("mkdir outside");
    let escape_via_dotdot = format!("{}/repo/../../outside-secret", projects.display());

    let symlink_parent = projects.as_path().join("link-parent");
    symlink(&outside, &symlink_parent).expect("symlink link-parent");
    let outside_child = outside.join("real-subdir");
    fs::create_dir_all(&outside_child).expect("mkdir real-subdir");
    let escape_via_symlink = format!("{}/link-parent/real-subdir", projects.display());

    let safe_wt = projects.as_path().join("repo").join("wt-safe");
    fs::create_dir_all(&safe_wt).expect("mkdir wt-safe");

    let oid = "0123456789abcdef0123456789abcdef01234567";
    let porcelain = format!(
        "worktree {escape_via_dotdot}\nHEAD {oid}\nbranch refs/heads/feat-dotdot\n\n\
         worktree {escape_via_symlink}\nHEAD {oid}\nbranch refs/heads/feat-sym\n\n\
         worktree {}\nHEAD {oid}\nbranch refs/heads/feat-safe\n\n",
        safe_wt.display()
    );

    let parsed = git::parse_worktree_porcelain(&porcelain, &repo_dir, &projects, None);
    assert_eq!(parsed.len(), 1);
    let wt = parsed.first().expect("one parsed worktree");
    assert_eq!(wt.path.as_path(), safe_wt.as_path());
    assert_eq!(wt.branch.as_deref(), Some("feat-safe"));
    assert_eq!(wt.head_oid.as_deref(), Some(oid));
}

#[test]
fn git_clean_ignores_show_untracked_no_and_branch_tag_collision_and_head_toctou() {
    let fx = TestFixture::new("git-edge-cases");
    let projects = fx.projects_dir();
    let one_hour_ago_ns = fx.now_ns.as_i128() - 3600 * NANOS_PER_SECOND;

    let repo_dir = projects.as_path().join("misc").join("edge-repo");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join(".gitignore"), "target/\n").expect("write .gitignore");
    fs::write(repo_dir.join("Cargo.toml"), "[package]\nname = \"edge\"\n")
        .expect("write Cargo.toml");
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    // 1. Worktree with `status.showUntrackedFiles = no` and an untracked file must be dirty.
    let wt_untracked = projects.as_path().join("misc").join("wt-untracked");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "feat-untracked",
            wt_untracked.to_str().expect("utf8"),
            "main",
        ],
    );
    run_git(&repo_dir, &["config", "status.showUntrackedFiles", "no"]);
    fs::write(wt_untracked.join("wip.rs"), "fn wip() {}\n").expect("write wip.rs");
    let untracked_target = populate_cargo_target(&wt_untracked, one_hour_ago_ns);

    // 2. Merged branch whose name collides with a tag must still be recognized as merged.
    let wt_tag_collide = projects.as_path().join("misc").join("wt-tag-collide");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "release-1",
            wt_tag_collide.to_str().expect("utf8"),
            "main",
        ],
    );
    run_git(&repo_dir, &["tag", "release-1"]);
    let collide_target = populate_cargo_target(&wt_tag_collide, one_hour_ago_ns);

    // 3. Merged worktree that receives a new commit between scan and apply must be skipped!
    let wt_toctou = projects.as_path().join("misc").join("wt-toctou");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "feat-toctou",
            wt_toctou.to_str().expect("utf8"),
            "main",
        ],
    );
    let toctou_target = populate_cargo_target(&wt_toctou, one_hour_ago_ns);

    // Scan first while `wt_toctou` is merged and clean.
    let scan_config = ProjectScanConfig {
        now_ns: fx.now_ns,
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
    };
    let scan = scan_projects(&projects, &scan_config, &NO_PROCESSES);

    // Untracked worktree must NOT be in scan candidates despite `status.showUntrackedFiles = no`.
    assert!(
        !scan
            .target_candidates
            .iter()
            .any(|c| c.path.as_path() == untracked_target.as_path()),
        "worktree with untracked file must not be treated as clean"
    );
    assert!(
        scan.target_candidates
            .iter()
            .any(|c| c.path.as_path() == collide_target.as_path()),
        "merged branch colliding with tag name must still be detected"
    );
    assert!(
        scan.target_candidates
            .iter()
            .any(|c| c.path.as_path() == toctou_target.as_path()),
        "merged clean worktree should be scanned before TOCTOU commit"
    );

    // Commit new unmerged work on `wt_toctou` AFTER scan and BEFORE apply (`git status` stays clean).
    fs::write(wt_toctou.join("new_feature.rs"), "fn fresh() {}\n").expect("write new_feature.rs");
    run_git(&wt_toctou, &["add", "new_feature.rs"]);
    run_git(&wt_toctou, &["commit", "-m", "new unmerged commit"]);

    let cutoffs = UserCleanupCutoffs::new(fx.now_ns, AgeDurationNs::DEFAULT_RESULT);
    let stats = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &scan,
        &[],
        NixGcAgeDays::DEFAULT,
        DEFAULT_AGE_STRATEGY,
        cutoffs,
        Instant::now() + Duration::from_secs(60),
        &NO_PROCESSES,
    );
    assert!(
        stats.errors.is_empty(),
        "unexpected errors: {:?}",
        stats.errors
    );
    assert!(
        !collide_target.exists(),
        "tag-colliding merged target should be cleaned"
    );
    assert!(
        untracked_target.exists(),
        "untracked worktree target must remain"
    );
    assert!(
        toctou_target.exists(),
        "worktree with new commit after scan must be skipped at apply time"
    );
}

#[test]
fn vite_deps_recent_file_and_nested_unmerged_git_repo_are_preserved() {
    let fx = TestFixture::new("vite-deps-and-nested-repo");
    let projects = fx.projects_dir();
    let old_mtime_ns = fx.now_ns.as_i128() - 48 * 3600 * NANOS_PER_SECOND;
    let recent_mtime_ns = fx.now_ns.as_i128() - 30 * 60 * NANOS_PER_SECOND;
    let one_hour_ago_ns = fx.now_ns.as_i128() - 3600 * NANOS_PER_SECOND;

    // 1. Standalone project with an old `node_modules/.vite/deps/` dir whose `_metadata.json`
    //    was updated in place 30m ago (so `.vite` and `.vite/deps` dir mtimes stay 48h old!).
    let web_app = projects.as_path().join("web-app");
    let vite_dir = web_app.join("node_modules").join(".vite");
    let vite_deps = vite_dir.join("deps");
    fs::create_dir_all(&vite_deps).expect("mkdir .vite/deps");
    fs::write(web_app.join("package.json"), "{}\n").expect("write package.json");
    let vite_meta = vite_deps.join("_metadata.json");
    fs::write(&vite_meta, "{\"hash\":\"abc\"}\n").expect("write _metadata.json");
    set_mtime_ns(&vite_meta, recent_mtime_ns);
    set_mtime_ns(&vite_deps, old_mtime_ns);
    set_mtime_ns(&vite_dir, old_mtime_ns);

    // 2. Outer merged worktree containing an independent inner git repo at `backend/`
    //    that is on an unmerged branch => `backend/target` must NOT be claimed by outer worktree.
    let outer_repo = projects.as_path().join("org").join("outer");
    fs::create_dir_all(&outer_repo).expect("mkdir outer");
    run_git(&outer_repo, &["init", "-b", "main"]);
    fs::write(outer_repo.join(".gitignore"), "target/\nbackend/\n").expect("write .gitignore");
    fs::write(
        outer_repo.join("Cargo.toml"),
        "[package]\nname = \"outer\"\n",
    )
    .expect("write Cargo.toml");
    run_git(&outer_repo, &["add", "."]);
    run_git(&outer_repo, &["commit", "-m", "init outer"]);

    let wt_outer = projects.as_path().join("org").join("wt-outer-merged");
    run_git(
        &outer_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat-outer",
            wt_outer.to_str().expect("utf8"),
            "main",
        ],
    );
    let outer_target = populate_cargo_target(&wt_outer, one_hour_ago_ns);

    // Independent nested git repo at `wt-outer-merged/backend` on an unmerged branch.
    let inner_backend = wt_outer.join("backend");
    fs::create_dir_all(&inner_backend).expect("mkdir backend");
    run_git(&inner_backend, &["init", "-b", "main"]);
    fs::write(inner_backend.join(".gitignore"), "target/\n").expect("write inner .gitignore");
    fs::write(
        inner_backend.join("Cargo.toml"),
        "[package]\nname = \"inner\"\n",
    )
    .expect("write inner Cargo.toml");
    run_git(&inner_backend, &["add", "."]);
    run_git(&inner_backend, &["commit", "-m", "init inner"]);
    run_git(&inner_backend, &["checkout", "-b", "feat-inner-unmerged"]);
    fs::write(inner_backend.join("wip.txt"), "unmerged\n").expect("write inner wip");
    run_git(&inner_backend, &["add", "wip.txt"]);
    run_git(&inner_backend, &["commit", "-m", "inner wip"]);
    let inner_target = populate_cargo_target(&inner_backend, one_hour_ago_ns);

    let config = UserPhaseConfig {
        projects_dir: &projects,
        watch_path: projects.as_abs(),
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
        nix_gc_age_days: NixGcAgeDays::DEFAULT,
        mode: CleanupMode::Apply,
        now_ns: fx.now_ns,
        deadline: Instant::now() + Duration::from_secs(60),
        processes: &NO_PROCESSES,
    };
    let stats = run_user_phase_in_process(&tester_user(), fx.root.as_abs(), &config);
    assert!(
        stats.errors.is_empty(),
        "unexpected errors: {:?}",
        stats.errors
    );

    assert!(
        vite_dir.exists(),
        "recently updated node_modules/.vite/deps/_metadata.json must prevent deletion"
    );
    assert!(
        !outer_target.exists(),
        "merged outer worktree's own target/ should be cleaned"
    );
    assert!(
        inner_target.exists(),
        "unmerged nested git repo's backend/target/ must be preserved"
    );
}

/// The badge of the running flow at `path`, or `None` if it is stopped, merged or not listed.
fn running_badge<'a>(
    flows: &'a std::collections::HashMap<std::path::PathBuf, FlowState>,
    path: &str,
) -> Option<&'a str> {
    match flows.get(Path::new(path)) {
        Some(FlowState::Running(badge)) => Some(badge),
        Some(FlowState::Merged | FlowState::Stopped) | None => None,
    }
}

#[test]
fn lune_flow_list_accepts_github_quota_with_and_without_reset_times() {
    for quota in [
        "github: GraphQL 4697/5000 · REST 4984/5000",
        "github: GraphQL 4982/5000 (resets in 22m 5s) · REST 4934/5000 (resets in 41m 58s)",
    ] {
        let sample = format!(
            "flows: default\n\
             {quota}\n\
             /home/lorenzo/Projects/misc/cdk/bls  review (unattended)  reviewed\n\
             /projects/running  default (unattended)  3/3 CI\n\
             /projects/queued  default (unattended)  codex  queued\n\
             /projects/done  review (unattended)  claude  fixed\n"
        );
        let flows = parse_lune_flow_list(&sample).expect("parse quota and flow rows");
        assert_eq!(running_badge(&flows, "/projects/running"), Some("3/3 CI"));
        assert_eq!(running_badge(&flows, "/projects/queued"), Some("queued"));
        assert!(running_badge(&flows, "/home/lorenzo/Projects/misc/cdk/bls").is_none());
        assert!(running_badge(&flows, "/projects/done").is_none());
    }
}

#[test]
fn lune_flow_list_preserves_full_badges_with_and_without_an_agent() {
    for agent in ["", "agy  ", "claude  ", "codex  ", "pi  ", "unknown  "] {
        let sample = format!(
            "/projects/running  default (interactive)  {agent}1/3 review  paused\n\
             /projects/future  default (unattended)  {agent}new status (CI)  merged\n\
             /projects/paused  default (unattended)  {agent}GitHub rate limit\n"
        );
        let flows = parse_lune_flow_list(&sample).expect("parse full badges");
        assert_eq!(
            running_badge(&flows, "/projects/running"),
            Some("1/3 review  paused")
        );
        assert_eq!(
            running_badge(&flows, "/projects/future"),
            Some("new status (CI)  merged")
        );
        assert!(running_badge(&flows, "/projects/paused").is_none());
    }
}

#[test]
fn lune_flow_list_rejects_an_unresolved_worktree_among_mapped_paths() {
    let sample = "flows: default\n\
                  /projects/done  default (unattended)  codex  merged\n\
                  worktree 0123456789abcdef  default (unattended)  codex  3/3 CI\n";
    let error = parse_lune_flow_list(sample).expect_err("one missing path invalidates the probe");
    assert!(error.contains("0123456789abcdef"), "{error}");
}

#[test]
fn lune_probe_fails_closed_when_lune_cannot_load_worktree_paths() {
    let fixture = TestFixture::new("lune-no-paths");
    let lune = fixture.root.as_path().join("lune");
    fs::write(
        &lune,
        "#!/bin/sh\n\
         echo 'lune: worktrees are named by their ids, as lookup failed' >&2\n\
         echo 'worktree 0123456789abcdef  default (unattended)  codex  1/3 implement'\n",
    )
    .expect("write fake lune");
    chmod(&lune, 0o755);
    assert!(matches!(
        crate::lune::query_flows_with_bin(&lune),
        LuneFlows::ProbeFailed(reason) if reason.contains("lookup failed")
    ));
}

#[test]
fn lune_flow_list_rejects_broken_absolute_rows_even_after_unknown_headers() {
    for row in [
        "/projects/broken",
        "/projects/broken  only-two-cols",
        "/projects/broken    1/3 implement",
        "/projects/broken    codex  1/3 implement",
        "/projects/broken  path  default (unattended)  codex  1/3 implement",
        "/projects/broken  path (copy)  default (unattended)  codex  1/3 implement",
        "/projects/broken   default (unattended)  1/3 implement",
        "/projects/broken  default (unattended)    paused",
        "/projects/broken  default (unattended)  ",
        "/projects/broken  default (unattended)  \t",
        "/projects/broken  default (unattended)  codex  ",
        "/projects/broken  default (unattended)  future-agent  ",
    ] {
        let sample = format!("future: new header\n{row}\n");
        let error = parse_lune_flow_list(&sample).expect_err("a broken row must fail closed");
        assert!(error.contains("/projects/broken"), "{error}");
    }
}

#[test]
fn lune_flow_list_parser_distinguishes_running_from_paused_and_done_and_fails_closed() {
    let sample = "\
flows: default
/home/lorenzo/Projects/misc/hohoyou/issue-125  default (unattended)  3/3 in line
  waiting its turn to land: !50 lands first
/home/lorenzo/Projects/misc/lune/issue-1252  default (unattended)  1/3 implement
/home/lorenzo/Projects/misc/homelab/issue-642  default (unattended)  2/3 review
/home/lorenzo/Projects/misc/garimpo/issue-74  default (unattended)  3/3 CI
/home/lorenzo/Projects/misc/hohoyou/issue-6  default (unattended)  3/3 rebase
/home/lorenzo/Projects/misc/elo/issue-181  default (unattended)  paused
  you paused it at land; resume when ready
/home/lorenzo/Projects/misc/cdk/ws-limits-core  review (unattended)  reviewed
/home/lorenzo/Projects/misc/hohoyou/issue-67  default (unattended)  rebase failed
  GraphQL rate limit exceeded
/home/lorenzo/Projects/misc/hohoyou/fix-main-samples  default (unattended)  pull request closed
/home/lorenzo/Projects/misc/other/future-stage  default (unattended)  brand new running state
";

    let flows = parse_lune_flow_list(sample).expect("parse sample lune flow list");
    assert_eq!(
        running_badge(&flows, "/home/lorenzo/Projects/misc/hohoyou/issue-125"),
        Some("3/3 in line")
    );
    assert_eq!(
        running_badge(&flows, "/home/lorenzo/Projects/misc/lune/issue-1252"),
        Some("1/3 implement")
    );
    assert_eq!(
        running_badge(&flows, "/home/lorenzo/Projects/misc/homelab/issue-642"),
        Some("2/3 review")
    );
    assert_eq!(
        running_badge(&flows, "/home/lorenzo/Projects/misc/garimpo/issue-74"),
        Some("3/3 CI")
    );
    assert_eq!(
        running_badge(&flows, "/home/lorenzo/Projects/misc/hohoyou/issue-6"),
        Some("3/3 rebase")
    );
    // Unrecognized future badge fails closed as active.
    assert_eq!(
        running_badge(&flows, "/home/lorenzo/Projects/misc/other/future-stage"),
        Some("brand new running state")
    );

    // Paused, reviewed, failed, and closed flows must NOT block cleanup.
    for inactive in [
        "/home/lorenzo/Projects/misc/elo/issue-181",
        "/home/lorenzo/Projects/misc/cdk/ws-limits-core",
        "/home/lorenzo/Projects/misc/hohoyou/issue-67",
        "/home/lorenzo/Projects/misc/hohoyou/fix-main-samples",
    ] {
        assert!(
            running_badge(&flows, inactive).is_none(),
            "inactive flow should not be marked active: {inactive}"
        );
    }

    assert!(is_flow_badge_running("1/3 implement"));
    assert!(is_flow_badge_running("3/3 CI"));
    assert!(is_flow_badge_running("unknown future badge"));
    assert!(!is_flow_badge_running("paused"));
    assert!(!is_flow_badge_running("reviewed"));
    assert!(!is_flow_badge_running("merged"));
    assert!(!is_flow_badge_running("rebase failed"));
    assert!(!is_flow_badge_running("GitHub rate limit"));
    assert!(!is_flow_badge_running("trust prompt"));
    assert!(!is_flow_badge_running("network failed"));

    // Empty and "no active flows" succeed with an empty map.
    assert!(
        parse_lune_flow_list("flows: default\nno active flows\n")
            .expect("empty list")
            .is_empty()
    );

    // Unrecognized headers may have several columns.
    assert!(
        parse_lune_flow_list("relative/path  default (unattended)  1/3 implement\n")
            .expect("ignore non-absolute line")
            .is_empty()
    );
}

#[test]
fn pressure_mode_ranks_largest_lru_first_regardless_of_age_and_protects_flows_and_editors() {
    let fx = TestFixture::new("pressure-lru");
    let projects = fx.projects_dir();
    let ten_mins_ago = fx.now_ns.as_i128() - 10 * 60 * NANOS_PER_SECOND;
    let one_hour_ago = fx.now_ns.as_i128() - 3600 * NANOS_PER_SECOND;
    let six_hours_ago = fx.now_ns.as_i128() - 6 * 3600 * NANOS_PER_SECOND;
    let thirty_days_ago = fx.now_ns.as_i128() - 30 * 86_400 * NANOS_PER_SECOND;

    let repo_dir = projects.as_path().join("misc").join("demo");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join(".gitignore"), "target/\n").expect("write .gitignore");
    fs::write(repo_dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n")
        .expect("write Cargo.toml");
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let make_wt = |name: &str, branch: &str, payload_bytes: usize, mtime_ns: i128| {
        let wt = projects.as_path().join("misc").join(name);
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                wt.to_str().expect("utf8"),
                "main",
            ],
        );
        // Make each branch unmerged so pressure LRU ranking is tested directly.
        fs::write(wt.join("wip.txt"), format!("{branch}\n")).expect("write wip");
        run_git(&wt, &["add", "wip.txt"]);
        run_git(&wt, &["commit", "-m", branch]);
        let target = populate_cargo_target(&wt, mtime_ns);
        let blob = target.join("debug").join("blob.bin");
        fs::write(&blob, vec![b'x'; payload_bytes]).expect("write blob");
        set_tree_mtime_ns(&target, mtime_ns);
        (wt, target)
    };

    // 1. Large + 6h idle: highest pressure score (size * idle_secs).
    let (_wt_big_old, target_big_old) =
        make_wt("wt-big-old", "feat-big-old", 512 * 1024, six_hours_ago);
    // 2. Slightly larger + 1h idle: lower score than 6h-old big dir.
    let (_wt_bigger_newer, target_bigger_newer) = make_wt(
        "wt-bigger-newer",
        "feat-bigger-newer",
        640 * 1024,
        one_hour_ago,
    );
    // 3. Fresh 10m-old build: STILL eligible under pressure (whatever its age!).
    let (_wt_fresh, target_fresh) = make_wt("wt-fresh", "feat-fresh", 256 * 1024, ten_mins_ago);
    // 4. Tiny 30-day-old target: included, ordered by size * idle_secs.
    let (_wt_tiny_ancient, target_tiny_ancient) = make_wt(
        "wt-tiny-ancient",
        "feat-tiny-ancient",
        4096,
        thirty_days_ago,
    );
    // 5. Worktree with a running `lune` flow (even with no local process) => MUST skip.
    let (wt_running_flow, target_running_flow) = make_wt(
        "wt-running-flow",
        "feat-running-flow",
        1024 * 1024,
        six_hours_ago,
    );
    // 6. Worktree with an open shell (`cwd` inside worktree) => MUST skip.
    let (wt_open_shell, target_open_shell) = make_wt(
        "wt-open-shell",
        "feat-open-shell",
        1024 * 1024,
        six_hours_ago,
    );

    let processes = NO_PROCESSES.with(100, 1, "bash scripts/dev", &wt_open_shell);

    let mut flow_states = std::collections::HashMap::new();
    flow_states.insert(
        wt_running_flow.clone(),
        FlowState::Running("3/3 CI".to_string()),
    );
    let active_flows = LuneFlows::Listed(flow_states);

    let pressure_strategy = CleanupStrategy::Pressure {
        target_free_bytes: 150 * 1024 * 1024 * 1024,
        threshold: ThresholdPercent::DEFAULT,
        emergency: EmergencyFloor::Disarmed,
    };
    let scan = scan_projects_with_flows(
        &projects,
        &ProjectScanConfig {
            now_ns: fx.now_ns,
            result_age: AgeDurationNs::DEFAULT_RESULT,
            strategy: pressure_strategy,
        },
        &active_flows,
        &processes,
    );

    let candidate_paths: Vec<&Path> = scan
        .target_candidates
        .iter()
        .map(|c| c.path.as_path())
        .collect();
    assert!(
        !candidate_paths.contains(&target_running_flow.as_path()),
        "running lune flow worktree must never be a candidate"
    );
    assert!(
        !candidate_paths.contains(&target_open_shell.as_path()),
        "worktree with open shell must never be a candidate"
    );
    assert!(
        candidate_paths.contains(&target_fresh.as_path()),
        "fresh 10m-old worktree must be eligible under pressure"
    );
    // `wt-big-old` (512 KiB * 6h) must rank ahead of `wt-bigger-newer` (640 KiB * 1h)
    // and ahead of `wt-fresh` (256 KiB * 10m).
    let pos_big_old = candidate_paths
        .iter()
        .position(|p| *p == target_big_old.as_path())
        .expect("target_big_old present");
    let pos_bigger_newer = candidate_paths
        .iter()
        .position(|p| *p == target_bigger_newer.as_path())
        .expect("target_bigger_newer present");
    let pos_fresh = candidate_paths
        .iter()
        .position(|p| *p == target_fresh.as_path())
        .expect("target_fresh present");
    assert!(
        pos_big_old < pos_bigger_newer,
        "large 6h-old target should rank ahead of slightly larger 1h-old target: {candidate_paths:?}"
    );
    assert!(
        pos_bigger_newer < pos_fresh,
        "1h-old target should rank ahead of 10m-old smaller target: {candidate_paths:?}"
    );
    assert!(
        candidate_paths.contains(&target_tiny_ancient.as_path()),
        "ancient target should also be included"
    );
    assert_eq!(scan.targets_skipped_active_count, 2);

    // Fail-closed: if `lune flow list` probe failed, all worktree targets must be skipped.
    let failed_scan = scan_projects_with_flows(
        &projects,
        &ProjectScanConfig {
            now_ns: fx.now_ns,
            result_age: AgeDurationNs::DEFAULT_RESULT,
            strategy: pressure_strategy,
        },
        &LuneFlows::ProbeFailed("luned socket timeout".to_string()),
        &processes,
    );
    assert!(
        failed_scan.target_candidates.is_empty(),
        "failed lune flow probe must fail closed and skip all worktree targets"
    );
}

#[test]
fn free_space_target_gib_and_simulation_trigger_and_stop_precisely() {
    let gib = 1024 * 1024 * 1024_u64;
    let target_150 = TargetFreeGib::try_from_i64(150).expect("150 GiB");

    // 2 TiB disk with 120 GiB free (94% free? No: 1880 used / 2000 usable = 94%, or 1000 used + 120 free = 90%).
    // Test a 2 TiB disk at 10% used? Wait: 1900 used + 100 avail = 95% used.
    // Test a 2 TiB disk with 1800 GiB used + 140 GiB free: 93% used, < 150 GiB target -> pressure.
    // Test a 2 TiB disk with 1400 GiB used + 140 GiB free -> 140 GiB < 150 GiB target even if threshold=95!
    let high_thresh = ThresholdPercent::try_from_i64(95).expect("95%");
    let under_gib_floor = DiskUsage {
        path: AbsPath::root(),
        device_id: 1,
        used_bytes: 1400 * gib,
        available_bytes: 140 * gib,
        used_percent: DiskPercent::try_new(91).expect("91%"),
    };
    let computed_target = compute_target_free_bytes(&under_gib_floor, high_thresh, target_150);
    assert_eq!(computed_target, 150 * gib);
    assert!(!is_free_space_target_met(
        &under_gib_floor,
        high_thresh,
        computed_target
    ));
    assert!(matches!(
        decide_trigger(&under_gib_floor, high_thresh, target_150, false),
        TriggerDecision::RunPressure {
            target_free_bytes,
            ..
        } if target_free_bytes == 150 * gib
    ));

    // After freeing 12 GiB -> 152 GiB free >= 150 GiB and 91% -> 91% < 95% -> target met!
    let after_free = under_gib_floor.simulate_freed(12 * gib);
    assert_eq!(after_free.available_bytes, 152 * gib);
    assert!(is_free_space_target_met(
        &after_free,
        high_thresh,
        computed_target
    ));

    // Pressure-mode `/tmp/*mutants*` removes recent non-busy mutants dir while keeping recent nix-shell.*.
    let fx = TestFixture::new("pressure-tmp-mutants");
    let tmp_dir = fx
        .root
        .join_relative(Path::new("fake-tmp"))
        .expect("fake-tmp");
    fs::create_dir_all(tmp_dir.as_path()).expect("mkdir fake-tmp");
    let ten_mins_ago = fx.now_ns.as_i128() - 10 * 60 * NANOS_PER_SECOND;

    let fresh_mutants = tmp_dir.as_path().join("cargo-mutants-recent");
    fs::create_dir_all(&fresh_mutants).expect("mkdir fresh_mutants");
    set_mtime_ns(&fresh_mutants, ten_mins_ago);

    let fresh_nix = tmp_dir.as_path().join("nix-shell.recent");
    fs::create_dir_all(&fresh_nix).expect("mkdir fresh_nix");
    set_mtime_ns(&fresh_nix, ten_mins_ago);

    let pressure_strategy = CleanupStrategy::Pressure {
        target_free_bytes: u64::MAX,
        threshold: ThresholdPercent::DEFAULT,
        emergency: EmergencyFloor::Disarmed,
    };
    let stats = clean_nix_tmp_dirs(
        &tmp_dir,
        tmp_dir.as_abs(),
        AgeDurationNs::DEFAULT_TMP,
        AgeDurationNs::DEFAULT_MUTANTS_TMP,
        pressure_strategy,
        CleanupMode::Apply,
        fx.now_ns,
        None,
        0,
        &NO_PROCESSES,
    );
    assert!(
        !fresh_mutants.exists(),
        "pressure mode cleans non-busy mutants dirs regardless of age"
    );
    assert!(
        fresh_nix.exists(),
        "recent nix-shell.* must still respect tmp_age"
    );
    assert_eq!(stats.dirs_removed.count(), 1);
    assert_eq!(stats.dirs_skipped_recent_count, 1);
}

#[test]
fn review_regressions_lune_limit_fail_closed_simulation_and_deadline() {
    let fx = TestFixture::new("review-regressions");

    // 1. `parse_lune_flow_list` at `LUNE_FLOWS_MAX - 1` plus a symlinked worktree
    //    (which needs 2 entries: raw + canonical) must return `Err` rather than panicking.
    let real_wt = fx.root.as_path().join("real-wt");
    let link_wt = fx.root.as_path().join("link-wt");
    fs::create_dir_all(&real_wt).expect("mkdir real-wt");
    symlink(&real_wt, &link_wt).expect("symlink link-wt");

    let mut raw_list = String::from("flows: default\n");
    for i in 0..(LUNE_FLOWS_MAX - 1) {
        raw_list.push_str(&format!(
            "/nonexistent/flow-{i}  default (unattended)  1/3 implement\n"
        ));
    }
    raw_list.push_str(&format!(
        "{}  default (unattended)  2/3 review\n",
        link_wt.display()
    ));
    let overflow_err = parse_lune_flow_list(&raw_list)
        .expect_err("symlinked flow pushing the map above LUNE_FLOWS_MAX must fail closed");
    assert!(overflow_err.contains("flows limit"));

    // 2. `LuneProtection` fails closed on non-worktree projects when probe failed,
    //    and protects a subdirectory `lune` flow (e.g. `app/backend` protecting `app/backend/target`).
    let projects = fx.projects_dir();
    let app_dir = projects.as_path().join("plain-app");
    let backend_dir = app_dir.join("backend");
    let backend_target = backend_dir.join("target");
    fs::create_dir_all(backend_target.join("debug")).expect("mkdir backend target");
    fs::write(backend_dir.join("Cargo.toml"), "[package]\nname = \"b\"\n").expect("Cargo.toml");
    fs::write(
        backend_target.join("CACHEDIR.TAG"),
        CACHEDIR_TAG_SIGNATURE_BYTES,
    )
    .expect("CACHEDIR.TAG");
    let old_mtime_ns = fx.now_ns.as_i128() - 72 * 3600 * NANOS_PER_SECOND;
    set_tree_mtime_ns(&backend_target, old_mtime_ns);

    let failed_probe_scan = scan_projects_with_flows(
        &projects,
        &ProjectScanConfig {
            now_ns: fx.now_ns,
            result_age: AgeDurationNs::DEFAULT_RESULT,
            strategy: DEFAULT_AGE_STRATEGY,
        },
        &LuneFlows::ProbeFailed("luned unreachable".to_string()),
        &NO_PROCESSES,
    );
    assert!(
        failed_probe_scan.target_candidates.is_empty(),
        "ProbeFailed must fail closed on non-worktree projects as well"
    );
    assert_eq!(failed_probe_scan.targets_skipped_active_count, 1);

    let sub_flow_list = format!(
        "flows: default\n{}  default (unattended)  1/3 implement\n",
        backend_dir.display()
    );
    let sub_flows =
        LuneFlows::Listed(parse_lune_flow_list(&sub_flow_list).expect("parse subdir flow list"));
    let app_non_root = NonRootAbsPath::from_absolute(&app_dir).expect("app_dir");
    let target_non_root = NonRootAbsPath::from_absolute(&backend_target).expect("backend_target");
    assert_eq!(
        sub_flows.protection_for(&app_non_root, None, Some(&target_non_root), None),
        LuneProtection::ActiveFlow("1/3 implement"),
    );
    let sub_flow_scan = scan_projects_with_flows(
        &projects,
        &ProjectScanConfig {
            now_ns: fx.now_ns,
            result_age: AgeDurationNs::DEFAULT_RESULT,
            strategy: DEFAULT_AGE_STRATEGY,
        },
        &sub_flows,
        &NO_PROCESSES,
    );
    assert!(
        sub_flow_scan.target_candidates.is_empty(),
        "flow rooted in backend/ must protect backend/target"
    );
    assert_eq!(sub_flow_scan.targets_skipped_active_count, 1);

    // 3. `DiskUsage::simulate_freed` preserves usable capacity even if `freed_bytes > used_bytes`.
    let usage = DiskUsage {
        path: AbsPath::root(),
        device_id: 1,
        used_bytes: 100,
        available_bytes: 50,
        used_percent: DiskPercent::try_new(67).expect("67%"),
    };
    let simulated = usage.simulate_freed(500);
    assert_eq!(simulated.used_bytes, 0);
    assert_eq!(simulated.available_bytes, 150);
    assert_eq!(simulated.usable_bytes(), usage.usable_bytes());
    assert_eq!(simulated.used_percent.get(), 0);

    // 4. Dry-run Phase 2a stops immediately when Phase 1's `prior_simulated_freed_bytes`
    //    already satisfies the pressure target.
    let tmp_dir = fx
        .root
        .join_relative(Path::new("dry-tmp-prior"))
        .expect("dry-tmp-prior");
    let stale_mutants = tmp_dir.as_path().join("cargo-mutants-prior");
    fs::create_dir_all(&stale_mutants).expect("mkdir stale_mutants");
    set_mtime_ns(&stale_mutants, old_mtime_ns);
    let current_fs = crate::scan::stat_filesystem(tmp_dir.as_abs()).expect("stat tmp_dir");
    let target_above_now = current_fs
        .available_bytes
        .saturating_add(1024 * 1024)
        .min(current_fs.usable_bytes());
    let prior_enough = current_fs.used_bytes;
    let dry_tmp_stats = clean_nix_tmp_dirs(
        &tmp_dir,
        tmp_dir.as_abs(),
        AgeDurationNs::DEFAULT_TMP,
        AgeDurationNs::DEFAULT_MUTANTS_TMP,
        CleanupStrategy::Pressure {
            target_free_bytes: target_above_now,
            threshold: ThresholdPercent::try_from_i64(100).expect("100%"),
            emergency: EmergencyFloor::Disarmed,
        },
        CleanupMode::DryRun,
        fx.now_ns,
        None,
        prior_enough,
        &NO_PROCESSES,
    );
    assert_eq!(
        dry_tmp_stats.dirs_removed,
        RemovedBatch::None,
        "dry-run Phase 2a must account for prior_simulated_freed_bytes from Phase 1"
    );

    // 5. Exhausted deadline stops `apply_user_cleanup` before deleting candidates.
    let clean_scan = scan_projects_with_flows(
        &projects,
        &ProjectScanConfig {
            now_ns: fx.now_ns,
            result_age: AgeDurationNs::DEFAULT_RESULT,
            strategy: DEFAULT_AGE_STRATEGY,
        },
        &LuneFlows::NoDaemon,
        &NO_PROCESSES,
    );
    assert_eq!(clean_scan.target_candidates.len(), 1);
    let expired_deadline = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let expired_stats = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &clean_scan,
        &[],
        NixGcAgeDays::DEFAULT,
        DEFAULT_AGE_STRATEGY,
        UserCleanupCutoffs::new(fx.now_ns, AgeDurationNs::DEFAULT_RESULT),
        expired_deadline,
        &NO_PROCESSES,
    );
    assert!(expired_stats.has_phase_error);
    assert_eq!(expired_stats.targets_removed, RemovedBatch::None);
    assert!(
        backend_target.exists(),
        "expired deadline must stop before deleting target/"
    );
}

#[test]
fn emergency_floor_arms_only_below_a_nonzero_floor() {
    let gib = 1024 * 1024 * 1024;
    let floor_60 = TargetFreeGib::try_from_i64(60).expect("60 GiB");
    assert_eq!(
        EmergencyFloor::arm(59 * gib, floor_60),
        EmergencyFloor::Armed {
            floor_free_bytes: 60 * gib
        }
    );
    assert_eq!(
        EmergencyFloor::arm(60 * gib, floor_60),
        EmergencyFloor::Disarmed
    );
    assert_eq!(
        EmergencyFloor::arm(0, TargetFreeGib::ZERO),
        EmergencyFloor::Disarmed
    );

    let armed = EmergencyFloor::Armed {
        floor_free_bytes: 60 * gib,
    };
    assert!(!armed.is_met(60 * gib - 1));
    assert!(armed.is_met(60 * gib));
    assert!(EmergencyFloor::Disarmed.is_met(0));
}

#[test]
fn emergency_floor_cli_flags_round_trip_and_reject_misuse() {
    let orch = parse_args_with_user_resolver(
        &os_args(&["--user=tester", "--emergency-free-gib", "60"]),
        || Ok(tester_user()),
    );
    match orch {
        ParseOutcome::Parsed(CliCommand::Orchestrator(args)) => {
            assert_eq!(args.emergency_free_gib.as_bytes(), 60 * 1024 * 1024 * 1024);
        }
        other => panic!("expected Parsed(Orchestrator), got {other:?}"),
    }
    assert!(matches!(
        parse_args_with_user_resolver(&os_args(&["--emergency-free-gib", "-1"]), || Ok(
            tester_user()
        )),
        ParseOutcome::Error(msg) if msg.contains("--emergency-free-gib")
    ));

    let worker_base = [
        "--_user-phase",
        "--user=tester",
        "--projects-dir",
        "/tmp/test-projects",
        "--_now-ns",
        "1764322500123456789",
    ];
    let mut pressure_armed = worker_base.to_vec();
    pressure_armed.extend([
        "--_target-free-bytes",
        "1000",
        "--_pressure-threshold",
        "85",
        "--_emergency-floor-bytes",
        "500",
    ]);
    match parse_args_with_user_resolver(&os_args(&pressure_armed), || Ok(tester_user())) {
        ParseOutcome::Parsed(CliCommand::UserPhaseWorker(args)) => assert_eq!(
            args.strategy,
            CleanupStrategy::Pressure {
                target_free_bytes: 1000,
                threshold: ThresholdPercent::DEFAULT,
                emergency: EmergencyFloor::Armed {
                    floor_free_bytes: 500
                },
            }
        ),
        other => panic!("expected Parsed(UserPhaseWorker), got {other:?}"),
    }

    let mut floor_without_pressure = worker_base.to_vec();
    floor_without_pressure.extend(["--_emergency-floor-bytes", "500"]);
    assert!(matches!(
        parse_args_with_user_resolver(&os_args(&floor_without_pressure), || Ok(tester_user())),
        ParseOutcome::Error(msg) if msg.contains("requires --_target-free-bytes")
    ));

    let mut orchestrator_flag_in_worker = worker_base.to_vec();
    orchestrator_flag_in_worker.extend(["--emergency-free-gib", "60"]);
    assert!(matches!(
        parse_args_with_user_resolver(&os_args(&orchestrator_flag_in_worker), || Ok(
            tester_user()
        )),
        ParseOutcome::Error(msg) if msg.contains("not valid with --_user-phase")
    ));
}

#[test]
fn emergency_floor_deletes_active_targets_last_and_only_below_the_floor() {
    let fx = TestFixture::new("emergency-floor");
    let projects = fx.projects_dir();
    let idle_target = fx.make_cargo_project("idle-app", 48.0, Some("CACHEDIR.TAG"), true);
    let busy_target = fx.make_cargo_project("busy-app", 0.0, Some("CACHEDIR.TAG"), true);
    let busy_project = busy_target.as_path().parent().expect("busy-app dir");
    let flows = LuneFlows::Listed(
        parse_lune_flow_list(&format!(
            "flows: default\n{}  default (unattended)  2/3 implement\n",
            busy_project.display()
        ))
        .expect("parse flow list"),
    );
    let pressure = |emergency| CleanupStrategy::Pressure {
        target_free_bytes: u64::MAX,
        threshold: ThresholdPercent::DEFAULT,
        emergency,
    };
    let scan_with = |strategy| {
        scan_projects_with_flows(
            &projects,
            &ProjectScanConfig {
                now_ns: fx.now_ns,
                result_age: AgeDurationNs::DEFAULT_RESULT,
                strategy,
            },
            &flows,
            &NO_PROCESSES,
        )
    };

    // Disarmed: the running flow protects busy-app/target as before.
    let disarmed = scan_with(pressure(EmergencyFloor::Disarmed));
    let disarmed_paths: Vec<&Path> = disarmed
        .target_candidates
        .iter()
        .map(|c| c.path.as_path())
        .collect();
    assert_eq!(disarmed_paths, vec![idle_target.as_path()]);
    assert_eq!(disarmed.targets_skipped_active_count, 1);

    // Armed: busy-app/target becomes an emergency candidate, ranked after the idle one.
    let never_met = EmergencyFloor::Armed {
        floor_free_bytes: u64::MAX,
    };
    let armed = scan_with(pressure(never_met));
    assert_eq!(armed.targets_skipped_active_count, 0);
    let [first, last] = armed.target_candidates.as_slice() else {
        panic!(
            "expected idle + emergency candidates, got {:?}",
            armed.target_candidates
        );
    };
    assert_eq!(first.path, idle_target);
    assert_eq!(last.path, busy_target);
    assert!(matches!(
        &last.reason,
        CleanupReason::Emergency { protection, .. } if protection.contains("2/3 implement")
    ));

    // Floor already met: the emergency candidate is skipped, the idle one still goes.
    let met = EmergencyFloor::Armed {
        floor_free_bytes: 1,
    };
    let met_dry_run = log_user_dry_run(
        projects.as_abs(),
        &scan_with(pressure(met)),
        &[],
        NixGcAgeDays::DEFAULT,
        pressure(met),
        fx.now_ns,
    );
    assert_eq!(met_dry_run.targets_removed.count(), 1);
    assert_eq!(
        met_dry_run.targets_skipped_active_count, 1,
        "dry-run must count a skipped emergency candidate as skipped-active, like apply"
    );
    let target_met = CleanupStrategy::Pressure {
        target_free_bytes: 1,
        threshold: ThresholdPercent::try_from_i64(100).expect("100%"),
        emergency: never_met,
    };
    let target_met_dry_run = log_user_dry_run(
        projects.as_abs(),
        &scan_with(target_met),
        &[],
        NixGcAgeDays::DEFAULT,
        target_met,
        fx.now_ns,
    );
    assert_eq!(target_met_dry_run.targets_removed.count(), 0);
    assert_eq!(
        target_met_dry_run.targets_skipped_active_count, 1,
        "an emergency candidate skipped at the free-space target is still skipped-active"
    );
    let met_stats = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &scan_with(pressure(met)),
        &[],
        NixGcAgeDays::DEFAULT,
        pressure(met),
        UserCleanupCutoffs::new(fx.now_ns, AgeDurationNs::DEFAULT_RESULT),
        Instant::now() + Duration::from_secs(60),
        &NO_PROCESSES,
    );
    assert!(!idle_target.as_path().exists());
    assert!(
        busy_target.as_path().exists(),
        "emergency candidates must stop once free space is at the floor"
    );
    assert_eq!(met_stats.targets_removed.count(), 1);
    assert_eq!(met_stats.targets_skipped_active_count, 1);

    // Below the floor: deleted even while a Cargo build holds its lock.
    let CargoTargetLocks::Held(build_lock) = probe_cargo_target_locks(&busy_target) else {
        panic!("test must be able to take the busy target's Cargo lock");
    };
    let armed_stats = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &scan_with(pressure(never_met)),
        &[],
        NixGcAgeDays::DEFAULT,
        pressure(never_met),
        UserCleanupCutoffs::new(fx.now_ns, AgeDurationNs::DEFAULT_RESULT),
        Instant::now() + Duration::from_secs(60),
        &NO_PROCESSES,
    );
    drop(build_lock);
    assert!(
        !busy_target.as_path().exists(),
        "below the emergency floor an active build must not protect its target/"
    );
    assert_eq!(armed_stats.targets_removed.count(), 1);
}

#[test]
fn test_database_names_match_the_folder_by_posix_cksum() {
    // From coreutils' `cksum`.
    assert_eq!(posix_cksum(b""), 4_294_967_295);
    assert_eq!(posix_cksum(b"123456789"), 930_766_865);
    assert_eq!(posix_cksum(&[b'a'; 300]), 1_664_553_091);

    let parse = |name: &str| {
        let name = EntryName::try_from_bytes(name.as_bytes()).expect("valid entry name");
        parse_test_database_name(&name, 1000)
    };
    assert_eq!(parse("garimpo-test-1000-930766865"), Some(930_766_865));
    assert_eq!(parse("a-test-b-test-1000-7"), Some(7));
    for other in [
        "garimpo-test-1001-930766865",
        "garimpo-test-1000-4294967296",
        "garimpo-test-1000-+7",
        "garimpo-test-1000-",
        "garimpo-1000-7",
        "-test-1000-7",
        "lttng-ust-wait-11-1000",
    ] {
        assert_eq!(parse(other), None, "{other}");
    }
}

#[test]
fn test_databases_worker_flags_are_validated() {
    let parse = |args: &[&str]| {
        parse_args_with_user_resolver(&os_args(args), || Err("no default user".to_string()))
    };
    let worker = [
        "--_test-databases",
        "--user",
        "tester",
        "--projects-dir",
        "/home/tester/Projects",
        "--shm-dir",
        "/dev/shm",
    ];
    assert!(matches!(
        parse(&worker),
        ParseOutcome::Parsed(CliCommand::TestDatabasesWorker(args)) if args.mode == CleanupMode::Apply
    ));
    for extra in ["--force", "--_user-phase"] {
        assert!(matches!(
            parse(&[&worker[..], &[extra]].concat()),
            ParseOutcome::Error(message) if message.contains(extra)
        ));
    }
    assert!(matches!(parse(&worker[..5]), ParseOutcome::Error(_)));
}

#[test]
fn only_lune_views_and_shells_at_their_prompt_are_idle() {
    // Commands seen on the MacBook.
    let idle = [
        (
            10,
            1,
            "/nix/store/3h01-luned-0.3.0/bin/lune _ship --continued /Users/l/.local/state/lune/1",
        ),
        (11, 1, "-/run/current-system/sw/bin/fish"),
        (12, 1, "-zsh"),
        (13, 1, "/bin/zsh -il"),
        // A shell in a lune view: both only wait.
        (14, 1, "lune"),
        (15, 14, "fish --login"),
    ];
    let busy = [
        (
            20,
            1,
            "/nix/store/qw8q-bash-5.3p20/bin/bash /nix/store/hn5l-dev-clippy/bin/dev clippy",
        ),
        (21, 1, "fish -c lune bridge"),
        (22, 1, "bash -s"),
        (
            23,
            1,
            "postgres -D /Users/l/Projects/misc/palheiro/main/.postgres/data",
        ),
        (24, 1, "git status"),
        (25, 1, "nvim src/main.rs"),
        // A view and the shell in it wait for the build, wherever that runs.
        (26, 1, "lune _ship --continued /Users/l/.local/state/lune/2"),
        (27, 26, "-zsh"),
        (28, 27, "cargo build"),
        // A shell whose child exited or belongs to another user, so has no arguments to read.
        (29, 1, "-zsh"),
        (30, 29, ""),
    ];
    let processes: Vec<ProcessRow> = idle
        .into_iter()
        .chain(busy)
        .map(|(pid, parent_pid, command)| process_row(pid, parent_pid, command))
        .collect();
    let mut found: Vec<u32> = sys::idle_pids(&processes).into_iter().collect();
    found.sort_unstable();
    assert_eq!(found, vec![10, 11, 12, 13, 14, 15]);

    // A parent loop, which PID reuse during the listing could make, must not hang.
    let looped = [process_row(1, 2, "cargo build"), process_row(2, 1, "-zsh")];
    assert!(sys::idle_pids(&looped).is_empty());
}

#[test]
fn macos_process_arguments_are_parsed_whole_or_not_at_all() {
    let value = |args_count: i32, strings: &str| {
        let mut bytes = args_count.to_ne_bytes().to_vec();
        bytes.extend_from_slice(strings.as_bytes());
        parse_procargs2(&bytes)
    };
    let argv = |args: &[&str]| Some(args.iter().map(|&arg| arg.to_owned()).collect::<Vec<_>>());

    // The path takes up a multiple of 8 bytes, with at least one NUL. The environment follows
    // the arguments, and must not pass for more of them.
    assert_eq!(
        value(2, "/bin/zsh\0\0\0\0\0\0\0\0-zsh\0-il\0HOME=/Users/l\0"),
        argv(&["-zsh", "-il"])
    );
    assert_eq!(
        value(3, "/bin/sh\0sh\0\0two words\0"),
        argv(&["sh", "", "two words"])
    );
    // An empty first argument isn't padding. Skipped, it would make this a shell at its prompt.
    assert_eq!(
        value(1, "/bin/cat\0\0\0\0\0\0\0\0\0SHELL=/bin/zsh\0"),
        argv(&[""])
    );
    // Fewer arguments than announced could turn `zsh script` into a shell at its prompt.
    assert_eq!(value(2, "/bin/sh\0sh\0"), None);
    assert_eq!(value(2, "/bin/sh\0sh\0scri"), None);
    assert_eq!(value(1, "/bin/sh"), None);
    assert_eq!(value(1, "/bin/sh\0"), None);
    assert_eq!(value(1, "/bin/zsh\0"), None);
    assert_eq!(value(-1, "/bin/sh\0sh\0"), None);
    // Arguments that start anywhere else can't be told from the path.
    assert_eq!(value(1, "/bin/zsh\0zsh\0\0\0\0zsh\0"), None);
    assert_eq!(parse_procargs2(b"\x01"), None);
}

/// The cleanup's decisions are tested on `FakeProcesses`. This is the one unit test of what
/// the program itself sees, on processes started here.
#[test]
fn live_processes_tell_idle_sessions_from_work() {
    let fx = TestFixture::new("live-processes");
    let make_dir = |name: &str| {
        let dir = fx.root.join_relative(Path::new(name)).expect("join dir");
        fs::create_dir_all(dir.as_path()).expect("mkdir");
        dir
    };
    let empty = make_dir("empty");
    let idle = make_dir("idle");
    let working = make_dir("working");
    let open_file = make_dir("open-file");
    let held = fs::File::create(open_file.as_path().join("held")).expect("create held");

    let spawn = |command: &mut std::process::Command| {
        ChildGuard(
            command
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("spawn shell"),
        )
    };
    let _sessions = [
        spawn(std::process::Command::new("/bin/sh").current_dir(idle.as_path())),
        // Its command runs elsewhere, as `dev` does while it builds in the Nix store. That one
        // outlives the shell's kill, and ends when its input closes right after.
        spawn(
            std::process::Command::new("/bin/sh")
                .args(["-c", "(cd / && exec cat); :"])
                .current_dir(working.as_path()),
        ),
        spawn(
            std::process::Command::new("/bin/sh")
                .current_dir("/")
                .stdout(held),
        ),
    ];

    let dirs = [empty, idle, working, open_file];
    let expected = [
        Occupancy::Empty,
        Occupancy::Idle,
        Occupancy::Busy,
        Occupancy::Busy,
    ];
    let mut last = None;
    for _ in 0..50 {
        let found = sys::inspect_occupancies(&LiveProcesses, &dirs).expect("inspect processes");
        if found == expected {
            return;
        }
        last = Some(found);
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("found {last:?}, expected {expected:?}");
}

#[test]
fn unreadable_processes_keep_every_candidate() {
    let fx = TestFixture::new("unreadable-processes");
    let projects = fx.projects_dir();
    let target = fx.make_cargo_project("app", 96.0, Some("CACHEDIR.TAG"), true);
    let config = ProjectScanConfig {
        now_ns: fx.now_ns,
        result_age: AgeDurationNs::DEFAULT_RESULT,
        strategy: DEFAULT_AGE_STRATEGY,
    };
    let no_flows = LuneFlows::Listed(std::collections::HashMap::new());

    let blind = scan_projects_with_flows(&projects, &config, &no_flows, &UnreadableProcesses);
    assert!(blind.target_candidates.is_empty());
    assert_eq!(blind.targets_skipped_active_count, 1);

    // The check right before the delete has to see the processes too.
    let seen = scan_projects_with_flows(&projects, &config, &no_flows, &NO_PROCESSES);
    assert_eq!(seen.target_candidates.len(), 1);
    let stats = apply_user_cleanup(
        &projects,
        projects.as_abs(),
        &seen,
        &[],
        NixGcAgeDays::DEFAULT,
        DEFAULT_AGE_STRATEGY,
        UserCleanupCutoffs::new(fx.now_ns, AgeDurationNs::DEFAULT_RESULT),
        Instant::now() + Duration::from_secs(60),
        &UnreadableProcesses,
    );
    assert_eq!(stats.targets_removed, RemovedBatch::None);
    assert_eq!(stats.targets_skipped_active_count, 1);
    assert!(target.as_path().exists());

    let tmp_dir = fx.root.join_relative(Path::new("tmp")).expect("join tmp");
    let mutants = tmp_dir.as_path().join("cargo-mutants-old");
    fs::create_dir_all(&mutants).expect("mkdir mutants");
    set_mtime_ns(&mutants, fx.now_ns.as_i128() - 96 * 3600 * NANOS_PER_SECOND);
    let tmp_stats = clean_nix_tmp_dirs(
        &tmp_dir,
        tmp_dir.as_abs(),
        AgeDurationNs::DEFAULT_TMP,
        AgeDurationNs::DEFAULT_MUTANTS_TMP,
        DEFAULT_AGE_STRATEGY,
        CleanupMode::Apply,
        fx.now_ns,
        None,
        0,
        &UnreadableProcesses,
    );
    assert_eq!(tmp_stats.dirs_removed, RemovedBatch::None);
    assert_eq!(tmp_stats.dirs_skipped_active_count, 1);
    assert!(mutants.exists());
}

#[test]
fn idle_sessions_protect_a_target_only_while_its_worktree_may_be_in_use() {
    let fx = TestFixture::new("idle-sessions");
    let projects = fx.projects_dir();
    let make = |name: &str, age_hours: f64| {
        let target = fx.make_cargo_project(name, age_hours, Some("CACHEDIR.TAG"), true);
        let project = target.as_path().parent().expect("project").to_path_buf();
        (project, target)
    };
    let (merged, merged_target) = make("merged", 0.1);
    let (stopped, _) = make("stopped", 48.0);
    let (no_flow_old, no_flow_old_target) = make("no-flow-old", 2.0);
    let (no_flow_recent, _) = make("no-flow-recent", 0.5);
    let (merged_working, _) = make("merged-working", 48.0);
    let (merged_open_file, _) = make("merged-open-file", 48.0);

    let processes = NO_PROCESSES
        .with(100, 1, "lune _ship --continued 1", &merged)
        .with(101, 100, "-zsh", &merged)
        .with(102, 1, "-zsh", &stopped)
        .with(103, 1, "fish --login", &no_flow_old)
        .with(104, 1, "bash", &no_flow_recent)
        // A shell whose command runs elsewhere, as `dev` does while it builds in the Nix store.
        .with(105, 1, "-zsh", &merged_working)
        .with(106, 105, "nix build", Path::new("/"))
        // Only a `cwd` is idle: a process that also holds a file open there is using it.
        .with(107, 1, "-zsh", &merged_open_file)
        .holding(&merged_open_file.join("notes.txt"));

    let mut list = String::from("flows: default\n");
    for (dir, badge) in [
        (&merged, "merged"),
        (&stopped, "checks still pending"),
        (&merged_working, "merged"),
        (&merged_open_file, "merged"),
    ] {
        list.push_str(&format!(
            "{}  default (unattended)  claude  {badge}\n",
            dir.display()
        ));
    }
    let flows = LuneFlows::Listed(parse_lune_flow_list(&list).expect("parse flow list"));
    let scan_with = |flows: &LuneFlows| {
        let scan = scan_projects_with_flows(
            &projects,
            &ProjectScanConfig {
                now_ns: fx.now_ns,
                result_age: AgeDurationNs::DEFAULT_RESULT,
                strategy: CleanupStrategy::Pressure {
                    target_free_bytes: u64::MAX,
                    threshold: ThresholdPercent::DEFAULT,
                    emergency: EmergencyFloor::Disarmed,
                },
            },
            flows,
            &processes,
        );
        let mut paths: Vec<NonRootAbsPath> = scan
            .target_candidates
            .into_iter()
            .map(|candidate| candidate.path)
            .collect();
        paths.sort_by(|left, right| left.as_os_str().cmp(right.as_os_str()));
        (paths, scan.targets_skipped_active_count)
    };

    assert_eq!(
        scan_with(&flows),
        (vec![merged_target, no_flow_old_target], 4)
    );
    // Without an answer from luned, a missing flow means nothing.
    assert_eq!(scan_with(&LuneFlows::NoDaemon), (Vec::new(), 6));
}
