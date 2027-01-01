//! One decision about a finished session: leave it to somebody else, wait, put
//! it on the list, or close its tab (plan
//! `2026-12-23-finished-sessions-close-themselves`, D3).
//!
//! What may hold a finished tab open is what lives in it and would be gone if it
//! closed: something running, something scheduled, something typed. Beside that,
//! the session's own work that exists only on this computer, and for two hours a
//! first CI result still to come. Uncertainty about files protects the files,
//! never the tab; uncertainty about what runs in the tab keeps the tab and lists
//! it. And a session whose user pressed "Hands off" is left alone altogether.
//!
//! [`decide`] is the only place that says whether a finished tab closes. It is
//! pure: the runner reads the facts (`src-tauri/src/session/closing/`) and acts
//! on the answer, and everything else asks the runner (`GET /sessions/closing`).
//!
//! **Which processes a tab has is not a fact here, on purpose.** That test held
//! 721 finished sessions on one computer after a Claude Code release added a
//! helper process, and nothing closed for five days.
//!
//! The parts beside the decision, all pure as well: [`schedule`] (which wake-up
//! or repeating job is still ahead), [`finish`] (the answer to a finish report),
//! [`tell`] (what coord is told, and when) and [`audit`] (whether a close ended
//! something after all).

pub mod audit;
pub mod finish;
#[cfg(test)]
mod measured;
mod reason;
pub mod schedule;
pub mod tell;
#[cfg(test)]
mod tests;

pub use reason::{OffBy, PausedBy, Reason};

/// Milliseconds since the epoch, or a length in milliseconds.
pub type Ms = i64;

pub const SECOND: Ms = 1_000;
pub const MINUTE: Ms = 60 * SECOND;
pub const HOUR: Ms = 60 * MINUTE;

/// How many tabs one pass closes at most.
pub const CLOSES_PER_PASS: usize = 4;
/// How long a tab must have been quiet before it closes.
pub const QUIET: Ms = 10 * MINUTE;
/// The same for a tab a person started in the window or typed in.
pub const QUIET_AFTER_A_PERSON: Ms = HOUR;
/// Something running, typed or unreadable, or a finish taken back, goes on the
/// list after this long. Before, the session waits.
pub const LIST_AFTER: Ms = 2 * HOUR;
/// How long after the finish a pushed head may wait for its first CI result.
pub const FIRST_RESULT_WAIT: Ms = 2 * HOUR;
/// How long after its time a wake-up still counts as ahead.
pub const AFTER_A_WAKE_UP: Ms = 10 * MINUTE;
/// How long the turn that reported the finish may go on after it.
pub const SAME_TURN: Ms = 10 * MINUTE;
/// Two clocks (coord's and this computer's) are taken as equal within this.
pub const CLOCK_BAND: Ms = SECOND;
/// How many times `/exit` may fail before the session goes on the list.
pub const EXIT_TRIES: u32 = 2;
/// How long a session listed for a failed `/exit` waits for the next try.
pub const EXIT_AGAIN: Ms = HOUR;
/// A session that finished longer ago than this and is still open is "left open".
pub const LEFT_OPEN: Ms = 3 * HOUR;
/// From this age on the runner window says so.
pub const OVER_A_DAY: Ms = 24 * HOUR;

/// A fact the runner tried to read. `Unread` is never the same as "no".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read<T> {
    Known(T),
    Unread,
}

/// Everything the decision looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub now: Ms,
    pub finish: Finish,
    /// Row 1.
    pub elsewhere: Option<Elsewhere>,
    /// Row 1 too: its user keeps the session from the product ("Hands off"), so
    /// the tab is not closed and nothing is typed into it. Neither happens while
    /// this is `Unread`.
    pub exempt: Read<bool>,
    /// When the runner's record of the session was made. A resume and a
    /// compaction renew other stamps, and a finish must survive them. The runner
    /// drops the record a day after the session has ended: one that is taken up
    /// again after that begins anew, and its old finish does not count.
    pub opened_at: Option<Ms>,
    /// Coord's row of the session reads `finished`. A finish that coord refused,
    /// or has not heard of yet, closes no tab.
    pub coord_reads_finished: Read<bool>,
    /// A question of this session to the operator is unanswered and no gate
    /// would start a session with the answer. `Unread` when coord could not be
    /// read, or does not say.
    pub question_open: Read<bool>,
    pub first_result: FirstResult,
    pub claude: Claude,
    pub transcript: Read<Transcript>,
    pub prompt: Read<Prompt>,
    pub own_work: OwnWork,
    /// A person started this tab in the window, or typed in it.
    pub person: bool,
    /// The last key that reached the tab, from anyone.
    pub last_input: Option<Ms>,
    /// The last moment the tab had the keyboard in the window in front.
    pub last_in_front: Option<Ms>,
    pub switch: Switch,
    pub exit_failed: Option<ExitFailed>,
}

/// The finish the decision is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// The session reported finished at this time, and that still stands.
    Standing { at: Ms },
    /// Its finish was taken back at this time, and no new one came.
    TakenBack { at: Ms },
}

/// Row 1: somebody else decides about this tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Elsewhere {
    /// The tab mirrors a session on another computer.
    Mirror,
    /// The session is being moved to another account.
    AccountMoving,
    /// The runner itself keeps this session running (a steward, a loop).
    KeptRunning,
    /// The tab now runs another session than the one that finished.
    OtherSession,
}

/// The first CI result of the heads the session had pushed when it finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstResult {
    /// Every one is in, or nothing was pushed.
    Nothing,
    /// At least one is still to come, or could not be read.
    Waiting,
    /// One of those the closer waited for came back red.
    Red,
}

/// Claude Code in this tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claude {
    /// It has left the tab: nothing runs, waits or is typed there any more.
    Gone,
    /// Its own status record says this.
    Says(Status),
    /// It is there and its record cannot be read. The transcript decides then;
    /// otherwise the next release that changes the record stops every close.
    Unread,
    /// The session is another program's. Its tab, its transcript and its prompt
    /// are not looked at: what they show is known of Claude Code only.
    NotItsSession,
}

/// The words of Claude Code's status record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Idle,
    /// A turn is running, or an agent in the background.
    Busy,
    /// A command it started is still running.
    Shell,
    /// It waits for a person: a permission prompt or a question.
    Waiting,
}

/// What the session's transcript shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Transcript {
    /// When its newest turn was opened, by whatever opened it.
    pub last_turn_opened: Option<Ms>,
    /// When it last did anything.
    pub last_work: Option<Ms>,
    /// Its newest turn has ended.
    pub turn_ended: bool,
    /// A command, an agent or a monitor it started has not reported its end.
    pub background_open: bool,
    pub schedule: schedule::Ahead,
}

/// The input line of the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    Clear,
    UnsentText,
    /// A dialog, a menu, or anything else that is not the empty input line.
    Dialog,
}

/// The session's own worktrees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnWork {
    /// It has none, or everything in them is saved elsewhere too.
    Saved,
    /// Files or commits exist only on this computer, positively read.
    OnlyHere,
    /// At least one tree could not be read, and none holds unsaved work.
    Unread,
}

/// Whether this computer closes tabs by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    On,
    /// Everything is judged and logged, nothing closes.
    Shadow,
    Off(OffBy),
    /// Stopped until the cause is recorded.
    Paused(PausedBy),
}

/// The typed `/exit` did not end the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitFailed {
    /// It was typed and Claude Code did not leave. `false`: it was not typed,
    /// because the tab was not ready for it.
    pub stuck: bool,
    pub times: u32,
    /// The time of the first and of the last failure.
    pub first: Ms,
    pub last: Ms,
}

/// What happens with the tab now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Row 1: not decided here. The tab is left alone.
    Elsewhere,
    /// No finish stands. The session is at work, or waits for the operator.
    NotFinished,
    /// It ends by itself, or is looked at again.
    Wait,
    /// The list of finished sessions that are held open. A listed session is
    /// judged again on every pass and closes as soon as nothing holds it.
    List,
    Close,
}

/// Why a finish does not stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// It is older than the session, so an earlier session wrote it.
    OlderThanTheSession,
    TurnAfterIt,
    KeptWorking,
    QuestionOpen,
    RedResult,
}

impl Why {
    /// What coord's row reads from then on.
    pub fn status(self) -> &'static str {
        match self {
            Why::QuestionOpen => "waiting_human",
            _ => "working",
        }
    }
}

/// The answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub step: Step,
    /// The row of D3 that decided, 1 to 9.
    pub row: u8,
    /// What holds the tab. `None` when nothing does: it closes, or only its
    /// quiet time is left.
    pub reason: Option<Reason>,
    /// Every row that matches, the deciding one first, so that a person who
    /// closes the tab anyway sees all that would end.
    pub reasons: Vec<Reason>,
    /// Since when `reason` has held without a break.
    pub since: Option<Ms>,
    /// When it closes if nothing changes. `None` when that is not known.
    pub closes_at: Option<Ms>,
    /// The finish does not stand: write this back.
    pub take_back: Option<Why>,
    /// To be handed in again on the next pass.
    pub holds: Holds,
}

impl Decision {
    fn plain(step: Step, row: u8) -> Self {
        Decision {
            step,
            row,
            reason: None,
            reasons: Vec::new(),
            since: None,
            closes_at: None,
            take_back: None,
            holds: Holds::default(),
        }
    }

    /// `row_1` to `row_9`, as coord is told.
    pub fn rule(&self) -> String {
        format!("row_{}", self.row)
    }
}

/// Since when each reason has held without a break. Belongs to one finish: a
/// new finish starts with an empty one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Holds(Vec<(Reason, Ms)>);

impl Holds {
    /// From what was stored with the session.
    pub fn of(entries: impl IntoIterator<Item = (Reason, Ms)>) -> Self {
        Holds(entries.into_iter().collect())
    }

    pub fn since(&self, reason: Reason) -> Option<Ms> {
        self.0.iter().find(|(r, _)| *r == reason).map(|(_, at)| *at)
    }

    pub fn entries(&self) -> &[(Reason, Ms)] {
        &self.0
    }
}

/// The rows that match, in their order.
struct Rows<'a> {
    now: Ms,
    before: &'a Holds,
    hits: Vec<Hit>,
    /// Is still so, but holds the tab no longer. Kept with the others, or it
    /// would count as new on the next pass and hold the tab all over again.
    over: Vec<(Reason, Ms)>,
}

struct Hit {
    row: u8,
    step: Step,
    reason: Option<Reason>,
    since: Option<Ms>,
    closes_at: Option<Ms>,
}

impl Rows<'_> {
    fn since(&self, reason: Reason) -> Ms {
        self.before.since(reason).unwrap_or(self.now)
    }

    fn hit(&mut self, row: u8, step: Step, reason: Reason, closes_at: Option<Ms>) {
        let since = Some(self.since(reason));
        self.hits.push(Hit {
            row,
            step,
            reason: Some(reason),
            since,
            closes_at,
        });
    }

    /// Wait, and after two hours the list.
    fn wait_then_list(&mut self, row: u8, reason: Reason) {
        let step = if self.now - self.since(reason) >= LIST_AFTER {
            Step::List
        } else {
            Step::Wait
        };
        self.hit(row, step, reason, None);
    }

    fn answer(self) -> Decision {
        let mut holds: Vec<(Reason, Ms)> = Vec::new();
        for (reason, since) in self.hits.iter().filter_map(|h| h.reason.zip(h.since)) {
            if !holds.iter().any(|(r, _)| *r == reason) {
                holds.push((reason, since));
            }
        }
        // It closes when the last thing that ends by itself has ended, and
        // never while something is in the way that does not.
        let closes_at = self
            .hits
            .iter()
            .map(|h| h.closes_at)
            .try_fold(self.now, |latest, at| at.map(|at| latest.max(at)));
        let reasons = holds.iter().map(|(r, _)| *r).collect();
        holds.extend(self.over);
        let Some(first) = self.hits.first() else {
            return Decision {
                closes_at: Some(self.now),
                holds: Holds(holds),
                ..Decision::plain(Step::Close, 9)
            };
        };
        Decision {
            step: first.step,
            row: first.row,
            reason: first.reason,
            reasons,
            since: first.since,
            closes_at,
            take_back: None,
            holds: Holds(holds),
        }
    }
}

/// The one decision about a finished session. The first row that matches
/// decides.
pub fn decide(f: &Facts, before: &Holds) -> Decision {
    if f.elsewhere.is_some() {
        // Often only for a moment. What held the tab before goes on counting.
        return Decision {
            holds: before.clone(),
            ..Decision::plain(Step::Elsewhere, 1)
        };
    }
    let at = match f.finish {
        Finish::TakenBack { at } => return after_taking_back(f, at),
        Finish::Standing { at } => at,
    };
    if let Some(why) = does_not_stand(f, at) {
        return Decision {
            take_back: Some(why),
            ..Decision::plain(Step::NotFinished, 2)
        };
    }

    let mut rows = Rows {
        now: f.now,
        before,
        hits: Vec::new(),
        over: Vec::new(),
    };
    // Row 1, its user's part. It comes after the look at the finish on purpose:
    // a finish that was followed by more work is none, whoever decides about
    // the tab.
    match f.exempt {
        Read::Known(false) => {}
        Read::Known(true) => {
            rows.hit(1, Step::Elsewhere, Reason::Exempt, None);
            return rows.answer();
        }
        Read::Unread => rows.wait_then_list(1, Reason::ExemptionUnread),
    }
    // Row 2, the part that could not be read: whether the finish stands is not
    // known, so the tab stays.
    if f.question_open == Read::Unread || f.coord_reads_finished == Read::Unread {
        rows.wait_then_list(2, Reason::CoordUnreadable);
    }
    if f.coord_reads_finished == Read::Known(false) {
        rows.wait_then_list(2, Reason::CoordNotFinished);
    }
    if f.transcript == Read::Unread && f.claude != Claude::NotItsSession {
        rows.wait_then_list(2, Reason::ActivityUnreadable);
    }
    if f.claude == Claude::NotItsSession {
        rows.hit(3, Step::List, Reason::NotClaudeCode, None);
    } else if f.claude != Claude::Gone {
        row_3_running(f, &mut rows);
        match f.prompt {
            Read::Known(Prompt::Clear) => {}
            Read::Known(Prompt::UnsentText) => rows.wait_then_list(4, Reason::UnsentText),
            Read::Known(Prompt::Dialog) => rows.wait_then_list(4, Reason::DialogOpen),
            Read::Unread => rows.wait_then_list(4, Reason::ActivityUnreadable),
        }
        if let Read::Known(t) = f.transcript {
            if t.schedule.repeating {
                rows.hit(5, Step::List, Reason::RepeatingSchedule, None);
            } else if t.schedule.wakes(f.now) {
                rows.hit(5, Step::Wait, Reason::WakeUpPending, None);
            }
        }
    }
    if f.first_result == FirstResult::Waiting && f.now < at + FIRST_RESULT_WAIT {
        let closes_at = Some(at + FIRST_RESULT_WAIT);
        rows.hit(6, Step::Wait, Reason::FirstCiResult, closes_at);
    }
    match f.own_work {
        OwnWork::Saved => {}
        OwnWork::OnlyHere => rows.hit(7, Step::List, Reason::OwnUnsavedWork, None),
        OwnWork::Unread => {
            let since = rows.since(Reason::OwnWorkUnread);
            let until = since + LIST_AFTER;
            if f.now < until {
                rows.hit(7, Step::Wait, Reason::OwnWorkUnread, Some(until));
            } else {
                rows.over.push((Reason::OwnWorkUnread, since));
            }
        }
    }
    row_8_quiet(f, at, &mut rows);
    if rows.hits.is_empty() {
        row_9_close(f, &mut rows);
    }
    rows.answer()
}

/// Row 2: does the finish stand? `Some` says why it does not. Only what was
/// positively read takes a finish back.
fn does_not_stand(f: &Facts, at: Ms) -> Option<Why> {
    if f.question_open == Read::Known(true) {
        return Some(Why::QuestionOpen);
    }
    if f.opened_at.is_some_and(|opened| at + CLOCK_BAND < opened) {
        return Some(Why::OlderThanTheSession);
    }
    if let Read::Known(t) = f.transcript {
        if t.last_turn_opened
            .is_some_and(|opened| opened > at + CLOCK_BAND)
        {
            return Some(Why::TurnAfterIt);
        }
        if t.last_work.is_some_and(|work| work > at + SAME_TURN) {
            return Some(Why::KeptWorking);
        }
    }
    if f.first_result == FirstResult::Red && f.now < at + FIRST_RESULT_WAIT {
        return Some(Why::RedResult);
    }
    None
}

/// The finish was taken back earlier. The session is at work again, or waits
/// for the operator. Quiet for two hours without a new finish: on the list,
/// because otherwise it would drop out of every count. A command left running
/// and an open dialog do not keep it off the list, exactly as in rows 3 and 4.
/// Its user's "Hands off" does.
fn after_taking_back(f: &Facts, at: Ms) -> Decision {
    let waits_for_the_operator = f.question_open == Read::Known(true);
    let in_a_turn = f.claude == Claude::Says(Status::Busy);
    let left_alone = f.exempt == Read::Known(true);
    let quiet_since = quiet_since(f, at);
    let quiet = f.now - quiet_since >= LIST_AFTER;
    if waits_for_the_operator || in_a_turn || left_alone || !quiet {
        return Decision::plain(Step::NotFinished, 2);
    }
    let reason = Reason::FinishTakenBack;
    Decision {
        reason: Some(reason),
        reasons: vec![reason],
        since: Some(quiet_since),
        holds: Holds(vec![(reason, quiet_since)]),
        ..Decision::plain(Step::List, 2)
    }
}

/// May the runner type a sentence into the tab, that the finish was taken back?
/// Never when its user keeps the session from the product, and only at the empty
/// prompt of a session that has stopped and waits for nothing. A person who used
/// the tab has it to themselves for an hour, as in row 8.
pub fn may_be_told(f: &Facts) -> bool {
    let (Finish::TakenBack { at }, Read::Known(t)) = (f.finish, f.transcript) else {
        return false;
    };
    let quiet = if f.person {
        QUIET_AFTER_A_PERSON
    } else {
        MINUTE
    };
    let goes_on = !t.turn_ended
        || t.background_open
        || t.schedule.repeating
        || t.schedule.wakes(f.now)
        || f.now - quiet_since(f, at) < quiet;
    f.elsewhere.is_none()
        && f.exempt == Read::Known(false)
        && !goes_on
        && f.claude == Claude::Says(Status::Idle)
        && f.prompt == Read::Known(Prompt::Clear)
        && f.question_open == Read::Known(false)
        && f.switch == Switch::On
}

/// Row 3: does something run? Claude Code's record says so; when it cannot be
/// read, the transcript does.
fn row_3_running(f: &Facts, rows: &mut Rows<'_>) {
    match (f.claude, f.transcript) {
        (Claude::Gone | Claude::NotItsSession | Claude::Says(Status::Idle), _) => {}
        (Claude::Says(Status::Busy | Status::Shell), _) => {
            rows.wait_then_list(3, Reason::BackgroundWork);
        }
        (Claude::Says(Status::Waiting), _) => rows.wait_then_list(3, Reason::DialogOpen),
        (Claude::Unread, Read::Known(t)) => {
            if !t.turn_ended || t.background_open {
                rows.wait_then_list(3, Reason::BackgroundWork);
            }
        }
        (Claude::Unread, Read::Unread) => rows.wait_then_list(3, Reason::ActivityUnreadable),
    }
}

/// Row 8: quiet for ten minutes, or an hour when a person used the tab.
fn row_8_quiet(f: &Facts, at: Ms, rows: &mut Rows<'_>) {
    let quiet_since = quiet_since(f, at);
    let (long, reason) = if f.person {
        (QUIET_AFTER_A_PERSON, Some(Reason::PersonPresent))
    } else {
        (QUIET, None)
    };
    let until = quiet_since + long;
    if f.now < until {
        rows.hits.push(Hit {
            row: 8,
            step: Step::Wait,
            reason,
            since: reason.map(|_| quiet_since),
            closes_at: Some(until),
        });
    }
}

/// Row 9: nothing holds the tab. What is left is whether this computer closes
/// tabs, and whether `/exit` works here.
fn row_9_close(f: &Facts, rows: &mut Rows<'_>) {
    match f.switch {
        Switch::On => {}
        Switch::Shadow => rows.hit(9, Step::List, Reason::ClosingOff(OffBy::Setting), None),
        Switch::Off(by) => rows.hit(9, Step::List, Reason::ClosingOff(by), None),
        Switch::Paused(by) => rows.hit(9, Step::List, Reason::ClosingPaused(by), None),
    }
    if let Some(failed) = f.exit_failed {
        if failed.times >= EXIT_TRIES && f.now < failed.last + EXIT_AGAIN {
            let reason = if failed.stuck {
                Reason::ExitStuck
            } else {
                Reason::ExitRefused
            };
            // Counted from the first failure: the tries in between are passes in
            // which nothing holds the tab.
            rows.hits.push(Hit {
                row: 9,
                step: Step::List,
                reason: Some(reason),
                since: Some(failed.first),
                closes_at: None,
            });
        }
    }
}

/// Since when nobody has been at this tab: no turn, no key, no keyboard in it.
/// At the earliest since `at`, the finish or its end.
fn quiet_since(f: &Facts, at: Ms) -> Ms {
    let (opened, work) = match f.transcript {
        Read::Known(t) => (t.last_turn_opened, t.last_work),
        Read::Unread => (None, None),
    };
    [opened, work, f.last_input, f.last_in_front]
        .into_iter()
        .flatten()
        .fold(at, Ms::max)
}
