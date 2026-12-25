//! Compile-time bounds, signatures, timeouts, and safety constants.

/// Cache Directory Tagging Specification signature (https://bford.info/cachedir/).
pub const CACHEDIR_TAG_SIGNATURE_BYTES: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

pub const SKIP_WALK_DIRS: &[&str] = &["node_modules", "__pycache__", "Pods", "DerivedData"];
pub const TARGET_SKIP_MTIME_CHILDREN: &[&str] = &["deps", "examples"];
/// Lock files Cargo `flock`s inside each build directory (`target/<profile>/`,
/// `target/<triple>/<profile>/`) while it builds.
pub const CARGO_LOCK_FILE_NAMES: &[&str] =
    &[".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];
/// Directory levels under `target/` probed for `CARGO_LOCK_FILE_NAMES` (0 = `target/` itself).
pub const CARGO_LOCK_DEPTH_MAX: usize = 2;
/// Name a stale `target/` is renamed to, beside it, before deletion. Nothing else writes under
/// this name, so a delete that stops partway leaves a directory the next scan reclaims by name.
pub const TARGET_TOMBSTONE_NAME: &str = "target.disk-cleanup-tombstone";
pub const NIX_TMP_PREFIXES: &[&str] = &[
    "nix-shell.",
    "nix-shell-",
    "nix-develop-",
    "nix-build-",
    "nixos-rebuild.",
];
pub const MUTANTS_TMP_PREFIX: &str = "cargo-mutants-";
pub const MUTANTS_TMP_SUFFIX: &str = "-mutants-target";

/// Fixed discovery depth under `~/Projects` (`<projects>/<group>/<repo>/<worktree>`).
pub const PROJECTS_DISCOVERY_DEPTH_MAX: usize = 3;
/// Fixed relative paths probed under each discovered project/worktree root for Cargo `target/`.
pub const CARGO_TARGET_REL_PATHS: &[&str] = &["target", "backend/target", "fuzz/target"];
/// Fixed relative paths probed under each discovered project/worktree root for leftover tombstones.
pub const CARGO_TOMBSTONE_REL_PATHS: &[&str] = &[
    "target.disk-cleanup-tombstone",
    "backend/target.disk-cleanup-tombstone",
    "fuzz/target.disk-cleanup-tombstone",
];
/// Fixed relative paths probed under each discovered project/worktree root for frontend caches.
pub const FRONTEND_CACHE_REL_PATHS: &[&str] = &[
    ".svelte-kit",
    "frontend/.svelte-kit",
    "frontend/node_modules/.vite",
    "node_modules/.vite",
];
/// Fixed relative paths under a project/worktree root, besides the root itself, where `dev`
/// runs and so names a test database after.
pub const TEST_DATABASE_FOLDER_REL_PATHS: &[&str] = &["backend"];
/// Lock file `dev test` and `dev test-stop` `flock` in a test database's directory.
pub const TEST_DATABASE_LOCK_NAME: &str = "lock";
/// Disk usage percentage above which the non-merged idle threshold drops from 24h to 2h.
pub const HIGH_USAGE_THRESHOLD_PERCENT: u8 = 90;

// Time unit conversion constants.
pub const NANOS_PER_SECOND: i128 = 1_000_000_000;
pub const NANOS_PER_SECOND_U128: u128 = 1_000_000_000;
pub const SECONDS_PER_HOUR: f64 = 3600.0;
pub const SECONDS_PER_DAY: f64 = 86_400.0;
pub const SECONDS_PER_HOUR_U128: u128 = 3600;
pub const SECONDS_PER_DAY_U128: u128 = 86_400;
pub const NOW_NS_MAX: i128 = 10_000_000_000_000 * NANOS_PER_SECOND;

// Fixed upper bounds on walks, collections, I/O, and wall-clock time.
pub const NOTIFY_FREED_BYTES_MIN: u64 = 1024 * 1024; // 1 MiB
pub const AGE_DAYS_MAX: u32 = 3650; // 10 years
pub const AGE_HOURS_MAX: u32 = AGE_DAYS_MAX * 24;
pub const AGE_DURATION_NS_MAX: u128 = 3650 * SECONDS_PER_DAY_U128 * NANOS_PER_SECOND_U128;
pub const CLI_ARGS_MAX: usize = 128;
pub const PATH_ENTRIES_MAX: usize = 256;
pub const PATH_COMPONENTS_MAX: usize = 256;
pub const ENV_VARS_MAX: usize = 4096;
pub const WALK_DEPTH_MAX: usize = 64;
// Covers modern Cargo `target/<triple>/<profile>/build/<crate>/<hash>/{out,fingerprint}/*` (depth 7)
// as well as cross-target `incremental/` and legacy `.fingerprint/` layouts.
pub const TARGET_MTIME_DEPTH_MAX: usize = 7;
pub const PROJECTS_WALK_ENTRIES_MAX: usize = 500_000;
pub const TREE_WALK_ENTRIES_MAX: usize = 2_000_000;
pub const TMP_DIR_ENTRIES_MAX: usize = 100_000;
pub const RMDIR_BATCH_MAX: usize = 4096;
pub const CARGO_LOCK_DIRS_MAX: usize = 4096;
pub const INODES_TRACKED_MAX: usize = 1_000_000;
pub const CANDIDATES_MAX: usize = 10_000;
pub const USER_PROFILES_MAX: usize = 8;
pub const WATCH_PATHS_MAX: usize = 16;
pub const ERRORS_MAX: usize = 256;
pub const ERROR_MESSAGE_BYTES_MAX: usize = 512;
pub const NIX_ENV_LOG_LINES_MAX: usize = 200;
pub const DEAD_PATHS_COUNT_MAX: u64 = 10_000_000;
pub const SUBPROCESS_OUTPUT_BYTES_MAX: usize = 1_048_576; // 1 MiB cap for buffered IPC payloads
pub const SUBPROCESS_STDERR_BYTES_MAX: usize = 65_536; // 64 KiB diagnostic tail cap
pub const SUBPROCESS_LINE_BYTES_MAX: usize = 65_536;
pub const SUBPROCESS_READ_ITERATIONS_MAX: usize = 10_000_000;
pub const WAIT_ITERATIONS_MAX: usize = 400_000;
pub const PIPE_READ_BYTES: usize = 8192;
pub const USER_GROUPS_MAX: usize = 1024;
pub const PASSWD_BUFFER_BYTES_INITIAL: usize = 16 * 1024;
pub const PASSWD_BUFFER_BYTES_MAX: usize = 1024 * 1024;
pub const GIT_REPOS_MAX: usize = 2048;
pub const GIT_WORKTREES_PER_REPO_MAX: usize = 1024;
pub const GIT_BRANCHES_PER_REPO_MAX: usize = 4096;
pub const PROC_PIDS_MAX: usize = 100_000;
pub const PROC_FDS_PER_PID_MAX: usize = 16_384;
pub const LSOF_STREAM_LINES_MAX: u64 = 2_000_000;
pub const PS_STREAM_LINES_MAX: u64 = 100_000;
pub const PROCESS_ARGV_BYTES_MAX: u64 = 65_536;

// Wall-clock deadlines (seconds). TOTAL_RUN_TIMEOUT_SECONDS fits inside
// Linux's 1h systemd TimeoutStartSec; overlapping 5-minute runs contend on
// the advisory lock and exit quietly.
pub const TOTAL_RUN_TIMEOUT_SECONDS: u64 = 3300;
pub const USER_PHASE_TIMEOUT_SECONDS: u64 = 1800;
pub const TEST_DATABASES_PHASE_TIMEOUT_SECONDS: u64 = 600;
/// What `dev test-stop` gives `pg_ctl stop`.
pub const PG_CTL_STOP_TIMEOUT_SECONDS: u64 = 30;
pub const TEST_DATABASE_STOP_TIMEOUT_SECONDS: u64 = 40;
pub const NIX_ENV_TIMEOUT_SECONDS: u64 = 600;
pub const NIX_GC_TIMEOUT_SECONDS: u64 = 3000;
pub const NOTIFY_TIMEOUT_SECONDS: u64 = 15;
pub const GIT_COMMAND_TIMEOUT_SECONDS: u64 = 10;
pub const LUNE_COMMAND_TIMEOUT_SECONDS: u64 = 10;
/// `lsof` lists every open file on the Mac. That normally takes 0.3 s, but has passed 15 s in
/// real cleanups, and each timeout leaves a candidate in place just when space is short.
pub const LSOF_TIMEOUT_SECONDS: u64 = 60;
pub const PS_TIMEOUT_SECONDS: u64 = 60;
pub const LUNE_FLOWS_MAX: usize = 4096;
pub const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;
pub const TARGET_FREE_GIB_MAX: u64 = 1_048_576; // 1 PiB

pub const FORBIDDEN_DELETE_PATHS: &[&str] = &[
    "/",
    "/tmp",
    "/private/tmp",
    "/var/tmp",
    "/private/var/tmp",
    "/nix",
    "/home",
    "/Users",
];

// Compile-time invariants on constant relationships.
const _: () = assert!(NANOS_PER_SECOND == 1_000_000_000);
const _: () = assert!(NOW_NS_MAX > 0);
const _: () = assert!(TARGET_MTIME_DEPTH_MAX > 0);
const _: () = assert!(WALK_DEPTH_MAX >= TARGET_MTIME_DEPTH_MAX);
const _: () = assert!(CLI_ARGS_MAX > 0);
const _: () = assert!(PATH_ENTRIES_MAX > 0);
const _: () = assert!(PATH_COMPONENTS_MAX > 0);
const _: () = assert!(ENV_VARS_MAX > 0);
const _: () = assert!(PROJECTS_WALK_ENTRIES_MAX > 0);
const _: () = assert!(TREE_WALK_ENTRIES_MAX > 0);
const _: () = assert!(TMP_DIR_ENTRIES_MAX > 0);
const _: () = assert!(RMDIR_BATCH_MAX > 0);
const _: () = assert!(CARGO_LOCK_DIRS_MAX > 0);
const _: () = assert!(CARGO_LOCK_DEPTH_MAX < WALK_DEPTH_MAX);
const _: () = assert!(INODES_TRACKED_MAX > 0);
const _: () = assert!(CANDIDATES_MAX > 0);
const _: () = assert!(USER_PROFILES_MAX >= 2);
const _: () = assert!(WATCH_PATHS_MAX > 0);
const _: () = assert!(ERRORS_MAX > 0);
const _: () = assert!(ERROR_MESSAGE_BYTES_MAX >= 16);
// Worst-case JSON escaping expands each byte up to 6 bytes (`\u00xx`) plus quotes/comma.
// Prove at compile time that any valid `UserPhaseStats` fits inside `SUBPROCESS_OUTPUT_BYTES_MAX`.
const _: () =
    assert!(ERRORS_MAX * (ERROR_MESSAGE_BYTES_MAX * 6 + 3) + 1024 <= SUBPROCESS_OUTPUT_BYTES_MAX);
const _: () = assert!(PROJECTS_DISCOVERY_DEPTH_MAX > 0);
const _: () = assert!(PROJECTS_DISCOVERY_DEPTH_MAX < WALK_DEPTH_MAX);
const _: () = assert!(CARGO_TARGET_REL_PATHS.len() == CARGO_TOMBSTONE_REL_PATHS.len());
const _: () = assert!(HIGH_USAGE_THRESHOLD_PERCENT > 0 && HIGH_USAGE_THRESHOLD_PERCENT < 100);
const _: () = assert!(GIT_REPOS_MAX > 0);
const _: () = assert!(GIT_WORKTREES_PER_REPO_MAX > 0);
const _: () = assert!(GIT_BRANCHES_PER_REPO_MAX > 0);
const _: () = assert!(GIT_COMMAND_TIMEOUT_SECONDS > 0);
const _: () = assert!(LUNE_COMMAND_TIMEOUT_SECONDS > 0);
const _: () = assert!(LUNE_FLOWS_MAX > 0);
const _: () = assert!(BYTES_PER_GIB == 1_073_741_824);
const _: () = assert!(TARGET_FREE_GIB_MAX > 0);
const _: () = assert!(TARGET_FREE_GIB_MAX.checked_mul(BYTES_PER_GIB).is_some());
const _: () = assert!(PROC_PIDS_MAX > 0);
const _: () = assert!(PROC_FDS_PER_PID_MAX > 0);
const _: () = assert!(LSOF_TIMEOUT_SECONDS > 0);
const _: () = assert!(LSOF_TIMEOUT_SECONDS < USER_PHASE_TIMEOUT_SECONDS);
const _: () = assert!(LSOF_STREAM_LINES_MAX > 0);
const _: () = assert!(PS_TIMEOUT_SECONDS > 0);
const _: () = assert!(PS_TIMEOUT_SECONDS < USER_PHASE_TIMEOUT_SECONDS);
const _: () = assert!(PS_STREAM_LINES_MAX > 0);
const _: () = assert!(PROCESS_ARGV_BYTES_MAX > 0);
const _: () = assert!(AGE_DAYS_MAX > 0);
const _: () = assert!(AGE_HOURS_MAX == AGE_DAYS_MAX * 24);
const _: () = assert!(NOTIFY_FREED_BYTES_MIN > 0);
const _: () = assert!(NIX_GC_TIMEOUT_SECONDS < TOTAL_RUN_TIMEOUT_SECONDS);
const _: () = assert!(USER_PHASE_TIMEOUT_SECONDS < TOTAL_RUN_TIMEOUT_SECONDS);
const _: () = assert!(TEST_DATABASES_PHASE_TIMEOUT_SECONDS < TOTAL_RUN_TIMEOUT_SECONDS);
const _: () = assert!(TEST_DATABASE_STOP_TIMEOUT_SECONDS < TEST_DATABASES_PHASE_TIMEOUT_SECONDS);
const _: () = assert!(PG_CTL_STOP_TIMEOUT_SECONDS < TEST_DATABASE_STOP_TIMEOUT_SECONDS);
const _: () = assert!(NIX_ENV_TIMEOUT_SECONDS < USER_PHASE_TIMEOUT_SECONDS);
const _: () = assert!(CACHEDIR_TAG_SIGNATURE_BYTES.len() == 43);
const _: () = assert!(PASSWD_BUFFER_BYTES_INITIAL <= PASSWD_BUFFER_BYTES_MAX);
const _: () =
    assert!(PASSWD_BUFFER_BYTES_INITIAL.saturating_mul(1 << 7) >= PASSWD_BUFFER_BYTES_MAX);
const _: () = assert!(USER_GROUPS_MAX > 0);
const _: () = assert!(WAIT_ITERATIONS_MAX > 0);
const _: () = assert!(PIPE_READ_BYTES > 0);
