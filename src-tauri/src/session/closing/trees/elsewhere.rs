//! Files a session edited outside its own worktrees, mostly in a checkout it
//! shares with others: which of them are not committed there?
//!
//! Only what its edit tools wrote is known. A file that a shell command wrote is
//! not among them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::checkout::{around, readable, Checkout};
use super::git::Git;
use super::{status, Elsewhere};
use crate::agent_worktree::canonical_paths::path_is_within;
use crate::util::existing_ancestor::resolve_through_existing_path;

/// Windows takes no more than 32,000 characters for one command.
const AT_ONCE: usize = 50;

/// Those of `files` that are changed or new where they are. `Err` when there is
/// none and some could not be read. Blocks.
pub(super) fn still_modified(
    files: &[PathBuf],
    own: &[PathBuf],
    until: Instant,
) -> Result<Vec<Elsewhere>, String> {
    let real = |tree: &PathBuf| std::fs::canonicalize(tree).unwrap_or_else(|_| tree.clone());
    let own: Vec<PathBuf> = own.iter().map(real).collect();
    let mut unread = None;
    let mut by_checkout: BTreeMap<PathBuf, (Checkout, Vec<String>)> = BTreeMap::new();
    for file in files {
        match place_of(file, &own) {
            Ok(None) => {}
            Ok(Some((checkout, name))) => {
                let known = by_checkout.entry(checkout.path.clone());
                known.or_insert((checkout, Vec::new())).1.push(name);
            }
            Err(why) => unread = Some(why),
        }
    }

    let mut found = Vec::new();
    for (checkout, names) in by_checkout.into_values() {
        let git = Git {
            tree: &checkout,
            until,
        };
        let mut modified = Vec::new();
        for some in names.chunks(AT_ONCE) {
            let why = match status::of(&git, some) {
                Ok(status) => {
                    modified.extend(status.changed);
                    modified.extend(status.untracked);
                    status.incomplete
                }
                Err(why) => Some(why),
            };
            let there = checkout.path.display();
            unread = why.map(|why| format!("{there}: {why}")).or(unread);
        }
        if !modified.is_empty() {
            found.push(Elsewhere {
                root: checkout.path,
                files: modified,
            });
        }
    }
    match unread {
        Some(why) if found.is_empty() => Err(why),
        _ => Ok(found),
    }
}

/// The checkout `file` lies in, and what the file is called there. None for a
/// file in one of the session's `own` worktrees, or in no repository.
fn place_of(file: &Path, own: &[PathBuf]) -> Result<Option<(Checkout, String)>, String> {
    // It may be a link into another repository, or have been deleted.
    let file = resolve_through_existing_path(file)?;
    if own.iter().any(|tree| path_is_within(tree, &file)) {
        return Ok(None);
    }
    let file = readable(&file);
    let Some(checkout) = around(&file).next().transpose()? else {
        return Ok(None);
    };
    let name = file.strip_prefix(&checkout.path);
    let name = readable(name.map_err(|e| e.to_string())?);
    Ok(Some((checkout, name.to_string_lossy().into_owned())))
}

#[cfg(test)]
#[path = "elsewhere_tests.rs"]
mod tests;
