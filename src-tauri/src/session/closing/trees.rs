//! Row 7: does work of the session exist only on this computer?
//!
//! [`own`] says which worktrees are the session's, [`only_here`] what in them is
//! nowhere else. Both only read. git looks at one worktree in a fraction of a
//! second, but a question to a remote takes seconds, and there may be many
//! sessions, so the pass never waits for it.

mod checkout;
mod commits;
mod elsewhere;
mod git;
mod index;
mod only_here;
mod own;
mod remote;
mod slots;
mod status;
#[cfg(test)]
mod testing;

use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use session_lifecycle::closing::{Ms, OwnWork, MINUTE};
use tokio::sync::Semaphore;
use tokio::time::timeout_at;

use self::checkout::Checkout;
use self::only_here::Look;
use self::own::{Found, Whose};
use super::beside::Beside;
use super::tabs::Tab;
use crate::auth::TenantScope;
use crate::process_deadline::KILL_GRACE;
use crate::terminal::transcript::transcript_search_dirs;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// After this time the worktrees of a session are looked at again. Somebody may
/// have pushed what was in them.
const AGAIN: Ms = 10 * MINUTE;

/// How old the list of worktrees by session may be for the pass, and for a
/// session that waits for the answer.
const LIST_KEPT: Ms = 5 * MINUTE;
const LIST_KEPT_NOW: Ms = MINUTE;

/// A look beside the pass may take this long, and one worktree of it this long.
const LONG: Duration = Duration::from_secs(10 * 60);
const ONE_TREE: Duration = Duration::from_secs(2 * 60);

/// A git that is killed at the end of its time takes a moment to end. What was
/// read before that is still worth having.
const ENDING: Duration = KILL_GRACE.saturating_mul(2);

static READINGS: LazyLock<Beside<Own>> = LazyLock::new(Beside::default);

/// How many worktrees are looked at at the same time, for all sessions together.
/// There is one git at a time for each of them. Somebody who waits for the answer
/// does not stand in line behind the pass.
static BESIDE_THE_PASS: Semaphore = Semaphore::const_new(2);
static ASKED_NOW: Semaphore = Semaphore::const_new(4);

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
    /// Whether these are all. One that cannot be read, or of which it cannot be
    /// told whose it is, is not among them.
    pub all_known: bool,
    pub only_here: Vec<Tree>,
    /// What could not be read, and why.
    pub unread: Vec<String>,
}

impl Own {
    fn unread(why: String) -> Self {
        Own {
            answer: OwnWork::Unread,
            trees: Vec::new(),
            all_known: false,
            only_here: Vec::new(),
            unread: vec![why],
        }
    }

    fn of(found: Found, looks: Vec<Look>) -> Self {
        let all_known = found.unread.is_empty();
        let mut only_here = Vec::new();
        let mut unread = found.unread;
        for look in looks {
            only_here.extend(look.only_here);
            unread.extend(look.unread);
        }
        Own {
            answer: match (only_here.is_empty(), unread.is_empty()) {
                (false, _) => OwnWork::OnlyHere,
                (true, false) => OwnWork::Unread,
                (true, true) => OwnWork::Saved,
            },
            trees: found.trees.into_iter().map(|tree| tree.path).collect(),
            all_known,
            only_here,
            unread,
        }
    }
}

/// A checkout that is not the session's own, with files it edited there that are
/// still changed or new.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Elsewhere {
    pub root: PathBuf,
    /// By their path in the checkout.
    pub files: Vec<String>,
}

/// What the files that a session edited outside its own trees are now.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Edited {
    pub still_modified: Vec<Elsewhere>,
    /// What could not be read, and why.
    pub unread: Vec<String>,
}

/// The files that a session and its subagents edited, wherever they are.
#[derive(Debug, Default)]
pub(super) struct Edits {
    pub files: BTreeSet<PathBuf>,
    /// What could not be read, and why. There may be more of them.
    pub unread: Vec<String>,
}

impl Edited {
    pub fn unread(why: String) -> Self {
        Edited {
            still_modified: Vec::new(),
            unread: vec![why],
        }
    }
}

/// The newest answer about the trees of the session in `tab`, which last did
/// something at `last_work`. Never waits: the reading runs beside the pass.
pub(super) fn own_work(tab: &Tab, last_work: Ms, now: Ms) -> Own {
    let look = || {
        let until = Instant::now() + LONG;
        let list_from = last_work.max(now - LIST_KEPT);
        look_at_its_own(Whose::of(tab), list_from, until, &BESIDE_THE_PASS)
    };
    READINGS
        .answer(tab.claude_session_id(), last_work, AGAIN, now, look)
        .unwrap_or_else(|| Own::unread("its own worktrees: still being read".into()))
}

/// The same, asked now, waiting for the answer `limit` at most.
pub(super) async fn own_work_now(tab: &Tab, now: Ms, limit: Duration) -> Own {
    let until = Instant::now() + limit.saturating_sub(ENDING);
    let look = look_at_its_own(Whose::of(tab), now - LIST_KEPT_NOW, until, &ASKED_NOW);
    READINGS
        .ask_now(tab.claude_session_id(), now, limit, look)
        .await
        .unwrap_or_else(|| Own::unread(format!("its own worktrees: {}", no_answer(limit))))
}

/// The same about a session that has no tab any more. `known`: the trees that
/// were its own when it had one. The others are looked for again, because they
/// may not have been readable then ([`Own::all_known`]).
pub(super) async fn look_after_close(
    session: &str,
    tenant: TenantScope,
    known: Vec<PathBuf>,
    now: Ms,
) -> Own {
    let until = Instant::now() + LONG;
    let whose = Whose::closed(session, tenant, known);
    look_at_its_own(whose, now - LIST_KEPT, until, &BESIDE_THE_PASS).await
}

/// What the subagents of the session in `tab` edited, waiting for the answer
/// `limit` at most.
pub(super) async fn edited_by_subagents(tab: &Tab, limit: Duration) -> Edits {
    let until = Instant::now() + limit.saturating_sub(ENDING);
    let session = tab.record.claude_session_id.clone();
    let account = tab.record.config_dir.clone();
    let look = move || {
        let accounts = transcript_search_dirs(account.as_deref());
        own::edited_by_subagents(&accounts, &session, until)
    };
    let edits = in_turn(&ASKED_NOW, until, look).await;
    edits.unwrap_or_else(|| Edits {
        files: BTreeSet::new(),
        unread: vec![format!("those of its subagents: {}", no_answer(limit))],
    })
}

/// Which of these files are changed or new in a checkout that is not one of the
/// session's `own`?
pub(super) async fn edited_elsewhere(edits: Edits, own: &Own, limit: Duration) -> Edited {
    let Edits { files, unread } = edits;
    let mut edited = if files.is_empty() {
        Edited::default()
    } else if !own.all_known {
        Edited::unread("which worktrees are its own was not all read".into())
    } else {
        let until = Instant::now() + limit.saturating_sub(ENDING);
        let (files, own) = (Vec::from_iter(files), own.trees.clone());
        let look = move || elsewhere::still_modified(&files, &own, until);
        let edited = in_turn(&ASKED_NOW, until, look).await;
        edited.unwrap_or_else(|| Edited::unread(no_answer(limit)))
    };
    edited.unread.extend(unread);
    edited
}

/// Forget the sessions nobody asks about any more.
pub(super) fn retain(wanted: impl Fn(&str) -> bool) {
    READINGS.retain(wanted);
}

async fn look_at_its_own(
    whose: Whose,
    list_from: Ms,
    until: Instant,
    line: &'static Semaphore,
) -> Own {
    let found = own::find(whose, list_from, until, line).await;
    look_through(found, until, line).await
}

async fn look_through(found: Found, until: Instant, line: &'static Semaphore) -> Own {
    let began = Instant::now();
    let looks = found.trees.iter().map(|tree| look(tree, until, line));
    let looks = futures::future::join_all(looks).await;
    let own = Own::of(found, looks);
    tracing::debug!(
        trees = own.trees.len(),
        answer = ?own.answer,
        ms = began.elapsed().as_millis() as u64,
        "looked for work that is only in the worktrees of a session"
    );
    own
}

fn look(
    tree: &Checkout,
    until: Instant,
    line: &'static Semaphore,
) -> impl Future<Output = Look> + Send + 'static {
    let path = tree.path.clone();
    let tree = tree.clone();
    let look = in_turn(line, until, move || {
        let workspace = crate::workspace_paths::runner_workspace_root().into_root();
        let until = until.min(Instant::now() + ONE_TREE);
        only_here::look(&tree, workspace.as_deref(), until)
    });
    async move {
        look.await.unwrap_or_else(|| Look {
            only_here: Vec::new(),
            unread: vec![format!("{}: there was no time left for it", path.display())],
        })
    }
}

/// Run `look` when it is its turn. None when it was not, or did not end, by
/// `until`.
async fn in_turn<T: Send + 'static>(
    line: &'static Semaphore,
    until: Instant,
    look: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let turn = timeout_at(until.into(), line.acquire()).await.ok()?.ok()?;
    // The turn is over when the look is, not when nobody waits for it any more: a
    // disk that does not answer must not get more and more of them.
    let look = spawn_blocking_tracked(move || {
        let _turn = turn;
        look()
    });
    let ends = until + ENDING.mul_f32(0.75);
    timeout_at(ends.into(), look).await.ok()?.ok()
}

fn no_answer(limit: Duration) -> String {
    format!("no answer within {} seconds", limit.as_secs())
}

#[cfg(test)]
mod tests;
