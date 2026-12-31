//! Is a `claude` live in a pane AND reading its terminal right now?
//!
//! Asked by every door that types into a pane it did not spawn a moment ago:
//! the session message poller's paste gate
//! (`crate::mcp::session_message_poller`) and the idle watcher's submit
//! ([`super::account_migration::prompt_when_idle`]; plan
//! `2026-11-22-runner-terminal-pages-follow-ups`, Phase 8 item 4).
//!
//! A pane's PTY can hold the operator's SHELL. After `/exit` its lifecycle
//! record stays `open` until the liveness poll notices, and a `❯` shell prompt
//! (starship, oh-my-posh) is an empty `❯` line with the cursor on it, which
//! passes every screen check. Without this check, a prompt pasted there is run
//! line by line as shell commands.

use super::graceful_exit::ClaudeProbe;

/// Does `probe` show a `claude` that reads its terminal?
///
/// We require process evidence: a `claude` image in the pane's inclusive
/// subtree that `is_foreground` says owns the terminal. A claude that exists
/// but does not read the terminal (one suspended with Ctrl-Z, or started with
/// `&`) leaves the shell prompt showing, so existence alone is not enough. An
/// unreadable process table says nothing either way, so it is not live here:
/// deferring is recoverable, typing into a shell is not.
pub(crate) fn claude_live(probe: &ClaudeProbe, is_foreground: impl Fn(u32) -> bool) -> bool {
    matches!(
        probe,
        ClaudeProbe::Readable(p) if p.subtree_claude.iter().any(|id| is_foreground(id.pid))
    )
}

/// Does `pid` belong to the foreground process group of its controlling
/// terminal, and is it not stopped? Read from `/proc/<pid>/stat`; an
/// unreadable file is `false` (fail closed).
#[cfg(target_os = "linux")]
pub(crate) fn pid_reads_its_terminal(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|stat| stat_says_foreground(&stat))
        .unwrap_or(false)
}

/// Windows has no job control: a process in the pane cannot be suspended or
/// backgrounded away from the console the way a Unix shell does it, so
/// existence in the subtree is the whole answer there.
#[cfg(windows)]
pub(crate) fn pid_reads_its_terminal(_pid: u32) -> bool {
    true
}

/// Other Unixes (macOS) have job control but no `/proc/<pid>/stat` to read the
/// foreground group from, so foreground cannot be established: fail closed.
/// (Today the process probe itself is `Unreadable` there, so the typed arm
/// never delivers on macOS either way; this keeps that true if the probe is
/// ever made to work.)
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn pid_reads_its_terminal(_pid: u32) -> bool {
    false
}

/// What a pane's processes say about the `claude` a prompt is meant for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaneClaude {
    /// One runs in the pane and reads its terminal.
    Live,
    /// The table was read and none does: the prompt on screen is a shell's.
    NotLive,
    /// The table could not be read: nothing is known, so nothing is typed yet.
    Unreadable(String),
    /// This platform can never answer (macOS and the other Unixes: no process
    /// probe, no foreground read). A caller there has the screen checks alone.
    NoAnswerHere,
}

/// [`PaneClaude`] for the pane whose PTY child is `root_pid`, from a fresh
/// read of the process table. Takes time (a process-table walk), so a caller
/// about to type re-reads the screen after it.
pub(crate) async fn pane_claude(root_pid: Option<u32>) -> PaneClaude {
    if !cfg!(any(target_os = "linux", windows)) {
        return PaneClaude::NoAnswerHere;
    }
    judge(
        &super::graceful_exit::probe_claude_under(root_pid, Vec::new()).await,
        pid_reads_its_terminal,
    )
}

/// Pure: [`claude_live`], with an unreadable table told apart from a table
/// that shows no live `claude`.
fn judge(probe: &ClaudeProbe, is_foreground: impl Fn(u32) -> bool) -> PaneClaude {
    match probe {
        ClaudeProbe::Unreadable(why) => PaneClaude::Unreadable(why.clone()),
        ClaudeProbe::Readable(_) if claude_live(probe, is_foreground) => PaneClaude::Live,
        ClaudeProbe::Readable(_) => PaneClaude::NotLive,
    }
}

/// Parse a `/proc/<pid>/stat` line: `true` when the state is not stopped
/// (`T`/`t`) and the process group (field 5) is the terminal's foreground
/// process group (field 8, `tpgid`). The fields are read after the LAST `)`,
/// because the command name in field 2 may itself contain spaces or `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_says_foreground(stat: &str) -> bool {
    let Some((_, after_name)) = stat.rsplit_once(')') else {
        return false;
    };
    let fields: Vec<&str> = after_name.split_whitespace().collect();
    // After `)`: [0]=state [1]=ppid [2]=pgrp [3]=session [4]=tty_nr [5]=tpgid
    let (Some(state), Some(pgrp), Some(tpgid)) = (fields.first(), fields.get(2), fields.get(5))
    else {
        return false;
    };
    if matches!(*state, "T" | "t") {
        return false;
    }
    match (pgrp.parse::<i64>(), tpgid.parse::<i64>()) {
        (Ok(pgrp), Ok(tpgid)) => tpgid > 0 && pgrp == tpgid,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::graceful_exit::{PaneProcesses, PaneRoot, ProcIdentity};

    fn pane(claudes: Vec<ProcIdentity>) -> ClaudeProbe {
        ClaudeProbe::Readable(PaneProcesses {
            provider: (!claudes.is_empty()).then(|| "claude".to_string()),
            subtree_claude: claudes,
            top_level_children: 0,
            exempted_children: Vec::new(),
            tracked_alive: vec![],
            root: PaneRoot::default(),
        })
    }

    #[test]
    fn only_a_foreground_claude_in_a_readable_table_is_live() {
        assert!(!claude_live(&pane(vec![]), |_| true));
        // An unreadable process table proves nothing, so it defers too.
        assert!(!claude_live(&ClaudeProbe::Unreadable("x".into()), |_| true));
        let live = pane(vec![ProcIdentity {
            pid: 42,
            started_at: 1,
        }]);
        assert!(claude_live(&live, |_| true));
        // A claude that exists but does not own the terminal (Ctrl-Z, `&`)
        // leaves the shell prompt showing: refused.
        assert!(!claude_live(&live, |_| false));
        assert_eq!(judge(&live, |_| true), PaneClaude::Live);
        assert_eq!(judge(&live, |_| false), PaneClaude::NotLive);
        assert_eq!(judge(&pane(vec![]), |_| true), PaneClaude::NotLive);
        assert_eq!(
            judge(&ClaudeProbe::Unreadable("x".into()), |_| true),
            PaneClaude::Unreadable("x".into())
        );
    }

    #[test]
    fn stat_foreground_parse() {
        // pid (comm) state ppid pgrp session tty_nr tpgid ...
        assert!(stat_says_foreground(
            "4242 (claude) S 100 4242 100 34816 4242 4194304 0"
        ));
        // Background job: pgrp is not the terminal's foreground group.
        assert!(!stat_says_foreground(
            "4242 (claude) S 100 4242 100 34816 100 4194304 0"
        ));
        // Stopped by Ctrl-Z.
        assert!(!stat_says_foreground(
            "4242 (claude) T 100 4242 100 34816 4242 4194304 0"
        ));
        // No controlling terminal.
        assert!(!stat_says_foreground(
            "4242 (claude) S 100 4242 100 0 -1 4194304 0"
        ));
        // A command name with spaces and `)` is skipped by the last `)`.
        assert!(stat_says_foreground("7 (we ird) name) R 1 7 1 34816 7 0"));
        assert!(!stat_says_foreground("garbage"));
    }
}
