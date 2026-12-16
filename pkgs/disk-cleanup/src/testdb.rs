//! Removal of the test databases that finished worktrees leave in memory.
//!
//! `dev test` in garimpo, hohoyou, serialmint and scaffold starts one Postgres per folder it
//! runs in and keeps the data in `/dev/shm/<project>-test-<uid>-<cksum of the folder>`. Only
//! `dev test-stop` removes it, so a worktree that landed leaves its database, and the memory
//! it uses, behind.
//!
//! This does what `dev test-stop` does, for databases whose worktree is done: hold the
//! directory's `lock`, stop Postgres with its own `pg_ctl`, and delete everything but the
//! lock. The next `dev test` makes the database again. Every check runs under that lock, and
//! a check that fails keeps the database.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cleanup::{format_bytes, log, remaining_budget};
use crate::constants::{
    CANDIDATES_MAX, PG_CTL_STOP_TIMEOUT_SECONDS, PROJECTS_DISCOVERY_DEPTH_MAX,
    PROJECTS_WALK_ENTRIES_MAX, SKIP_WALK_DIRS, TEST_DATABASE_FOLDER_REL_PATHS,
    TEST_DATABASE_LOCK_NAME, TEST_DATABASE_STOP_TIMEOUT_SECONDS, TMP_DIR_ENTRIES_MAX,
};
use crate::git;
use crate::lune::{self, ActiveLuneFlows, LuneProtection};
use crate::process::{self, CommandOptions, StderrConfig, StdoutConfig};
use crate::scan::dir_disk_usage;
use crate::sys::{self, AdvisoryLock, OpenedRmtreeDir};
use crate::types::{
    AbsPath, BoundedErrors, CleanupMode, EntryName, NonRootAbsPath, RemovedBatch, SafeProjectsDir,
};

/// `__SO_ACCEPTCON` in the flags column of `/proc/net/unix`: a listening socket.
const SOCKET_LISTENING_FLAG: u32 = 0x1_0000;

/// Folders under the projects directory by the `cksum` of their path.
type FoldersByCksum = HashMap<u32, Vec<NonRootAbsPath>>;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TestDatabaseStats {
    pub removed: RemovedBatch,
    pub errors: BoundedErrors,
}

struct TestDatabase {
    dir: NonRootAbsPath,
    folder_cksum: u32,
}

/// The running Postgres of one test database.
struct Server {
    pid: NonZeroU32,
    executable: PathBuf,
    /// The folder `dev` ran in, from the environment the server was started with.
    started_in: NonRootAbsPath,
}

enum Verdict {
    Done(&'static str),
    Keep(String),
}

/// Remove the test databases under `shm_dir` whose worktree is done, logging the memory freed.
pub fn clean_test_databases(
    shm_dir: &NonRootAbsPath,
    projects_dir: &SafeProjectsDir,
    mode: CleanupMode,
    deadline: Instant,
) -> TestDatabaseStats {
    let mut stats = TestDatabaseStats::default();
    let databases = match find_test_databases(shm_dir, sys::effective_uid()) {
        Ok(found) => found,
        Err(err) => {
            stats
                .errors
                .push_truncated(format!("scan {}: {err}", shm_dir.display()));
            return stats;
        }
    };
    if databases.is_empty() {
        return stats;
    }

    // Each database asks again for itself. Asking once first keeps a luned that hangs from
    // costing a timeout for every one of them.
    if let ActiveLuneFlows::ProbeFailed(err) = lune::query_active_flows() {
        stats.errors.push_truncated(format!(
            "kept every test database: lune flow list failed: {err}"
        ));
        return stats;
    }

    // An incomplete walk would make a folder that still exists look gone.
    let folders = match index_folders(projects_dir) {
        Ok(folders) => folders,
        Err(err) => {
            stats.errors.push_truncated(format!(
                "kept every test database: scan {}: {err}",
                projects_dir.display()
            ));
            return stats;
        }
    };

    for database in &databases {
        if Instant::now() >= deadline {
            stats
                .errors
                .push_truncated("test database cleanup stopped: timeout budget exhausted");
            break;
        }
        match clean_test_database(shm_dir, database, &folders, projects_dir, mode, deadline) {
            Ok(Some(freed_bytes)) => stats.removed.record(freed_bytes),
            Ok(None) => {}
            Err(message) => stats.errors.push_truncated(format!(
                "kept test database {}: {message}",
                database.dir.display()
            )),
        }
    }

    if let RemovedBatch::Some { count, freed_bytes } = stats.removed {
        let verb = match mode {
            CleanupMode::DryRun => "[dry-run] would free",
            CleanupMode::Apply => "freed",
        };
        log(&format!(
            "{verb} {} of memory by removing {count} test database(s)",
            format_bytes(freed_bytes)
        ));
    }
    stats
}

/// Remove one test database if its worktree is done, returning the bytes of memory freed.
fn clean_test_database(
    shm_dir: &NonRootAbsPath,
    database: &TestDatabase,
    folders: &FoldersByCksum,
    projects_dir: &SafeProjectsDir,
    mode: CleanupMode,
    deadline: Instant,
) -> Result<Option<u64>, String> {
    let keep = |why: &str| {
        if mode.is_dry_run() {
            log(&format!(
                "[dry-run] would keep test database {} ({why})",
                database.dir.display()
            ));
        }
        Ok(None)
    };

    let lock_path = EntryName::try_from_bytes(TEST_DATABASE_LOCK_NAME.as_bytes())
        .and_then(|name| database.dir.join_entry(&name))
        .map_err(|err| err.to_string())?;
    // `dev test` refuses a directory made with another mode than its own, so never make one.
    let Some(_lock) =
        AdvisoryLock::try_acquire_existing(&lock_path).map_err(|err| format!("lock: {err}"))?
    else {
        return keep("its lock is held");
    };

    let data_dir = database.dir.as_path().join("data");
    let server = find_server(&data_dir).map_err(|err| format!("find its server: {err}"))?;
    let started_in = server.as_ref().map(|found| &found.started_in);
    let reason = match judge(database, started_in, folders, projects_dir)? {
        Verdict::Done(reason) => reason,
        Verdict::Keep(why) => return keep(&why),
    };

    let size_bytes = dir_disk_usage(&database.dir)
        .saturating_add(server.as_ref().map_or(0, |found| memory_bytes(found.pid)));

    // Last, so that as little time as possible passes between this and the stop.
    let sockets = fs::read("/proc/net/unix").map_err(|err| format!("/proc/net/unix: {err}"))?;
    let connections = count_connections(&String::from_utf8_lossy(&sockets), database.dir.as_path());
    if connections > 0 {
        return keep(&format!("{connections} connection(s) open"));
    }

    if mode.is_dry_run() {
        log(&format!(
            "[dry-run] would remove test database {} ({} of memory, {reason})",
            database.dir.display(),
            format_bytes(size_bytes)
        ));
        return Ok(Some(size_bytes));
    }

    if let Some(running) = &server {
        stop_server(running, &data_dir, deadline)?;
    }
    remove_all_but_lock(shm_dir, database).map_err(|err| format!("delete: {err}"))?;
    log(&format!(
        "removed test database {} (freed {} of memory, {reason})",
        database.dir.display(),
        format_bytes(size_bytes)
    ));
    Ok(Some(size_bytes))
}

/// Decide whether the worktree a database belongs to is done.
fn judge(
    database: &TestDatabase,
    started_in: Option<&NonRootAbsPath>,
    folders: &FoldersByCksum,
    projects_dir: &SafeProjectsDir,
) -> Result<Verdict, String> {
    // No folder found has to mean the folder is gone, not that the name came from elsewhere.
    if let Some(folder) = started_in
        && posix_cksum(folder.as_os_str().as_bytes()) != database.folder_cksum
    {
        return Err(format!(
            "its server started in {}, which isn't the folder in its name",
            folder.display()
        ));
    }
    let flows = lune::query_active_flows();
    if let ActiveLuneFlows::ProbeFailed(err) = &flows {
        return Err(format!("lune flow list failed: {err}"));
    }
    let mut candidates = folders
        .get(&database.folder_cksum)
        .cloned()
        .unwrap_or_default();
    // These two also name folders the walk doesn't reach.
    candidates.extend(started_in.cloned());
    if let ActiveLuneFlows::Active(active) = &flows {
        for root in active.keys() {
            if let Ok(root) = NonRootAbsPath::from_absolute(root) {
                candidates.extend(folders_of_root(&root));
            }
        }
    }
    candidates.retain(|folder| posix_cksum(folder.as_os_str().as_bytes()) == database.folder_cksum);

    for folder in &candidates {
        let canon = fs::canonicalize(folder.as_path()).ok();
        if let LuneProtection::ActiveFlow(badge) =
            flows.protection_for(folder, canon.as_deref(), None, None)
        {
            return Ok(Verdict::Keep(format!("running lune flow: {badge}")));
        }
    }

    candidates.retain(|folder| !is_gone(folder));
    if candidates.is_empty() {
        return Ok(Verdict::Done("its folder is gone"));
    }
    for folder in &candidates {
        let Some(worktree) = finished_worktree_of(folder, projects_dir) else {
            return Ok(Verdict::Keep(format!(
                "{} isn't finished",
                folder.display()
            )));
        };
        // `dev test` compiles between making the database and connecting to it.
        match sys::is_dir_busy(&worktree) {
            Ok(false) => {}
            Ok(true) => {
                return Ok(Verdict::Keep(format!(
                    "open editor/shell or active process in {}",
                    worktree.display()
                )));
            }
            Err(err) => return Err(format!("process check failed: {err}")),
        }
    }
    Ok(Verdict::Done("its worktree is merged"))
}

/// Whether nothing is at `folder`. Any other failure to look counts as still there.
fn is_gone(folder: &NonRootAbsPath) -> bool {
    fs::symlink_metadata(folder.as_path()).is_err_and(|err| {
        matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    })
}

/// The worktree that holds `folder`, if its branch is merged or deleted upstream and nothing
/// in it is uncommitted: a branch without commits of its own yet counts as merged too.
fn finished_worktree_of(
    folder: &NonRootAbsPath,
    projects_dir: &SafeProjectsDir,
) -> Option<NonRootAbsPath> {
    let git_bin = process::find_executable_in_path("git")?;
    let canon_projects_dir = fs::canonicalize(projects_dir.as_path()).ok();
    let worktree = git::list_repo_worktrees(
        &git_bin,
        folder,
        projects_dir,
        canon_projects_dir.as_deref(),
    )
    .into_iter()
    .filter(|worktree| folder.as_path().starts_with(worktree.path.as_path()))
    .max_by_key(|worktree| worktree.path.as_path().components().count())?;
    let is_finished = git::inspect_repo_branches(&git_bin, folder)
        .is_branch_merged_or_gone(worktree.branch.as_deref()?)
        && git::is_worktree_clean(&git_bin, &worktree.path);
    is_finished.then_some(worktree.path)
}

/// List this account's test databases that hold anything besides their lock.
fn find_test_databases(shm_dir: &NonRootAbsPath, uid: u32) -> io::Result<Vec<TestDatabase>> {
    let mut databases = Vec::new();
    for (index, entry) in fs::read_dir(shm_dir.as_path())?.enumerate() {
        if index >= TMP_DIR_ENTRIES_MAX || databases.len() >= CANDIDATES_MAX {
            log(&format!(
                "warning: scan {}: too many entries; continuing with the test databases found",
                shm_dir.display()
            ));
            break;
        }
        let name = EntryName::try_from_os_str(&entry?.file_name())?;
        let Some(folder_cksum) = parse_test_database_name(&name, uid) else {
            continue;
        };
        let dir = shm_dir.join_entry(&name)?;
        // Another account can make a directory with this name in `/dev/shm`.
        let is_own_dir = fs::symlink_metadata(dir.as_path())
            .is_ok_and(|meta| meta.file_type().is_dir() && meta.uid() == uid);
        // One that can't be listed stays in, so that cleaning it reports why.
        if is_own_dir && !list_all_but_lock(&dir).is_ok_and(|paths| paths.is_empty()) {
            databases.push(TestDatabase { dir, folder_cksum });
        }
    }
    assert!(databases.len() <= CANDIDATES_MAX);
    Ok(databases)
}

/// The folder's `cksum` from `<project>-test-<uid>-<cksum>`, if `uid` is the one in the name.
pub fn parse_test_database_name(name: &EntryName, uid: u32) -> Option<u32> {
    let (rest, cksum) = name.to_str()?.rsplit_once('-')?;
    let project = rest.strip_suffix(&format!("-test-{uid}"))?;
    if project.is_empty() || !cksum.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    cksum.parse().ok()
}

/// The checksum that POSIX `cksum` prints.
pub fn posix_cksum(bytes: &[u8]) -> u32 {
    const POLYNOMIAL: u32 = 0x04C1_1DB7;
    let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes();
    let length_bytes_count = length
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |i| i + 1);
    let mut crc: u32 = 0;
    for &byte in bytes.iter().chain(length.iter().take(length_bytes_count)) {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            let carry = if crc >> 31 == 1 { POLYNOMIAL } else { 0 };
            crc = (crc << 1) ^ carry;
        }
    }
    !crc
}

/// The folders `dev` runs in when a project or worktree is at `root`.
fn folders_of_root(root: &NonRootAbsPath) -> Vec<NonRootAbsPath> {
    let mut folders = vec![root.clone()];
    for rel in TEST_DATABASE_FOLDER_REL_PATHS {
        folders.extend(root.join_relative(Path::new(rel)));
    }
    folders
}

/// Index every folder `dev` can have run in under `projects_dir`, failing unless the walk
/// was complete. A directory this account can't read is no folder it ran `dev` in.
fn index_folders(projects_dir: &SafeProjectsDir) -> io::Result<FoldersByCksum> {
    let mut folders = FoldersByCksum::new();
    let mut entries_visited_count: usize = 0;
    let mut pending: Vec<(AbsPath, usize)> = vec![(projects_dir.as_abs().clone(), 0)];
    while let Some((dir, depth)) = pending.pop() {
        let entries = match fs::read_dir(dir.as_path()) {
            Ok(entries) => entries,
            Err(err)
                if depth > 0
                    && matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = entry?;
            entries_visited_count += 1;
            if entries_visited_count > PROJECTS_WALK_ENTRIES_MAX {
                return Err(io::Error::other(format!(
                    "more than {PROJECTS_WALK_ENTRIES_MAX} entries"
                )));
            }
            let name = entry.file_name();
            if !entry.file_type()?.is_dir()
                || name.as_bytes().starts_with(b".")
                || name
                    .to_str()
                    .is_some_and(|text| text == "target" || SKIP_WALK_DIRS.contains(&text))
            {
                continue;
            }
            let root = dir.join_entry(&EntryName::try_from_os_str(&name)?)?;
            for folder in folders_of_root(&root) {
                folders
                    .entry(posix_cksum(folder.as_os_str().as_bytes()))
                    .or_default()
                    .push(folder);
            }
            if depth + 1 < PROJECTS_DISCOVERY_DEPTH_MAX {
                pending.push((root.as_abs().clone(), depth + 1));
            }
        }
    }
    Ok(folders)
}

/// Find the Postgres running on `data_dir`, or `None` if it isn't running.
fn find_server(data_dir: &Path) -> io::Result<Option<Server>> {
    let pid_file = match fs::read_to_string(data_dir.join("postmaster.pid")) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let pid: NonZeroU32 = pid_file
        .lines()
        .next()
        .and_then(|line| line.trim().parse().ok())
        .ok_or_else(|| io::Error::other("postmaster.pid doesn't start with a process ID"))?;
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let data_stat = fs::metadata(data_dir)?;

    // A server that was killed leaves its file, and its ID can be another process's by now.
    // Postgres runs in its data directory, as the account that owns it.
    match fs::metadata(&proc_dir) {
        Ok(process) if process.uid() == data_stat.uid() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let cwd_stat = fs::metadata(proc_dir.join("cwd"))?;
    if (cwd_stat.dev(), cwd_stat.ino()) != (data_stat.dev(), data_stat.ino()) {
        return Ok(None);
    }

    let started_in = fs::read(proc_dir.join("environ"))?
        .split(|&byte| byte == 0)
        .find_map(|variable| variable.strip_prefix(b"PWD="))
        .map(|value| PathBuf::from(OsString::from_vec(value.to_vec())))
        .ok_or_else(|| io::Error::other("its environment has no PWD"))
        .and_then(|path| NonRootAbsPath::from_absolute(&path))?;
    Ok(Some(Server {
        pid,
        executable: fs::read_link(proc_dir.join("exe"))?,
        started_in,
    }))
}

/// Count the clients connected to the Unix socket in `database_dir`, from `/proc/net/unix`.
///
/// The server's end of each connection carries the path of the socket it was accepted on.
pub fn count_connections(proc_net_unix: &str, database_dir: &Path) -> usize {
    assert!(database_dir.is_absolute(), "database_dir must be absolute");
    let socket = format!(" {}/.s.PGSQL.", database_dir.display());
    proc_net_unix
        .lines()
        .filter(|line| line.contains(&socket))
        .filter(|line| {
            let flags = line.split_whitespace().nth(3);
            !flags
                .and_then(|raw| u32::from_str_radix(raw, 16).ok())
                .is_some_and(|flags| flags & SOCKET_LISTENING_FLAG != 0)
        })
        .count()
}

/// Memory of the server and its child processes, besides the files in its directory.
/// Most of it is the shared memory Postgres allocates at startup.
fn memory_bytes(server_pid: NonZeroU32) -> u64 {
    let kib_of = |pid: &str, fields: &[&str]| -> u64 {
        fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(field, _)| fields.contains(field))
            .filter_map(|(_, value)| value.trim().strip_suffix(" kB")?.parse::<u64>().ok())
            .sum()
    };
    let server = server_pid.to_string();
    // `Pss` splits a shared page between the processes that use it. `Swap` covers all of the
    // swapped out shared memory, so count it once.
    let resident = ["Pss_Anon", "Pss_Shmem"];
    let children =
        fs::read_to_string(format!("/proc/{server}/task/{server}/children")).unwrap_or_default();
    let kib = children
        .split_whitespace()
        .chain([server.as_str()])
        .map(|pid| kib_of(pid, &resident))
        .sum::<u64>()
        .saturating_add(kib_of(&server, &["Swap"]));
    kib.saturating_mul(1024)
}

/// Stop Postgres as `dev test-stop` does, with the `pg_ctl` installed beside the server.
fn stop_server(server: &Server, data_dir: &Path, deadline: Instant) -> Result<(), String> {
    assert!(data_dir.is_absolute(), "data_dir must be absolute");
    assert!(
        server.executable.is_absolute(),
        "server executable must be absolute"
    );
    let cap = Duration::from_secs(TEST_DATABASE_STOP_TIMEOUT_SECONDS);
    let Some(timeout) = remaining_budget(deadline, cap) else {
        return Err("timeout budget exhausted".to_string());
    };
    let mut pgdata = OsString::from("--pgdata=");
    pgdata.push(data_dir);
    let options = CommandOptions {
        program: server.executable.with_file_name("pg_ctl").into_os_string(),
        args: vec![
            OsString::from("stop"),
            OsString::from("--silent"),
            pgdata,
            OsString::from("--mode=fast"),
            OsString::from("--wait"),
            OsString::from(format!("--timeout={PG_CTL_STOP_TIMEOUT_SECONDS}")),
        ],
        timeout,
        env_override: None,
        privilege_drop: None,
        stream_lines_max: std::num::NonZeroU64::new(64).expect("64 > 0"),
    };
    let outcome = process::run_command_streaming::<fn(&str), fn(&str)>(
        &options,
        StdoutConfig::StreamOnly { on_line: None },
        StderrConfig::Piped {
            tail_bytes_max: 4096,
            on_line: None,
        },
    );
    match outcome.failure_detail() {
        Some(detail) => Err(format!("pg_ctl stop: {detail}")),
        None => Ok(()),
    }
}

fn list_all_but_lock(database_dir: &NonRootAbsPath) -> io::Result<Vec<NonRootAbsPath>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(database_dir.as_path())? {
        if paths.len() >= TMP_DIR_ENTRIES_MAX {
            return Err(io::Error::other(format!(
                "more than {TMP_DIR_ENTRIES_MAX} entries"
            )));
        }
        let name = entry?.file_name();
        if name != TEST_DATABASE_LOCK_NAME {
            paths.push(database_dir.join_entry(&EntryName::try_from_os_str(&name)?)?);
        }
    }
    Ok(paths)
}

/// Delete everything in the database's directory but its lock, which a waiting `dev test`
/// may already have open.
fn remove_all_but_lock(shm_dir: &NonRootAbsPath, database: &TestDatabase) -> io::Result<()> {
    assert_eq!(&database.dir.parent(), shm_dir.as_abs());
    // Under this name, a delete that stops partway can't pass for a whole cluster.
    let data_dir = database.dir.as_path().join("data");
    match fs::rename(&data_dir, data_dir.with_extension("removed")) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    for path in list_all_but_lock(&database.dir)? {
        if fs::symlink_metadata(path.as_path())?.file_type().is_dir() {
            if let Some(opened) = OpenedRmtreeDir::open_under(shm_dir.as_abs(), &path)
                .map_err(|err| io::Error::other(err.to_string()))?
            {
                opened
                    .remove_all()
                    .map_err(|err| io::Error::other(err.to_string()))?;
            }
        } else {
            fs::remove_file(path.as_path())?;
        }
    }
    Ok(())
}
