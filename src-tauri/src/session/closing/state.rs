//! What the closer knows between two passes: its memory with the file it is kept
//! in, the closes that failed, and the list a person can look at.
//!
//! One per process, behind one lock: hold it for a moment only. Whoever reads or
//! writes a file does that without it, except for the first reading of the memory.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use session_lifecycle::closing::tell::{self, Ended, Event};
use session_lifecycle::closing::{Decision, ExitFailed, Facts, Ms, Read, Why, HOUR};
use tracing::warn;

use super::memory::{Closed, Head, Memory, Subject, ToSay};
use super::reports::Reports;
use super::standing::{standing, Mark, Row as CoordRow, Said, Standing};
use super::view;

#[derive(Default)]
pub(super) struct State {
    pub memory: Memory,
    /// The memory as its file has it.
    saved: Memory,
    /// Closes that failed, by Claude session id, each with the finish it was
    /// about. Not kept over a restart: a session whose tab outlives one gets its
    /// tries anew.
    failed: HashMap<String, (Ms, ExitFailed)>,
    /// What the sessions reported, and what was answered.
    pub reports: Reports,
    /// The list, by Claude session id.
    pub rows: BTreeMap<String, view::Row>,
    /// Every tab this process has had. A tab that is missing here was ended by
    /// the restart before it.
    seen_tabs: HashSet<String>,
    /// When a session was last tried that has to hear something.
    tried_to_tell: HashMap<String, Ms>,
    /// When the last pass ended.
    pub last_pass: Option<Ms>,
    /// Could coord be read on the last pass?
    pub coord_readable: Option<bool>,
    /// The closes about which the list of closed sessions was told all that the
    /// runner knows: by Claude session id, with the time of the close. As long as
    /// the runner has a record of the session.
    pub told_the_list: HashMap<String, Ms>,
}

/// How long a session without a tab is remembered that was taken back or that a
/// person used. After a restart its tab comes back only after some minutes.
const WITHOUT_A_TAB: Ms = 24 * HOUR;

/// What a look at a session's finish asks for.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Settled {
    pub record: Option<ToRecord>,
    pub event: Option<Event>,
}

/// To be done to the runner's own record of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToRecord {
    /// Take over the finish of this time, which only coord has.
    Adopt(Ms),
    /// The session reported something else since: its mark of this time goes.
    Drop(Ms),
}

impl State {
    /// Which finish of the session stands. `open`: its record says it is still
    /// there.
    pub fn settle(
        &mut self,
        id: &str,
        mark: Option<Mark>,
        coord: Read<Option<CoordRow>>,
        about: Option<Subject>,
        open: bool,
        now: Ms,
    ) -> Settled {
        let kept = self.memory.sessions.get(id);
        let standing = standing(&Said {
            mark,
            coord,
            taken_back: kept.and_then(|kept| kept.taken_back),
            which: kept.and_then(|kept| kept.taken_back_finish),
            now,
        });
        let (at, record) = match standing {
            Standing::Mark(at) => (at, None),
            Standing::FromCoord(at) => (at, Some(ToRecord::Adopt(at))),
            Standing::TakenBack(_) => {
                // Opened again, it can end again.
                if let Some(kept) = self.memory.sessions.get_mut(id) {
                    kept.ended &= !open;
                }
                return Settled::default();
            }
            Standing::WorkedOn(_) => {
                self.worked_on(id, about, now);
                return Settled {
                    record: mark.map(|mark| ToRecord::Drop(mark.at)),
                    event: None,
                };
            }
            Standing::Superseded(_) | Standing::None => {
                let superseded = matches!(standing, Standing::Superseded(_));
                return Settled {
                    record: mark
                        .filter(|_| superseded)
                        .map(|mark| ToRecord::Drop(mark.at)),
                    event: self.let_go(id, now),
                };
            }
        };
        let kept = self.memory.finished(id, at);
        kept.coord = about.or(kept.coord);
        kept.ended &= !open;
        if let Some(was_open) = self.reports.open_at(id, at) {
            kept.open_at_finish = was_open;
        }
        Settled {
            record,
            event: None,
        }
    }

    /// No finish of the session stands: nothing is left to decide about it.
    fn let_go(&mut self, id: &str, now: Ms) -> Option<Event> {
        let kept = self.memory.sessions.get(id)?;
        kept.has_a_finish().then_some(())?;
        let event = tell::let_go(&mut kept.was_told(), now);
        self.memory.let_go(id);
        event
    }

    /// Decide about a session that was looked at. `None` when its finish is no
    /// longer the one the look was about. `open` as in [`Self::settle`].
    pub fn judge(
        &mut self,
        id: &str,
        facts: &Facts,
        waits_for: Option<Vec<Head>>,
        open: bool,
    ) -> Option<(Decision, Option<Event>)> {
        let kept = self.memory.sessions.get_mut(id)?;
        if kept.the_finish() != Some(facts.finish) {
            return None;
        }
        kept.waits_for = waits_for;
        let judged = kept.judge(facts, open);
        if let Some(why) = judged.0.take_back {
            let red = kept.waits_for.take().unwrap_or_default().into_iter();
            let to_say = match why {
                Why::TurnAfterIt | Why::KeptWorking => Some(ToSay::WorkedOn),
                Why::RedResult => Some(ToSay::RedResult(red.map(|h| h.pull_request).collect())),
                // Nobody reported this one, or the session knows.
                Why::OlderThanTheSession | Why::QuestionOpen => None,
            };
            self.memory.taken_back(id, facts.now).to_say = to_say;
        }
        Some(judged)
    }

    /// A report of the session does not count, because it worked on after it.
    pub fn worked_on(&mut self, id: &str, about: Option<Subject>, now: Ms) {
        let kept = self.memory.taken_back(id, now);
        kept.coord = about.or(kept.coord);
        kept.to_say = Some(ToSay::WorkedOn);
    }

    /// The next `most` of `ids` to be told something. Those that were tried
    /// longest ago come first, so that one that cannot be told keeps nobody else
    /// from hearing it.
    pub fn next_to_tell(&mut self, mut ids: Vec<String>, most: usize, now: Ms) -> Vec<String> {
        ids.sort_by_key(|id| self.tried_to_tell.get(id).copied());
        ids.truncate(most);
        let tried = ids.iter().map(|id| (id.clone(), now));
        self.tried_to_tell.extend(tried);
        ids
    }

    /// What the session is to be told, if anything. Given out once.
    pub fn to_say(&mut self, id: &str) -> Option<ToSay> {
        self.memory.sessions.get_mut(id)?.to_say.take()
    }

    /// The closes of this finish that failed.
    pub fn exit_failed(&self, id: &str, finish: Option<Ms>) -> Option<ExitFailed> {
        let (of, failed) = self.failed.get(id)?;
        (Some(*of) == finish).then_some(*failed)
    }

    /// One more close failed. `stuck`: `/exit` was typed and nothing came of it.
    pub fn close_failed(&mut self, id: &str, stuck: bool, now: Ms) {
        let Some(finish) = self.memory.sessions.get(id).and_then(|kept| kept.finish) else {
            return;
        };
        let before = self.exit_failed(id, Some(finish));
        let failed = ExitFailed {
            stuck,
            times: before.map_or(0, |b| b.times) + 1,
            first: before.map_or(now, |b| b.first),
            last: now,
        };
        self.failed.insert(id.to_string(), (finish, failed));
    }

    /// The closer ended the session at `at`. It is looked at twice more. Nothing
    /// comes of it when an order was faster ([`Self::ended_by_order`]).
    pub fn closed(
        &mut self,
        id: &str,
        decision: &Decision,
        facts: &Facts,
        trees: Vec<PathBuf>,
        process_started: Option<Ms>,
        at: Ms,
    ) -> (Option<Subject>, Vec<Event>) {
        let Some(kept) = self.memory.sessions.remove(id) else {
            return (None, Vec::new());
        };
        self.drop_the_rest(id);
        self.memory.closes.push(Closed {
            claude_session_id: id.to_string(),
            coord: kept.coord,
            at,
            process_started,
            trees,
            ..Closed::default()
        });
        (
            kept.coord,
            tell::closed(&mut kept.was_told(), decision, facts),
        )
    }

    /// The session ended some other way. Said once.
    pub fn ended(&mut self, id: &str, how: Ended, now: Ms) -> Option<(Subject, Event)> {
        let kept = self.memory.sessions.get_mut(id)?;
        if std::mem::replace(&mut kept.ended, true) {
            return None;
        }
        let event = match kept.finish {
            Some(_) => Some(tell::gone(how)),
            None => tell::let_go(&mut kept.was_told(), now),
        };
        kept.coord.zip(event)
    }

    /// A person ordered the end of the session, and it came. Nothing is left to
    /// decide about it, nor for a close of the closer that was under way.
    pub fn ended_by_order(&mut self, id: &str, now: Ms) -> Option<(Subject, Event)> {
        let said = self.ended(id, Ended::ByAPerson, now);
        self.memory.sessions.remove(id);
        self.drop_the_rest(id);
        said
    }

    /// `tabs` are there now.
    pub fn saw(&mut self, tabs: impl IntoIterator<Item = String>) {
        self.seen_tabs.extend(tabs);
    }

    /// Did this process ever have that tab?
    pub fn has_seen(&self, tab: &str) -> bool {
        self.seen_tabs.contains(tab)
    }

    /// Drop the sessions about which nothing is left to say or to decide: they
    /// have ended, or never finished, and have no tab any more.
    pub fn forget(&mut self, now: Ms, has_a_tab: impl Fn(&str) -> bool) {
        let lately = |at: Option<Ms>| at.is_some_and(|at| now - at < WITHOUT_A_TAB);
        self.memory.sessions.retain(|id, kept| {
            has_a_tab(id)
                || (kept.has_a_finish() && !kept.ended)
                || lately(kept.taken_back)
                || lately(kept.person)
        });
        self.rows.retain(|id, _| has_a_tab(id));
        self.failed.retain(|id, _| has_a_tab(id));
        self.tried_to_tell.retain(|id, _| has_a_tab(id));
        self.reports.forget(has_a_tab);
    }

    fn drop_the_rest(&mut self, id: &str) {
        self.rows.remove(id);
        self.failed.remove(id);
    }
}

fn path() -> PathBuf {
    crate::instance::scope_path(&qontinui_runner_lib::ambient::runner_dir_or_cwd())
        .join("finished-sessions.json")
}

/// The memory a file holds. Without a readable one the closer starts anew:
/// every finish is on the session's own record, so only the times of the holds,
/// the looks after a close and a pause are lost.
fn load(path: &Path) -> Memory {
    let read = match std::fs::read(path) {
        Ok(body) => serde_json::from_slice(&body).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Memory::default()),
        Err(e) => Err(e.to_string()),
    };
    read.unwrap_or_else(|why| {
        warn!(path = %path.display(), %why, "closing: the memory could not be read and starts anew");
        Memory::default()
    })
}

fn write(path: &Path, memory: &Memory) -> Result<(), String> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_vec_pretty(memory).map_err(|e| e.to_string())?;
    crate::fs_atomic::atomic_write(path, &body).map_err(|e| e.to_string())
}

/// Do something with the one state. Reads its file on the first use.
pub(super) fn with<R>(act: impl FnOnce(&mut State) -> R) -> R {
    static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
        let memory = load(&path());
        Mutex::new(State {
            saved: memory.clone(),
            memory,
            ..State::default()
        })
    });
    act(&mut STATE.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Write the memory to its file when it has changed. What could not be written
/// is written on the next call. Blocks.
pub(super) fn save() {
    static WRITING: Mutex<()> = Mutex::new(());
    let _in_turn = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let changed = with(|s| (s.memory != s.saved).then(|| s.memory.clone()));
    let Some(memory) = changed else {
        return;
    };
    match write(&path(), &memory) {
        Ok(()) => with(|s| s.saved = memory),
        Err(why) => warn!(%why, "closing: the memory could not be written"),
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
