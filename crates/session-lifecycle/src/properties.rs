//! The property suite (plan `2026-10-28-one-session-lifecycle-authority`
//! Phase 39, node P13-3; architecture §3.6 "a property suite (generated event
//! sequences) asserts S1, S2, S5 and monotonicity").
//!
//! Three generated families, each from a fixed seed so a failure replays:
//!
//! 1. **The guard over generated states**: no `Close` while any conjunct the
//!    guard reads is `Unknown` (or `False`), every `Close` carries nine true
//!    guards, and the guard's verdict is the Kleene conjunction of its parts.
//! 2. **The fold over generated event sequences**: `fold` is order-independent
//!    over its `(at, seq)` key, and the same no-close-with-Unknown property holds
//!    on every folded state.
//! 3. **L2** (N8-1, NC8-1): a session held after a relayed exit — including
//!    one that owes nothing — gets no Continue (so no queued message), the
//!    hold-start notification once, and the `hold` cap on EVERY verdict, the
//!    fact coord reads to keep its ledger (A3), its fixer routes (A4) and the
//!    legacy fixer dispatch off the held session's items. Coord's half (the held
//!    continuations) is Phase 90 (a)'s test.
//!
//! Every property is shown able to fail: a named mutation that removes the
//! conjunct it protects must produce a counter-example from the same generator
//! (`testing` `a-test-must-be-able-to-fail`).

use crate::decide::{decide, owed_facts};
use crate::model::{
    Action, Cap, Dial, Dials, HostCaps, ItemKind, ItemState, Notice, Owner, ResumeVia, WorkItemView,
};
use crate::mutation::{self, Mutation};
use crate::state::{
    fold, Activity, ApiErrorKind, AutoContinue, Custody, CustodyAxis, Declared, DialogKind, Dur,
    Event, EventKind, ExitFacts, ExitInitiator, FinishKind, Hold, Hosting, Input, Instance, Latch,
    Mode, Observed, OwnedAxis, PaneKind, PaneShape, Parked, Principal, SelfCont, SelfConts,
    SessionState, Timestamp, Tri, TypedExit, Unk, Writer,
};
use crate::testkit::{closable, dials, INTERIM, MIN, NOW, X};

// ---------------------------------------------------------------------------
// A deterministic generator (no dependency: the crate keeps its list empty)
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.max(1))
    }
    /// xorshift64*.
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    fn pick<T: Clone>(&mut self, xs: &[T]) -> T {
        xs[usize::try_from(self.below(xs.len() as u64)).expect("index")].clone()
    }
}

const CASES: usize = 4_000;

/// Each property's partners: the `*_can_fail_*` tests iterate exactly these, and
/// the conformance meta-test that every mutation site is exercised reads
/// [`PARTNERS`], their union, so the two cannot drift apart.
const P1_PARTNERS: &[Mutation] = &[
    Mutation::DropG5,
    Mutation::DropG6,
    Mutation::DropG7,
    Mutation::ReadOwnedUnknownAsKnown,
    Mutation::ReadAbsentAsClean,
];
const P2_PARTNERS: &[Mutation] = &[Mutation::DropG5, Mutation::DropG6, Mutation::DropG7];
const P3_PARTNERS: &[Mutation] = &[
    Mutation::HeldSessionContinued,
    Mutation::HoldNoticeOnlyWhenOwed,
    Mutation::HoldCapOnlyOnD4,
];
pub(crate) const PARTNERS: [&[Mutation]; 3] = [P1_PARTNERS, P2_PARTNERS, P3_PARTNERS];

fn u(probe: &str) -> Unk {
    Unk::new(probe, "generated unknown")
}

fn inst(r: &mut Rng) -> Instance {
    Instance {
        pid: 11 + u32::try_from(r.below(2)).expect("pid"),
        proc_start: 111,
    }
}

/// When an axis was read: almost always now, sometimes stale past every tau.
fn at(r: &mut Rng) -> Timestamp {
    if r.chance(5) {
        Timestamp(NOW.0 - 3 * 60 * MIN)
    } else {
        NOW
    }
}

fn gen_tri(r: &mut Rng, probe: &str) -> Tri {
    match r.below(3) {
        0 => Tri::True,
        1 => Tri::False,
        _ => Tri::Unknown(u(probe)),
    }
}

fn gen_activity(r: &mut Rng) -> Activity {
    match r.below(7) {
        0 => Activity::Turn,
        1 => Activity::Compacting {
            since_turn_end: None,
        },
        2 => Activity::Delegated {
            agents: 1,
            workflows: 0,
        },
        3 => Activity::ShellPinned {
            shells: 1,
            stray_shells: u32::try_from(r.below(2)).expect("strays"),
            monitors: 0,
            mcp_tasks: 0,
        },
        4 => Activity::Unknown(u("activity")),
        _ => {
            let idle = Timestamp(NOW.0 - r.below(60) * MIN);
            Activity::Idle {
                since_turn_end: idle,
                grace_from: idle,
            }
        }
    }
}

fn gen_selfconts(r: &mut Rng, by: Instance) -> SelfConts {
    match r.below(5) {
        0 => SelfConts::Unknown(u("selfcont")),
        1 => SelfConts::Known(vec![SelfCont::Wakeup {
            at: Timestamp(NOW.0 + 5 * MIN),
            armed_by: by,
        }]),
        2 => SelfConts::Known(vec![SelfCont::KeepaliveInferred {
            at: Timestamp(NOW.0 + 20 * MIN),
            armed_by: by,
        }]),
        _ => SelfConts::Known(vec![]),
    }
}

fn gen_parked(r: &mut Rng, by: Instance) -> Parked {
    match r.below(6) {
        0 => Parked::Unknown(u("parked")),
        1 => Parked::Limit {
            limit_type: "five_hour".into(),
            resets_at: Timestamp(NOW.0 + r.below(240) * MIN),
            account: "acct".into(),
            auto_continue: if r.chance(50) {
                AutoContinue::Armed { armed_by: by }
            } else {
                AutoContinue::Withdrawn
            },
        },
        2 => Parked::ApiError {
            kind: ApiErrorKind::Overloaded,
            since: Timestamp(NOW.0 - r.below(20) * MIN),
        },
        _ => Parked::None,
    }
}

fn gen_input(r: &mut Rng) -> Input {
    match r.below(6) {
        0 => Input::Unknown(u("input")),
        1 => Input::Dialog {
            kind: DialogKind::Permission,
            since: NOW,
        },
        2 => Input::Draft {
            bytes: 12,
            writer: Writer::OperatorKeystroke,
            since: NOW,
        },
        _ => Input::Clear,
    }
}

fn gen_work(r: &mut Rng) -> Declared {
    match r.below(6) {
        0 => Declared::Unknown(u("work")),
        1 => Declared::Undeclared,
        2 => Declared::Working,
        3 => Declared::Stalled,
        _ => Declared::Finished {
            at: Timestamp(NOW.0 - 40 * MIN),
            kind: FinishKind::Done,
            items: vec![],
        },
    }
}

fn gen_custody(r: &mut Rng) -> CustodyAxis {
    let tree = |c: Custody| CustodyAxis::Known(vec![("/w".into(), c)]);
    match r.below(7) {
        0 => CustodyAxis::Unknown(u("custody")),
        1 => tree(Custody::Dirty { reason: "d".into() }),
        2 => tree(Custody::Absent {
            evidence: "a".into(),
        }),
        3 => tree(Custody::Unknown { reason: "u".into() }),
        4 => CustodyAxis::Known(vec![]),
        5 => CustodyAxis::NothingTouched {
            evidence: "root not a repo".into(),
        },
        _ => tree(Custody::Clean {
            evidence: "e".into(),
        }),
    }
}

fn gen_items(r: &mut Rng) -> Vec<WorkItemView> {
    let n = r.below(3);
    (0..n)
        .map(|i| {
            let state = match r.below(6) {
                0 => ItemState::Unknown(u("item")),
                1 => ItemState::Open {
                    owner: Owner::AuthorSession,
                    deadline: Timestamp(NOW.0 + 60 * MIN),
                },
                2 => ItemState::Pending {
                    until: Timestamp(NOW.0 + 30 * MIN),
                },
                3 => ItemState::Impeded {
                    refusal: "r".into(),
                },
                4 => ItemState::Watched {
                    lane: "a4".into(),
                    ack: true,
                },
                _ => ItemState::Done,
            };
            WorkItemView {
                id: format!("i{i}"),
                kind: r.pick(&[ItemKind::CiRed, ItemKind::CiFirstVerdict, ItemKind::PrWatch]),
                state,
                inside_first_verdict_hold: r.chance(20),
                fact: format!("i{i} is owed"),
            }
        })
        .collect()
}

fn gen_dials(r: &mut Rng) -> Dials {
    let mut d = dials();
    let dial = |r: &mut Rng| match r.below(6) {
        0 => Dial::Off,
        1 => Dial::Unknown,
        _ => Dial::On,
    };
    d.close = dial(r);
    d.cont = dial(r);
    if r.chance(20) {
        d.grace_override = Some(Dur::mins(r.below(15)));
    }
    // The latch: tripped or unreadable past its poll interval (G9 False), or
    // unreadable within it (G9 Unknown).
    d.latch = match r.below(30) {
        0 => Latch::Tripped,
        1 => Latch::Unreadable {
            since: Timestamp(NOW.0 - 60 * MIN),
        },
        2 => Latch::Unreadable { since: NOW },
        _ => Latch::Clear,
    };
    d
}

/// A state from the clean closable base with each axis independently replaced
/// (half the time) by a generated value, so the generator reaches the close
/// often enough for the properties to mean something.
fn gen_state(r: &mut Rng) -> SessionState {
    let mut s = closable();
    // A third of the states sit next to the close (one axis in ten replaced),
    // the rest anywhere (every other axis replaced).
    let rate = if r.chance(33) { 10 } else { 50 };
    let by = match &s.hosting.value {
        Hosting::Live { instance, .. } => *instance,
        _ => unreachable!("closable is live"),
    };
    if r.chance(10) {
        s.hosting = Observed::new(Hosting::Unknown(u("hosting")), at(r));
    } else if r.chance(5) {
        s.hosting = Observed::new(Hosting::Spawning, at(r));
    }
    if r.chance(rate) {
        s.activity = Observed::new(gen_activity(r), at(r));
    }
    if r.chance(rate) {
        s.selfcont = Observed::new(gen_selfconts(r, by), at(r));
    }
    if r.chance(rate) {
        s.parked = Observed::new(gen_parked(r, by), at(r));
    }
    if r.chance(rate) {
        s.input = Observed::new(gen_input(r), at(r));
    }
    if r.chance(rate) {
        s.work = Observed::new(gen_work(r), at(r));
    }
    if r.chance(30) {
        s.owned = Observed::new(OwnedAxis::Unknown(u("owned")), at(r));
    }
    if r.chance(rate) {
        s.custody = Observed::new(gen_custody(r), at(r));
    }
    if r.chance(40) {
        s.revived = Observed::new(gen_tri(r, "revived"), at(r));
    }
    if r.chance(40) {
        s.coord_finished = Observed::new(gen_tri(r, "coord_row"), at(r));
    }
    if r.chance(20) {
        s.mode = r.pick(&[Mode::Attended, Mode::Unattended, Mode::Unknown]);
    }
    if r.chance(15) {
        s.pane_kind = r.pick(&[
            PaneKind::Terminal,
            PaneKind::Steward,
            PaneKind::Looping,
            PaneKind::Unreadable,
        ]);
    }
    if r.chance(3) {
        s.schema_skew = Some(u("schema"));
    }
    s
}

// ---------------------------------------------------------------------------
// Property 1: the guard — no close with any Unknown conjunct
// ---------------------------------------------------------------------------

/// The Unknowns read straight off the state and items, independently of the
/// guard's own report: an axis `Unknown`, a touched tree that does not read
/// Clean, an item `Unknown`, a stale read, a schema skew, an unreadable dial or
/// pane kind. A close over any of them is the S2 violation.
fn unknown_inputs(s: &SessionState, items: &[WorkItemView], d: &Dials) -> Vec<&'static str> {
    let mut out = Vec::new();
    if matches!(s.hosting.value, Hosting::Unknown(_)) {
        out.push("hosting");
    }
    if matches!(s.activity.value, Activity::Unknown(_)) {
        out.push("activity");
    }
    if matches!(s.selfcont.value, SelfConts::Unknown(_)) {
        out.push("selfcont");
    }
    if matches!(s.parked.value, Parked::Unknown(_)) {
        out.push("parked");
    }
    if matches!(s.input.value, Input::Unknown(_)) {
        out.push("input");
    }
    if matches!(s.work.value, Declared::Unknown(_)) {
        out.push("work");
    }
    if matches!(s.owned.value, OwnedAxis::Unknown(_)) {
        out.push("owned");
    }
    match &s.custody.value {
        CustodyAxis::Unknown(_) => out.push("custody"),
        CustodyAxis::Known(trees) if trees.is_empty() => out.push("custody(empty)"),
        CustodyAxis::Known(trees)
            if trees
                .iter()
                .any(|(_, c)| matches!(c, Custody::Unknown { .. } | Custody::Absent { .. })) =>
        {
            out.push("custody(tree)");
        }
        _ => {}
    }
    if s.revived.value.is_unknown() {
        out.push("revived");
    }
    if s.coord_finished.value.is_unknown() {
        out.push("coord_row");
    }
    if s.schema_skew.is_some() {
        out.push("schema_skew");
    }
    if s.pane_kind == PaneKind::Unreadable {
        out.push("pane_kind");
    }
    if items
        .iter()
        .any(|i| matches!(i.state, ItemState::Unknown(_)))
    {
        out.push("item");
    }
    if d.close == Dial::Unknown {
        out.push("close_dial");
    }
    if d.latch != Latch::Clear {
        out.push("latch");
    }
    let stale = Timestamp(NOW.0 - 60 * MIN);
    for t in [
        s.hosting.observed_at,
        s.activity.observed_at,
        s.selfcont.observed_at,
        s.parked.observed_at,
        s.input.observed_at,
        s.work.observed_at,
        s.owned.observed_at,
        s.custody.observed_at,
        s.revived.observed_at,
        s.coord_finished.observed_at,
    ] {
        if t <= stale {
            out.push("stale");
            break;
        }
    }
    out
}

/// One checked case; `Some(reason)` is a counter-example.
fn guard_case(
    s: &SessionState,
    items: &[WorkItemView],
    d: &Dials,
    host: HostCaps,
) -> Option<String> {
    // The check is against the Unknowns read straight off the inputs, not
    // against the guard's own report: `Close` is built only from an all-true
    // `close_proof`, so re-asserting the guards here could not fail.
    let dec = decide(s, items, d, host, NOW);
    if dec.action.is_close() {
        let unknown = unknown_inputs(s, items, d);
        if !unknown.is_empty() {
            return Some(format!("closed over Unknown input(s) {unknown:?}: {dec:?}"));
        }
    }
    None
}

struct Tally {
    closes: usize,
    unknown_cases: usize,
}

fn run_guard_property(seed: u64) -> (Tally, Option<String>) {
    let mut r = Rng::new(seed);
    let mut t = Tally {
        closes: 0,
        unknown_cases: 0,
    };
    for i in 0..CASES {
        let s = gen_state(&mut r);
        let items = gen_items(&mut r);
        let d = gen_dials(&mut r);
        let host = if r.chance(70) { X } else { INTERIM };
        if !unknown_inputs(&s, &items, &d).is_empty() {
            t.unknown_cases += 1;
        }
        if decide(&s, &items, &d, host, NOW).action.is_close() {
            t.closes += 1;
        }
        if let Some(why) = guard_case(&s, &items, &d, host) {
            return (t, Some(format!("seed {seed} case {i}: {why}")));
        }
    }
    (t, None)
}

#[test]
fn p1_no_generated_state_closes_with_an_unknown_conjunct() {
    let (t, bad) = run_guard_property(0x5e55_1013);
    assert!(bad.is_none(), "{}", bad.unwrap_or_default());
    // Not vacuous: the generator reaches the close and the Unknowns.
    assert!(t.closes >= 50, "only {} generated closes", t.closes);
    assert!(
        t.unknown_cases >= CASES / 2,
        "only {} Unknown cases",
        t.unknown_cases
    );
}

#[test]
fn p1_can_fail_each_dropped_conjunct_yields_a_counter_example() {
    // Each mutation lets one Unknown conjunct read True; the same generator must
    // then find a close over an Unknown input.
    for &m in P1_PARTNERS {
        let (_, bad) = mutation::with(&[m], || run_guard_property(0x5e55_1013));
        assert!(
            bad.is_some(),
            "{m:?}: the property found no counter-example"
        );
    }
}

// ---------------------------------------------------------------------------
// Property 2: the fold — order-independent, and the same no-close property
// ---------------------------------------------------------------------------

fn gen_event(r: &mut Rng, by: Instance) -> EventKind {
    match r.below(18) {
        0 => EventKind::HostLive {
            instance: inst(r),
            config_dir: "/c".into(),
            cc_version: "2.1.332".into(),
            pane_shape: PaneShape::Holder,
        },
        1 => EventKind::RegistrySeen,
        2 => EventKind::TurnStart,
        3 => EventKind::TurnEnd,
        4 => EventKind::CompactStart,
        5 => EventKind::CompactEnd,
        6 => EventKind::Background {
            agents: u32::try_from(r.below(2)).expect("agents"),
            workflows: 0,
            shells: u32::try_from(r.below(2)).expect("shells"),
            stray_shells: 0,
            monitors: 0,
            mcp_tasks: 0,
        },
        7 => EventKind::StopFailure(gen_parked(r, by)),
        8 => EventKind::InputRead(gen_input(r)),
        9 => EventKind::ParkedRead(gen_parked(r, by)),
        10 => EventKind::SelfContRead(match gen_selfconts(r, by) {
            SelfConts::Known(v) => v,
            SelfConts::Unknown(_) => vec![],
        }),
        11 => EventKind::SelfContUnknown(u("selfcont")),
        12 => EventKind::WorkRead(gen_work(r)),
        13 => EventKind::OwnedRead(if r.chance(30) {
            OwnedAxis::Unknown(u("owned"))
        } else {
            OwnedAxis::Known
        }),
        14 => EventKind::CustodyRead(gen_custody(r)),
        15 => EventKind::CoordRow {
            finished: gen_tri(r, "coord_row"),
        },
        16 => EventKind::RevivedRead(gen_tri(r, "revived")),
        _ => EventKind::UnknownKind("future_kind".into()),
    }
}

/// A happy prefix (a live, finished, idle, clean session) so folded states
/// reach the close, then random events over the last hour.
fn gen_events(r: &mut Rng) -> (Vec<Event>, bool) {
    let by = Instance {
        pid: 11,
        proc_start: 111,
    };
    let mut ev: Vec<(Timestamp, EventKind)> = Vec::new();
    let prefixed = r.chance(60);
    if prefixed {
        let t0 = Timestamp(NOW.0 - 50 * MIN);
        let end = Timestamp(NOW.0 - 40 * MIN);
        ev.push((
            t0,
            EventKind::HostLive {
                instance: by,
                config_dir: "/c".into(),
                cc_version: "2.1.332".into(),
                pane_shape: PaneShape::Holder,
            },
        ));
        ev.push((t0, EventKind::RegistrySeen));
        ev.push((t0, EventKind::TurnStart));
        ev.push((end, EventKind::TurnEnd));
        for k in [
            EventKind::ModeRead {
                mode: Mode::Unattended,
                pane_kind: PaneKind::Terminal,
            },
            EventKind::InputRead(Input::Clear),
            EventKind::SelfContRead(vec![]),
            EventKind::ParkedRead(Parked::None),
            EventKind::WorkRead(Declared::Finished {
                at: end,
                kind: FinishKind::Done,
                items: vec![],
            }),
            EventKind::OwnedRead(OwnedAxis::Known),
            EventKind::CustodyRead(CustodyAxis::Known(vec![(
                "/w".into(),
                Custody::Clean {
                    evidence: "e".into(),
                },
            )])),
            EventKind::CoordRow {
                finished: Tri::True,
            },
            EventKind::RevivedRead(Tri::False),
            EventKind::RegistrySeen,
            // A fresh read of no background work: idle keeps its turn-end clock.
            EventKind::Background {
                agents: 0,
                workflows: 0,
                shells: 0,
                stray_shells: 0,
                monitors: 0,
                mcp_tasks: 0,
            },
        ] {
            ev.push((NOW, k));
        }
    }
    // Half the prefixed sequences take their random events AFTER the prefix
    // (at NOW, later seq), so an Unknown read lands on an otherwise closable
    // state; the rest spread them over the hour, where the prefix's NOW reads
    // usually overwrite them.
    let after = prefixed && r.chance(50);
    let n = r.below(6);
    for _ in 0..n {
        let t = if after {
            NOW
        } else {
            Timestamp(NOW.0 - r.below(60) * MIN)
        };
        let k = gen_event(r, by);
        ev.push((t, k));
    }
    let events = ev
        .into_iter()
        .enumerate()
        .map(|(i, (at, kind))| Event {
            at,
            seq: i as u64,
            kind,
        })
        .collect();
    (events, prefixed)
}

fn run_fold_property(seed: u64) -> (Tally, Option<String>) {
    let mut r = Rng::new(seed);
    let mut t = Tally {
        closes: 0,
        unknown_cases: 0,
    };
    for i in 0..CASES {
        let (events, prefixed) = gen_events(&mut r);
        let s = fold(
            SessionState::unread("gen", Timestamp(NOW.0 - 60 * MIN)),
            &events,
        );
        // Order independence: the producer's order does not matter, only (at, seq).
        let mut shuffled = events.clone();
        for j in (1..shuffled.len()).rev() {
            let k = usize::try_from(r.below(j as u64 + 1)).expect("k");
            shuffled.swap(j, k);
        }
        let s2 = fold(
            SessionState::unread("gen", Timestamp(NOW.0 - 60 * MIN)),
            &shuffled,
        );
        if s != s2 {
            return (
                t,
                Some(format!("seed {seed} case {i}: fold depends on input order")),
            );
        }
        let items = gen_items(&mut r);
        let d = if r.chance(80) {
            dials()
        } else {
            gen_dials(&mut r)
        };
        // Only a prefixed sequence can reach the close: an unread one is
        // Unknown everywhere and would satisfy the count without testing it.
        if prefixed && !unknown_inputs(&s, &items, &d).is_empty() {
            t.unknown_cases += 1;
        }
        if decide(&s, &items, &d, X, NOW).action.is_close() {
            t.closes += 1;
        }
        if let Some(why) = guard_case(&s, &items, &d, X) {
            return (
                t,
                Some(format!("seed {seed} case {i}: {why}\n events {events:?}")),
            );
        }
    }
    (t, None)
}

#[test]
fn p2_no_folded_event_sequence_closes_with_an_unknown_conjunct() {
    let (t, bad) = run_fold_property(0xf01d_0039);
    assert!(bad.is_none(), "{}", bad.unwrap_or_default());
    assert!(t.closes >= 50, "only {} folded closes", t.closes);
    assert!(
        t.unknown_cases >= CASES / 8,
        "only {} Unknown cases",
        t.unknown_cases
    );
}

#[test]
fn p2_can_fail_a_dropped_conjunct_yields_a_counter_example() {
    // An Unknown read after the clean prefix lands on a closable state.
    for &m in P2_PARTNERS {
        let (_, bad) = mutation::with(&[m], || run_fold_property(0xf01d_0039));
        assert!(
            bad.is_some(),
            "{m:?}: the fold property found no counter-example"
        );
    }
}

// ---------------------------------------------------------------------------
// Property 3: L2 — a session held after a relayed exit
// ---------------------------------------------------------------------------

/// A session whose `claude` exited through relayed input, with every other
/// axis generated; a third of them owe nothing at all.
fn gen_relayed(r: &mut Rng) -> (SessionState, Vec<WorkItemView>) {
    let mut s = gen_state(r);
    let typed = r.pick(&[
        TypedExit::RelayedUnstamped,
        TypedExit::RelayedUserSession { remote_block: true },
    ]);
    s.hosting = Observed::new(
        Hosting::Exited(ExitFacts {
            code: Some(0),
            initiator: ExitInitiator::SelfExit,
            door: None,
            typed: Some(typed),
            at: Timestamp(NOW.0 - MIN),
            creator: Principal::Session("creator".into()),
            writes: vec![],
            read_back_gone: true,
        }),
        NOW,
    );
    s.exit_schedules = match r.below(3) {
        0 => None,
        1 => Some(SelfConts::Unknown(u("exit_schedules"))),
        _ => Some(SelfConts::Known(vec![])),
    };
    s.hold = None;
    // The first verdict reads fresh inputs (a stale or skewed read is D0's
    // withhold, which no rule passes, S2): the hold starts at the exit itself.
    s.schema_skew = None;
    freshen(&mut s);
    // D4, and with it the hold, is for a session whose W is not Finished (a
    // finished one exits as `ExitedFinished`, nothing to hold).
    if matches!(s.work.value, Declared::Finished { .. }) {
        s.work = Observed::new(Declared::Working, NOW);
    }
    let items = if r.chance(33) {
        // Owes nothing: no declaration, no item, clean custody (8e).
        s.work = Observed::new(Declared::Undeclared, NOW);
        s.custody = Observed::new(
            CustodyAxis::Known(vec![(
                "/w".into(),
                Custody::Clean {
                    evidence: "e".into(),
                },
            )]),
            NOW,
        );
        vec![]
    } else {
        gen_items(r)
    };
    (s, items)
}

fn freshen(s: &mut SessionState) {
    s.activity.observed_at = NOW;
    s.selfcont.observed_at = NOW;
    s.parked.observed_at = NOW;
    s.input.observed_at = NOW;
    s.work.observed_at = NOW;
    s.owned.observed_at = NOW;
    s.custody.observed_at = NOW;
    s.revived.observed_at = NOW;
    s.coord_finished.observed_at = NOW;
}

fn holds(dec: &crate::model::Decision) -> bool {
    dec.caps.iter().any(|c| matches!(c, Cap::Hold { .. }))
}

fn hold_starts(dec: &crate::model::Decision) -> usize {
    dec.notices
        .iter()
        .filter(|n| matches!(n, Notice::HoldStart { .. }))
        .count()
}

struct HeldTally {
    owes_nothing: usize,
    resumed: usize,
    /// Later ticks of a resumed (live) held session with the continue dial on:
    /// the ticks where a Continue is reachable at all.
    live_ticks: usize,
}

/// A held verdict queues nothing: no Continue, and no resume carrying a message.
/// The `WithMessage` arm is a guard with no partner: `relayed_hold` resumes only
/// bare, and `d4_resume` (the one `WithMessage` producer) is not reached by a
/// relayed exit, so no mutation in the kernel today routes a held session there.
fn queues_a_message(dec: &crate::model::Decision) -> bool {
    dec.action.is_continue()
        || matches!(
            dec.action,
            Action::ResumeAt {
                via: ResumeVia::WithMessage,
                ..
            }
        )
}

fn run_l2_property(seed: u64) -> (HeldTally, Option<String>) {
    let mut r = Rng::new(seed);
    let mut t = HeldTally {
        owes_nothing: 0,
        resumed: 0,
        live_ticks: 0,
    };
    for i in 0..CASES / 4 {
        let (mut s, items) = gen_relayed(&mut r);
        let host = if r.chance(70) { X } else { INTERIM };
        let d = gen_dials(&mut r);
        let owes_nothing = owed_facts(&s, &items).is_empty();
        if owes_nothing {
            t.owes_nothing += 1;
        }
        // The first verdict after the relayed exit.
        let d0 = decide(&s, &items, &d, host, NOW);
        if queues_a_message(&d0) {
            return (
                t,
                Some(format!(
                    "seed {seed} case {i}: a message queued at the hold: {d0:?}"
                )),
            );
        }
        if !holds(&d0) {
            return (
                t,
                Some(format!(
                    "seed {seed} case {i}: no hold cap at the hold: {d0:?}"
                )),
            );
        }
        if hold_starts(&d0) != 1 {
            return (
                t,
                Some(format!(
                    "seed {seed} case {i}: {} hold-start notices (owes nothing: {owes_nothing}): {d0:?}",
                    hold_starts(&d0)
                )),
            );
        }
        // The host records the hold; a resumed session lives again.
        let resumed = matches!(d0.action, Action::ResumeAt { .. });
        if resumed {
            t.resumed += 1;
        }
        s.hold = Some(Hold {
            since: NOW,
            resumed,
            last_notice: Some(NOW),
        });
        // Later ticks: whatever the session does next, it stays held.
        let mut later = s.clone();
        for tick in 0..4 {
            let mut g = gen_state(&mut r);
            if !resumed {
                g.hosting = later.hosting.clone();
            }
            g.hold = later.hold.clone();
            g.exit_schedules = later.exit_schedules.clone();
            g.ledger = later.ledger.clone();
            later = g;
            let items = gen_items(&mut r);
            let dec = decide(&later, &items, &d, host, NOW);
            if resumed && d.cont.is_on() {
                t.live_ticks += 1;
            }
            if queues_a_message(&dec) {
                return (
                    t,
                    Some(format!(
                        "seed {seed} case {i} tick {tick}: a held session continued: {dec:?}"
                    )),
                );
            }
            if !holds(&dec) {
                return (
                    t,
                    Some(format!(
                        "seed {seed} case {i} tick {tick}: a verdict without the hold cap: {dec:?}"
                    )),
                );
            }
            if hold_starts(&dec) != 0 {
                return (
                    t,
                    Some(format!(
                        "seed {seed} case {i} tick {tick}: a second hold-start notice: {dec:?}"
                    )),
                );
            }
        }
    }
    (t, None)
}

#[test]
fn p3_l2_a_held_session_is_never_continued_always_carries_the_hold_and_is_told_once() {
    let (t, bad) = run_l2_property(0x0011_2a8e);
    assert!(bad.is_none(), "{}", bad.unwrap_or_default());
    // Not vacuous: sessions owing nothing, resumed ones, and later ticks.
    assert!(
        t.owes_nothing >= 50,
        "only {} owe-nothing holds",
        t.owes_nothing
    );
    assert!(t.resumed >= 20, "only {} resumed holds", t.resumed);
    assert!(
        t.live_ticks >= 200,
        "only {} live ticks with continue on",
        t.live_ticks
    );
}

#[test]
fn p3_can_fail_each_hold_rule_dropped_yields_a_counter_example() {
    for &m in P3_PARTNERS {
        let (_, bad) = mutation::with(&[m], || run_l2_property(0x0011_2a8e));
        assert!(
            bad.is_some(),
            "{m:?}: the L2 property found no counter-example"
        );
    }
}

#[test]
fn the_generator_is_deterministic() {
    let a: Vec<u64> = {
        let mut r = Rng::new(7);
        (0..8).map(|_| r.next()).collect()
    };
    let b: Vec<u64> = {
        let mut r = Rng::new(7);
        (0..8).map(|_| r.next()).collect()
    };
    assert_eq!(a, b);
    let mut r = Rng::new(7);
    let s1 = gen_state(&mut r);
    let mut r = Rng::new(7);
    let s2 = gen_state(&mut r);
    assert_eq!(s1, s2);
    let _ = inst(&mut r);
}
