//! End-to-end integration tests exercising the compiled `disk-cleanup` binary.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";
static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "disk-cleanup-it-{}-{label}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self {
            path: fs::canonicalize(&dir).expect("canonicalize temp dir"),
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_executable(path: &Path, script: &str) {
    fs::write(path, script).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
}

fn set_mtime_secs(path: &Path, epoch_secs: i64) {
    let ts = libc::timespec {
        tv_sec: libc::time_t::try_from(epoch_secs).expect("tv_sec fits time_t"),
        tv_nsec: 0,
    };
    let times = [ts, ts];
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("no NUL");
    // SAFETY: `c_path` is NUL-terminated and `times` is a valid 2-element array.
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    assert_eq!(rc, 0, "utimensat failed on {}", path.display());
}

fn now_epoch_secs() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    i64::try_from(secs).expect("epoch secs fit i64")
}

#[test]
fn cli_help_and_invalid_args_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_disk-cleanup");

    let help = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("usage: disk-cleanup"));

    let bad = Command::new(bin)
        .args(["--threshold", "0"])
        .output()
        .expect("run invalid");
    assert_eq!(bad.status.code(), Some(2));

    // Cross-role flags must exit 2 cleanly (never panic).
    let cross_role = Command::new(bin)
        .args([
            "--_user-phase",
            "--force",
            "--projects-dir",
            "/tmp/nonexistent-projects",
            "--_now-ns",
            "1764322500123456789",
        ])
        .output()
        .expect("run cross-role");
    assert_eq!(cross_role.status.code(), Some(2));

    // Non-root invoking `--_user-phase --user root` must exit 2 cleanly (never panic).
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        let unauthorized_worker = Command::new(bin)
            .args([
                "--_user-phase",
                "--user",
                "root",
                "--projects-dir",
                "/tmp/nonexistent-projects",
                "--_now-ns",
                "1764322500123456789",
            ])
            .output()
            .expect("run unauthorized worker");
        assert_eq!(unauthorized_worker.status.code(), Some(2));
    }
}

#[test]
fn cli_force_cleanup_and_notification_warning_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_disk-cleanup");
    let fx = TempDir::new("e2e-force");
    let projects = fx.path.join("Projects");
    let fake_tmp = fx.path.join("fake-tmp");
    let fake_bin = fx.path.join("bin");
    let lock_file = fx.path.join("disk-cleanup.lock");
    fs::create_dir_all(&projects).expect("mkdir projects");
    fs::create_dir_all(&fake_tmp).expect("mkdir fake_tmp");
    fs::create_dir_all(&fake_bin).expect("mkdir fake_bin");

    let now = now_epoch_secs();
    let old_mtime = now - 96 * 3600;

    // Create an old Cargo target/ dir + an old Nix result symlink.
    let app = projects.join("old-app");
    let target = app.join("target");
    fs::create_dir_all(target.join("debug")).expect("mkdir target");
    fs::write(app.join("Cargo.toml"), "[package]\nname = \"old\"\n").expect("write Cargo.toml");
    fs::write(target.join("CACHEDIR.TAG"), CACHEDIR_TAG).expect("write CACHEDIR.TAG");
    let bin_artifact = target.join("debug").join("old-app");
    fs::write(&bin_artifact, vec![b'a'; 4096]).expect("write artifact");
    set_mtime_secs(&bin_artifact, old_mtime);
    set_mtime_secs(&target.join("debug"), old_mtime);
    set_mtime_secs(&target.join("CACHEDIR.TAG"), old_mtime);
    set_mtime_secs(&target, old_mtime);

    let result_link = app.join("result");
    symlink("/nix/store/aaaa-old-app", &result_link).expect("symlink result");
    set_mtime_secs(&result_link, now - 10 * 86_400);

    // Stale and recent dev shell dirs, under a tmp dir reached through a symlink, as
    // macOS's /tmp is.
    let stale_shell = fake_tmp.join("nix-shell.stale");
    let recent_shell = fake_tmp.join("nix-shell.recent");
    fs::create_dir_all(&stale_shell).expect("mkdir stale_shell");
    fs::create_dir_all(&recent_shell).expect("mkdir recent_shell");
    set_mtime_secs(&stale_shell, old_mtime);
    set_mtime_secs(&recent_shell, now - 3600);
    let tmp_link = fx.path.join("tmp-link");
    symlink(&fake_tmp, &tmp_link).expect("symlink tmp-link");

    // Fake nix-env (no-op so real user profiles are never touched),
    // fake nix-collect-garbage reporting 42 paths & 2.0 GiB freed,
    // and fake platform notifiers returning non-zero with diagnostic stderr
    // (stubbing `terminal-notifier` prevents unsandboxed macOS tests from
    // falling back to `/usr/bin/osascript`).
    write_executable(&fake_bin.join("nix-env"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &fake_bin.join("nix-collect-garbage"),
        "#!/bin/sh\necho '42 store paths deleted, 2.0 GiB freed'\n",
    );
    write_executable(
        &fake_bin.join("notify-send"),
        "#!/bin/sh\necho 'dbus connection refused' >&2\nexit 1\n",
    );
    write_executable(
        &fake_bin.join("terminal-notifier"),
        "#!/bin/sh\necho 'notification center unavailable' >&2\nexit 1\n",
    );

    let output = Command::new(bin)
        .args([
            "--force",
            "--projects-dir",
            projects.to_str().expect("utf-8"),
            "--tmp-dir",
            tmp_link.to_str().expect("utf-8"),
            "--shm-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--lock-file",
            lock_file.to_str().expect("utf-8"),
        ])
        .env("PATH", &fake_bin)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/fake")
        .env("JOURNAL_STREAM", "1")
        .output()
        .expect("run disk-cleanup");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected exit 0, stderr:\n{stderr}"
    );
    assert!(!target.exists(), "old target/ should be deleted");
    assert!(
        fs::symlink_metadata(&result_link).is_err(),
        "stale result symlink should be deleted"
    );
    assert!(
        !stale_shell.exists(),
        "stale nix-shell dir should be deleted; stderr:\n{stderr}"
    );
    assert!(recent_shell.exists(), "recent nix-shell dir must be kept");
    assert!(
        stderr.contains("dir(s) (modified within idle window)")
            && !stderr.contains("nix-shell.recent"),
        "recent tmp dirs must be logged as one count:\n{stderr}"
    );
    assert!(stderr.contains("Nix GC (2.0 GiB)"), "stderr:\n{stderr}");
    if cfg!(target_os = "linux") {
        assert!(
            stderr.contains("dbus connection refused"),
            "expected notify-send failure warning in stderr:\n{stderr}"
        );
    } else if cfg!(target_os = "macos") {
        assert!(
            stderr.contains("notification center unavailable"),
            "expected terminal-notifier failure warning in stderr:\n{stderr}"
        );
    }
}

#[test]
fn cli_dry_run_and_user_phase_json_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_disk-cleanup");
    let fx = TempDir::new("e2e-dry");
    let projects = fx.path.join("Projects");
    let fake_tmp = fx.path.join("fake-tmp");
    let fake_bin = fx.path.join("bin");
    let lock_file = fx.path.join("disk-cleanup.lock");
    fs::create_dir_all(&projects).expect("mkdir projects");
    fs::create_dir_all(&fake_tmp).expect("mkdir fake_tmp");
    fs::create_dir_all(&fake_bin).expect("mkdir fake_bin");

    write_executable(&fake_bin.join("nix-env"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &fake_bin.join("nix-store"),
        "#!/bin/sh\necho /nix/store/1111-a\necho /nix/store/2222-b\n",
    );

    let dry = Command::new(bin)
        .args([
            "--dry-run",
            "--force",
            "--no-notify",
            "--projects-dir",
            projects.to_str().expect("utf-8"),
            "--tmp-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--shm-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--lock-file",
            lock_file.to_str().expect("utf-8"),
        ])
        .env("PATH", &fake_bin)
        .output()
        .expect("run dry-run");

    let stderr = String::from_utf8_lossy(&dry.stderr);
    assert!(dry.status.success(), "dry-run failed:\n{stderr}");
    assert!(
        stderr.contains("2 currently dead Nix store path(s)"),
        "stderr:\n{stderr}"
    );

    // Exercise `--_user-phase` IPC JSON output directly.
    let phase = Command::new(bin)
        .args([
            "--_user-phase",
            "--dry-run",
            "--projects-dir",
            projects.to_str().expect("utf-8"),
            "--_now-ns",
            "1764322500123456789",
        ])
        .env("PATH", &fake_bin)
        .output()
        .expect("run --_user-phase");
    assert!(phase.status.success());
    let stdout = String::from_utf8_lossy(&phase.stdout);
    assert!(
        stdout.trim().starts_with('{')
            && stdout.contains("\"mode\":\"dry_run\"")
            && stdout.contains("\"targets_removed_count\":0"),
        "unexpected IPC stdout: {stdout}"
    );
}

#[test]
fn cli_exits_zero_when_space_freed_and_only_some_candidates_fail() {
    // Root bypasses directory write permission bits, so skip the chmod-based
    // partial-failure setup when running as UID 0.
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let bin = env!("CARGO_BIN_EXE_disk-cleanup");
    let fx = TempDir::new("e2e-partial-fail");
    let projects = fx.path.join("Projects");
    let fake_tmp = fx.path.join("fake-tmp");
    let fake_bin = fx.path.join("bin");
    let lock_file = fx.path.join("disk-cleanup.lock");
    fs::create_dir_all(&projects).expect("mkdir projects");
    fs::create_dir_all(&fake_tmp).expect("mkdir fake_tmp");
    fs::create_dir_all(&fake_bin).expect("mkdir fake_bin");

    let now = now_epoch_secs();
    let old_mtime = now - 96 * 3600;

    // Candidate 1: cleanable old Cargo target/ => frees space.
    let ok_app = projects.join("ok-app");
    let ok_target = ok_app.join("target");
    fs::create_dir_all(ok_target.join("debug")).expect("mkdir ok target");
    fs::write(ok_app.join("Cargo.toml"), "[package]\nname = \"ok\"\n").expect("write Cargo.toml");
    fs::write(ok_target.join("CACHEDIR.TAG"), CACHEDIR_TAG).expect("write tag");
    let ok_art = ok_target.join("debug").join("ok");
    fs::write(&ok_art, vec![b'a'; 8192]).expect("write artifact");
    set_mtime_secs(&ok_art, old_mtime);
    set_mtime_secs(&ok_target.join("debug"), old_mtime);
    set_mtime_secs(&ok_target.join("CACHEDIR.TAG"), old_mtime);
    set_mtime_secs(&ok_target, old_mtime);

    // Candidate 2: old Cargo target/ inside a read-only parent directory => rename fails.
    let ro_app = projects.join("ro-app");
    let ro_target = ro_app.join("target");
    fs::create_dir_all(ro_target.join("debug")).expect("mkdir ro target");
    fs::write(ro_app.join("Cargo.toml"), "[package]\nname = \"ro\"\n").expect("write Cargo.toml");
    fs::write(ro_target.join("CACHEDIR.TAG"), CACHEDIR_TAG).expect("write tag");
    let ro_art = ro_target.join("debug").join("ro");
    fs::write(&ro_art, vec![b'b'; 4096]).expect("write artifact");
    set_mtime_secs(&ro_art, old_mtime);
    set_mtime_secs(&ro_target.join("debug"), old_mtime);
    set_mtime_secs(&ro_target.join("CACHEDIR.TAG"), old_mtime);
    set_mtime_secs(&ro_target, old_mtime);
    fs::set_permissions(&ro_app, fs::Permissions::from_mode(0o555)).expect("chmod 0555 ro_app");

    write_executable(&fake_bin.join("nix-env"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &fake_bin.join("nix-collect-garbage"),
        "#!/bin/sh\necho '0 store paths deleted, 0.00 MiB freed'\n",
    );

    let output = Command::new(bin)
        .args([
            "--force",
            "--no-notify",
            "--projects-dir",
            projects.to_str().expect("utf-8"),
            "--tmp-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--shm-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--lock-file",
            lock_file.to_str().expect("utf-8"),
        ])
        .env("PATH", &fake_bin)
        .env("JOURNAL_STREAM", "1")
        .output()
        .expect("run disk-cleanup");

    // Restore permissions before assertions so TempDir drop cleans up cleanly.
    let _ = fs::set_permissions(&ro_app, fs::Permissions::from_mode(0o755));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected exit 0 when space was freed and only one candidate failed; stderr:\n{stderr}"
    );
    assert!(!ok_target.exists(), "cleanable target/ should be removed");
    assert!(ro_target.exists(), "unremovable target/ should remain");
    assert!(
        stderr.contains("error: rename"),
        "candidate failure must still be logged; stderr:\n{stderr}"
    );
}

#[test]
fn cli_pressure_mode_protects_running_lune_flow_cleans_paused_and_logs_skips() {
    let bin = env!("CARGO_BIN_EXE_disk-cleanup");
    let fx = TempDir::new("e2e-pressure-lune");
    let projects = fx.path.join("Projects");
    let fake_tmp = fx.path.join("fake-tmp");
    let fake_bin = fx.path.join("bin");
    let lock_file = fx.path.join("disk-cleanup.lock");
    fs::create_dir_all(&projects).expect("mkdir projects");
    fs::create_dir_all(&fake_tmp).expect("mkdir fake_tmp");
    fs::create_dir_all(&fake_bin).expect("mkdir fake_bin");

    let now = now_epoch_secs();
    let fresh_mtime = now - 600; // 10 minutes old (would be skipped by 24h age rule)

    let make_fresh_project = |name: &str| {
        let dir = projects.join(name);
        let target = dir.join("target");
        fs::create_dir_all(target.join("debug")).expect("mkdir target");
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"p\"\n").expect("Cargo.toml");
        fs::write(target.join("CACHEDIR.TAG"), CACHEDIR_TAG).expect("CACHEDIR.TAG");
        let art = target.join("debug").join("bin");
        fs::write(&art, vec![b'z'; 16_384]).expect("write art");
        set_mtime_secs(&art, fresh_mtime);
        set_mtime_secs(&target.join("debug"), fresh_mtime);
        set_mtime_secs(&target.join("CACHEDIR.TAG"), fresh_mtime);
        set_mtime_secs(&target, fresh_mtime);
        (dir, target)
    };

    let (running_dir, running_target) = make_fresh_project("wt-running");
    let (paused_dir, paused_target) = make_fresh_project("wt-paused");
    let (merged_dir, merged_target) = make_fresh_project("wt-merged");
    let (recent_dir, recent_target) = make_fresh_project("wt-recent");
    // Shells left open at their prompt. The scan and the recheck before the delete both see them.
    let mut idle_shells = [&merged_dir, &recent_dir].map(|dir| {
        Command::new("/bin/sh")
            .stdin(Stdio::piped())
            .current_dir(dir)
            .spawn()
            .expect("spawn idle shell")
    });

    // Fake `lune` reporting `wt-running` as actively implementing and `wt-paused` as paused.
    write_executable(
        &fake_bin.join("lune"),
        &format!(
            "#!/bin/sh\n\
             echo 'flows: default'\n\
             echo 'github: GraphQL 4697/5000 · REST 4984/5000'\n\
             echo 'future: new header'\n\
             echo '{}  default (unattended)  codex  1/3 implement'\n\
             echo '{}  default (unattended)  claude  paused'\n\
             echo '  you paused it at land; resume when ready'\n\
             echo '{}  default (unattended)  claude  merged'\n",
            running_dir.display(),
            paused_dir.display(),
            merged_dir.display(),
        ),
    );
    write_executable(&fake_bin.join("nix-env"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &fake_bin.join("nix-collect-garbage"),
        "#!/bin/sh\necho '0 store paths deleted, 0.00 MiB freed'\n",
    );

    let output = Command::new(bin)
        .args([
            "--target-free-gib",
            "1000000",
            "--no-notify",
            "--projects-dir",
            projects.to_str().expect("utf-8"),
            "--tmp-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--shm-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--lock-file",
            lock_file.to_str().expect("utf-8"),
        ])
        .env("PATH", &fake_bin)
        .env("JOURNAL_STREAM", "1")
        .output()
        .expect("run disk-cleanup");
    for shell in &mut idle_shells {
        let _ = shell.kill();
        let _ = shell.wait();
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected exit 0, stderr:\n{stderr}"
    );
    assert!(
        running_target.exists(),
        "running lune flow worktree target/ must be preserved; stderr:\n{stderr}"
    );
    assert!(
        !paused_target.exists(),
        "paused worktree fresh target/ should be deleted under pressure; stderr:\n{stderr}"
    );
    assert!(
        !merged_target.exists(),
        "an idle shell must not keep a merged flow's target/; stderr:\n{stderr}"
    );
    assert!(
        recent_target.exists() && stderr.contains("open lune view or shell, used within the hour"),
        "an idle shell must keep a recent target/ without a flow; stderr:\n{stderr}"
    );
    // The scan and the pre-deletion recheck both see the same header.
    assert_eq!(
        stderr.matches("unknown lune flow list header").count(),
        1,
        "expected one warning per run:\n{stderr}"
    );
    assert!(stderr.contains("future: new header"), "{stderr}");
    assert!(
        stderr.contains("skipped Rust target/ (running lune flow: 1/3 implement)"),
        "stderr must explain why running flow was skipped:\n{stderr}"
    );
    assert!(
        stderr.contains("removed Rust target/:") && stderr.contains("pressure"),
        "stderr must report what was freed and from where:\n{stderr}"
    );
}

#[test]
fn cli_exits_zero_on_partial_phase_failure_and_logs_what_failed() {
    let bin = env!("CARGO_BIN_EXE_disk-cleanup");
    let fx = TempDir::new("e2e-partial-phase-fail");
    let projects = fx.path.join("Projects");
    let fake_tmp = fx.path.join("fake-tmp");
    let fake_bin = fx.path.join("bin");
    let lock_file = fx.path.join("disk-cleanup.lock");
    fs::create_dir_all(&projects).expect("mkdir projects");
    fs::create_dir_all(&fake_tmp).expect("mkdir fake_tmp");
    fs::create_dir_all(&fake_bin).expect("mkdir fake_bin");

    write_executable(&fake_bin.join("nix-env"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &fake_bin.join("nix-collect-garbage"),
        "#!/bin/sh\necho 'store database temporarily locked' >&2\nexit 1\n",
    );

    let output = Command::new(bin)
        .args([
            "--force",
            "--no-notify",
            "--projects-dir",
            projects.to_str().expect("utf-8"),
            "--tmp-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--shm-dir",
            fake_tmp.to_str().expect("utf-8"),
            "--lock-file",
            lock_file.to_str().expect("utf-8"),
        ])
        .env("PATH", &fake_bin)
        .env("JOURNAL_STREAM", "1")
        .output()
        .expect("run disk-cleanup");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected exit 0 on partial phase failure, stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("error: nix-collect-garbage:")
            && stderr.contains("store database temporarily locked"),
        "expected logged nix-collect-garbage failure in stderr:\n{stderr}"
    );
}
