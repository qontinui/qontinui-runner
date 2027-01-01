use tempfile::TempDir;

use super::*;
use crate::runner_errors::ledger::{Entry, State};
use crate::runner_errors::standing::{Standing, Why};

/// coord has never heard of it.
const NEW: Standing = Standing::Report(Why::New);

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn now() -> DateTime<Utc> {
    at("2026-12-20T12:00:00Z")
}

fn build(id: &str) -> Build {
    Build {
        version: "1.0.13".into(),
        commit: "4101fb1305ccdde235e90331f3ca5cb15e5a3fd8".into(),
        id: id.into(),
        clean: true,
    }
}

/// A crash file as `logging.rs` writes it, with these lines for the build.
fn write(dir: &TempDir, name: &str, time: &str, message: &str, build: &str) {
    let text = format!(
        "=== QONTINUI RUNNER CRASH DUMP ===\nTimestamp: {time}\nVersion: 1.0.13\nPid: 7\n{build}\n\
         === PANIC LOCATION ===\nC:\\src\\x.rs:9:1\n\n=== PANIC MESSAGE ===\n{message}\n\n\
         === ENVIRONMENT ===\nOS: linux\n"
    );
    std::fs::write(dir.path().join(name), text).unwrap();
}

const BUILT: &str =
    "Git-Sha: 4101fb1305ccdde235e90331f3ca5cb15e5a3fd8\nBuild-Id: old\nDirty: false\n";

fn list(allowed_since: Option<&str>) -> Ledger {
    let mut list = Ledger::new(now());
    if let Some(since) = allowed_since {
        list.telemetry_is(true, at(since));
    }
    list
}

fn only(list: &Ledger) -> &Entry {
    let [entry] = list.entries() else {
        panic!("one entry: {:?}", list.entries());
    };
    entry
}

#[test]
fn a_crash_is_counted_once_and_for_the_build_that_crashed() {
    let dir = TempDir::new().unwrap();
    write(
        &dir,
        "crash_1.txt",
        "2026-12-19T13:00:00+01:00",
        "it broke\nbadly",
        BUILT,
    );
    write(
        &dir,
        "caught_2.txt",
        "2026-12-19T13:00:00+01:00",
        "caught",
        BUILT,
    );
    let mut list = list(Some("2026-12-01T00:00:00Z"));
    assert!(import(&mut list, dir.path(), true, now()));
    assert!(!import(&mut list, dir.path(), false, now()));
    let entry = only(&list);
    assert_eq!(entry.source, Source::Crash);
    assert_eq!(
        (entry.file.as_str(), entry.seen.line),
        ("C:/src/x.rs", Some(9))
    );
    assert_eq!(entry.text, "it broke\nbadly");
    assert_eq!(entry.seen.build, build("old"));
    assert_eq!(entry.seen.last_seen, at("2026-12-19T12:00:00Z"));
    assert_eq!((entry.seen.count, entry.state(&NEW)), (1, State::Waiting));
}

/// The same panic, once from its event and once from its file.
#[test]
fn a_panic_has_one_signature() {
    let dir = TempDir::new().unwrap();
    write(
        &dir,
        "crash_1.txt",
        "2026-12-19T12:00:00Z",
        "it broke",
        BUILT,
    );
    let mut list = list(None);
    import(&mut list, dir.path(), true, now());
    let live = panic(
        "C:\\src\\x.rs",
        Some(9),
        "it broke",
        now(),
        build("new"),
        Sendable::Yes,
    );
    assert_eq!(live.kind.sig, only(&list).sig);
}

#[test]
fn a_file_already_counted_live_is_left_out() {
    let dir = TempDir::new().unwrap();
    write(
        &dir,
        "crash_1.txt",
        "2026-12-19T12:00:00Z",
        "it broke",
        BUILT,
    );
    let mut list = list(None);
    list.crash_files.insert("crash_1.txt".into());
    list.crash_files.insert("crash_0.txt".into());
    assert!(import(&mut list, dir.path(), false, now()));
    assert!(list.entries().is_empty());
    assert_eq!(
        list.crash_files.len(),
        1,
        "a file that is gone is forgotten"
    );
}

#[test]
fn the_first_start_reads_seven_days() {
    let dir = TempDir::new().unwrap();
    write(
        &dir,
        "crash_1.txt",
        "2026-12-13T11:59:59Z",
        "too old",
        BUILT,
    );
    write(
        &dir,
        "crash_2.txt",
        "2026-12-13T12:00:00Z",
        "it broke",
        BUILT,
    );
    let mut list = list(None);
    import(&mut list, dir.path(), true, now());
    assert_eq!(only(&list).text, "it broke");
    // the old one was looked at, and is not read at the next start either
    import(&mut list, dir.path(), false, now());
    assert_eq!(list.entries().len(), 1);
}

#[test]
fn what_the_switch_said_when_it_crashed_decides() {
    let crash = at("2026-12-19T12:00:00Z");
    let said = |allowed, since| {
        Some(Telemetry {
            allowed,
            since: at(since),
        })
    };
    let (before, after) = ("2026-12-19T11:00:00Z", "2026-12-19T13:00:00Z");
    let clean = build("one");
    let dirty = Build {
        clean: false,
        ..build("one")
    };
    for (telemetry, build, expected) in [
        (said(true, before), Some(&clean), Sendable::Yes),
        (said(true, after), Some(&clean), Sendable::Never),
        (said(false, before), Some(&clean), Sendable::Never),
        (None, Some(&clean), Sendable::NotYetKnown),
        (said(true, before), Some(&dirty), Sendable::Never),
        (said(true, before), None, Sendable::Never),
        (None, None, Sendable::Never),
    ] {
        assert_eq!(sendable(telemetry, crash, build), expected);
    }
}

#[test]
fn a_file_without_a_build_is_never_sent() {
    let dir = TempDir::new().unwrap();
    write(&dir, "crash_1.txt", "2026-12-19T12:00:00Z", "it broke", "");
    let mut list = list(Some("2026-12-01T00:00:00Z"));
    import(&mut list, dir.path(), true, now());
    assert_eq!(only(&list).sendable, None);
    assert!(!only(&list).seen.build.clean);
}

fn end() -> Ended {
    Ended {
        began: at("2026-12-19T00:00:00Z"),
        found: now(),
        build: Some(build("dead")),
        exception: None,
        allocation_failed: false,
    }
}

fn exception(code: &str, time: &str) -> Option<(String, DateTime<Utc>)> {
    Some((code.into(), at(time)))
}

#[test]
fn a_crash_without_a_panic_counts_when_something_names_its_cause() {
    let dir = TempDir::new().unwrap();
    let during = "2026-12-20T01:00:00Z";
    let crash = |list: &mut Ledger, end| ended(list, end, now());

    let mut list = list(None);
    crash(&mut list, end());
    assert!(list.entries().is_empty());
    assert_eq!(list.unclean_end, Some(now()));

    // the newest event the system has is older than the run that died
    let old = exception("0xc0000005", "2026-12-18T23:59:59Z");
    crash(
        &mut list,
        Ended {
            exception: old,
            ..end()
        },
    );
    assert!(list.entries().is_empty());

    crash(
        &mut list,
        Ended {
            exception: exception("0xC0000005", during),
            ..end()
        },
    );
    let entry = only(&list);
    assert_eq!((entry.target.as_str(), entry.file.as_str()), ("crash", ""));
    assert_eq!(entry.facts.exception_code.as_deref(), Some("0xc0000005"));
    assert_eq!(entry.seen.last_seen, at(during));
    assert_eq!(entry.seen.build.id, "dead");

    crash(
        &mut list,
        Ended {
            exception: exception("0xc0000409", "2026-12-20T02:00:00Z"),
            ..end()
        },
    );
    crash(
        &mut list,
        Ended {
            allocation_failed: true,
            ..end()
        },
    );
    assert_eq!(list.entries().len(), 3);
}

/// The first end carries the time at which the second run found it.
#[test]
fn two_runs_that_end_alike_are_two_crashes() {
    let mut list = list(None);
    let second = now() + Duration::hours(1);
    for (began, found) in [(end().began, now()), (now(), second)] {
        let end = Ended {
            began,
            found,
            allocation_failed: true,
            ..end()
        };
        ended(&mut list, end, found);
    }
    assert_eq!(only(&list).seen.count, 2);
}

/// The run between could not write its marker.
#[test]
fn a_crash_that_two_starts_find_is_one_crash() {
    let mut list = list(None);
    for _ in 0..2 {
        let end = Ended {
            exception: exception("0xc0000005", "2026-12-20T01:00:00Z"),
            ..end()
        };
        ended(&mut list, end, now());
    }
    assert_eq!(only(&list).seen.count, 1);
}

#[test]
fn a_run_that_wrote_its_own_crash_file_is_one_crash() {
    let dir = TempDir::new().unwrap();
    write(
        &dir,
        "crash_1.txt",
        "2026-12-20T01:00:00Z",
        "it broke",
        BUILT,
    );
    let mut list = list(None);
    import(&mut list, dir.path(), true, now());
    let code = exception("0xc0000409", "2026-12-20T01:00:00Z");
    ended(
        &mut list,
        Ended {
            exception: code,
            ..end()
        },
        now(),
    );
    assert_eq!(only(&list).text, "it broke");
}

/// At nine a worker panicked and was started again; much later the run died.
#[test]
fn a_panic_the_run_survived_does_not_hide_its_end() {
    let survived = || {
        let mut list = list(None);
        let nine = at("2026-12-20T09:00:00Z");
        let panic = panic(
            "src/x.rs",
            Some(9),
            "it broke",
            nine,
            build("dead"),
            Sendable::Yes,
        );
        list.see(panic, now());
        list
    };
    let with = |time| Ended {
        exception: exception("0xc0000005", time),
        ..end()
    };
    let mut died_later = survived();
    ended(&mut died_later, with("2026-12-20T11:00:00Z"), now());
    assert_eq!(died_later.entries().len(), 2);

    let mut died_of_it = survived();
    ended(&mut died_of_it, with("2026-12-20T09:00:02Z"), now());
    assert_eq!(died_of_it.entries().len(), 1);

    let mut unnamed = survived();
    ended(&mut unnamed, end(), now());
    assert_eq!(unnamed.unclean_end, Some(now()));

    let mut died_of_it = survived();
    died_of_it.died_of_panic = Some(at("2026-12-20T09:00:00Z"));
    ended(&mut died_of_it, end(), now());
    assert_eq!(died_of_it.unclean_end, None);
}

/// Here a folder; on Windows mostly a file another program holds.
#[test]
fn a_crash_file_that_cannot_be_read_now_is_read_at_the_next_start() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("crash_1.txt")).unwrap();
    let mut list = list(None);
    import(&mut list, dir.path(), true, now());
    assert!(list.crash_files.is_empty());

    std::fs::remove_dir(dir.path().join("crash_1.txt")).unwrap();
    write(
        &dir,
        "crash_1.txt",
        "2026-12-20T01:00:00Z",
        "it broke",
        BUILT,
    );
    assert!(import(&mut list, dir.path(), false, now()));
    assert_eq!(only(&list).text, "it broke");
}
