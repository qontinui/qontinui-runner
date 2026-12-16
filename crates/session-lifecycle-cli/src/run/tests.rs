//! The run loop's gate cells. Every read goes through a fake and time is
//! injected: no test touches the network, the runner, `/proc` or a real
//! clock.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use serde_json::{json, Value};
use session_lifecycle::{
    Activity, Custody, CustodyAxis, Declared, Dial, FinishKind, HostCaps, ItemState, Latch, Mode,
    OwnedAxis, PaneKind, PaneShape, Parked, SelfConts, Timestamp, Tri,
};

use super::c2::{fold, read_obligations, C2Read, C2_PATH};
use super::*;
use crate::act::doors::{Claude, Grant, Lease, PaneDoors, Posters, Refusal};
use crate::coord::credential::Bearer;
use crate::coord::http::fake;
use crate::coord::CoordPosters;
use crate::runner::DoorError;
use crate::verdict::{
    ComposerRead, CustodyRead, ExtraAxes, LastRecord, Narrowings, ProcStamp, TranscriptStamp,
};
use crate::witness::{PaneReading, State};

const NOW_MS: i64 = 1_800_000_000_000;
const MIN: u64 = 60_000;
const T1: &str = "11111111-1111-1111-1111-111111111111";
const SESS: &str = "0b5e6c3a-1111-4222-8333-944455556666";
const SESS2: &str = "0b5e6c3a-1111-4222-8333-944455556667";
const TERM: &str = "4ee3883d-161f-4124-ac80-6486b7b9edfd";
const TERM2: &str = "d1072be4-9c2c-4fd3-a06e-c135583d7dfd";

fn now() -> Timestamp {
    Timestamp(u64::try_from(NOW_MS).unwrap())
}

/// A clean finished session's axes (the kernel testkit's `closable`).
fn closable_axes() -> ExtraAxes {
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

/// Every host read succeeded, on a closable session.
fn closable_reads() -> SessionReads {
    SessionReads {
        transcript: Ok(TranscriptStamp {
            path: "/c/projects/x/s.jsonl".into(),
            bytes: 10,
            last_record: Some(LastRecord::Uuid {
                uuid: "u".into(),
                timestamp: None,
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
        extra: closable_axes(),
        narrowings: Narrowings {
            i3: Some(Tri::True),
            i4: Some(Tri::True),
            i5: Some(Tri::True),
            i7: Some(Tri::True),
        },
    }
}

/// A C2 answer that read every source and attributes nothing.
fn clean_c2() -> Value {
    let empty = json!({"coverage": "read", "items": [], "truncated": false});
    json!({
        "claude_code_session_id": SESS,
        "all_tracked_sources_read": true,
        "prs": empty, "gates": empty, "worktrees": empty,
        "work_units": empty, "findings": empty,
    })
}

fn row(coord: Option<&str>) -> SessionRow {
    SessionRow {
        finished: true,
        coord_session_id: coord.map(str::to_string),
        coord_status: Some("finished".into()),
        coord_unobserved_reason: None,
    }
}

/// The reads fake. It ALSO implements every actuator seam, counting calls:
/// the loop only ever sees it as `&dyn RunReads`, and every test asserts
/// those counters stay zero.
struct Fake {
    panes: Result<Vec<String>, String>,
    open: Result<Vec<OpenSession>, String>,
    rows: HashMap<String, Result<SessionRow, String>>,
    reads: HashMap<String, SessionReads>,
    owners: HashMap<String, Tenancy>,
    c2: HashMap<String, C2Read>,
    drain: DrainRead,
    /// Actuator calls (pane write/delete, lease acquire/release, paste).
    actuated: Cell<usize>,
}

impl Fake {
    fn closable() -> Fake {
        Fake {
            panes: Ok(vec![TERM.into()]),
            open: Ok(vec![OpenSession {
                claude_session_id: SESS.into(),
                terminal_id: TERM.into(),
            }]),
            rows: HashMap::from([(SESS.to_string(), Ok(row(Some("c0"))))]),
            reads: HashMap::from([(SESS.to_string(), closable_reads())]),
            owners: HashMap::from([(
                SESS.to_string(),
                Tenancy::Proven {
                    tenant: T1.into(),
                    agent_session_id: "a1".into(),
                },
            )]),
            c2: HashMap::from([(SESS.to_string(), C2Read::Read { body: clean_c2() })]),
            drain: DrainRead::Clear,
            actuated: Cell::new(0),
        }
    }
    fn bump(&self) {
        self.actuated.set(self.actuated.get() + 1);
    }
}

impl RunReads for Fake {
    fn live_panes(&self) -> Result<Vec<String>, String> {
        self.panes.clone()
    }
    fn open_sessions(&self) -> Result<Vec<OpenSession>, String> {
        self.open.clone()
    }
    fn session_row(&self, id: &str) -> Result<SessionRow, String> {
        self.rows
            .get(id)
            .cloned()
            .unwrap_or_else(|| Err("no row".into()))
    }
    fn session(&self, s: &OpenSession) -> SessionReads {
        self.reads
            .get(&s.claude_session_id)
            .cloned()
            .unwrap_or_else(|| pane::unread_reads("fake: no reads"))
    }
    fn drain(&self) -> DrainRead {
        self.drain.clone()
    }
    fn owner(&self, id: &str) -> Tenancy {
        self.owners.get(id).cloned().unwrap_or(Tenancy::Unknown {
            reason: "fake: no owner".into(),
        })
    }
    fn obligations(&self, id: &str, _tenant: &str) -> C2Read {
        self.c2.get(id).cloned().unwrap_or(C2Read::Unknown {
            reason: "fake: no c2".into(),
        })
    }
}

impl PaneDoors for Fake {
    fn read_pane(&self, terminal_id: &str) -> PaneReading {
        crate::witness::read_pane(&crate::runner::Runner::new(1), terminal_id)
    }
    fn write(&self, _g: &Grant, _t: &str, _b: &[u8]) -> Result<(), DoorError> {
        self.bump();
        Ok(())
    }
    fn delete(&self, _g: &Grant, _t: &str) -> Result<(), DoorError> {
        self.bump();
        Ok(())
    }
    fn listed(&self, _t: &str) -> Result<bool, DoorError> {
        Ok(true)
    }
    fn claude(&self, _t: &str) -> Claude {
        Claude::Gone
    }
    fn sleep_ms(&self, _ms: u64) {}
    fn now_unix(&self) -> i64 {
        NOW_MS / 1000
    }
}

impl Lease for Fake {
    fn acquire(&self, t: &str, _op: &str) -> Result<Grant, Refusal> {
        self.bump();
        Ok(Grant::new("l", t, i64::MAX))
    }
    fn release(&self, _g: Grant) {
        self.bump();
    }
}

/// One journal record.
#[derive(Debug, Clone)]
struct Rec {
    kind: String,
    terminal: Option<String>,
    detail: Value,
}

#[derive(Default)]
struct Sink {
    recs: RefCell<Vec<Rec>>,
    /// Refuse every append for this terminal.
    fail_for: Option<String>,
    /// Request a stop on the first append (a Ctrl-C mid-tick).
    stop_on_append: Option<Rc<Cell<bool>>>,
}

impl RecordSink for Sink {
    fn append(
        &self,
        _now: i64,
        kind: &str,
        _op: &str,
        terminal: Option<&str>,
        _session: Option<&str>,
        detail: Value,
    ) -> Result<(), String> {
        if let Some(s) = &self.stop_on_append {
            s.set(true);
        }
        if terminal.is_some() && terminal == self.fail_for.as_deref() {
            return Err("disk full".into());
        }
        self.recs.borrow_mut().push(Rec {
            kind: kind.into(),
            terminal: terminal.map(str::to_string),
            detail,
        });
        Ok(())
    }
}

impl Sink {
    fn of(&self, kind: &str, terminal: &str) -> Value {
        self.recs
            .borrow()
            .iter()
            .find(|r| r.kind == kind && r.terminal.as_deref() == Some(terminal))
            .map(|r| r.detail.clone())
            .unwrap_or_else(|| panic!("no {kind} record for {terminal}"))
    }
}

fn shadow() -> RunConfig {
    RunConfig {
        act_requested: false,
    }
}

fn act() -> RunConfig {
    RunConfig {
        act_requested: true,
    }
}

fn one_tick(cfg: RunConfig, fake: &Fake, sink: &Sink) -> TickReport {
    tick(cfg, "r", 1, NOW_MS, fake, &CoordPosters, sink)
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

// --- the gate cell: the run loop invokes no actuator ------------------------

#[test]
fn an_act_worthy_decision_under_act_is_suppressed_and_nothing_actuates() {
    let fake = Fake::closable();
    let sink = Sink::default();
    let r = one_tick(act(), &fake, &sink);
    let d = sink.of("run.decision", TERM);
    assert_eq!(d["would_act"], json!(true), "{d:#}");
    assert!(
        d["decision"]["action"]
            .as_str()
            .unwrap()
            .starts_with("Close"),
        "the cell is a close: {d:#}"
    );
    assert_eq!(d["suppressed"], json!(ACT_SUPPRESSED));
    assert_eq!(d["act_requested"], json!(true));
    assert_eq!(r.would_act, 1);
    assert_eq!(fake.actuated.get(), 0, "an actuator was called");

    // Shadow mode says shadow, and still nothing actuates.
    let sink = Sink::default();
    one_tick(shadow(), &fake, &sink);
    assert_eq!(
        sink.of("run.decision", TERM)["suppressed"],
        json!(SHADOW_ONLY)
    );
    assert_eq!(fake.actuated.get(), 0);
}

/// The module's own (non-test) sources.
const SOURCES: [(&str, &str); 4] = [
    ("mod.rs", include_str!("mod.rs")),
    ("pane.rs", include_str!("pane.rs")),
    ("c2.rs", include_str!("c2.rs")),
    ("host.rs", include_str!("host.rs")),
];

/// A source with its comment lines dropped: a comment calls nothing.
fn code(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_run_loop_names_no_actuator_and_no_write_door() {
    for door in [
        // The pane doors and the grant they need.
        "PaneDoors",
        "HostDoors",
        "Grant",
        ".write(",
        ".delete(",
        "write_terminal",
        "delete_terminal",
        // The lease (take, renew, release) and the per-pane lock.
        "Lease",
        "acquire",
        "release_session_lease",
        "restart_lease",
        "PaneLock",
        // The typed exit, the residue clear, paste, the remedies.
        "act::exit",
        "admit_exit",
        "typed_exit",
        "ExitRun",
        "act::residue",
        "ResidueRun",
        "recover(",
        "act::paste",
        "submit(",
        "act::remedy",
        "revive",
        "rescue_draft",
        // The finish and resume doors, and raw runner/coord writes.
        "set_finished",
        "resume_sessions",
        "post_json",
        "Method::Post",
        "Method::Delete",
        "Method::Put",
        "Method::Patch",
        // No census is ever posted.
        "census",
    ] {
        for (name, src) in SOURCES {
            assert!(!code(src).contains(door), "{name} names {door}");
        }
    }
}

#[test]
fn the_read_seam_has_no_write_method() {
    let src = code(include_str!("mod.rs"));
    let body = src
        .split("pub trait RunReads")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .unwrap();
    for m in body.lines().filter(|l| l.trim_start().starts_with("fn ")) {
        let name = m.trim_start().trim_start_matches("fn ");
        assert!(
            [
                "live_panes",
                "open_sessions",
                "session_row",
                "session(",
                "drain",
                "owner",
                "obligations"
            ]
            .iter()
            .any(|ok| name.starts_with(ok)),
            "RunReads grew a method: {m}"
        );
    }
}

// --- C3 ---------------------------------------------------------------------

#[test]
fn c3_is_attempted_and_answers_door_absent_wire_phase_41() {
    let fake = Fake::closable();
    let sink = Sink::default();
    one_tick(shadow(), &fake, &sink);
    let c3 = sink.of("run.c3", TERM);
    assert_eq!(c3["posted"], json!(false));
    assert_eq!(
        c3["refusal"]["reason"],
        json!("door_absent: wire (Phase 41)")
    );
    assert_eq!(c3["coord_session_id"], json!("c0"));
    // Journal, then C3.
    let kinds: Vec<String> = sink.recs.borrow().iter().map(|r| r.kind.clone()).collect();
    assert_eq!(kinds, ["run.decision", "run.c3"]);
}

/// A C3 writer that records whether it was called.
struct CountingC3(Cell<usize>);
impl Posters for CountingC3 {
    fn write_c3(&self, _op: &str) -> Result<(), Refusal> {
        self.0.set(self.0.get() + 1);
        Ok(())
    }
}

#[test]
fn a_join_not_made_gets_no_c2_and_no_c3_and_its_decision_says_so() {
    // No coord.sessions.id on the runner row.
    let mut fake = Fake::closable();
    fake.rows.insert(SESS.into(), Ok(row(None)));
    let sink = Sink::default();
    let c3 = CountingC3(Cell::new(0));
    tick(shadow(), "r", 1, NOW_MS, &fake, &c3, &sink);
    assert_eq!(c3.0.get(), 0);
    let rec = sink.of("run.c3", TERM);
    assert_eq!(rec["posted"], json!(false));
    assert!(rec["skipped"]
        .as_str()
        .unwrap()
        .contains("coord.sessions.id"));
    let d = sink.of("run.decision", TERM);
    assert!(strs(&d["unknowns"])
        .iter()
        .any(|u| u.contains("coord.sessions.id join not made")));

    // No terminal -> Claude join: no C2, no C3, decided on nothing.
    let mut fake = Fake::closable();
    fake.open = Ok(vec![]);
    let sink = Sink::default();
    let c3 = CountingC3(Cell::new(0));
    tick(shadow(), "r", 1, NOW_MS, &fake, &c3, &sink);
    assert_eq!(c3.0.get(), 0);
    let d = sink.of("run.decision", TERM);
    assert_eq!(d["would_act"], json!(false), "UNKNOWN is never True: {d:#}");
    assert_eq!(d["reads"]["c2"]["state"], json!("unknown"));
    assert!(strs(&d["unknowns"])
        .iter()
        .any(|u| u.contains("join not made")));
}

#[test]
fn a_session_no_credential_proves_is_named_and_skipped_for_c2_and_c3() {
    let mut fake = Fake::closable();
    fake.owners.insert(
        SESS.into(),
        Tenancy::Unproven {
            tenants_tried: vec![T1.into()],
        },
    );
    let sink = Sink::default();
    let c3 = CountingC3(Cell::new(0));
    tick(act(), "r", 1, NOW_MS, &fake, &c3, &sink);
    assert_eq!(c3.0.get(), 0);
    let d = sink.of("run.decision", TERM);
    assert!(strs(&d["unknowns"])
        .iter()
        .any(|u| u.contains("no staged tenant proves") && u.contains(T1)));
    assert_eq!(d["reads"]["owner"]["state"], json!("unproven"));
    // The unread C2 is an Unknown item, so nothing closes.
    assert_eq!(d["would_act"], json!(false), "{d:#}");
    assert_eq!(fake.actuated.get(), 0);
}

// --- fail closed, per pane --------------------------------------------------

#[test]
fn one_panes_failure_does_not_abort_the_tick_for_the_others() {
    let mut fake = Fake::closable();
    fake.panes = Ok(vec![TERM2.into(), TERM.into()]);
    // TERM2 hosts a session whose every read fails.
    fake.open.as_mut().unwrap().push(OpenSession {
        claude_session_id: SESS2.into(),
        terminal_id: TERM2.into(),
    });
    fake.rows
        .insert(SESS2.into(), Err("GET /sessions: 500".into()));
    let sink = Sink::default();
    let r = one_tick(shadow(), &fake, &sink);
    assert_eq!(r.panes, Some(2));
    assert_eq!(r.journaled, 4);
    // Only the failing pane carries an UNKNOWN: the closable one read all.
    assert_eq!(r.with_unknowns, 1);
    assert!(strs(&sink.of("run.decision", TERM)["unknowns"]).is_empty());
    let bad = sink.of("run.decision", TERM2);
    assert_eq!(bad["would_act"], json!(false));
    assert!(strs(&bad["unknowns"])
        .iter()
        .any(|u| u.contains("session row unreadable")));
    assert_eq!(sink.of("run.decision", TERM)["would_act"], json!(true));
}

#[test]
fn a_journal_failure_on_one_pane_is_reported_and_the_others_still_journal() {
    let mut fake = Fake::closable();
    fake.panes = Ok(vec![TERM2.into(), TERM.into()]);
    let sink = Sink {
        fail_for: Some(TERM2.into()),
        ..Sink::default()
    };
    let r = one_tick(shadow(), &fake, &sink);
    assert_eq!(r.journal_failures.len(), 2, "{r:?}");
    assert_eq!(r.journaled, 2);
    sink.of("run.decision", TERM);
}

#[test]
fn an_unreadable_pane_list_is_journaled_never_skipped() {
    let mut fake = Fake::closable();
    fake.panes = Err("GET /terminals: refused".into());
    let sink = Sink::default();
    let r = one_tick(shadow(), &fake, &sink);
    assert_eq!(r.panes, None);
    let recs = sink.recs.borrow();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].kind, "run.panes_unknown");
    assert_eq!(recs[0].detail["panes"]["state"], json!("unknown"));
}

#[test]
fn an_unreadable_session_list_journals_every_pane_as_unjoined() {
    let mut fake = Fake::closable();
    fake.panes = Ok(vec![TERM.into(), TERM2.into()]);
    fake.open = Err("GET /control/sessions/info: 503".into());
    let sink = Sink::default();
    let r = one_tick(act(), &fake, &sink);
    assert_eq!(r.journaled, 4);
    assert_eq!(r.would_act, 0);
    for t in [TERM, TERM2] {
        let d = sink.of("run.decision", t);
        assert!(strs(&d["unknowns"])
            .iter()
            .any(|u| u.contains("open session records unreadable")));
    }
    assert_eq!(fake.actuated.get(), 0);
}

#[test]
fn every_unknown_read_is_named_and_none_reads_true() {
    let mut fake = Fake::closable();
    fake.reads
        .insert(SESS.into(), pane::unread_reads("not read"));
    fake.drain = DrainRead::Unknown {
        reason: "no coord credential".into(),
    };
    let sink = Sink::default();
    one_tick(act(), &fake, &sink);
    let d = sink.of("run.decision", TERM);
    assert_eq!(d["would_act"], json!(false), "{d:#}");
    let u = strs(&d["unknowns"]);
    for needle in [
        "transcript UNKNOWN",
        "(pid, procStart) UNKNOWN",
        "custody UNKNOWN",
        "I1 host caps UNKNOWN",
        "composer UNKNOWN",
        "I3 UNKNOWN",
        "drain UNKNOWN",
    ] {
        assert!(u.iter().any(|x| x.contains(needle)), "{needle}: {u:?}");
    }
}

#[test]
fn a_foreign_drain_holds_the_close() {
    let mut fake = Fake::closable();
    fake.drain = DrainRead::Foreign {
        reason: "operator: rebuild".into(),
        until: None,
    };
    let sink = Sink::default();
    one_tick(act(), &fake, &sink);
    let d = sink.of("run.decision", TERM);
    assert_eq!(d["would_act"], json!(false), "{d:#}");
}

#[test]
fn a_draft_is_never_journaled() {
    let mut fake = Fake::closable();
    let mut r = closable_reads();
    r.composer = ComposerRead {
        state: State::Draft,
        reason: "text".into(),
        input: Some("my secret draft".into()),
        input_absent: None,
    };
    fake.reads.insert(SESS.into(), r);
    let sink = Sink::default();
    one_tick(shadow(), &fake, &sink);
    let all = serde_json::to_string(&sink.of("run.decision", TERM)).unwrap();
    assert!(!all.contains("my secret draft"));
}

// --- C2 -----------------------------------------------------------------------

#[test]
fn c2_folds_unserved_fields_to_unknown() {
    // Unread.
    let f = fold(&C2Read::Unknown {
        reason: "door".into(),
    });
    assert_eq!(f.items.len(), 1);
    assert!(matches!(f.items[0].state, ItemState::Unknown(_)));

    // Everything read, nothing attributed: no items.
    let f = fold(&C2Read::Read { body: clean_c2() });
    assert!(f.items.is_empty(), "{:?}", f.items);
    assert!(f.unknowns.is_empty());

    // A landed PR is Done; a watched one has no served typed state.
    let mut b = clean_c2();
    b["prs"]["items"] = json!([
        {"item": {"repo": "o/r", "pr_number": 1}, "verdict": "landed"},
        {"item": {"repo": "o/r", "pr_number": 2}, "verdict": "watched"},
    ]);
    b["gates"]["items"] = json!([{"item": {"gate_id": "g1"}, "verdict": "not_watched"}]);
    let f = fold(&C2Read::Read { body: b });
    let st: Vec<(&str, bool)> = f
        .items
        .iter()
        .map(|i| (i.id.as_str(), matches!(i.state, ItemState::Done)))
        .collect();
    assert_eq!(
        st,
        [("pr:o/r#1", true), ("pr:o/r#2", false), ("gate:g1", false)]
    );

    // An incomplete answer is never evidence of absence.
    let mut b = clean_c2();
    b["all_tracked_sources_read"] = json!(false);
    b["gates"]["truncated"] = json!(true);
    b["findings"]["coverage"] = json!("degraded");
    let f = fold(&C2Read::Read { body: b });
    assert_eq!(f.items.len(), 3, "{:?}", f.items);
    assert!(f
        .items
        .iter()
        .all(|i| matches!(i.state, ItemState::Unknown(_))));

    // A served work unit has no owed state yet: UNKNOWN.
    let mut b = clean_c2();
    b["work_units"]["items"] = json!([{"slug": "x"}]);
    assert_eq!(fold(&C2Read::Read { body: b }).items.len(), 1);
}

#[test]
fn an_unknown_c2_item_holds_the_close() {
    let mut fake = Fake::closable();
    let mut b = clean_c2();
    b["prs"]["items"] = json!([{"item": {"repo": "o/r", "pr_number": 2}, "verdict": "watched"}]);
    fake.c2.insert(SESS.into(), C2Read::Read { body: b });
    let sink = Sink::default();
    one_tick(act(), &fake, &sink);
    let d = sink.of("run.decision", TERM);
    assert_eq!(d["would_act"], json!(false), "{d:#}");
}

#[test]
fn c2_is_one_get_under_the_owning_tenants_bearer() {
    let bearers = vec![Bearer::new(T1, "tok1"), Bearer::new("t2", "tok2")];
    let key = format!("GET {C2_PATH}{SESS}");
    let coord = fake::Coord::default();
    coord.on(&format!("{key}@{T1}"), 200, Some(clean_c2()));
    assert!(matches!(
        read_obligations(&coord, &bearers, SESS, T1),
        C2Read::Read { .. }
    ));
    assert_eq!(coord.calls.borrow().len(), 1);
    assert_eq!(coord.called("GET "), 1);

    let coord = fake::Coord::default();
    coord.on(&key, 404, None);
    match read_obligations(&coord, &bearers, SESS, T1) {
        C2Read::Unknown { reason } => assert!(reason.contains("door_absent"), "{reason}"),
        o => panic!("{o:?}"),
    }
    // A tenant with no staged bearer, and an id that would change the path,
    // are refused before any call.
    let coord = fake::Coord::default();
    assert!(matches!(
        read_obligations(&coord, &bearers, SESS, "t9"),
        C2Read::Unknown { .. }
    ));
    assert!(matches!(
        read_obligations(&coord, &bearers, "../x", T1),
        C2Read::Unknown { .. }
    ));
    assert_eq!(coord.calls.borrow().len(), 0);
}

// --- the loop: interval, the six-day exit, the safe point --------------------

struct FakeClock {
    now: Cell<i64>,
    stop: Rc<Cell<bool>>,
    sleeps: Cell<u64>,
}

impl FakeClock {
    fn at(ms: i64) -> FakeClock {
        FakeClock {
            now: Cell::new(ms),
            stop: Rc::new(Cell::new(false)),
            sleeps: Cell::new(0),
        }
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.now.get()
    }
    fn sleep_ms(&self, ms: i64) {
        assert!(ms > 0 && ms <= SLEEP_SLICE_MS, "sleep {ms}");
        self.sleeps.set(self.sleeps.get() + 1);
        self.now.set(self.now.get() + ms);
    }
    fn stop_requested(&self) -> bool {
        self.stop.get()
    }
}

#[test]
fn the_constants_are_two_minutes_and_six_days() {
    assert_eq!(TICK_INTERVAL_MS, 120_000);
    assert_eq!(RUN_WINDOW_MS, 6 * 86_400_000);
    assert_eq!(ACTUATORS_ARM_PHASE, 49);
}

#[test]
fn the_loop_exits_zero_after_six_days_between_ticks() {
    let mut fake = Fake::closable();
    fake.panes = Ok(vec![]);
    let sink = Sink::default();
    let clock = FakeClock::at(NOW_MS);
    let mut seen = Vec::new();
    let exit = run_loop(
        act(),
        "r",
        &fake,
        &CoordPosters,
        &sink,
        &clock,
        &mut |r: &TickReport| seen.push(r.at_ms),
    );
    assert_eq!(exit.reason, StopReason::WindowElapsed);
    assert_eq!(exit.exit_code, 0);
    // One tick at the start of every two-minute interval inside the window.
    assert_eq!(
        exit.ticks,
        u64::try_from(RUN_WINDOW_MS / TICK_INTERVAL_MS).unwrap()
    );
    assert_eq!(seen.first(), Some(&NOW_MS));
    assert!(seen.windows(2).all(|w| w[1] - w[0] == TICK_INTERVAL_MS));
    assert!(*seen.last().unwrap() < NOW_MS + RUN_WINDOW_MS);
    assert_eq!(exit.stopped_ms, NOW_MS + RUN_WINDOW_MS);
    assert_eq!(fake.actuated.get(), 0);
}

#[test]
fn a_stop_requested_mid_tick_is_honoured_only_after_the_tick_completes() {
    let mut fake = Fake::closable();
    fake.panes = Ok(vec![TERM.into(), TERM2.into()]);
    let clock = FakeClock::at(NOW_MS);
    let sink = Sink {
        stop_on_append: Some(clock.stop.clone()),
        ..Sink::default()
    };
    let exit = run_loop(
        shadow(),
        "r",
        &fake,
        &CoordPosters,
        &sink,
        &clock,
        &mut |_| {},
    );
    assert_eq!(exit.reason, StopReason::StopRequested);
    assert_eq!(exit.exit_code, 0);
    assert_eq!(exit.ticks, 1);
    // The stop arrived on the first record; every record of the tick was
    // still written (no write was abandoned half-way).
    assert_eq!(sink.recs.borrow().len(), 4);
    assert_eq!(clock.sleeps.get(), 0);
}

#[test]
fn a_stop_requested_before_any_tick_ticks_nothing() {
    let fake = Fake::closable();
    let sink = Sink::default();
    let clock = FakeClock::at(NOW_MS);
    clock.stop.set(true);
    let exit = run_loop(
        shadow(),
        "r",
        &fake,
        &CoordPosters,
        &sink,
        &clock,
        &mut |_| {},
    );
    assert_eq!(exit.reason, StopReason::StopRequested);
    assert_eq!(exit.ticks, 0);
    assert!(sink.recs.borrow().is_empty());
}

// --- the real journal as the sink -------------------------------------------

#[test]
fn the_journal_is_the_sink_and_holds_the_suppression() {
    let dir = std::env::temp_dir().join(format!(
        "run-test-journal-{}-{}",
        std::process::id(),
        crate::paste::now_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let j = crate::act::journal::Journal::at(&dir, "dev-1").unwrap();
    let fake = Fake::closable();
    tick(act(), "r", 1, NOW_MS, &fake, &CoordPosters, &j);
    let h = j.read().unwrap();
    let kinds: Vec<&str> = h.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["run.decision", "run.c3"]);
    assert_eq!(h.entries[0].detail["suppressed"], json!(ACT_SUPPRESSED));
    assert_eq!(h.entries[0].session_id.as_deref(), Some(SESS));
    assert_eq!(fake.actuated.get(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn with_no_restart_hold_of_its_own_every_drain_is_foreign() {
    use crate::verdict::drain::classify_drain_for;
    let d = classify_drain_for(
        &json!({"state": "drained", "reason": "restart-hold:p1: x"}),
        None,
        true,
    );
    assert!(matches!(d, DrainRead::Foreign { .. }), "{d:?}");
    assert!(!d.permits());
    assert!(classify_drain_for(&json!({"state": "clear"}), None, false).permits());
}
