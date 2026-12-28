//! The close guard G1-G9 (architecture §3.3) and the interim narrowing (I1, I6,
//! I8): is nothing of a finished session still open? Yes only if EVERY conjunct
//! is `True` under Kleene conjunction; `Unknown` is not `True`.
//!
//! **Who asks.** A restart: of the finished sessions it stops, only those this
//! guard cleared at the stop stay down ([`crate::evaluate::restore_class`],
//! r3). [`crate::decide()`] carries the report beside its answer and acts on none
//! of it. Whether a finished tab closes is another question, answered by
//! [`crate::closing::decide`].
//!
//! Decisions recorded where the architecture leaves the reading open:
//!
//! - **G3's grace.** G3 is `True` only once the session has been continuously
//!   `Idle` for the grace window (10 min; capacity may shorten it to `g_min`
//!   = 2 min via `dials.grace_override`, never below, and an unreadable
//!   capacity never shortens it — S5). Any live shell, proven stray or not, makes
//!   G3 `False` (a stray is still `Work`; "never Close while a stray runs").
//! - **G7 over an empty touched set.** `True` only for
//!   [`CustodyAxis::NothingTouched`]: discovery ran, found no tree, AND the cwd
//!   was positively read to be inside no repository (E-CU1 C2, measured: a
//!   root-cwd session with the root `.git` moved aside is judged by its members
//!   alone). An empty `Known` set, and discovery that did not run, are
//!   `Unknown`. `Absent` is `Unknown`
//!   (T14): a missing tree is not evidence nothing lives only in it.
//! - **G9's latch.** An unreadable latch reads TRIPPED once it has been
//!   unreadable longer than one poll interval (closing is the destructive
//!   direction); within the interval it is `Unknown`.
//! - **Pane kind.** Only a plain terminal pane clears: a steward or
//!   looping-agent pane is owned by its launcher (RV5-3), an unreadable kind is
//!   `Unknown`; both fold into G3.
//! - **Interim narrowing** (I1, I6, I8) applies only on the interim host; build X
//!   carries G1-G9 and the close dial.

use crate::model::{Dials, Guard, GuardId, HostCaps, ItemState, WorkItemView};
use crate::mutation::{mutated, Mutation};
use crate::state::{
    reads_clean, revived_read, tau, Activity, Custody, CustodyAxis, Declared, Dur, Input, Latch,
    Mode, OwnedAxis, PaneKind, Parked, SelfConts, SessionState, Timestamp, Tri, Unk, GRACE,
    GRACE_MIN,
};

/// What each conjunct read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardReport {
    pub guards: Vec<Guard>,
}

impl GuardReport {
    /// Kleene conjunction of every conjunct.
    pub fn verdict(&self) -> Tri {
        Tri::all(self.guards.iter().map(|g| g.value.clone()))
    }
}

fn g(id: GuardId, value: Tri, note: impl Into<String>) -> Guard {
    Guard {
        id,
        value,
        note: note.into(),
    }
}

fn unknown_of(u: &Unk) -> Tri {
    Tri::Unknown(u.clone())
}

/// Evaluate G1-G9 and the interim conjuncts.
pub fn evaluate(
    s: &SessionState,
    items: &[WorkItemView],
    dials: &Dials,
    host: HostCaps,
    now: Timestamp,
) -> GuardReport {
    let mut guards: Vec<Guard> = Vec::new();

    // G1: the coord row says finished.
    guards.push(g(
        GuardId::G1,
        s.coord_finished.value.clone(),
        "coord session_status=finished",
    ));

    // G2: W = Finished (provenance verified) and not R.
    let w = match &s.work.value {
        Declared::Finished { .. } => Tri::True,
        Declared::Unknown(u) => unknown_of(u),
        _ => Tri::False,
    };
    guards.push(g(
        GuardId::G2,
        w.and(revived_read(s).negate()),
        "W=Finished and not R",
    ));

    // G3: idle through the grace window, no work/unknown child, a plain pane.
    let grace = dials
        .grace_override
        .map_or(GRACE, |o| o.max(GRACE_MIN).min(GRACE));
    let (g3, note) = match &s.activity.value {
        Activity::Idle { grace_from, .. } => {
            if now >= grace_from.plus(grace) {
                (Tri::True, "idle through the grace window".to_string())
            } else {
                (Tri::False, "grace window still running".to_string())
            }
        }
        Activity::Unknown(u) => (unknown_of(u), "activity unknown".to_string()),
        Activity::Turn | Activity::Compacting { .. } => (Tri::False, "a turn is open".to_string()),
        Activity::Delegated { .. } => (Tri::False, "delegated work in flight".to_string()),
        // The partners that wrongly let a shell close: DropG3 (a live non-stray
        // shell is not counted) and CountStrayAsNoChild (a proven stray is).
        Activity::ShellPinned { .. }
            if (mutated(Mutation::DropG3) && !s.activity.value.pinned_by_strays())
                || (mutated(Mutation::CountStrayAsNoChild)
                    && s.activity.value.pinned_by_strays()) =>
        {
            (Tri::True, "mutated: shell not counted".to_string())
        }
        Activity::ShellPinned { .. } => (
            Tri::False,
            "a live shell (a stray is still work)".to_string(),
        ),
    };
    let pane = match s.pane_kind {
        PaneKind::Terminal => Tri::True,
        PaneKind::Steward | PaneKind::Looping => Tri::False,
        PaneKind::Unreadable => Tri::unknown("pane_kind", "unreadable"),
    };
    guards.push(g(GuardId::G3, g3.and(pane), note));

    // G4: S = empty.
    let g4 = match &s.selfcont.value {
        SelfConts::Unknown(u) => unknown_of(u),
        SelfConts::Known(_) => Tri::from_bool(s.holding_selfcont().is_empty()),
    };
    guards.push(g(GuardId::G4, g4, "S is empty"));

    // G5: P = None.
    let g5 = match &s.parked.value {
        _ if mutated(Mutation::DropG5) => Tri::True,
        Parked::None => Tri::True,
        Parked::Unknown(u) => unknown_of(u),
        _ => Tri::False,
    };
    guards.push(g(GuardId::G5, g5, "P is None"));

    // G6: I = Clear.
    let g6 = match &s.input.value {
        _ if mutated(Mutation::DropG6) => Tri::True,
        Input::Clear => Tri::True,
        Input::Unknown(u) => unknown_of(u),
        Input::Dialog { .. } | Input::Draft { .. } => Tri::False,
    };
    guards.push(g(GuardId::G6, g6, "I is Clear"));

    // G7: every tree of the touched set Clean.
    let g7 = match &s.custody.value {
        _ if mutated(Mutation::DropG7) => Tri::True,
        CustodyAxis::Unknown(u) => unknown_of(u),
        // The one empty touched set that clears: discovery ran AND the cwd is
        // positively inside no repository (E-CU1 C2; §4.2 item 1). A WIDENING
        // over the first kernel, recorded for Phase 39's cross-version test.
        CustodyAxis::NothingTouched { .. } => {
            if mutated(Mutation::EmptyTouchedSetUnknown) {
                Tri::unknown("custody", "mutated: an empty touched set read as UNKNOWN")
            } else {
                Tri::True
            }
        }
        // An empty set with no such fact is not cleanliness.
        CustodyAxis::Known(trees) if trees.is_empty() => Tri::unknown(
            "custody",
            "no touched tree, and the cwd is not proven outside every repository",
        ),
        CustodyAxis::Known(trees) => {
            if trees
                .iter()
                .any(|(_, c)| matches!(c, Custody::Dirty { .. }))
            {
                Tri::False
            } else if let Some((p, c)) = trees.iter().find(|(_, c)| !reads_clean(c)) {
                Tri::unknown("custody", format!("{p}: {c:?}"))
            } else {
                Tri::True
            }
        }
    };
    guards.push(g(GuardId::G7, g7, "every touched tree Clean"));

    // G8: every owned item terminal for the session.
    let g8 = match &s.owned.value {
        OwnedAxis::Unknown(u) if !mutated(Mutation::ReadOwnedUnknownAsKnown) => unknown_of(u),
        OwnedAxis::Unknown(_) => Tri::all(items.iter().map(WorkItemView::terminal_for_session)),
        OwnedAxis::Known => Tri::all(items.iter().map(|i| match &i.state {
            ItemState::Unknown(u) => Tri::Unknown(u.clone()),
            _ => i.terminal_for_session(),
        })),
    };
    guards.push(g(GuardId::G8, g8, "every owned item terminal-for-session"));

    // G9: every input fresh, dials readable, latch clear for this fn_version.
    let fresh = Tri::all([
        fresh_or_unknown("hosting", s.hosting.fresh(now, tau::H)),
        fresh_or_unknown("activity", s.activity.fresh(now, tau::A)),
        fresh_or_unknown("input", s.input.fresh(now, tau::I)),
        fresh_or_unknown("selfcont", s.selfcont.fresh(now, tau::S)),
        fresh_or_unknown("parked", s.parked.fresh(now, tau::P)),
        fresh_or_unknown("owned", s.owned.fresh(now, tau::O)),
        fresh_or_unknown("custody", s.custody.fresh(now, tau::K)),
        fresh_or_unknown("work", s.work.fresh(now, tau::W)),
        fresh_or_unknown("coord_finished", s.coord_finished.fresh(now, tau::C)),
        fresh_or_unknown("revived", s.revived.fresh(now, tau::R)),
        match &s.schema_skew {
            Some(u) => unknown_of(u),
            None => Tri::True,
        },
    ]);
    let latch = match dials.latch {
        Latch::Clear => Tri::True,
        Latch::Tripped => Tri::False,
        Latch::Unreadable { since } => {
            if now.since(since) > dials.latch_poll_interval {
                Tri::False
            } else {
                Tri::unknown("latch", "unreadable within one poll interval")
            }
        }
    };
    guards.push(g(
        GuardId::G9,
        fresh.and(latch),
        "inputs fresh; latch clear",
    ));

    // The close dial is a conjunct too (a preference, held at its last value).
    let dial = match dials.close {
        crate::model::Dial::On => Tri::True,
        crate::model::Dial::Off => Tri::False,
        crate::model::Dial::Unknown => Tri::unknown("dial", "lifecycle.close never read"),
    };
    guards.push(g(GuardId::Dial, dial, "lifecycle.close"));

    // Interim narrowing: fail-closed conjuncts on the CLI host only.
    if host.is_interim() {
        guards.push(g(
            GuardId::I1,
            Tri::from_bool(host.build_allowlisted && host.cell_allowlisted),
            "cell and build on the interim allow-list",
        ));
        let i6 = match (s.mode, &s.activity.value) {
            (Mode::Unattended, _) => Tri::True,
            (_, Activity::Idle { since_turn_end, .. }) => {
                Tri::from_bool(now.since(*since_turn_end) >= Dur::mins(60))
            }
            _ => Tri::False,
        };
        guards.push(g(GuardId::I6, i6, "attended: 60 min of continuous idle"));
        guards.push(g(
            GuardId::I8,
            Tri::from_bool(!dials.drain_or_self_hold),
            "no drain or executor self-hold",
        ));
    }

    GuardReport { guards }
}

fn fresh_or_unknown(axis: &str, fresh: bool) -> Tri {
    if fresh {
        Tri::True
    } else {
        Tri::unknown(axis.to_string(), "stale")
    }
}

#[cfg(test)]
mod tests;
