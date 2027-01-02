//! What of a worktree is nowhere else: files that are not committed, and commits
//! that neither the default branch nor a remote has.

use std::io::{Error, ErrorKind};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use session_lifecycle::closing::Ms;

use super::checkout::{at, Checkout};
use super::commits::{nowhere_else, Commit};
use super::git::Git;
use super::{index, status, Tree};
use crate::agent_worktree::dirty::somebodys_work;
use crate::session::served_residue::{self, served_files, Ignored, ServedRefs};

/// What one worktree holds, and what of it could not be read.
#[derive(Debug, Default)]
pub(super) struct Look {
    /// The worktree itself, and submodules in it.
    pub only_here: Vec<Tree>,
    pub unread: Vec<String>,
}

/// Look at one worktree, until `until` at the longest. `workspace`: where the
/// repositories are that the runner's own files come from. Blocks.
pub(super) fn look(tree: &Checkout, workspace: Option<&Path>, until: Instant) -> Look {
    let git = Git { tree, until };
    let mut look = Look::default();
    let status = status::of(&git, &[]);
    let head = match &status {
        Ok(status) => status.head.clone(),
        // The commit may be readable when the index is not.
        Err(_) => head_of(&git).ok(),
    };
    // Before the files: to tell which of those the runner wrote can take all the
    // time there is, in a worktree that is some months old.
    let commits = commits_of(&git, head, &mut look);
    if status.is_ok() {
        look_beneath(&git, &mut look);
    }
    let files = match status {
        Ok(status) => {
            look.take_unread(tree, status.incomplete);
            let mut files = status.changed;
            files.extend(new_files(&git, status.untracked, workspace, &mut look));
            files
        }
        Err(why) => {
            look.take_unread(tree, [why]);
            Vec::new()
        }
    };
    look.take(tree, files, commits);
    look
}

impl Look {
    fn take_unread(&mut self, tree: &Checkout, unread: impl IntoIterator<Item = String>) {
        let there = tree.path.display();
        let unread = unread.into_iter().map(|why| format!("{there}: {why}"));
        self.unread.extend(unread);
    }

    fn take(&mut self, tree: &Checkout, files: Vec<String>, commits: Vec<Commit>) {
        if files.is_empty() && commits.is_empty() {
            return;
        }
        let mut unread = None;
        let since = since(&tree.path, &files, &commits, &mut unread);
        self.take_unread(tree, unread);
        let holds = Tree {
            path: tree.path.clone(),
            since,
            files,
            commits: commits.into_iter().map(|commit| commit.sha).collect(),
        };
        self.only_here.push(holds);
    }
}

fn head_of(git: &Git) -> Result<String, String> {
    let head = git.lines(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    let head = head.into_iter().next();
    head.ok_or_else(|| "git rev-parse named no commit".to_string())
}

fn commits_of(git: &Git, head: Option<String>, look: &mut Look) -> Vec<Commit> {
    let commits = head.map_or(Ok(Vec::new()), |head| nowhere_else(git, &head));
    commits.unwrap_or_else(|why| {
        look.take_unread(git.tree, [why]);
        Vec::new()
    })
}

/// What the status of a checkout does not say: which files git was told to
/// overlook, and that a submodule is at a commit nobody else has. New files in a
/// submodule are in that status.
fn look_beneath(git: &Git, look: &mut Look) {
    let tree = git.tree;
    let index = match index::of(git) {
        Ok(index) => index,
        Err(why) => return look.take_unread(tree, [why]),
    };
    if let [first, more @ ..] = &index.unnamed[..] {
        let what = format!("the name of {first}{} is not UTF-8", and(more));
        look.take_unread(tree, [what]);
    }
    match index.changed_unseen(git).as_deref() {
        Ok([]) => {}
        Ok([first, more @ ..]) => {
            let what = format!("git was told to overlook changes in {first}{}", and(more));
            look.take_unread(tree, [what]);
        }
        Err(why) => look.take_unread(tree, [why.clone()]),
    }
    for module in &index.modules {
        let folder = tree.path.join(module);
        let module = match at(&folder) {
            Ok(Some(module)) => module,
            // Not checked out, and no status names what was put there all the same.
            Ok(None) => {
                match is_empty(&folder) {
                    Ok(true) => {}
                    Ok(false) => {
                        let what =
                            format!("{module} is not checked out, and there are files in it");
                        look.take_unread(tree, [what]);
                    }
                    Err(e) => look.take_unread(tree, [format!("{module}: {e}")]),
                }
                continue;
            }
            Err(why) => {
                look.unread.push(why);
                continue;
            }
        };
        let git = Git {
            tree: &module,
            until: git.until,
        };
        match head_of(&git) {
            Ok(head) => {
                let commits = commits_of(&git, Some(head), look);
                look.take(&module, Vec::new(), commits);
            }
            Err(why) => look.take_unread(&module, [why]),
        }
        look_beneath(&git, look);
    }
}

/// Is nothing in `folder`? Also when it is not there, or no folder.
fn is_empty(folder: &Path) -> Result<bool, Error> {
    match std::fs::read_dir(folder) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(true),
        Err(e) => Err(e),
    }
}

/// Those of the `untracked` files that are somebody's work, and others that only
/// the runner has told git to hide.
fn new_files(
    git: &Git,
    untracked: Vec<String>,
    workspace: Option<&Path>,
    look: &mut Look,
) -> Vec<String> {
    let root = &git.tree.path;
    let git_of_the_rule = served_residue::Git::until(git.until);
    let refs = ServedRefs::under(workspace);
    // What the repository itself ignores is no more work here than elsewhere.
    let served = served_files(root, &refs, &git_of_the_rule, Ignored::LeftOut);
    look.take_unread(git.tree, served.unjudged.clone());
    let found = somebodys_work(root, untracked, served);
    if let [(path, why), more @ ..] = &found.unsure[..] {
        let what = format!("whether the runner put {path}{} there: {why}", and(more));
        look.take_unread(git.tree, [what]);
    }
    found.work
}

/// How many more there are.
fn and<T>(more: &[T]) -> String {
    match more.len() {
        0 => String::new(),
        n => format!(" (and {n} more)"),
    }
}

/// When the oldest of it came to be. A time that cannot be read is left out and
/// named in `unread`. When there is no other, it is now: that is the only time at
/// which the work is known to have been there.
fn since(root: &Path, files: &[String], commits: &[Commit], unread: &mut Option<String>) -> Ms {
    let mut times: Vec<Ms> = commits.iter().map(|commit| commit.at).collect();
    for file in files {
        match came_to_be(&root.join(file)) {
            Ok(at) => times.push(at),
            Err(e) => *unread = Some(format!("when {file} was written: {e}")),
        }
    }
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
