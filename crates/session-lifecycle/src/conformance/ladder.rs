//! The CL-14 close-ladder replay (plan `2026-10-28-one-session-lifecycle-authority`
//! Phase 39; architecture §3.6 "a replay test over the distilled census of
//! 2026-10-28 ... must reproduce the CL-14 ladder (0 → 1 → 29 → ≤ 26, the last
//! step pinned after P13 recomputes it under §2.1's R)").
//!
//! T15's fixture carries the 38 coord-finished sessions of 2026-10-28 17:4xZ as
//! content-free rows: the readings the CL-14 measurement took (the #1987
//! custody verdict, the physical custody with the root ignored, the wind-down
//! reason, Claude Code's record), the touched trees as the custody evaluator's
//! probes, and the post-finish user records each session's main transcript
//! holds. The ladder is replayed in two halves:
//!
//! * **The measured rungs** (`as_is`, `primitive_fixed`, `record_not_grid`,
//!   `measured_p3`) reproduce the CL-14 pipeline from its own readings: they are
//!   the measurement the architecture quotes, re-derived so a drift in the
//!   distilled rows is caught.
//! * **The kernel rungs** run `decide()` on a state built from each row:
//!   `kernel_conditions` with R not gating (conditions 1-3, the "29" rung read
//!   by the kernel's own custody rules), and `kernel` with §2.1's R (peer,
//!   own-child and scheduled turns counted; only compaction summaries and
//!   no-turn local commands excluded). `kernel` is T15's pinned literal.
//!
//! A row whose R was re-read from its transcript with `isMeta` records INCLUDED
//! is `r_read: "reread"`; a row whose transcript this box no longer holds keeps
//! the CL-14 reading, which excluded `isMeta` records, and is
//! `r_read: "cl14_ismeta_excluded"`. The fixture pins how many of the kernel's
//! closes rest on such a carried reading, so the ceiling's remaining doubt is a
//! number, not a sentence.

use serde::Deserialize;

use super::{tree_probe, tri, TreeSpec};
use crate::evaluate::{custody_axis, revived, RecordKind, Scope, TranscriptRecord, TurnOrigin};
use crate::state::{
    Activity, CustodyAxis, Declared, FinishKind, Observed, SessionState, Timestamp, Tri, Unk,
};
use crate::testkit::{closable, dials, NOW, X};

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct LadderSpec {
    pub expect: LadderExpect,
    /// The ids `kernel` closes, in fixture order: a count alone would let two
    /// compensating errors pass.
    pub kernel_closes: Vec<String>,
    /// How many of `kernel_closes` rest on a CL-14 R reading that excluded
    /// `isMeta` records (the transcript is gone): the ceiling's residue.
    pub carried_r_reads: usize,
    /// The ids §2.1's R reads revived (True), in fixture order: R's reading of
    /// the 38 pinned on its own, since every one of them is also held by G7 or
    /// G3 and so moves no rung.
    pub r_holds: Vec<String>,
    pub sessions: Vec<LadderSession>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct LadderExpect {
    pub as_is: usize,
    pub primitive_fixed: usize,
    pub record_not_grid: usize,
    pub measured_p3: usize,
    pub kernel_conditions: usize,
    pub kernel: usize,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct LadderSession {
    pub id: String,
    /// `worktree`, `root` or `deleted`.
    pub cwd: String,
    pub coord_row: String,
    /// The #1987 wind-down reason: `grid_busy` or `live_children`.
    pub wind_down: String,
    /// Claude Code's own session record: `idle` or `shell`.
    pub record: String,
    pub work_child: bool,
    /// #1987's custody as coded: `clean`, `shared_checkout`, `ownership_unreadable`.
    pub s0: String,
    /// Physical custody with the root ignored: `clean`, `dirty_patch_equivalent`,
    /// `dirty`, `unknown`.
    pub physical: String,
    /// `graceful_exit` refused the session for its MCP shim child.
    pub primitive_refused: bool,
    pub cwd_probe_failed: bool,
    /// `true`, `false` or `unknown` (the root's `.git` moved aside: `false`).
    pub cwd_in_repo: String,
    #[serde(default)]
    pub trees: Vec<TreeSpec>,
    /// `reread` or `cl14_ismeta_excluded`.
    pub r_read: String,
    #[serde(default)]
    pub post_finish: Vec<PostFinish>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct PostFinish {
    /// `human`, `peer`, `scheduled`, `task_notification`, `auto_continuation`.
    pub origin: String,
    pub compact: bool,
    pub count: u32,
}

fn origin(s: &str) -> TurnOrigin {
    match s {
        "human" => TurnOrigin::Human,
        "peer" => TurnOrigin::Peer,
        "scheduled" => TurnOrigin::Scheduled,
        "task_notification" => TurnOrigin::TaskNotification,
        "auto_continuation" => TurnOrigin::AutoContinuation,
        other => panic!("ladder origin {other}"),
    }
}

/// The finish stamp every row is measured from (relative: the rows carry no
/// times, only which records came after the finish).
const STAMP: Timestamp = Timestamp(NOW.0 - 3_600_000);

fn records(s: &LadderSession) -> Vec<TranscriptRecord> {
    let mut out = Vec::new();
    for (i, p) in s.post_finish.iter().enumerate() {
        for k in 0..p.count {
            out.push(TranscriptRecord {
                at: Timestamp(STAMP.0 + 1_000 * (1 + i as u64) + u64::from(k)),
                scope: Scope::Main,
                kind: RecordKind::TurnOpen {
                    origin: origin(&p.origin),
                    compact_summary: p.compact,
                    no_turn: false,
                },
            });
        }
    }
    out
}

fn custody(s: &LadderSession) -> CustodyAxis {
    if s.cwd_probe_failed {
        return CustodyAxis::Unknown(Unk::new("custody", "probe_failed: the cwd was deleted"));
    }
    let probes: Vec<_> = s.trees.iter().map(tree_probe).collect();
    custody_axis(&probes, &[], true, &tri(&s.cwd_in_repo))
}

/// The state `decide()` reads for one row: a finished, idle-past-grace,
/// coord-finished session (the 38 are coord-finished by selection), with A, K
/// and R from the row. `r_gates` false is the "conditions 1-3" rung.
fn state(s: &LadderSession, r_gates: bool) -> SessionState {
    let mut st = closable();
    st.session_id = s.id.clone();
    st.work = Observed::new(
        Declared::Finished {
            at: STAMP,
            kind: FinishKind::Done,
            items: vec![],
        },
        NOW,
    );
    if s.record == "shell" || s.work_child {
        st.activity = Observed::new(
            Activity::ShellPinned {
                shells: 1,
                stray_shells: 0,
                monitors: 0,
                mcp_tasks: 0,
            },
            NOW,
        );
    }
    st.custody = Observed::new(custody(s), NOW);
    let r = if r_gates {
        revived(&records(s), true, Some(STAMP))
    } else {
        Tri::False
    };
    st.revived = Observed::new(r, NOW);
    st
}

fn kernel_closes(s: &LadderSession, r_gates: bool) -> bool {
    crate::decide::decide(&state(s, r_gates), &[], &dials(), X, NOW)
        .action
        .is_close()
}

/// One rung's count and the ids that pass it.
pub(super) struct Rungs {
    pub counts: LadderExpect,
    pub kernel_ids: Vec<String>,
    pub carried: usize,
    pub r_ids: Vec<String>,
}

pub(super) fn rungs(spec: &LadderSpec) -> Rungs {
    let ss = &spec.sessions;
    let count = |p: &dyn Fn(&LadderSession) -> bool| ss.iter().filter(|s| p(s)).count();
    let idle = |s: &LadderSession| s.record == "idle" && !s.work_child;
    let kernel_ids: Vec<String> = ss
        .iter()
        .filter(|s| kernel_closes(s, true))
        .map(|s| s.id.clone())
        .collect();
    let r_ids: Vec<String> = ss
        .iter()
        .filter(|s| revived(&records(s), true, Some(STAMP)).is_true())
        .map(|s| s.id.clone())
        .collect();
    let carried = ss
        .iter()
        .filter(|s| kernel_ids.contains(&s.id) && s.r_read != "reread")
        .count();
    Rungs {
        counts: LadderExpect {
            // #1987 as coded: the grid's busy reason, a work child, its custody
            // verdict, then the close primitive's any-child refusal.
            as_is: count(&|s| {
                s.wind_down != "grid_busy"
                    && !s.work_child
                    && s.s0 == "clean"
                    && !s.primitive_refused
            }),
            primitive_fixed: count(&|s| {
                s.wind_down != "grid_busy" && !s.work_child && s.s0 == "clean"
            }),
            // Claude Code's record instead of the grid.
            record_not_grid: count(&|s| idle(s) && s.s0 == "clean"),
            // The root not a repo, closed rows read by attribution, landed
            // equivalence recognised: the physical custody reading.
            measured_p3: count(&|s| {
                idle(s) && matches!(s.physical.as_str(), "clean" | "dirty_patch_equivalent")
            }),
            kernel_conditions: count(&|s| kernel_closes(s, false)),
            kernel: kernel_ids.len(),
        },
        kernel_ids,
        carried,
        r_ids,
    }
}

/// The replay's failures (empty when every rung reproduces).
pub(super) fn run_ladder(spec: &LadderSpec) -> Vec<String> {
    let r = rungs(spec);
    let mut out = Vec::new();
    if r.counts != spec.expect {
        out.push(format!(
            "ladder: got {:?}, expected {:?}",
            r.counts, spec.expect
        ));
    }
    if r.kernel_ids != spec.kernel_closes {
        out.push(format!(
            "ladder: kernel closes {:?}, expected {:?}",
            r.kernel_ids, spec.kernel_closes
        ));
    }
    if r.r_ids != spec.r_holds {
        out.push(format!(
            "ladder: R reads revived {:?}, expected {:?}",
            r.r_ids, spec.r_holds
        ));
    }
    if r.carried != spec.carried_r_reads {
        out.push(format!(
            "ladder: {} kernel closes rest on a carried isMeta-excluded R reading, expected {}",
            r.carried, spec.carried_r_reads
        ));
    }
    out
}

/// A ladder that could pass without checking anything.
pub(super) fn refuse_vacuous(id: &str, spec: &LadderSpec) {
    assert!(!spec.sessions.is_empty(), "{id}: a ladder of no session");
    assert!(
        !spec.r_holds.is_empty(),
        "{id}: a ladder whose R holds nothing checks nothing of R"
    );
    assert!(
        spec.expect.kernel <= spec.expect.kernel_conditions
            && spec.expect.kernel_conditions <= spec.sessions.len(),
        "{id}: R can only hold more sessions, never close more"
    );
    for s in &spec.sessions {
        let sid = &s.id;
        assert!(
            matches!(s.r_read.as_str(), "reread" | "cl14_ismeta_excluded"),
            "{id}/{sid}: r_read {}",
            s.r_read
        );
        assert!(
            matches!(s.coord_row.as_str(), "active" | "closed"),
            "{id}/{sid}: coord_row {}",
            s.coord_row
        );
        // A deleted cwd is exactly the rows whose probe failed: the kernel's
        // custody reads them Unknown, never from their (absent) trees.
        assert_eq!(
            s.cwd == "deleted",
            s.cwd_probe_failed,
            "{id}/{sid}: cwd {} vs cwd_probe_failed",
            s.cwd
        );
        assert!(
            matches!(s.cwd.as_str(), "worktree" | "root" | "deleted"),
            "{id}/{sid}: cwd {}",
            s.cwd
        );
    }
}

/// Recompute T15's rungs and print them (for re-pinning after a reviewed kernel
/// change): `cargo test -p session-lifecycle print_cl14_ladder -- --ignored --nocapture`.
#[test]
#[ignore = "a re-pinning aid, not a check: prints the rungs the kernel computes today"]
fn print_cl14_ladder() {
    let f = super::parse(
        "T15-cl14-ladder",
        include_str!("../../fixtures/conformance/T15-cl14-ladder.json"),
    );
    let spec = f.ladder.expect("T15 carries a ladder");
    let r = rungs(&spec);
    println!("{:?}", r.counts);
    println!("kernel_closes {:?}", r.kernel_ids);
    println!("carried {}", r.carried);
    println!("r_holds {:?}", r.r_ids);
    for m in crate::mutation::ALL {
        let c = crate::mutation::with(&[*m], || rungs(&spec).counts);
        if c != r.counts {
            println!("mutation {m:?} -> {c:?}");
        }
    }
    for s in &spec.sessions {
        let st = state(s, true);
        let d = crate::decide::decide(&st, &[], &dials(), X, NOW);
        let g = crate::guard::evaluate(&st, &[], &dials(), X, NOW);
        let st0 = state(s, false);
        let g0 = crate::guard::evaluate(&st0, &[], &dials(), X, NOW);
        println!(
            "{} {:?} first_not_true={:?} | r_off: {:?}",
            s.id,
            d.rule,
            g.first_not_true().map(|g| (&g.id, &g.note, &g.value)),
            g0.guards
                .iter()
                .filter(|g| !g.value.is_true())
                .map(|g| (&g.id, &g.value))
                .collect::<Vec<_>>()
        );
    }
}
