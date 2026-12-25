//! `windDown.custody` on `GET /restart-readiness`: does work of a finished
//! session exist only on this computer?
//!
//! Scripts that are older than the closer read it and then close the tab
//! themselves. A missing block means "no objection" to them. So every session
//! that reported finished has one, and `clean` is said only of a finish whose
//! worktrees the last pass has read.

use std::collections::{BTreeMap, HashMap};

use qontinui_runner_lib::wind_down::{CustodyView, WorkStatus};
use session_lifecycle::closing::{Ms, Reason};

use super::state;
use super::view::Row;
use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::session::tracking_health::LiveClaudeProcess;
use crate::session::wind_down_observer::work_status_for;

/// Fill it in for every finished session among `processes`, from what the last
/// pass found. No worktree is looked at. `open`: the records of the sessions
/// that are open.
pub(crate) fn attach(processes: &mut [LiveClaudeProcess], open: &[TerminalSessionRecord]) {
    state::with(|s| attach_from(&s.rows, s.last_pass, processes, open));
}

fn attach_from(
    rows: &BTreeMap<String, Row>,
    last_pass: Option<Ms>,
    processes: &mut [LiveClaudeProcess],
    open: &[TerminalSessionRecord],
) {
    let finishes: HashMap<&str, Ms> = open
        .iter()
        .filter_map(|record| Some((record.claude_session_id.as_str(), record.finished_at?)))
        .collect();
    for process in processes {
        let finished_at_coord = work_status_for(process) == WorkStatus::Finished;
        let Some(id) = process.session_id.as_deref() else {
            continue;
        };
        let finished_here = finishes.get(id).copied();
        if !finished_at_coord && finished_here.is_none() {
            continue;
        }
        // What was found about an earlier finish says nothing about this one.
        let row = rows
            .get(id)
            .filter(|row| finished_here == Some(row.finished_at));
        let said = what_is_said(row, last_pass);
        if let Some(view) = process.wind_down.as_mut() {
            view.custody = Some(said);
        }
    }
}

/// `row`: what the last pass made of the finish. `None` when it has not seen it.
/// A tab that is left alone has a row, and nothing is said there of its worktrees.
fn what_is_said(row: Option<&Row>, last_pass: Option<Ms>) -> CustodyView {
    let judged = row.and_then(|row| Some((row.custody?, row.detail.clone())));
    let (verdict, detail) = judged.unwrap_or_else(|| {
        let why = "nobody has judged its worktrees since it finished";
        ("unknown", Some(why.to_string()))
    });
    let objects = verdict != "clean";
    CustodyView {
        verdict,
        reason: objects.then(|| Reason::OwnUnsavedWork.word()),
        detail: detail.filter(|_| objects),
        judged_at: last_pass,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qontinui_runner_lib::wind_down::{GridIdle, IneligibleReason, SessionKind, WindDownView};

    const FINISHED_AT: Ms = 1_000;
    const LAST_PASS: Ms = 9_000;

    /// What the last pass kept of a finish: `custody`, with a detail.
    fn row(custody: Option<&'static str>) -> Row {
        Row {
            terminal_id: "t".into(),
            claude_session_id: "s".into(),
            coord_session_id: None,
            name: None,
            account: None,
            page: "p".into(),
            page_name: None,
            finished_at: FINISHED_AT,
            decision: "list",
            row: 7,
            reason: None,
            reasons: Vec::new(),
            since: None,
            closes_at: None,
            detail: Some("1 changed file exists only in /ws/a".into()),
            open_at_finish: Vec::new(),
            custody,
        }
    }

    fn record(finished_at: Option<Ms>) -> TerminalSessionRecord {
        serde_json::from_value(serde_json::json!({
            "claudeSessionId": "s", "configDir": "", "workingDir": "", "pageId": "p",
            "zoneIndex": 0, "terminalId": "t", "openedAt": 1, "lastSeenAt": 1,
            "state": "open", "finishedAt": finished_at,
        }))
        .unwrap()
    }

    /// The top-level `claude` of session `s`, of which coord says `status`.
    fn process(status: Option<&str>) -> LiveClaudeProcess {
        LiveClaudeProcess {
            pid: 1,
            parent_pid: None,
            image: None,
            age_s: None,
            cwd: None,
            has_live_children: None,
            nested_under_claude: false,
            session_id: Some("s".into()),
            session_status: status.map(str::to_string),
            session_status_since: None,
            blocks_restart: true,
            wind_down: Some(WindDownView::from_verdict(
                &qontinui_runner_lib::wind_down::Eligibility::Ineligible {
                    reason: IneligibleReason::RecordBusy,
                },
                SessionKind::Terminal,
                GridIdle::Unknown,
            )),
            stray_wait_shells: 0,
        }
    }

    /// `windDown.custody` of session `s`, as it is served.
    fn served(
        row: Option<Row>,
        last_pass: Option<Ms>,
        at_coord: Option<&str>,
        here: Option<Ms>,
    ) -> Option<serde_json::Value> {
        let rows = row.map(|row| ("s".to_string(), row)).into_iter().collect();
        let mut processes = [process(at_coord)];
        attach_from(&rows, last_pass, &mut processes, &[record(here)]);
        let [process] = processes;
        let view = serde_json::to_value(process.wind_down).unwrap();
        view.get("custody").cloned()
    }

    fn after_a_pass(row: Option<Row>) -> serde_json::Value {
        served(row, Some(LAST_PASS), Some("finished"), Some(FINISHED_AT)).unwrap()
    }

    #[test]
    fn work_that_is_only_here_reads_dirty() {
        assert_eq!(
            after_a_pass(Some(row(Some("dirty")))),
            serde_json::json!({
                "verdict": "dirty", "reason": "own_unsaved_work",
                "detail": "1 changed file exists only in /ws/a", "judgedAt": LAST_PASS,
            })
        );
    }

    #[test]
    fn a_worktree_that_could_not_be_read_reads_unknown() {
        assert_eq!(
            after_a_pass(Some(row(Some("unknown")))),
            serde_json::json!({
                "verdict": "unknown", "reason": "own_unsaved_work",
                "detail": "1 changed file exists only in /ws/a", "judgedAt": LAST_PASS,
            })
        );
    }

    #[test]
    fn saved_work_reads_clean_and_names_nothing() {
        assert_eq!(
            after_a_pass(Some(row(Some("clean")))),
            serde_json::json!({
                "verdict": "clean", "reason": null, "detail": null, "judgedAt": LAST_PASS,
            })
        );
    }

    /// The session has just finished, or its tab is left alone. Finished is what
    /// coord says or what the record here says.
    #[test]
    fn a_finish_that_was_not_judged_reads_unknown_never_clean_or_missing() {
        let mut left_alone = row(None);
        left_alone.decision = "elsewhere";
        left_alone.detail = None;
        for (row, at_coord, here) in [
            (None, Some("finished"), Some(FINISHED_AT)),
            (None, Some("finished"), None),
            (None, Some("working"), Some(FINISHED_AT)),
            (None, None, Some(FINISHED_AT)),
            (Some(left_alone), Some("finished"), Some(FINISHED_AT)),
        ] {
            let of = format!("{:?} {at_coord:?} {here:?}", row.is_some());
            let said = served(row, Some(LAST_PASS), at_coord, here).unwrap();
            assert_eq!(said["verdict"], "unknown", "{of}");
            assert_eq!(said["reason"], "own_unsaved_work", "{of}");
            let detail = said["detail"].as_str().unwrap_or("nothing");
            assert!(detail.contains("nobody has judged"), "{of}: {detail}");
        }
    }

    #[test]
    fn what_was_found_about_an_earlier_finish_does_not_count() {
        for here in [None, Some(FINISHED_AT + 1)] {
            let clean = Some(row(Some("clean")));
            let said = served(clean, Some(LAST_PASS), Some("finished"), here).unwrap();
            assert_eq!(said["verdict"], "unknown", "{here:?}");
        }
    }

    #[test]
    fn before_the_first_pass_no_time_is_named() {
        let said = served(None, None, Some("finished"), Some(FINISHED_AT)).unwrap();
        assert_eq!(said["verdict"], "unknown");
        assert_eq!(said["judgedAt"], serde_json::Value::Null);
    }

    #[test]
    fn a_session_that_is_not_finished_has_no_block() {
        for status in [Some("working"), Some("blocked"), Some("a new word"), None] {
            let dirty = Some(row(Some("dirty")));
            assert_eq!(served(dirty, Some(LAST_PASS), status, None), None);
        }
    }
}
