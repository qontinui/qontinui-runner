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

use super::events::{to_send, Message};
use super::memory::{Awaited, Before, Closed, Head, Left, Memory, Pause, Subject, ToSay, Unsent};
use super::reports::Reports;
use super::standing::{standing, Mark, Row as CoordRow, Said, Standing};
use super::view;
use crate::session::closed_sessions::ClosedBy;
use crate::session::set_aside::{drop_old, set_aside};

/// How many messages wait for the outbox at most. The oldest go first.
const UNSENT: usize = 1_000;

#[derive(Default)]
pub(super) struct State {
    pub memory: Memory,
    /// The memory as its file has it.
    saved: Memory,
    /// The file could not be read and is still in its place. Nothing is written
    /// over it.
    unread: bool,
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
    /// When that pass began. What it found covers nothing done after this.
    pub last_pass_began: Option<Ms>,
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

/// A session that was ended for being finished, as it was right before.
pub(super) struct Leaving<'a> {
    pub decision: &'a Decision,
    pub facts: &'a Facts,
    pub was: Before,
    /// A person or a command had asked for it.
    pub on_request: bool,
    pub at: Ms,
}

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
        waits_for: Option<Awaited>,
        open: bool,
    ) -> Option<(Decision, Option<Event>)> {
        let kept = self.memory.sessions.get_mut(id)?;
        if kept.the_finish() != Some(facts.finish) {
            return None;
        }
        kept.waits_for = waits_for;
        let judged = kept.judge(facts, open);
        if let Some(why) = judged.0.take_back {
            let red = kept.waits_for.take().unwrap_or_default().heads;
            let kept = self.memory.taken_back(id, facts.now);
            kept.to_say = match why {
                Why::TurnAfterIt | Why::KeptWorking => Some(ToSay::WorkedOn),
                Why::RedResult => {
                    let names = red.iter().map(|head| head.pull_request.clone());
                    let sentence = ToSay::RedResult(names.collect());
                    kept.red_to_say = red;
                    Some(sentence)
                }
                // Nobody reported this one, or the session knows.
                Why::OlderThanTheSession | Why::QuestionOpen => None,
            };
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
    pub fn take_to_say(&mut self, id: &str) -> Option<ToSay> {
        self.memory.sessions.get_mut(id)?.to_say.take()
    }

    /// The sentence was typed into its tab: from here on it knows of the red heads
    /// in it. A new finish in between makes it hear of them once more.
    pub fn heard(&mut self, id: &str) {
        let Some(kept) = self.memory.sessions.get_mut(id) else {
            return;
        };
        let red = std::mem::take(&mut kept.red_to_say);
        let replaced = |old: &Head| red.iter().any(|new| new.pull_request == old.pull_request);
        kept.told_red.retain(|old| !replaced(old));
        kept.told_red.extend(red);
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

    /// Coord has to hear this. It is kept with the memory until the outbox has it
    /// ([`super::events::deliver`]).
    pub fn say(&mut self, messages: impl IntoIterator<Item = Message>) {
        let messages = messages.into_iter().filter_map(|m| to_send(&m));
        self.say_later(messages.collect());
    }

    fn say_later(&mut self, messages: Vec<Unsent>) {
        let unsent = &mut self.memory.unsent;
        unsent.extend(messages);
        let over = unsent.len().saturating_sub(UNSENT);
        if over > 0 {
            warn!(
                over,
                "closing: too many messages wait for coord, so the oldest are dropped"
            );
            unsent.drain(..over);
        }
    }

    /// Claude Code left on an `/exit` that was typed for its session being
    /// finished. The tab goes with it, or later ([`Self::left_tab_is_gone`]).
    pub fn left(&mut self, id: &str, leaving: Leaving) {
        let Some(kept) = self.memory.sessions.get_mut(id) else {
            // An order was faster (`ended_by_order`).
            return;
        };
        let Leaving {
            decision,
            facts,
            was,
            on_request,
            at,
        } = leaving;
        let events = match on_request {
            false => tell::closed(&mut kept.was_told(), decision, facts),
            true if kept.ended => Vec::new(),
            true => vec![tell::gone(Ended::ByAPerson)],
        };
        let news = events.into_iter().filter_map(|event| {
            to_send(&Message {
                about: kept.coord,
                event,
                inputs: format!("{facts:?}"),
                at,
            })
        });
        kept.left = Some(Left {
            at,
            on_request,
            was,
            news: news.collect(),
        });
    }

    /// Did it leave like that, and is its tab still to be seen gone?
    pub fn has_left(&self, id: &str) -> bool {
        let kept = self.memory.sessions.get(id);
        kept.is_some_and(|kept| kept.left.is_some())
    }

    /// The tab is gone of a session that had [`Self::left`]: it is closed now.
    /// Answers by whom and when. What the closer ended itself is looked at twice
    /// more. `None`: it had not left like that.
    pub fn left_tab_is_gone(&mut self, id: &str) -> Option<(ClosedBy, Ms)> {
        let kept = self.memory.sessions.get_mut(id)?;
        let (coord, left) = (kept.coord, kept.left.take()?);
        self.memory.sessions.remove(id);
        self.drop_the_rest(id);
        self.say_later(left.news);
        if left.on_request {
            return Some((ClosedBy::Person, left.at));
        }
        self.memory.closes.push(Closed {
            claude_session_id: id.to_string(),
            coord,
            at: left.at,
            was: left.was,
            ..Closed::default()
        });
        Some((ClosedBy::Runner, left.at))
    }

    /// A `claude` runs in the tab again after the session had [`Self::left`]:
    /// whatever ends the tab now, it is not that close.
    pub fn runs_again(&mut self, id: &str) {
        if let Some(kept) = self.memory.sessions.get_mut(id) {
            kept.left = None;
        }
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
    /// decide about it, nor for a close of the closer that was under way. Answers
    /// who ended the session: where the closer had, only the tab was left over.
    /// `inputs`: as in [`Message`].
    pub fn ended_by_order(&mut self, id: &str, inputs: String, now: Ms) -> ClosedBy {
        if let Some((by, _)) = self.left_tab_is_gone(id) {
            return by;
        }
        let said = self.ended(id, Ended::ByAPerson, now);
        self.say(said.map(|(about, event)| Message {
            about: Some(about),
            event,
            inputs,
            at: now,
        }));
        self.memory.sessions.remove(id);
        self.drop_the_rest(id);
        ClosedBy::Person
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
                || kept.left.is_some()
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

/// The state a runner starts with, from the memory in its file. When there is one
/// that cannot be read, closing is paused: it may have been, and which closes
/// still have to be looked at is not known either. Every finish is on the
/// session's own record, so besides that only the times of the holds are lost.
fn load(path: &Path, now: Ms) -> State {
    drop_old(path, now);
    let read = match std::fs::read(path) {
        Ok(body) => serde_json::from_slice::<Memory>(&body).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Memory::default()),
        Err(e) => Err(e.to_string()),
    };
    match read {
        Ok(memory) => State {
            saved: memory.clone(),
            memory,
            ..State::default()
        },
        Err(why) => {
            warn!(path = %path.display(), %why, "closing: the memory could not be read, so closing is paused on this computer");
            State {
                memory: Memory {
                    pause: Some(Pause {
                        since: now,
                        memory_unreadable: true,
                        ..Pause::default()
                    }),
                    ..Memory::default()
                },
                unread: true,
                ..State::default()
            }
        }
    }
}

/// Write `memory` to its file. `unread`: the one that is there could not be read,
/// and has to be out of the way first.
fn write(path: &Path, memory: &Memory, unread: bool, now: Ms) -> Result<(), String> {
    if unread && path.exists() {
        let aside = set_aside(path, now).map_err(|e| format!("the unread file stays: {e}"))?;
        warn!(aside = %aside.display(), "closing: the unreadable memory is kept aside");
    }
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    }
    let body = serde_json::to_vec_pretty(memory).map_err(|e| e.to_string())?;
    crate::fs_atomic::atomic_write(path, &body).map_err(|e| e.to_string())
}

/// Do something with the one state. Reads its file on the first use.
pub(super) fn with<R>(act: impl FnOnce(&mut State) -> R) -> R {
    static STATE: LazyLock<Mutex<State>> =
        LazyLock::new(|| Mutex::new(load(&path(), super::now())));
    act(&mut STATE.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Write the memory to its file when it has changed. What could not be written
/// is written on the next call. Blocks.
pub(super) fn save() {
    static WRITING: Mutex<()> = Mutex::new(());
    let _in_turn = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let changed = with(|s| (s.memory != s.saved).then(|| (s.memory.clone(), s.unread)));
    let Some((memory, unread)) = changed else {
        return;
    };
    match write(&path(), &memory, unread, super::now()) {
        Ok(()) => with(|s| {
            s.saved = memory;
            s.unread = false;
        }),
        Err(why) => warn!(%why, "closing: the memory could not be written"),
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
pub(super) mod tests;
