//! Row 7: does work of the session exist only on this computer?

use std::path::PathBuf;
use std::time::Duration;

use session_lifecycle::closing::{Ms, OwnWork};

use super::tabs::Tab;

/// A worktree of the session with work that is nowhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tree {
    pub path: PathBuf,
    /// Changed and new files, by their path in the tree.
    pub files: Vec<String>,
    /// Commits the remote does not have.
    pub commits: Vec<String>,
    /// From when the oldest of it is.
    pub since: Ms,
}

impl Tree {
    /// `2 changed files and 1 commit exist only in D:/…`
    pub fn in_words(&self) -> String {
        let count = |n: usize, one: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {one}s")),
        };
        let what: Vec<String> = [
            count(self.files.len(), "changed file"),
            count(self.commits.len(), "commit"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let exist = if self.files.len() + self.commits.len() == 1 {
            "exists"
        } else {
            "exist"
        };
        format!(
            "{} {exist} only in {}",
            what.join(" and "),
            self.path.display()
        )
    }
}

/// What is known about the session's own trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Own {
    pub answer: OwnWork,
    /// All of its trees, with or without such work.
    pub trees: Vec<PathBuf>,
    pub only_here: Vec<Tree>,
    /// What could not be read, and why.
    pub unread: Vec<String>,
}

impl Own {
    fn unread() -> Self {
        Own {
            answer: OwnWork::Unread,
            trees: Vec::new(),
            only_here: Vec::new(),
            unread: vec!["its own worktrees".into()],
        }
    }
}

/// The newest answer about the trees of the session in `tab`, which last did
/// something at `last_work`. Never waits: the reading runs beside the pass.
pub(super) fn own_work(_tab: &Tab, _last_work: Ms, _now: Ms) -> Own {
    Own::unread()
}

/// The same, asked now, waiting for the answer `limit` at most.
pub(super) async fn own_work_now(_tab: &Tab, _now: Ms, _limit: Duration) -> Own {
    Own::unread()
}

/// Files of one checkout that is not the session's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Elsewhere {
    pub root: PathBuf,
    pub files: Vec<String>,
}

/// Which of `files` lie outside the trees in `own` and are still modified or new
/// there, by checkout.
pub(super) async fn edited_elsewhere(
    _files: Vec<PathBuf>,
    _own: Vec<PathBuf>,
    _limit: Duration,
) -> Result<Vec<Elsewhere>, String> {
    Err("not built yet".into())
}

/// The same about `trees`, whoever they belong to, for the look after a close.
pub(super) async fn look_at(_trees: Vec<PathBuf>) -> Own {
    Own::unread()
}
