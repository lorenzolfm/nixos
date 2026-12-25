//! Read-only inspection of `lune` worktree flows via `lune flow list`.
//!
//! Protects any worktree that has an active `lune` flow (for example `1/3 implement`,
//! `2/3 review`, `3/3 rebase`, `3/3 CI`, `3/3 in line`) from cleanup, even when no
//! process currently holds an open file descriptor or `cwd` inside the worktree
//! (such as while waiting on GitHub CI or a merge queue turn).
//!
//! Fails closed: if `lune` is present and `luned` is running (exit != 5) but
//! `lune flow list` fails, times out, truncates, or reports an unrecognized flow
//! badge, callers treat affected worktrees as active.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::num::{NonZeroI32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

use crate::cleanup::log;
use crate::constants::{LUNE_COMMAND_TIMEOUT_SECONDS, LUNE_FLOWS_MAX, SUBPROCESS_OUTPUT_BYTES_MAX};
use crate::process::{
    self, CommandOptions, CommandOutcome, ProcessExit, StderrConfig, StdoutCapture, StdoutConfig,
};
use crate::types::NonRootAbsPath;

const LUNE_STDOUT_BYTES_MAX: NonZeroUsize =
    NonZeroUsize::new(SUBPROCESS_OUTPUT_BYTES_MAX).expect("SUBPROCESS_OUTPUT_BYTES_MAX > 0");
const LUNE_STREAM_LINES_MAX: NonZeroU64 =
    NonZeroU64::new(65_536).expect("LUNE_STREAM_LINES_MAX > 0");
const LUNE_NO_DAEMON_EXIT_CODE: NonZeroI32 = NonZeroI32::new(5).expect("5 != 0");

/// Badge of a flow whose pull request landed, so nothing will build in its worktree again.
const MERGED_FLOW_BADGE: &str = "merged";

/// Closed set of terminal and paused badges emitted by `lune flow list` whose
/// worktrees have no actively executing flow step.
///
/// Any badge NOT in this list (including every `<step> <stage>` badge such as
/// `1/3 implement`, `2/3 review`, `3/3 CI`, `3/3 in line`, `3/3 rebase`, and any
/// future running badge) is treated as active (fail-closed).
const INACTIVE_FLOW_BADGES: &[&str] = &[
    // FlowDone
    MERGED_FLOW_BADGE,
    "ready",
    "reviewed",
    "fixed",
    // PauseReason::ALL
    "paused",
    "luned restarted",
    "step failed",
    "auth failed",
    "uncommitted changes",
    "no pull request",
    "pull request closed",
    "pull request is a draft",
    "pull request blocked",
    "pull request unstable",
    "remote head differs",
    "GitHub state unknown",
    "checks still pending",
    "rebase failed",
    "rebase incomplete",
    "rebase limit reached",
    "checks unreadable",
    "check never started",
    "CI fix made no commit",
    "CI fix limit reached",
    "push failed",
    "merge failed",
    "GitHub rate limit",
    "trust prompt",
    "network failed",
];

/// What a listed flow is doing, from least to most protective.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum FlowState {
    /// Its pull request landed.
    Merged,
    /// Paused, failed or otherwise finished without landing.
    Stopped,
    /// A step is running or waiting, with its badge (e.g. `"1/3 implement"`).
    Running(String),
}

impl FlowState {
    fn of_badge(badge: &str) -> Self {
        if is_flow_badge_running(badge) {
            Self::Running(badge.to_string())
        } else if badge.trim() == MERGED_FLOW_BADGE {
            Self::Merged
        } else {
            Self::Stopped
        }
    }
}

/// Protection verdict for a candidate path against `LuneFlows`.
///
/// Separate variants force every caller to handle probe failures exhaustively instead of
/// treating them as "no active flow", and tell a missing `luned` from a worktree without a flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LuneProtection<'a> {
    /// There is no `luned` to ask.
    NoDaemon,
    /// `luned` answered, and lists no flow there.
    NoFlow,
    MergedFlow,
    StoppedFlow,
    ActiveFlow(&'a str),
    ProbeUnavailable(&'a str),
}

impl LuneProtection<'_> {
    /// Whether no flow is running there, as far as `lune` can tell.
    pub const fn is_clear(self) -> bool {
        match self {
            Self::NoDaemon | Self::NoFlow | Self::MergedFlow | Self::StoppedFlow => true,
            Self::ActiveFlow(_) | Self::ProbeUnavailable(_) => false,
        }
    }
}

/// Outcome of probing `lune flow list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LuneFlows {
    /// `lune` is not installed on `PATH` or no `luned` daemon is running (exit 5).
    NoDaemon,
    /// Successfully queried `luned`; maps the worktree path of each flow (both raw and
    /// canonicalized when distinct) to its state.
    Listed(HashMap<PathBuf, FlowState>),
    /// `lune flow list` failed unexpectedly, timed out, or returned malformed output.
    ProbeFailed(String),
}

impl LuneFlows {
    /// Evaluate whether `scope_dir` or `candidate_path` (or their canonicalized paths)
    /// is protected by an active `lune` flow, or whether the probe itself failed.
    pub fn protection_for(
        &self,
        scope_dir: &NonRootAbsPath,
        canon_scope: Option<&Path>,
        candidate_path: Option<&NonRootAbsPath>,
        canon_candidate: Option<&Path>,
    ) -> LuneProtection<'_> {
        let flows = match self {
            Self::NoDaemon => return LuneProtection::NoDaemon,
            Self::ProbeFailed(err) => return LuneProtection::ProbeUnavailable(err.as_str()),
            Self::Listed(flows) => flows,
        };
        assert!(flows.len() <= LUNE_FLOWS_MAX);
        let paths: [Option<&Path>; 4] = [
            Some(scope_dir.as_path()),
            canon_scope,
            candidate_path.map(NonRootAbsPath::as_path),
            canon_candidate,
        ];
        // Worktrees can nest, so several flows can hold one path: the most protective decides.
        let state = flows
            .iter()
            .filter(|(root, _)| paths.iter().flatten().any(|path| path.starts_with(root)))
            .map(|(_, state)| state)
            .max();
        match state {
            None => LuneProtection::NoFlow,
            Some(FlowState::Merged) => LuneProtection::MergedFlow,
            Some(FlowState::Stopped) => LuneProtection::StoppedFlow,
            Some(FlowState::Running(badge)) => LuneProtection::ActiveFlow(badge.as_str()),
        }
    }

    /// Worktree paths of the flows that are running.
    pub fn running_roots(&self) -> impl Iterator<Item = &Path> {
        let flows = match self {
            Self::Listed(flows) => Some(flows),
            Self::NoDaemon | Self::ProbeFailed(_) => None,
        };
        flows
            .into_iter()
            .flatten()
            .filter(|(_, state)| matches!(state, FlowState::Running(_)))
            .map(|(root, _)| root.as_path())
    }
}

/// Probe `lune flow list` for the worktrees that have flows.
pub fn query_flows() -> LuneFlows {
    let Some(lune_bin) = process::find_executable_in_path("lune") else {
        return LuneFlows::NoDaemon;
    };
    query_flows_with_bin(&lune_bin)
}

/// Probe a specific `lune` executable for worktree flows.
pub fn query_flows_with_bin(lune_bin: &Path) -> LuneFlows {
    assert!(lune_bin.is_absolute(), "lune_bin must be absolute");

    let options = CommandOptions {
        program: lune_bin.as_os_str().to_os_string(),
        args: vec![OsString::from("flow"), OsString::from("list")],
        timeout: Duration::from_secs(LUNE_COMMAND_TIMEOUT_SECONDS),
        env_override: None,
        privilege_drop: None,
        stream_lines_max: LUNE_STREAM_LINES_MAX,
    };

    let outcome = process::run_command_streaming::<fn(&str), fn(&str)>(
        &options,
        StdoutConfig::Capture {
            bytes_max: LUNE_STDOUT_BYTES_MAX,
            on_line: None,
        },
        StderrConfig::Piped {
            tail_bytes_max: 4096,
            on_line: None,
        },
    );

    match outcome {
        // Lune can exit successfully but substitute IDs for every path when
        // it cannot load the worktree map. No worktree can be cleared then.
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stderr_tail,
            ..
        } if stderr_tail.contains("lune: worktrees are named by their ids") => {
            LuneFlows::ProbeFailed(stderr_tail.trim().to_string())
        }
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::Complete { text, .. },
            ..
        } => match parse_lune_flow_list(&text) {
            Ok(flows) => LuneFlows::Listed(flows),
            Err(err) => LuneFlows::ProbeFailed(err),
        },
        CommandOutcome::Completed {
            exit: ProcessExit::NonZero(code),
            ..
        } if code == LUNE_NO_DAEMON_EXIT_CODE => LuneFlows::NoDaemon,
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::Truncated { .. },
            ..
        } => LuneFlows::ProbeFailed(
            "lune flow list stdout exceeded SUBPROCESS_OUTPUT_BYTES_MAX".to_string(),
        ),
        CommandOutcome::Completed {
            exit: ProcessExit::Success,
            stdout: StdoutCapture::NotCaptured { .. },
            ..
        } => unreachable!("query_flows requested StdoutConfig::Capture"),
        other => {
            let detail = other
                .failure_detail()
                .expect("non-success CommandOutcome always has failure_detail");
            LuneFlows::ProbeFailed(detail)
        }
    }
}

/// Parse stdout of `lune flow list` into the state of each worktree's flow.
///
/// A summary needs an absolute path, a flow and mode, an optional agent,
/// and a badge. An unresolved worktree ID makes the snapshot unsafe to use.
pub fn parse_lune_flow_list(raw: &str) -> Result<HashMap<PathBuf, FlowState>, String> {
    if raw.len() > SUBPROCESS_OUTPUT_BYTES_MAX {
        return Err("lune flow list output exceeded SUBPROCESS_OUTPUT_BYTES_MAX".to_string());
    }

    let mut flows: HashMap<PathBuf, FlowState> = HashMap::new();
    let max_lines = LUNE_FLOWS_MAX.saturating_mul(4);
    let mut lines_seen: usize = 0;

    for line in raw.lines() {
        lines_seen = lines_seen.saturating_add(1);
        if lines_seen > max_lines {
            return Err(format!("lune flow list exceeded {max_lines} lines limit"));
        }

        let trimmed_end = line.trim_end_matches('\r');
        if trimmed_end.is_empty()
            || trimmed_end.starts_with(' ')
            || trimmed_end.starts_with('\t')
            || trimmed_end.starts_with("flows:")
            || trimmed_end.starts_with("github:")
            || trimmed_end == "no active flows"
        {
            continue;
        }

        if !trimmed_end.starts_with('/') {
            // Folders::named also falls back to an ID for a single missing
            // worktree. Only a failure to load the entire map warns on stderr.
            if let Some((id, _)) = trimmed_end
                .strip_prefix("worktree ")
                .and_then(|row| row.split_once("  "))
                && id.len() == 16
                && id.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(format!("lune flow list has no path for worktree {id}"));
            }

            // The scan and every pre-deletion recheck run in the same user process.
            static WARN_UNKNOWN_HEADER: Once = Once::new();
            WARN_UNKNOWN_HEADER.call_once(|| {
                let header: String = trimmed_end.chars().take(200).collect();
                log(&format!(
                    "warning: ignoring unknown lune flow list header: {header:?}"
                ));
            });
            continue;
        }

        let (worktree, badge) = parse_lune_flow_summary(trimmed_end)?;
        let state = FlowState::of_badge(badge);

        let raw_buf = worktree.as_path().to_path_buf();
        let canon_opt = fs::canonicalize(&raw_buf)
            .ok()
            .filter(|canon| canon != &raw_buf);
        for root in canon_opt.into_iter().chain([raw_buf]) {
            let kept = flows.entry(root).or_insert_with(|| state.clone());
            if *kept < state {
                *kept = state.clone();
            }
        }
        if flows.len() > LUNE_FLOWS_MAX {
            return Err(format!(
                "lune flow list exceeded {LUNE_FLOWS_MAX} flows limit"
            ));
        }
    }

    assert!(flows.len() <= LUNE_FLOWS_MAX);
    Ok(flows)
}

/// Parse one absolute-path summary before deciding whether it protects a worktree.
fn parse_lune_flow_summary(line: &str) -> Result<(NonRootAbsPath, &str), String> {
    assert!(line.starts_with('/'));
    let mut columns = line.splitn(3, "  ");
    let raw_path = columns.next().expect("splitn yields the path first");
    let (Some(flow_and_mode), Some(status)) = (columns.next(), columns.next()) else {
        return Err(format!(
            "malformed lune flow list line (missing columns): {line:?}"
        ));
    };

    // Lune does not escape separators in paths or names. A missing or
    // second mode delimiter can mean the path was cut short.
    let valid_flow = flow_and_mode
        .strip_suffix(')')
        .and_then(|flow| flow.rsplit_once(" ("))
        .is_some_and(|(name, mode)| !name.is_empty() && !name.starts_with(' ') && !mode.is_empty());
    let another_mode = status.contains(" (interactive)  ") || status.contains(" (unattended)  ");
    if !valid_flow || another_mode {
        return Err(format!(
            "malformed lune flow list line (invalid or ambiguous flow and mode): {line:?}"
        ));
    }

    // Stage labels can contain double spaces, even before a word like
    // "paused". Strip only Lune's known agent column and keep the entire
    // remaining badge. A new agent will conservatively count as active.
    let badge = match status.split_once("  ") {
        Some((agent, badge)) if agent.trim().is_empty() || badge.trim().is_empty() => None,
        Some(("agy" | "claude" | "codex" | "pi" | "unknown", badge)) => Some(badge),
        None if status.trim().is_empty() => None,
        _ => Some(status),
    };
    let Some(badge) = badge else {
        return Err(format!(
            "malformed lune flow list line (empty agent or badge): {line:?}"
        ));
    };

    let worktree = NonRootAbsPath::from_absolute(Path::new(raw_path))
        .map_err(|err| format!("invalid worktree path in lune flow list ({raw_path:?}): {err}"))?;
    Ok((worktree, badge.trim()))
}

/// Return whether a `lune flow list` status badge represents a running/active flow.
///
/// Known terminal/paused badges return `false`; every step-prefixed badge
/// (`<n>/<m> ...`) and any unrecognized badge returns `true` (fail-closed).
pub fn is_flow_badge_running(badge: &str) -> bool {
    let trimmed = badge.trim();
    assert!(!trimmed.is_empty(), "badge must be non-empty");
    !INACTIVE_FLOW_BADGES.contains(&trimmed)
}
