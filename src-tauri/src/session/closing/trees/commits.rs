//! Which commits of a worktree neither its default branch nor a remote has.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use session_lifecycle::closing::{Ms, SECOND};

use super::git::Git;
use super::remote;

/// How often a remote is asked for the older commits of a branch. Enough to find
/// the exact place among 64 of them.
const QUESTIONS: usize = 6;

/// Commits that are elsewhere, with all they are built on. That stays so, and
/// nobody has to look for them again.
static ELSEWHERE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

fn known_elsewhere() -> MutexGuard<'static, HashSet<String>> {
    ELSEWHERE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Commit {
    pub sha: String,
    /// When it was made, by its own word.
    pub at: Ms,
}

/// The commits of `head` that are nowhere else, the newest first. Empty when
/// each of them is known to be elsewhere, `Err` when that could not be found out.
pub(super) fn nowhere_else(git: &Git, head: &str) -> Result<Vec<Commit>, String> {
    if known_elsewhere().contains(head) {
        return Ok(Vec::new());
    }
    let commits = look_everywhere(git, head)?;
    if commits.is_empty() {
        known_elsewhere().insert(head.to_string());
    }
    Ok(commits)
}

/// The cheap questions come first: most work has landed, and nearly all the rest
/// is on a branch that was pushed.
fn look_everywhere(git: &Git, head: &str) -> Result<Vec<Commit>, String> {
    // Most often this one branch has it all. To go through all branches of the
    // remotes takes a second when there are thousands of them.
    let main = "refs/remotes/origin/HEAD".to_string();
    if without(git, head, &[main]).is_ok_and(|rest| rest.is_empty()) {
        return Ok(Vec::new());
    }
    let mut elsewhere = vec!["--remotes".to_string()];
    let mut commits = without(git, head, &elsewhere)?;
    if commits.is_empty() {
        return Ok(commits);
    }

    let remotes = git.lines(&["remote"])?;
    let default = default_branch(git, remotes.is_empty());
    if remotes.is_empty() {
        elsewhere.extend(default.clone());
        commits = without(git, head, &elsewhere)?;
        if commits.is_empty() {
            return Ok(commits);
        }
    }
    let landed = default.map_or(Ok(HashSet::new()), |branch| landed(git, &branch, head));
    if let Ok(landed) = &landed {
        if rest_of(git, &commits, landed)?.is_empty() {
            return Ok(Vec::new());
        }
    }

    let remotes = with_urls(git, &remotes);
    if one_has(git, &remotes, head)? {
        return Ok(Vec::new());
    }
    // Then it is only here, unless it landed and that could not be read.
    let landed = landed?;
    let has = |commit: &str| one_has(git, &remotes, commit).unwrap_or(false);
    if let Some(known) = newest_known(&commits, has) {
        elsewhere.push(known);
        commits = without(git, head, &elsewhere)?;
    }
    rest_of(git, &commits, &landed)
}

/// Those of `commits` that did not land. None when all that is left changes
/// nothing: most merges only bring together what is elsewhere, but in some a
/// conflict was resolved.
fn rest_of(git: &Git, commits: &[Commit], landed: &HashSet<String>) -> Result<Vec<Commit>, String> {
    let rest = commits
        .iter()
        .filter(|commit| !landed.contains(&commit.sha));
    let rest: Vec<Commit> = rest.cloned().collect();
    for commit in &rest {
        if changes_something(git, &commit.sha)? {
            return Ok(rest);
        }
    }
    Ok(Vec::new())
}

/// The branch that work lands on: the remote's, or in a repository without a
/// remote its own.
fn default_branch(git: &Git, no_remote: bool) -> Option<String> {
    if no_remote {
        let is_there = |branch: &&str| {
            git.lines(&["rev-parse", "--verify", "--quiet", branch])
                .is_ok()
        };
        let own = ["refs/heads/main", "refs/heads/master"];
        return own.into_iter().find(is_there).map(str::to_string);
    }
    crate::git_trunk::resolve_trunk_branch(&git.tree.git_dir)
        .map(|branch| format!("refs/remotes/origin/{branch}"))
}

/// The commits of `head` that are not in `elsewhere`, each one before those it
/// is built on.
fn without(git: &Git, head: &str, elsewhere: &[String]) -> Result<Vec<Commit>, String> {
    let mut args = vec!["rev-list", "--topo-order", "--timestamp", head, "--not"];
    args.extend(elsewhere.iter().map(String::as_str));
    let lines = git.lines(&args)?;
    let commits: Option<Vec<Commit>> = lines.iter().map(|line| commit(line)).collect();
    commits.ok_or_else(|| "git rev-list printed something that is not a commit".to_string())
}

/// `<seconds> <sha>`
fn commit(line: &str) -> Option<Commit> {
    let (seconds, sha) = line.split_once(' ')?;
    Some(Commit {
        sha: sha.to_string(),
        at: seconds.parse::<Ms>().ok()? * SECOND,
    })
}

/// The commits of `head` with a change that `branch` has, too. Merges are never
/// among them, git does not compare those.
fn landed(git: &Git, branch: &str, head: &str) -> Result<HashSet<String>, String> {
    let lines = git.lines(&["cherry", branch, head])?;
    let landed = lines.iter().filter_map(|line| line.strip_prefix("- "));
    Ok(landed.map(str::to_string).collect())
}

/// Does `commit` change anything? Of a merge, git shows only what comes from none
/// of its parents. With lines around it, it would also show two changes that came
/// from different parents and lie close together.
fn changes_something(git: &Git, commit: &str) -> Result<bool, String> {
    // `git diff-tree` would not listen to the settings of the user, but it fails
    // when the index is broken, which has nothing to do with this.
    let printed = git.ask(&[
        "show",
        "--format=",
        "--cc",
        "--unified=0",
        "--root",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-show-signature",
        "--ignore-submodules=none",
        commit,
    ])?;
    Ok(!printed.out.is_empty())
}

/// The remotes and their addresses, or why there is none.
type Remotes = Vec<(String, Result<String, String>)>;

/// `origin` first: most often it is the one that has the commit.
fn with_urls(git: &Git, names: &[String]) -> Remotes {
    let url = |name: &String| {
        let lines = git.lines(&["remote", "get-url", name])?;
        lines
            .into_iter()
            .next()
            .ok_or("it has no address".to_string())
    };
    let mut remotes: Remotes = names.iter().map(|name| (name.clone(), url(name))).collect();
    remotes.sort_by_key(|(name, _)| name != "origin");
    remotes
}

/// Does one of the remotes have `commit`? The yes of one is enough, a no takes
/// all of them.
fn one_has(git: &Git, remotes: &Remotes, commit: &str) -> Result<bool, String> {
    if known_elsewhere().contains(commit) {
        return Ok(true);
    }
    let mut unanswered = None;
    for (name, url) in remotes {
        let has = |url: &String| remote::has(url, commit, &git.tree.path, git.until);
        match url.as_ref().map_err(String::clone).and_then(has) {
            Ok(true) => {
                known_elsewhere().insert(commit.to_string());
                return Ok(true);
            }
            Ok(false) => {}
            Err(why) => unanswered = Some(format!("whether {name} has its commits: {why}")),
        }
    }
    unanswered.map_or(Ok(false), Err)
}

/// The newest of `commits` that a remote has. The first of them it does not have;
/// older ones it may, from a branch that was pushed, deleted there, and worked on.
fn newest_known(commits: &[Commit], has: impl Fn(&str) -> bool) -> Option<String> {
    let mut unknown = 0;
    let mut known = commits.len();
    for _ in 0..QUESTIONS {
        if known - unknown < 2 {
            break;
        }
        let middle = unknown + (known - unknown) / 2;
        if has(&commits[middle].sha) {
            known = middle;
        } else {
            unknown = middle;
        }
    }
    commits.get(known).map(|commit| commit.sha.clone())
}

#[cfg(test)]
#[path = "commits_tests.rs"]
mod tests;
