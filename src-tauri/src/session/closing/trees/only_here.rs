//! What of a worktree is nowhere else: files that are not committed, and commits
//! that neither the default branch nor a remote has.

use std::io::{Error, ErrorKind};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use session_lifecycle::closing::Ms;

use super::checkout::Checkout;
use super::commits::{nowhere_else, Commit};
use super::git::Git;
use super::{status, Tree};
use crate::agent_worktree::dirty::is_scaffolding_path;
use crate::session::served_residue::{self, served_files, ServedFiles, ServedRefs, Verdict};

/// More commits of one worktree are not named.
const NAMED: usize = 20;

/// What one worktree holds, and what of it could not be read.
#[derive(Debug, Default)]
pub(super) struct Look {
    pub only_here: Option<Tree>,
    pub unread: Vec<String>,
}

/// Look at one worktree, until `until` at the longest. `workspace`: where the
/// repositories are that the runner's own files come from. Blocks.
pub(super) fn look(tree: &Checkout, workspace: Option<&Path>, until: Instant) -> Look {
    let git = Git { tree, until };
    let mut unread = Vec::new();
    let status = status::of(&git, &[]);
    let head = match &status {
        Ok(status) => status.head.clone(),
        // The commit may be readable when the index is not.
        Err(_) => {
            let head = git.lines(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
            head.ok().and_then(|lines| lines.into_iter().next())
        }
    };
    // Before the files: to tell which of those the runner wrote can take all the
    // time there is, in a worktree that is some months old.
    let commits = head.map_or(Ok(Vec::new()), |head| nowhere_else(&git, &head));
    let commits = commits.unwrap_or_else(|why| {
        unread.push(why);
        Vec::new()
    });
    let files = match status {
        Ok(status) => {
            unread.extend(status.incomplete);
            let served = served(&git, workspace);
            work(status.changed, status.untracked, served, &mut unread)
        }
        Err(why) => {
            unread.push(why);
            Vec::new()
        }
    };

    let only_here = (!files.is_empty() || !commits.is_empty()).then(|| Tree {
        path: tree.path.clone(),
        since: since(&tree.path, &files, &commits, &mut unread),
        files,
        commits: commits
            .into_iter()
            .take(NAMED)
            .map(|commit| commit.sha)
            .collect(),
    });
    let of_the_tree = |why| format!("{}: {why}", tree.path.display());
    Look {
        only_here,
        unread: unread.into_iter().map(of_the_tree).collect(),
    }
}

/// The files among the runner's own that git does not keep track of. A `.claude`
/// that is a link leads out of the worktree.
fn served(git: &Git, workspace: Option<&Path>) -> ServedFiles {
    let git_of_the_rule = served_residue::Git::until(git.until);
    served_files(
        &git.tree.path,
        &ServedRefs::under(workspace),
        &git_of_the_rule,
        served_residue::Ignored::Judged,
    )
}

/// The files that are somebody's work: all but those the runner put there
/// itself. The removal of worktrees is less strict: whatever is new under
/// `.claude/` does not stop it.
fn work(
    changed: Vec<String>,
    untracked: Vec<String>,
    served: ServedFiles,
    unread: &mut Vec<String>,
) -> Vec<String> {
    let mut files = changed;
    files.extend(
        untracked
            .into_iter()
            .filter(|path| !served.verdicts.contains_key(path) && !is_scaffolding_path(path)),
    );
    let mut unsure = Vec::new();
    for (path, verdict) in served.verdicts {
        match verdict {
            Verdict::Uncommitted(_) => files.push(path),
            Verdict::Unknown(why) => unsure.push((path, why)),
            Verdict::Residue | Verdict::LeftOut => {}
        }
    }
    unread.extend(served.unjudged);
    if let Some((path, why)) = unsure.first() {
        let more = match unsure.len() - 1 {
            0 => String::new(),
            n => format!(" (and {n} more)"),
        };
        unread.push(format!("whether the runner put {path}{more} there: {why}"));
    }
    files
}

/// When the oldest of it came to be. A time that cannot be read is left out and
/// named in `unread`. When there is no other, it is now: that is the only time at
/// which the work is known to have been there.
fn since(root: &Path, files: &[String], commits: &[Commit], unread: &mut Vec<String>) -> Ms {
    let mut times: Vec<Ms> = commits.iter().map(|commit| commit.at).collect();
    let mut without_time = None;
    for file in files {
        match came_to_be(&root.join(file)) {
            Ok(at) => times.push(at),
            Err(e) => without_time = Some(format!("when {file} was written: {e}")),
        }
    }
    unread.extend(without_time);
    let oldest = times.into_iter().min();
    oldest.unwrap_or_else(crate::session::closing::now)
}

/// When a file got what is in it. A copy keeps the time of its original, but it
/// was made later. A file that was deleted has left its mark on its folder.
fn came_to_be(file: &Path) -> Result<Ms, Error> {
    let at = match std::fs::symlink_metadata(file) {
        Ok(meta) => {
            let written = meta.modified()?;
            meta.created().map_or(written, |made| made.max(written))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let folder = file.ancestors().skip(1).find(|folder| folder.is_dir());
            folder.ok_or(e)?.metadata()?.modified()?
        }
        Err(e) => return Err(e),
    };
    in_ms(at)
}

fn in_ms(time: SystemTime) -> Result<Ms, Error> {
    let since = time.duration_since(UNIX_EPOCH).map_err(Error::other)?;
    Ms::try_from(since.as_millis()).map_err(Error::other)
}

#[cfg(test)]
#[path = "only_here_tests.rs"]
mod tests;
