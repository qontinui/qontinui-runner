//! In which worktrees did a session end a turn? The runner's hook leaves a record
//! named after the session in git's folder of the worktree each time.
//!
//! There are thousands of worktrees, so all of them are looked through at once,
//! for all sessions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use session_lifecycle::closing::Ms;
use tokio::sync::Mutex;
use tokio::time::timeout_at;
use tracing::debug;

use super::checkout::is_there;
use super::own::Layout;
use crate::agent_worktree::custody::{git_dir_for, CUSTODY_SLOT_DIR};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// The worktrees a session ended a turn in.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Recorded {
    pub trees: Vec<PathBuf>,
    /// What could not be read. There may be more worktrees in it.
    pub unread: Vec<String>,
    /// The same, by the folder `.git/worktrees` it is in: of nobody knows whom, so
    /// it counts for those who have a worktree of that repository.
    pub of_repositories: Vec<(PathBuf, String)>,
}

#[derive(Debug, Default)]
struct Looked {
    by_session: HashMap<String, Recorded>,
    /// What may hold a record of any session, by the list of worktrees it is in.
    unread: BTreeMap<PathBuf, Vec<String>>,
}

impl Looked {
    fn at(&self, session: &str) -> Recorded {
        let mut recorded = self.by_session.get(session).cloned().unwrap_or_default();
        let unread = self.unread.iter();
        recorded.of_repositories = unread
            .filter_map(|(list, why)| Some((list.clone(), in_short(why)?)))
            .collect();
        recorded
    }
}

/// The last look through them, and when it began.
static LATEST: Mutex<Option<(Ms, Looked)>> = Mutex::const_new(None);

/// The worktrees `session` ended a turn in, by a look that began at `from` or
/// later.
pub(super) async fn of(session: &str, from: Ms, until: Instant) -> Result<Recorded, String> {
    let session = session.to_ascii_lowercase();
    let too_long = |_| "looking through the worktrees took too long".to_string();
    // Whoever gives up waiting here leaves nothing behind.
    let latest = timeout_at(until.into(), LATEST.lock()).await;
    let mut latest = latest.map_err(too_long)?;
    if let Some((_, looked)) = latest.as_ref().filter(|(began, _)| *began >= from) {
        return Ok(looked.at(&session));
    }
    // On its own, so that a look nobody waits for any longer is there for the
    // next who asks.
    let look = tokio::spawn(async move {
        let began = crate::session::closing::now();
        let look = || match Layout::here()? {
            Some(layout) => look_through(&layout),
            None => Ok(Looked::default()),
        };
        let looked = spawn_blocking_tracked(look).await;
        let looked = looked.map_err(|e| e.to_string())??;
        let of_it = looked.at(&session);
        *latest = Some((began, looked));
        Ok(of_it)
    });
    let found = timeout_at(until.into(), look).await.map_err(too_long)?;
    found.map_err(|e| e.to_string())?
}

/// The other sessions that ended a turn in the worktree whose place in its
/// repository is `git_dir`.
pub(super) fn others(git_dir: &Path, session: &str) -> Result<Vec<String>, String> {
    let mut sessions = sessions_at(git_dir)?;
    sessions.retain(|other| !other.eq_ignore_ascii_case(session));
    Ok(sessions)
}

/// The first of `unread`, and how many more there are.
fn in_short(unread: &[String]) -> Option<String> {
    let first = unread.first()?;
    Some(match unread.len() - 1 {
        0 => first.clone(),
        n => format!("{first} (and {n} more)"),
    })
}

fn sessions_at(place: &Path) -> Result<Vec<String>, String> {
    let records = entries(&place.join(CUSTODY_SLOT_DIR))?;
    let records = records.iter();
    let records = records.filter(|record| record.extension().is_some_and(|ext| ext == "json"));
    let named = |record: &PathBuf| Some(record.file_stem()?.to_str()?.to_ascii_lowercase());
    Ok(records.filter_map(named).collect())
}

/// Go through the worktrees of every repository, wherever they lie. Blocks.
///
/// What cannot be read of one repository says nothing against the others. The
/// folders worktrees are allocated in are full of leftovers and dead links, and
/// serve only to find more repositories. So one of those that cannot be read is
/// only logged: a worktree in it is looked at by the name coord has for it.
fn look_through(layout: &Layout) -> Result<Looked, String> {
    let mut looked = Looked::default();
    for list in lists_of_worktrees(layout)? {
        let mut unread = Vec::new();
        let places = entries(&list).unwrap_or_else(|why| {
            unread.push(why);
            Vec::new()
        });
        for place in places {
            let sessions = sessions_at(&place).unwrap_or_else(|why| {
                unread.push(why);
                Vec::new()
            });
            if sessions.is_empty() {
                continue;
            }
            let tree = tree_at(&place);
            for session in sessions {
                let recorded = looked.by_session.entry(session).or_default();
                match &tree {
                    Ok(tree) => recorded.trees.extend(tree.clone()),
                    Err(why) => recorded.unread.push(why.clone()),
                }
            }
        }
        if !unread.is_empty() {
            looked.unread.insert(list, unread);
        }
    }
    Ok(looked)
}

/// The folder `.git/worktrees` of every repository that has worktrees, each
/// once. Most repositories lie in the workspace; one that lies elsewhere is found
/// through the worktrees allocated for it.
fn lists_of_worktrees(layout: &Layout) -> Result<Vec<PathBuf>, String> {
    let mut lists = Vec::new();
    let mut named = HashSet::new();
    let mut real = HashSet::new();
    let mut take = |list: PathBuf| {
        // There are thousands of worktrees in one repository.
        if !named.insert(list.clone()) {
            return;
        }
        if real.insert(std::fs::canonicalize(&list).unwrap_or_else(|_| list.clone())) {
            lists.push(list);
        }
    };
    for repository in entries(&layout.workspace)? {
        let list = repository.join(".git").join("worktrees");
        if list.is_dir() {
            take(list);
        }
    }
    for root in &layout.roots {
        let allocations = match is_there(root) {
            Ok(true) => entries(root),
            Ok(false) => continue,
            Err(why) => Err(why),
        };
        let allocations = allocations.unwrap_or_else(|why| {
            debug!(%why, "closing: the worktrees allocated here were not looked through");
            Vec::new()
        });
        for allocation in allocations {
            for tree in entries(&allocation).unwrap_or_default() {
                let place = git_dir_for(&tree);
                let list = place.as_deref().and_then(Path::parent);
                if let Some(list) = list.filter(|list| list.ends_with("worktrees")) {
                    take(list.to_path_buf());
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
