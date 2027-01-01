use qontinui_types::runner_error_triage::ErrorState;
use serde_json::json;
use uuid::Uuid;

use super::*;
use crate::runner_errors::kind::{Kind, Os};
use crate::runner_errors::ledger::{Ledger, Sendable, Sighting, Source};

const COMMIT: &str = "4101fb1305ccdde235e90331f3ca5cb15e5a3fd8";
const MARK: &str = "8cde81e045eae6b2-498fa38c";
const MARKS: &[Mark] = &[Mark {
    name: MARK,
    file: "a/b.rs",
}];

/// The answer was written at this time.
fn answered() -> DateTime<Utc> {
    "2026-12-10T12:00:00Z".parse().unwrap()
}

fn build(id: &str) -> Build {
    Build {
        version: "1.0.13".into(),
        commit: COMMIT.into(),
        id: id.into(),
        clean: true,
    }
}

/// An error seen this many hours after the answer, by build `id`.
fn seen_by(id: &str, hours: i64) -> Entry {
    let (list, sig) = listed(id, hours);
    list.get(&sig).unwrap().clone()
}

/// The list with that error, and its signature.
fn listed(id: &str, hours: i64) -> (Ledger, String) {
    let at = answered() + Duration::hours(hours);
    let mut list = Ledger::new(at);
    let (sig, _) = list.see(
        Sighting {
            source: Source::Log,
            target: "a::b".into(),
            file: "a/b.rs".into(),
            line: Some(10),
            frames: Vec::new(),
            text: "it broke".into(),
            about: None,
            kind: Kind::of("a::b", "a/b.rs", "it broke", None, Os::Linux),
            build: build(id),
            at,
            sendable: Sendable::Yes,
        },
        at,
    );
    (list, sig)
}

fn seen(hours: i64) -> Entry {
    seen_by("now", hours)
}

/// coord's answer, with these fields of its own.
fn answer(fields: serde_json::Value) -> Answer {
    let mut answer = json!({
        "finding_id": Uuid::nil(), "at": answered(), "outcome": "noted", "cause": null,
        "mark": null, "already_landed": false, "commit": null, "repo": null, "pr": null,
        "plan": null, "reason": null, "dossier": null, "landed": null, "landed_at": null,
        "in_build": null, "under_way": null, "planned_at": null,
    });
    let fields = fields.as_object().unwrap().clone();
    answer.as_object_mut().unwrap().extend(fields);
    serde_json::from_value(answer).unwrap()
}

fn error(sig: &str, open: bool, answer: Option<Answer>) -> ErrorState {
    ErrorState {
        sig: sig.into(),
        open,
        since: None,
        report_id: Uuid::nil(),
        on_list: false,
        left_over: false,
        answer,
    }
}

/// What coord said, on a computer whose clock is right.
fn known(errors: Vec<ErrorState>) -> Known {
    let status = json!({
        "schema": "runner-error-triage-status/v1", "as_of": answered(), "repo": RUNNER_REPO,
        "errors": errors, "truncated": false, "marks_on_main": [], "session": null,
        "not_starting": null, "failed_start": null, "ended_without_answer": 0, "unread": [],
    });
    Known::new(serde_json::from_value(status).unwrap(), answered())
}

fn at(hours: i64) -> DateTime<Utc> {
    answered() + Duration::hours(hours)
}

/// The standing right after the entry's last sighting.
fn stands(entry: &Entry, known: &Known) -> Standing {
    standing(
        entry,
        Some(known),
        &build("now"),
        MARKS,
        entry.seen.last_seen,
    )
}

fn stands_answered(entry: &Entry, fields: serde_json::Value) -> Standing {
    let known = known(vec![error(&entry.sig, false, Some(answer(fields)))]);
    stands(entry, &known)
}

const DAY: i64 = 24;
const AGAIN: Standing = Standing::Report(Why::Again);

#[test]
fn an_error_nobody_reported_is_reported() {
    assert_eq!(stands(&seen(1), &known(vec![])), Standing::Report(Why::New));
}

#[test]
fn what_coord_did_not_say_sends_nothing() {
    let entry = seen(1);
    let now = at(1);
    let unread = standing(&entry, None, &build("now"), MARKS, now);
    assert_eq!(unread, Standing::Unknown);
    let mut cut = known(vec![]);
    cut.status.truncated = true;
    assert_eq!(stands(&entry, &cut), Standing::Unknown);
    let mut unread = known(vec![]);
    unread.status.errors = None;
    assert_eq!(stands(&entry, &unread), Standing::Unknown);
}

#[test]
fn an_open_error_waits_for_its_answer_also_when_an_older_one_exists() {
    let entry = seen(30 * DAY);
    let open = known(vec![error(&entry.sig, true, Some(answer(json!({}))))]);
    assert_eq!(stands(&entry, &open), Standing::Open);
}

#[test]
fn an_answer_holds_for_fourteen_days() {
    for fields in [
        json!({"outcome": "noted"}),
        json!({"outcome": "unknown"}),
        json!({"outcome": "owned", "plan": "a"}),
        json!({"outcome": "dossier", "dossier": "a"}),
        json!({"outcome": "a_new_word"}),
        // a fix that is not on main yet
        json!({"outcome": "fix_proposed", "mark": "d0eed7943de34f32-8a2ac33b"}),
        json!({"outcome": "fix_proposed", "repo": "a/b", "pr": 1, "landed": false}),
        // it had landed before the answer
        json!({"outcome": "fix_proposed", "repo": "a/b", "pr": 1, "landed": true,
               "landed_at": at(-1)}),
    ] {
        let stands = |hours| stands_answered(&seen(hours), fields.clone());
        assert_eq!(stands(-1), Standing::Answered, "{fields}");
        let quiet = Standing::QuietUntil(at(14 * DAY));
        assert_eq!(stands(1), quiet, "{fields}");
        assert_eq!(stands(14 * DAY - 1), quiet, "{fields}");
        assert_eq!(stands(14 * DAY), AGAIN, "{fields}");
    }
}

#[test]
fn a_crash_of_an_earlier_build_is_not_seen_again() {
    for (fields, stands) in [
        (json!({}), Standing::Answered),
        (
            json!({"outcome": "fix_proposed", "mark": MARK}),
            Standing::Fixed(None),
        ),
    ] {
        let old = seen_by("before", 20 * DAY);
        assert_eq!(stands_answered(&old, fields), stands);
    }
}

#[test]
fn a_fix_in_this_build_that_did_not_work_is_said_once() {
    for (fields, fix) in [
        (json!({"outcome": "fix_proposed", "mark": MARK}), MARK),
        (
            json!({"outcome": "fix_proposed", "already_landed": true, "commit": COMMIT,
                   "in_build": true}),
            COMMIT,
        ),
    ] {
        // before the answer too: the fix was in this build from its start
        for hours in [-1, 1] {
            let stands = stands_answered(&seen(hours), fields.clone());
            assert_eq!(stands, Standing::Report(Why::FixFailed(fix.into())));
        }
        let mut told = seen(1);
        told.fix_failed = Some(FixFailed {
            fix: fix.into(),
            build_id: "now".into(),
        });
        let quiet = Standing::QuietUntil(at(14 * DAY));
        assert_eq!(stands_answered(&told, fields.clone()), quiet);
        // the next build says it again
        told.fix_failed.as_mut().unwrap().build_id = "before".into();
        let stands = stands_answered(&told, fields);
        assert_eq!(stands, Standing::Report(Why::FixFailed(fix.into())));
    }
}

#[test]
fn a_fix_of_a_later_version_ends_the_reports() {
    let entry = seen(100 * DAY);
    let mark = "d0eed7943de34f32-8a2ac33b";
    let fixed = answer(json!({"outcome": "fix_proposed", "mark": mark}));
    let mut status = known(vec![error(&entry.sig, false, Some(fixed))]);
    status.status.marks_on_main = Some(vec![mark.into()]);
    assert_eq!(stands(&entry, &status), Standing::FixedLater);
    // coord could not read the folder and knows nothing else
    status.status.marks_on_main = None;
    assert_eq!(stands(&entry, &status), Standing::Unknown);

    for in_build in [json!(false), json!(null)] {
        let fields = json!({"outcome": "fix_proposed", "already_landed": true, "commit": COMMIT,
                            "in_build": in_build});
        assert_eq!(stands_answered(&entry, fields), Standing::FixedLater);
    }
}

#[test]
fn a_fix_in_coord_counts_a_day_after_it_landed() {
    let fields = json!({"outcome": "fix_proposed", "repo": "a/b", "pr": 1, "landed": true,
                        "landed_at": at(2 * DAY)});
    let stands = |hours| stands_answered(&seen(hours), fields.clone());
    assert_eq!(stands(1), Standing::QuietUntil(at(3 * DAY)));
    assert_eq!(stands(3 * DAY + 1), AGAIN);
    // seen only before it was deployed
    let entry = seen(1);
    let known = known(vec![error(&entry.sig, false, Some(answer(fields)))]);
    let later = standing(&entry, Some(&known), &build("now"), MARKS, at(5 * DAY));
    assert_eq!(later, Standing::Fixed(Some(at(3 * DAY))));
}

#[test]
fn an_answer_coord_has_forgotten_still_counts() {
    let mut entry = seen(61 * DAY);
    entry.answer = Some(answer(json!({})));
    assert_eq!(stands(&entry, &known(vec![])), AGAIN);
    let mut soon = seen(DAY);
    soon.answer = entry.answer;
    let quiet = Standing::QuietUntil(at(14 * DAY));
    assert_eq!(stands(&soon, &known(vec![])), quiet);
}

/// This computer's clock is ten days ahead: it sees an error at day 11 that
/// happened a day after the answer.
#[test]
fn a_wrong_clock_changes_nothing() {
    let entry = seen(11 * DAY);
    let mut known = known(vec![error(&entry.sig, false, Some(answer(json!({}))))]);
    known.ahead_secs = Duration::days(-10).num_seconds();
    // said in this computer's time
    let quiet = Standing::QuietUntil(at(24 * DAY));
    assert_eq!(stands(&entry, &known), quiet);
    let entry = seen(9 * DAY);
    assert_eq!(stands(&entry, &known), Standing::Answered);
}

#[test]
fn the_page_learns_since_when_a_fix_is_there() {
    let entry = seen_by("before", 20 * DAY);
    let sig = entry.sig.clone();
    let now = at(30 * DAY);
    let mut list = Ledger::new(answered());
    list.see(
        Sighting {
            source: entry.source,
            target: entry.target.clone(),
            file: entry.file.clone(),
            line: entry.seen.line,
            frames: Vec::new(),
            text: entry.text.clone(),
            about: None,
            kind: Kind::of("a::b", "a/b.rs", "it broke", None, Os::Linux),
            build: build("before"),
            at: entry.seen.last_seen,
            sendable: Sendable::Yes,
        },
        now,
    );
    let mut learn = |id: Uuid, hours| {
        let fields = json!({"outcome": "fix_proposed", "mark": MARK, "finding_id": id});
        list.coord_said(known(vec![error(&sig, false, Some(answer(fields)))]));
        list.note_fixes(&build("now"), MARKS, at(hours));
        list.get(&sig).unwrap().fixed_since.as_ref().map(|f| f.at)
    };
    assert_eq!(learn(Uuid::nil(), 30 * DAY), Some(at(30 * DAY)));
    // neither the next look nor the next version starts it anew
    assert_eq!(learn(Uuid::nil(), 31 * DAY), Some(at(30 * DAY)));
    // another fix does
    assert_eq!(learn(Uuid::max(), 40 * DAY), Some(at(40 * DAY)));
}

/// It was answered once and reported again since: the old answer settles nothing.
#[test]
fn an_error_that_is_open_again_is_not_answered() {
    let (mut list, sig) = listed("now", -1);
    let mut answered_at = |open| {
        let error = error(&sig, open, Some(answer(json!({}))));
        list.coord_said(known(vec![error]));
        list.get(&sig).unwrap().answered_at
    };
    assert_eq!(answered_at(false), Some(answered()));
    assert_eq!(answered_at(true), None);
}
