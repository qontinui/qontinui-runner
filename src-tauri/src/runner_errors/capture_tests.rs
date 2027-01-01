use tempfile::TempDir;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::Registry;

use super::*;
use crate::egress::test_support::pin;
use crate::egress::Level as Switch;
use crate::runner_errors::ledger::{Entry, State};
use crate::runner_errors::standing::{Standing, Why};

/// coord has never heard of it.
const NEW: Standing = Standing::Report(Why::New);

fn build() -> Build {
    Build {
        version: "1.0.13".into(),
        commit: "4101fb1305ccdde235e90331f3ca5cb15e5a3fd8".into(),
        id: "4101fb130-1".into(),
        clean: true,
    }
}

/// One process: what `log` logs in it goes to the recorder it returns.
fn process(dir: &TempDir) -> (Arc<Inbox>, Recorder) {
    let (inbox, receive) = Inbox::new();
    let crash_dir = dir.path().join("crashes");
    let recorder = Recorder::new(inbox.clone(), receive, build(), dir.path(), crash_dir);
    (inbox, recorder)
}

fn logging(inbox: &Arc<Inbox>, log: impl FnOnce()) {
    let subscriber = Registry::default().with(CaptureLayer::new(inbox.clone()));
    tracing::subscriber::with_default(subscriber, log);
}

fn only(recorder: &Recorder) -> &Entry {
    let [entry] = recorder.list().entries() else {
        panic!("one entry: {:?}", recorder.list().entries());
    };
    entry
}

fn saved(dir: &TempDir) -> Ledger {
    Ledger::load(&dir.path().join("runner-errors.json"), Utc::now()).unwrap()
}

#[test]
fn an_error_reaches_the_list_with_its_place_and_its_words() {
    let _pin = pin(Flow::Telemetry, Switch::On);
    let dir = TempDir::new().unwrap();
    let (inbox, mut recorder) = process(&dir);
    let line = line!() + 2;
    logging(&inbox, || {
        tracing::error!(target: "a::b", port = 9876, name = "x", "could not post {}", 7);
        tracing::warn!("not an error");
        tracing::error!(target: concat!(env!("CARGO_CRATE_NAME"), "::runner_errors::ledger"), "our own");
        tracing::error!(target: OWN_MODULES, "our own");
    });
    recorder.tick(Utc::now(), true);
    let entry = only(&recorder);
    assert_eq!(entry.target, "a::b");
    assert!(entry.file.ends_with("runner_errors/capture_tests.rs"));
    assert_eq!(entry.seen.line, Some(line));
    // what the log file shows, too
    assert_eq!(entry.text, r#"could not post 7 port=9876 name="x""#);
    assert_eq!(entry.state(&NEW), State::Waiting);
    assert_eq!(saved(&dir).entries(), recorder.list().entries());
}

#[test]
fn a_mark_is_no_part_of_the_words() {
    let dir = TempDir::new().unwrap();
    let (inbox, mut recorder) = process(&dir);
    logging(&inbox, || {
        tracing::error!(target: "a", error_of = "child", "it exited");
    });
    recorder.tick(Utc::now(), true);
    assert_eq!(only(&recorder).text, "it exited");
    assert_eq!(only(&recorder).about, Some(About::Child));
}

/// The way the `log` crate's bridge hands an event over: the target is always
/// `log`, and the real one is in a field.
#[test]
fn an_error_of_the_log_crate_keeps_its_own_place() {
    let dir = TempDir::new().unwrap();
    let (inbox, mut recorder) = process(&dir);
    logging(&inbox, || {
        let record = tracing_log::log::Record::builder()
            .args(format_args!("no window"))
            .level(tracing_log::log::Level::Error)
            .target("tao::window")
            .file(Some("src/window.rs"))
            .line(Some(5))
            .build();
        tracing_log::format_trace(&record).unwrap();
    });
    recorder.tick(Utc::now(), true);
    let entry = only(&recorder);
    assert_eq!(entry.target, "tao::window");
    assert_eq!(
        (entry.file.as_str(), entry.seen.line),
        ("src/window.rs", Some(5))
    );
    assert_eq!(entry.text, "no window");
}

#[test]
fn a_panic_is_listed_under_its_own_place() {
    let dir = TempDir::new().unwrap();
    let (inbox, mut recorder) = process(&dir);
    logging(&inbox, || {
        tracing::error!(
            target: "a",
            panic_file = "src-tauri/src/x.rs",
            panic_line = 9,
            panic_message = "it broke",
            panic_dump = "crash_1.txt",
            "PANIC at src-tauri/src/x.rs:9:1: it broke"
        );
    });
    recorder.tick(Utc::now(), true);
    let entry = only(&recorder);
    assert_eq!(
        (entry.source, entry.target.as_str()),
        (Source::Panic, "panic")
    );
    assert_eq!(
        (entry.file.as_str(), entry.seen.line),
        ("src-tauri/src/x.rs", Some(9))
    );
    assert_eq!(entry.text, "it broke");
    assert!(recorder.list().crash_files.contains("crash_1.txt"));
}

#[test]
fn a_full_queue_is_counted_and_blocks_nobody() {
    let dir = TempDir::new().unwrap();
    let (inbox, mut recorder) = process(&dir);
    let error = |n: u32| Logged {
        at: Utc::now(),
        target: "a".into(),
        file: "a.rs".into(),
        line: Some(n),
        fields: Fields::default(),
    };
    for n in 0..1_003 {
        inbox.put(error(n / 25));
    }
    recorder.tick(Utc::now(), true);
    assert_eq!(recorder.list().lost.values().sum::<u32>(), 3);
}

#[test]
fn one_call_gets_fifty_lines_a_second() {
    let dir = TempDir::new().unwrap();
    let (inbox, mut recorder) = process(&dir);
    let now = Utc::now();
    let error = |at| Logged {
        at,
        target: "a".into(),
        file: "a.rs".into(),
        line: Some(1),
        fields: Fields::default(),
    };
    for _ in 0..60 {
        inbox.put(error(now));
    }
    inbox.put(error(now + Duration::seconds(1)));
    recorder.tick(now, true);
    assert_eq!(only(&recorder).seen.count, 51);
    assert_eq!(recorder.list().lost.values().sum::<u32>(), 10);
}

#[test]
fn a_very_long_error_is_cut_before_it_is_kept() {
    let dir = TempDir::new().unwrap();
    let (inbox, mut recorder) = process(&dir);
    logging(
        &inbox,
        || tracing::error!(target: "a", "{}", "ä".repeat(20_000)),
    );
    let logged = recorder.receive.try_recv().unwrap();
    assert_eq!(logged.fields.text.chars().count(), 16_000);
    inbox.put(logged);
    recorder.tick(Utc::now(), true);
    assert_eq!(only(&recorder).text.chars().count(), 2_000);
}

/// Every other layer sees as much as before.
#[test]
fn the_layer_hides_nothing_from_the_others() {
    let (inbox, _receive) = Inbox::new();
    let filter = || tracing_subscriber::EnvFilter::new("info");
    let without = Registry::default().with(filter());
    let with = Registry::default()
        .with(filter())
        .with(CaptureLayer::new(inbox.clone()));
    assert_eq!(with.max_level_hint(), without.max_level_hint());
    assert_eq!(with.max_level_hint(), Some(LevelFilter::INFO));
}

#[test]
fn a_known_error_is_written_later_and_at_the_end_at_once() {
    let dir = TempDir::new().unwrap();
    let (inbox, mut recorder) = process(&dir);
    let error = || logging(&inbox, || tracing::error!(target: "a", "it broke"));
    let now = Utc::now();
    let count = || saved(&dir).entries()[0].seen.count;
    error();
    recorder.tick(now, false);
    assert_eq!(count(), 1);
    error();
    recorder.tick(now + Duration::seconds(29), false);
    assert_eq!(count(), 1);
    recorder.tick(now + Duration::seconds(30), false);
    assert_eq!(count(), 2);
    error();
    recorder.tick(now + Duration::seconds(31), true);
    assert_eq!(count(), 3);
}

#[test]
fn a_dirty_build_and_a_switched_off_one_send_nothing() {
    let dirty = Build {
        clean: false,
        ..build()
    };
    let _on = pin(Flow::Telemetry, Switch::On);
    assert_eq!(sendable(&dirty), Sendable::Never);
    assert_eq!(sendable(&build()), Sendable::Yes);
    drop(_on);
    let _off = pin(Flow::Telemetry, Switch::Off);
    assert_eq!(sendable(&build()), Sendable::Never);
    // Not read yet is neither.
    assert_eq!(may_be_sent(true, None), Sendable::NotYetKnown);
    assert_eq!(may_be_sent(false, None), Sendable::Never);
}

/// The successor of an upgrade starts while the old runner still lives.
#[test]
fn two_processes_of_one_instance_lose_nothing() {
    let _pin = pin(Flow::Telemetry, Switch::On);
    let dir = TempDir::new().unwrap();
    let now = Utc::now();
    let (old_inbox, mut old) = process(&dir);
    let (new_inbox, mut new) = process(&dir);
    let error = |inbox| logging(inbox, || tracing::error!(target: "a", "it broke"));
    error(&old_inbox);
    old.tick(now, true);

    // not the owner: it writes a part, and the next write adds to it
    error(&new_inbox);
    new.tick(now, true);
    error(&new_inbox);
    error(&new_inbox);
    new.tick(now, true);
    assert_eq!(new.trouble(), Some(Trouble::OtherProcess));
    assert_eq!(saved(&dir).entries()[0].seen.count, 1);
    let files = || std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(files(), 3, "the list, its lock and one part");
    old.tick(now, true);
    assert_eq!(only(&old).seen.count, 4);
    old.tick(now, true);
    assert_eq!(only(&old).seen.count, 4);

    // the old one ends, and the new one owns the list
    drop(old);
    error(&new_inbox);
    new.tick(now, true);
    assert_eq!(only(&new).seen.count, 5);
    assert_eq!(saved(&dir).entries()[0].seen.count, 5);
    assert_eq!(files(), 2, "the list and its lock");
    assert_eq!(new.trouble(), None);
}

/// The disk fails for a moment: nothing takes the place of the list, and what
/// was seen meanwhile is added to it.
#[test]
fn a_list_that_cannot_be_read_now_is_read_later() {
    let dir = TempDir::new().unwrap();
    let now = Utc::now();
    let file = dir.path().join("runner-errors.json");
    std::fs::create_dir(&file).unwrap();
    let (inbox, mut recorder) = process(&dir);
    let error = || logging(&inbox, || tracing::error!(target: "a", "it broke"));
    error();
    recorder.tick(now, true);
    assert!(matches!(recorder.trouble(), Some(Trouble::Failed(_))));
    assert!(recorder.own_list().is_none());
    assert!(file.is_dir());

    std::fs::remove_dir(&file).unwrap();
    error();
    recorder.tick(now, true);
    assert_eq!(recorder.trouble(), None);
    assert_eq!(only(&recorder).seen.count, 2);
    assert_eq!(saved(&dir).entries()[0].seen.count, 2);
}

#[test]
fn a_list_that_could_not_be_written_is_written_later() {
    let dir = TempDir::new().unwrap();
    let now = Utc::now();
    let (inbox, mut recorder) = process(&dir);
    let error = || logging(&inbox, || tracing::error!(target: "a", "it broke"));
    error();
    recorder.tick(now, true);
    // A folder in the place of the file.
    let file = dir.path().join("runner-errors.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    error();
    recorder.tick(now, true);
    assert!(matches!(recorder.trouble(), Some(Trouble::Failed(_))));

    std::fs::remove_dir(&file).unwrap();
    // Nothing new is logged: what is not on the disk yet is reason enough.
    recorder.tick(now, true);
    assert_eq!(recorder.trouble(), None);
    assert_eq!(saved(&dir).entries()[0].seen.count, 2);
}

fn endings(dir: &TempDir, ending: &str) -> usize {
    let files = std::fs::read_dir(dir.path()).unwrap();
    let paths = files.map(|file| file.unwrap().path());
    paths
        .filter(|p| p.extension().is_some_and(|e| e == ending))
        .count()
}

#[test]
fn a_part_that_is_no_list_is_looked_at_once() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("runner-errors.7.json"), "{}").unwrap();
    let (_inbox, mut recorder) = process(&dir);
    recorder.tick(Utc::now(), true);
    assert!(!dir.path().join("runner-errors.7.json").exists());
    assert_eq!(endings(&dir, "unreadable"), 1);
}

fn crash_file(dir: &TempDir, name: &str, at: DateTime<Utc>) {
    let crashes = dir.path().join("crashes");
    std::fs::create_dir_all(&crashes).unwrap();
    let text = format!(
        "Timestamp: {}\n=== PANIC LOCATION ===\nsrc/x.rs:9:1\n=== PANIC MESSAGE ===\nit broke\n\
         === ENVIRONMENT ===\n",
        at.to_rfc3339()
    );
    std::fs::write(crashes.join(name), text).unwrap();
}

/// Its event is still in the queue when the crash files are read.
#[test]
fn a_panic_before_the_first_look_counts_once() {
    let dir = TempDir::new().unwrap();
    let now = Utc::now();
    crash_file(&dir, "crash_1.txt", now);
    let (inbox, mut recorder) = process(&dir);
    logging(&inbox, || {
        tracing::error!(
            panic_file = "src/x.rs",
            panic_line = 9,
            panic_message = "it broke",
            panic_dump = "crash_1.txt",
            "PANIC"
        );
    });
    recorder.tick(now, true);
    assert_eq!(only(&recorder).seen.count, 1);
}

/// Also when the runner has already met an error.
#[test]
fn the_first_look_leaves_old_crashes_out() {
    let dir = TempDir::new().unwrap();
    let now = Utc::now();
    crash_file(&dir, "crash_1.txt", now - Duration::days(30));
    let (inbox, mut recorder) = process(&dir);
    logging(&inbox, || tracing::error!(target: "a", "it fell"));
    recorder.tick(now, true);
    assert_eq!(only(&recorder).text, "it fell");
}

/// Of this computer and of the organisation that receives the reports.
#[test]
fn both_switches_decide_what_may_ever_be_sent() {
    let verdict = |allowed, source| EgressVerdict { allowed, source };
    let on = verdict(true, LevelSource::Profile);
    let off = verdict(false, LevelSource::Profile);
    let unread = verdict(false, LevelSource::Unknown);
    for (here, there, may) in [
        (on, None, Some(true)),
        (on, Some(on), Some(true)),
        (on, Some(off), Some(false)),
        (off, Some(on), Some(false)),
        (unread, Some(off), Some(false)),
        (on, Some(unread), None),
        (unread, None, None),
    ] {
        assert_eq!(both(here, there), may, "{here:?} {there:?}");
    }
}

/// Before READY the runner failed to start its executor; after it, what the
/// user runs in it failed.
#[test]
fn a_line_of_the_executor_is_the_users_once_it_is_ready() {
    use crate::executor::output::OutputProcessor;
    for (ready, about) in [(false, None), (true, Some(About::Child))] {
        for line in [
            "[error  ] it broke",
            "[critical] it broke",
            "Error: it broke",
        ] {
            let dir = TempDir::new().unwrap();
            let (inbox, mut recorder) = process(&dir);
            logging(&inbox, || OutputProcessor::log_python_stderr(line, ready));
            recorder.tick(Utc::now(), true);
            assert_eq!(only(&recorder).about, about, "{line}");
        }
    }
}

/// What the harvest finds before the list is read waits for it.
#[test]
fn the_end_of_the_run_before_waits_for_the_list() {
    let dir = TempDir::new().unwrap();
    let now = Utc::now();
    let (_inbox, mut recorder) = process(&dir);
    recorder.ended = Some(Ended {
        began: now - Duration::hours(1),
        found: now,
        build: Some(build()),
        exception: None,
        allocation_failed: true,
    });
    recorder.tick(now, false);
    assert_eq!(only(&recorder).source, Source::Crash);
    assert_eq!(saved(&dir).entries().len(), 1);
    recorder.tick(now, true);
    assert_eq!(only(&recorder).seen.count, 1);
}

/// The disk is full while a part is taken in, and the runner ends.
#[test]
fn a_part_is_kept_until_the_list_is_written() {
    let dir = TempDir::new().unwrap();
    let now = Utc::now();
    let (_owner_inbox, mut owner) = process(&dir);
    owner.tick(now, true);
    let (inbox, mut other) = process(&dir);
    logging(&inbox, || tracing::error!(target: "a", "it broke"));
    other.tick(now, true);

    // A folder in the place of the file.
    let file = dir.path().join("runner-errors.json");
    let _ = std::fs::remove_file(&file);
    std::fs::create_dir(&file).unwrap();
    owner.tick(now, true);
    assert_eq!(only(&owner).seen.count, 1);
    // the same process writes a second part under the same name
    logging(&inbox, || tracing::error!(target: "a", "it broke"));
    other.tick(now, true);
    owner.tick(now, true);
    assert_eq!(only(&owner).seen.count, 2);
    assert_eq!(endings(&dir, "taken"), 2);
    drop((owner, other));

    std::fs::remove_dir(&file).unwrap();
    for _ in 0..2 {
        let (_inbox, mut next) = process(&dir);
        next.tick(now, true);
        assert_eq!(only(&next).seen.count, 2);
    }
    let files = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(files, 2, "the list and its lock");
}

/// Nothing else happens in the run that finds it.
#[test]
fn a_list_with_unknown_entries_is_copied_once() {
    let dir = TempDir::new().unwrap();
    let now = Utc::now();
    let (inbox, mut first) = process(&dir);
    logging(&inbox, || tracing::error!(target: "a", "it broke"));
    first.tick(now, true);
    drop(first);
    let file = dir.path().join("runner-errors.json");
    let text = std::fs::read_to_string(&file).unwrap();
    let unknown = text.replace(r#""source":"log""#, r#""source":"satellite""#);
    assert_ne!(unknown, text);
    std::fs::write(&file, unknown).unwrap();
    for start in 0..3 {
        let (_inbox, mut recorder) = process(&dir);
        recorder.tick(now + Duration::seconds(start), false);
        assert_eq!(recorder.list().left_out.unwrap().at, now);
    }
    let files = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(files, 3, "the list, its lock and one copy");
}
