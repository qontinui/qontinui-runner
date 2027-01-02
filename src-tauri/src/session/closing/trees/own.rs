//! Which worktrees are a session's own: those coord allocated to it, those this
//! runner made for it, and those it or a subagent was in, as long as they are
//! nobody else's.
//! Of another session's worktree, only the files it edited there itself count, as
//! in a checkout that all share.
//!
//! What coord calls them does not matter. It says "abandoned" of the worktree of
//! a session it has not heard from for a while, and "merged" when the pull
//! request has landed, and there may be work in both. A worktree that the
//! transcript only mentions is not the session's own.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::Value;
use session_lifecycle::closing::Ms;
use tokio::sync::Semaphore;
use walkdir::{DirEntry, WalkDir};

use super::checkout::{around, at, is_there, readable, Checkout, Kind};
use super::slots::{self, Recorded};
use super::{in_turn, Edits};
use crate::agent_worktree::canonical_paths::{
    path_is_within, SCRIPT_WORKTREE_ROOT_DIRNAME, WORKTREE_ROOT_DIRNAME,
};
use crate::auth::TenantScope;
use crate::session::closing::tabs::Tab;
use crate::session::closing::{coord, ledger};
use crate::session::transcript_last_turn::{TAIL_FIRST, TAIL_WIDE};
use crate::terminal::transcript::{session_transcript_in, transcript_search_dirs};
use qontinui_runner_lib::file_tail::read_tail_lossy;

const COORD_LIMIT: Duration = Duration::from_secs(20);

/// How far below `<session>/subagents` transcripts are looked for. A workflow
/// has a folder there for each of its runs.
const DEEPEST: usize = 4;

/// Questions to coord at the same time.
const AT_ONCE: usize = 4;

/// The worktrees that are there, and what could not be read. Then there may be
/// more of them.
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

/// What is asked about a session, taken at one moment.
pub(super) struct Whose {
    session: String,
    tenant: TenantScope,
    folder: Option<String>,
    account: Option<String>,
    /// Worktrees that are its own beyond doubt.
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

    /// Of a session without a tab, with those that were its own when it had one.
    pub fn closed(session: &str, tenant: TenantScope, known: Vec<PathBuf>) -> Self {
        Whose {
            session: session.to_string(),
            tenant,
            folder: None,
            account: None,
            isolated: Ok(known),
        }
    }
}

/// The worktrees of one session. `slots_from`: how old the list of the worktrees
/// it ended a turn in may be.
pub(super) async fn find(
    whose: Whose,
    slots_from: Ms,
    until: Instant,
    line: &'static Semaphore,
) -> Found {
    // A coord that hangs must not use up the time for the worktrees themselves.
    let soon = Instant::now() + until.saturating_duration_since(Instant::now()) / 2;
    let (allocated, recorded) = tokio::join!(
        allocated(&whose, soon),
        slots::of(&whose.session, slots_from, soon),
    );
    let Whose {
        session,
        tenant,
        folder,
        account,
        isolated,
    } = whose;
    let id = session.clone();
    let settled = on_disk(line, until, move || {
        let accounts = transcript_search_dirs(account.as_deref());
        let (folders, unread) = folders(&id, folder, account.as_deref(), &accounts);
        let sources = Sources {
            allocated,
            isolated,
            recorded,
            folders,
            unread,
        };
        sources.settle(&id, &Layout::here())
    });
    let settled = settled.await.unwrap_or_else(|why| Settled {
        found: unread(why),
        visited: Vec::new(),
    });
    let ask = |path: String| async move {
        let limit = soon.saturating_duration_since(Instant::now());
        coord::get(&path, tenant, limit.min(COORD_LIMIT)).await
    };
    settled.without_those_of_others(&session, ask).await
}

fn unread(why: String) -> Found {
    Found {
        trees: Vec::new(),
        unread: vec![why],
    }
}

/// Look at the disk, which may be one that does not answer.
async fn on_disk<T: Send + 'static>(
    line: &'static Semaphore,
    until: Instant,
    look: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let found = in_turn(line, until, look).await;
    found.ok_or_else(|| "its own worktrees: the disk did not answer in time".to_string())
}

/// Everything that names a worktree of the session.
struct Sources {
    /// As coord writes them.
    allocated: Result<Vec<String>, String>,
    /// Made by the runner for the edits of this one session, or its own before.
    isolated: Result<Vec<PathBuf>, String>,
    /// Those it ended a turn in.
    recorded: Result<Recorded, String>,
    /// Folders the session or a subagent was in, inside of a worktree or not.
    folders: Vec<String>,
    /// Transcripts that could not be read. There may be more folders.
    unread: Vec<String>,
}

impl Sources {
    fn settle(self, session: &str, layout: &Result<Option<Layout>, String>) -> Settled {
        let mut found = Settling::default();
        match self.allocated {
            Ok(paths) => {
                for path in &paths {
                    match places(path, layout) {
                        Ok(places) => found.own(places.iter().map(|place| worktree_at(place))),
                        Err(why) => found.unread(format!("{path}: {why}")),
                    }
                }
            }
            Err(why) => found.unread(format!("which worktrees coord gave it: {why}")),
        }
        let not_read = |why| format!("which worktrees it worked in: {why}");
        match self.isolated {
            Ok(paths) => paths.iter().for_each(|path| found.own([worktree_at(path)])),
            Err(why) => found.unread(not_read(why)),
        }
        let recorded = self.recorded.unwrap_or_else(|why| Recorded {
            unread: vec![why],
            ..Recorded::default()
        });
        for why in recorded.unread.into_iter().chain(self.unread) {
            found.unread(not_read(why));
        }
        // After its own, which are not looked at again.
        let roots = layout.as_ref().ok().and_then(Option::as_ref);
        let roots = roots.map_or(&[][..], |layout| &layout.roots);
        for path in &recorded.trees {
            found.visited(worktree_at(path), session, roots);
        }
        for folder in self.folders.iter().filter(|folder| !folder.is_empty()) {
            found.visited(worktree_around(folder), session, roots);
        }
        for (list, why) in recorded.of_repositories {
            if found.lists.contains(&real(&list)) {
                found.unread(not_read(why));
            }
        }
        found.done
    }
}

/// A worktree the session was in, and in which no other ended a turn.
#[derive(Debug)]
struct Visited {
    tree: Checkout,
    branch: Option<String>,
    /// It lies where worktrees are allocated.
    allocated: bool,
}

#[derive(Debug, Default)]
struct Settled {
    found: Found,
    visited: Vec<Visited>,
}

impl Settled {
    /// Of the visited worktrees, only those count that coord allocated to nobody
    /// else. `ask`: a question to coord.
    async fn without_those_of_others<F>(self, session: &str, ask: impl Fn(String) -> F) -> Found
    where
        F: Future<Output = Result<Value, String>>,
    {
        let mut found = self.found;
        let ask = &ask;
        let asked = self.visited.into_iter().map(|visited| async move {
            let of_another = match &visited.branch {
                Some(branch) => {
                    let path = format!(
                        "/coord/sessions/worktrees?branch={}",
                        urlencoding::encode(branch)
                    );
                    let answer = ask(path).await;
                    answer.and_then(|answer| has_another(&answer, branch, &visited.tree, session))
                }
                None if visited.allocated => Err("it is on no branch to ask for".into()),
                None => Ok(false),
            };
            (visited.tree, of_another)
        });
        let mut asked = futures::stream::iter(asked).buffered(AT_ONCE);
        while let Some((tree, of_another)) = asked.next().await {
            let there = tree.path.display();
            match of_another {
                Ok(false) => found.trees.push(tree),
                Ok(true) => tracing::debug!(tree = %there, "it is another session's"),
                Err(why) => {
                    let why = format!("whether {there} is another session's: {why}");
                    found.unread.push(why);
                }
            }
        }
        found
    }
}

/// Does coord's answer about `branch` name another session for `tree`? A
/// worktree it does not name may be one whose session never registered.
fn has_another(
    answer: &Value,
    branch: &str,
    tree: &Checkout,
    session: &str,
) -> Result<bool, String> {
    if answer["filtersApplied"]["branch"] != branch || answer["sessionBridgeColumnPresent"] != true
    {
        return Err("coord did not answer for its branch".into());
    }
    let sessions = answer["sessions"].as_array();
    let sessions = sessions.ok_or("coord's answer lacks the sessions")?;
    // Below which folder it lies is known to this computer alone.
    let same = |path: &str| {
        let path = path.replace('\\', "/");
        let mut parts = path.rsplit('/').map(str::to_lowercase);
        let mut names = tree.path.iter().rev().take(2);
        let mut name = || Some(names.next()?.to_string_lossy().to_lowercase());
        let (last, above) = (name(), name());
        parts.next() == last && above.is_some_and(|above| parts.any(|part| part == above))
    };
    for entry in sessions {
        let id = entry["claudeCodeSessionId"].as_str();
        if id.is_some_and(|id| id.eq_ignore_ascii_case(session)) {
            continue;
        }
        let rows = entry["worktrees"].as_array().into_iter().flatten();
        let mut paths = rows.filter_map(|row| row["worktreePath"].as_str());
        if paths.any(same) {
            return Ok(true);
        }
    }
    match answer["nextCursor"].is_null() {
        true => Ok(false),
        false => Err("coord named only a part of them".into()),
    }
}

/// The branch of a worktree, also while a rebase has taken it off.
fn branch_of(tree: &Checkout) -> Option<String> {
    let places = ["HEAD", "rebase-merge/head-name", "rebase-apply/head-name"];
    places.iter().find_map(|place| {
        let text = std::fs::read_to_string(tree.git_dir.join(place)).ok()?;
        let name = text.trim();
        let name = name.strip_prefix("ref: ").unwrap_or(name);
        Some(name.strip_prefix("refs/heads/")?.to_string())
    })
}

/// Every worktree once, whatever name led to it.
#[derive(Default)]
struct Settling {
    done: Settled,
    seen: HashSet<PathBuf>,
    /// The folders `.git/worktrees` they are listed in.
    lists: HashSet<PathBuf>,
}

impl Settling {
    /// `places`: where one and the same worktree may be. One that cannot be read
    /// counts only when it is at none of the others.
    fn own(&mut self, places: impl IntoIterator<Item = Result<Option<Checkout>, String>>) {
        let mut unread = None;
        for place in places {
            match place {
                Ok(None) => {}
                Ok(Some(tree)) => {
                    if self.is_new(&tree) {
                        self.done.found.trees.push(tree);
                    }
                    return;
                }
                Err(why) => unread = Some(why),
            }
        }
        unread.into_iter().for_each(|why| self.unread(why));
    }

    fn visited(
        &mut self,
        tree: Result<Option<Checkout>, String>,
        session: &str,
        roots: &[PathBuf],
    ) {
        let tree = match tree {
            Ok(Some(tree)) => tree,
            Ok(None) => return,
            Err(why) => return self.unread(why),
        };
        if !self.is_new(&tree) {
            return;
        }
        match slots::others(&tree.git_dir, session) {
            Ok(others) if others.is_empty() => {
                let within = |root: &PathBuf| path_is_within(&real(root), &real(&tree.path));
                let visited = Visited {
                    branch: branch_of(&tree),
                    allocated: roots.iter().any(within),
                    tree,
                };
                self.done.visited.push(visited);
            }
            Ok(_) => tracing::debug!(tree = %tree.path.display(), "others work in it, too"),
            Err(why) => self.unread(why),
        }
    }

    fn is_new(&mut self, tree: &Checkout) -> bool {
        self.lists.extend(tree.git_dir.parent().map(real));
        self.seen.insert(real(&tree.path))
    }

    fn unread(&mut self, what: String) {
        let unread = &mut self.done.found.unread;
        if !unread.contains(&what) {
            unread.push(what);
        }
    }
}

/// Without links on the way to it.
fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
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
    let sessions = lists.into_iter().flatten().flatten();
    // It may have registered more than once.
    let its = sessions.filter(|entry| is_it(&entry["claudeCodeSessionId"]));
    let rows: Option<Vec<&Vec<Value>>> = its.map(|entry| entry["worktrees"].as_array()).collect();
    let rows = rows.filter(|rows| !rows.is_empty());
    let rows = rows.ok_or("coord's answer lacks this session")?;
    let paths = rows.into_iter().flatten();
    let paths = paths.map(|row| Some(row["worktreePath"].as_str()?.to_string()));
    paths
        .collect::<Option<Vec<String>>>()
        .ok_or_else(|| "coord's answer names no place for them".to_string())
}

/// Where a worktree can be that coord calls `path`. Coord counts from a folder it
/// does not know, and there are two that worktrees are allocated in. In older
/// rows the owner of the repository is part of the path, but not of the folders.
fn places(path: &str, layout: &Result<Option<Layout>, String>) -> Result<Vec<PathBuf>, String> {
    let path = path.replace('\\', "/");
    if Path::new(&path).is_absolute() {
        return Ok(vec![path.into()]);
    }
    let on_a_drive = path.get(1..3) == Some(":/");
    if on_a_drive || path.starts_with('/') {
        return Err("a path of another computer".into());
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

/// The folder of the tab, and the last one that each transcript of the session
/// names; then what could not be read. Claude Code can change into a worktree it
/// made itself, or make one for a subagent, and the tab does not hear of it.
/// `account` is that of the tab, `all` are those of this computer.
fn folders(
    session: &str,
    of_the_tab: Option<String>,
    account: Option<&str>,
    all: &[PathBuf],
) -> (Vec<String>, Vec<String>) {
    let folder = of_the_tab.as_deref().unwrap_or_default();
    let written = |account: &PathBuf| {
        let path = session_transcript_in(account, folder, session);
        Some((path.metadata().ok()?.modified().ok()?, path))
    };
    let newest = match account {
        Some(account) => written(&PathBuf::from(account)),
        None => all.iter().filter_map(written).max(),
    };
    let own = newest.map(|(_, transcript)| Ok(transcript));
    let mut folders: Vec<String> = of_the_tab.into_iter().collect();
    let mut unread = Vec::new();
    for transcript in own.into_iter().chain(of_subagents(all, session)) {
        match transcript.and_then(|transcript| last_folder(&transcript)) {
            Ok(Some(folder)) if !folders.contains(&folder) => folders.push(folder),
            Ok(_) => {}
            Err(why) => unread.push(why),
        }
    }
    (folders, unread)
}

/// The files that subagents of the session edited, as far as there is time until
/// `until`.
pub(super) fn edited_by_subagents(accounts: &[PathBuf], session: &str, until: Instant) -> Edits {
    let mut edits = Edits::default();
    for transcript in of_subagents(accounts, session) {
        match transcript.and_then(|transcript| ledger::of_subagent(&transcript, until)) {
            Ok(ledger) => edits.files.extend(ledger.edits().keys().map(PathBuf::from)),
            Err(why) => edits.unread.push(why),
        }
        if Instant::now() >= until {
            let why = "there was no time left for what all its subagents wrote";
            edits.unread.push(why.into());
            break;
        }
    }
    edits
}

/// The transcripts of the session's subagents, and what could not be listed. They
/// are looked for under all accounts, in case one was not copied when the session
/// moved to another. Of several copies only the longest counts: the others are
/// how it began.
fn of_subagents(accounts: &[PathBuf], session: &str) -> Vec<Result<PathBuf, String>> {
    let is_transcript = |entry: &DirEntry| {
        let name = entry.file_name().to_string_lossy();
        name.starts_with("agent-") && name.ends_with(".jsonl")
    };
    let mut unread = Vec::new();
    let mut listed = |entry: Result<DirEntry, walkdir::Error>| match entry {
        Ok(entry) => Some(entry),
        Err(e) => {
            let kind = e.io_error().map(std::io::Error::kind);
            // Most projects have nothing of this session. Nor has a folder that is
            // closed to this user, because the session writes as the same one.
            let has_nothing = match kind {
                Some(ErrorKind::NotFound | ErrorKind::NotADirectory) => true,
                Some(ErrorKind::PermissionDenied) => e.depth() == 0,
                _ => false,
            };
            if !has_nothing {
                unread.push(e.to_string());
            }
            None
        }
    };
    let mut longest: BTreeMap<PathBuf, (u64, PathBuf)> = BTreeMap::new();
    for account in accounts {
        let projects = WalkDir::new(account.join("projects"));
        for project in projects.min_depth(1).max_depth(1) {
            let Some(project) = listed(project) else {
                continue;
            };
            let folder = project.path().join(session).join("subagents");
            for entry in WalkDir::new(&folder).max_depth(DEEPEST) {
                let Some(entry) = listed(entry).filter(is_transcript) else {
                    continue;
                };
                let name = entry.path().strip_prefix(&folder).unwrap_or(entry.path());
                let length = entry.metadata().map_or(0, |meta| meta.len());
                let kept = longest.entry(name.into()).or_default();
                *kept = std::mem::take(kept).max((length, entry.into_path()));
            }
        }
    }
    let transcripts = longest.into_values().map(|(_, transcript)| Ok(transcript));
    transcripts.chain(unread.into_iter().map(Err)).collect()
}

/// The last folder that a transcript names. Most lines name one, so little of a
/// long file is enough.
fn last_folder(transcript: &Path) -> Result<Option<String>, String> {
    for most in [TAIL_FIRST, TAIL_WIDE] {
        let tail = read_tail_lossy(transcript, most)
            .ok_or_else(|| format!("{} could not be read", transcript.display()))?;
        let folder = tail.lines().rev().find_map(|line| {
            let line: Value = serde_json::from_str(line).ok()?;
            Some(line["cwd"].as_str()?.to_string())
        });
        if folder.is_some() {
            return Ok(folder);
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "own_tests.rs"]
mod tests;
