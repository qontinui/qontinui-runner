//! The finished sessions that are still open, for people and commands to read
//! (`GET /sessions/closing`). Nobody has to work out for himself why a finished
//! tab is still there.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;
use session_lifecycle::closing::{
    Decision, Ms, OffBy, Read, Reason, Step, Switch, LEFT_OPEN, OVER_A_DAY,
};
use uuid::Uuid;

use super::memory::{FalseClose, Kept, LetGoOn, Pause, Subject};
use super::on_request::custody;
use super::trees::Tree;
use crate::session::closed_sessions::{ClosedSession, ClosedSessions};
use crate::terminal::layout::RegisteredPage;

/// What stands behind the facts of one look.
#[derive(Debug, Clone, Default)]
pub(super) struct Details {
    /// What still runs, each in the words of its call.
    pub running: Vec<String>,
    pub wake_up: Option<Ms>,
    /// The session's own trees.
    pub trees: Vec<PathBuf>,
    /// Those of them with work that is nowhere else.
    pub only_here: Vec<Tree>,
    /// The pull requests whose first CI result is awaited.
    pub waits_for: Vec<String>,
    /// The open question to the operator, by its id at coord.
    pub question: Option<String>,
    /// What could not be read, and why.
    pub unread: Vec<String>,
}

/// One finished session that is still open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Row {
    pub terminal_id: String,
    pub claude_session_id: String,
    pub coord_session_id: Option<Uuid>,
    pub name: Option<String>,
    pub account: Option<String>,
    /// The page's id.
    pub page: String,
    /// What the window calls the page. `None` until it has said so.
    pub page_name: Option<String>,
    /// Of a finish that was taken back: when that was.
    pub finished_at: Ms,
    /// `wait`, `list`, `close` or `elsewhere`.
    pub decision: &'static str,
    /// The row of the rule that decided.
    pub row: u8,
    pub reason: Option<&'static str>,
    pub reasons: Vec<&'static str>,
    pub since: Option<Ms>,
    pub closes_at: Option<Ms>,
    pub detail: Option<String>,
    /// What was open, or could not be read, when it reported finished.
    pub open_at_finish: Vec<String>,
    /// `clean`, `dirty` or `unknown`: its own worktrees, for `windDown.custody`.
    /// Not served here, where `reasons` names them. `None` when the tab is left
    /// alone.
    #[serde(skip)]
    pub custody: Option<&'static str>,
}

/// Whose tab a [`Row`] is about.
#[derive(Debug, Clone, Default)]
pub(super) struct Whose {
    pub terminal_id: String,
    pub claude_session_id: String,
    pub coord: Option<Subject>,
    pub name: Option<String>,
    pub account: Option<String>,
    pub page: String,
}

/// The decision about a tab that is not the closer's to close.
const ELSEWHERE: &str = "elsewhere";

impl Row {
    /// `None` for a session that is at work again: it is on no list.
    pub(super) fn of(
        whose: Whose,
        kept: &Kept,
        decision: &Decision,
        details: &Details,
    ) -> Option<Self> {
        let word = match decision.step {
            Step::NotFinished => return None,
            Step::Elsewhere => ELSEWHERE,
            Step::Wait => "wait",
            Step::List => "list",
            Step::Close => "close",
        };
        Some(Row {
            terminal_id: whose.terminal_id,
            claude_session_id: whose.claude_session_id,
            coord_session_id: whose.coord.map(|coord| coord.session_id),
            name: whose.name,
            account: whose.account,
            page: whose.page,
            page_name: None,
            finished_at: kept.finish.or(kept.taken_back)?,
            decision: word,
            row: decision.row,
            reason: decision.reason.map(Reason::word),
            reasons: decision.reasons.iter().map(|r| r.word()).collect(),
            since: decision.since,
            closes_at: decision.closes_at,
            detail: detail(&decision.reasons, details),
            open_at_finish: kept.open_at_finish.clone(),
            custody: custody(decision),
        })
    }

    /// Pages are renamed at any time, so the name is looked up when the row is
    /// shown.
    pub(super) fn name_page(&mut self, pages: &[RegisteredPage]) {
        let page = pages.iter().find(|page| page.page_id == self.page);
        self.page_name = page.and_then(|page| page.label.clone());
    }

    /// Does it say something else than `before` did? Times and texts aside.
    pub fn says_other_than(&self, before: &Self) -> bool {
        (self.decision, &self.reasons) != (before.decision, &before.reasons)
    }
}

/// In plain words what the reasons are about, where more can be said than the
/// reason itself says.
fn detail(reasons: &[Reason], d: &Details) -> Option<String> {
    let mut said: Vec<String> = Vec::new();
    for reason in reasons {
        match reason {
            Reason::BackgroundWork if !d.running.is_empty() => {
                said.push(format!("still running: {}", d.running.join(", ")));
            }
            Reason::WakeUpPending => said.extend(d.wake_up.map(|at| {
                let at = chrono::DateTime::from_timestamp_millis(at).unwrap_or_default();
                let at = at.with_timezone(&chrono::Local);
                format!("its next wake-up is due at {}", at.format("%Y-%m-%d %H:%M"))
            })),
            Reason::FirstCiResult if !d.waits_for.is_empty() => {
                said.push(format!(
                    "no first CI result yet: {}",
                    d.waits_for.join(", ")
                ));
            }
            Reason::OwnUnsavedWork => said.extend(d.only_here.iter().map(Tree::in_words)),
            Reason::OwnWorkUnread | Reason::CoordUnreadable | Reason::ActivityUnreadable => {
                for what in &d.unread {
                    let what = format!("could not be read: {what}");
                    if !said.contains(&what) {
                        said.push(what);
                    }
                }
            }
            _ => {}
        }
    }
    (!said.is_empty()).then(|| said.join("; "))
}

/// How many finished sessions are still open, by age. Without those the runner
/// leaves alone and those their users keep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Counts {
    pub finished_open: usize,
    pub over_three_hours: usize,
    pub over_a_day: usize,
}

impl Counts {
    /// `finished`: the Claude session id of each, and from when it finished.
    /// `rows`: the last pass, by the same id. Whom it left alone, because another
    /// session runs in the tab or it is being moved, does not count.
    pub fn of<'a>(
        finished: impl IntoIterator<Item = (&'a str, Ms)>,
        rows: &BTreeMap<String, Row>,
        now: Ms,
    ) -> Self {
        let mut counts = Counts::default();
        for (id, at) in finished {
            if rows.get(id).is_some_and(|row| row.decision == ELSEWHERE) {
                continue;
            }
            counts.finished_open += 1;
            counts.over_three_hours += usize::from(now - at >= LEFT_OPEN);
            counts.over_a_day += usize::from(now - at >= OVER_A_DAY);
        }
        counts
    }
}

/// Whether this computer closes finished tabs by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Closing {
    /// `on`, `shadow`, `off` or `paused`.
    pub state: &'static str,
    /// What switched it off, or paused it. `None` when it is on.
    pub source: Option<&'static str>,
    pub since: Option<Ms>,
    /// The close that paused it. `None` when only `memory_unreadable` is why.
    pub paused_by: Option<FalseClose>,
    /// Every close that ended something since then, that one first. All of them
    /// are to be looked into before the pause is lifted.
    pub false_closes: Vec<NamedClose>,
    /// The list of closed sessions could not be read, so `false_closes` does not say
    /// how to open those sessions again.
    pub closed_list_unread: bool,
    /// The last time a person let closing go on, and the pause that ended.
    pub let_go_on: Option<LetGoOn>,
}

/// A close that ended something, with what a person needs to open its session again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NamedClose {
    pub claude_session_id: String,
    pub reasons: Vec<String>,
    pub closed_at: Option<Ms>,
    /// Its line in the list of closed sessions. `None`: it is not there any more.
    pub closed_session: Option<ClosedSession>,
}

impl NamedClose {
    fn of(close: &FalseClose, closed: Option<&ClosedSessions>, now: Ms) -> Self {
        let line = closed.and_then(|closed| closed.line(&close.claude_session_id, now));
        NamedClose {
            claude_session_id: close.claude_session_id.clone(),
            reasons: close.reasons.clone(),
            closed_at: close.closed_at.or(line.map(|line| line.closed_at)),
            closed_session: line.cloned(),
        }
    }
}

impl Closing {
    /// `closed`: the list of closed sessions, `None` when it was not or could not be
    /// read.
    pub fn of(
        switch: Switch,
        pause: Option<&Pause>,
        let_go_on: Option<&LetGoOn>,
        closed: Option<&ClosedSessions>,
        now: Ms,
    ) -> Self {
        let (state, source) = match switch {
            Switch::On => ("on", None),
            Switch::Shadow => ("shadow", Some("setting")),
            Switch::Off(OffBy::Setting) => ("off", Some("setting")),
            Switch::Off(OffBy::MachineSwitch) => ("off", Some("machine_switch")),
            Switch::Off(OffBy::SettingsUnreadable) => ("off", Some("settings_unreadable")),
            Switch::Paused(by) => ("paused", Some(by.word())),
        };
        let pause = pause.filter(|_| matches!(switch, Switch::Paused(_)));
        Closing {
            state,
            source,
            since: pause.map(|p| p.since),
            paused_by: pause.and_then(|p| p.closes.first().cloned()),
            false_closes: pause
                .into_iter()
                .flat_map(|p| &p.closes)
                .map(|close| NamedClose::of(close, closed, now))
                .collect(),
            closed_list_unread: pause.is_some() && closed.is_none(),
            let_go_on: let_go_on.cloned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Computer {
    pub device_id: Option<String>,
    pub hostname: Option<String>,
    pub build_id: &'static str,
}

/// The whole answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Overview {
    pub computer: Computer,
    pub read_at: Ms,
    /// When the last pass ended. `None`: none did since the runner started.
    pub pass_at: Option<Ms>,
    pub closing: Closing,
    /// `None`: coord was not asked yet.
    pub coord_readable: Option<bool>,
    /// From the records and the open tabs, so they are right when no pass runs.
    pub counts: Counts,
    /// From the last pass, the oldest finish first.
    pub sessions: Vec<Row>,
    /// The sessions their users keep, finished or not. A session that has not
    /// finished has no row in `sessions` that could say it.
    pub hands_off: Vec<HandsOff>,
}

/// A tab whose user said "Hands off", or may have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HandsOff {
    pub terminal_id: String,
    pub claude_session_id: String,
    /// `false`: whether its user said so could not be read.
    pub known: bool,
}

impl HandsOff {
    /// `None` for a session its user leaves to the product.
    pub(super) fn of(terminal_id: &str, claude_session_id: &str, kept: Read<bool>) -> Option<Self> {
        let known = match kept {
            Read::Known(false) => return None,
            Read::Known(true) => true,
            Read::Unread => false,
        };
        Some(HandsOff {
            terminal_id: terminal_id.to_string(),
            claude_session_id: claude_session_id.to_string(),
            known,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use session_lifecycle::closing::{Holds, HOUR};

    const NOW: Ms = 1_800_000_000_000;

    fn decision(step: Step, reasons: Vec<Reason>) -> Decision {
        Decision {
            step,
            row: 7,
            reason: reasons.first().copied(),
            reasons,
            since: Some(5),
            closes_at: None,
            take_back: None,
            holds: Holds::default(),
        }
    }

    fn row(step: Step, reasons: Vec<Reason>, details: &Details) -> Option<Row> {
        let whose = Whose {
            terminal_id: "t".into(),
            claude_session_id: "s".into(),
            coord: Some(Subject {
                session_id: Uuid::nil(),
                tenant_id: None,
            }),
            name: Some("4284 finished sessions".into()),
            page: "fixer-1".into(),
            ..Whose::default()
        };
        let kept = Kept {
            finish: Some(1_000),
            open_at_finish: vec!["a wake-up".into()],
            ..Kept::default()
        };
        Row::of(whose, &kept, &decision(step, reasons), details)
    }

    #[test]
    fn a_held_session_reads_as_agreed() {
        let details = Details {
            only_here: vec![Tree {
                path: "D:/trees/a/qontinui-coord".into(),
                files: vec!["a.rs".into(), "b.rs".into()],
                commits: vec!["0c1d2e3f".into()],
                since: 0,
            }],
            running: vec!["npm run dev".into()],
            ..Details::default()
        };
        let reasons = vec![Reason::OwnUnsavedWork, Reason::BackgroundWork];
        let row = row(Step::List, reasons, &details).unwrap();
        assert_eq!(row.custody, Some("dirty"));
        assert_eq!(
            serde_json::to_value(&row).unwrap(),
            json!({
                "terminalId": "t", "claudeSessionId": "s", "coordSessionId": Uuid::nil(),
                "name": "4284 finished sessions", "account": null, "page": "fixer-1", "pageName": null,
                "finishedAt": 1_000, "decision": "list", "row": 7,
                "reason": "own_unsaved_work",
                "reasons": ["own_unsaved_work", "background_work"],
                "since": 5, "closesAt": null,
                "detail": "2 changed files and 1 commit exist only in \
                           D:/trees/a/qontinui-coord; still running: npm run dev",
                "openAtFinish": ["a wake-up"],
            })
        );
    }

    #[test]
    fn the_page_has_the_name_the_window_gives_it() {
        let page = |id: &str, label: Option<&str>| RegisteredPage {
            page_id: id.into(),
            label: label.map(str::to_string),
            order: 0,
            window: None,
        };
        let named = |pages: &[RegisteredPage]| {
            let mut row = row(Step::Wait, vec![], &Details::default()).unwrap();
            row.name_page(pages);
            row.page_name
        };
        let others = page("pr-1", Some("PRs"));
        let own = page("fixer-1", Some("Fixer"));
        assert_eq!(named(&[others.clone(), own]).as_deref(), Some("Fixer"));
        assert_eq!(named(&[others, page("fixer-1", None)]), None);
        assert_eq!(named(&[]), None);
    }

    #[test]
    fn a_session_at_work_again_is_on_no_list() {
        assert_eq!(row(Step::NotFinished, vec![], &Details::default()), None);
        let quiet = row(Step::Wait, vec![], &Details::default()).unwrap();
        assert_eq!(
            (quiet.decision, quiet.reason, quiet.detail),
            ("wait", None, None)
        );
    }

    #[test]
    fn what_could_not_be_read_is_said_once() {
        let details = Details {
            unread: vec!["the fleet service's word on this session".into()],
            ..Details::default()
        };
        let reasons = vec![Reason::CoordUnreadable, Reason::ActivityUnreadable];
        let row = row(Step::Wait, reasons, &details).unwrap();
        assert_eq!(
            row.detail.as_deref(),
            Some("could not be read: the fleet service's word on this session")
        );
    }

    #[test]
    fn who_is_kept_is_told_with_and_without_certainty() {
        assert_eq!(HandsOff::of("t", "c", Read::Known(false)), None);
        for (kept, known) in [(Read::Known(true), true), (Read::Unread, false)] {
            assert_eq!(
                serde_json::to_value(HandsOff::of("t", "c", kept)).unwrap(),
                json!({"terminalId": "t", "claudeSessionId": "c", "known": known})
            );
        }
    }

    #[test]
    fn counts_go_by_the_age_of_the_finish() {
        let now = 100 * HOUR;
        let ages = [0, 3 * HOUR - 1, 3 * HOUR, 24 * HOUR];
        let finished = ages.map(|age| ("s", now - age));
        assert_eq!(
            Counts::of(finished, &BTreeMap::new(), now),
            Counts {
                finished_open: 4,
                over_three_hours: 2,
                over_a_day: 1
            }
        );
    }

    #[test]
    fn a_tab_that_is_left_alone_does_not_count() {
        let now = 100 * HOUR;
        let finished = [("alone", now - 30 * HOUR), ("held", now - 30 * HOUR)];
        let rows = BTreeMap::from([("alone", Step::Elsewhere), ("held", Step::List)].map(
            |(id, step)| {
                let row = row(step, vec![], &Details::default()).unwrap();
                (id.to_string(), row)
            },
        ));
        let counts = Counts::of(finished, &rows, now);
        assert_eq!((counts.finished_open, counts.over_a_day), (1, 1));
        // Before the first pass nobody knows better.
        assert_eq!(Counts::of(finished, &BTreeMap::new(), now).over_a_day, 2);
    }

    #[test]
    fn a_pause_is_named_only_while_it_is_what_stops_the_closing() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = ClosedSessions::open(folder.path().join("closed.json"), vec![], NOW);
        let line = ClosedSession {
            session_key: "t".into(),
            title: "Fix the login page".into(),
            closed_at: NOW - HOUR,
            resume_cmd: None,
            group_id: None,
            closed_by: None,
            last_message: None,
            working_dir: Some("/trees/a".into()),
            config_dir: None,
        };
        list.record(line.clone(), NOW);
        let close = |id: &str, reason: &str, closed_at| FalseClose {
            claude_session_id: id.into(),
            reasons: vec![reason.into()],
            closed_at,
        };
        let mut pause = Pause {
            since: 7,
            closes: vec![
                close("s", "wake_up_pending", Some(5)),
                close("t", "dialog_open", None),
            ],
            memory_unreadable: false,
        };
        let paused = |pause: &Pause, list: Option<&ClosedSessions>| {
            let closing = Closing::of(Switch::Paused(pause.by()), Some(pause), None, list, NOW);
            serde_json::to_value(closing).unwrap()
        };
        assert_eq!(
            paused(&pause, Some(&list)),
            json!({"state": "paused", "source": "false_close", "since": 7,
            "pausedBy": {"claudeSessionId": "s", "reasons": ["wake_up_pending"], "closedAt": 5},
            "falseCloses": [
                {"claudeSessionId": "s", "reasons": ["wake_up_pending"], "closedAt": 5,
                 "closedSession": null},
                {"claudeSessionId": "t", "reasons": ["dialog_open"], "closedAt": NOW - HOUR,
                 "closedSession": line},
            ],
            "closedListUnread": false, "letGoOn": null})
        );
        assert_eq!(paused(&pause, None)["closedListUnread"], json!(true));
        pause.memory_unreadable = true;
        pause.closes.clear();
        assert_eq!(
            paused(&pause, Some(&list)),
            json!({"state": "paused", "source": "memory_unreadable", "since": 7,
                   "pausedBy": null, "falseCloses": [], "closedListUnread": false,
                   "letGoOn": null})
        );
        let off = Switch::Off(OffBy::Setting);
        let off = Closing::of(off, Some(&pause), None, None, NOW);
        assert_eq!(
            (off.state, off.source, off.paused_by, off.closed_list_unread),
            ("off", Some("setting"), None, false)
        );
        assert_eq!(Closing::of(Switch::On, None, None, None, NOW).source, None);
    }

    #[test]
    fn a_persons_order_is_served_with_what_it_covered() {
        let close = FalseClose {
            claude_session_id: "s".into(),
            reasons: vec!["wake_up_pending".into()],
            closed_at: Some(5),
        };
        let order = LetGoOn {
            at: 9,
            pause: Pause {
                since: 7,
                closes: vec![close],
                memory_unreadable: false,
            },
        };
        let closing = Closing::of(Switch::On, None, Some(&order), None, NOW);
        let served = serde_json::to_value(closing).unwrap();
        assert_eq!(
            (&served["state"], &served["letGoOn"]),
            (
                &json!("on"),
                &json!({"at": 9, "pause": {"since": 7, "memoryUnreadable": false, "closes": [
                    {"claudeSessionId": "s", "reasons": ["wake_up_pending"], "closedAt": 5},
                ]}})
            )
        );
    }
}
