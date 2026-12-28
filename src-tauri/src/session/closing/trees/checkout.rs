//! What git has at a folder, read from the disk without asking git.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::agent_worktree::custody;
use crate::claude_session::workspace_trust::to_key_string;

/// A folder that git has a checkout in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Checkout {
    pub path: PathBuf,
    /// Its own part of the repository.
    pub git_dir: PathBuf,
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// The repository itself is in it.
    Main,
    /// A worktree beside the main checkout.
    Linked,
    Submodule,
}

/// The checkout whose top folder is `folder`.
pub(super) fn at(folder: &Path) -> Result<Option<Checkout>, String> {
    let named = |why: String| format!("{}: {why}", readable(folder).display());
    let dot_git = folder.join(".git");
    let checkout = |git_dir, kind| {
        Ok(Some(Checkout {
            path: readable(folder),
            git_dir,
            kind,
        }))
    };
    match std::fs::metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => return checkout(dot_git, Kind::Main),
        Ok(_) => {}
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None)
        }
        Err(e) => return Err(named(format!("its .git cannot be read: {e}"))),
    }
    let git_dir = custody::git_dir_for(folder);
    let git_dir = git_dir.ok_or_else(|| named("its .git cannot be read".into()))?;
    if git_dir
        .parent()
        .is_some_and(|list| list.ends_with("worktrees"))
    {
        return match other_owner(&git_dir, &dot_git) {
            Some(other) => Err(named(format!(
                "its place in the repository belongs to {other} now"
            ))),
            None => checkout(git_dir, Kind::Linked),
        };
    }
    let is_module = git_dir
        .components()
        .any(|part| part.as_os_str() == "modules");
    checkout(
        git_dir,
        if is_module {
            Kind::Submodule
        } else {
            Kind::Main
        },
    )
}

/// The checkouts `path` lies in, the innermost first.
pub(super) fn around(path: &Path) -> impl Iterator<Item = Result<Checkout, String>> + '_ {
    path.ancestors().map(at).filter_map(Result::transpose)
}

/// What is left of a worktree after its removal still names its old place in the
/// repository. When a newer worktree was given that place, git would compare the
/// files of the one with the index of the other.
fn other_owner(git_dir: &Path, dot_git: &Path) -> Option<String> {
    let owner = std::fs::read_to_string(git_dir.join("gitdir")).ok()?;
    // When there is nothing at that path, the worktree was moved and the place is
    // still its own.
    let owner = std::fs::canonicalize(git_dir.join(owner.trim())).ok()?;
    if owner == std::fs::canonicalize(dot_git).ok()? {
        return None;
    }
    Some(readable(owner.parent()?).display().to_string())
}

/// Is `path` there? `Err` when that cannot be told: "not found" is also what one
/// hears about a drive that is away. Then the way to `path` begins nowhere, or
/// goes through a link that leads nowhere.
pub(super) fn is_there(path: &Path) -> Result<bool, String> {
    let named = |why: String| format!("{}: {why}", readable(path).display());
    match std::fs::metadata(path) {
        Ok(_) => return Ok(true),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(e) => return Err(named(e.to_string())),
    }
    let mut way = path.ancestors();
    let Some(nearest) = way.find(|folder| folder.symlink_metadata().is_ok()) else {
        return Err(named("nothing on the way to it is there".into()));
    };
    if nearest.exists() {
        return Ok(false);
    }
    let target = std::fs::read_link(nearest).map_err(|e| named(e.to_string()))?;
    let target = nearest.parent().unwrap_or(nearest).join(target);
    match target.parent().is_some_and(Path::exists) {
        true => Ok(false),
        false => Err(named(format!(
            "{} is not there",
            readable(&target).display()
        ))),
    }
}

/// `path` as people write it: with slashes, and without what Windows puts before
/// a path.
pub(super) fn readable(path: &Path) -> PathBuf {
    to_key_string(path).into()
}

#[cfg(test)]
#[path = "checkout_tests.rs"]
mod tests;
