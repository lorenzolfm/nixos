//! Read-only Git repository and worktree inspection.
//!
//! Every `git` invocation passes `--no-optional-locks` and runs with a short
//! wall-clock timeout so cleanup never mutates repository state or blocks on a
//! broken repo. Any command failure fails closed (the worktree is treated as
//! ineligible for immediate cleanup and falls back to the normal idle rule).

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Component, Path};
use std::time::Duration;

use crate::constants::{
    GIT_BRANCHES_PER_REPO_MAX, GIT_COMMAND_TIMEOUT_SECONDS, GIT_WORKTREES_PER_REPO_MAX,
    SUBPROCESS_OUTPUT_BYTES_MAX, WALK_DEPTH_MAX,
};
use crate::process::{
    self, CommandOptions, CommandOutcome, ProcessExit, StderrConfig, StdoutCapture, StdoutConfig,
};
use crate::types::{AbsPath, EntryName, NonRootAbsPath, SafeProjectsDir};

const GIT_STDOUT_BYTES_MAX: NonZeroUsize =
    NonZeroUsize::new(SUBPROCESS_OUTPUT_BYTES_MAX).expect("SUBPROCESS_OUTPUT_BYTES_MAX > 0");
const GIT_STREAM_LINES_MAX: NonZeroU64 = NonZeroU64::new(65_536).expect("65_536 > 0");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    pub path: NonRootAbsPath,
    pub repo_dir: NonRootAbsPath,
    pub branch: Option<String>,
    pub head_oid: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RepoBranchState {
    pub default_branch: Option<String>,
    pub merged_or_gone_branches: HashSet<String>,
}

impl RepoBranchState {
    pub fn is_branch_merged_or_gone(&self, branch: &str) -> bool {
        assert!(!branch.is_empty(), "branch name must be non-empty");
        if self.default_branch.as_deref() == Some(branch) {
            return false;
        }
        self.merged_or_gone_branches.contains(branch)
    }
}

/// Return whether `dir` looks like a Git checkout, worktree, or bare repository.
///
/// Rejects symlinks at `.git` to avoid traversing outside the scanned tree.
pub fn is_git_repo_dir(dir: &NonRootAbsPath) -> bool {
    let dir_path = dir.as_path();
    if let Ok(meta) = fs::symlink_metadata(dir_path.join(".git")) {
        let ft = meta.file_type();
        if ft.is_file() || ft.is_dir() {
            return true;
        }
    }
    let has_head =
        fs::symlink_metadata(dir_path.join("HEAD")).is_ok_and(|meta| meta.file_type().is_file());
    let has_objects =
        fs::symlink_metadata(dir_path.join("objects")).is_ok_and(|meta| meta.file_type().is_dir());
    has_head && has_objects
}

/// Discover non-bare worktrees for `repo_dir` via `git worktree list --porcelain`,
/// keeping only real directories anchored under `projects_dir`.
pub fn list_repo_worktrees(
    git_bin: &Path,
    repo_dir: &NonRootAbsPath,
    projects_dir: &SafeProjectsDir,
    canon_projects_dir: Option<&Path>,
) -> Vec<GitWorktree> {
    assert!(git_bin.is_absolute(), "git_bin must be absolute");
    let Some(output) = run_git_capture(git_bin, repo_dir, &["worktree", "list", "--porcelain"])
    else {
        return Vec::new();
    };
    parse_worktree_porcelain(&output, repo_dir, projects_dir, canon_projects_dir)
}

/// Parse `git worktree list --porcelain` output into validated worktree records.
pub fn parse_worktree_porcelain(
    raw: &str,
    repo_dir: &NonRootAbsPath,
    projects_dir: &SafeProjectsDir,
    canon_projects_dir: Option<&Path>,
) -> Vec<GitWorktree> {
    assert!(raw.len() <= SUBPROCESS_OUTPUT_BYTES_MAX);

    let mut worktrees = Vec::new();
    let mut current_path: Option<&str> = None;
    let mut current_branch: Option<String> = None;
    let mut current_head_oid: Option<String> = None;
    let mut is_bare = false;
    let mut is_prunable = false;

    let mut flush = |path_opt: &mut Option<&str>,
                     branch_opt: &mut Option<String>,
                     head_opt: &mut Option<String>,
                     bare: &mut bool,
                     prunable: &mut bool| {
        if worktrees.len() < GIT_WORKTREES_PER_REPO_MAX
            && let Some(raw_path) = path_opt.take()
            && !*bare
            && !*prunable
            && let Some(anchored) =
                anchor_under_projects(Path::new(raw_path), projects_dir, canon_projects_dir)
        {
            worktrees.push(GitWorktree {
                path: anchored,
                repo_dir: repo_dir.clone(),
                branch: branch_opt.take(),
                head_oid: head_opt.take(),
            });
        }
        *path_opt = None;
        *branch_opt = None;
        *head_opt = None;
        *bare = false;
        *prunable = false;
    };

    for line in raw
        .lines()
        .take(GIT_WORKTREES_PER_REPO_MAX.saturating_mul(8))
    {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            flush(
                &mut current_path,
                &mut current_branch,
                &mut current_head_oid,
                &mut is_bare,
                &mut is_prunable,
            );
            continue;
        }
        if let Some(path_str) = trimmed.strip_prefix("worktree ") {
            if current_path.is_some() {
                flush(
                    &mut current_path,
                    &mut current_branch,
                    &mut current_head_oid,
                    &mut is_bare,
                    &mut is_prunable,
                );
            }
            current_path = Some(path_str);
        } else if let Some(oid_str) = trimmed.strip_prefix("HEAD ") {
            if is_valid_oid(oid_str) {
                current_head_oid = Some(oid_str.to_string());
            }
        } else if let Some(ref_name) = trimmed.strip_prefix("branch ") {
            if let Some(short) = ref_name.strip_prefix("refs/heads/")
                && !short.is_empty()
            {
                current_branch = Some(short.to_string());
            }
        } else if trimmed == "bare" {
            is_bare = true;
        } else if trimmed == "prunable" || trimmed.starts_with("prunable ") {
            is_prunable = true;
        }
    }
    flush(
        &mut current_path,
        &mut current_branch,
        &mut current_head_oid,
        &mut is_bare,
        &mut is_prunable,
    );

    assert!(worktrees.len() <= GIT_WORKTREES_PER_REPO_MAX);
    worktrees
}

/// Inspect a repository's default branch and every non-default local branch that
/// is either merged into the default branch or whose upstream is `[gone]`.
pub fn inspect_repo_branches(git_bin: &Path, repo_dir: &NonRootAbsPath) -> RepoBranchState {
    assert!(git_bin.is_absolute(), "git_bin must be absolute");
    let (default_branch, merge_targets) = resolve_default_branch_targets(git_bin, repo_dir);
    assert!(merge_targets.len() <= 2);
    let mut merged_or_gone_branches = HashSet::new();

    for target_ref in &merge_targets {
        let merged_arg = format!("--merged={target_ref}");
        if let Some(output) = run_git_capture(
            git_bin,
            repo_dir,
            &[
                "for-each-ref",
                &merged_arg,
                "--format=%(refname)",
                "refs/heads",
            ],
        ) {
            for line in output.lines().take(GIT_BRANCHES_PER_REPO_MAX) {
                if let Some(branch) = line.trim().strip_prefix("refs/heads/")
                    && !branch.is_empty()
                    && default_branch.as_deref() != Some(branch)
                {
                    merged_or_gone_branches.insert(branch.to_string());
                }
            }
        }
    }

    if let Some(output) = run_git_capture(
        git_bin,
        repo_dir,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(upstream:track)",
            "refs/heads",
        ],
    ) {
        for line in output.lines().take(GIT_BRANCHES_PER_REPO_MAX) {
            if let Some((ref_raw, track_raw)) = line.split_once('\t')
                && let Some(branch) = ref_raw.trim().strip_prefix("refs/heads/")
                && !branch.is_empty()
                && track_raw.trim() == "[gone]"
                && default_branch.as_deref() != Some(branch)
            {
                merged_or_gone_branches.insert(branch.to_string());
            }
        }
    }

    assert!(merged_or_gone_branches.len() <= GIT_BRANCHES_PER_REPO_MAX.saturating_mul(3));
    RepoBranchState {
        default_branch,
        merged_or_gone_branches,
    }
}

/// Return `true` only when `git status --porcelain --untracked-files=normal` succeeds
/// and reports zero modified, staged, or untracked entries. Any error fails closed (`false`).
pub fn is_worktree_clean(git_bin: &Path, worktree_dir: &NonRootAbsPath) -> bool {
    assert!(git_bin.is_absolute(), "git_bin must be absolute");
    let Some(output) = run_git_capture(
        git_bin,
        worktree_dir,
        &["status", "--porcelain", "--untracked-files=normal"],
    ) else {
        return false;
    };
    output.trim().is_empty()
}

/// Re-verify that `worktree_dir` is still checked out on `expected_branch` at
/// `expected_head_oid` (closing the TOCTOU window where new commits or a branch
/// switch happen between scan and delete). Any error fails closed (`false`).
pub fn verify_worktree_head(
    git_bin: &Path,
    worktree_dir: &NonRootAbsPath,
    expected_branch: &str,
    expected_head_oid: &str,
) -> bool {
    assert!(git_bin.is_absolute(), "git_bin must be absolute");
    assert!(
        !expected_branch.is_empty(),
        "expected_branch must be non-empty"
    );
    assert!(
        is_valid_oid(expected_head_oid),
        "expected_head_oid must be valid hex"
    );

    let Some(output) = run_git_capture(
        git_bin,
        worktree_dir,
        &["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"],
    ) else {
        return false;
    };
    let mut lines = output.lines();
    let Some(oid_line) = lines.next().map(str::trim) else {
        return false;
    };
    let Some(ref_line) = lines.next().map(str::trim) else {
        return false;
    };
    if lines.next().is_some() {
        return false;
    }
    oid_line == expected_head_oid && ref_line.strip_prefix("refs/heads/") == Some(expected_branch)
}

fn is_valid_oid(raw: &str) -> bool {
    (40..=64).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_default_branch_targets(
    git_bin: &Path,
    repo_dir: &NonRootAbsPath,
) -> (Option<String>, Vec<String>) {
    if let Some(raw_symref) = run_git_capture(
        git_bin,
        repo_dir,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    ) {
        let symref = raw_symref.trim();
        if let Some(short) = symref.strip_prefix("refs/remotes/origin/")
            && !short.is_empty()
            && !short.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            let mut targets = Vec::with_capacity(2);
            if git_ref_exists(git_bin, repo_dir, symref) {
                targets.push(symref.to_string());
            }
            let local_ref = format!("refs/heads/{short}");
            if git_ref_exists(git_bin, repo_dir, &local_ref) {
                targets.push(local_ref);
            }
            if !targets.is_empty() {
                assert!(targets.len() <= 2);
                return (Some(short.to_string()), targets);
            }
        }
    }

    for (short, remote_ref, local_ref) in [
        ("main", "refs/remotes/origin/main", "refs/heads/main"),
        ("master", "refs/remotes/origin/master", "refs/heads/master"),
    ] {
        let has_remote = git_ref_exists(git_bin, repo_dir, remote_ref);
        let has_local = git_ref_exists(git_bin, repo_dir, local_ref);
        if has_remote || has_local {
            let mut targets = Vec::with_capacity(2);
            if has_remote {
                targets.push(remote_ref.to_string());
            }
            if has_local {
                targets.push(local_ref.to_string());
            }
            assert!(targets.len() <= 2);
            return (Some(short.to_string()), targets);
        }
    }

    (None, Vec::new())
}

fn git_ref_exists(git_bin: &Path, repo_dir: &NonRootAbsPath, full_ref: &str) -> bool {
    assert!(git_bin.is_absolute(), "git_bin must be absolute");
    assert!(
        full_ref.starts_with("refs/"),
        "full_ref must start with refs/"
    );
    run_git_capture(
        git_bin,
        repo_dir,
        &["show-ref", "--verify", "--quiet", full_ref],
    )
    .is_some()
}

fn run_git_capture(git_bin: &Path, repo_dir: &NonRootAbsPath, sub_args: &[&str]) -> Option<String> {
    assert!(git_bin.is_absolute(), "git_bin must be absolute");
    assert!(!sub_args.is_empty(), "sub_args must be non-empty");

    let mut args = Vec::with_capacity(sub_args.len().saturating_add(5));
    args.push(OsString::from("--no-optional-locks"));
    // Prevent untrusted repo `.git/config` from spawning external fsmonitor commands.
    args.push(OsString::from("-c"));
    args.push(OsString::from("core.fsmonitor=false"));
    args.push(OsString::from("-C"));
    args.push(repo_dir.as_os_str().to_os_string());
    for arg in sub_args {
        args.push(OsString::from(arg));
    }

    let options = CommandOptions {
        program: git_bin.as_os_str().to_os_string(),
        args,
        timeout: Duration::from_secs(GIT_COMMAND_TIMEOUT_SECONDS),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: GIT_STREAM_LINES_MAX,
    };

    let outcome = process::run_command_streaming::<fn(&str), fn(&str)>(
        &options,
        StdoutConfig::Capture {
            bytes_max: GIT_STDOUT_BYTES_MAX,
            on_line: None,
        },
        StderrConfig::Piped {
            tail_bytes_max: 4096,
            on_line: None,
        },
    );

    match outcome {
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::Complete { text, .. },
            ..
        } => Some(text),
        _ => None,
    }
}

/// Anchor `raw_path` strictly inside `projects_dir`, rejecting `..` escapes and
/// verifying every intermediate and leaf path component is a real directory
/// (never traversing a symlink).
fn anchor_under_projects(
    raw_path: &Path,
    projects_dir: &SafeProjectsDir,
    canon_projects_dir: Option<&Path>,
) -> Option<NonRootAbsPath> {
    let normalized = AbsPath::from_absolute(raw_path).ok()?;
    let rel = normalized
        .as_path()
        .strip_prefix(projects_dir.as_path())
        .ok()
        .or_else(|| {
            canon_projects_dir.and_then(|canon| normalized.as_path().strip_prefix(canon).ok())
        })?;
    if rel.as_os_str().is_empty() {
        return None;
    }

    let mut current: Option<NonRootAbsPath> = None;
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
        let next = match &current {
            None => projects_dir.as_abs().join_entry(&name).ok()?,
            Some(parent) => parent.join_entry(&name).ok()?,
        };
        let meta = fs::symlink_metadata(next.as_path()).ok()?;
        if !meta.file_type().is_dir() {
            return None;
        }
        current = Some(next);
    }

    let anchored = current?;
    assert!(
        anchored.as_path().starts_with(projects_dir.as_path()),
        "anchored worktree path must stay inside projects_dir"
    );
    Some(anchored)
}
