//! What the closer remembers between two passes and over a restart.
//!
//! A small file of its own beside the runner's record of its sessions. That
//! record's `finished_at` stays the one truth about a finish; what is kept here
//! belongs to one finish and goes when a new one comes. Three things outlive it:
//! that a person used the tab, which red heads the session was told of, and a
//! hold coord was told of, because coord believes in it until it hears that it
//! ended.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use session_lifecycle::closing::audit::{self, Look};
use session_lifecycle::closing::tell::{self, Event, Phase, Told};
use session_lifecycle::closing::{
    decide, Decision, Facts, Finish, Holds, Ms, PausedBy, Reason, HOUR, MINUTE,
};
use uuid::Uuid;

/// How long a close is remembered. The list of closed sessions shows it as long.
const FORGET_A_CLOSE: Ms = 14 * 24 * HOUR;
/// How long a look that could not be made waits until it is tried again.
const TRY_AGAIN: Ms = 10 * MINUTE;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Memory {
    pub pause: Option<Pause>,
    /// The last time a person let closing go on.
    pub let_go_on: Option<LetGoOn>,
    /// By Claude session id: every session with a finish, or that a person used.
    pub sessions: BTreeMap<String, Kept>,
    /// The closes the closer made in the last two weeks.
    pub closes: Vec<Closed>,
    /// What coord has to hear and the outbox does not have yet, the oldest first.
    pub unsent: Vec<Unsent>,
}

/// Closing by itself is stopped on this computer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Pause {
    pub since: Ms,
    /// Every close that ended something, the first of them first.
    pub closes: Vec<FalseClose>,
    /// This file could not be read when the runner started. Whether closing was
    /// paused, and which looks were due, is not known.
    pub memory_unreadable: bool,
}

impl Pause {
    /// The closes are named beside it, so the lost memory hides none of them.
    pub fn by(&self) -> PausedBy {
        if self.memory_unreadable {
            PausedBy::MemoryUnreadable
        } else {
            PausedBy::FalseClose
        }
    }
}

/// A session that was closed with work left, and what was open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FalseClose {
    pub claude_session_id: String,
    pub reasons: Vec<String>,
    /// `None`: a build that did not note it wrote this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<Ms>,
}

/// A person's order to end a pause although its cause may stand, and what the pause
/// was when they gave it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LetGoOn {
    pub at: Ms,
    pub pause: Pause,
}

/// A pause as a window showed it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeenPause {
    pub since: Ms,
    /// What paused it, in the words of [`PausedBy`].
    pub source: String,
    pub closes: Vec<SeenClose>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeenClose {
    pub claude_session_id: String,
    pub reasons: Vec<String>,
}

impl SeenPause {
    /// Is there nothing in `pause` that this does not show?
    fn is(&self, pause: &Pause) -> bool {
        let same = |(close, seen): (&FalseClose, &SeenClose)| {
            close.claude_session_id == seen.claude_session_id && close.reasons == seen.reasons
        };
        self.since == pause.since
            && self.source == pause.by().word()
            && self.closes.len() == pause.closes.len()
            && pause.closes.iter().zip(&self.closes).all(same)
    }
}

/// What came of a person's order to let closing go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Answer {
    GoesOn {
        at: Ms,
    },
    /// The pause is not the one they saw: nothing was changed.
    Changed,
    /// Somebody else has ended it already.
    NotPaused,
}

/// A message to coord. The same `journal_id` makes a second delivery harmless.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Unsent {
    pub journal_id: Uuid,
    pub about: Subject,
    pub body: serde_json::Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Kept {
    /// Where coord keeps it, noted while the tab is there: the runner forgets
    /// it when the tab closes.
    pub coord: Option<Subject>,
    /// The finish that the rest belongs to.
    pub finish: Option<Ms>,
    /// It was taken back at this time, and no new one came.
    pub taken_back: Option<Ms>,
    /// The time of the finish that was taken back then.
    pub taken_back_finish: Option<Ms>,
    /// What held the tab at the last look, each with the time since when.
    pub held: Vec<(String, Ms)>,
    /// What coord was told last.
    pub told: Option<Said>,
    /// What was open, or could not be read, when the session finished.
    pub open_at_finish: Vec<String>,
    /// What the session still has to be told about the finish that was taken
    /// back.
    pub to_say: Option<ToSay>,
    /// The red heads that sentence names.
    pub red_to_say: Vec<Head>,
    /// `None`: the first look after the finish was not made yet.
    pub waits_for: Option<Awaited>,
    /// The red heads the session was told of. None of them takes another finish
    /// back.
    pub told_red: Vec<Head>,
    /// When a person last started this tab in the window or typed in it.
    pub person: Option<Ms>,
    /// Coord was told that the tab is gone.
    pub ended: bool,
    /// Claude Code left on the closer's `/exit`, and the tab is still there. It
    /// counts as closed as soon as that is gone, however it goes.
    pub left: Option<Left>,
}

/// How a session left that was ended for being finished.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Left {
    pub at: Ms,
    /// A person or a command had asked for it.
    pub on_request: bool,
    pub was: Before,
    /// What coord hears once the tab is gone.
    pub news: Vec<Unsent>,
}

/// What the looks after a close need to know of the session as it was before.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Before {
    /// When its `claude` had begun, where that was known.
    pub process_started: Option<Ms>,
    /// Its own worktrees.
    pub trees: Vec<PathBuf>,
    /// Claude Code's own record said that nothing ran. Then a task whose end the
    /// transcript never saw was over (row 3).
    pub nothing_ran: bool,
}

/// Why a finish was taken back, for the session itself: it believes that it is
/// finished, and nobody else would come to tell it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToSay {
    WorkedOn,
    /// The first CI result of these pull requests is red.
    RedResult(Vec<String>),
}

impl ToSay {
    pub fn sentence(&self) -> String {
        match self {
            ToSay::WorkedOn => "The runner: you went on working after you reported finished, so \
                                that report no longer counts and your session stays open. If \
                                nothing is left to do, report finished again."
                .into(),
            ToSay::RedResult(pull_requests) => format!(
                "The runner: a check failed on {}, the first result of what you pushed. So your \
                 finish report no longer counts and your session stays open. Repair it, or \
                 register a gate that carries the repair, then report finished again. If it failed \
                 without your doing, nothing is to be repaired: report finished again and say so.",
                pull_requests.join(" and ")
            ),
        }
    }
}

/// A session's row at coord, and whose it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subject {
    pub session_id: Uuid,
    pub tenant_id: Option<Uuid>,
}

/// One message to coord, in the words it was sent in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    pub phase: String,
    pub at: Ms,
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// The heads a session had pushed that had no CI result at the first look after
/// its finish.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Awaited {
    pub heads: Vec<Head>,
    /// Coord was read late enough to know of every push made before the finish.
    pub complete: bool,
}

/// A head the session pushed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    /// `owner/name#12`
    pub pull_request: String,
    pub sha: String,
}

/// A close the closer made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Closed {
    pub claude_session_id: String,
    pub coord: Option<Subject>,
    pub at: Ms,
    #[serde(flatten)]
    pub was: Before,
    /// The two looks after it.
    pub looked_1h: bool,
    pub looked_20h: bool,
    /// What the looks found that the close had ended.
    pub left_open: Vec<String>,
    /// When a look was tried that could not be made, and why it could not.
    pub tried: Option<Ms>,
    pub not_looked: Option<String>,
}

impl Memory {
    /// A finish the memory does not know yet starts anew.
    pub fn finished(&mut self, claude_session_id: &str, at: Ms) -> &mut Kept {
        let kept = self
            .sessions
            .entry(claude_session_id.to_string())
            .or_default();
        if kept.finish != Some(at) {
            let held = |said: &Said| said.phase == Phase::Held.word();
            *kept = Kept {
                coord: kept.coord,
                finish: Some(at),
                person: kept.person,
                told: kept.told.take().filter(held),
                told_red: std::mem::take(&mut kept.told_red),
                ..Kept::default()
            };
        }
        kept
    }

    /// The finish does not stand. What held the tab counts from the start again.
    pub fn taken_back(&mut self, claude_session_id: &str, at: Ms) -> &mut Kept {
        let kept = self
            .sessions
            .entry(claude_session_id.to_string())
            .or_default();
        kept.taken_back_finish = kept.finish.take().or(kept.taken_back_finish);
        kept.taken_back = Some(at);
        kept.held.clear();
        kept.waits_for = None;
        kept.to_say = None;
        kept.red_to_say.clear();
        kept
    }

    /// The session reported something else, or its tab is gone: nothing is left
    /// to decide about it.
    pub fn let_go(&mut self, claude_session_id: &str) {
        if let Some(kept) = self.sessions.get_mut(claude_session_id) {
            *kept = Kept {
                coord: kept.coord,
                person: kept.person,
                ended: kept.ended,
                left: kept.left.take(),
                told_red: std::mem::take(&mut kept.told_red),
                ..Kept::default()
            };
        }
    }

    /// A person started this tab or typed in it. Written at most once a minute,
    /// so that typing does not write the file on every pass.
    pub fn person_used(&mut self, claude_session_id: &str, at: Ms) {
        let known = self.sessions.get(claude_session_id).and_then(|k| k.person);
        if known.is_none_or(|known| at >= known + 60_000) {
            self.sessions
                .entry(claude_session_id.to_string())
                .or_default()
                .person = Some(at);
        }
    }

    /// Drop the closes that are too old for anybody to learn from. Answers those
    /// nobody could look at to the end.
    pub fn forget_old_closes(&mut self, now: Ms) -> Vec<Closed> {
        let old = |close: &mut Closed| now - close.at >= FORGET_A_CLOSE;
        let mut old: Vec<Closed> = self.closes.extract_if(.., old).collect();
        old.retain(|close| !(close.looked_1h && close.looked_20h));
        old
    }

    /// The looks to make now, `most` of them. Each counts as tried from here on,
    /// so that one that fails does not come again on every pass, and those that
    /// were not tried yet go first.
    pub fn looks_due(&mut self, now: Ms, most: usize) -> Vec<(Closed, Look)> {
        let mut due: Vec<(&mut Closed, Look)> = self
            .closes
            .iter_mut()
            .filter(|c| c.tried.is_none_or(|at| now - at >= TRY_AGAIN))
            .filter_map(|c| audit::due(c.at, c.looked_1h, c.looked_20h, now).map(|look| (c, look)))
            .collect();
        due.sort_by_key(|(c, _)| (c.tried, c.at));
        due.truncate(most);
        due.into_iter()
            .map(|(c, look)| {
                c.tried = Some(now);
                (c.clone(), look)
            })
            .collect()
    }

    /// The close as it is remembered.
    fn remembered(&mut self, close: &Closed) -> Option<&mut Closed> {
        let same =
            |c: &&mut Closed| c.claude_session_id == close.claude_session_id && c.at == close.at;
        self.closes.iter_mut().find(same)
    }

    /// A look could not be made.
    pub fn not_looked(&mut self, close: &Closed, why: String) {
        if let Some(kept) = self.remembered(close) {
            kept.not_looked = Some(why);
        }
    }

    /// A look was made. `open`: what the close had ended. Answers what no look
    /// at this close found before, so that one false close counts once. It
    /// pauses closing, or stands beside what has paused it already.
    pub fn looked(
        &mut self,
        close: &Closed,
        look: Look,
        mut open: Vec<&'static str>,
        now: Ms,
    ) -> Vec<&'static str> {
        if let Some(kept) = self.remembered(close) {
            match look {
                Look::AfterOneHour => kept.looked_1h = true,
                Look::AfterTwentyHours => kept.looked_20h = true,
            }
            kept.tried = None;
            kept.not_looked = None;
            open.retain(|word| !kept.left_open.iter().any(|known| known == word));
            kept.left_open.extend(open.iter().map(|w| (*w).to_string()));
        }
        if !open.is_empty() {
            let since = Pause {
                since: now,
                ..Pause::default()
            };
            let reasons = open.iter().map(|w| (*w).to_string()).collect();
            let pause = self.pause.get_or_insert(since);
            pause.found(close, reasons);
        }
        open
    }

    /// End the pause on a person's order. They answer for what they saw, and for
    /// nothing that was found since.
    pub fn let_go_on(&mut self, seen: &SeenPause, now: Ms) -> Answer {
        let Some(pause) = self.pause.take() else {
            return Answer::NotPaused;
        };
        if !seen.is(&pause) {
            self.pause = Some(pause);
            return Answer::Changed;
        }
        self.let_go_on = Some(LetGoOn { at: now, pause });
        Answer::GoesOn { at: now }
    }
}

impl Pause {
    fn found(&mut self, looked_at: &Closed, reasons: Vec<String>) {
        let of_it =
            |close: &&mut FalseClose| close.claude_session_id == looked_at.claude_session_id;
        match self.closes.iter_mut().find(of_it) {
            Some(close) => {
                close.reasons.extend(reasons);
                close.closed_at = Some(looked_at.at);
            }
            None => self.closes.push(FalseClose {
                claude_session_id: looked_at.claude_session_id.clone(),
                reasons,
                closed_at: Some(looked_at.at),
            }),
        }
    }
}

impl Kept {
    /// The finish to decide about, standing or taken back.
    pub fn the_finish(&self) -> Option<Finish> {
        let standing = self.finish.map(|at| Finish::Standing { at });
        standing.or(self.taken_back.map(|at| Finish::TakenBack { at }))
    }

    pub fn has_a_finish(&self) -> bool {
        self.the_finish().is_some()
    }

    /// Since when what holds the tab has held it. A word of another build is
    /// left out; its hold counts from the next look.
    pub fn holds(&self) -> Holds {
        Holds::of(
            self.held
                .iter()
                .filter_map(|(key, since)| Some((Reason::from_key(key)?, *since))),
        )
    }

    /// Decide about this finish. The second answer is what coord is to hear, and
    /// only comes when `tells`: nothing is said about a tab whose session has
    /// already ended.
    pub fn judge(&mut self, facts: &Facts, tells: bool) -> (Decision, Option<Event>) {
        let decision = decide(facts, &self.holds());
        self.held = decision
            .holds
            .entries()
            .iter()
            .map(|(reason, since)| (reason.key().to_string(), *since))
            .collect();
        let mut told = self.was_told();
        let event = tells
            .then(|| tell::news(&mut told, &decision, facts))
            .flatten();
        self.remember_told(&told);
        (decision, event)
    }

    /// What coord was told last. A word of another build says nothing here.
    pub fn was_told(&self) -> Told {
        let Some(said) = &self.told else {
            return Told::default();
        };
        let Some(phase) = Phase::from_word(&said.phase) else {
            return Told::default();
        };
        let reasons = said.reasons.iter();
        let reasons = reasons.filter_map(|word| Reason::from_word(word).map(Reason::word));
        Told::of(phase, said.at, reasons.collect())
    }

    pub fn remember_told(&mut self, told: &Told) {
        if let Some((phase, at)) = told.last() {
            self.told = Some(Said {
                phase: phase.word().to_string(),
                at,
                reasons: told.reasons().iter().map(|w| (*w).to_string()).collect(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_lifecycle::closing::{
        Claude, FirstResult, OwnWork, Prompt, Read, Status, Step, Switch, Transcript, LEFT_OPEN,
        MINUTE,
    };

    const NOW: Ms = 1_800_000_000_000;

    fn said(phase: Phase, reasons: &[&str]) -> Option<Said> {
        Some(Said {
            phase: phase.word().into(),
            at: NOW,
            reasons: reasons.iter().map(|r| (*r).to_string()).collect(),
        })
    }

    /// A finished session that is quiet and holds nothing.
    fn quiet(finished: Ms, now: Ms) -> Facts {
        Facts {
            now,
            finish: Finish::Standing { at: finished },
            elsewhere: None,
            exempt: Read::Known(false),
            opened_at: Some(finished - HOUR),
            question_open: Read::Known(false),
            coord_reads_finished: Read::Known(true),
            first_result: FirstResult::Nothing,
            claude: Claude::Says(Status::Idle),
            transcript: Read::Known(Transcript {
                last_turn_opened: Some(finished - MINUTE),
                last_work: Some(finished),
                turn_ended: true,
                ..Transcript::default()
            }),
            prompt: Read::Known(Prompt::Clear),
            own_work: OwnWork::Saved,
            person: false,
            last_input: None,
            last_in_front: None,
            switch: Switch::On,
            exit_failed: None,
        }
    }

    const AT_COORD: Option<Subject> = Some(Subject {
        session_id: Uuid::nil(),
        tenant_id: None,
    });

    #[test]
    fn a_new_finish_starts_anew_but_a_person_stays() {
        let mut m = Memory::default();
        m.person_used("s", NOW - 5);
        let kept = m.finished("s", NOW);
        kept.coord = AT_COORD;
        kept.held = vec![("background_work".into(), NOW)];
        kept.waits_for = Some(Awaited::default());
        kept.told = said(Phase::CloseEligible, &[]);
        // The same finish again changes nothing.
        assert_eq!(m.finished("s", NOW).held.len(), 1);

        let kept = m.finished("s", NOW + 1);
        assert_eq!(
            *kept,
            Kept {
                coord: AT_COORD,
                finish: Some(NOW + 1),
                person: Some(NOW - 5),
                ..Kept::default()
            }
        );
    }

    #[test]
    fn a_hold_coord_was_told_of_outlives_the_finish() {
        let mut m = Memory::default();
        let kept = m.finished("s", NOW);
        kept.told = said(Phase::Held, &["own_unsaved_work"]);
        kept.held = vec![("own_unsaved_work".into(), NOW)];
        let kept = m.taken_back("s", NOW + 9);
        assert!(kept.has_a_finish());
        assert_eq!(kept.finish, None);
        assert_eq!(kept.taken_back, Some(NOW + 9));
        assert_eq!(kept.taken_back_finish, Some(NOW));
        assert!(kept.held.is_empty());

        let kept = m.finished("s", NOW + 10);
        assert_eq!(kept.taken_back, None);
        assert_eq!(kept.was_told().last(), Some((Phase::Held, NOW)));
        // Coord hears that it ended, although this finish never had it.
        let (decision, event) = kept.judge(&quiet(NOW + 10, NOW + 11), true);
        assert_eq!(decision.step, Step::Wait);
        assert_eq!(event.map(|e| e.phase), Some(Phase::CloseEligible));
    }

    #[test]
    fn letting_go_keeps_the_person() {
        let mut m = Memory::default();
        m.person_used("s", NOW);
        let kept = m.finished("s", NOW);
        kept.told = said(Phase::Held, &["dialog_open"]);
        kept.coord = AT_COORD;
        kept.ended = true;
        m.let_go("s");
        m.let_go("not_known");
        assert_eq!(
            m.sessions["s"],
            Kept {
                coord: AT_COORD,
                person: Some(NOW),
                ended: true,
                ..Kept::default()
            }
        );
    }

    #[test]
    fn a_hold_lasts_over_the_file_and_is_told_once() {
        let since = NOW + 5 * MINUTE;
        let late = NOW + LEFT_OPEN;
        let held = |now| Facts {
            claude: Claude::Says(Status::Shell),
            ..quiet(NOW, now)
        };
        let mut m = Memory::default();
        let (decision, event) = m.finished("s", NOW).judge(&held(since), true);
        assert_eq!((decision.step, event), (Step::Wait, None));

        let text = serde_json::to_string(&m).unwrap();
        let mut back: Memory = serde_json::from_str(&text).unwrap();
        assert_eq!(back, m);
        let kept = back.finished("s", NOW);
        let (decision, event) = kept.judge(&held(late), true);
        assert_eq!(decision.step, Step::List);
        assert_eq!(decision.since, Some(since));
        assert_eq!(event.unwrap().reasons, ["background_work"]);
        assert_eq!(kept.told.as_ref().unwrap().at, late);

        let mut again: Memory =
            serde_json::from_str(&serde_json::to_string(&back).unwrap()).unwrap();
        let (_, event) = again.finished("s", NOW).judge(&held(late + MINUTE), true);
        assert_eq!(event, None);
    }

    #[test]
    fn nothing_is_said_about_a_tab_whose_session_has_ended() {
        let mut m = Memory::default();
        let facts = Facts {
            claude: Claude::Gone,
            ..quiet(NOW, NOW + LEFT_OPEN)
        };
        let kept = m.finished("s", NOW);
        let (decision, event) = kept.judge(&facts, false);
        assert_eq!((decision.step, event), (Step::Close, None));
        assert_eq!(kept.told, None);
    }

    #[test]
    fn a_word_of_another_build_does_not_spoil_the_file() {
        let text = r#"{"sessions":{
            "s":{"finish":7,"held":[["not_a_reason",1],["dialog_open",2]],"somethingNew":true,
                "told":{"phase":"held","at":3,"reasons":["not_a_reason","dialog_open"]}},
            "t":{"told":{"phase":"not_a_phase","at":3}}},
            "closes":[{"claudeSessionId":"s","at":5,"looked1h":true,"new":2}],"alsoNew":1}"#;
        let m: Memory = serde_json::from_str(text).unwrap();
        assert!(m.closes[0].looked_1h && !m.closes[0].looked_20h);
        let kept = &m.sessions["s"];
        assert_eq!(kept.holds().entries(), [(Reason::DialogOpen, 2)]);
        assert_eq!(kept.was_told().reasons(), ["dialog_open"]);
        assert_eq!(m.sessions["t"].was_told(), Told::default());
    }

    #[test]
    fn a_tree_that_stays_unread_holds_for_two_hours_and_not_again() {
        let mut m = Memory::default();
        let mut pass = |after: Ms| {
            let facts = Facts {
                own_work: OwnWork::Unread,
                ..quiet(NOW - HOUR, NOW + after)
            };
            // As over a restart between any two passes.
            m = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
            m.finished("s", NOW - HOUR).judge(&facts, true).0.step
        };
        assert_eq!(pass(0), Step::Wait);
        assert_eq!(pass(2 * HOUR - 1), Step::Wait);
        assert_eq!(pass(2 * HOUR), Step::Close);
        assert_eq!(pass(2 * HOUR + MINUTE), Step::Close);
    }

    #[test]
    fn what_is_to_be_said_names_the_pull_request() {
        let red = ToSay::RedResult(vec!["o/a#1".into(), "o/b#2".into()]);
        let said = red.sentence();
        assert!(said.contains("a check failed on o/a#1 and o/b#2, the first"));
        // Typed into an input line: one line, however long.
        assert!(!said.contains('\n') && !ToSay::WorkedOn.sentence().contains('\n'));

        let mut m = Memory::default();
        m.taken_back("s", NOW).to_say = Some(red);
        let text = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<Memory>(&text).unwrap(), m);
        // It is about that finish only.
        assert_eq!(m.finished("s", NOW + 1).to_say, None);
    }

    #[test]
    fn typing_is_written_once_a_minute() {
        let mut m = Memory::default();
        m.person_used("s", NOW);
        m.person_used("s", NOW + 59_999);
        assert_eq!(m.sessions["s"].person, Some(NOW));
        m.person_used("s", NOW + 60_000);
        assert_eq!(m.sessions["s"].person, Some(NOW + 60_000));
        assert!(!m.sessions["s"].has_a_finish());
    }

    /// Closes of the sessions `0`, `1` and so on, at these times.
    fn closes(at: &[Ms]) -> Memory {
        let close = |(i, at): (usize, &Ms)| Closed {
            claude_session_id: i.to_string(),
            at: *at,
            ..Closed::default()
        };
        Memory {
            closes: at.iter().enumerate().map(close).collect(),
            ..Memory::default()
        }
    }

    fn whose(due: &[(Closed, Look)]) -> Vec<(&str, Look)> {
        let whose = due.iter();
        whose
            .map(|(close, look)| (close.claude_session_id.as_str(), *look))
            .collect()
    }

    /// The list of closed sessions asks who ended it.
    #[test]
    fn a_close_is_known_for_two_weeks_also_after_both_looks() {
        // The runner was down for four days: both looks come late, one by one.
        let closed_at = NOW - 96 * HOUR;
        let mut m = closes(&[closed_at]);
        for look in [Look::AfterOneHour, Look::AfterTwentyHours] {
            let due = m.looks_due(NOW, 9);
            assert_eq!(whose(&due), [("0", look)]);
            assert_eq!(m.looked(&due[0].0, look, vec![], NOW), [""; 0]);
        }
        assert_eq!(m.looks_due(NOW + HOUR, 9), []);
        assert_eq!(m.forget_old_closes(closed_at + FORGET_A_CLOSE - 1), []);
        assert_eq!((m.closes.len(), &m.pause), (1, &None));
        // Nothing is missing about it.
        assert_eq!(m.forget_old_closes(closed_at + FORGET_A_CLOSE), []);
        assert_eq!(m.closes, []);
    }

    #[test]
    fn a_close_nobody_could_look_at_does_not_end_in_silence() {
        let mut m = closes(&[NOW, NOW + 1]);
        let (close, look) = m.looks_due(NOW + HOUR, 1).remove(0);
        m.not_looked(&close, "no transcript".into());
        let (close, _) = m.looks_due(NOW + HOUR + TRY_AGAIN, 1).remove(0);
        assert_eq!(close.claude_session_id, "1");
        m.not_looked(&close, "coord did not answer".into());

        let old = m.forget_old_closes(NOW + FORGET_A_CLOSE);
        let why: Vec<_> = old
            .iter()
            .map(|close| close.not_looked.as_deref())
            .collect();
        assert_eq!(why, [Some("no transcript")]);
        // One that could be made at last leaves no reason behind.
        m.looked(&close, look, vec![], NOW);
        assert_eq!(m.closes[0].not_looked, None);
    }

    #[test]
    fn a_look_that_was_not_made_is_tried_every_ten_minutes_for_two_weeks() {
        let mut m = closes(&[NOW]);
        let mut due = |after: Ms| m.looks_due(NOW + after, 9).len();
        assert_eq!(due(HOUR - 1), 0);
        assert_eq!(due(HOUR), 1);
        assert_eq!(due(HOUR + TRY_AGAIN - 1), 0);
        assert_eq!(due(HOUR + TRY_AGAIN), 1);
        assert_eq!(due(FORGET_A_CLOSE - 1), 1);
        assert_eq!(m.forget_old_closes(NOW + FORGET_A_CLOSE).len(), 1);
        assert_eq!(m.closes, []);
    }

    #[test]
    fn one_that_cannot_be_looked_at_keeps_nobody_waiting() {
        let mut m = closes(&[NOW - 3 * HOUR, NOW - 2 * HOUR, NOW - HOUR]);
        let mut due = |after: Ms| {
            let due = m.looks_due(NOW + after, 1);
            due[0].0.claude_session_id.clone()
        };
        let asked = [0, 1, 2, TRY_AGAIN, TRY_AGAIN + 1].map(&mut due);
        assert_eq!(asked, ["0", "1", "2", "0", "1"]);
    }

    #[test]
    fn every_false_close_stands_in_the_pause_also_over_the_file() {
        let mut m = closes(&[NOW - 30 * HOUR, NOW - HOUR]);
        let due = m.looks_due(NOW, 9);
        let (first, second) = (&due[0].0, &due[1].0);
        let (one, twenty) = (Look::AfterOneHour, Look::AfterTwentyHours);
        let unsaved = || vec!["own_unsaved_work"];
        assert_eq!(m.looked(first, one, unsaved(), NOW), ["own_unsaved_work"]);
        // Another one, with a cause of its own.
        assert_eq!(
            m.looked(second, one, vec!["wake_up_pending"], NOW + 1),
            ["wake_up_pending"]
        );
        let false_close = |id: &str, reason: &str, closed_at| FalseClose {
            claude_session_id: id.into(),
            reasons: vec![reason.into()],
            closed_at: Some(closed_at),
        };
        let pause = Pause {
            since: NOW,
            closes: vec![
                false_close("0", "own_unsaved_work", NOW - 30 * HOUR),
                false_close("1", "wake_up_pending", NOW - HOUR),
            ],
            memory_unreadable: false,
        };
        assert_eq!(m.pause, Some(pause));
        // The second look finds more: that is still one close.
        m.looked(second, twenty, vec!["dialog_open"], NOW + 1);
        let named = &m.pause.as_ref().unwrap().closes;
        assert_eq!(named.len(), 2);
        assert_eq!(named[1].reasons, ["wake_up_pending", "dialog_open"]);

        let text = serde_json::to_string(&m).unwrap();
        let mut m: Memory = serde_json::from_str(&text).unwrap();
        assert!(m.pause.take().is_some());
        // The second look finds the same: it is made, and says nothing new.
        let due = m.looks_due(NOW + 2, 9);
        assert_eq!(whose(&due), [("0", twenty)]);
        assert_eq!(m.looked(&due[0].0, twenty, unsaved(), NOW + 2), [""; 0]);
        assert_eq!(m.pause, None);
        // What it finds besides is said, and pauses.
        let more = vec!["own_unsaved_work", "operator_question_open"];
        assert_eq!(
            m.looked(&due[0].0, twenty, more, NOW + 3),
            ["operator_question_open"]
        );
        assert!(m.pause.is_some());
    }

    /// The pause of `m` as a window shows it.
    fn seen(m: &Memory) -> SeenPause {
        let pause = m.pause.as_ref().unwrap();
        let close = |close: &FalseClose| SeenClose {
            claude_session_id: close.claude_session_id.clone(),
            reasons: close.reasons.clone(),
        };
        SeenPause {
            since: pause.since,
            source: pause.by().word().into(),
            closes: pause.closes.iter().map(close).collect(),
        }
    }

    #[test]
    fn a_person_lets_closing_go_on_and_that_is_kept_with_what_they_saw() {
        let mut m = closes(&[NOW - HOUR]);
        let look = m.looks_due(NOW, 1).remove(0);
        m.looked(&look.0, look.1, vec!["wake_up_pending"], NOW);
        let pause = m.pause.clone().unwrap();
        let order = seen(&m);
        assert_eq!(m.let_go_on(&order, NOW + 9), Answer::GoesOn { at: NOW + 9 });
        assert_eq!(m.pause, None);
        let kept = LetGoOn { at: NOW + 9, pause };
        let text = serde_json::to_string(&m).unwrap();
        let mut back: Memory = serde_json::from_str(&text).unwrap();
        assert_eq!(back.let_go_on.as_ref(), Some(&kept));
        // Given twice, or after the hourly job was faster.
        assert_eq!(back.let_go_on(&order, NOW + 10), Answer::NotPaused);
        assert_eq!(back.let_go_on, Some(kept));
    }

    #[test]
    fn an_order_does_not_cover_what_was_found_since_the_person_looked() {
        let mut m = closes(&[NOW - 2 * HOUR, NOW - HOUR]);
        let due = m.looks_due(NOW, 9);
        let find = |m: &mut Memory, n: usize, what| m.looked(&due[n].0, due[n].1, vec![what], NOW);
        find(&mut m, 0, "wake_up_pending");
        let first = seen(&m);
        find(&mut m, 1, "own_unsaved_work");
        // Another close, and then more in one that was shown.
        let both = seen(&m);
        assert_eq!(m.let_go_on(&first, NOW + 1), Answer::Changed);
        find(&mut m, 0, "operator_question_open");
        let before = m.clone();
        assert_eq!(m.let_go_on(&both, NOW + 1), Answer::Changed);
        // A pause like this one that began at another time.
        let other = SeenPause {
            since: NOW - 1,
            ..seen(&m)
        };
        assert_eq!(m.let_go_on(&other, NOW + 1), Answer::Changed);
        assert_eq!(m, before);
        let now = seen(&m);
        assert_eq!(m.let_go_on(&now, NOW + 2), Answer::GoesOn { at: NOW + 2 });
    }

    #[test]
    fn a_pause_without_a_close_is_ended_by_a_person_as_well() {
        let pause = Pause {
            since: NOW,
            memory_unreadable: true,
            ..Pause::default()
        };
        let mut m = Memory {
            pause: Some(pause),
            ..Memory::default()
        };
        let order = seen(&m);
        assert_eq!(order.source, "memory_unreadable");
        assert_eq!(m.let_go_on(&order, NOW + 1), Answer::GoesOn { at: NOW + 1 });
    }

    #[test]
    fn a_pause_of_an_older_build_is_read_and_can_be_ended() {
        let text = r#"{"pause":{"since":7,"closes":[{"claudeSessionId":"s",
            "reasons":["wake_up_pending"]}],"memoryUnreadable":false}}"#;
        let mut m: Memory = serde_json::from_str(text).unwrap();
        assert_eq!(m.let_go_on, None);
        assert_eq!(m.pause.as_ref().unwrap().closes[0].closed_at, None);
        // As the window sends it.
        let sent = r#"{"since":7,"source":"false_close",
            "closes":[{"claudeSessionId":"s","reasons":["wake_up_pending"]}]}"#;
        let sent: SeenPause = serde_json::from_str(sent).unwrap();
        let answer = m.let_go_on(&sent, NOW);
        let said = serde_json::json!({"result": "goes_on", "at": NOW});
        assert_eq!(serde_json::to_value(answer).unwrap(), said);
        assert_eq!(
            serde_json::to_value(Answer::NotPaused).unwrap(),
            serde_json::json!({"result": "not_paused"})
        );
    }
}
