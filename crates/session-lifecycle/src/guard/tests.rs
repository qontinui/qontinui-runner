use super::*;
use crate::model::{Dial, ItemKind, ItemState};
use crate::state::{
    ApiErrorKind, Custody, CustodyAxis, DialogKind, Input, Latch, Observed, OwnedAxis, Parked,
    SelfCont, SelfConts,
};
use crate::testkit::*;

fn report(s: &SessionState) -> GuardReport {
    evaluate(s, &[done("w")], &dials(), X, NOW)
}

#[test]
fn a_clean_finished_idle_session_clears_every_conjunct() {
    let r = report(&closable());
    assert!(r.verdict().is_true(), "{:?}", r.guards);
}

fn expect_not_true(mut s: SessionState, mutate: impl FnOnce(&mut SessionState), id: GuardId) {
    mutate(&mut s);
    let r = report(&s);
    assert!(!r.verdict().is_true(), "{id:?} should refuse");
    let hit = r
        .guards
        .iter()
        .find(|g| g.id == id)
        .expect("conjunct present");
    assert!(!hit.value.is_true(), "{id:?}: {hit:?}");
}

#[test]
fn g1_coord_row() {
    expect_not_true(
        closable(),
        |s| s.coord_finished = Observed::new(Tri::False, NOW),
        GuardId::G1,
    );
    expect_not_true(
        closable(),
        |s| s.coord_finished = Observed::new(Tri::unknown("c", "x"), NOW),
        GuardId::G1,
    );
}

#[test]
fn g2_declaration_and_revival() {
    expect_not_true(
        closable(),
        |s| s.revived = Observed::new(Tri::True, NOW),
        GuardId::G2,
    );
    expect_not_true(
        closable(),
        |s| s.revived = Observed::new(Tri::unknown("r", "x"), NOW),
        GuardId::G2,
    );
    expect_not_true(
        closable(),
        |s| s.work = Observed::new(Declared::Undeclared, NOW),
        GuardId::G2,
    );
    expect_not_true(
        closable(),
        |s| {
            s.work = Observed::new(
                Declared::Unknown(Unk::new("d", "declaration_unverified")),
                NOW,
            )
        },
        GuardId::G2,
    );
}

#[test]
fn g3_grace_children_and_pane_kind() {
    // Inside the grace window.
    expect_not_true(
        closable(),
        |s| {
            s.activity = Observed::new(
                Activity::Idle {
                    since_turn_end: NOW,
                    grace_from: Timestamp(NOW.0 - 5 * MIN),
                },
                NOW,
            )
        },
        GuardId::G3,
    );
    // A proven stray still blocks (G3: a stray is still Work).
    expect_not_true(
        closable(),
        |s| {
            s.activity = Observed::new(
                Activity::ShellPinned {
                    shells: 1,
                    stray_shells: 1,
                    monitors: 0,
                    mcp_tasks: 0,
                },
                NOW,
            )
        },
        GuardId::G3,
    );
    expect_not_true(closable(), |s| s.pane_kind = PaneKind::Steward, GuardId::G3);
    expect_not_true(
        closable(),
        |s| s.pane_kind = PaneKind::Unreadable,
        GuardId::G3,
    );
}

#[test]
fn capacity_shortens_grace_to_the_floor_and_never_below() {
    let mut s = closable();
    s.activity = Observed::new(
        Activity::Idle {
            since_turn_end: NOW,
            grace_from: Timestamp(NOW.0 - 3 * MIN),
        },
        NOW,
    );
    assert!(!evaluate(&s, &[done("w")], &dials(), X, NOW)
        .verdict()
        .is_true());
    let mut d = dials();
    d.grace_override = Some(Dur::mins(2));
    assert!(evaluate(&s, &[done("w")], &d, X, NOW).verdict().is_true());
    // An override below the floor is clamped to it.
    d.grace_override = Some(Dur::secs(1));
    s.activity = Observed::new(
        Activity::Idle {
            since_turn_end: NOW,
            grace_from: Timestamp(NOW.0 - MIN),
        },
        NOW,
    );
    assert!(!evaluate(&s, &[done("w")], &d, X, NOW).verdict().is_true());
}

#[test]
fn g4_g5_g6() {
    expect_not_true(
        closable(),
        |s| {
            s.selfcont = Observed::new(
                SelfConts::Known(vec![SelfCont::QueuedNotice { since: NOW }]),
                NOW,
            )
        },
        GuardId::G4,
    );
    expect_not_true(
        closable(),
        |s| s.selfcont = Observed::new(SelfConts::Unknown(Unk::new("s", "x")), NOW),
        GuardId::G4,
    );
    expect_not_true(
        closable(),
        |s| {
            s.parked = Observed::new(
                Parked::ApiError {
                    kind: ApiErrorKind::Overloaded,
                    since: NOW,
                },
                NOW,
            )
        },
        GuardId::G5,
    );
    expect_not_true(
        closable(),
        |s| {
            s.input = Observed::new(
                Input::Dialog {
                    kind: DialogKind::Permission,
                    since: NOW,
                },
                NOW,
            )
        },
        GuardId::G6,
    );
    expect_not_true(
        closable(),
        |s| s.input = Observed::new(Input::Unknown(Unk::new("i", "x")), NOW),
        GuardId::G6,
    );
}

#[test]
fn g7_custody() {
    for c in [
        Custody::Dirty {
            reason: "uncommitted".into(),
        },
        Custody::Unknown {
            reason: "shared_checkout".into(),
        },
        Custody::Absent {
            evidence: "gone".into(),
        },
    ] {
        expect_not_true(
            closable(),
            |s| s.custody = Observed::new(CustodyAxis::Known(vec![("/w".into(), c.clone())]), NOW),
            GuardId::G7,
        );
    }
    // Discovery that did not run is not cleanliness...
    expect_not_true(
        closable(),
        |s| {
            s.custody = Observed::new(
                CustodyAxis::Unknown(Unk::new("custody", "worktrees_unknown")),
                NOW,
            )
        },
        GuardId::G7,
    );
    // ...nor is an empty set with no fact that the cwd is outside every
    // repository...
    expect_not_true(
        closable(),
        |s| s.custody = Observed::new(CustodyAxis::Known(vec![]), NOW),
        GuardId::G7,
    );
    // ...but a touched set discovery RAN and found empty, the cwd positively
    // in no repository, is (E-CU1 C2: a root-cwd session judged by its members
    // alone once the root `.git` is moved aside).
    let mut s = closable();
    s.custody = Observed::new(
        CustodyAxis::NothingTouched {
            evidence: "cwd in no repository".into(),
        },
        NOW,
    );
    let r = evaluate(&s, &[], &dials(), X, NOW);
    assert!(r
        .guards
        .iter()
        .any(|g| g.id == GuardId::G7 && g.value.is_true()));
}

#[test]
fn g8_owned_items() {
    let s = closable();
    for it in [
        crate::testkit::owed("a"),
        item(
            "b",
            ItemKind::CiFirstVerdict,
            ItemState::Impeded {
                refusal: "r".into(),
            },
        ),
        item(
            "c",
            ItemKind::Question,
            ItemState::Unknown(Unk::new("q", "x")),
        ),
    ] {
        let r = evaluate(&s, &[it], &dials(), X, NOW);
        assert!(!r.verdict().is_true());
    }
    // A first-verdict hold is not terminal.
    let mut hold = item(
        "h",
        ItemKind::CiFirstVerdict,
        ItemState::Pending { until: NOW },
    );
    hold.inside_first_verdict_hold = true;
    assert!(!evaluate(&s, &[hold], &dials(), X, NOW).verdict().is_true());
    // Watched and Deferred are terminal.
    let ok = [
        item(
            "w",
            ItemKind::WaitGate,
            ItemState::Watched {
                lane: "gate".into(),
                ack: true,
            },
        ),
        item(
            "d",
            ItemKind::Finding,
            ItemState::Deferred {
                trigger: "t".into(),
            },
        ),
    ];
    assert!(evaluate(&s, &ok, &dials(), X, NOW).verdict().is_true());
    expect_not_true(
        closable(),
        |s| s.owned = Observed::new(OwnedAxis::Unknown(Unk::new("o", "x")), NOW),
        GuardId::G8,
    );
}

#[test]
fn g9_freshness_dials_and_latch() {
    expect_not_true(
        closable(),
        |s| s.input = Observed::new(Input::Clear, Timestamp(NOW.0 - 10 * MIN)),
        GuardId::G9,
    );
    expect_not_true(
        closable(),
        |s| s.schema_skew = Some(Unk::new("schema", "newer")),
        GuardId::G9,
    );
    let s = closable();
    let mut d = dials();
    d.latch = Latch::Tripped;
    assert!(!evaluate(&s, &[done("w")], &d, X, NOW).verdict().is_true());
    // Unreadable past one poll interval reads tripped; within it, Unknown.
    d.latch = Latch::Unreadable {
        since: Timestamp(NOW.0 - 5 * MIN),
    };
    let r = evaluate(&s, &[done("w")], &d, X, NOW);
    assert!(r
        .guards
        .iter()
        .any(|g| g.id == GuardId::G9 && g.value.is_false()));
    d.latch = Latch::Unreadable {
        since: Timestamp(NOW.0 - 1_000),
    };
    let r = evaluate(&s, &[done("w")], &d, X, NOW);
    assert!(r
        .guards
        .iter()
        .any(|g| g.id == GuardId::G9 && g.value.is_unknown()));
    // The close dial.
    for dial in [Dial::Off, Dial::Unknown] {
        let mut d = dials();
        d.close = dial;
        assert!(!evaluate(&s, &[done("w")], &d, X, NOW).verdict().is_true());
    }
}

#[test]
fn interim_narrowing_applies_on_the_interim_host_only() {
    let mut s = closable();
    s.mode = Mode::Attended;
    // Attended and idle only 30 min: the interim host refuses (I6); build X does not.
    assert!(!evaluate(&s, &[done("w")], &dials(), INTERIM, NOW)
        .verdict()
        .is_true());
    assert!(evaluate(&s, &[done("w")], &dials(), X, NOW)
        .verdict()
        .is_true());
    s.activity = Observed::new(
        Activity::Idle {
            since_turn_end: Timestamp(NOW.0 - 61 * MIN),
            grace_from: Timestamp(NOW.0 - 61 * MIN),
        },
        NOW,
    );
    assert!(evaluate(&s, &[done("w")], &dials(), INTERIM, NOW)
        .verdict()
        .is_true());
    // I8: a drain or the restart executor's hold.
    let mut d = dials();
    d.drain_or_self_hold = true;
    assert!(!evaluate(&s, &[done("w")], &d, INTERIM, NOW)
        .verdict()
        .is_true());
    let mut h = INTERIM;
    h.cell_allowlisted = false;
    assert!(!evaluate(&s, &[done("w")], &dials(), h, NOW)
        .verdict()
        .is_true());
}

/// S2's guard half, driven through `evaluate()` and `decide()`: every single
/// conjunct's input made Unknown or stale — one at a time — leaves the verdict
/// not True, in the report and in the one `decide` carries.
#[test]
fn an_unknown_or_stale_conjunct_never_clears() {
    let u = || Unk::new("probe", "forced");
    let old = Timestamp(NOW.0 - 30 * MIN);
    type Mut = Box<dyn Fn(&mut SessionState)>;
    let cases: Vec<(&str, GuardId, Mut)> = vec![
        (
            "coord unknown",
            GuardId::G1,
            Box::new(move |s| s.coord_finished = Observed::new(Tri::Unknown(u()), NOW)),
        ),
        (
            "coord stale",
            GuardId::G9,
            Box::new(move |s| s.coord_finished = Observed::new(Tri::True, old)),
        ),
        (
            "W unknown",
            GuardId::G2,
            Box::new(move |s| s.work = Observed::new(Declared::Unknown(u()), NOW)),
        ),
        (
            "W stale",
            GuardId::G9,
            Box::new(move |s| s.work = Observed::new(s.work.value.clone(), old)),
        ),
        (
            "R unknown",
            GuardId::G2,
            Box::new(move |s| s.revived = Observed::new(Tri::Unknown(u()), NOW)),
        ),
        (
            "R stale",
            GuardId::G9,
            Box::new(move |s| s.revived = Observed::new(Tri::False, old)),
        ),
        (
            "activity unknown",
            GuardId::G3,
            Box::new(move |s| s.activity = Observed::new(Activity::Unknown(u()), NOW)),
        ),
        (
            "activity stale",
            GuardId::G9,
            Box::new(move |s| s.activity = Observed::new(s.activity.value.clone(), old)),
        ),
        (
            "S unknown",
            GuardId::G4,
            Box::new(move |s| s.selfcont = Observed::new(SelfConts::Unknown(u()), NOW)),
        ),
        (
            "S stale",
            GuardId::G9,
            Box::new(move |s| s.selfcont = Observed::new(s.selfcont.value.clone(), old)),
        ),
        (
            "P unknown",
            GuardId::G5,
            Box::new(move |s| s.parked = Observed::new(Parked::Unknown(u()), NOW)),
        ),
        (
            "P stale",
            GuardId::G9,
            Box::new(move |s| s.parked = Observed::new(Parked::None, old)),
        ),
        (
            "I unknown",
            GuardId::G6,
            Box::new(move |s| s.input = Observed::new(Input::Unknown(u()), NOW)),
        ),
        (
            "I stale",
            GuardId::G9,
            Box::new(move |s| s.input = Observed::new(Input::Clear, old)),
        ),
        (
            "K unknown",
            GuardId::G7,
            Box::new(move |s| s.custody = Observed::new(CustodyAxis::Unknown(u()), NOW)),
        ),
        (
            "K stale",
            GuardId::G9,
            Box::new(move |s| s.custody = Observed::new(s.custody.value.clone(), old)),
        ),
        (
            "O unknown",
            GuardId::G8,
            Box::new(move |s| s.owned = Observed::new(OwnedAxis::Unknown(u()), NOW)),
        ),
        (
            "O stale",
            GuardId::G9,
            Box::new(move |s| {
                s.owned = Observed::new(OwnedAxis::Known, Timestamp(NOW.0 - 20 * MIN))
            }),
        ),
        (
            "H stale",
            GuardId::G9,
            Box::new(move |s| s.hosting = Observed::new(s.hosting.value.clone(), old)),
        ),
        (
            "schema skew",
            GuardId::G9,
            Box::new(move |s| s.schema_skew = Some(u())),
        ),
        (
            "pane kind unreadable",
            GuardId::G3,
            Box::new(|s| s.pane_kind = PaneKind::Unreadable),
        ),
    ];
    for (name, id, m) in &cases {
        let mut s = closable();
        m(&mut s);
        let r = report(&s);
        assert!(!r.verdict().is_true(), "{name}: the verdict stayed True");
        assert!(
            r.guards.iter().any(|g| g.id == *id && !g.value.is_true()),
            "{name}: expected {id:?} to refuse: {:?}",
            r.guards
        );
        let dec = crate::decide::decide(&s, &[done("w")], &dials(), X, NOW);
        assert!(!clears(&dec), "{name}: {dec:?}");
    }
    // Control: the unmutated state clears, so every refusal above is the mutation's.
    let control = crate::decide::decide(&closable(), &[done("w")], &dials(), X, NOW);
    assert!(clears(&control), "{control:?}");
}
