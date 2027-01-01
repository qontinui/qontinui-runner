use super::*;
use crate::runner_errors::kind::Os;

/// coord has never heard of it.
const NEW: Standing = Standing::Report(Why::New);

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn start() -> DateTime<Utc> {
    at("2026-12-01T12:00:00Z")
}

fn build(id: &str) -> Build {
    Build {
        version: "1.0.13".into(),
        commit: "4101fb1305ccdde235e90331f3ca5cb15e5a3fd8".into(),
        id: id.into(),
        clean: true,
    }
}

/// `text` logged at line 10 of `a/b.rs`.
fn seen(text: &str, when: DateTime<Utc>) -> Sighting {
    Sighting {
        source: Source::Log,
        target: "a::b".into(),
        file: "a/b.rs".into(),
        line: Some(10),
        frames: Vec::new(),
        text: text.into(),
        about: None,
        kind: Kind::of("a::b", "a/b.rs", text, None, Os::Linux),
        build: build("one"),
        at: when,
        sendable: Sendable::Yes,
    }
}

fn marked(text: &str, when: DateTime<Utc>, about: About) -> Sighting {
    Sighting {
        about: Some(about),
        kind: Kind::of("a::b", "a/b.rs", text, Some(about), Os::Linux),
        ..seen(text, when)
    }
}

/// Different words for each number: numbers are no part of a signature.
fn words(n: usize) -> String {
    let letter = |n: usize| char::from(b'g' + u8::try_from(n % 16).unwrap());
    format!("error {}{}{}", letter(n / 256), letter(n / 16), letter(n))
}

#[test]
fn one_error_is_one_entry_however_often_it_is_seen() {
    let mut list = Ledger::new(start());
    let (sig, new) = list.see(seen("job 1 failed", start()), start());
    assert!(new);
    let later = start() + Duration::days(1);
    let again = Sighting {
        line: Some(12),
        build: build("two"),
        ..seen("job 2 failed", later)
    };
    assert_eq!(list.see(again, later), (sig.clone(), false));
    let entry = list.get(&sig).unwrap();
    assert_eq!(list.entries().len(), 1);
    assert_eq!((entry.seen.count, entry.seen.days.len()), (2, 2));
    assert_eq!(
        (entry.seen.first_seen, entry.seen.last_seen),
        (start(), later)
    );
    assert_eq!(
        (entry.seen.line, entry.seen.build.id.as_str()),
        (Some(12), "two")
    );
    assert_eq!(entry.text, "job 2 failed");
}

#[test]
fn an_older_crash_read_later_does_not_replace_the_newest_sighting() {
    let mut list = Ledger::new(start());
    let (sig, _) = list.see(seen("job 1 failed", start()), start());
    let old = Sighting {
        build: build("old"),
        ..marked("job 2 failed", start() - Duration::days(2), About::Child)
    };
    list.see(old, start());
    let entry = list.get(&sig).unwrap();
    assert_eq!(entry.seen.build.id, "one");
    assert_eq!(entry.about, None);
    assert_eq!(entry.text, "job 1 failed");
    assert_eq!(entry.seen.first_seen, start() - Duration::days(2));
}

#[test]
fn a_defect_is_due_at_once_and_an_outside_error_on_its_third_day() {
    let mut list = Ledger::new(start());
    let (defect, _) = list.see(seen("it broke", start()), start());
    assert_eq!(list.get(&defect).unwrap().state(&NEW), State::Waiting);

    for (day, state) in [
        (0, State::Counting),
        (0, State::Counting),
        (1, State::Counting),
        (2, State::Waiting),
    ] {
        let now = start() + Duration::days(day);
        let (outside, _) = list.see(seen("failed: HTTP 401", now), now);
        assert_eq!(list.get(&outside).unwrap().state(&NEW), state, "day {day}");
    }
}

#[test]
fn an_error_that_was_a_defect_once_stays_one() {
    let mut list = Ledger::new(start());
    // one signature: the cause stands on a later line
    let (sig, _) = list.see(seen("could not post\nbad answer", start()), start());
    let (same, _) = list.see(seen("could not post\nHTTP 503", start()), start());
    assert_eq!(sig, same);
    assert_eq!(list.get(&sig).unwrap().class, Class::Defect);

    let mut list = Ledger::new(start());
    list.see(seen("could not post\nHTTP 503", start()), start());
    assert_eq!(list.get(&sig).unwrap().class, Class::Outside);
    list.see(seen("could not post\nbad answer", start()), start());
    assert_eq!(list.get(&sig).unwrap().class, Class::Defect);
}

#[test]
fn the_newest_mark_counts() {
    let mut list = Ledger::new(start());
    let (sig, _) = list.see(seen("it broke", start()), start());
    list.see(marked("it broke", start(), About::Child), start());
    assert_eq!(list.get(&sig).unwrap().state(&NEW), State::Relayed);
    list.see(seen("it broke", start()), start());
    assert_eq!(list.get(&sig).unwrap().state(&NEW), State::Waiting);

    let own = |text| marked(text, start(), About::OwnFinding);
    let (first, _) = list.see(own("one"), start());
    let (second, _) = list.see(own("two"), start());
    assert_eq!(first, second);
    assert_eq!(list.get(&first).unwrap().state(&NEW), State::OwnCheck);
}

#[test]
fn only_what_may_be_sent_counts_for_a_report() {
    let mut list = Ledger::new(start());
    let with = |sendable| Sighting {
        sendable,
        ..seen("it broke", start())
    };
    let (sig, _) = list.see(with(Sendable::Never), start());
    assert_eq!(list.get(&sig).unwrap().state(&NEW), State::Counting);
    assert!(list.telemetry_is(true, start()));
    assert_eq!(list.get(&sig).unwrap().state(&NEW), State::Counting);

    list.see(with(Sendable::NotYetKnown), start());
    assert_eq!(list.get(&sig).unwrap().state(&NEW), State::Counting);
    assert!(list.telemetry_is(false, start()));
    assert_eq!(list.get(&sig).unwrap().undecided, None);
    assert_eq!(list.get(&sig).unwrap().state(&NEW), State::Counting);

    list.see(with(Sendable::NotYetKnown), start());
    assert!(list.telemetry_is(true, start()));
    let entry = list.get(&sig).unwrap();
    assert_eq!(entry.state(&NEW), State::Waiting);
    assert_eq!(entry.sendable.as_ref().unwrap().count, 1);
    assert_eq!(entry.seen.count, 3);

    assert!(list.telemetry_is(false, start()));
    assert!(!list.telemetry_is(false, start()));
    assert_eq!(list.get(&sig).unwrap().state(&NEW), State::Counting);
}

#[test]
fn a_sighting_that_may_not_be_sent_leaves_the_build_of_the_other_alone() {
    let mut list = Ledger::new(start());
    let (sig, _) = list.see(seen("it broke", start()), start());
    let dirty = Sighting {
        build: Build {
            clean: false,
            ..build("dirty")
        },
        sendable: Sendable::Never,
        ..seen("it broke", start())
    };
    list.see(dirty, start());
    let entry = list.get(&sig).unwrap();
    assert_eq!(entry.seen.build.id, "dirty");
    assert_eq!(entry.sendable.as_ref().unwrap().build.id, "one");
    assert_eq!(entry.sendable.as_ref().unwrap().count, 1);
}

#[test]
fn a_call_has_five_errors_and_then_the_entry_of_its_file() {
    let mut list = Ledger::new(start());
    for n in 0..5 {
        assert!(!is_more(&mut list, seen(&words(n), start())));
    }
    assert!(is_more(&mut list, seen(&words(5), start())));
    assert!(is_more(&mut list, seen(&words(6), start())));
    assert_eq!(list.entries().len(), 6);
    // a known one keeps its own
    assert!(!is_more(&mut list, seen(&words(0), start())));
    // a second call of the same file has five of its own
    for n in 10..15 {
        let other = Sighting {
            line: Some(20),
            ..seen(&words(n), start())
        };
        assert!(!is_more(&mut list, other));
    }
    let common = Kind::more("a::b", "a/b.rs", None).sig;
    let entry = list.get(&common).unwrap();
    assert_eq!((entry.seen.count, entry.state(&NEW)), (2, State::Waiting));
}

/// Did it go into the common entry of its file?
fn is_more(list: &mut Ledger, sighting: Sighting) -> bool {
    let now = sighting.at;
    let (sig, _) = list.see(sighting, now);
    list.get(&sig).unwrap().more
}

#[test]
fn an_answered_error_frees_its_place_after_a_week() {
    let mut list = Ledger::new(start());
    for n in 0..5 {
        list.see(seen(&words(n), start()), start());
    }
    let first = seen(&words(0), start()).kind.sig;
    list.get_mut(&first).unwrap().answered_at = Some(start());
    let day = |n| start() + Duration::days(n);
    assert!(is_more(&mut list, seen(&words(5), day(6))));
    assert!(!is_more(&mut list, seen(&words(6), day(7))));
    assert!(is_more(&mut list, seen(&words(7), day(7))));
}

#[test]
fn a_full_list_drops_what_is_settled_first_and_a_waiting_report_last() {
    let mut list = Ledger::new(start());
    for n in 0..ENTRIES_MAX {
        let line = u32::try_from(n).unwrap();
        // the later, the higher the number
        let when = start() + Duration::seconds(i64::from(line));
        let text = if n == 7 {
            "failed: HTTP 401".to_owned()
        } else {
            words(n)
        };
        let sighting = Sighting {
            line: Some(line),
            ..seen(&text, when)
        };
        list.see(sighting, when);
    }
    assert_eq!(list.entries().len(), 500);
    let sig = |n: usize| seen(&words(n), start()).kind.sig;
    let answered = |list: &mut Ledger, n: usize| {
        list.get_mut(&sig(n)).unwrap().answered_at = Some(start() + Duration::days(1));
    };
    answered(&mut list, 30);
    answered(&mut list, 20);
    let now = start() + Duration::days(2);
    let counting = seen("failed: HTTP 401", now).kind.sig;
    for (new, gone) in [
        (1000, sig(20)),
        (1001, sig(30)),
        (1002, counting),
        (1003, sig(0)),
    ] {
        assert!(list.get(&gone).is_some(), "{new}");
        let sighting = Sighting {
            line: Some(9_000 + u32::try_from(new).unwrap()),
            ..seen(&words(new), now)
        };
        list.see(sighting, now);
        assert_eq!(list.entries().len(), 500);
        assert!(list.get(&gone).is_none(), "{new}");
    }
}

#[test]
fn five_reports_in_ten_minutes_and_forty_a_day() {
    let mut list = Ledger::new(start());
    let (sig, _) = list.see(seen("it broke", start()), start());
    for second in 0..5 {
        let now = start() + Duration::seconds(second);
        assert_eq!(list.next_report_at(now), None);
        list.reported(&sig, &Why::New, "one", now);
    }
    assert_eq!(list.get(&sig).unwrap().state(&NEW), State::Reported);
    let now = start() + Duration::seconds(5);
    assert_eq!(list.next_report_at(now), Some(at("2026-12-01T12:10:00Z")));
    assert_eq!(list.next_report_at(at("2026-12-01T12:10:00Z")), None);

    for n in 1..36 {
        let now = start() + Duration::minutes(11 * n);
        assert_eq!(list.next_report_at(now), None, "{n}");
        list.reported(&sig, &Why::New, "one", now);
    }
    // forty are out; the first left at twelve
    let now = start() + Duration::hours(10);
    assert_eq!(list.next_report_at(now), Some(at("2026-12-02T12:00:00Z")));
    assert_eq!(list.next_report_at(at("2026-12-02T12:00:00Z")), None);
}

#[test]
fn errors_of_one_minute_name_each_other() {
    let mut list = Ledger::new(start());
    for n in 0..8 {
        let when = start() + Duration::seconds(i64::try_from(n).unwrap() * 15);
        list.see(seen_at_line(n, when), when);
    }
    let child = marked("child", start(), About::Child);
    let relayed = child.kind.sig.clone();
    list.see(child, start());
    let near = list.same_minute(&seen(&words(0), start()).kind.sig);
    let expected: Vec<_> = (1..5).map(|n| seen(&words(n), start()).kind.sig).collect();
    assert_eq!(near, expected);
    assert!(!near.contains(&relayed));
    // seven are near this one, and five are named
    let middle = list.same_minute(&seen(&words(4), start()).kind.sig);
    assert_eq!(middle.len(), 5);
}

fn seen_at_line(n: usize, when: DateTime<Utc>) -> Sighting {
    Sighting {
        line: Some(u32::try_from(n).unwrap()),
        ..seen(&words(n), when)
    }
}

#[test]
fn the_list_comes_back_from_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runner-errors.json");
    assert_eq!(Ledger::load(&path, start()).unwrap(), Ledger::new(start()));
    let mut list = Ledger::new(start());
    let (sig, _) = list.see(seen("it broke", start()), start());
    list.reported(&sig, &Why::New, "one", start());
    list.lose(3, start());
    list.save(&path).unwrap();
    assert_eq!(Ledger::load(&path, start()).unwrap(), list);
}

#[test]
fn a_file_that_cannot_be_read_is_kept_beside_the_new_list() {
    for (bytes, reason) in [
        ("not json", "expected"),
        (
            r#"{"schema":2,"since":"2026-12-01T12:00:00Z","restarted":null,"lost":{},"sent":[],"crash_files":[],"entries":[]}"#,
            "schema 2 is not 1",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner-errors.json");
        std::fs::write(&path, bytes).unwrap();
        let list = Ledger::load(&path, start()).unwrap();
        let restarted = list.restarted.clone().unwrap();
        assert_eq!(restarted.at, start());
        assert!(restarted.reason.contains(reason), "{}", restarted.reason);
        assert!(list.entries().is_empty());
        let kept: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(kept.len(), 1);
        let kept = kept[0].as_ref().unwrap().path();
        assert_ne!(kept, path);
        assert_eq!(std::fs::read_to_string(kept).unwrap(), bytes);
    }
}

/// A disk or handle error passes; the list must still be there then.
#[test]
fn a_file_that_cannot_be_opened_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runner-errors.json");
    std::fs::create_dir(&path).unwrap();
    assert!(Ledger::load(&path, start()).is_err());
    assert!(path.is_dir());
}

/// What a report says of the place comes from sightings it may speak of.
#[test]
fn a_place_only_seen_by_a_build_that_sends_nothing_stays_here() {
    let mut list = Ledger::new(start());
    let framed = |frame: &str, build: Build, sendable| Sighting {
        frames: vec![frame.into()],
        build,
        sendable,
        ..seen("it broke", start())
    };
    let clean = framed("a.js:1:1", build("one"), Sendable::Yes);
    let (sig, _) = list.see(clean, start());
    let dirty = framed("b.js:2:2", build("two"), Sendable::Never);
    list.see(dirty, start());
    let entry = list.get(&sig).unwrap();
    assert_eq!(entry.frames, ["b.js:2:2"]);
    assert_eq!(entry.last_tally().unwrap().frames, ["a.js:1:1"]);

    let unsent = Sighting {
        sendable: Sendable::Never,
        ..seen("it fell", start())
    };
    list.see(unsent, start());
    assert!(list.same_minute(&sig).is_empty());
}

#[test]
fn a_time_in_the_future_counts_as_now() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runner-errors.json");
    let tomorrow = start() + Duration::days(1);
    let mut list = Ledger::new(tomorrow);
    let (sig, _) = list.see(seen("it broke", tomorrow), tomorrow);
    list.reported(&sig, &Why::New, "one", tomorrow);
    list.see(seen("it broke", tomorrow), tomorrow);
    list.save(&path).unwrap();

    let list = Ledger::load(&path, start()).unwrap();
    let entry = list.get(&sig).unwrap();
    assert_eq!(list.since, start());
    assert_eq!(entry.seen.last_seen, start());
    assert_eq!(entry.sendable.as_ref().unwrap().first_seen, start());
    assert_eq!(entry.reported_at, Some(start()));
    assert_eq!(list.sent, [start()]);

    let mut list = Ledger::new(start());
    let (sig, _) = list.see(seen("it broke", tomorrow), start());
    assert_eq!(list.get(&sig).unwrap().seen.last_seen, start());
}

#[test]
fn what_the_switch_said_first_is_when_it_said_so() {
    let mut list = Ledger::new(start());
    let later = start() + Duration::hours(1);
    list.telemetry_is(true, start());
    list.telemetry_is(true, later);
    let said = |allowed, since| Some(Telemetry { allowed, since });
    assert_eq!(list.telemetry, said(true, start()));
    list.telemetry_is(false, later);
    assert_eq!(list.telemetry, said(false, later));
}

#[test]
fn what_another_process_saw_is_added() {
    let mut ours = Ledger::new(start());
    let (sig, _) = ours.see(seen("could not post\nHTTP 503", start()), start());
    let later = start() + Duration::days(1);
    let mut theirs = Ledger::new(start());
    let sighting = Sighting {
        build: build("two"),
        ..seen("could not post\nbad answer", later)
    };
    theirs.see(sighting, later);
    let (other, _) = theirs.see(seen("it broke", start()), start());
    theirs.lose(2, start());
    ours.lose(1, start());
    ours.adopt(theirs);
    let entry = ours.get(&sig).unwrap();
    assert_eq!((entry.seen.count, entry.class), (2, Class::Defect));
    assert_eq!(entry.seen.build.id, "two");
    assert_eq!(entry.text, "could not post\nbad answer");
    assert_eq!(entry.sendable.as_ref().unwrap().count, 2);
    assert!(ours.get(&other).is_some());
    assert_eq!(ours.lost.values().sum::<u32>(), 3);
}

/// One call logs what the runner relays and what it fails at itself.
#[test]
fn what_is_relayed_neither_hides_nor_counts_as_an_own_error() {
    let mut list = Ledger::new(start());
    for n in 0..7 {
        list.see(marked(&words(n), start(), About::Child), start());
    }
    for n in 10..16 {
        list.see(seen(&words(n), start()), start());
    }
    list.see(marked(&words(8), start(), About::Child), start());
    let common = Kind::more("a::b", "a/b.rs", None).sig;
    let own = list.get(&common).unwrap();
    assert_eq!((own.seen.count, own.state(&NEW)), (1, State::Waiting));

    let (sig, _) = list.see(seen(&words(10), start()), start());
    let sendable = |list: &Ledger| list.get(&sig).unwrap().sendable.as_ref().unwrap().count;
    let before = sendable(&list);
    list.see(marked(&words(10), start(), About::Child), start());
    assert_eq!(sendable(&list), before);
}

/// Written by a later version that was taken back.
#[test]
fn a_word_of_a_later_version_costs_its_entry_at_most() {
    let mut list = Ledger::new(start());
    for text in ["it broke", "could not connect: connection refused"] {
        list.see(seen(text, start()), start());
    }
    let mut json = serde_json::to_value(&list).unwrap();
    json["entries"][0]["source"] = "satellite".into();
    json["entries"][1]["facts"]["failures"] = serde_json::json!(["connection_refused", "moon"]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runner-errors.json");
    std::fs::write(&path, json.to_string()).unwrap();
    let read = Ledger::load(&path, start()).unwrap();
    assert_eq!(read.left_out.unwrap().entries, 1);
    read.save(&path).unwrap();
    let files = std::fs::read_dir(dir.path()).unwrap();
    let mut kept = files.map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap());
    assert!(kept.any(|text| text == json.to_string()), "a whole copy");
    let again = Ledger::load(&path, start()).unwrap();
    assert_eq!(again, read, "it is said once");
    let [entry] = read.entries() else {
        panic!("one entry: {:?}", read.entries());
    };
    assert_eq!(entry.facts, list.entries()[1].facts);
    assert!(!entry.facts.failures.is_empty());
}

#[test]
fn entries_left_out_count_together_for_a_week() {
    let day = |n| start() + Duration::days(n);
    let mut list = Ledger::new(start());
    list.leave_out(3, day(10));
    let mut part = Ledger::new(start());
    part.leave_out(1, day(8));
    list.adopt(part);
    let left_out = list.left_out.unwrap();
    assert_eq!((left_out.at, left_out.entries), (day(10), 4));
    list.leave_out(1, day(30));
    let left_out = list.left_out.unwrap();
    assert_eq!((left_out.at, left_out.entries), (day(30), 1));
}
