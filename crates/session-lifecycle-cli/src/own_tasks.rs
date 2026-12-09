//! `own-tasks`: the live background tasks of one `claude` session, classified
//! by the kernel (`session_lifecycle::classify_session`). `/finish-session`
//! step 0.6 (Phase 55) calls it from inside the session, so by default the
//! session is the nearest `claude` ancestor of this process.
//!
//! Exit contract (the step's): a live background task nothing can classify
//! refuses the finish; no live background task proceeds.
//!
//! - `none` (exit 0): no child of the `claude` is doing work (no child, or
//!   every child is positively the session's own MCP shim).
//! - `work` (3): at least one child is doing work (or matches no measured
//!   chain) and every child was read.
//! - `unclassified` (3): at least one child could not be read well enough to
//!   say. Kept apart from `work` so a log can say which.
//! - `unknown` (4): the `claude` itself could not be bound, so nothing about
//!   its children is known.
//!
//! LIMIT: the stray-wait proofs ([`session_lifecycle::StrayContext`]) are not
//! evaluated here, so a background shell that can never finish reads as `work`
//! like any other. That can only withhold a finish, never allow one.

use serde::Serialize;
use session_lifecycle::{classify_session, ChildClass};

use crate::adapters::proc::Proc;

#[derive(Debug, Clone, Serialize)]
pub struct Task {
    pub pid: u32,
    pub image: Option<String>,
    pub class: &'static str,
    pub reason: String,
    pub chain: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OwnTasks {
    pub claude_pid: u32,
    pub verdict: &'static str,
    pub exit_code: i32,
    pub tasks: Vec<Task>,
    pub refusal: Option<String>,
    pub strays: &'static str,
}

pub fn own_tasks(proc: &Proc, claude_pid: u32) -> OwnTasks {
    let first = proc.table();
    let argv = proc.argv_map(&first, claude_pid);
    let fresh = proc.table();
    let sv = classify_session(proc.platform(), claude_pid, &first, Some(&argv), &fresh);
    let tasks: Vec<Task> = sv
        .children
        .iter()
        .map(|c| Task {
            pid: c.pid,
            image: first.row(c.pid).and_then(|r| r.image.clone()),
            class: c.class.word(),
            reason: c.reason.clone(),
            chain: c.chain,
        })
        .collect();
    let (verdict, exit_code) = if sv.refusal.is_some() {
        ("unknown", 4)
    } else if sv
        .children
        .iter()
        .all(|c| c.class == ChildClass::ShimOrPump)
    {
        ("none", 0)
    } else if sv.children.iter().any(|c| c.class == ChildClass::Unknown) {
        ("unclassified", 3)
    } else {
        ("work", 3)
    };
    OwnTasks {
        claude_pid,
        verdict,
        exit_code,
        tasks,
        refusal: sv.refusal,
        strays: "not_evaluated",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::proc::fake::{add, tmp};

    const SHIM: [&str; 4] = [
        "/usr/bin/python3",
        "/home/x/qontinui-claude-config/scripts/coord-mcp-shim.py",
        "--credential",
        "/tmp/cred",
    ];

    #[test]
    fn no_children_and_a_shim_alone_proceed() {
        let root = tmp("own-none");
        add(&root, 10, "claude", 1, 1, &["claude"]);
        let p = Proc::at(&root);
        let r = own_tasks(&p, 10);
        assert_eq!((r.verdict, r.exit_code), ("none", 0), "{r:?}");
        add(&root, 11, "python3", 10, 2, &SHIM);
        let r = own_tasks(&p, 10);
        assert_eq!((r.verdict, r.exit_code), ("none", 0), "{r:?}");
        assert_eq!(r.tasks[0].class, "shim_or_pump");
    }

    #[test]
    fn a_background_shell_refuses_the_finish() {
        let root = tmp("own-work");
        add(&root, 10, "claude", 1, 1, &["claude"]);
        add(&root, 11, "python3", 10, 2, &SHIM);
        add(&root, 12, "bash", 10, 3, &["bash", "-c", "sleep 600"]);
        let r = own_tasks(&Proc::at(&root), 10);
        assert_eq!((r.verdict, r.exit_code), ("work", 3), "{r:?}");
    }

    #[test]
    fn a_child_nobody_can_read_refuses_as_unclassified() {
        let root = tmp("own-unk");
        add(&root, 10, "claude", 1, 1, &["claude"]);
        // an unfamiliar child with no readable command line
        add(&root, 13, "mystery", 10, 4, &[]);
        let r = own_tasks(&Proc::at(&root), 10);
        assert_eq!((r.verdict, r.exit_code), ("unclassified", 3), "{r:?}");
    }

    #[test]
    fn a_host_with_no_proc_at_all_is_unknown_not_none() {
        // A non-Linux host has no /proc directory: the table is empty and
        // the claude is unbound, so the answer is UNKNOWN, never `none`.
        let root = tmp("own-noproc").join("absent");
        let p = Proc::at(&root);
        assert_eq!(p.platform(), session_lifecycle::Platform::Linux);
        let r = own_tasks(&p, 10);
        assert_eq!((r.verdict, r.exit_code), ("unknown", 4), "{r:?}");
    }

    #[test]
    fn an_unbound_claude_is_unknown_not_none() {
        let root = tmp("own-gone");
        let r = own_tasks(&Proc::at(&root), 999);
        assert_eq!((r.verdict, r.exit_code), ("unknown", 4), "{r:?}");
        assert!(r.refusal.is_some());
    }
}
