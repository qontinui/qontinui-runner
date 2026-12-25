//! In which worktrees did a session end a turn? The runner's hook leaves a record
//! named after the session in git's folder of the worktree each time.
//!
//! There are thousands of worktrees, so all of them are looked through at once,
//! for all sessions.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use session_lifecycle::closing::Ms;
use tokio::sync::Mutex;

use super::checkout::is_there;
use super::own::Layout;
use crate::agent_worktree::custody::{git_dir_for, CUSTODY_SLOT_DIR};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// The worktrees by the session that ended a turn in them.
type BySession = HashMap<String, Vec<PathBuf>>;

/// The last look through them, and when it began.
static LATEST: Mutex<Option<(Ms, BySession)>> = Mutex::const_new(None);

/// The worktrees `session` ended a turn in, by a look that began at `from` or
/// later.
pub(super) async fn of(session: &str, from: Ms, until: Instant) -> Result<Vec<PathBuf>, String> {
    let session = session.to_ascii_lowercase();
    // On its own, so that a look nobody waits for any longer is there for the
    // next who asks.
    let look = tokio::spawn(async move {
        let mut latest = LATEST.lock().await;
        if let Some((_, trees)) = latest.as_ref().filter(|(began, _)| *began >= from) {
            return Ok(trees.get(&session).cloned().unwrap_or_default());
        }
        let began = crate::session::closing::now();
        let look = || match Layout::here()? {
            Some(layout) => look_through(&layout),
            None => Ok(BySession::new()),
        };
        let trees = spawn_blocking_tracked(look).await;
        let trees = trees.map_err(|e| e.to_string())??;
        let of_it = trees.get(&session).cloned().unwrap_or_default();
        *latest = Some((began, trees));
        Ok(of_it)
    });
    match tokio::time::timeout_at(until.into(), look).await {
        Ok(found) => found.map_err(|e| e.to_string())?,
        Err(_) => Err("looking through the worktrees took too long".into()),
    }
}

/// Go through the worktrees of every repository, wherever they lie. Blocks.
///
/// What cannot be read of a repository's own list may be a record of any
/// session, so it is an error. The folders worktrees are allocated in are full of
/// leftovers and dead links, and serve only to find more repositories.
fn look_through(layout: &Layout) -> Result<BySession, String> {
    let mut found = BySession::new();
    for list in lists_of_worktrees(layout)?.into_values() {
        for place in entries(&list)? {
            let sessions: Vec<String> = entries(&place.join(CUSTODY_SLOT_DIR))?
                .iter()
                .filter(|record| record.extension().is_some_and(|ext| ext == "json"))
                .filter_map(|record| Some(record.file_stem()?.to_str()?.to_ascii_lowercase()))
                .collect();
            if sessions.is_empty() {
                continue;
            }
            let Some(tree) = tree_at(&place)? else {
                continue;
            };
            for session in sessions {
                found.entry(session).or_default().push(tree.clone());
            }
        }
    }
    Ok(found)
}

/// The folder `.git/worktrees` of every repository that has worktrees, by the
/// name of the repository. Most repositories lie in the workspace; one that lies
/// elsewhere is found through the worktrees allocated for it.
fn lists_of_worktrees(layout: &Layout) -> Result<HashMap<OsString, PathBuf>, String> {
    let mut lists = HashMap::new();
    for repository in entries(&layout.workspace)? {
        let list = repository.join(".git").join("worktrees");
        if let Some(name) = repository.file_name().filter(|_| list.is_dir()) {
            lists.insert(name.to_owned(), list);
        }
    }
    for root in &layout.roots {
        if !is_there(root)? {
            continue;
        }
        for allocation in entries(root)? {
            for tree in entries(&allocation).unwrap_or_default() {
                let Some(name) = tree.file_name().filter(|name| !lists.contains_key(*name)) else {
                    continue;
                };
                let place = git_dir_for(&tree);
                let list = place.as_deref().and_then(Path::parent);
                if let Some(list) = list.filter(|list| list.ends_with("worktrees")) {
                    lists.insert(name.to_owned(), list.to_path_buf());
                }
            }
        }
    }
    Ok(lists)
}

/// The worktree whose place in the repository is `place`.
fn tree_at(place: &Path) -> Result<Option<PathBuf>, String> {
    let file = place.join("gitdir");
    match std::fs::read_to_string(&file) {
        Ok(dot_git) => Ok(place.join(dot_git.trim()).parent().map(PathBuf::from)),
        // Removed a moment ago.
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

/// What is in a folder. Nothing, when it is not there.
fn entries(folder: &Path) -> Result<Vec<PathBuf>, String> {
    let read = std::fs::read_dir(folder)
        .and_then(|entries| entries.map(|entry| Ok(entry?.path())).collect());
    match read {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(Vec::new())
        }
        read => read.map_err(|e| format!("{}: {e}", folder.display())),
    }
}

#[cfg(test)]
#[path = "slots_tests.rs"]
mod tests;
