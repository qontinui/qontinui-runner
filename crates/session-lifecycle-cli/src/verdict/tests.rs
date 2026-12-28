//! The at-stop verdict's gate cells. Every read goes through a fake: no test
//! touches the network, the runner or `/proc`.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;

use serde_json::json;
use session_lifecycle::{
    Activity, Custody, CustodyAxis, Declared, Dial, FinishKind, HostCaps, Latch, Mode, OwnedAxis,
    PaneKind, PaneShape, Parked, SelfConts, Timestamp, Tri,
};

use super::assemble::*;
use super::drain::{
    classify_drain, is_own_hold, proven_single_tenant, read_drain, DRAIN_PATH,
    OWN_HOLD_MULTI_TENANT,
};
use super::host::{
    custody_read, host_extra_axes, host_narrowings, session_proof, transcript_stamp,
};
use super::*;
use crate::coord::credential::Bearer;
use crate::coord::http::fake;
use crate::runner::{parse_session_row, OpenSession, SessionRow};
use crate::witness::State;

const NOW_MS: i64 = 1_800_000_000_000;
const MIN: u64 = 60_000;
const PREP: &str = "p1";
const SESS: &str = "0b5e6c3a-1111-4222-8333-944455556666";
const TERM: &str = "4ee3883d-161f-4124-ac80-6486b7b9edfd";

fn now() -> Timestamp {
    Timestamp(u64::try_from(NOW_MS).unwrap())
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "verdict-test-{tag}-{}-{}",
        std::process::id(),
        crate::paste::now_ms()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    // The journal refuses a group- or other-writable directory, so the mode
    // must not depend on the umask of whoever runs the tests.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    d
}

/// Every kernel axis this host does not read yet, filled as a clean finished
/// session's (the kernel testkit's `closable`).
fn all_axes() -> ExtraAxes {
    let n = now();
    ExtraAxes {
        activity: Some(Activity::Idle {
            since_turn_end: Timestamp(n.0 - 30 * MIN),
            grace_from: Timestamp(n.0 - 30 * MIN),
        }),
        selfcont: Some(SelfConts::Known(vec![])),
        parked: Some(Parked::None),
        work: Some(Declared::Finished {
            at: Timestamp(n.0 - 40 * MIN),
            kind: FinishKind::Done,
            items: vec![],
        }),
        owned: Some(OwnedAxis::Known),
        revived: Some(Tri::False),
        mode: Some(Mode::Unattended),
        pane_kind: Some(PaneKind::Terminal),
        close_dial: Some(Dial::On),
        latch: Some(Latch::Clear),
    }
}

/// I3, I4, I5 and I7 read True (the real host evaluates none of them).
fn all_narrowings() -> Narrowings {
    Narrowings {
        i3: Some(Tri::True),
        i4: Some(Tri::True),
        i5: Some(Tri::True),
        i7: Some(Tri::True),
    }
}

/// A session whose every read succeeded and whose guard is True.
fn good_reads() -> SessionReads {
    SessionReads {
        transcript: Ok(TranscriptStamp {
            path: "/c/projects/x/s.jsonl".into(),
            bytes: 10,
            last_record: Some(LastRecord::Uuid {
                uuid: "u".into(),
                timestamp: Some("t".into()),
                complete: true,
            }),
        }),
        composer: ComposerRead {
            state: State::Clear,
            reason: "blank_input_cursor_at_start".into(),
            input: None,
            input_absent: None,
        },
        proc: Ok(ProcStamp {
            pid: 11,
            proc_start: 111,
            start_ms: Some(1),
            config_dir: Some("/c".into()),
            cc_version: Some("2.1.0".into()),
            pane_shape: Some(PaneShape::Holder),
        }),
        custody: Ok(CustodyRead {
            axis: CustodyAxis::Known(vec![(
                "/w".into(),
                Custody::Clean {
                    evidence: "e".into(),
                },
            )]),
            evidence: "/w clean".into(),
        }),
        host_caps: Ok(HostCaps::INTERIM),
        extra: all_axes(),
        narrowings: all_narrowings(),
    }
}

fn finished_row() -> SessionRow {
    SessionRow {
        finished: true,
        coord_session_id: Some("c0".into()),
        coord_status: Some("finished".into()),
        coord_unobserved_reason: None,
    }
}

struct Fake {
    calls: Cell<usize>,
    sessions: Result<Vec<OpenSession>, String>,
    rows: HashMap<String, Result<SessionRow, String>>,
    drain: DrainRead,
    reads: HashMap<String, SessionReads>,
}

impl Fake {
    fn one(reads: SessionReads) -> Fake {
        Fake {
            calls: Cell::new(0),
            sessions: Ok(vec![OpenSession {
                claude_session_id: SESS.into(),
                terminal_id: TERM.into(),
            }]),
            rows: HashMap::from([(SESS.to_string(), Ok(finished_row()))]),
            drain: DrainRead::Clear,
            reads: HashMap::from([(SESS.to_string(), reads)]),
        }
    }
    fn tick(&self) {
        self.calls.set(self.calls.get() + 1);
    }
}

impl AtStopReads for Fake {
    fn device_id(&self) -> Result<String, String> {
        self.tick();
        Ok("dev-1".into())
    }
    fn open_sessions(&self) -> Result<Vec<OpenSession>, String> {
        self.tick();
        self.sessions.clone()
    }
    fn session_row(&self, id: &str) -> Result<SessionRow, String> {
        self.tick();
        self.rows
            .get(id)
            .cloned()
            .unwrap_or_else(|| Err("unscripted".into()))
    }
    fn drain(&self, _prepare_id: &str) -> DrainRead {
        self.tick();
        self.drain.clone()
    }
    fn session(&self, s: &OpenSession) -> SessionReads {
        self.tick();
        self.reads
            .get(&s.claude_session_id)
            .cloned()
            .unwrap_or_else(good_reads)
    }
}

/// The future leased-inclusive door.
struct FutureDoor(u64);

impl PendingCount for FutureDoor {
    fn pending_count(&self, _c: &str, _r: Option<&str>) -> PendingRead {
        PendingRead::Read { count: self.0 }
    }
}

/// Records rescues; never touches disk.
#[derive(Default)]
struct Recorder(std::cell::RefCell<Vec<(String, String)>>);

impl Rescuer for Recorder {
    fn rescue(&self, id: &str, text: &str) -> Result<String, String> {
        self.0.borrow_mut().push((id.into(), text.into()));
        Ok(format!("/snap/{id}"))
    }
}

fn run(fake: &Fake, pending: &dyn PendingCount) -> Manifest {
    run_at_stop(PREP, fake, pending, &Recorder::default(), NOW_MS)
}

fn only(m: &Manifest) -> &SessionVerdict {
    assert_eq!(m.sessions.len(), 1, "{m:#?}");
    &m.sessions[0]
}

fn has_reason(v: &SessionVerdict, needle: &str) -> bool {
    v.reasons.iter().any(|r| r.contains(needle))
}

// --- the seam: today's coord refuses, a future door clears ---------------

#[test]
fn todays_pending_count_is_unknown_so_a_true_guard_is_still_not_cleared() {
    let fake = Fake::one(good_reads());
    let m = run(&fake, &CoordPendingCount);
    let v = only(&m);
    // The guard itself is True: every conjunct reads true.
    assert!(
        v.guards.iter().all(|g| g.value == "true"),
        "{:#?}",
        v.guards
    );
    assert_eq!(v.verdict, Verdict::NotCleared);
    assert_eq!(v.reasons.len(), 1, "{:?}", v.reasons);
    assert!(has_reason(v, "Phase 112"), "{:?}", v.reasons);
    assert!(has_reason(v, "leased"), "{:?}", v.reasons);
    assert_eq!(m.exit_code, 3);
    assert_eq!(m.summary.not_cleared, 1);
}

#[test]
fn a_future_door_answering_zero_clears() {
    let fake = Fake::one(good_reads());
    let m = run(&fake, &FutureDoor(0));
    let v = only(&m);
    assert_eq!(v.verdict, Verdict::Cleared, "{:?}", v.reasons);
    assert!(v.reasons.is_empty());
    assert_eq!(m.exit_code, 0);
    assert_eq!(m.summary.cleared, 1);
}

#[test]
fn a_pending_message_refuses() {
    let m = run(&Fake::one(good_reads()), &FutureDoor(2));
    let v = only(&m);
    assert_eq!(v.verdict, Verdict::NotCleared);
    assert!(has_reason(v, "2 pending coord message(s)"));
}

#[test]
fn the_fold_needs_a_true_guard_every_stamp_and_no_refusal() {
    assert_eq!(fold(&Tri::True, true, 0), Verdict::Cleared);
    assert_eq!(fold(&Tri::True, false, 0), Verdict::NotCleared);
    assert_eq!(fold(&Tri::True, true, 1), Verdict::NotCleared);
    assert_eq!(fold(&Tri::False, true, 0), Verdict::NotCleared);
    assert_eq!(fold(&Tri::unknown("x", "y"), true, 0), Verdict::NotCleared);
}

// --- each stamp unreadable in turn ----------------------------------------

#[test]
fn each_unreadable_stamp_refuses_and_is_named() {
    type Spoil = fn(&mut SessionReads);
    let cells: [(&str, Spoil); 5] = [
        ("transcript stamp UNKNOWN", |r| {
            r.transcript = Err("no transcript".into())
        }),
        ("composer UNKNOWN", |r| {
            r.composer = ComposerRead {
                state: State::Unknown,
                reason: "no_composer".into(),
                input: None,
                input_absent: None,
            }
        }),
        ("(pid, procStart) UNKNOWN", |r| {
            r.proc = Err("no /proc".into())
        }),
        ("custody UNKNOWN", |r| {
            r.custody = Err(super::host::NO_CUSTODY_ADAPTER.into())
        }),
        ("I1 unreadable", |r| {
            r.host_caps = Err("/health: down".into())
        }),
    ];
    for (needle, spoil) in cells {
        let mut r = good_reads();
        spoil(&mut r);
        let m = run(&Fake::one(r), &FutureDoor(0));
        let v = only(&m);
        assert_eq!(v.verdict, Verdict::NotCleared, "{needle}");
        assert!(has_reason(v, needle), "{needle}: {:?}", v.reasons);
        assert_eq!(m.exit_code, 3, "{needle}");
    }
}

#[test]
fn the_real_host_reads_custody_as_unknown_and_says_why() {
    // The function HostReads::session builds its custody stamp from.
    match custody_read() {
        Err(e) => assert!(e.contains("no porcelain/custody adapter"), "{e}"),
        Ok(c) => panic!("custody is read on this host now: {c:?}; update the verdict"),
    }
    let mut r = good_reads();
    r.custody = custody_read();
    let v = run(&Fake::one(r), &FutureDoor(0));
    assert!(has_reason(only(&v), "custody UNKNOWN"));
}

#[test]
fn an_unreadable_finish_row_is_included_not_dropped() {
    let mut fake = Fake::one(good_reads());
    fake.rows
        .insert(SESS.into(), Err("GET /sessions/x: http 503".into()));
    let m = run(&fake, &FutureDoor(0));
    let v = only(&m);
    assert_eq!(v.verdict, Verdict::NotCleared);
    assert!(has_reason(v, "finished-ness unreadable"));
    assert_eq!(v.finished, json!("unknown: GET /sessions/x: http 503"));
}

#[test]
fn an_unfinished_session_is_skipped_and_counted_and_none_left_exits_zero() {
    let mut fake = Fake::one(good_reads());
    let mut row = finished_row();
    row.finished = false;
    fake.rows.insert(SESS.into(), Ok(row));
    let m = run(&fake, &CoordPendingCount);
    assert!(m.sessions.is_empty());
    assert_eq!(m.not_finished, 1);
    assert_eq!(m.exit_code, 0);
    assert!(m.note.as_deref().unwrap().contains("no finished session"));
}

#[test]
fn an_unreadable_session_list_exits_five_and_claims_nothing() {
    let mut fake = Fake::one(good_reads());
    fake.sessions = Err("GET /control/sessions/info: transport: refused".into());
    let m = run(&fake, &FutureDoor(0));
    assert_eq!(m.exit_code, 5);
    assert!(m.sessions.is_empty());
    assert_eq!(m.summary, Summary::default());
    assert!(m
        .error
        .as_deref()
        .unwrap()
        .contains("nothing is claimed cleared"));
}

#[test]
fn an_invalid_prepare_id_is_refused_before_any_read() {
    for bad in ["", "a/b", "x y", &"z".repeat(57)] {
        let fake = Fake::one(good_reads());
        let m = run_at_stop(bad, &fake, &FutureDoor(0), &Recorder::default(), NOW_MS);
        assert_eq!(m.exit_code, 2, "{bad:?}");
        assert_eq!(fake.calls.get(), 0, "{bad:?} read something");
    }
}

// --- I8: the drain ---------------------------------------------------------

#[test]
fn a_foreign_drain_refuses_and_the_own_hold_passes_i8() {
    let i8 = |v: &SessionVerdict| {
        v.guards
            .iter()
            .find(|g| g.id == "I8")
            .map(|g| g.value.clone())
            .unwrap()
    };
    let mut fake = Fake::one(good_reads());
    fake.drain = DrainRead::Foreign {
        reason: "runner rebuild".into(),
        until: None,
    };
    let m = run(&fake, &FutureDoor(0));
    let v = only(&m);
    assert_eq!(v.verdict, Verdict::NotCleared);
    assert_eq!(i8(v), "false");
    assert!(has_reason(v, "runner rebuild"));

    // Own hold on a device proven single-tenant: I8 passes.
    fake.drain = DrainRead::OwnHold {
        reason: "restart-hold:p1: prepare".into(),
        single_tenant: true,
    };
    let m = run(&fake, &FutureDoor(0));
    let v = only(&m);
    assert_eq!(i8(v), "true");
    assert_eq!(v.verdict, Verdict::Cleared, "{:?}", v.reasons);

    // Own hold anywhere else: the merged wire may hide a shorter foreign
    // drain, so I8 is UNKNOWN.
    fake.drain = DrainRead::OwnHold {
        reason: "restart-hold:p1: prepare".into(),
        single_tenant: false,
    };
    let m = run(&fake, &FutureDoor(0));
    let v = only(&m);
    assert_eq!(v.verdict, Verdict::NotCleared);
    assert!(i8(v).starts_with("unknown"), "{}", i8(v));
    assert!(has_reason(v, OWN_HOLD_MULTI_TENANT), "{:?}", v.reasons);

    fake.drain = DrainRead::Unknown {
        reason: "no coord credential".into(),
    };
    let m = run(&fake, &FutureDoor(0));
    let v = only(&m);
    assert_eq!(v.verdict, Verdict::NotCleared);
    assert!(i8(v).starts_with("unknown"), "{}", i8(v));
    assert!(has_reason(v, "drain UNKNOWN"));
}

#[test]
fn the_drain_wire_is_classified_against_this_prepare_id() {
    let c = |b| classify_drain(&b, PREP, false);
    assert_eq!(
        classify_drain(
            &json!({"state": "drained", "reason": "restart-hold:p1: x"}),
            PREP,
            true
        ),
        DrainRead::OwnHold {
            reason: "restart-hold:p1: x".into(),
            single_tenant: true
        }
    );
    assert_eq!(
        c(json!({"state": "clear", "device_id": "d"})),
        DrainRead::Clear
    );
    assert!(matches!(
        c(json!({"state": "drained", "reason": "restart-hold:p1: rebuild", "until": "t"})),
        DrainRead::OwnHold { .. }
    ));
    // `p1` is not `p10`: the separator is required.
    assert!(matches!(
        c(json!({"state": "drained", "reason": "restart-hold:p10: rebuild"})),
        DrainRead::Foreign { .. }
    ));
    assert!(matches!(
        c(json!({"state": "drained", "reason": "operator: rebuild"})),
        DrainRead::Foreign { .. }
    ));
    assert!(matches!(
        c(json!({"state": "drained"})),
        DrainRead::Foreign { .. }
    ));
    assert!(matches!(
        c(json!({"state": "unreadable"})),
        DrainRead::Unknown { .. }
    ));
    assert!(matches!(c(json!({})), DrainRead::Unknown { .. }));
    assert!(is_own_hold("restart-hold:p1", PREP));
    assert!(!is_own_hold("xrestart-hold:p1:", PREP));
}

#[test]
fn the_drain_read_is_one_get_and_an_absent_route_is_unknown() {
    let bearers = vec![Bearer::new("t1", "tok1"), Bearer::new("t2", "tok2")];
    let key = format!("GET {DRAIN_PATH}");

    let coord = fake::Coord::default();
    coord.on(&format!("{key}@t1"), 401, None);
    coord.on(&format!("{key}@t2"), 200, Some(json!({"state": "clear"})));
    assert_eq!(read_drain(&coord, &bearers, PREP, false), DrainRead::Clear);
    assert_eq!(coord.called("GET "), 2);
    assert_eq!(coord.calls.borrow().len(), 2, "only GETs");

    let coord = fake::Coord::default();
    coord.on(&key, 404, None);
    match read_drain(&coord, &bearers, PREP, false) {
        DrainRead::Unknown { reason } => assert!(reason.contains("door_absent"), "{reason}"),
        other => panic!("{other:?}"),
    }

    assert!(matches!(
        read_drain(&fake::Coord::default(), &[], PREP, false),
        DrainRead::Unknown { .. }
    ));
}

// --- composer rescue -------------------------------------------------------

#[test]
fn a_draft_is_rescued_owner_only_an_unknown_with_text_is_rescued_clear_is_not() {
    let dir = tmp("rescue");
    let rescuer = DraftRescuer {
        lifecycle_dir: Ok(dir.clone()),
        now_unix: 1_000,
    };
    let with = |state, input: Option<&str>| {
        let mut r = good_reads();
        r.composer = ComposerRead {
            state,
            reason: "r".into(),
            input: input.map(str::to_string),
            input_absent: None,
        };
        r
    };

    // Draft.
    let m = run_at_stop(
        PREP,
        &Fake::one(with(State::Draft, Some("half a thought"))),
        &FutureDoor(0),
        &rescuer,
        NOW_MS,
    );
    let v = only(&m);
    assert_eq!(v.verdict, Verdict::NotCleared);
    assert!(has_reason(v, "G6"));
    let p = PathBuf::from(v.stamps.composer.snapshot.clone().unwrap());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "half a thought");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    std::fs::remove_file(&p).unwrap();

    // Unknown, with text on the located input rows.
    let m = run_at_stop(
        PREP,
        &Fake::one(with(State::Unknown, Some("ambiguous text"))),
        &FutureDoor(0),
        &rescuer,
        NOW_MS,
    );
    let v = only(&m);
    let p = PathBuf::from(v.stamps.composer.snapshot.clone().unwrap());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "ambiguous text");
    assert_eq!(v.stamps.composer.snapshot_truncated, Some(false));
    std::fs::remove_file(&p).unwrap();

    // Unknown, nothing renderable.
    let m = run_at_stop(
        PREP,
        &Fake::one(with(State::Unknown, None)),
        &FutureDoor(0),
        &rescuer,
        NOW_MS,
    );
    assert_eq!(only(&m).stamps.composer.snapshot, None);
    assert!(only(&m)
        .stamps
        .composer
        .snapshot_absent_reason
        .as_deref()
        .unwrap()
        .contains("nothing renderable"));

    // Clear: nothing kept.
    let m = run_at_stop(
        PREP,
        &Fake::one(with(State::Clear, None)),
        &FutureDoor(0),
        &rescuer,
        NOW_MS,
    );
    assert_eq!(only(&m).stamps.composer.snapshot, None);
    assert!(only(&m)
        .stamps
        .composer
        .snapshot_absent_reason
        .as_deref()
        .unwrap()
        .contains("Clear"));
    assert_eq!(only(&m).verdict, Verdict::Cleared);
    let left: Vec<_> = std::fs::read_dir(dir.join("drafts"))
        .map(|d| d.flatten().collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_rescue_is_recorded_and_refuses() {
    let rescuer = DraftRescuer {
        lifecycle_dir: Err("HOME is unset".into()),
        now_unix: 1,
    };
    let mut r = good_reads();
    r.composer = ComposerRead {
        state: State::Unknown,
        reason: "ambiguous_composer".into(),
        input: Some("x".into()),
        input_absent: None,
    };
    let m = run_at_stop(PREP, &Fake::one(r), &FutureDoor(0), &rescuer, NOW_MS);
    let v = only(&m);
    assert_eq!(v.verdict, Verdict::NotCleared);
    assert_eq!(
        v.stamps.composer.rescue_error.as_deref(),
        Some("HOME is unset")
    );
    assert!(has_reason(v, "draft snapshot failed"));
}

#[test]
fn an_unknown_snapshot_is_bounded_on_a_char_boundary() {
    let big = "\u{e9}".repeat(crate::act::remedy::MAX_DRAFT_BYTES);
    let rec = Recorder::default();
    let mut r = good_reads();
    r.composer = ComposerRead {
        state: State::Unknown,
        reason: "ambiguous_composer".into(),
        input: Some(big),
        input_absent: None,
    };
    let m = run_at_stop(PREP, &Fake::one(r), &FutureDoor(0), &rec, NOW_MS);
    assert_eq!(only(&m).stamps.composer.snapshot_truncated, Some(true));
    let kept = &rec.0.borrow()[0].1;
    assert!(kept.len() <= crate::act::remedy::MAX_DRAFT_BYTES);
    assert!(kept.chars().all(|c| c == '\u{e9}'));
}

// --- read-only, no journal reuse ------------------------------------------

/// The module's own (non-test) sources.
const SOURCES: [(&str, &str); 4] = [
    ("mod.rs", include_str!("mod.rs")),
    ("assemble.rs", include_str!("assemble.rs")),
    ("drain.rs", include_str!("drain.rs")),
    ("host.rs", include_str!("host.rs")),
];

#[test]
fn the_verdict_calls_no_write_door() {
    // The runner's and coord's write doors, by name: none is reachable from
    // here. (AtStopReads itself has no write method.)
    for door in [
        "write_terminal",
        "delete_terminal",
        "post_json",
        "set_finished",
        "resume_sessions",
        "submit(",
        "act::paste",
        "Method::Post",
        "Method::Delete",
        "acquire_session_lease",
        "release_session_lease",
        "typed_exit",
        "remedy::revive",
        "revive(",
    ] {
        for (name, src) in SOURCES {
            assert!(!src.contains(door), "{name} names write door {door}");
        }
    }
}

#[test]
fn the_verdict_cannot_reach_the_journal() {
    for (name, src) in SOURCES {
        for word in ["journal::", "Journal"] {
            assert!(!src.contains(word), "{name} names {word}");
        }
    }
}

#[test]
fn a_planted_cleared_journal_entry_changes_nothing() {
    let dir = tmp("journal");
    let j = crate::act::journal::Journal::at(&dir, "dev-1").unwrap();
    j.append(
        1,
        "verdict.cleared",
        "op-0",
        Some(TERM),
        Some(SESS),
        json!({"verdict": "cleared", "prepare_id": PREP}),
    )
    .unwrap();
    let rescuer = DraftRescuer {
        lifecycle_dir: Ok(dir.clone()),
        now_unix: 1,
    };
    let m = run_at_stop(
        PREP,
        &Fake::one(good_reads()),
        &CoordPendingCount,
        &rescuer,
        NOW_MS,
    );
    assert_eq!(only(&m).verdict, Verdict::NotCleared);
    assert_eq!(m.exit_code, 3);
    let _ = std::fs::remove_dir_all(&dir);
}

// --- the manifest ----------------------------------------------------------

#[test]
fn the_manifest_carries_the_contracted_keys() {
    let m = run(&Fake::one(good_reads()), &CoordPendingCount);
    let v = serde_json::to_value(&m).unwrap();
    for k in [
        "prepare_id",
        "evaluated_at",
        "device_id",
        "sessions",
        "summary",
    ] {
        assert!(v.get(k).is_some(), "{k}");
    }
    let s = &v["sessions"][0];
    for k in [
        "claude_session_id",
        "terminal_id",
        "coord_session_id",
        "verdict",
        "reasons",
        "guards",
        "stamps",
    ] {
        assert!(s.get(k).is_some(), "{k}");
    }
    assert_eq!(s["verdict"], "not_cleared");
    assert_eq!(s["stamps"]["pending_count"]["state"], "unknown");
    assert_eq!(s["stamps"]["transcript"]["state"], "read");
    assert_eq!(s["stamps"]["transcript"]["last_record"]["uuid"], "u");
    assert_eq!(s["stamps"]["proc"]["pid"], 11);
    assert_eq!(s["stamps"]["proc"]["proc_start"], 111);
    assert_eq!(s["stamps"]["composer"]["state"], "Clear");
    assert_eq!(s["stamps"]["custody"]["evidence"], "/w clean");
    assert_eq!(v["summary"], json!({"cleared": 0, "not_cleared": 1}));
}

#[test]
fn the_real_assembly_of_nothing_read_is_unknown_everywhere() {
    // What the real host hands the kernel today: no extra axes, custody
    // unread. The guard cannot be True.
    let mut r = good_reads();
    r.extra = ExtraAxes::default();
    r.custody = Err(super::host::NO_CUSTODY_ADAPTER.into());
    let a = assemble(SESS, now(), Some(&finished_row()), &r, &DrainRead::Clear);
    let report = session_lifecycle::evaluate_guard(&a.state, &[], &a.dials, a.host, now());
    assert!(!report.verdict().is_true());
    assert!(a.dials.close == Dial::Unknown);
}

// --- the transcript stamp --------------------------------------------------

#[test]
fn the_transcript_stamp_names_the_last_record_and_never_its_content() {
    let dir = tmp("ts");
    let p = dir.join("s.jsonl");
    std::fs::write(
        &p,
        "{\"uuid\":\"a\",\"timestamp\":\"t0\",\"message\":\"first\"}\n\
         {\"uuid\":\"b\",\"timestamp\":\"t1\",\"message\":\"SECRET\"}\n",
    )
    .unwrap();
    let s = transcript_stamp(&p).unwrap();
    assert_eq!(s.bytes, std::fs::metadata(&p).unwrap().len());
    assert_eq!(
        s.last_record,
        Some(LastRecord::Uuid {
            uuid: "b".into(),
            timestamp: Some("t1".into()),
            complete: true
        })
    );
    assert!(!serde_json::to_string(&s).unwrap().contains("SECRET"));

    // No uuid: the line's sha256. A last line longer than the first window.
    let long = format!("{{\"x\":\"{}\"}}", "y".repeat(300 * 1024));
    std::fs::write(&p, format!("{{\"uuid\":\"a\"}}\n{long}")).unwrap();
    let s = transcript_stamp(&p).unwrap();
    match s.last_record {
        Some(LastRecord::Digest { sha256, complete }) => {
            assert_eq!(sha256.len(), 64);
            assert!(!complete);
        }
        other => panic!("{other:?}"),
    }

    std::fs::write(&p, "").unwrap();
    assert_eq!(transcript_stamp(&p).unwrap().last_record, None);
    assert!(transcript_stamp(&dir.join("absent.jsonl")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

// --- the runner's finish row -----------------------------------------------

#[test]
fn the_finish_row_parses_and_absent_is_not_unfinished() {
    let r = parse_session_row(&json!({
        "success": true,
        "session": {"claudeSessionId": SESS, "finishedAt": "2026-12-16T00:00:00Z"},
        "coord": {"observed": {"sessionStatus": "finished", "coordSessionId": "c1"}},
    }))
    .unwrap();
    assert!(r.finished);
    assert_eq!(r.coord_status.as_deref(), Some("finished"));
    assert_eq!(r.coord_session_id.as_deref(), Some("c1"));

    let r = parse_session_row(&json!({
        "session": {"finishedAt": null},
        "coord": {"observed": null, "observedReason": "coord unreachable"},
    }))
    .unwrap();
    assert!(!r.finished);
    assert_eq!(r.coord_status, None);
    assert_eq!(
        r.coord_unobserved_reason.as_deref(),
        Some("coord unreachable")
    );

    assert!(parse_session_row(&json!({"session": {}, "coord": {"observed": null}})).is_err());
    assert!(parse_session_row(&json!({"coord": {"observed": null}})).is_err());
}

// --- what an Unknown composer still renders --------------------------------

#[test]
fn an_ambiguous_composer_renders_its_input_rows_and_no_candidate_renders_nothing() {
    use crate::witness::classify::{classify_bytes, renderable_input, Rules};
    let rule = "\u{2500}".repeat(30);
    let screen = format!("{rule}\r\n> first draft\r\n{rule}\r\n> second draft\r\n{rule}\r\n");
    let r = classify_bytes(screen.as_bytes(), 40, 10, 0, Rules::SHIPPED);
    assert_eq!(r.state, State::Unknown);
    assert_eq!(r.reason, "ambiguous_composer");
    let text = renderable_input(screen.as_bytes(), 40, 10, &r, Rules::SHIPPED).unwrap();
    assert!(
        text.contains("first draft") && text.contains("second draft"),
        "{text:?}"
    );

    let blank = classify_bytes(b"hello\r\n", 40, 10, 0, Rules::SHIPPED);
    assert_eq!(blank.state, State::Unknown);
    assert_eq!(
        renderable_input(b"hello\r\n", 40, 10, &blank, Rules::SHIPPED),
        None
    );
}

// --- review follow-ups ------------------------------------------------------

#[test]
fn unevaluated_narrowings_refuse_even_when_everything_else_clears() {
    // Every stamp read, guard True, pending count 0: still not_cleared,
    // because I3/I4/I5/I7 are not evaluated on the interim host.
    let mut r = good_reads();
    r.narrowings = Narrowings::default();
    let m = run(&Fake::one(r), &FutureDoor(0));
    let v = only(&m);
    assert!(v
        .guards
        .iter()
        .filter(|g| g.id.starts_with('G'))
        .all(|g| g.value == "true"));
    assert!(v.stamps.all_read());
    assert_eq!(v.verdict, Verdict::NotCleared);
    for id in ["I3", "I4", "I5", "I7"] {
        assert!(
            v.reasons.iter().any(|r| r.starts_with(&format!(
                "{id} UNKNOWN (not evaluated on the interim host; Phases 52/54)"
            ))),
            "{id}: {:?}",
            v.reasons
        );
        assert!(v
            .guards
            .iter()
            .any(|g| g.id == id && g.value.starts_with("unknown")));
    }
    assert_eq!(v.reasons.len(), 4, "{:?}", v.reasons);

    // One narrowing read False refuses too.
    let mut r = good_reads();
    r.narrowings.i5 = Some(Tri::False);
    let v = run(&Fake::one(r), &FutureDoor(0));
    assert_eq!(only(&v).verdict, Verdict::NotCleared);
    assert!(has_reason(only(&v), "I5 false"));
}

#[test]
fn the_pid_stamp_needs_the_registry_to_name_this_session() {
    assert!(session_proof(Some(Some(SESS)), 11, SESS).is_ok());
    for reg in [None, Some(None)] {
        let e = session_proof(reg, 11, SESS).unwrap_err();
        assert!(e.starts_with("registry record unreadable"), "{e}");
        assert!(e.contains(SESS));
    }
    let e = session_proof(Some(Some("other")), 11, SESS).unwrap_err();
    assert!(e.contains("runs session other"), "{e}");
}

#[test]
fn single_tenant_is_proven_only_from_one_bound_staged_tenant() {
    let staged =
        |from: &str, n: usize, unstaged: usize, count: Option<u64>, multi: Option<bool>| {
            crate::coord::credential::Staged {
                bearers: (0..n).map(|i| Bearer::new(format!("t{i}"), "x")).collect(),
                unstaged: (0..unstaged)
                    .map(|i| (format!("u{i}"), "why".to_string()))
                    .collect(),
                tenants_from: from.into(),
                bindings_count: count,
                bindings_multi: multi,
            }
        };
    let one = (Some(1), Some(false));
    assert!(proven_single_tenant(&staged(
        "bindings", 1, 0, one.0, one.1
    )));
    assert!(!proven_single_tenant(&staged(
        "bindings", 2, 0, one.0, one.1
    )));
    assert!(!proven_single_tenant(&staged(
        "bindings", 1, 1, one.0, one.1
    )));
    assert!(!proven_single_tenant(&staged(
        "--tenant", 1, 0, one.0, one.1
    )));
    assert!(!proven_single_tenant(&staged(
        "bindings", 0, 0, one.0, one.1
    )));
    // One uuid beside one dropped entry: the library counts 2, multi.
    assert!(!proven_single_tenant(&staged(
        "bindings",
        1,
        0,
        Some(2),
        Some(true)
    )));
    // Count 1 but multi proven by the tenant-less mint, or unread.
    assert!(!proven_single_tenant(&staged(
        "bindings",
        1,
        0,
        Some(1),
        Some(true)
    )));
    assert!(!proven_single_tenant(&staged(
        "bindings",
        1,
        0,
        Some(1),
        None
    )));
    // An empty or unparseable count.
    assert!(!proven_single_tenant(&staged(
        "bindings",
        1,
        0,
        None,
        Some(false)
    )));
}

#[test]
fn a_composer_never_read_says_so_in_the_absent_reason() {
    let mut r = good_reads();
    r.composer = ComposerRead {
        state: State::Unknown,
        reason: "terminals:transport: refused".into(),
        input: None,
        input_absent: Some(
            "pane bytes never read (terminals:transport: refused): nothing to render".into(),
        ),
    };
    let rec = Recorder::default();
    let m = run_at_stop(PREP, &Fake::one(r), &FutureDoor(0), &rec, NOW_MS);
    let c = &only(&m).stamps.composer;
    assert_eq!(c.snapshot, None);
    assert!(c
        .snapshot_absent_reason
        .as_deref()
        .unwrap()
        .contains("never read"));
    assert!(rec.0.borrow().is_empty());
}

#[test]
fn the_finish_row_refuses_an_empty_finished_at_and_a_failed_envelope() {
    assert!(parse_session_row(&json!({
        "session": {"finishedAt": ""},
        "coord": {"observed": null},
    }))
    .is_err());
    assert!(parse_session_row(&json!({
        "success": false,
        "session": {"finishedAt": null},
        "coord": {"observed": null},
    }))
    .is_err());
}

#[test]
fn the_real_host_evaluates_no_extra_axis_and_no_narrowing() {
    // What HostReads::session hands the kernel for the axes and narrowings it
    // has no adapter for: every one unread. A future edit setting one fails
    // here until an adapter backs it.
    assert_eq!(host_extra_axes(), ExtraAxes::default());
    let x = host_extra_axes();
    assert!(x.activity.is_none() && x.selfcont.is_none() && x.parked.is_none());
    assert!(x.work.is_none() && x.owned.is_none() && x.revived.is_none());
    assert!(x.mode.is_none() && x.pane_kind.is_none());
    assert!(x.close_dial.is_none() && x.latch.is_none());
    let n = host_narrowings();
    assert!(n.each().iter().all(|(_, v)| v.is_none()), "{n:?}");
    assert!(custody_read().is_err());
}
