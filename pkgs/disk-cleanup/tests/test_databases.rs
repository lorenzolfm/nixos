//! End-to-end tests of the test database cleanup, against real Postgres servers started the
//! way `dev test` starts them. They need `pg_ctl`, `initdb` and `psql` on `PATH`.
#![cfg(target_os = "linux")]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A projects directory, a stand-in for `/dev/shm`, and a `PATH` with fake Nix and lune.
struct Fixture {
    root: PathBuf,
    active_flows: Vec<PathBuf>,
    /// What the fake `lune flow list` exits with.
    lune_exit_code: u8,
}

struct Database {
    dir: PathBuf,
}

fn find_program(name: &str) -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("these tests need {name} on PATH"))
}

fn run(command: &mut Command) -> String {
    let output = command.output().expect("spawn");
    assert!(
        output.status.success(),
        "{command:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8")
}

fn git(dir: &Path, args: &[&str]) {
    run(Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null"));
}

/// What `dev` computes for the folder it runs in.
fn cksum(folder: &Path) -> String {
    let file = std::env::temp_dir().join(format!(
        "dc-cksum-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&file, folder.to_str().expect("utf-8")).expect("write cksum input");
    let output = run(Command::new("cksum").arg(&file));
    fs::remove_file(&file).expect("remove cksum input");
    output.split(' ').next().expect("a checksum").to_string()
}

impl Fixture {
    fn new() -> Self {
        // A Unix socket's path has at most 107 bytes, so keep this short.
        let root = std::env::temp_dir().join(format!(
            "dc-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["shm", "tmp", "bin", "Projects/repo/main"] {
            fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        let root = fs::canonicalize(root).expect("canonicalize");
        let fixture = Self {
            root,
            active_flows: Vec::new(),
            lune_exit_code: 0,
        };
        symlink(find_program("git"), fixture.root.join("bin/git")).expect("link git");
        for name in ["nix-env", "nix-store", "nix-collect-garbage"] {
            fixture.write_program(name, "exit 0");
        }

        let main = fixture.worktree("main");
        git(&main, &["init", "--quiet", "--initial-branch=main"]);
        git(
            &main,
            &["commit", "--quiet", "--allow-empty", "--message=base"],
        );
        fixture
    }

    fn write_program(&self, name: &str, script: &str) {
        let path = self.root.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).expect("write program");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    fn worktree(&self, name: &str) -> PathBuf {
        self.root.join("Projects/repo").join(name)
    }

    /// Add a worktree with one commit of its own, on `main` too if `merged`.
    fn add_worktree(&self, name: &str, merged: bool) -> PathBuf {
        let (main, path) = (self.worktree("main"), self.worktree(name));
        let path_arg = path.to_str().expect("utf-8");
        git(
            &main,
            &["worktree", "add", "--quiet", "-b", name, path_arg, "main"],
        );
        git(
            &path,
            &["commit", "--quiet", "--allow-empty", "--message=work"],
        );
        if merged {
            git(&main, &["merge", "--quiet", "--no-ff", name]);
        }
        path
    }

    /// Make the database `dev test` makes when it runs in `folder`, without starting it.
    fn create_database(&self, folder: &Path) -> Database {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let name = format!("demo-test-{uid}-{}", cksum(folder));
        let dir = self.root.join("shm").join(name);
        fs::create_dir(&dir).expect("mkdir database");
        fs::write(dir.join("lock"), "").expect("write lock");
        run(Command::new("initdb")
            .args(["--username=postgres", "--auth=trust", "--no-sync"])
            .arg("--pgdata")
            .arg(dir.join("data")));
        Database { dir }
    }

    fn start_database(&self, folder: &Path) -> Database {
        let database = self.create_database(folder);
        self.start_server(&database, folder);
        database
    }

    fn start_server(&self, database: &Database, folder: &Path) {
        let options = format!(
            "-c listen_addresses='' -c unix_socket_directories={} -c fsync=off",
            database.dir.display()
        );
        run(Command::new("pg_ctl")
            .args(["start", "--silent", "--wait", "--options", &options])
            .arg("--log")
            .arg(database.dir.join("log"))
            .arg("--pgdata")
            .arg(database.dir.join("data"))
            .current_dir(folder)
            .env("PWD", folder));
    }

    /// Run `disk-cleanup` with free space far above its target, and return its log.
    fn clean(&self, extra_args: &[&str]) -> String {
        let mut flows = String::from("echo 'flows: default'\n");
        for folder in &self.active_flows {
            flows.push_str(&format!(
                "echo '{}  default (unattended)  claude  1/3 implement'\n",
                folder.display()
            ));
        }
        flows.push_str(&format!("exit {}", self.lune_exit_code));
        self.write_program("lune", &flows);

        let path_arg = |name: &str| self.root.join(name).into_os_string();
        let output = Command::new(env!("CARGO_BIN_EXE_disk-cleanup"))
            .args(["--threshold", "100", "--no-notify"])
            .args([OsStr::new("--projects-dir"), &path_arg("Projects")])
            .args([OsStr::new("--shm-dir"), &path_arg("shm")])
            .args([OsStr::new("--tmp-dir"), &path_arg("tmp")])
            .args([OsStr::new("--lock-file"), &path_arg("disk-cleanup.lock")])
            .args(extra_args)
            .env("PATH", path_arg("bin"))
            .env("JOURNAL_STREAM", "1")
            .output()
            .expect("run disk-cleanup");
        let stderr = String::from_utf8(output.stderr).expect("utf-8");
        assert!(output.status.success(), "{stderr}");
        stderr
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for entry in fs::read_dir(self.root.join("shm")).into_iter().flatten() {
            let data = entry.expect("entry").path().join("data");
            if data.join("postmaster.pid").exists() {
                let _ = Command::new("pg_ctl")
                    .args(["stop", "--silent", "--mode=immediate", "--pgdata"])
                    .arg(data)
                    .status();
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Database {
    fn pid(&self) -> u32 {
        let file = fs::read_to_string(self.dir.join("data/postmaster.pid")).expect("pid file");
        file.lines().next().expect("a line").parse().expect("a pid")
    }

    fn is_serving(&self) -> bool {
        Command::new("psql")
            .args(["--no-psqlrc", "--username=postgres", "--command=SELECT 1"])
            .arg("--host")
            .arg(&self.dir)
            .output()
            .expect("run psql")
            .status
            .success()
    }

    fn contents(&self) -> Vec<String> {
        fs::read_dir(&self.dir)
            .expect("database directory")
            .map(|entry| {
                let name = entry.expect("entry").file_name();
                name.into_string().expect("utf-8")
            })
            .collect()
    }

    #[track_caller]
    fn assert_removed(&self, stderr: &str) {
        assert_eq!(self.contents(), ["lock"], "{stderr}");
        let line = format!("removed test database {} (freed ", self.dir.display());
        assert!(stderr.contains(&line), "{stderr}");
    }
}

fn is_running(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn removes_only_the_databases_of_finished_worktrees() {
    let mut fixture = Fixture::new();

    // hohoyou's layout: `dev` runs in `backend/`.
    let finished_folder = fixture.add_worktree("finished", true).join("backend");
    fs::create_dir(&finished_folder).expect("mkdir backend");
    let finished = fixture.start_database(&finished_folder);

    // Merged as well, so only its flow keeps it.
    let running_worktree = fixture.add_worktree("running", true);
    let running = fixture.start_database(&running_worktree);
    fixture.active_flows.push(running_worktree);

    let open = fixture.start_database(&fixture.add_worktree("open", false));
    // With no server to ask, only the number says whose this is.
    let stopped = fixture.create_database(&fixture.add_worktree("stopped", false));

    // Nothing committed yet, which git calls merged as well.
    let started_worktree = fixture.worktree("started");
    let path_arg = started_worktree.to_str().expect("utf-8");
    git(
        &fixture.worktree("main"),
        &["worktree", "add", "--quiet", "-b", "started", path_arg],
    );
    fs::write(started_worktree.join("work"), "").expect("write work");
    let started = fixture.start_database(&started_worktree);

    let gone_worktree = fixture.add_worktree("gone", false);
    let gone = fixture.start_database(&gone_worktree);
    fs::remove_dir_all(&gone_worktree).expect("remove worktree");

    let removed_pids = [finished.pid(), gone.pid()];

    let dry_run = fixture.clean(&["--dry-run"]);
    assert!(dry_run.contains("[dry-run] would free "), "{dry_run}");
    assert!(finished.is_serving() && gone.is_serving(), "{dry_run}");

    let stderr = fixture.clean(&[]);
    finished.assert_removed(&stderr);
    gone.assert_removed(&stderr);
    for pid in removed_pids {
        assert!(!is_running(pid), "server {pid} still runs:\n{stderr}");
    }
    assert!(running.is_serving(), "{stderr}");
    assert!(open.is_serving(), "{stderr}");
    assert!(started.is_serving(), "{stderr}");
    assert!(stopped.dir.join("data/PG_VERSION").exists(), "{stderr}");
    assert!(
        stderr.contains("of memory by removing 2 test database(s)"),
        "{stderr}"
    );
    assert!(!stderr.contains("error"), "{stderr}");
}

#[test]
fn keeps_a_database_in_use_until_it_is_free() {
    let fixture = Fixture::new();
    let worktree = fixture.add_worktree("finished", true);
    let database = fixture.start_database(&worktree);

    let mut client = Command::new("psql")
        .args(["--no-psqlrc", "--username=postgres", "--host"])
        .arg(&database.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start psql");
    let is_connected = || {
        let sockets = fs::read_to_string("/proc/net/unix").expect("/proc/net/unix");
        let socket = format!("{}/.s.PGSQL", database.dir.display());
        sockets.matches(&socket).count() > 1
    };
    wait_until("psql connects", is_connected);
    let stderr = fixture.clean(&["--dry-run"]);
    assert!(stderr.contains("1 connection(s) open"), "{stderr}");
    let stderr = fixture.clean(&[]);
    assert!(database.is_serving(), "{stderr}");

    drop(client.stdin.take());
    client.wait().expect("psql exits");
    wait_until("the server closes the connection", || !is_connected());

    // As `dev test` holds it while it makes the database.
    let lock = fs::File::open(database.dir.join("lock")).expect("open lock");
    lock.lock().expect("hold the lock");
    let stderr = fixture.clean(&["--dry-run"]);
    assert!(stderr.contains("its lock is held"), "{stderr}");
    let stderr = fixture.clean(&[]);
    assert!(database.is_serving(), "{stderr}");
    drop(lock);

    // As a `dev test` that is still compiling: in the worktree, with no connection yet.
    let mut compiling = Command::new("cat")
        .current_dir(&worktree)
        .stdin(Stdio::piped())
        .spawn()
        .expect("start cat");
    let stderr = fixture.clean(&[]);
    assert!(database.is_serving(), "{stderr}");
    drop(compiling.stdin.take());
    compiling.wait().expect("cat exits");

    let lock_inode = fs::metadata(database.dir.join("lock")).expect("lock").ino();
    let stderr = fixture.clean(&[]);
    database.assert_removed(&stderr);
    let kept_inode = fs::metadata(database.dir.join("lock")).expect("lock").ino();
    assert_eq!(kept_inode, lock_inode, "a waiting dev test has this open");

    let stderr = fixture.clean(&[]);
    assert!(!stderr.contains("test database"), "{stderr}");
}

#[test]
fn keeps_every_database_when_it_cannot_tell_whose_they_are() {
    let mut fixture = Fixture::new();
    let worktree = fixture.add_worktree("gone", false);
    let database = fixture.create_database(&worktree);
    fs::remove_dir_all(&worktree).expect("remove worktree");

    fixture.lune_exit_code = 1;
    let stderr = fixture.clean(&[]);
    assert!(
        stderr.contains("kept every test database: lune flow list failed"),
        "{stderr}"
    );
    assert!(database.dir.join("data/PG_VERSION").exists(), "{stderr}");
    fixture.lune_exit_code = 0;

    let projects = fixture.root.join("Projects");
    let unmounted = fixture.root.join("unmounted");
    fs::rename(&projects, &unmounted).expect("hide the projects");
    let stderr = fixture.clean(&[]);
    assert!(stderr.contains("kept every test database"), "{stderr}");
    assert!(database.dir.join("data/PG_VERSION").exists(), "{stderr}");

    fs::rename(&unmounted, &projects).expect("bring the projects back");
    let stderr = fixture.clean(&[]);
    database.assert_removed(&stderr);
}

#[test]
fn keeps_a_database_whose_server_started_in_another_folder() {
    let fixture = Fixture::new();
    let worktree = fixture.add_worktree("gone", false);
    let database = fixture.create_database(&worktree);
    fs::remove_dir_all(&worktree).expect("remove worktree");
    fixture.start_server(&database, &fixture.worktree("main"));

    let stderr = fixture.clean(&[]);
    assert!(stderr.contains("isn't the folder in its name"), "{stderr}");
    assert!(database.is_serving(), "{stderr}");
}

#[track_caller]
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("timed out waiting until {what}");
}
