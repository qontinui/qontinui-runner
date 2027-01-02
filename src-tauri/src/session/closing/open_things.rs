//! What is still open when a session reports finished (D2): an entry for each
//! thing, with what the session can do about it, and the two answers it can get
//! instead of being finished.

use std::path::PathBuf;

use serde::{Serialize, Serializer};
use session_lifecycle::closing::finish::{Kind, Open};
use session_lifecycle::closing::{Ms, Read};

use super::activity::{self, Activity};
use super::ci::{Owed, PullRequest};
use super::gates::Gates;
use super::trees::{Edited, Elsewhere, Own};

/// How many names one line of an answer lists.
const NAMES: usize = 6;

/// One thing that is open, or that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Thing {
    #[serde(serialize_with = "word_of")]
    kind: Kind,
    state: State,
    /// Tells two of the same kind apart.
    #[serde(skip)]
    which: String,
    what: String,
    #[serde(rename = "do", skip_serializing_if = "Option::is_none")]
    to_do: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tree: Option<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    commits: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pull_request: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    question_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Open,
    /// Never refuses.
    Unread,
}

fn word_of<S: Serializer>(kind: &Kind, to: S) -> Result<S::Ok, S::Error> {
    to.serialize_str(kind.word())
}

/// Everything that was read for one report.
pub(super) struct Readings<'a> {
    pub now: Ms,
    pub activity: Result<&'a Activity, &'a str>,
    pub own: &'a Own,
    pub elsewhere: &'a Edited,
    pub pull_requests: Result<&'a [PullRequest], &'a str>,
    pub gates: Result<&'a Gates, &'a str>,
    /// The open question to the operator, by its id.
    pub question: Read<Option<&'a str>>,
    /// How many messages wait for the session, and the id of the oldest.
    pub messages: Read<Option<(u64, &'a str)>>,
}

impl Thing {
    pub(super) fn open(kind: Kind, which: &str, what: String, to_do: &'static str) -> Self {
        Thing {
            kind,
            state: State::Open,
            which: which.to_string(),
            what,
            to_do: Some(to_do),
            tree: None,
            files: Vec::new(),
            commits: Vec::new(),
            pull_request: None,
            question_id: None,
        }
    }

    fn unread(kind: Kind, what: String) -> Self {
        Thing {
            state: State::Unread,
            to_do: None,
            ..Self::open(kind, "", what, "")
        }
    }

    /// The thing, with the names that belong to it.
    fn in_words(&self) -> String {
        let commits = self
            .commits
            .iter()
            .map(|sha| sha.chars().take(10).collect());
        let names: Vec<String> = commits.chain(self.files.iter().cloned()).collect();
        let more = match names.len().saturating_sub(NAMES) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        let first = names.iter().take(NAMES).cloned().collect::<Vec<_>>();
        match names.is_empty() {
            true => self.what.clone(),
            false => format!("{} ({}{more})", self.what, first.join(", ")),
        }
    }
}

/// Everything of D2's table that is open now, and everything of it that could
/// not be read.
pub(super) fn of(r: &Readings<'_>) -> Vec<Thing> {
    let mut things = Vec::new();
    match r.activity {
        Ok(activity) => {
            still_running(activity, &mut things);
            still_armed(activity, r.now, &mut things);
        }
        Err(why) => things.push(Thing::unread(
            Kind::BackgroundWork,
            format!("what it left running or armed: {why}"),
        )),
    }
    for tree in &r.own.only_here {
        let which = tree.path.to_string_lossy();
        things.push(Thing {
            tree: Some(tree.path.clone()),
            files: tree.files.clone(),
            commits: tree.commits.clone(),
            ..Thing::open(
                Kind::OwnUnsavedWork,
                &which,
                tree.in_words(),
                "Commit and push it, on a branch of its own if it is not meant to land, or remove \
                 what you do not need.",
            )
        });
    }
    let unread = r.own.unread.iter();
    things.extend(unread.map(|why| Thing::unread(Kind::OwnUnsavedWork, why.clone())));
    things.extend(r.elsewhere.still_modified.iter().map(still_modified));
    if let Some(why) = r.elsewhere.unread.first() {
        things.push(Thing::unread(
            Kind::SharedCheckoutEdits,
            format!("the files it edited in shared checkouts: {why}"),
        ));
    }
    match r.pull_requests {
        Ok(all) => {
            for one in all.iter().filter(|p| p.open) {
                still_owed(one, &mut things);
            }
        }
        Err(why) => things.push(Thing::unread(
            Kind::PullRequest,
            format!("its pull requests: {why}"),
        )),
    }
    match r.gates {
        Ok(gates) => unwatched(gates, &mut things),
        Err(why) => things.push(Thing::unread(
            Kind::UnwatchedGate,
            format!("its gates: {why}"),
        )),
    }
    match r.question {
        Read::Known(None) => {}
        Read::Known(Some(id)) => things.push(Thing {
            question_id: Some(id.to_string()),
            ..Thing::open(
                Kind::OperatorQuestion,
                id,
                format!("your question {id} to the operator has no answer, and no gate carries it"),
                "Register a gate on the answer (predicate question_answered) whose follow-up does \
                 the rest, or withdraw the question (coord_withdraw_agent_question).",
            )
        }),
        Read::Unread => things.push(Thing::unread(
            Kind::OperatorQuestion,
            "whether a question of its own to the operator is open".into(),
        )),
    }
    match r.messages {
        Read::Known(None) => {}
        Read::Known(Some((count, oldest))) => things.push(Thing::open(
            Kind::WaitingMessages,
            oldest,
            match count {
                1 => "a message to you is waiting".to_string(),
                n => format!("{n} messages to you are waiting"),
            },
            "Read and acknowledge them (coord_inbox, coord_ack_message).",
        )),
        Read::Unread => things.push(Thing::unread(
            Kind::WaitingMessages,
            "whether messages wait for it".into(),
        )),
    }
    things
}

fn still_running(activity: &Activity, things: &mut Vec<Thing>) {
    for call in &activity.agents_in_turn {
        things.push(Thing::open(
            Kind::BackgroundWork,
            &call.id,
            named("an agent of this session is still running", &call.what),
            "Wait for its result. If you are that agent, do not report: this session is your \
             parent's.",
        ));
    }
    for one in &activity.running {
        let what = match one.kind {
            activity::Kind::Command => "a background command is still running",
            activity::Kind::Monitor => "a monitor is still running",
            activity::Kind::Agent => "an agent is still running in the background",
        };
        things.push(Thing::open(
            Kind::BackgroundWork,
            &one.id,
            named(what, &one.what),
            "Stop it (TaskStop), or wait for it.",
        ));
    }
    let unread = activity.unread.iter();
    things.extend(unread.map(|why| Thing::unread(Kind::BackgroundWork, why.clone())));
}

fn still_armed(activity: &Activity, now: Ms, things: &mut Vec<Thing>) {
    let ahead = activity.transcript.schedule;
    // One whose time has come has opened this very turn.
    if let Some(due) = ahead.wake_up.filter(|due| *due > now) {
        let at = chrono::DateTime::from_timestamp_millis(due).unwrap_or_default();
        let at = at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M");
        things.push(Thing::open(
            Kind::WakeUp,
            &due.to_string(),
            format!("you have a wake-up at {at}"),
            "Cancel it (ScheduleWakeup with stop: true, or CronDelete), or report finished after it.",
        ));
    }
    if ahead.repeating {
        things.push(Thing::open(
            Kind::RepeatingSchedule,
            "",
            "you have a repeating job".into(),
            "Delete it (CronDelete).",
        ));
    }
}

fn still_modified(checkout: &Elsewhere) -> Thing {
    let files = match checkout.files.len() {
        1 => "a file you or an agent of yours edited is still modified in".to_string(),
        n => format!("{n} files you or an agent of yours edited are still modified in"),
    };
    Thing {
        tree: Some(checkout.root.clone()),
        files: checkout.files.clone(),
        ..Thing::open(
            Kind::SharedCheckoutEdits,
            &checkout.root.to_string_lossy(),
            format!("{files} the shared checkout {}", checkout.root.display()),
            "Save your changes on a branch of your own, or undo them there.",
        )
    }
}

fn unwatched(gates: &Gates, things: &mut Vec<Thing>) {
    for one in &gates.unwatched {
        let what = format!("nobody watches your gate {}", one.gate);
        things.push(Thing::open(
            Kind::UnwatchedGate,
            &one.gate,
            named(&what, &one.why),
            "Withdraw it (coord_withdraw_gate), or register it again so that its follow-up runs. \
             Coord takes no finish before that.",
        ));
    }
    if gates.partly {
        let why = "coord could not read all of its gates".into();
        things.push(Thing::unread(Kind::UnwatchedGate, why));
    }
}

fn still_owed(one: &PullRequest, things: &mut Vec<Thing>) {
    for owed in &one.owed {
        let named = |what: &str| format!("{} {what}", one.name);
        let (what, to_do) = match owed {
            Owed::Repair => (
                super::ci::failed(one),
                "Repair it, or register a gate that carries the repair. If it failed without your \
                 doing (a job that never started, or a failure that is on the default branch too), \
                 nothing is to be repaired: report finished again and say so.",
            ),
            Owed::Rebase => (named("is in conflict with its base"), "Resolve that."),
            Owed::Gate => (
                named("has no gate on its landing"),
                "Register one (predicate pr_merged) whose follow-up does what is left to do then.",
            ),
        };
        things.push(Thing {
            pull_request: Some(one.name.clone()),
            ..Thing::open(
                Kind::PullRequest,
                &what,
                format!("your pull request {what}"),
                to_do,
            )
        });
    }
    if !one.known {
        things.push(Thing {
            pull_request: Some(one.name.clone()),
            ..Thing::unread(
                Kind::PullRequest,
                format!("coord's picture of {} is old or incomplete", one.name),
            )
        });
    }
}

fn named(what: &str, name: &str) -> String {
    match name {
        "" => what.to_string(),
        name => format!("{what}: {name}"),
    }
}

/// What was positively read as open.
pub(super) fn positively_open(things: &[Thing]) -> Vec<Open> {
    let open = things.iter().filter(|t| t.state == State::Open);
    open.map(|t| Open {
        kind: t.kind,
        which: t.which.clone(),
    })
    .collect()
}

/// What is kept with a finish that was taken all the same.
pub(super) fn to_keep(things: &[Thing]) -> Vec<String> {
    let words = things.iter().map(|t| match t.state {
        State::Open => t.in_words(),
        State::Unread => format!("not read: {}", t.what),
    });
    words.collect()
}

/// The answer to a report that is refused. `kept`: it is acted on when the turn
/// ends without another one.
pub(super) fn refusal(things: &[Thing], kept: bool) -> String {
    let asks = things
        .iter()
        .any(|t| t.kind == Kind::OperatorQuestion && t.state == State::Open);
    let end = match (kept, asks) {
        (true, false) => {
            "Do this now, then report finished again. If you cannot, say in your last message what \
             is left: when your turn ends without another report, the runner takes this one and \
             notes what is still open."
        }
        (true, true) => {
            "Do this now, then report finished again. When your turn ends without another report, \
             the runner records you as waiting for the operator, because of your question, and \
             not as finished."
        }
        (false, _) => "Report finished again when that is done.",
    };
    format!(
        "refused:finish_work_open: something of this session is still open, so it is not finished \
         yet.\n{}{end} Nothing else this report said was recorded either: say it again with the \
         next one. Files that shell commands wrote in a shared checkout are not seen here.",
        lines(things)
    )
}

/// The answer to a report of a session that waits for the operator, when coord
/// could not be told so.
pub(super) fn waiting_unrecorded(things: &[Thing]) -> String {
    format!(
        "refused:waiting_human_not_recorded: this session is not finished: only it could act on \
         the answer to its question to the operator. Coord could not be told that it waits, so \
         its status there is as before.\n{}Then report finished again.",
        lines(things)
    )
}

/// The same, when coord knows.
pub(super) fn waiting(things: &[Thing]) -> String {
    format!(
        "recorded:waiting_human: this session is recorded as waiting for the operator, not as \
         finished: only it could act on the answer to its question.\n{}Then report finished \
         again.",
        lines(things)
    )
}

fn lines(things: &[Thing]) -> String {
    let mut text = String::new();
    for thing in things {
        if let Some(to_do) = thing.to_do {
            text += &format!("- {}. {to_do}\n", capital(&thing.in_words()));
        }
    }
    let unread = things.iter().filter(|t| t.state == State::Unread);
    let unread: Vec<&str> = unread.map(|t| t.what.as_str()).collect();
    if !unread.is_empty() {
        text += &format!("Not read, so not counted: {}.\n", unread.join("; "));
    }
    text
}

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().into_iter().flat_map(char::to_uppercase);
    first.chain(chars).collect()
}

#[cfg(test)]
#[path = "open_things_tests.rs"]
mod tests;
