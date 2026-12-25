//! Which worktrees are a session's own: those coord allocated to it, those this
//! runner recorded as its own, and the one it is in.
//!
//! What coord calls them does not matter. It says "abandoned" of the worktree of
//! a session it has not heard from for a while, and "merged" when the pull
//! request has landed, and there may be work in both. A worktree that the
//! transcript only mentions is not the session's own.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;
use session_lifecycle::closing::Ms;

use super::checkout::{around, at, is_there, readable, Checkout, Kind};
use super::slots;
use crate::agent_worktree::canonical_paths::{SCRIPT_WORKTREE_ROOT_DIRNAME, WORKTREE_ROOT_DIRNAME};
use crate::auth::TenantScope;
use crate::session::closing::coord;
use crate::session::closing::tabs::Tab;
use crate::session::transcript_last_turn::TAIL_WIDE;
use crate::terminal::transcript::{find_claude_config_dirs, session_transcript_in};
use qontinui_runner_lib::file_tail::read_tail_lossy;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

const COORD_LIMIT: Duration = Duration::from_secs(20);

/// The worktrees that are there, and what could not be read.
#[derive(Debug, Default)]
pub(super) struct Found {
    pub trees: Vec<Checkout>,
    pub unread: Vec<String>,
}

/// Where this computer has its repositories, and the worktrees allocated for
/// them.
#[derive(Debug, Clone)]
pub(super) struct Layout {
    pub workspace: PathBuf,
    pub roots: Vec<PathBuf>,
}

impl Layout {
    /// `None` on a computer without a workspace, `Err` when it has one that
    /// cannot be reached. Reads the settings.
    pub fn here() -> Result<Option<Self>, String> {
        use qontinui_types::paths::RootSource;
        let found = crate::workspace_paths::runner_workspace_root();
        let Some(workspace) = found.root else {
            return match found.rejected {
                Some(named) if named.source != RootSource::Probes => Err(named.describe()),
                _ => Ok(None),
            };
        };
        let roots = crate::claude_session::trust_gate::agent_worktree_roots();
        let roots = roots.into_iter().map(|(_, root)| root).collect();
        Ok(Some(Layout { workspace, roots }))
    }
}

/// What is asked about a session, taken from its tab at one moment.
pub(super) struct Whose {
    session: String,
    tenant: TenantScope,
    folder: Option<String>,
    account: Option<String>,
    isolated: Result<Vec<PathBuf>, String>,
}

impl Whose {
    pub fn of(tab: &Tab) -> Self {
        Whose {
            session: tab.record.claude_session_id.clone(),
            tenant: tab.home.scope,
            folder: tab.record.working_dir.clone(),
            account: tab.record.config_dir.clone(),
            isolated: tab.session.isolated_edit_worktree_paths(),
        }
    }
}

/// The worktrees of one session. `slots_from`: how old the list of the worktrees
/// it ended a turn in may be.
pub(super) async fn find(whose: Whose, slots_from: Ms, until: Instant) -> Found {
    // A coord that hangs must not use up the time for the worktrees themselves.
    let soon = Instant::now() + until.saturating_duration_since(Instant::now()) / 2;
    let (allocated, recorded) = tokio::join!(
        allocated(&whose, soon),
        slots::of(&whose.session, slots_from, soon),
    );
    let (session, folder, account) = (whose.session, whose.folder, whose.account);
    let recorded = [recorded, whose.isolated];
    on_disk(until, move || {
        let sources = Sources {
            allocated,
            recorded,
            folders: folders(&session, folder, account.as_deref()),
        };
        sources.settle(&Layout::here())
    })
    .await
}

/// Those of `trees` that are still there.
pub(super) async fn still_there(trees: Vec<PathBuf>, until: Instant) -> Found {
    on_disk(until, move || {
        let mut found = Settling::default();
        for tree in &trees {
            found.take([worktree_at(tree)]);
        }
        found.done
    })
    .await
}

/// Look at the disk, which may be one that does not answer.
async fn on_disk(until: Instant, look: impl FnOnce() -> Found + Send + 'static) -> Found {
    let why = match tokio::time::timeout_at(until.into(), spawn_blocking_tracked(look)).await {
        Ok(Ok(found)) => return found,
        Ok(Err(e)) => e.to_string(),
        Err(_) => "the disk did not answer in time".to_string(),
    };
    Found {
        trees: Vec::new(),
        unread: vec![format!("its own worktrees: {why}")],
    }
}

/// Everything that names a worktree of the session.
struct Sources {
    /// As coord writes them.
    allocated: Result<Vec<String>, String>,
    recorded: [Result<Vec<PathBuf>, String>; 2],
    /// Folders the session was in, inside of a worktree or not.
    folders: Vec<String>,
}

impl Sources {
    fn settle(self, layout: &Result<Option<Layout>, String>) -> Found {
        let mut found = Settling::default();
        match self.allocated {
            Ok(paths) => {
                for path in &paths {
                    match places(path, layout) {
                        Ok(places) => found.take(places.iter().map(|place| worktree_at(place))),
                        Err(why) => found.unread(format!("{path}: {why}")),
                    }
                }
            }
            Err(why) => found.unread(format!("which worktrees coord gave it: {why}")),
        }
        for recorded in self.recorded {
            match recorded {
                Ok(paths) => paths
                    .iter()
                    .for_each(|path| found.take([worktree_at(path)])),
                Err(why) => found.unread(format!("which worktrees it worked in: {why}")),
            }
        }
        for folder in self.folders.iter().filter(|folder| !folder.is_empty()) {
            found.take([worktree_around(folder)]);
        }
        found.done
    }
}

/// Every worktree once, whatever name led to it.
#[derive(Default)]
struct Settling {
    done: Found,
    seen: HashSet<PathBuf>,
}

impl Settling {
    /// `places`: where one and the same worktree may be. One that cannot be read
    /// counts only when it is at none of the others.
    fn take(&mut self, places: impl IntoIterator<Item = Result<Option<Checkout>, String>>) {
        let mut unread = None;
        for place in places {
            match place {
                Ok(None) => {}
                Ok(Some(tree)) => {
                    let real = std::fs::canonicalize(&tree.path);
                    if self.seen.insert(real.unwrap_or_else(|_| tree.path.clone())) {
                        self.done.trees.push(tree);
                    }
                    return;
                }
                Err(why) => unread = Some(why),
            }
        }
        unread.into_iter().for_each(|why| self.unread(why));
    }

    fn unread(&mut self, what: String) {
        if !self.done.unread.contains(&what) {
            self.done.unread.push(what);
        }
    }
}

/// The worktree at `folder`. None when the folder is gone, or is something else.
fn worktree_at(folder: &Path) -> Result<Option<Checkout>, String> {
    if !is_there(folder)? {
        return Ok(None);
    }
    Ok(at(folder)?.filter(|checkout| checkout.kind == Kind::Linked))
}

/// The worktree that `folder` lies in.
fn worktree_around(folder: &str) -> Result<Option<Checkout>, String> {
    let folder = Path::new(folder);
    if !folder.is_absolute() {
        return Err(format!("{}: not the whole path", folder.display()));
    }
    // A folder may have been deleted out of a worktree that is still there.
    let folder = match is_there(folder)? {
        true => std::fs::canonicalize(folder).map_err(|e| format!("{}: {e}", folder.display()))?,
        false => folder.to_path_buf(),
    };
    for checkout in around(&readable(&folder)) {
        let checkout = checkout?;
        match checkout.kind {
            Kind::Linked => return Ok(Some(checkout)),
            Kind::Main => return Ok(None),
            Kind::Submodule => {}
        }
    }
    Ok(None)
}

/// Coord's list of the worktrees it allocated to the session.
async fn allocated(whose: &Whose, until: Instant) -> Result<Vec<String>, String> {
    let session = &whose.session;
    let path = format!("/coord/sessions/worktrees?claude_code_session_ids={session}");
    let limit = until.saturating_duration_since(Instant::now());
    let answer = coord::get(&path, whose.tenant, limit.min(COORD_LIMIT)).await?;
    rows(&answer, session)
}

/// A coord that does not know this question answers it as well, but with
/// something else. So "none" is only what it says about this very session.
fn rows(answer: &Value, session: &str) -> Result<Vec<String>, String> {
    let is_it = |id: &Value| {
        id.as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(session))
    };
    let asked = answer["claudeCodeSessionIds"].as_array();
    if !asked.is_some_and(|ids| ids.iter().any(is_it))
        || answer["sessionBridgeColumnPresent"] != true
    {
        return Err("coord did not answer for this session".into());
    }
    // In the second list are those that never registered.
    let lists = ["sessions", "unknown"].map(|list| answer[list].as_array());
    let mut sessions = lists.into_iter().flatten().flatten();
    let rows = sessions
        .find(|entry| is_it(&entry["claudeCodeSessionId"]))
        .and_then(|entry| entry["worktrees"].as_array())
        .ok_or("coord's answer lacks this session")?;
    let paths = rows.iter().map(|row| row["worktreePath"].as_str());
    let paths: Option<Vec<String>> = paths.map(|path| Some(path?.to_string())).collect();
    paths.ok_or_else(|| "coord's answer names no place for them".to_string())
}

/// Where a worktree can be that coord calls `path`. Coord counts from a folder it
/// does not know, and there are two that worktrees are allocated in. In older
/// rows the owner of the repository is part of the path, but not of the folders.
fn places(path: &str, layout: &Result<Option<Layout>, String>) -> Result<Vec<PathBuf>, String> {
    let path = path.replace('\\', "/");
    if Path::new(&path).is_absolute() {
        return Ok(vec![path.into()]);
    }
    let Some(layout) = layout.as_ref().map_err(String::clone)? else {
        return Err("this runner has no workspace to look for it in".into());
    };
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let [root, allocation, below @ ..] = parts.as_slice() else {
        return Ok(vec![layout.workspace.join(&path)]);
    };
    if ![SCRIPT_WORKTREE_ROOT_DIRNAME, WORKTREE_ROOT_DIRNAME].contains(root) {
        return Ok(vec![layout.workspace.join(&path)]);
    }
    let mut names = vec![below.join("/")];
    if let [_, .., repository] = below {
        names.push(repository.to_string());
    }
    let mut places = Vec::new();
    for root in &layout.roots {
        places.extend(names.iter().map(|name| root.join(allocation).join(name)));
    }
    Ok(places)
}

/// The folder of the tab, and the last one that the transcript names. Claude Code
/// can change into a worktree it made itself, and the tab does not hear of it.
/// When the transcript cannot be read, that alone holds the tab.
fn folders(session: &str, of_the_tab: Option<String>, account: Option<&str>) -> Vec<String> {
    let accounts = account.map_or_else(find_claude_config_dirs, |account| vec![account.into()]);
    let folder = of_the_tab.as_deref().unwrap_or_default();
    let written = |account: PathBuf| {
        let path = session_transcript_in(&account, folder, session);
        Some((path.metadata().ok()?.modified().ok()?, path))
    };
    let newest = accounts.into_iter().filter_map(written).max();
    let tail = newest.and_then(|(_, transcript)| read_tail_lossy(&transcript, TAIL_WIDE));
    let last = tail.unwrap_or_default().lines().rev().find_map(|line| {
        let line: Value = serde_json::from_str(line).ok()?;
        Some(line["cwd"].as_str()?.to_string())
    });
    of_the_tab.into_iter().chain(last).collect()
}

#[cfg(test)]
#[path = "own_tests.rs"]
mod tests;
