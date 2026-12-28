//! Which commits of a worktree neither its default branch nor a remote has.
//!
//! A merge whose conflict was resolved entirely to one side changes nothing by
//! itself and is not counted: both sides are elsewhere, only the choice is lost.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use session_lifecycle::closing::{Ms, SECOND};

use super::git::Git;
use super::remote::{self, Remote};

/// How often a remote is asked for the older commits of a branch. Enough to find
/// the exact place among 64 of them.
const QUESTIONS: usize = 6;

/// How many commits are compared in one question. Windows takes no more than
/// 32,000 characters for one command.
const AT_ONCE: usize = 200;

/// Commits that are elsewhere, with all they are built on. That stays so, and
/// nobody has to look for them again.
static ELSEWHERE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// The last answer about each worktree that had commits of its own, by git's
/// folder for it.
static ONLY_HERE: LazyLock<Mutex<HashMap<PathBuf, OnlyHere>>> = LazyLock::new(Mutex::default);

#[derive(Clone)]
struct OnlyHere {
    head: String,
    commits: Vec<Commit>,
    /// The newest commit below `head` that a remote has, once that was found out.
    known: Option<Option<String>>,
}

fn locked<T>(kept: &'static LazyLock<Mutex<T>>) -> MutexGuard<'static, T> {
    kept.lock().unwrap_or_else(PoisonError::into_inner)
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
    if locked(&ELSEWHERE).contains(head) {
        return Ok(Vec::new());
    }
    let commits = look_everywhere(git, head)?;
    if commits.is_empty() {
        locked(&ELSEWHERE).insert(head.to_string());
        locked(&ONLY_HERE).remove(&git.tree.git_dir);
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
    let remotes = git.lines(&["remote"])?;
    let defaults = default_branches(git, &remotes);
    let mut elsewhere = vec!["--remotes".to_string()];
    if remotes.is_empty() {
        elsewhere.extend(defaults.clone()?);
    }
    let mut commits = without(git, head, &elsewhere);
    if let (Err(_), Ok(defaults)) = (&commits, &defaults) {
        // One broken branch of a remote is enough for that. The remote can still
        // be asked.
        elsewhere.clone_from(defaults);
        commits = without(git, head, &elsewhere);
    }
    let landed = match (&commits, defaults) {
        (Ok(commits), Ok(defaults)) => landed(git, &defaults, head, commits),
        (_, Err(why)) => Err(why),
        // Nothing to look for it in.
        (Err(_), _) => Ok(HashSet::new()),
    };
    if let (Ok(commits), Ok(landed)) = (&commits, &landed) {
        if rest_of(git, commits, landed).is_empty() {
            return Ok(Vec::new());
        }
    }

    let last = locked(&ONLY_HERE).get(&git.tree.git_dir).cloned();
    let last = last.filter(|last| last.head == head);
    let remotes = remote::all(git, &remotes);
    match one_has(git, &remotes, head) {
        Ok(true) => return Ok(Vec::new()),
        Ok(false) => {}
        // It was nowhere else when they were last asked, and it is the same.
        Err(why) => return last.map(|last| last.commits).ok_or(why),
    }
    // Then it is only here, unless it landed and that could not be read. What
    // fails from here on only makes the list longer than it has to be.
    let (mut commits, landed) = (commits?, landed?);
    let known = last.and_then(|last| last.known).or_else(|| {
        let mut all_answered = true;
        let has = |commit: &str| {
            one_has(git, &remotes, commit).unwrap_or_else(|_| {
                all_answered = false;
                false
            })
        };
        let known = newest_known(&commits, has);
        (all_answered || known.is_some()).then_some(known)
    });
    if let Some(Some(known)) = &known {
        elsewhere.push(known.clone());
        commits = without(git, head, &elsewhere).unwrap_or(commits);
    }
    let commits = rest_of(git, &commits, &landed);
    let answer = OnlyHere {
        head: head.to_string(),
        commits: commits.clone(),
        known,
    };
    locked(&ONLY_HERE).insert(git.tree.git_dir.clone(), answer);
    Ok(commits)
}

/// Those of `commits` that did not land. None when all that is left changes
/// nothing: most merges only bring together what is elsewhere, but in some a
/// conflict was resolved. One that cannot be read counts.
fn rest_of(git: &Git, commits: &[Commit], landed: &HashSet<String>) -> Vec<Commit> {
    let rest = commits
        .iter()
        .filter(|commit| !landed.contains(&commit.sha));
    let rest: Vec<Commit> = rest.cloned().collect();
    let counts = |commit: &Commit| changes_something(git, &commit.sha).unwrap_or(true);
    if rest.iter().any(counts) {
        rest
    } else {
        Vec::new()
    }
}

/// The branches that work lands on: that of each remote, or in a repository
/// without a remote its own.
fn default_branches(git: &Git, remotes: &[String]) -> Result<Vec<String>, String> {
    let named = |places: &[String]| {
        let mut args = vec!["for-each-ref", "--format=%(refname)"];
        args.extend(places.iter().map(String::as_str));
        let printed = git.ask(&args)?;
        if !printed.err.is_empty() {
            // A broken one is only left out of the list.
            return Err(format!("git for-each-ref warned: {}", printed.why()));
        }
        let there = String::from_utf8_lossy(&printed.out);
        let mut places = places.iter();
        let found = places.find(|place| there.lines().any(|line| line == *place));
        Ok::<_, String>(found.cloned())
    };
    if remotes.is_empty() {
        let own = ["main", "master"].map(|branch| format!("refs/heads/{branch}"));
        if let Some(own) = named(&own)? {
            return Ok(vec![own]);
        }
        // The main checkout is the first in the list.
        let list = git.lines(&["worktree", "list", "--porcelain"])?;
        let main = list.iter().take_while(|line| !line.is_empty());
        let mut at = main.filter_map(|line| line.strip_prefix("HEAD "));
        return Ok(at.next().map(str::to_string).into_iter().collect());
    }
    let mut branches = Vec::new();
    for remote in remotes {
        let of_it = ["HEAD", "main", "master"].map(|name| format!("refs/remotes/{remote}/{name}"));
        branches.extend(named(&of_it)?);
    }
    Ok(branches)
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
        at: seconds.parse::<Ms>().ok()?.saturating_mul(SECOND),
    })
}

/// Those of `commits`, all of them of `head`, whose change one of `branches` has,
/// too. Merges are never among them, git does not compare those.
fn landed(
    git: &Git,
    branches: &[String],
    head: &str,
    commits: &[Commit],
) -> Result<HashSet<String>, String> {
    let ours: HashSet<&str> = commits.iter().map(|commit| commit.sha.as_str()).collect();
    let mut landed = HashSet::new();
    for branch in branches {
        let sides = format!("{branch}...{head}");
        let alike = git.lines(&["rev-list", "--cherry-mark", "--no-merges", &sides])?;
        let alike: Vec<&str> = alike.iter().filter_map(|l| l.strip_prefix('=')).collect();
        // White space makes no difference to git there, but it may be the work.
        let changes = changes(git, &alike)?;
        let theirs = changes
            .iter()
            .filter(|(sha, _)| !ours.contains(sha.as_str()));
        let theirs: HashSet<u64> = theirs.map(|(_, change)| *change).collect();
        let same = changes.iter().filter(|(_, change)| theirs.contains(change));
        landed.extend(same.map(|(sha, _)| sha.clone()));
    }
    Ok(landed)
}

/// What each of `commits` changes, to the letter, but not in which lines, as a
/// number that no two changes have but by a chance of one in billions.
fn changes(git: &Git, commits: &[&str]) -> Result<Vec<(String, u64)>, String> {
    let mut changes = Vec::new();
    for some in commits.chunks(AT_ONCE) {
        let mut args = vec![
            "show",
            "--format=commit %H",
            "--full-index",
            "--no-color",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-show-signature",
        ];
        args.extend(some);
        let printed = git.ask(&args)?;
        if printed.cut {
            return Err("git show printed more than can be kept".into());
        }
        // Lines of a file never begin like this: git puts a sign before each.
        let mut index: &[u8] = b"";
        let mut change = DefaultHasher::new();
        for line in printed.out.split(|byte| *byte == b'\n') {
            if let Some(sha) = line.strip_prefix(b"commit ") {
                let sha = String::from_utf8_lossy(sha).into_owned();
                change = DefaultHasher::new();
                changes.push((sha, change.finish()));
                continue;
            }
            if line.starts_with(b"index ") {
                index = line;
                continue;
            }
            let line = match line {
                // Between two commits, and never of a file.
                [] => continue,
                line if line.starts_with(b"@@ ") => b"@@",
                // All that is said of such a file.
                line if line.starts_with(b"Binary files ") => index,
                line => line,
            };
            line.hash(&mut change);
            if let Some(last) = changes.last_mut() {
                last.1 = change.finish();
            }
        }
    }
    Ok(changes)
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
    if printed.out.is_empty() && printed.cut {
        return Err("git show printed more than can be kept".into());
    }
    Ok(!printed.out.is_empty())
}

/// Does one of the remotes have `commit`? The yes of one is enough, a no takes
/// all of them.
fn one_has(git: &Git, remotes: &[Remote], commit: &str) -> Result<bool, String> {
    if locked(&ELSEWHERE).contains(commit) {
        return Ok(true);
    }
    let mut unanswered = None;
    for remote in remotes {
        match remote.has(commit, &git.tree.path, git.until) {
            Ok(true) => {
                locked(&ELSEWHERE).insert(commit.to_string());
                return Ok(true);
            }
            Ok(false) => {}
            Err(why) => {
                unanswered = Some(format!("whether {} has its commits: {why}", remote.name));
            }
        }
    }
    unanswered.map_or(Ok(false), Err)
}

/// The newest of `commits` that a remote has. The first of them it does not have;
/// older ones it may, from a branch that was pushed, deleted there, and worked on.
fn newest_known(commits: &[Commit], mut has: impl FnMut(&str) -> bool) -> Option<String> {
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
