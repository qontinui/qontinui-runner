use qontinui_types::runner_error_triage::{Checked, OutcomeKind};

use super::*;
use crate::runner_errors::kind::{Class, Facts, Failure, Kind, Os};
use crate::runner_errors::ledger::{Build, Sendable, Sighting, Source};

/// Stands in the error's text, and nowhere in a report.
const SECRET: &str = "Zebra7";

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn build() -> Build {
    Build {
        version: "1.0.13".into(),
        commit: "4101fb1305ccdde235e90331f3ca5cb15e5a3fd8".into(),
        id: "4101fb130-1798075267351".into(),
        clean: true,
    }
}

fn sighting(source: Source, target: &str, file: &str, text: &str) -> Sighting {
    Sighting {
        source,
        target: target.into(),
        file: file.into(),
        line: Some(10),
        frames: Vec::new(),
        text: text.into(),
        about: None,
        kind: Kind::of(target, file, text, None, Os::Linux),
        build: build(),
        at: at("2026-12-20T12:00:00Z"),
        sendable: Sendable::Yes,
    }
}

fn logged(text: &str) -> Sighting {
    sighting(Source::Log, "a::b", "src-tauri/src/a/b.rs", text)
}

fn list_of(sightings: Vec<Sighting>) -> (Ledger, String) {
    let mut list = Ledger::new(at("2026-12-01T00:00:00Z"));
    let mut last = String::new();
    for sighting in sightings {
        let now = sighting.at;
        last = list.see(sighting, now).0;
    }
    (list, last)
}

fn reported(list: &Ledger, sig: &str, why: &Why, marks: &[Mark]) -> Value {
    let entry = list.get(sig).unwrap();
    finding(list, entry, entry.last_tally().unwrap(), why, marks).unwrap()
}

/// The typed part, read back the way coord reads it.
fn checked(finding: &Value) -> Report {
    let keys: Vec<String> = serde_json::from_value(finding["resource_keys"].clone()).unwrap();
    let posted = Posted {
        kind: finding["kind"].as_str().unwrap(),
        topic: finding["topic"].as_str().unwrap(),
        title: finding["title"].as_str().unwrap(),
        body: finding["body"].as_str().unwrap(),
        resource_keys: &keys,
        artifact_refs: &finding["artifact_refs"],
        supersedes: None,
    };
    match contract::check(&posted).unwrap() {
        Some(Checked::Report(report)) => *report,
        other => panic!("{other:?}"),
    }
}

#[test]
fn no_word_of_the_error_is_in_a_report() {
    let text = format!("could not post {SECRET}: HTTP 401 {SECRET}\n{SECRET} KeyError");
    let (list, sig) = list_of(vec![logged(&text)]);
    let finding = reported(&list, &sig, &Why::New, &[]);
    assert!(list.get(&sig).unwrap().text.contains(SECRET));
    let sent = finding.to_string();
    assert!(!sent.contains(SECRET), "{sent}");
    assert!(!sent.contains("could not post"), "{sent}");
    let report = checked(&finding);
    assert_eq!(report.facts.http, Some(401));
    assert_eq!(report.file.as_deref(), Some("src-tauri/src/a/b.rs"));
    assert_eq!((report.line, report.count, report.days), (Some(10), 1, 1));
}

#[test]
fn title_and_text_name_the_place_and_the_numbers() {
    let mut second = logged("it broke: HTTP 503");
    second.at = at("2026-12-21T09:30:00Z");
    let (list, sig) = list_of(vec![logged("it broke: HTTP 503"), second]);
    let finding = reported(&list, &sig, &Why::New, &[]);
    assert_eq!(
        finding["title"],
        format!("Runner error in a::b: src-tauri/src/a/b.rs:10 ({sig})")
    );
    let body = finding["body"].as_str().unwrap();
    assert!(
        body.starts_with(&format!("Runner error {sig}.\n")),
        "{body}"
    );
    for words in [
        "Seen 2 times on 2 days, from 2026-12-20 12:00 UTC to 2026-12-21 09:30 UTC.",
        "commit 4101fb1305ccdde235e90331f3ca5cb15e5a3fd8",
        "Facts: http 503.",
        &format!("/runner-errors/{sig}."),
        "agent_playbook/runner-error-triage",
    ] {
        assert!(body.contains(words), "{words}: {body}");
    }
    assert_eq!(
        finding["resource_keys"],
        json!([format!("runner-error:{sig}"), "src-tauri/src/a/b.rs"])
    );
    assert_eq!(finding["repo"], "qontinui/qontinui-runner");
}

/// Every word the list can hold is one the contract knows: `Unknown` would be
/// what a newer runner says to an older coord.
#[test]
fn the_list_and_the_contract_use_the_same_words() {
    for source in [Source::Log, Source::Panic, Source::Crash, Source::Window] {
        let theirs: contract::Source = same_words(&source).unwrap();
        assert_ne!(theirs, contract::Source::Unknown, "{source:?}");
    }
    for class in [Class::Defect, Class::Outside] {
        let theirs: contract::Class = same_words(&class).unwrap();
        assert_ne!(theirs, contract::Class::Unknown, "{class:?}");
    }
    for os in [Os::Linux, Os::Macos, Os::Windows] {
        let theirs: contract::Os = same_words(&os).unwrap();
        assert_ne!(theirs, contract::Os::Unknown, "{os:?}");
    }
    use Failure::*;
    let failures = [
        AllocationFailed,
        Certificate,
        ChannelClosed,
        ConnectionRefused,
        ConnectionReset,
        MissingField,
        NameNotResolved,
        NoSpaceLeft,
        NoSuchFile,
        PermissionDenied,
        RequestNotSent,
        TimedOut,
        Unreachable,
    ];
    let facts = Facts {
        failures: failures.into(),
        ..Facts::default()
    };
    let theirs: contract::Facts = same_words(&facts).unwrap();
    assert_eq!(theirs.failures.len(), 13);
    assert!(!theirs.failures.contains(&contract::Failure::Unknown));
}

#[test]
fn more_than_five_failures_are_cut_to_five() {
    let text = "timed out, connection refused, connection reset, certificate, channel closed, \
                permission denied, no such file";
    let (list, sig) = list_of(vec![logged(text)]);
    let all = list.get(&sig).unwrap().facts.failures.len();
    assert!(all > 5, "{all}");
    let report = checked(&reported(&list, &sig, &Why::New, &[]));
    assert_eq!(report.facts.failures.len(), 5);
}

#[test]
fn a_crash_without_a_panic_is_named_by_its_code() {
    let facts = Facts {
        exception_code: Some("0xc0000005".into()),
        ..Facts::default()
    };
    let crash = Sighting {
        kind: Kind::crash(facts),
        line: None,
        ..sighting(Source::Crash, "crash", "", "")
    };
    let (list, sig) = list_of(vec![crash]);
    let finding = reported(&list, &sig, &Why::New, &[]);
    assert_eq!(
        finding["title"],
        format!("The runner ended with 0xc0000005 ({sig})")
    );
    let report = checked(&finding);
    assert_eq!((report.file, report.line), (None, None));
}

#[test]
fn the_common_entry_of_a_file_says_what_it_stands_for() {
    let words = ["one", "two", "three", "four", "five", "six"];
    let (list, sig) = list_of(words.map(logged).into());
    let finding = reported(&list, &sig, &Why::New, &[]);
    assert!(checked(&finding).more);
    let title = finding["title"].as_str().unwrap();
    assert!(title.contains("further errors"), "{title}");
    let body = finding["body"].as_str().unwrap();
    assert!(body.contains("stands for all further errors"), "{body}");
}

#[test]
fn the_last_answer_and_a_fix_that_failed_are_named() {
    let (mut list, sig) = list_of(vec![logged("it broke")]);
    let id = "b0228b0a-da88-4862-9b5c-ef4810e578a4";
    let answer = json!({
        "finding_id": id, "at": "2026-12-19T12:00:00Z", "outcome": "fix_proposed",
        "cause": "a", "mark": "8cde81e045eae6b2-498fa38c", "already_landed": false,
        "commit": null, "repo": null, "pr": null, "plan": null, "reason": null,
        "dossier": null, "landed": null, "landed_at": null, "in_build": null,
        "under_way": null, "planned_at": null,
    });
    list.get_mut(&sig).unwrap().answer = Some(serde_json::from_value(answer).unwrap());
    let fix = "8cde81e045eae6b2-498fa38c";
    let finding = reported(&list, &sig, &Why::FixFailed(fix.into()), &[]);
    let previous = checked(&finding).previous.unwrap();
    assert_eq!(previous.outcome, Some(OutcomeKind::FixProposed));
    assert_eq!(previous.finding_id.to_string(), id);
    let body = finding["body"].as_str().unwrap();
    let failed = format!("The fix did not work: {fix} is in this build");
    assert!(body.contains(&failed), "{body}");
    assert!(body.contains(id), "{body}");
}

#[test]
fn fixes_in_the_same_file_are_named_unless_the_error_has_its_own() {
    let (list, sig) = list_of(vec![logged("it broke")]);
    let other = Mark {
        name: "8cde81e045eae6b2-498fa38c",
        file: "src-tauri/src/a/b.rs",
    };
    let elsewhere = Mark {
        name: "d0eed7943de34f32-8a2ac33b",
        file: "src-tauri/src/c.rs",
    };
    let report = checked(&reported(&list, &sig, &Why::New, &[other, elsewhere]));
    assert_eq!(report.maybe_same, ["8cde81e045eae6b2"]);

    let own: &'static str = Box::leak(format!("{sig}-498fa38c").into_boxed_str());
    let marks = [own, "8cde81e045eae6b2-498fa38c"].map(|name| Mark {
        name,
        file: "src-tauri/src/a/b.rs",
    });
    let report = checked(&reported(&list, &sig, &Why::New, &marks));
    assert!(report.maybe_same.is_empty());
}

#[test]
fn what_does_not_fit_is_refused_here_already() {
    let elsewhere = sighting(Source::Log, "a::b", "/home/me/a.rs", "it broke");
    let (list, sig) = list_of(vec![elsewhere]);
    let entry = list.get(&sig).unwrap();
    let tally = entry.last_tally().unwrap();
    let fault = finding(&list, entry, tally, &Why::New, &[]).unwrap_err();
    assert!(fault.starts_with("`file`"), "{fault}");
}
