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
use std::path::Path;
use std::time::Duration;

use crate::constants::{
    GIT_BRANCHES_PER_REPO_MAX, GIT_COMMAND_TIMEOUT_SECONDS, GIT_WORKTREES_PER_REPO_MAX,
    SUBPROCESS_OUTPUT_BYTES_MAX,
};
use crate::process::{
    self, CommandOptions, CommandOutcome, ProcessExit, StderrConfig, StdoutCapture, StdoutConfig,
};
use crate::types::{NonRootAbsPath, SafeProjectsDir};

const GIT_STDOUT_BYTES_MAX: NonZeroUsize =
    NonZeroUsize::new(SUBPROCESS_OUTPUT_BYTES_MAX).expect("SUBPROCESS_OUTPUT_BYTES_MAX > 0");
const GIT_STREAM_LINES_MAX: NonZeroU64 = NonZeroU64::new(65_536).expect("65_536 > 0");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    pub path: NonRootAbsPath,
    pub repo_dir: NonRootAbsPath,
    pub branch: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RepoBranchState {
    pub default_branch: Option<String>,
    pub merged_or_gone_branches: HashSet<String>,
}

impl RepoBranchState {
    pub fn is_branch_merged_or_gone(&self, branch: &str) -> bool {
        if self.default_branch.as_deref() == Some(branch) {
            return false;
        }
        self.merged_or_gone_branches.contains(branch)
    }
}

/// Return whether `dir` looks like a Git checkout, worktree, or bare repository.
///
/// Rejects symlinks at `.git` to avoid traversing outside the scanned tree.
pub fn is_git_repo_dir(dir: &Path) -> bool {
    if let Ok(meta) = fs::symlink_metadata(dir.join(".git")) {
        let ft = meta.file_type();
        if ft.is_file() || ft.is_dir() {
            return true;
        }
    }
    let has_head =
        fs::symlink_metadata(dir.join("HEAD")).is_ok_and(|meta| meta.file_type().is_file());
    let has_objects =
        fs::symlink_metadata(dir.join("objects")).is_ok_and(|meta| meta.file_type().is_dir());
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
    let mut worktrees = Vec::new();
    let mut current_path: Option<&str> = None;
    let mut current_branch: Option<String> = None;
    let mut is_bare = false;
    let mut is_prunable = false;

    let mut flush = |path_opt: &mut Option<&str>,
                     branch_opt: &mut Option<String>,
                     bare: &mut bool,
                     prunable: &mut bool| {
        if worktrees.len() < GIT_WORKTREES_PER_REPO_MAX
            && let Some(raw_path) = path_opt.take()
            && !*bare
            && !*prunable
            && let Some(anchored) =
                anchor_under_projects(Path::new(raw_path), projects_dir, canon_projects_dir)
            && fs::symlink_metadata(anchored.as_path()).is_ok_and(|meta| meta.file_type().is_dir())
        {
            worktrees.push(GitWorktree {
                path: anchored,
                repo_dir: repo_dir.clone(),
                branch: branch_opt.take(),
            });
        }
        *path_opt = None;
        *branch_opt = None;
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
                    &mut is_bare,
                    &mut is_prunable,
                );
            }
            current_path = Some(path_str);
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
        &mut is_bare,
        &mut is_prunable,
    );

    assert!(worktrees.len() <= GIT_WORKTREES_PER_REPO_MAX);
    worktrees
}

/// Inspect a repository's default branch and every non-default local branch that
/// is either merged into the default branch or whose upstream is `[gone]`.
pub fn inspect_repo_branches(git_bin: &Path, repo_dir: &NonRootAbsPath) -> RepoBranchState {
    let (default_branch, merge_targets) = resolve_default_branch_targets(git_bin, repo_dir);
    let mut merged_or_gone_branches = HashSet::new();

    for target_ref in &merge_targets {
        let merged_arg = format!("--merged={target_ref}");
        if let Some(output) = run_git_capture(
            git_bin,
            repo_dir,
            &[
                "for-each-ref",
                &merged_arg,
                "--format=%(refname:short)",
                "refs/heads",
            ],
        ) {
            for line in output.lines().take(GIT_BRANCHES_PER_REPO_MAX) {
                let branch = line.trim();
                if !branch.is_empty() && default_branch.as_deref() != Some(branch) {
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
            "--format=%(refname:short)%09%(upstream:track)",
            "refs/heads",
        ],
    ) {
        for line in output.lines().take(GIT_BRANCHES_PER_REPO_MAX) {
            if let Some((branch_raw, track_raw)) = line.split_once('\t') {
                let branch = branch_raw.trim();
                let track = track_raw.trim();
                if !branch.is_empty()
                    && track == "[gone]"
                    && default_branch.as_deref() != Some(branch)
                {
                    merged_or_gone_branches.insert(branch.to_string());
                }
            }
        }
    }

    RepoBranchState {
        default_branch,
        merged_or_gone_branches,
    }
}

/// Return `true` only when `git status --porcelain` succeeds and reports zero
/// modified, staged, or untracked entries. Any error fails closed (`false`).
pub fn is_worktree_clean(git_bin: &Path, worktree_dir: &NonRootAbsPath) -> bool {
    let Some(output) = run_git_capture(git_bin, worktree_dir, &["status", "--porcelain"]) else {
        return false;
    };
    output.trim().is_empty()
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
        {
            let mut targets = vec![symref.to_string()];
            let local_ref = format!("refs/heads/{short}");
            if git_ref_exists(git_bin, repo_dir, &local_ref) {
                targets.push(local_ref);
            }
            return (Some(short.to_string()), targets);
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
            return (Some(short.to_string()), targets);
        }
    }

    (None, Vec::new())
}

fn git_ref_exists(git_bin: &Path, repo_dir: &NonRootAbsPath, full_ref: &str) -> bool {
    run_git_capture(
        git_bin,
        repo_dir,
        &["show-ref", "--verify", "--quiet", full_ref],
    )
    .is_some()
}

fn run_git_capture(git_bin: &Path, repo_dir: &NonRootAbsPath, sub_args: &[&str]) -> Option<String> {
    let mut args = Vec::with_capacity(sub_args.len().saturating_add(3));
    args.push(OsString::from("--no-optional-locks"));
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

fn anchor_under_projects(
    raw_path: &Path,
    projects_dir: &SafeProjectsDir,
    canon_projects_dir: Option<&Path>,
) -> Option<NonRootAbsPath> {
    if !raw_path.is_absolute() {
        return None;
    }
    if let Ok(rel) = raw_path.strip_prefix(projects_dir.as_path()) {
        if rel.as_os_str().is_empty() {
            return None;
        }
        return projects_dir
            .as_abs()
            .join_relative(rel)
            .ok()
            .and_then(|abs| NonRootAbsPath::try_from_abs(abs).ok());
    }
    if let Some(canon) = canon_projects_dir
        && let Ok(rel) = raw_path.strip_prefix(canon)
    {
        if rel.as_os_str().is_empty() {
            return None;
        }
        return projects_dir
            .as_abs()
            .join_relative(rel)
            .ok()
            .and_then(|abs| NonRootAbsPath::try_from_abs(abs).ok());
    }
    None
}
