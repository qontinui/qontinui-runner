use std::sync::Arc;

use qontinui_types::runner_error_triage::{self as contract, Checked, Posted};
use tempfile::TempDir;

use super::*;
use crate::egress::test_support::pin;
use crate::egress::{Flow, Level as Switch};
use crate::runner_errors::capture::Inbox;
use crate::runner_errors::kind::Class;
use crate::runner_errors::ledger::{Entry, Ledger};
use crate::runner_errors::report::finding;
use crate::runner_errors::standing::Why;

const PLACE: &str = "assets/index-Dk3x_9aZ.js:10:52311";

fn build() -> Build {
    Build {
        version: "1.0.13".into(),
        commit: "4101fb1305ccdde235e90331f3ca5cb15e5a3fd8".into(),
        id: "4101fb130-1798075267351".into(),
        clean: true,
    }
}

fn process(dir: &TempDir) -> (Arc<Inbox>, Recorder) {
    let (inbox, receive) = Inbox::new();
    let crash_dir = dir.path().join("crashes");
    let recorder = Recorder::new(inbox.clone(), receive, build(), dir.path(), crash_dir);
    (inbox, recorder)
}

/// As the window sends it.
fn error(text: &str, frames: &[&str], relayed: bool) -> WindowError {
    let sent = serde_json::json!({"text": text, "frames": frames, "relayed": relayed});
    serde_json::from_value(sent).unwrap()
}

/// Title, body and typed part of its report, read back the way coord does.
fn reported(list: &Ledger, entry: &Entry) -> (String, String, contract::Report) {
    let tally = entry.last_tally().unwrap();
    let finding = finding(list, entry, tally, &Why::New, &[]).unwrap();
    let keys: Vec<String> = serde_json::from_value(finding["resource_keys"].clone()).unwrap();
    let text = |name: &str| finding[name].as_str().unwrap().to_owned();
    let posted = Posted {
        kind: &text("kind"),
        topic: &text("topic"),
        title: &text("title"),
        body: &text("body"),
        resource_keys: &keys,
        artifact_refs: &finding["artifact_refs"],
        supersedes: None,
    };
    match contract::check(&posted).unwrap() {
        Some(Checked::Report(report)) => (text("title"), text("body"), *report),
        other => panic!("{other:?}"),
    }
}

#[test]
fn it_is_in_the_list_and_on_disk_with_its_words_and_places() {
    let _pin = pin(Flow::Telemetry, Switch::On);
    let dir = TempDir::new().unwrap();
    let (_inbox, mut recorder) = process(&dir);
    let now = Utc::now();
    recorder.tick(now, false);
    let sig = recorder.see_window(error("Failed: TypeError: x", &[PLACE], false), 3, now);
    recorder.tick(now, false);

    let saved = Ledger::load(&dir.path().join("runner-errors.json"), now).unwrap();
    for list in [recorder.list(), &saved] {
        let entry = list.get(&sig).unwrap();
        assert_eq!((entry.source, entry.class), (Source::Window, Class::Defect));
        assert_eq!((entry.target.as_str(), entry.file.as_str()), ("window", ""));
        assert_eq!(entry.text, "Failed: TypeError: x");
        assert_eq!(entry.frames, [PLACE]);
        assert_eq!(list.lost.values().sum::<u32>(), 3);
    }
}

#[test]
fn a_report_has_its_places_and_none_of_its_words() {
    let _pin = pin(Flow::Telemetry, Switch::On);
    let dir = TempDir::new().unwrap();
    let (_inbox, mut recorder) = process(&dir);
    let now = Utc::now();
    let words = "Zebra7 failed: TypeError: Zebra7 {\"a\":\"Zebra7\"}";
    let sig = recorder.see_window(error(words, &[PLACE, "assets/b.js:1:2"], false), 0, now);
    let list = recorder.list();
    let (title, body, report) = reported(list, list.get(&sig).unwrap());
    assert_eq!(
        title,
        format!("Runner error in the window: TypeError at {PLACE} ({sig})")
    );
    assert!(
        body.contains("in the built files of that commit's window"),
        "{body}"
    );
    assert_eq!(report.source, contract::Source::Window);
    assert_eq!(report.frames, [PLACE, "assets/b.js:1:2"]);
    assert_eq!((&report.file, report.line), (&None, None));
    let sent = format!("{title}{body}{}", serde_json::to_string(&report).unwrap());
    assert!(!sent.contains("Zebra7"), "{sent}");
}

#[test]
fn one_without_a_place_says_so() {
    let _pin = pin(Flow::Telemetry, Switch::On);
    let dir = TempDir::new().unwrap();
    let (_inbox, mut recorder) = process(&dir);
    let sig = recorder.see_window(error("it broke", &[], false), 0, Utc::now());
    let list = recorder.list();
    let (title, body, report) = reported(list, list.get(&sig).unwrap());
    assert_eq!(
        title,
        format!("Runner error in the window: error at an unknown place ({sig})")
    );
    assert!(body.contains("said nothing about its place"), "{body}");
    assert!(report.frames.is_empty());
}

#[test]
fn only_places_a_report_can_name_are_kept_and_ten_at_most() {
    let bad = [
        "/home/somebody/a.js:1:2",
        "../a.js:1:2",
        "assets/../a.js:1:2",
        "assets/a.js",
        "assets/a.js:1",
        "assets/a.js:1:1234567890",
        "assets/a b.js:1:2",
        "assets/a.html:1:2",
        "assets/a.js:1:2 Zebra7",
    ];
    let mut frames = bad.to_vec();
    frames.extend([PLACE; 12]);
    let sighting = error("it broke", &frames, false).into_sighting(&build(), Utc::now());
    assert_eq!(sighting.frames, [PLACE; 10]);
}

#[test]
fn what_the_window_only_passes_on_is_never_reported() {
    let _pin = pin(Flow::Telemetry, Switch::On);
    let dir = TempDir::new().unwrap();
    let (_inbox, mut recorder) = process(&dir);
    let sig = recorder.see_window(
        error("Failed to start: exit 1", &[PLACE], true),
        0,
        Utc::now(),
    );
    assert_eq!(recorder.list().get(&sig).unwrap().about, Some(About::Child));
}

#[test]
fn the_sixth_different_error_of_one_place_goes_into_the_windows_common_entry() {
    let _pin = pin(Flow::Telemetry, Switch::On);
    let dir = TempDir::new().unwrap();
    let (_inbox, mut recorder) = process(&dir);
    let mut see =
        |text: &str, place: &str| recorder.see_window(error(text, &[place], false), 0, Utc::now());
    for text in ["one", "two", "three", "four", "five"] {
        see(text, PLACE);
    }
    let common = see("six", PLACE);
    let elsewhere = see("seven", "assets/b.js:1:2");
    let list = recorder.list();
    assert_eq!(list.entries().len(), 7);
    let entry = list.get(&common).unwrap();
    assert!(entry.more);
    assert!(!list.get(&elsewhere).unwrap().more);
    let (title, body, _) = reported(list, entry);
    assert!(title.contains("further errors, last error at"), "{title}");
    assert!(
        body.contains("all further errors of the window: one place"),
        "{body}"
    );
}
