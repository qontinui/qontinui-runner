//! The finished sessions that are still open, for people and commands to read
//! (`GET /sessions/closing`). Nobody has to work out for himself why a finished
//! tab is still there.

use std::path::PathBuf;

use serde::Serialize;
use session_lifecycle::closing::{
    Decision, Ms, OffBy, Reason, Step, Switch, LEFT_OPEN, OVER_A_DAY,
};
use uuid::Uuid;

use super::memory::{Kept, Pause, Subject};
use super::trees::Tree;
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
            Step::Elsewhere => "elsewhere",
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

/// How many finished sessions are still open, by age. Without those their users
/// keep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Counts {
    pub finished_open: usize,
    pub over_three_hours: usize,
    pub over_a_day: usize,
}

impl Counts {
    /// From when each of them finished.
    pub fn of(finished_at: impl IntoIterator<Item = Ms>, now: Ms) -> Self {
        let mut counts = Counts::default();
        for at in finished_at {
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
    /// What switched it off. `None` when it is on.
    pub source: Option<&'static str>,
    pub since: Option<Ms>,
    pub paused_by: Option<PausedBy>,
}

/// The close that stopped it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PausedBy {
    pub claude_session_id: String,
    pub reasons: Vec<String>,
}

impl Closing {
    pub fn of(switch: Switch, pause: Option<&Pause>) -> Self {
        let (state, source) = match switch {
            Switch::On => ("on", None),
            Switch::Shadow => ("shadow", Some("setting")),
            Switch::Off(OffBy::Setting) => ("off", Some("setting")),
            Switch::Off(OffBy::MachineSwitch) => ("off", Some("machine_switch")),
            Switch::Off(OffBy::SettingsUnreadable) => ("off", Some("settings_unreadable")),
            Switch::Paused => ("paused", Some("false_close")),
        };
        let pause = pause.filter(|_| switch == Switch::Paused);
        Closing {
            state,
            source,
            since: pause.map(|p| p.since),
            paused_by: pause.map(|p| PausedBy {
                claude_session_id: p.claude_session_id.clone(),
                reasons: p.reasons.clone(),
            }),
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use session_lifecycle::closing::{Holds, HOUR};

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
            unread: vec!["coord's word on this session".into()],
            ..Details::default()
        };
        let reasons = vec![Reason::CoordUnreadable, Reason::ActivityUnreadable];
        let row = row(Step::Wait, reasons, &details).unwrap();
        assert_eq!(
            row.detail.as_deref(),
            Some("could not be read: coord's word on this session")
        );
    }

    #[test]
    fn counts_go_by_the_age_of_the_finish() {
        let now = 100 * HOUR;
        let ages = [0, 3 * HOUR - 1, 3 * HOUR, 24 * HOUR];
        assert_eq!(
            Counts::of(ages.map(|age| now - age), now),
            Counts {
                finished_open: 4,
                over_three_hours: 2,
                over_a_day: 1
            }
        );
    }

    #[test]
    fn a_pause_is_named_only_while_it_is_what_stops_the_closing() {
        let pause = Pause {
            since: 7,
            claude_session_id: "s".into(),
            reasons: vec!["wake_up_pending".into()],
        };
        let paused = serde_json::to_value(Closing::of(Switch::Paused, Some(&pause))).unwrap();
        assert_eq!(
            paused,
            json!({"state": "paused", "source": "false_close", "since": 7,
                   "pausedBy": {"claudeSessionId": "s", "reasons": ["wake_up_pending"]}})
        );
        let off = Closing::of(Switch::Off(OffBy::Setting), Some(&pause));
        assert_eq!(
            (off.state, off.source, off.paused_by),
            ("off", Some("setting"), None)
        );
        assert_eq!(Closing::of(Switch::On, None).source, None);
    }
}
