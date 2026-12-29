//! Approach-D Conductor/Engine — Phase 3 stateless reconciler.
//!
//! The **conductor** is the extended loop engine that drives a run's subtask
//! DAG to completion. It is a Rust BACKGROUND TASK, not a session (refinement
//! R1): it holds NO task state in memory between ticks — every tick re-derives
//! readiness, in-flight set, and exit condition from the durable ledger
//! (`orchestration.subtasks`) via [`PgDb::list_subtasks`]. A kill+restart of
//! the runner therefore resumes mid-run with no lost or duplicated dispatch
//! (contract §6 RESUME / statelessness).
//!
//! ## Tick (contract §3)
//!
//! 1. **observe** — `list_subtasks(run_id)` loads ALL persisted rows.
//! 2. **determine_execution_order** — Kahn topo-sort over the persisted DAG
//!    (reuses [`crate::orchestration_loop::subtask_executor`]'s algorithm,
//!    adapted to the ledger [`Subtask`] shape) so dispatch respects deps and a
//!    cycle is surfaced rather than silently stalling.
//! 3. **dispatch** — every `Submitted` subtask whose `depends_on` are ALL
//!    `Completed` (for a drift verify: its last re-verify, [`dependency`]), up
//!    to a concurrency cap (run config), is handed to
//!    [`crate::orchestration_loop::ai_session_executor::dispatch_subtask`].
//! 4. **reconcile** — poll each in-flight worker's FSM signal (Phase-2
//!    `worker_terminal_state`); flip `Working → Completed` ONLY when the §5
//!    guard [`can_complete`] holds (`ReadyIdle` AND `artifact.is_some()`), or
//!    when a `Gone` worker's report already landed (a restart between the
//!    report and the idle signal); flip `Working → Failed` on
//!    `Errored`/`Gone`-past-budget/stall-past-budget.
//! 5. **post-Ready-without-artifact recovery** — a worker that is `ReadyIdle`
//!    but has no artifact after a per-subtask timeout is re-prompted ONCE (the
//!    only place a live session is re-prompted); still no artifact after a
//!    second timeout → `Failed`.
//! 6. **harvest** — [`harvest_elaboration`] is LIVE: a Completed elaborator's
//!    `next_subtasks` are spliced into the ledger as `produced_by` children
//!    (idempotently) BEFORE the elaborator flips to `Completed`, and again as a
//!    resume safety net for one that completed in a prior process.
//! 7. **stall / exit** — exit when all subtasks are terminal AND no
//!    `emits_subtasks` row is un-harvested; stall via [`StallWatch`] over a
//!    fingerprint that EXCLUDES everything legitimately waiting — a dependency
//!    that can still be satisfied, an elaboration, a gate coord holds open, a
//!    concurrency slot, and a `Working` worker (contract §3.5) — but INCLUDES a
//!    row the runner has no coord ANSWER about (`gate_status =
//!    coord_unreachable` / `coord_error`; a DriftVerdict verify only while coord
//!    cannot be reached), a row whose dependency can never be
//!    satisfied, a dispatch this tick decided and did not land, and any side
//!    effect that was attempted and failed. The watch measures each stuck ROW
//!    separately, so one healthy row cannot hide a stuck one. The `Working`
//!    worker is bounded NOT by the §5 recovery deadlines (they fire from
//!    `ReadyIdle`/`Gone` only) but by its own silence deadline,
//!    [`OrchestrationRunConfig::working_silence_secs`] — which every emitted
//!    line RESETS, so it bounds a worker that goes QUIET rather than every
//!    `Working` worker, and a wedged-but-chatty CLI has no bound at all short
//!    of `stop_orchestration_run` (see [`tick_exit`]). **Every exit
//!    the reconciler TAKES is written to `orchestration.runs`** — `complete`,
//!    `failed` (fatal / DAG cycle) or `stalled`, with `status_reason` — via
//!    [`finish_run`], so the durable row never reads `running` for a run whose
//!    reconciler has returned. The in-memory [`LoopPhase`] mirrors it for the
//!    live status strip only.
//!
//!    That guarantee covers IN-PROCESS exits only. A runner killed or crashed
//!    mid-run takes the reconciler with it and leaves its row reading
//!    `running`. The next boot of the SAME instance picks it up:
//!    [`crate::orchestration_loop::loop_engine::resume_owned_runs`] settles the
//!    workers that died with the old process and relaunches the reconciler.
//!    Until then — and for good, for a row with no `owner_instance` or one
//!    owned by an instance that never boots again — `running` means "running,
//!    or last seen running by a process that is gone".
//!
//! ## Testability
//!
//! The tick's DECISIONS are computed by pure functions over `&[Subtask]` plus
//! an injected [`SignalSource`] — see [`compute_tick`]. The live background
//! task ([`run_orchestration`]) wires the real DB, the real
//! [`AiSessionDispatcher`], and the real [`worker_terminal_state`] signal; the
//! unit tests inject a fake dispatcher + a scripted signal and assert on the
//! [`TickPlan`] WITHOUT spawning any worker. This is the factoring the spec's
//! §5 ("factor the tick logic so readiness/guard/resume decisions are
//! unit-testable WITHOUT live spawns") requires.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::ai_session_executor::{self, can_complete, WorkerSignal};
use super::coord_gate::{
    classify_drift_verify, classify_gate, drift_subspace_tool, named_drift_subspace,
    CoordGateClient, CoordGateError, DriftClass, GatePredicateSpec, GateStatus,
    DEFAULT_DRIFT_SUBSPACE, GATE_STATUS_COORD_BLOCKS, GATE_STATUS_COORD_ERROR,
    GATE_STATUS_COORD_UNREACHABLE, MAX_DRIFT_READING_AGE_SECS,
};
use super::ledger::{Subtask, SubtaskState};
use super::loop_engine::SharedLoopState;
use super::org_chart::OrgChartSeed;
use super::types::*;
use crate::database::pg::PgDb;

// ============================================================================
// Run config (runner-local runtime knobs — never crosses the wire)
// ============================================================================

/// Runtime knobs for a conductor run. Runner-local (not a wire DTO); sensible
/// conservative defaults so a bare `/orchestrate` works without tuning.
///
/// Serialized into `orchestration.runs.config` at create so the boot sweep
/// relaunches a run at the knobs it was started with. `#[serde(default)]`
/// fills any field a stored config lacks (a knob added after the row was
/// written) from [`Default`] rather than refusing the row.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct OrchestrationRunConfig {
    /// Seconds between reconciler ticks.
    pub tick_interval_secs: u64,
    /// Maximum number of workers dispatched-and-not-terminal at once.
    pub concurrency_cap: usize,
    /// Seconds a `ReadyIdle`-without-artifact worker is tolerated before the
    /// reconciler re-prompts it once (the §step-5 recovery first deadline).
    pub report_timeout_secs: i64,
    /// Seconds after the re-prompt before a still-artifact-less worker is
    /// failed (the §step-5 recovery second deadline).
    pub report_reprompt_grace_secs: i64,
    /// Seconds a `Gone` worker (vanished from the SessionManager) is tolerated
    /// before being failed — covers a transient restart window.
    pub gone_grace_secs: i64,
    /// Seconds a worker may stay `Working` with NO observed activity — no FSM
    /// edge and no new CLI output line — before the reconciler fails it.
    ///
    /// This is the only bound on a worker wedged mid-turn **that goes quiet**,
    /// and there is no bound at all on one that wedges while still emitting —
    /// see the closing paragraph. Every §5 recovery
    /// deadline above fires from `ReadyIdle` or `Gone`; a CLI that hangs inside
    /// a turn stays `Processing` forever, which
    /// [`ai_session_executor::signal_from_state`] maps to [`WorkerSignal::Working`],
    /// and nothing in `claude_session` times a `Processing` session out. Such a
    /// worker holds a concurrency slot for the life of the run, and once the cap
    /// is saturated every other ready row is excluded from the stall fingerprint
    /// as "waiting on a slot" — so the whole run goes invisible and ticks at
    /// `running` indefinitely.
    ///
    /// It is deliberately NOT a stall-fingerprint entry: a fingerprinted
    /// `Working` row false-positives on a normal long turn inside the 300 s
    /// stall window (that was the regression the `Working` exclusion closed).
    /// It is a per-worker deadline on SILENCE instead, reset by any observed
    /// output, so a busy long turn never trips it.
    ///
    /// **That reset is a limit as well as a margin, and it is the gap this
    /// field does not close.** Because any line resets the clock, a CLI that is
    /// wedged but still TALKING — a retry loop, a progress spinner, a provider
    /// streaming an error over and over — resets its own deadline forever and is
    /// bounded by nothing: not this field, not the §5 deadlines, not the stall
    /// detector (a `Working` row is excluded from the fingerprint), and not
    /// `claude_session`. The only way out is `stop_orchestration_run`. Holding
    /// the run open is the deliberate choice — a stall exit is terminal and
    /// orphans every session the run spawned — but it is a choice, not a bound,
    /// and `a_worker_that_keeps_working_is_never_written_stalled` pins the
    /// behaviour: 5000 s of emitting ticks past this deadline, no stall.
    pub working_silence_secs: i64,
    /// Seconds a SINGLE stuck row must stay continuously stuck before the run is
    /// written `stalled` ([`StallWatch`]).
    ///
    /// This is wall clock, not a tick count, and it is deliberately LONGER than
    /// every §5 recovery deadline above: those deadlines are the mechanism that
    /// bounds a live-but-quiet worker, so a stall guillotine shorter than them
    /// does not detect anything they would not have handled — it just declares
    /// the run dead first. (It used to be five identical ticks: 25 s against
    /// a 90 s report timeout, i.e. the two mechanisms contradicting each other.)
    ///
    /// Only time in which the row was stuck for a reason of its own counts. What it
    /// waited for coord or for a slot before has the two windows below.
    ///
    /// The same number bounds how long coord may refuse every read of a
    /// DriftVerdict verify ([`ReadyIdleTimers::verdict_overdue`]).
    pub stall_after_secs: i64,
    /// Seconds a row whose ONLY stuck reason is a coord block (`C:` — the
    /// runner has no coord ANSWER about it) must stay continuously stuck before
    /// it alone may write the run `stalled`.
    ///
    /// It is deliberately much longer than [`Self::stall_after_secs`], because
    /// the two measure different things. `stall_after_secs` is sized against a
    /// WORKER's report deadline — it times a row this runner owns end to end.
    /// Coord reachability is not a property of the row at all: it is a
    /// runner-wide condition (a coord deploy, an LB returning 5xx, a device-JWT
    /// expiry inside the re-mint gap) that every blocked row observes at once
    /// and that no row can influence. Timing it on a row-sized clock meant an
    /// ordinary few minutes of coord unreachability ended a run whose workers
    /// were all healthy.
    ///
    /// The number matches [`Self::working_silence_secs`], which is already this
    /// config's declared budget for "a thing we depend on has stopped
    /// answering"; a coord outage longer than a worker is allowed to be silent
    /// is an outage, not a blip. See also the in-flight guard in [`tick_exit`],
    /// which is the other half of the fix: this window bounds a coord block that
    /// is the ONLY thing left in the run, and the guard stops one ending a run
    /// with live workers in it before the window is even reached.
    ///
    /// The same number bounds how long a DriftVerdict verify waits for a verdict
    /// from a coord that DOES answer, and there it fails the row, not the run
    /// ([`ReadyIdleTimers::verdict_overdue`]).
    pub coord_block_stall_after_secs: i64,
    /// Seconds a row whose ONLY stuck reason is a TRANSIENT dispatch refusal
    /// (`T:` — the fleet's fan-out bound was full, or coord has drained this
    /// device) must stay continuously stuck before it alone may write the run
    /// `stalled`.
    ///
    /// The third window, and it exists for the same reason the coord one does.
    /// A transient refusal used to be EXCLUDED outright — [`tick_exit`] dropped
    /// the row's fingerprint key — on the reading that a row waiting for a slot
    /// is waiting, not stuck. That reading is right for as long as the
    /// condition clears, and there is nothing that makes it clear: a transient
    /// condition that never lifts left the run unbounded, invisible to the only
    /// mechanism that could end it (measured 2026-09-26, run `68809b35`: 123
    /// ticks of re-decided dispatch, no stall, no failure, no terminal state).
    /// So the arm gets a WINDOW rather than an exemption, exactly like the two
    /// arms beside it.
    ///
    /// The number matches [`Self::coord_block_stall_after_secs`] and
    /// [`Self::working_silence_secs`], not the row-sized
    /// [`Self::stall_after_secs`], and for the coord window's argument: a
    /// fleet-wide fan-out bound held by peers is an ordinary condition on a busy
    /// box that no row can influence, so the window is sized well above normal
    /// contention. Erring long delays a stall verdict; erring short ends healthy
    /// runs, which is the worse of the two.
    ///
    /// See also the in-flight guard in [`tick_exit`], which holds on a `T:` row
    /// exactly as it holds on a `C:` one: a stall exit RETURNS from the
    /// reconciler, so ending a run with live workers orphans their sessions.
    /// That, and not "their finishing frees the bound" — the bound is
    /// fleet-wide and peers can hold it indefinitely
    /// ([`TickPlan::in_flight_workers`] states the residual).
    pub transient_stall_after_secs: i64,
    /// The agent registry's declared `parallel_fanout` bound, refreshed from
    /// coord once per tick by the live loop (see
    /// [`crate::agent_authorization::current_fanout_bound`]).
    ///
    /// `None` = not resolved yet (the very first tick, or a caller — every
    /// test — that does not consult the registry), in which case only
    /// `concurrency_cap` applies. This is a runner-local cache of a coord
    /// value, deliberately re-read each tick rather than carried, so a user
    /// changing the bound in the web settings page takes effect within about a
    /// registry TTL without restarting the run.
    ///
    /// Never persisted (`#[serde(skip)]`): it is a per-tick cache of a coord
    /// value, and a relaunch re-reads it like the first tick of any run.
    #[serde(skip)]
    pub fanout_bound: Option<u32>,
}

impl Default for OrchestrationRunConfig {
    fn default() -> Self {
        Self {
            tick_interval_secs: 5,
            // Conservative default per spec §3.3 ("default conservative, e.g.
            // 3 in-flight").
            concurrency_cap: 3,
            report_timeout_secs: 90,
            report_reprompt_grace_secs: 90,
            gone_grace_secs: 60,
            // > report_timeout_secs + report_reprompt_grace_secs (180), so the
            // §5 recovery path always gets to run to its own conclusion first.
            stall_after_secs: 300,
            // 30 minutes of TOTAL silence — no FSM edge, no CLI output line.
            // Sized against the longest legitimately quiet thing a worker here
            // does: a single tool call that emits nothing until it returns (a
            // full `cargo test` on this repo, serialized behind `cargo-guard`'s
            // cross-session build lock, is the worst case). It is 20x
            // `report_timeout_secs` and 6x `stall_after_secs`, so it can never
            // pre-empt the §5 recovery path or the stall detector; it exists
            // only to put an upper bound on a worker that goes silent and will
            // never report. One that wedges while still emitting resets this
            // clock on every line and is bounded by nothing — see the field doc.
            working_silence_secs: 1800,
            // 30 minutes of coord being unable to answer about a row. Same
            // budget as `working_silence_secs` and for the same reason: below
            // it, an outage is indistinguishable from a blip this fleet sees
            // routinely.
            coord_block_stall_after_secs: 1800,
            // 30 minutes of a dispatch being refused transiently. Same budget
            // as the coord window and for the same reason: below it, a busy
            // fleet is indistinguishable from a bound that will never free.
            transient_stall_after_secs: 1800,
            fanout_bound: None,
        }
    }
}

impl OrchestrationRunConfig {
    /// How many workers may be dispatched-and-not-terminal at once, honouring
    /// BOTH the run's own conservative cap and the agent registry's declared
    /// `parallel_fanout` bound.
    ///
    /// The registry bound is a policy ceiling (served clause
    /// `agent-spawn-authorization`: "Parallel fan-out: bound declared up front
    /// (registry default 15)"), so it can only ever LOWER the effective cap —
    /// it never raises a run above the cap the caller asked for. When the
    /// ceiling bites, the surplus ready subtasks simply stay queued and land on
    /// later ticks: that is the clause's degrade to sequential, expressed where
    /// it is observable, and it can never fail a task.
    ///
    /// Floored at 1 so a hostile or fat-fingered `0` degrades to sequential
    /// rather than wedging the run — the same clamp
    /// [`crate::agent_authorization::current_fanout_bound`] applies.
    pub fn effective_concurrency_cap(&self) -> usize {
        match self.fanout_bound {
            Some(b) => self.concurrency_cap.min(b.max(1) as usize).max(1),
            None => self.concurrency_cap,
        }
    }
}

// ============================================================================
// Pure DAG / readiness derivation over the durable rows
// ============================================================================

/// `true` when the subtask is in a terminal lifecycle state (no further
/// reconciler action). `InputRequired` is NOT terminal (reserved A2A state).
pub fn is_terminal(state: SubtaskState) -> bool {
    matches!(
        state,
        SubtaskState::Completed | SubtaskState::Failed | SubtaskState::Canceled
    )
}

/// `true` when every subtask is terminal.
pub fn all_terminal(subtasks: &[Subtask]) -> bool {
    subtasks.iter().all(|s| is_terminal(s.state))
}

// ============================================================================
// Phase 6 — gate-blocked predicates (read the durable gate_id/gate_status cols)
// ============================================================================

/// `true` when a row that has not started waits for a gate: its `expected_output` names one.
/// The row's text decides, and not what stands in its gate columns. An older build of the
/// runner can have left a gate, or the mark of a failed call, on a row that is plain work
/// for this one.
fn waits_for_gate(subtask: &Subtask) -> bool {
    subtask.state == SubtaskState::Submitted
        && classify_gate(&subtask.expected_output, subtask.repo.as_deref()).is_some()
}

/// `true` when this subtask is **blocked-on-gate**: it is `Submitted`, carries a
/// registered `gate_id`, and the gate has NOT cleared (`gate_status` is anything
/// other than `cleared`/`failed`). Such a row is NOT dispatchable this tick — the
/// gate's external condition (CI green / PR merged / deploy healthy) is not yet
/// met. This is the contract's "a `Submitted` variant annotation": no new
/// `SubtaskState`, the block lives in the gate columns.
///
/// A `failed` gate is NOT "blocked" here — the reconciler fails the subtask
/// instead (see [`compute_tick`]); a `cleared` gate is also not blocked — the
/// subtask becomes dispatchable.
pub fn gate_blocked(subtask: &Subtask) -> bool {
    waits_for_gate(subtask)
        && subtask.gate_id.is_some()
        && !matches!(
            subtask.gate_status.as_deref(),
            Some("cleared") | Some("failed")
        )
}

/// `true` when a `Submitted`+deps-satisfied subtask carries a registered gate
/// whose status says the gate FAILED — the subtask must be failed (its external
/// pre-condition can never be met).
pub fn gate_failed(subtask: &Subtask) -> bool {
    waits_for_gate(subtask)
        && subtask.gate_id.is_some()
        && subtask.gate_status.as_deref() == Some("failed")
}

/// `true` when a `Submitted` subtask still needs a gate registered: its
/// `expected_output` classifies to an observable external condition but it has no
/// `gate_id` yet. The reconciler registers the gate (holding dispatch) this tick.
pub fn needs_gate_registration(subtask: &Subtask) -> bool {
    waits_for_gate(subtask) && subtask.gate_id.is_none()
}

/// The typed coord block on this row, if any: the `gate_status` token
/// `apply_tick` wrote because a register / poll / drift-verdict call did not
/// produce an answer — [`GATE_STATUS_COORD_UNREACHABLE`] (the runner could not
/// ask: no credential, dead transport, a 401/5xx) or [`GATE_STATUS_COORD_ERROR`]
/// (coord answered, and refused the call or gave no verdict).
///
/// It is deliberately NOT restricted to `Submitted`: a DriftVerdict verify
/// subtask is `Working` while its verdict read keeps failing, and that row needs
/// the same treatment — it is retried, and while coord cannot be reached it has
/// no bound of its own. On a row that asks coord for nothing the token is an older
/// build's ([`waits_for_gate`]) and no block.
pub fn coord_block(subtask: &Subtask) -> Option<&str> {
    let status = subtask.gate_status.as_deref()?;
    let asks_coord =
        waits_for_gate(subtask) || (is_drift_verify(subtask) && subtask.artifact.is_some());
    (asks_coord && GATE_STATUS_COORD_BLOCKS.contains(&status)).then_some(status)
}

/// `true` when a subtask is **blocked on coord** — [`coord_block`] is set.
///
/// Such a row is still re-tried (it stays in `to_register_gate` / `to_poll_gate`,
/// and in `to_verify_drift` unless coord has just answered), but unlike a gate
/// coord is genuinely holding open it is NOT "legitimately waiting": it is
/// INCLUDED in the stall fingerprint and its retry does NOT count as progress, so
/// a run wedged on an unpaired runner — or on a coord that keeps refusing the call
/// — surfaces as `stalled` instead of ticking forever. A drift verify that coord
/// answers is left out of the fingerprint: it fails by itself
/// ([`ReadyIdleTimers::verdict_overdue`]).
pub fn blocked_on_coord(subtask: &Subtask) -> bool {
    coord_block(subtask).is_some()
}

/// `true` when a subtask is a DriftVerdict **verify** subtask (its
/// `expected_output` matches the drift-verify pattern). The reconciler reads the
/// Digital-Twin verdict at this subtask's completion rather than completing it
/// blindly.
pub fn is_drift_verify(subtask: &Subtask) -> bool {
    classify_drift_verify(&subtask.expected_output)
}

/// The `CompletionReport.artifacts` key under which a verify subtask's read
/// `DriftVerdict` is stored (`artifact.artifacts["drift_verdict"]`, contract §4).
pub const DRIFT_VERDICT_ARTIFACT_KEY: &str = "drift_verdict";

/// How many remediation rounds one drift gets. Each round is a remediation and a
/// re-verify, two workers; without a bound, a drift no worker can end (one that
/// waits for a deploy, or that is not the run's to fix) started them for as long
/// as the run lived. The verify after the last round fails with the class it
/// still read.
pub const MAX_DRIFT_REMEDIATION_ROUNDS: usize = 3;

/// The remediation rounds behind this verify, at most
/// [`MAX_DRIFT_REMEDIATION_ROUNDS`]: the verifies up the chain whose drift it reads
/// again. One that only planned it is no round.
fn drift_remediation_rounds(verify: &Subtask, by_id: &HashMap<&str, &Subtask>) -> usize {
    let repeated = |st: &&Subtask| {
        let producer = *by_id.get(st.produced_by.as_deref()?)?;
        let again = reverify_of(producer, by_id)?;
        (again.task_id == st.task_id).then_some(producer)
    };
    std::iter::successors(repeated(&verify), repeated)
        .take(MAX_DRIFT_REMEDIATION_ROUNDS)
        .count()
}

/// What the remediation of a verify is named after it.
const REMEDIATION_PREFIX: &str = "remediate-";

fn reverify_id(verify_id: &str) -> String {
    format!("reverify-{verify_id}")
}

/// The re-verify that reads this verify's drift again, once it is in the ledger
/// ([`splice_drift_remediation`]). A worker that plans rows can choose the same
/// name for one of them, so name and producer are not enough: both are verifies.
fn reverify_of<'a>(verify: &Subtask, by_id: &HashMap<&str, &'a Subtask>) -> Option<&'a Subtask> {
    let row = *by_id.get(reverify_id(&verify.task_id).as_str())?;
    let reads_again = is_drift_verify(verify)
        && is_drift_verify(row)
        && row.produced_by.as_ref() == Some(&verify.task_id);
    reads_again.then_some(row)
}

/// Whether `row` waits for the row `other`, directly or through others.
fn waits_for(row: &Subtask, other: &str, by_id: &HashMap<&str, &Subtask>) -> bool {
    let mut open = vec![row];
    let mut seen = HashSet::new();
    while let Some(row) = open.pop() {
        for dep in &row.depends_on {
            if dep == other {
                return true;
            }
            if seen.insert(dep.as_str()) {
                open.extend(by_id.get(dep.as_str()));
            }
        }
    }
    false
}

/// The row that has to be `Completed` for `subtask`'s dependency `dep`: the one it
/// names, or for a verify its last re-verify.
///
/// A verify that saw drift completes, because its remediation waits for it, and
/// only its re-verify can say that the drift is gone. A re-verify that itself waits
/// for `subtask` cannot be waited for in turn, nor can a later one: then it is the
/// row before that one. So the rows of a round, and whatever comes before them, wait
/// for the verify that the round is about.
fn dependency<'a>(
    subtask: &Subtask,
    dep: &str,
    by_id: &HashMap<&str, &'a Subtask>,
) -> Option<&'a Subtask> {
    let mut row = *by_id.get(dep)?;
    // A remediation takes each row as it names it. A plan can have rows of its own
    // with such names, and two of them, each behind both verifies, would wait for
    // each other: `waits_for` sees only what the rows declare. Once the re-verify is
    // there, the name alone decides, so such a row can start while the drift that another
    // verify saw is still open, even where no two rows would wait for each other.
    let verify = subtask.task_id.strip_prefix(REMEDIATION_PREFIX);
    if verify
        .and_then(|v| reverify_of(by_id.get(v)?, by_id))
        .is_some()
    {
        return Some(row);
    }
    while let Some(again) = reverify_of(row, by_id) {
        if again.task_id == subtask.task_id || waits_for(again, &subtask.task_id, by_id) {
            break;
        }
        row = again;
    }
    Some(row)
}

/// `true` when a verify subtask already has its DriftVerdict recorded at
/// `artifact.artifacts["drift_verdict"]` — so the reconciler does not re-read it
/// (idempotent / resume: a recorded no-drift verdict lets the normal completion
/// path take over; a recorded drift verdict means the remediation was already
/// spliced).
pub fn drift_verdict_recorded(subtask: &Subtask) -> bool {
    subtask
        .artifact
        .as_ref()
        .map(|a| a.artifacts.contains_key(DRIFT_VERDICT_ARTIFACT_KEY))
        .unwrap_or(false)
}

/// Topological order (by `task_id`) over the persisted DAG using the same
/// Kahn algorithm as [`crate::orchestration_loop::subtask_executor`], adapted
/// to the ledger [`Subtask`] shape. Returns `Err` on a dependency cycle.
///
/// Unknown `depends_on` ids (a dep that names no row in this run) are ignored
/// for ordering — they are treated as "not satisfiable" by [`deps_satisfied`]
/// so a subtask naming a missing dep simply never becomes ready. It is surfaced
/// as a stall rather than a crash by [`stall_fingerprint`]'s `B:` entry, which
/// is what makes that sentence true: the row is excluded from `ready_subtasks`
/// AND from every other fingerprint arm, so without `B:` it was invisible and
/// the run looped at `running` forever with no diagnosis.
pub fn topo_order(subtasks: &[Subtask]) -> Result<Vec<usize>, String> {
    let n = subtasks.len();
    let id_to_index: HashMap<&str, usize> = subtasks
        .iter()
        .enumerate()
        .map(|(i, s)| (s.task_id.as_str(), i))
        .collect();

    let mut in_degree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (i, subtask) in subtasks.iter().enumerate() {
        for dep_id in &subtask.depends_on {
            if let Some(&dep_idx) = id_to_index.get(dep_id.as_str()) {
                dependents[dep_idx].push(i);
                in_degree[i] += 1;
            }
        }
    }

    let mut queue: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();
    let mut order = Vec::with_capacity(n);

    while let Some(idx) = queue.pop() {
        order.push(idx);
        for &dependent in &dependents[idx] {
            in_degree[dependent] -= 1;
            if in_degree[dependent] == 0 {
                queue.push(dependent);
            }
        }
    }

    if order.len() != n {
        return Err("Circular dependency detected in subtask DAG".to_string());
    }
    Ok(order)
}

/// `true` when ALL of `subtask`'s declared dependencies resolve ([`dependency`])
/// to a `Completed` row in this run. A dep naming no row, or a dep in any
/// non-`Completed` state, makes this `false` (the subtask is not yet ready).
pub fn deps_satisfied(subtask: &Subtask, by_id: &HashMap<&str, &Subtask>) -> bool {
    subtask.depends_on.iter().all(|dep| {
        dependency(subtask, dep, by_id)
            .map(|d| d.state == SubtaskState::Completed)
            .unwrap_or(false)
    })
}

/// Subtasks that may be dispatched THIS tick (state `Submitted`, all deps
/// `Completed`), in topo order. Does NOT apply the concurrency cap — that is
/// applied in [`compute_tick`] using the live in-flight count.
///
/// Phase 6: a subtask that is **blocked-on-gate** ([`gate_blocked`]) or still
/// **needs a gate registered** ([`needs_gate_registration`]) is NOT dispatchable
/// — its observable external pre-condition is unmet (or its gate isn't yet
/// registered/polled). A subtask whose gate has CLEARED falls through here as
/// dispatchable (it's `Submitted`, deps satisfied, and no longer gate-blocked).
pub fn ready_subtasks<'a>(subtasks: &'a [Subtask], order: &[usize]) -> Vec<&'a Subtask> {
    let by_id: HashMap<&str, &Subtask> = subtasks.iter().map(|s| (s.task_id.as_str(), s)).collect();
    order
        .iter()
        .map(|&i| &subtasks[i])
        .filter(|s| {
            s.state == SubtaskState::Submitted
                && deps_satisfied(s, &by_id)
                && !gate_blocked(s)
                && !gate_failed(s)
                && !needs_gate_registration(s)
        })
        .collect()
}

/// Subtasks (deps satisfied) that need a gate registered this tick — the
/// reconciler registers a coord gate for each, then holds it blocked. In topo
/// order so a deterministic, dependency-respecting registration order.
pub fn subtasks_needing_gate<'a>(subtasks: &'a [Subtask], order: &[usize]) -> Vec<&'a Subtask> {
    let by_id: HashMap<&str, &Subtask> = subtasks.iter().map(|s| (s.task_id.as_str(), s)).collect();
    order
        .iter()
        .map(|&i| &subtasks[i])
        .filter(|s| deps_satisfied(s, &by_id) && needs_gate_registration(s))
        .collect()
}

/// Subtasks (deps satisfied) that are blocked on an OPEN gate — the reconciler
/// re-polls each this tick (resume / re-attach path). In topo order.
pub fn gate_blocked_subtasks<'a>(subtasks: &'a [Subtask], order: &[usize]) -> Vec<&'a Subtask> {
    let by_id: HashMap<&str, &Subtask> = subtasks.iter().map(|s| (s.task_id.as_str(), s)).collect();
    order
        .iter()
        .map(|&i| &subtasks[i])
        .filter(|s| deps_satisfied(s, &by_id) && gate_blocked(s))
        .collect()
}

/// Subtasks (deps satisfied) whose gate FAILED — the reconciler fails each this
/// tick. (`gate_blocked` excludes failed gates, so they get their own collector.)
/// In topo order.
pub fn gate_failed_subtasks<'a>(subtasks: &'a [Subtask], order: &[usize]) -> Vec<&'a Subtask> {
    let by_id: HashMap<&str, &Subtask> = subtasks.iter().map(|s| (s.task_id.as_str(), s)).collect();
    order
        .iter()
        .map(|&i| &subtasks[i])
        .filter(|s| deps_satisfied(s, &by_id) && gate_failed(s))
        .collect()
}

/// In-flight subtasks: `Working` with a bound `task_run_id`.
pub fn in_flight(subtasks: &[Subtask]) -> Vec<&Subtask> {
    subtasks
        .iter()
        .filter(|s| s.state == SubtaskState::Working && s.task_run_id.is_some())
        .collect()
}

/// Elaborator rows (`emits_subtasks == true`) that are `Completed` but whose
/// children have NOT yet been spliced in: a Completed elaborator E is
/// un-harvested iff NO subtask in the run carries
/// `produced_by == Some(E.task_id)`. [`harvest_elaboration`] (live — it runs
/// before the elaborator flips to Completed, and again from `apply_tick`'s
/// `to_harvest` safety net) splices the children and so flips this predicate
/// to false. The run is not `done` while any elaborator reads un-harvested
/// (see [`compute_tick`]'s exit guard).
pub fn unharvested_elaborators(subtasks: &[Subtask]) -> Vec<&Subtask> {
    let has_children: HashSet<&str> = subtasks
        .iter()
        .filter_map(|s| s.produced_by.as_deref())
        .collect();
    subtasks
        .iter()
        .filter(|s| {
            s.emits_subtasks
                && s.state == SubtaskState::Completed
                && !has_children.contains(s.task_id.as_str())
        })
        .collect()
}

// ============================================================================
// Signal source (injected — real = SessionManager FSM, test = scripted)
// ============================================================================

/// Reads a worker's current [`WorkerSignal`] by `task_run_id`. The live impl
/// reads the `SessionManager` FSM via the Phase-2
/// [`ai_session_executor::worker_terminal_state`]; tests inject a scripted map.
pub trait SignalSource {
    fn signal(&self, task_run_id: Uuid) -> WorkerSignal;

    /// Epoch seconds of the most recent OUTPUT observed from this worker, or
    /// `None` when the source cannot observe activity for it (no such session,
    /// or a session kind that runs no Claude CLI and therefore has no activity
    /// channel).
    ///
    /// This is the `Working`-silence deadline's reset signal
    /// ([`OrchestrationRunConfig::working_silence_secs`]). It is deliberately
    /// SEPARATE from [`Self::signal`]: the FSM sits at `Processing` for a whole
    /// turn, so the signal alone cannot distinguish a worker that is busy from
    /// one that is wedged — only the output stamp can. `None` makes the deadline
    /// measure from the first tick the row was observed `Working`.
    ///
    /// **`None` is only conservative when it is TRUE.** For a source that
    /// genuinely has no activity channel the fallback base (first-seen-`Working`)
    /// is at or after the worker's real last activity, so the deadline can only
    /// fire LATER than the truth. For a source that HAS activity and simply does
    /// not report it, the same base is EARLIER than the real last activity, so
    /// the deadline fires EARLY and kills a live worker. No such source exists
    /// today — `dispatch_subtask` only ever spawns a `ClaudeSession`, and
    /// [`ManagerSignalSource`] reads its output tracker — which is exactly why
    /// implementing this as `|_| None` is a silent regression rather than a
    /// visible one, and why it must never be one.
    fn last_activity(&self, task_run_id: Uuid) -> Option<i64>;
}

/// Live signal source backed by the in-process `SessionManager`.
pub struct ManagerSignalSource {
    pub session_mgr: Arc<crate::claude_session::manager::SessionManager>,
}

impl SignalSource for ManagerSignalSource {
    fn signal(&self, task_run_id: Uuid) -> WorkerSignal {
        ai_session_executor::worker_terminal_state(&self.session_mgr, task_run_id)
    }

    fn last_activity(&self, task_run_id: Uuid) -> Option<i64> {
        // `ClaudeSession::last_activity_tracker` is the shared `AtomicU64` the
        // session's stdout pump stores `now` into on EVERY line it reads
        // (`claude_session/session.rs`), so it moves whenever the CLI emits
        // anything — tool calls, assistant text, progress — and stands still
        // while the process is wedged. A worker dispatched by
        // `ai_session_executor::dispatch_subtask` is always a `ClaudeSession`,
        // so this resolves for every worker the conductor spawns; a pty
        // `WorkerSession` (no Claude CLI, no tracker) reads `None`.
        self.session_mgr.get(&task_run_id.to_string()).map(|s| {
            s.last_activity_tracker()
                .load(std::sync::atomic::Ordering::Relaxed) as i64
        })
    }
}

// ============================================================================
// Dispatcher (injected — real = spawn a worker, test = record-only)
// ============================================================================

/// Why a dispatch did not produce a live worker — the distinction stall
/// accounting turns on.
///
/// A [`Failed`](Self::Failed) dispatch is one nothing but a change in this run
/// can fix: the worktree could not be acquired, the CLI would not spawn, the
/// `Working` upsert was refused. Re-deciding it produces the same failure
/// forever, so the row is fingerprinted and the run eventually stalls with the
/// reason.
///
/// The other two variants are TRANSIENT — they resolve without anything in this
/// run changing, so [`transient`](Self::transient) reads `true` and `tick_exit`
/// REPLACES the row's fingerprint entries with a single `T:` one, putting it on
/// the long transient window instead of the row-sized default:
///
/// * [`DeferredByDrain`](Self::DeferredByDrain) — coord has drained this device
///   (or its drain state is unknown). Expected for as long as the drain holds,
///   so `apply_tick` announces it at `info!` once per deferral EPISODE — see
///   [`DrainDeferLog`] — rather than warning once per queued subtask every
///   tick.
/// * [`Transient`](Self::Transient) — today, exactly the fleet-wide
///   `parallel_fanout` bound being fully occupied. The served clause the
///   admission implements says a bound breach "must never become a task failure
///   while sequential progress is still possible", and the conductor already
///   treats ready work beyond THIS RUN's own cap as legitimate waiting. Before
///   this type existed the two were one `String` and the fleet-wide arm was
///   counted as stuck — the same condition as the run-wide one, with the
///   opposite verdict, and a busy fan-out gate wrote a healthy run `stalled`
///   after `stall_after_secs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    /// Coord's device drain deferred it (plan
    /// `2026-09-13-drained-runner-never-reaches-idle`). TRANSIENT and expected
    /// for as long as the drain holds: the subtask stays `Submitted` and a later
    /// tick retries, so it is logged quietly rather than as a failure.
    ///
    /// `class` is the STABLE identity of the deferring condition and `message`
    /// is not: two of the three producers of an `Unknown` drain reason embed a
    /// miss counter or a heartbeat age, so the text differs on every tick of
    /// one unchanged deferral ([`crate::coord_drain_state::DrainTracker::miss`],
    /// [`crate::coord_drain_state::effective_state`]). Anything asking "is this
    /// the same deferral as last tick?" must read `class`.
    DeferredByDrain {
        message: String,
        class: crate::coord_drain_state::DeferClass,
    },
    /// A failure that resolves on its own — the row is queued, not stuck. The
    /// subtask stays `Submitted` and a later tick retries once the bound frees.
    Transient(String),
    /// Anything else. The subtask also stays `Submitted` and is retried, but a
    /// retry re-decides it identically, so the row keeps its fingerprint and the
    /// run eventually stalls on it.
    Failed(String),
}

impl DispatchError {
    /// `true` for the two variants that resolve without anything in this run
    /// changing ([`Self::DeferredByDrain`] and [`Self::Transient`]). Such a row
    /// is waiting rather than stuck, so `tick_exit` REPLACES its fingerprint
    /// entries with a single `T:` one — which is what puts it on the long
    /// [`OrchestrationRunConfig::transient_stall_after_secs`] window instead of
    /// the row-sized default.
    ///
    /// It is a window, not an exemption: "waiting, not stuck" holds only while
    /// the condition clears, and nothing guarantees it will. Dropping the row
    /// from the fingerprint outright — which this used to do — left a run whose
    /// transient condition never lifted invisible to the stall detector
    /// forever.
    pub fn transient(&self) -> bool {
        matches!(
            self,
            DispatchError::DeferredByDrain { .. } | DispatchError::Transient(_)
        )
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DispatchError::DeferredByDrain { message: m, .. }
            | DispatchError::Transient(m)
            | DispatchError::Failed(m) => f.write_str(m),
        }
    }
}

impl From<String> for DispatchError {
    fn from(message: String) -> Self {
        DispatchError::Failed(message)
    }
}

/// Dispatches a ready subtask to a worker. The live impl
/// ([`AiSessionDispatcher`]) calls Phase-2
/// [`ai_session_executor::dispatch_subtask`] (spawns the AI-session, persists
/// `task_run_id` + flips to `Working`). Tests inject a fake that records the
/// dispatch and persists the transition itself, so readiness/cap/resume logic
/// is exercised WITHOUT a live spawn.
#[async_trait]
pub trait Dispatcher: Send + Sync {
    async fn dispatch(&self, run_id: Uuid, subtask: &Subtask) -> Result<Uuid, DispatchError>;

    /// Re-prompt an in-flight worker (step-5 recovery). The live impl POSTs to
    /// the runner's `submit-prompt` path; tests record the call.
    async fn reprompt(&self, task_run_id: Uuid, message: &str) -> Result<(), String>;
}

/// Live dispatcher: spawns workers via Phase-2 dispatch and re-prompts via the
/// in-process terminal/session submit path.
pub struct AiSessionDispatcher {
    pub app_handle: tauri::AppHandle,
    pub pg: Arc<PgDb>,
}

#[async_trait]
impl Dispatcher for AiSessionDispatcher {
    async fn dispatch(&self, run_id: Uuid, subtask: &Subtask) -> Result<Uuid, DispatchError> {
        ai_session_executor::dispatch_subtask(&self.app_handle, &self.pg, run_id, subtask).await
    }

    async fn reprompt(&self, task_run_id: Uuid, message: &str) -> Result<(), String> {
        // Workers are interactive ClaudeSessions registered in the
        // SessionManager keyed by task_run_id; re-prompt by submitting a user
        // message on that session (the same funnel `submit_prompt_handler`
        // uses for terminals — here directly on the session). Best-effort.
        use tauri::Manager;
        let mgr = self
            .app_handle
            .try_state::<Arc<crate::claude_session::manager::SessionManager>>()
            .ok_or_else(|| "reprompt: SessionManager not available".to_string())?
            .inner()
            .clone();
        let session = mgr
            .get(&task_run_id.to_string())
            .ok_or_else(|| format!("reprompt: no session for {task_run_id}"))?;
        session
            .send_user_message(message)
            .map(|_| ())
            .map_err(|e| format!("reprompt: send_user_message: {e}"))
    }
}

// ============================================================================
// Tick plan (the pure DECISIONS — tests assert on this)
// ============================================================================

/// One reconciler tick's decisions, derived purely from the durable rows +
/// injected signals. Applying it ([`apply_tick`]) is what produces side
/// effects; computing it ([`compute_tick`]) is pure and unit-testable.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickPlan {
    /// When this tick was decided (epoch s). `apply_tick` times a verify's wait
    /// for a verdict with it ([`ReadyIdleTimers::verdict_overdue`]).
    pub now: i64,
    /// `task_id`s to dispatch this tick (already capped by concurrency).
    pub to_dispatch: Vec<String>,
    /// `task_id`s to flip `Working → Completed` (the §5 guard held).
    pub to_complete: Vec<String>,
    /// `task_id`s to flip to `Failed`: a `Working` row that errored, went
    /// gone-past-budget, silent, or had no artifact past recovery, and a
    /// `Submitted` row whose gate failed or whose dependency failed. Each has
    /// its sentence in [`Self::fail_reasons`]; push through `TickPlan::fail`.
    pub to_fail: Vec<String>,
    /// `(task_id, task_run_id)` of workers to re-prompt once (step-5 recovery).
    pub to_reprompt: Vec<(String, Uuid)>,
    /// Completed elaborators whose harvest hook should fire this tick.
    pub to_harvest: Vec<String>,
    /// Phase 6: `task_id`s whose `expected_output` classifies to an observable
    /// external condition and which have NO gate yet — `apply_tick` registers a
    /// coord gate for each (and persists `gate_id` + `gate_status=open`),
    /// holding the subtask blocked.
    pub to_register_gate: Vec<String>,
    /// Phase 6: `task_id`s with a registered, not-yet-cleared gate — `apply_tick`
    /// re-polls each and persists the new `gate_status` (cleared ⇒ unblocks next
    /// tick; failed ⇒ fails next tick). This is also the restart re-attach path.
    pub to_poll_gate: Vec<String>,
    /// Phase 6: `task_id`s of completed DriftVerdict **verify** subtasks whose
    /// verdict `apply_tick` must read — no-drift ⇒ complete; drift ⇒ splice a
    /// remediation subtask + store the verdict (which completes the verify too,
    /// next tick: its remediation depends on it). One that coord has just answered
    /// without a verdict is not in it ([`ReadyIdleTimers::answered_lately`]).
    pub to_verify_drift: Vec<String>,
    /// `task_id`s the runner has no coord ANSWER about ([`blocked_on_coord`]):
    /// the last register / poll / drift-verdict call either could not be made
    /// (`coord_unreachable`), or coord answered and refused it or gave no
    /// verdict (`coord_error`). They ALSO appear in `to_register_gate` /
    /// `to_poll_gate` / `to_verify_drift` when the call is retried this tick, and
    /// the rows are part of `stall_fingerprint`, so a run wedged on coord stalls
    /// visibly rather than ticking forever (a verify that coord answers is not,
    /// it has a deadline of its own). The retry itself moves nothing; a row that
    /// coord answers is in [`TickOutcome::answered`]. A verify whose worker is back
    /// at work after its report is not in it: coord is asked once that worker is idle.
    pub blocked_on_coord: Vec<String>,
    /// `task_id`s the reconciler failed because the worker went SILENT while
    /// `Working` — no FSM edge and no CLI output for
    /// [`OrchestrationRunConfig::working_silence_secs`]. A subset of
    /// [`Self::to_fail`], carried separately so the log and the tests can name
    /// the reason (the other `to_fail` arms are `Errored` / `Gone` / no-report).
    pub silent_workers: Vec<String>,
    /// `task_id`s failed because a dependency ([`dependency`]: for a verify, its
    /// last re-verify) ended `Failed`/`Canceled`
    /// (plan `2026-09-23-conductor-e2e-phase1-defects`, Phase 3, P1-3) — a
    /// subset of [`Self::to_fail`], transitive within ONE tick, except that a row
    /// behind a verify can come one tick later. Before this a dependent waited out
    /// the whole stall window as a `B:` row and the run ended `stalled`, naming the
    /// symptom rather than the failure.
    pub dependency_failed: Vec<String>,
    /// Why each row in [`Self::to_fail`] is being failed, one sentence each.
    /// `apply_tick` writes it to `orchestration.subtasks.state_reason`, and a
    /// failed run's `status_reason` quotes it.
    pub fail_reasons: BTreeMap<String, String>,
    /// `task_id`s with a LIVE worker this tick is not ending: `Working` with a
    /// bound `task_run_id`, not decided `to_complete`/`to_fail`, and not itself
    /// blocked on coord. This is the run's "something is genuinely happening"
    /// term, and [`tick_exit`] uses it for one job only — refusing to end a run
    /// on a coord block or a transient dispatch refusal alone while healthy
    /// work is in flight (a stall exit RETURNS from the reconciler and orphans
    /// those workers; `finish_run` touches no session).
    ///
    /// The justification is the ORPHANING, and that alone. It used to add that
    /// the transient condition "will in fact lift when these workers finish and
    /// release the fan-out bound", which does not follow: the bound is
    /// FLEET-WIDE, so peers on other runs and other devices can hold it
    /// indefinitely and this run's workers finishing may free nothing. The
    /// residual, stated plainly: while any worker is live, a run queued behind
    /// a bound held entirely by peers is held open past its window, for as long
    /// as those workers last. That is bounded by the workers' own
    /// `working_silence_secs` WHERE IT APPLIES, and by nothing at all for a
    /// worker that wedges while still emitting — the chatty-wedged case this
    /// file names at the `working_silence_secs` field and again in
    /// [`tick_exit`]'s doc, which is precisely where this residual bites. The
    /// transient window keeps accumulating underneath the guard — so the stall
    /// fires on the first tick the run has nothing live, with no extra wait.
    ///
    /// Rows blocked on coord are excluded deliberately: a `Working` verify
    /// subtask whose verdict read keeps failing is BOTH in flight and the stuck
    /// row, and counting it would let a coord block guard itself forever.
    pub in_flight_workers: Vec<String>,
    /// `true` when the run is finished (all terminal + nothing un-harvested).
    pub done: bool,
    /// Set when a hard error (e.g. DAG cycle) should terminate the run.
    pub fatal: Option<String>,
    /// The fingerprint of "stuck-relevant" state for stall detection (excludes
    /// legitimately-blocked/elaborating rows; contract §3.5).
    pub stall_fingerprint: StallFingerprint,
}

impl TickPlan {
    /// Decide to fail `task_id`, recording why.
    fn fail(&mut self, task_id: &str, reason: impl Into<String>) {
        self.to_fail.push(task_id.to_string());
        self.fail_reasons.insert(task_id.to_string(), reason.into());
    }
}

/// What one [`apply_tick`] actually LANDED — the durable outcome, not the
/// [`TickPlan`]'s intent.
///
/// The distinction is the whole point. A plan says what the reconciler decided
/// to do; an outcome says what the ledger now holds. Stall accounting reads the
/// OUTCOME, because every "we tried and it did not work" — a dispatch that
/// threw, a `set_subtask_state` that errored, a harvest that would not parse —
/// leaves the row exactly where it was and is re-decided identically on the
/// next tick. Reading the plan's intent as evidence of life is what let a run
/// re-decide the same failing action forever while `runs.status` read
/// `running`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickOutcome {
    /// `task_id`s whose worker actually spawned (`task_run_id` bound, row
    /// `Working`).
    pub dispatched: Vec<String>,
    /// `task_id`s durably written `Completed`.
    pub completed: Vec<String>,
    /// `task_id`s durably written `Failed`.
    pub failed: Vec<String>,
    /// `<op>:<task_id>` for every side effect that was ATTEMPTED and did not
    /// land: `dispatch`, `complete`, `fail`, `harvest`, `reprompt`,
    /// `gate_persist`, `drift_splice`, `drift_store`. Each becomes an `E:` entry
    /// in the stall fingerprint, because such a row is stuck in exactly the sense
    /// §3.5 means — nothing is waiting on it, the reconciler simply cannot move it
    /// — and it is the one stuck shape that CANNOT be recorded on the row itself:
    /// when the durable write is the thing failing, a typed marker written the
    /// same way fails too.
    ///
    /// The list is exhaustive over `apply_tick`'s side effects on purpose. The
    /// three that were missing each had the same shape: a failure that left the
    /// row exactly where it was, in a lifecycle state nothing else
    /// fingerprints, so the identical decision was re-made every tick forever
    /// with the run reading `running`. A `reprompt` that never lands never arms
    /// the §5 deadline that would fail the row, and pins a concurrency slot; a
    /// `gate_persist` that never lands re-registers a NEW coord gate every tick
    /// (one leaked gate row per tick) or keeps polling a gate coord already
    /// cleared; a `drift_splice`, or the `drift_store` of a verify without drift,
    /// that never lands re-reads the same verdict forever on a row the §5 timers
    /// are diverted around.
    pub apply_failures: Vec<String>,
    /// `task_id`s whose side effect failed TRANSIENTLY — attempted, did not
    /// land, and will land on its own once a condition outside this run clears.
    /// Today that is exactly the two dispatch outcomes
    /// [`DispatchError::transient`] reads `true` for: the fleet's declared
    /// `parallel_fanout` bound being fully occupied
    /// ([`DispatchError::Transient`]), and coord having drained this device
    /// ([`DispatchError::DeferredByDrain`]).
    ///
    /// [`tick_exit`] REPLACES the row's stall-fingerprint entries with a single
    /// `T:<task_id>`: it removes the key first — dropping the `R:` the same
    /// tick pushed for the dispatch it decided — and pushes the `T:` back. The
    /// row therefore stays in the stuck set, carrying ONLY `T:` entries, which
    /// is what [`StallFingerprint::transient_only_keys`] reads to put it on the
    /// long [`OrchestrationRunConfig::transient_stall_after_secs`] window.
    ///
    /// A row waiting for a slot IS waiting rather than stuck, and the window is
    /// how that reading is honoured without being unconditional: the served
    /// clause the admission implements says "a bound breach must never become a
    /// task failure while sequential progress is still possible", and the
    /// conductor already treats ready work beyond THIS RUN's cap as legitimate
    /// waiting. But "sequential progress is still possible" is a claim about
    /// the future, and a transient condition that never clears falsifies it.
    /// Removing the key outright — which this used to do — meant the one row
    /// that was not moving was the one row the detector could never see, and
    /// the run ticked at `running` forever. The generous window forgives
    /// ordinary contention and bounds the rest.
    pub transient_failures: Vec<String>,
    /// `task_id`s that coord answered this tick: a gate it registered or gave the
    /// status of, and a verify it said anything about. The plan was made before the
    /// call, so its fingerprint can still count such a row as blocked on coord, and
    /// [`tick_exit`] takes it out.
    pub answered: Vec<String>,
    /// The verifies that got no verdict this tick and go on waiting for one, whether
    /// coord answered them or not.
    pub no_verdict: Vec<String>,
    /// `true` when the run is finished (mirrors [`TickPlan::done`], which reads
    /// committed rows).
    pub done: bool,
}

impl TickOutcome {
    /// A one-line summary for the tick log. Empty string when nothing landed.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (label, v) in [
            ("dispatched", &self.dispatched),
            ("completed", &self.completed),
            ("failed", &self.failed),
            ("did-not-land", &self.apply_failures),
            ("waiting-for-a-slot", &self.transient_failures),
        ] {
            if !v.is_empty() {
                parts.push(format!("{label}={}", v.join(",")));
            }
        }
        parts.join(" ")
    }
}

/// Per-`task_run_id` timing the live loop tracks across ticks for the §5
/// recovery deadlines. This is the ONLY cross-tick memory the conductor keeps,
/// and it is purely an OPTIMIZATION / debounce for recovery timers — it is NOT
/// task state: it is rebuilt-from-empty on restart and the worst case of
/// losing it is that a recovery timer restarts (the ledger remains the single
/// source of truth for what has been dispatched/completed). Statelessness of
/// the DAG drive itself is preserved.
#[derive(Debug, Clone, Default)]
pub struct ReadyIdleTimers {
    /// First tick we observed this worker `ReadyIdle`-without-artifact (epoch s).
    first_ready_no_artifact_at: HashMap<Uuid, i64>,
    /// Tick we re-prompted this worker (epoch s); `Some` ⇒ already reprompted.
    reprompted_at: HashMap<Uuid, i64>,
    /// First tick we observed this worker `Gone` (epoch s).
    first_gone_at: HashMap<Uuid, i64>,
    /// First tick we observed this worker `Working` (epoch s) — the FALLBACK
    /// base for the silence deadline, used only when the signal source reports
    /// no output stamp for it.
    first_working_at: HashMap<Uuid, i64>,
    /// The verifies coord has answered without a verdict.
    no_verdict: HashMap<Uuid, NoVerdict>,
    /// Each verify coord was asked about: when it last was (epoch s), and how long
    /// before that its worker had reported (seconds).
    reported: HashMap<Uuid, (i64, i64)>,
}

/// How long coord has answered a verify without a verdict
/// ([`ReadyIdleTimers::verdict_overdue`]). Both waits add up the gaps between
/// its answers, each one up to a sixth of its window ([`MIN_GAPS_PER_WINDOW`]).
#[derive(Debug, Clone, Copy)]
struct NoVerdict {
    /// The last such answer (epoch s).
    answered_at: i64,
    /// The gaps between those answers so far, each up to its bound (seconds).
    waited: i64,
    /// The same since the first refusal, as long as coord answers nothing else.
    refused: Option<i64>,
}

/// A window lasts for at least this many gaps between two answers, so one gap
/// uses up a sixth of it at most, however long an outage, a worker busy again or a
/// machine asleep makes it. A shorter gap counts in full, so reads lost in between
/// do not stretch a wait, while answers further apart than that do.
const MIN_GAPS_PER_WINDOW: i64 = 6;

impl NoVerdict {
    /// Whether one of the two waits is over.
    fn over(&self, config: &OrchestrationRunConfig) -> bool {
        self.waited >= config.coord_block_stall_after_secs
            || self
                .refused
                .is_some_and(|secs| secs >= config.stall_after_secs)
    }
}

impl ReadyIdleTimers {
    /// Drop timers for task_run_ids no longer in-flight (housekeeping).
    fn retain_in_flight(&mut self, in_flight_ids: &HashSet<Uuid>) {
        self.first_ready_no_artifact_at
            .retain(|k, _| in_flight_ids.contains(k));
        self.reprompted_at.retain(|k, _| in_flight_ids.contains(k));
        self.first_gone_at.retain(|k, _| in_flight_ids.contains(k));
        self.first_working_at
            .retain(|k, _| in_flight_ids.contains(k));
        self.no_verdict.retain(|k, _| in_flight_ids.contains(k));
        self.reported.retain(|k, _| in_flight_ids.contains(k));
    }

    /// Observe a worker seen `Working` this tick and return how long it has been
    /// SILENT — no FSM edge (any other signal clears the entry via
    /// [`Self::clear_working_silence`]) and no output.
    ///
    /// Measured from the worker's own last-output stamp when the source has one,
    /// because that is the truth about when it last did anything; a worker that
    /// emits resets its own stretch with no bookkeeping at all. Only a source
    /// that cannot observe activity falls back to "since we first saw it
    /// `Working`" — conservative for a source that really has no activity
    /// channel, and EARLY (see [`SignalSource::last_activity`]) for one that has
    /// activity it does not report.
    fn observe_working_silence(
        &mut self,
        task_run_id: Uuid,
        last_activity: Option<i64>,
        now: i64,
    ) -> i64 {
        let first_working = *self.first_working_at.entry(task_run_id).or_insert(now);
        let base = last_activity.unwrap_or(first_working);
        (now - base).max(0)
    }

    /// Observe that coord is asked about a verify, and return how long ago the
    /// verify's worker reported (seconds). `written`, the row's last write, stands for
    /// the report at the first ask only, because the reconciler writes to the row as
    /// well. After that the gaps between the asks add up, each one up to a bound
    /// ([`MIN_GAPS_PER_WINDOW`]), so a clock that is set changes little about it.
    fn since_report(
        &mut self,
        task_run_id: Uuid,
        written: i64,
        now: i64,
        config: &OrchestrationRunConfig,
    ) -> i64 {
        let (asked_at, ago) = self
            .reported
            .entry(task_run_id)
            .or_insert((now, (now - written).max(0)));
        *ago += (now - *asked_at).clamp(0, config.stall_after_secs / MIN_GAPS_PER_WINDOW);
        *asked_at = now;
        *ago
    }

    /// Observe that a verify's read ended in `err`, and return how long coord has
    /// been answering without a verdict once that is long enough to fail the row.
    /// Which sub-space a verify reads is a fact about that row, so the ROW fails,
    /// and work that does not depend on it goes on. A coord nobody can reach says
    /// nothing about the row: the stall watch times that.
    fn verdict_overdue(
        &mut self,
        task_run_id: Uuid,
        err: &CoordGateError,
        now: i64,
        config: &OrchestrationRunConfig,
    ) -> Option<i64> {
        if err.is_unreachable() {
            return None;
        }
        let window = config.coord_block_stall_after_secs;
        let refusal_window = config.stall_after_secs;
        let seen = self.no_verdict.entry(task_run_id).or_insert(NoVerdict {
            answered_at: now,
            waited: 0,
            refused: None,
        });
        let gap = now - seen.answered_at;
        seen.answered_at = now;
        seen.waited += gap.clamp(0, window / MIN_GAPS_PER_WINDOW);
        // Soon, but not at once: a refusal can be coord's own trouble. Errors
        // before the first one are none, so they use nothing of its window up.
        seen.refused = matches!(err, CoordGateError::Refused(_)).then(|| {
            seen.refused.map_or(0, |secs| {
                secs + gap.clamp(0, refusal_window / MIN_GAPS_PER_WINDOW)
            })
        });
        seen.over(config).then_some(seen.waited)
    }

    /// Whether coord answered this verify without a verdict only a moment ago and the
    /// wait goes on. It is not asked again yet then, since an ask can make it look at
    /// everything anew. The pause is half the longest gap that both waits count in full,
    /// so it stretches neither.
    fn answered_lately(
        &self,
        task_run_id: Uuid,
        now: i64,
        config: &OrchestrationRunConfig,
    ) -> bool {
        let shorter_window = config
            .stall_after_secs
            .min(config.coord_block_stall_after_secs);
        let pause = shorter_window / MIN_GAPS_PER_WINDOW / 2;
        self.no_verdict.get(&task_run_id).is_some_and(|seen| {
            !seen.over(config) && (0..pause).contains(&(now - seen.answered_at))
        })
    }

    /// Forget a worker's silence stretch — called on every non-`Working` signal,
    /// which IS the observed FSM edge.
    fn clear_working_silence(&mut self, task_run_id: Uuid) {
        self.first_working_at.remove(&task_run_id);
    }
}

/// Compute one tick's [`TickPlan`] purely from the persisted rows, an injected
/// signal source, the recovery timers, and config. No DB writes, no spawns.
///
/// `now` is passed in (epoch seconds) so tests are deterministic.
pub fn compute_tick<S: SignalSource>(
    subtasks: &[Subtask],
    signals: &S,
    timers: &mut ReadyIdleTimers,
    config: &OrchestrationRunConfig,
    now: i64,
) -> TickPlan {
    let mut plan = TickPlan {
        now,
        ..Default::default()
    };

    // observe + order (step 1+2). A cycle is fatal — surface it.
    let order = match topo_order(subtasks) {
        Ok(o) => o,
        Err(e) => {
            plan.fatal = Some(e);
            return plan;
        }
    };

    let by_id: HashMap<&str, &Subtask> = subtasks.iter().map(|s| (s.task_id.as_str(), s)).collect();

    // Reconcile in-flight workers FIRST (step 4+5) so completions free up
    // concurrency slots used by the dispatch decision below.
    let inflight = in_flight(subtasks);
    let inflight_ids: HashSet<Uuid> = inflight.iter().filter_map(|s| s.task_run_id).collect();
    timers.retain_in_flight(&inflight_ids);

    let mut still_inflight = inflight.len();
    // Rows whose worker is in the middle of a turn.
    let mut at_work: HashSet<&str> = HashSet::new();
    for st in &inflight {
        let trid = match st.task_run_id {
            Some(id) => id,
            None => continue,
        };
        let sig = signals.signal(trid);

        // §5 guard — complete ONLY when ReadyIdle AND artifact present. A
        // `Gone` worker whose report already landed completes the same way:
        // the report IS the completion, and the only thing lost with the
        // process is the idle signal. This is how a restart settles a worker
        // that reported just before the runner died — the boot sweep leaves
        // such rows `working` so they come through here, where a drift-verify
        // row still has its verdict read and an elaborator still harvests
        // before it completes.
        if can_complete(st, sig) || (sig == WorkerSignal::Gone && st.artifact.is_some()) {
            // Phase 6: a DriftVerdict VERIFY subtask does not complete blindly —
            // its job is to surface the Digital-Twin verdict. Route it to the
            // verify path (`apply_tick` reads the verdict and either completes it
            // [no drift] or splices a remediation subtask [drift]). Once the
            // verdict is stored in its artifact, a later tick's `can_complete`
            // still holds and it completes normally — so we only divert a verify
            // subtask whose verdict has NOT yet been recorded (no `drift_verdict`
            // artifact key). A re-verify in the ledger records a drift too: only the
            // write of the verdict failed, and another read could contradict it.
            if is_drift_verify(st)
                && !drift_verdict_recorded(st)
                && reverify_of(st, &by_id).is_none()
            {
                // No pause while the answer is not on the row: a write that failed is
                // tried again every tick, or the stall watch loses sight of it.
                let on_the_row = st.gate_status.as_deref() == Some(GATE_STATUS_COORD_ERROR);
                if !(on_the_row && timers.answered_lately(trid, now, config)) {
                    plan.to_verify_drift.push(st.task_id.clone());
                }
                timers.clear_working_silence(trid);
                // Still in-flight for slot accounting until the verify resolves.
                continue;
            }
            timers.clear_working_silence(trid);
            plan.to_complete.push(st.task_id.clone());
            still_inflight -= 1;
            continue;
        }

        match sig {
            WorkerSignal::ReadyIdle => {
                // Ready but NO artifact (can_complete was false ⇒ artifact
                // absent). Step-5 recovery: re-prompt once after the first
                // timeout, fail after the second.
                timers.clear_working_silence(trid);
                let first = *timers.first_ready_no_artifact_at.entry(trid).or_insert(now);
                match timers.reprompted_at.get(&trid).copied() {
                    None => {
                        if now - first >= config.report_timeout_secs {
                            plan.to_reprompt.push((st.task_id.clone(), trid));
                        }
                    }
                    Some(reprompted) => {
                        if now - reprompted >= config.report_reprompt_grace_secs {
                            plan.fail(
                                &st.task_id,
                                "worker went idle without a completion report, \
                                 and the one re-prompt did not produce one",
                            );
                            still_inflight -= 1;
                        }
                    }
                }
            }
            WorkerSignal::Working => {
                at_work.insert(st.task_id.as_str());
                // Active mid-turn — clear any stale ready/gone timers.
                timers.first_ready_no_artifact_at.remove(&trid);
                timers.first_gone_at.remove(&trid);
                // It may report once more.
                timers.reported.remove(&trid);
                // ...and hold the only bound a mid-turn worker has, which
                // reaches it only once it goes QUIET: every emitted line resets
                // this clock, so a wedged-but-chatty CLI is bounded by nothing
                // here (see `working_silence_secs`). `Working` covers
                // `Processing`/`Initializing`/`Interrupting`/`Promoting`/
                // `Created`, none of which any other timer reaches: the §5
                // deadlines fire from `ReadyIdle` or `Gone` only, and nothing in
                // `claude_session` moves a session out of `Processing` on a
                // clock. A wedged CLI would otherwise hold its concurrency slot
                // for the life of the run — and a chatty one still does.
                let silent_for =
                    timers.observe_working_silence(trid, signals.last_activity(trid), now);
                if silent_for >= config.working_silence_secs {
                    plan.fail(
                        &st.task_id,
                        format!(
                            "worker silent for {}s (working_silence_secs) with no FSM edge",
                            config.working_silence_secs
                        ),
                    );
                    plan.silent_workers.push(st.task_id.clone());
                    timers.clear_working_silence(trid);
                    still_inflight -= 1;
                }
            }
            WorkerSignal::Errored => {
                timers.clear_working_silence(trid);
                plan.fail(&st.task_id, "worker session errored");
                still_inflight -= 1;
            }
            WorkerSignal::Gone => {
                // Tolerate a transient restart window, then fail.
                timers.clear_working_silence(trid);
                let first = *timers.first_gone_at.entry(trid).or_insert(now);
                if now - first >= config.gone_grace_secs {
                    plan.fail(
                        &st.task_id,
                        format!(
                            "worker session gone for {}s (gone_grace_secs) without a report",
                            config.gone_grace_secs
                        ),
                    );
                    still_inflight -= 1;
                }
            }
        }
    }

    // Phase 6 — coord gate decisions (BEFORE dispatch, so a gate-bound subtask
    // never enters `ready_subtasks` until its gate clears):
    //   - a deps-satisfied Submitted row whose `expected_output` classifies to an
    //     observable external condition but has NO gate yet → register a gate
    //     (held blocked; `apply_tick` persists gate_id + status=open).
    //   - a deps-satisfied Submitted row with a registered gate whose status is
    //     `failed` → fail the subtask (its pre-condition can never be met).
    //   - a deps-satisfied Submitted row blocked on an OPEN gate → re-poll it
    //     (this is also the restart re-attach path: gate_id is durable, so a
    //     fresh process re-reads it here and resumes polling, never re-registers).
    // `ready_subtasks` already EXCLUDES gate-blocked + needs-registration rows,
    // so the dispatch step below cannot dispatch a gate-bound subtask until its
    // gate clears.
    for st in subtasks_needing_gate(subtasks, &order) {
        plan.to_register_gate.push(st.task_id.clone());
    }
    for st in gate_failed_subtasks(subtasks, &order) {
        plan.fail(
            &st.task_id,
            format!(
                "coord gate {} failed; its pre-condition can never be met",
                st.gate_id.as_deref().unwrap_or("<none>")
            ),
        );
    }
    // Phase 3 (P1-3): a dependency that ended `Failed` or `Canceled` can never
    // become `Completed`, so its `Submitted` dependents fail NOW rather than
    // waiting out the stall window as `B:` rows. Transitive in ONE pass: `order`
    // is topological, so a row is visited after every dependency it names, and
    // a row failed here seeds its own dependents. Seeded from DURABLE terminal
    // rows only — a worker this tick decided to fail cascades next tick, once
    // its own write has landed. `order` knows the declared dependencies only, so
    // a row behind a verify may come before the re-verify it waits for, and then
    // fails one tick after it. A dependency naming NO row stays on the `B:`
    // stall path: a later splice can still add it.
    //
    // `Canceled` counts as unsatisfiable because nothing writes it today except
    // as "will never complete". If a revision pipeline ever cancels a row to
    // REPLACE it (`org_chart.rs` module docs), the replacement must re-point
    // its dependents first, or this cascade fails them.
    let mut doomed: HashMap<&str, &'static str> = subtasks
        .iter()
        .filter_map(|s| match s.state {
            SubtaskState::Failed => Some((s.task_id.as_str(), "failed")),
            SubtaskState::Canceled => Some((s.task_id.as_str(), "canceled")),
            _ => None,
        })
        .collect();
    for &i in &order {
        let st = &subtasks[i];
        if st.state != SubtaskState::Submitted || plan.to_fail.contains(&st.task_id) {
            continue;
        }
        let Some((dep, how)) = st.depends_on.iter().find_map(|d| {
            let dep = dependency(st, d, &by_id)?.task_id.as_str();
            doomed.get(dep).map(|how| (dep, *how))
        }) else {
            continue;
        };
        plan.fail(&st.task_id, format!("dependency {dep} {how}"));
        plan.dependency_failed.push(st.task_id.clone());
        doomed.insert(st.task_id.as_str(), "failed");
    }
    for st in gate_blocked_subtasks(subtasks, &order) {
        plan.to_poll_gate.push(st.task_id.clone());
    }
    // Rows whose last call to coord brought no answer they can use. One of the lists
    // above retries them (a verify after a pause, so not on every tick), but they are
    // tagged so the retry is not counted as life and the row is fingerprinted (`C:`,
    // see `stall_fingerprint`). Whether coord answers in this tick, the `TickOutcome` says.
    for &i in &order {
        let st = &subtasks[i];
        // Same predicate the fingerprint uses: a terminal row carrying a stale
        // token is history, not a block, and must not be named in a stall
        // reason.
        if !is_terminal(st.state)
            && blocked_on_coord(st)
            && deps_satisfied(st, &by_id)
            && !at_work.contains(st.task_id.as_str())
        {
            plan.blocked_on_coord.push(st.task_id.clone());
        }
    }

    // The run's live work, for `tick_exit`'s in-flight guard ONLY (see
    // `TickPlan::in_flight_workers`). Rows this tick decided to end are not
    // live, and a row blocked on coord is the stuck row itself — counting
    // either would let a run guard itself open with nothing actually working.
    let ending: HashSet<&str> = plan
        .to_complete
        .iter()
        .chain(plan.to_fail.iter())
        .map(|s| s.as_str())
        .collect();
    plan.in_flight_workers = inflight
        .iter()
        .map(|s| s.task_id.clone())
        .filter(|t| !ending.contains(t.as_str()) && !plan.blocked_on_coord.contains(t))
        .collect();

    // Dispatch (step 3) — ready subtasks in topo order, capped by remaining
    // concurrency. `still_inflight` already reflects completions/failures
    // decided above so a tick can both complete and dispatch.
    //
    // The cap is `min(concurrency_cap, registry fanout_bound)` — this is where
    // the served clause's declared parallel fan-out bound actually binds, since
    // it is derived fresh from the durable rows every tick and therefore cannot
    // leak. Ready work beyond the cap stays queued for a later tick: the
    // clause's degrade-to-sequential, never a failure.
    let slots = config
        .effective_concurrency_cap()
        .saturating_sub(still_inflight);
    // Ready work the cap cannot admit this tick is waiting on a SLOT, which is
    // legitimate waiting in exactly the sense §3.5 means. That is why only the
    // rows this tick actually DECIDES to dispatch are fingerprinted — see
    // `stall_fingerprint`.
    if slots > 0 {
        for st in ready_subtasks(subtasks, &order).into_iter().take(slots) {
            plan.to_dispatch.push(st.task_id.clone());
        }
    }

    // Harvest hook (step 6). Mark Completed-but-unharvested elaborators so the
    // live loop calls `harvest_elaboration` for them (resume / safety-net
    // path; in steady state the completion path harvests BEFORE flipping).
    let unharvested = unharvested_elaborators(subtasks);
    for e in &unharvested {
        plan.to_harvest.push(e.task_id.clone());
    }

    // Exit (step 7 — contract §3.5 termination guard). The run is done iff:
    //   (a) every subtask is terminal, AND
    //   (b) NO `emits_subtasks` row is still un-harvested (a Completed
    //       elaborator whose seeds have not yet been spliced).
    // (b) is load-bearing: the plan can still GROW while an elaborator's seeds
    // are un-harvested, so declaring done then would lose the generated work.
    // A non-terminal elaborator is already caught by (a). Once its seeds are
    // spliced they appear as `produced_by` children — themselves subtasks that
    // must be terminal for (a) — so the predicate naturally tightens as the
    // DAG grows. Note we use the PERSISTED rows here: this tick may QUEUE a
    // harvest, but `done` only reads committed state, so the run reads done on
    // a LATER tick once the splice has landed and all children are terminal.
    //
    // Phase 6: a gate-blocked subtask is `Submitted` (non-terminal) and a verify
    // subtask awaiting its DriftVerdict is `Working` (non-terminal), so BOTH are
    // already caught by (a) — the run is NEVER `done` while a gate is open or a
    // verify is pending. No extra term needed; the gate/verify block lives in
    // non-terminal lifecycle states by construction.
    plan.done = all_terminal(subtasks) && unharvested.is_empty();

    // Stall fingerprint (step 3.5) — the state that is STUCK, not the state
    // that is busy. Everything legitimately waiting (a dependency that can still
    // be satisfied, an elaboration, a gate coord holds open, a concurrency slot,
    // a worker that is working) is excluded, and so is a verify that coord
    // answers, which has a deadline of its own; a row the runner has no coord
    // ANSWER about, a row whose dependency can NEVER be satisfied, and a row
    // this tick decided to dispatch are included. See `stall_fingerprint`, which
    // knows the rows but not what their workers do: a verify can be back at work
    // with the mark of an outage on it.
    plan.stall_fingerprint = stall_fingerprint(subtasks, &order, &plan.to_dispatch);
    for task_id in at_work {
        plan.stall_fingerprint.remove_key(task_id);
    }

    // Catch-all (contract §3.5, the residual arm): a tick that decided NOTHING,
    // has NOTHING in flight, and is not done cannot be waiting on anything the
    // reconciler will ever observe — whatever the reason, nothing will move
    // again. This is the term that covers the shapes the per-row arms above do
    // not enumerate (an `InputRequired` row, which no arm dispatches, completes
    // or fails, is today's example). It fires ONLY when the fingerprint is
    // otherwise empty, so it never masks a specific diagnosis.
    let decided_nothing = plan.to_dispatch.is_empty()
        && plan.to_complete.is_empty()
        && plan.to_fail.is_empty()
        && plan.to_reprompt.is_empty()
        && plan.to_harvest.is_empty()
        && plan.to_register_gate.is_empty()
        && plan.to_poll_gate.is_empty()
        && plan.to_verify_drift.is_empty();
    if decided_nothing
        && inflight.is_empty()
        && !plan.done
        && plan.stall_fingerprint.is_empty()
        && !subtasks.is_empty()
    {
        plan.stall_fingerprint.push(
            NOTHING_ACTIONABLE_KEY.to_string(),
            format!(
                "Z:nothing-actionable:{}",
                subtasks
                    .iter()
                    .filter(|s| !is_terminal(s.state))
                    .map(|s| s.task_id.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        );
    }

    plan
}

/// The set of rows that are STUCK this tick, each with a human-readable reason.
///
/// Two halves on purpose. [`keys`](Self::keys) — the stuck ROWS — is what
/// [`StallWatch`] measures continuity over; [`evidence`](Self::evidence) is what
/// the operator reads. Keying on the row rather than on the reason string is
/// load-bearing: a coord behind a load balancer whose instances answer 503 (→
/// `coord_unreachable`) and 422 (→ `coord_error`) alternately produced a reason
/// string that changed every tick, which restarted the window every 5 s and let
/// a 100%-blocked run tick forever without ever stalling. The row is stuck
/// either way; only the sentence differs. (A DriftVerdict verify does leave the
/// set when coord answers it. What bounds it then is its own wait, which does
/// not start again: [`ReadyIdleTimers::verdict_overdue`].)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StallFingerprint {
    /// Sorted, deduped `(key, entry)` pairs: the key is a `task_id` (or
    /// [`NOTHING_ACTIONABLE_KEY`]) and the entry is that row's reason sentence
    /// (`C:`/`R:`/`B:`/`W!:`/`E:`/`T:`/`Z:`). One row may carry several
    /// entries.
    ///
    /// They are stored PAIRED rather than as two independent lists because a
    /// key can leave the set for a reason its entries must follow
    /// ([`Self::remove_key`]), and because the reasons decide how a key is
    /// TIMED ([`Self::coord_only_keys`], [`Self::transient_only_keys`]). Two
    /// parallel lists can answer neither question.
    rows: Vec<(String, String)>,
}

/// The [`StallFingerprint`] key for the "nothing is actionable and nothing is in
/// flight" catch-all, which names no single row.
pub const NOTHING_ACTIONABLE_KEY: &str = "*";

impl StallFingerprint {
    /// Record one stuck row: `key` is what continuity is measured on, `entry`
    /// is the sentence the stall reason carries.
    pub fn push(&mut self, key: String, entry: String) {
        self.rows.push((key, entry));
        self.rows.sort();
        self.rows.dedup();
    }

    /// Drop a row from the stuck set entirely — its key AND every reason it
    /// carries. Both halves go together: leaving the key while dropping one
    /// entry would keep [`StallWatch`]'s window running on a row nothing can
    /// name a reason for, and leaving an entry while dropping the key would put
    /// a sentence in the operator's stall reason about a row the watch is not
    /// watching.
    ///
    /// [`tick_exit`] is its one caller: for a row that coord answered or that started
    /// this tick ([`TickOutcome::answered`], [`TickOutcome::dispatched`]), and in its
    /// transient arm. That one does NOT use it to forget a row: it removes and then
    /// pushes a single `T:` entry back, so the row keeps a window but is
    /// RE-CLASSIFIED — the whole-row removal is what discards the `R:` the same tick
    /// pushed, which is the only way the row can end up carrying `T:` alone. See
    /// [`TickOutcome::transient_failures`] and [`Self::transient_only_keys`].
    pub fn remove_key(&mut self, key: &str) {
        self.rows.retain(|(k, _)| k != key);
    }

    /// `true` when nothing is stuck.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The stuck rows, sorted and deduped — what [`StallWatch`] tracks over
    /// time.
    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.rows.iter().map(|(k, _)| k.clone()).collect();
        keys.sort();
        keys.dedup();
        keys
    }

    /// The stuck rows whose EVERY reason is a coord block (`C:` — the runner
    /// has no coord ANSWER about the row). Those are timed on
    /// [`OrchestrationRunConfig::coord_block_stall_after_secs`] instead of the
    /// row-sized window, because coord reachability is a runner-wide condition
    /// no row can influence.
    ///
    /// "EVERY reason" is the load-bearing part. A row that is coord-blocked AND
    /// carries an `E:` for a durable write that will not land is stuck for a
    /// reason of its own, and gets the short window — the long one is for rows
    /// whose ONLY problem is that coord is not answering.
    pub fn coord_only_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = Vec::new();
        for key in self.keys() {
            if self
                .rows
                .iter()
                .filter(|(k, _)| *k == key)
                .all(|(_, e)| e.starts_with("C:"))
            {
                keys.push(key);
            }
        }
        keys
    }

    /// The stuck rows whose EVERY reason is a transient dispatch refusal (`T:`
    /// — the fleet fan-out bound was full, or coord drained this device). Those
    /// are timed on [`OrchestrationRunConfig::transient_stall_after_secs`]
    /// instead of the row-sized window, for the same reason a coord block is:
    /// the condition is fleet-wide, every queued row observes it at once, and
    /// no row can influence it.
    ///
    /// "EVERY reason" is load-bearing here exactly as it is in
    /// [`Self::coord_only_keys`]. A row that transient-failed its dispatch AND
    /// carries an `E:` for a durable write that will not land is stuck for a
    /// reason of its own and gets the short window.
    ///
    /// The only writer of a `T:` entry is [`tick_exit`], and it writes one by
    /// [`Self::remove_key`]-then-push so the `R:` from the dispatch it decided
    /// this tick does not survive to make this predicate false.
    pub fn transient_only_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = Vec::new();
        for key in self.keys() {
            if self
                .rows
                .iter()
                .filter(|(k, _)| *k == key)
                .all(|(_, e)| e.starts_with("T:"))
            {
                keys.push(key);
            }
        }
        keys
    }

    /// The human-readable reasons, `|`-joined — what the stall reason carries.
    pub fn evidence(&self) -> String {
        let mut entries: Vec<&str> = self.rows.iter().map(|(_, e)| e.as_str()).collect();
        entries.sort();
        entries.dedup();
        entries.join("|")
    }
}

/// Build the stall fingerprint: the rows that are STUCK in a way the reconciler
/// itself cannot move. Everything that is legitimately waiting — on a
/// dependency that can still be satisfied, on a gate coord is genuinely holding
/// open, on a concurrency slot, or on a worker that is actively working — is
/// excluded, so a healthy run produces an empty fingerprint and can never
/// accumulate a stall (contract §3.5).
///
/// **A `Working` worker is NOT fingerprinted.** Including it meant a perfectly
/// healthy worker emitted the same `W:<task_id>:<task_run_id>` every tick with
/// nothing completing, and the detector declared the run `stalled` — a durable,
/// operator-visible verdict on a live worker, roughly 25 s after dispatch and
/// 3.6x sooner than the recovery timers it contradicted. What bounds a `Working`
/// worker is NOT a fingerprint entry and NOT the §5 deadlines (those fire from
/// `ReadyIdle`/`Gone` only): it is the per-worker silence deadline
/// [`OrchestrationRunConfig::working_silence_secs`], which is reset by observed
/// output and so never false-positives on a long turn.
///
/// That reset is the same property read from the other side, and it is a real
/// limit rather than only a safety margin: a worker that is WEDGED but still
/// emitting resets its own deadline on every line, so `working_silence_secs`
/// bounds a worker that goes QUIET, not every `Working` worker. Nothing else
/// bounds the chatty-wedged case — see the `tick_exit` doc for what that costs
/// when coord is unreachable at the same time, and why holding the run open is
/// the deliberate choice there.
///
/// The entries, and why each one is stuck rather than waiting:
///
/// - `C:<token>:<task_id>` — the runner has no coord ANSWER about this row
///   ([`coord_block`]), in ANY lifecycle state (a `Working` DriftVerdict verify
///   whose verdict read cannot reach coord is the non-`Submitted` case). It is
///   retried forever with no bound of its own. A verify that coord answers
///   without a verdict has one ([`ReadyIdleTimers::verdict_overdue`]), so it is no
///   entry here. The token is in the sentence but NOT in the key — see
///   [`StallFingerprint`].
/// - `R:<task_id>` — a row this tick DECIDED to dispatch. If it is still
///   `Submitted` on the next tick the dispatch did not land, and the reconciler
///   will re-decide it identically forever. Only the decided rows qualify:
///   ready work beyond the cap is waiting on a slot a live worker holds.
/// - `B:<task_id>` — a row whose dependency can NEVER be satisfied: the dep
///   names no row in this run, or the row it stands for ([`dependency`]) is
///   terminal and not `Completed`. [`deps_satisfied`] will read `false`
///   forever, so the row is excluded from `ready_subtasks` and `all_terminal`
///   never holds — the run loops at `running` with no diagnosis. A dep that is
///   merely not `Completed` YET (`Submitted`/`Working`) is ordinary waiting and
///   is excluded.
/// - `W!:<task_id>` — a `Working` row with no `task_run_id`. Defensive only:
///   `dispatch_subtask` writes the id and the state in ONE upsert and nothing
///   else writes `Working`, so no live path produces it. It stays because the
///   row would be unreconcilable if anything ever did.
/// - `E:<op>:<task_id>` — a side effect that was attempted and did not land
///   (added by [`tick_exit`] from the [`TickOutcome`], not here).
/// - `T:<task_id>` — a dispatch refused TRANSIENTLY (the fleet fan-out bound
///   was full, or coord drained this device). Added by [`tick_exit`] from the
///   [`TickOutcome`], not here, and it REPLACES the row's other entries: the
///   row is waiting rather than stuck, so it is timed on the long
///   [`OrchestrationRunConfig::transient_stall_after_secs`] window
///   ([`StallFingerprint::transient_only_keys`]) rather than excluded, which
///   left a never-clearing transient condition unbounded.
/// - `Z:nothing-actionable:<rows>` — the catch-all, added by [`compute_tick`].
fn stall_fingerprint(
    subtasks: &[Subtask],
    order: &[usize],
    to_dispatch: &[String],
) -> StallFingerprint {
    let by_id: HashMap<&str, &Subtask> = subtasks.iter().map(|s| (s.task_id.as_str(), s)).collect();
    let mut fp = StallFingerprint::default();
    for &i in order {
        let s = &subtasks[i];
        // Blocked on coord (unreachable, or coord answered and refused) — in
        // ANY state, including a `Working` DriftVerdict verify whose verdict
        // read cannot reach coord. Nothing else bounds these rows. A verify that
        // coord answers is bounded by its own wait, and fails alone.
        if !is_terminal(s.state) && deps_satisfied(s, &by_id) {
            if let Some(token) = coord_block(s) {
                if !(is_drift_verify(s) && token == GATE_STATUS_COORD_ERROR) {
                    fp.push(s.task_id.clone(), format!("C:{token}:{}", s.task_id));
                }
                continue;
            }
        }
        if !is_terminal(s.state) {
            if let Some(dep) = unsatisfiable_dep(s, &by_id) {
                fp.push(s.task_id.clone(), format!("B:{}:{dep}", s.task_id));
                continue;
            }
        }
        match s.state {
            SubtaskState::Working if s.task_run_id.is_none() => {
                fp.push(s.task_id.clone(), format!("W!:{}", s.task_id));
            }
            SubtaskState::Submitted if to_dispatch.contains(&s.task_id) => {
                fp.push(s.task_id.clone(), format!("R:{}", s.task_id));
            }
            // Working, Submitted-but-blocked (deps, gate or slot), terminal, or
            // reserved: excluded.
            _ => {}
        }
    }
    fp
}

/// The first dependency of `subtask` that can NEVER be satisfied — one naming no
/// row in this run, or one resolving ([`dependency`]) to a row that is terminal
/// and not `Completed` (`Failed` / `Canceled`). [`deps_satisfied`] will read
/// `false` for this subtask forever, so it is stuck rather than waiting.
fn unsatisfiable_dep<'a>(
    subtask: &'a Subtask,
    by_id: &HashMap<&str, &'a Subtask>,
) -> Option<&'a str> {
    subtask.depends_on.iter().find_map(|dep| {
        match dependency(subtask, dep, by_id) {
            // Names no row in this run.
            None => Some(dep.as_str()),
            // Terminal and not Completed — it will never become Completed.
            Some(d) if is_terminal(d.state) && d.state != SubtaskState::Completed => {
                Some(d.task_id.as_str())
            }
            Some(_) => None,
        }
    })
}

// ============================================================================
// Harvest — splice a completed elaborator's emitted children (LIVE)
// ============================================================================

/// **Harvest a completed elaborator's emitted child org-chart.** Called from
/// `apply_tick` on every elaborator completion (before the state flip) and
/// again for any Completed-but-unharvested elaborator (resume safety net).
///
/// Given a Completed elaborator subtask (`emits_subtasks == true`) and the full
/// current row set, this:
/// 1. reads the elaborator's `artifact.artifacts["orchestration"].next_subtasks`
///    (gracefully treating absent/empty/null as "harvest 0 — valid"),
/// 2. materializes each seed into a child [`Subtask`] with
///    `produced_by = Some(elaborator.task_id)`, the parent appended to its
///    `depends_on`, and `idx` after the current max, and
/// 3. idempotently inserts them via the SHARED [`splice_org_chart`] path
///    (INSERT-IF-NOT-EXISTS, so re-reading the same artifact across ticks is a
///    no-op).
///
/// Returns the number of NEW rows actually inserted. Once the splice lands,
/// [`unharvested_elaborators`]'s predicate flips to false for this elaborator
/// (its children now carry `produced_by == elaborator.task_id`).
///
/// An elaborator with NO readable artifact yet cannot be harvested — returns
/// `Ok(0)` so the completion path below leaves it `Working` for a later tick.
/// A PRESENT-but-malformed `next_subtasks` returns `Err` (contract §8 Q1).
pub async fn harvest_elaboration(
    pg: &Arc<PgDb>,
    run_id: Uuid,
    elaborator: &Subtask,
) -> Result<u64, String> {
    let Some(artifact) = elaborator.artifact.as_ref() else {
        // No artifact to harvest from yet. Not an error — the completion guard
        // (`can_complete`) gates completion on the artifact being present, so a
        // harvest call without an artifact simply yields zero children.
        return Ok(0);
    };

    let seeds = super::org_chart::parse_next_subtasks(artifact)?;
    if seeds.is_empty() {
        info!(
            "harvest_elaboration: run={} elaborator={} carried no next_subtasks (0 harvested)",
            run_id, elaborator.task_id
        );
        return Ok(0);
    }

    let inserted =
        super::org_chart::splice_org_chart(pg, run_id, &seeds, Some(elaborator.task_id.as_str()))
            .await?;
    info!(
        "harvest_elaboration: run={} elaborator={} spliced {} new child subtask(s)",
        run_id, elaborator.task_id, inserted
    );
    Ok(inserted)
}

// ============================================================================
// Apply a tick (side effects) + the live background loop
// ============================================================================

/// The identity of one drain-deferral EPISODE, as [`DrainDeferLog`] compares
/// them tick to tick.
///
/// Deliberately not the reason string. Two of the three producers of an
/// `Unknown` drain reason embed a monotonically increasing number —
/// [`crate::coord_drain_state::DrainTracker::miss`] interpolates the
/// consecutive-miss count, and [`crate::coord_drain_state::effective_state`]
/// interpolates the heartbeat's age in seconds, recomputed on every read — so
/// with the heartbeat dead the text is different on every single tick. A memo
/// keyed on it suppresses nothing, which is the state the rate limiter was in
/// when it was written: `info!` once per queued subtask per tick, at the
/// DEFAULT filter level, i.e. exactly the noise the `debug!` it replaced
/// existed to avoid.
///
/// The drain module already draws this distinction for its own event stream —
/// `miss` marks a cause-only rewrite of an existing `Unknown` as
/// `changed = false`, "not a change worth an event per tick" — and this is the
/// same rule applied to the same data one layer up.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeferEpisode {
    /// The stable class of the deferring condition, from the DECISION that
    /// deferred (never a later re-read).
    class: crate::coord_drain_state::DeferClass,
    /// The reason text — but ONLY for [`DeferClass::Drained`](crate::coord_drain_state::DeferClass::Drained),
    /// where it is stable across ticks because it is built from the drain's
    /// `until` and the operator's reason, both fixed for the life of one
    /// drain. Including it is what makes a SECOND, different drain re-announce
    /// itself. `None` for `Unknown`, whose text is the per-tick-varying kind
    /// described above.
    ///
    /// This is why the memo does not need the drain's `until` plumbed through
    /// as its own field: for the one class whose identity `until` refines, the
    /// reason string already carries it.
    stable_reason: Option<String>,
}

impl DeferEpisode {
    fn new(class: crate::coord_drain_state::DeferClass, reason: &str) -> Self {
        use crate::coord_drain_state::DeferClass;
        Self {
            class,
            stable_reason: match class {
                // A role's reason names only the role, so it is as stable
                // across ticks as a drain's.
                DeferClass::Drained | DeferClass::RoleClosed => Some(reason.to_string()),
                DeferClass::Unknown => None,
            },
        }
    }
}

/// Per-`(run_id, task_id)` memory of the drain-deferral episode already
/// announced at `info!`, so [`apply_tick`]'s [`DispatchError::DeferredByDrain`]
/// arm logs once per deferral episode rather than once per 5 s tick.
///
/// Cross-tick state with no home on `apply_tick` — a module static in the style
/// of [`ai_session_executor`]'s isolation backoff, deliberately, rather than a
/// new map threaded through `apply_tick` and its call sites and tests for a
/// log-rate concern. Process-local: a restart simply re-announces, which is the
/// safe direction for a visibility mechanism.
#[derive(Default)]
struct DrainDeferLog {
    /// The episode last announced for a row.
    last: HashMap<(Uuid, String), DeferEpisode>,
}

impl DrainDeferLog {
    /// `true` when this deferral should be announced: the FIRST tick a row is
    /// deferred, and again whenever the EPISODE changes (a drain replacing an
    /// unreadable state or the reverse, or a different drain with a different
    /// expiry — each is new information). A re-worded reason for the same
    /// episode is not. Records the episode either way.
    fn should_log(
        &mut self,
        run_id: Uuid,
        task_id: &str,
        class: crate::coord_drain_state::DeferClass,
        reason: &str,
    ) -> bool {
        let episode = DeferEpisode::new(class, reason);
        match self.last.get_mut(&(run_id, task_id.to_string())) {
            Some(prev) if *prev == episode => false,
            Some(prev) => {
                *prev = episode;
                true
            }
            None => {
                self.last.insert((run_id, task_id.to_string()), episode);
                true
            }
        }
    }

    /// Forget a row once its dispatch stopped being drain-deferred, so a LATER
    /// deferral of the same row is a new episode and announces itself.
    fn clear(&mut self, run_id: Uuid, task_id: &str) {
        self.last.remove(&(run_id, task_id.to_string()));
    }

    /// Forget every row of a run. What actually BOUNDS the map.
    ///
    /// [`clear`](Self::clear) does not: it fires only from `apply_tick`'s
    /// dispatch arms, so a row still deferred when its run ENDS — which is the
    /// ordinary way a drained run ends, and was the whole subject of the
    /// change this memo shipped with — is never reached by it and its entry
    /// survives for the life of the process. A runner here lives for days.
    /// [`DrainDeferRunGuard`] calls this from `Drop`, so it runs on every exit
    /// of `run_orchestration` — the stop channel, `done`, `tick_exit` and an
    /// unwind alike — rather than on the subset anyone remembered to annotate,
    /// and a fourth exit added later is covered without being noticed.
    fn clear_run(&mut self, run_id: Uuid) {
        self.last.retain(|(run, _), _| *run != run_id);
    }

    /// How many rows are memoized (tests only — the leak is a property of the
    /// map's SIZE, so a test has to be able to read it).
    #[cfg(test)]
    fn len(&self) -> usize {
        self.last.len()
    }
}

/// Drops every [`DrainDeferLog`] entry belonging to one run when the run's loop
/// leaves, whatever exit it takes. See [`DrainDeferLog::clear_run`].
struct DrainDeferRunGuard(Uuid);

impl Drop for DrainDeferRunGuard {
    fn drop(&mut self) {
        drain_defer_log().clear_run(self.0);
    }
}

/// Whether a dispatch result ENDS a drain-deferral episode for the row, i.e.
/// whether `apply_tick` should forget the row's memo.
///
/// Every outcome except another drain deferral does — a dispatch that landed,
/// a full fan-out bound, a hard failure. Written as one predicate over the
/// whole result, rather than a `clear` call repeated in each of the three
/// non-deferral arms, so that the rule is in one testable place and a fourth
/// arm added later cannot forget it.
fn ends_drain_defer_episode(result: &Result<Uuid, DispatchError>) -> bool {
    !matches!(result, Err(DispatchError::DeferredByDrain { .. }))
}

static DRAIN_DEFER_LOG: std::sync::LazyLock<std::sync::Mutex<DrainDeferLog>> =
    std::sync::LazyLock::new(Default::default);

fn drain_defer_log() -> std::sync::MutexGuard<'static, DrainDeferLog> {
    DRAIN_DEFER_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Apply a computed [`TickPlan`] against the DB + dispatcher (side effects).
/// Returns what actually LANDED — see [`TickOutcome`], which is what stall
/// accounting reads.
#[allow(clippy::too_many_arguments)]
async fn apply_tick<D: Dispatcher, G: CoordGateClient>(
    plan: &TickPlan,
    subtasks: &[Subtask],
    run_id: Uuid,
    pg: &Arc<PgDb>,
    dispatcher: &D,
    gate_client: &G,
    config: &OrchestrationRunConfig,
    timers: &mut ReadyIdleTimers,
) -> Result<TickOutcome, String> {
    let by_id: HashMap<&str, &Subtask> = subtasks.iter().map(|s| (s.task_id.as_str(), s)).collect();
    let mut outcome = TickOutcome {
        done: plan.done,
        ..Default::default()
    };

    // Completions (§5 guard already held in compute_tick).
    //
    // CRASH-SAFE ELABORATOR ORDERING (contract §3.5): an `emits_subtasks`
    // subtask flips `Working → Completed` ONLY AFTER its seeds are durably
    // spliced. We harvest FIRST and set Completed ONLY on harvest success; on
    // harvest failure the row is left `Working` so a later tick retries —
    // never marked Completed with un-spliced seeds. Because the splice is
    // insert-if-not-exists, a crash between the splice and the state flip is
    // safe: the next tick re-reads the same artifact, the splice is a no-op,
    // and the flip is retried. Non-elaborating subtasks complete directly.
    for tid in &plan.to_complete {
        let is_elaborator = by_id
            .get(tid.as_str())
            .map(|s| s.emits_subtasks)
            .unwrap_or(false);

        if is_elaborator {
            let Some(st) = by_id.get(tid.as_str()) else {
                continue;
            };
            match harvest_elaboration(pg, run_id, st).await {
                Ok(n) => {
                    info!(
                        "conductor: harvested {n} seed(s) from elaborator {tid} before completing (run {run_id})"
                    );
                }
                Err(e) => {
                    // Leave it Working — retry next tick. NEVER complete with
                    // un-spliced seeds. A harvest that keeps failing (a PRESENT
                    // but malformed `next_subtasks`) would otherwise retry
                    // forever on a `Working` row nothing fingerprints, so the
                    // failure is carried into the stall fingerprint instead.
                    warn!(
                        "apply_tick: harvest {tid} failed ({e}); leaving Working, will retry next tick"
                    );
                    outcome.apply_failures.push(format!("harvest:{tid}"));
                    continue;
                }
            }
        }

        if let Err(e) = pg
            .set_subtask_state(run_id, tid, SubtaskState::Completed)
            .await
        {
            warn!("apply_tick: complete {tid}: {e}");
            outcome.apply_failures.push(format!("complete:{tid}"));
        } else {
            info!("conductor: {tid} Working → Completed (run {run_id})");
            outcome.completed.push(tid.clone());
        }
    }

    // Failures.
    for tid in &plan.to_fail {
        let reason = plan
            .fail_reasons
            .get(tid)
            .map(String::as_str)
            .unwrap_or("failed by the reconciler");
        if let Err(e) = pg.fail_subtask(run_id, tid, reason).await {
            warn!("apply_tick: fail {tid}: {e}");
            outcome.apply_failures.push(format!("fail:{tid}"));
        } else if plan.silent_workers.contains(tid) {
            warn!(
                "conductor: {tid} Working → Failed (run {run_id}) — no FSM edge and no worker \
                 output for {}s (working_silence_secs); the session is left alone, only the \
                 subtask and its concurrency slot are released",
                config.working_silence_secs
            );
            outcome.failed.push(tid.clone());
        } else {
            warn!("conductor: {tid} → Failed (run {run_id}): {reason}");
            outcome.failed.push(tid.clone());
        }
    }

    // Re-prompts (step-5 recovery; record the timer so we only do it once).
    let reprompt_msg = "You appear to have stopped without reporting. \
        Emit your completion report NOW via the orchestration_report_subtask \
        tool (run_id + task_id + a CompletionReport), then print [TASK_COMPLETE].";
    for (tid, trid) in &plan.to_reprompt {
        match dispatcher.reprompt(*trid, reprompt_msg).await {
            Ok(()) => {
                info!("conductor: re-prompted {tid} ({trid}) for missing report");
                timers.reprompted_at.insert(*trid, Utc::now().timestamp());
            }
            Err(e) => {
                // A re-prompt that did not land is the §5 recovery path failing
                // OPEN, and it is unbounded on its own: `reprompted_at` is only
                // inserted on success, so the SECOND deadline — the one that
                // FAILS the row — is never armed, and the next tick re-decides
                // the identical re-prompt forever. Nothing else reaches the row
                // either: it is `Working` with a `task_run_id` (so the
                // fingerprint excludes it) and the worker is `ReadyIdle` (so
                // the silence deadline was cleared). It holds its concurrency
                // slot for the life of the run, which then excludes every other
                // ready row as "waiting on a slot".
                warn!("apply_tick: reprompt {tid}: {e}");
                outcome.apply_failures.push(format!("reprompt:{tid}"));
            }
        }
    }

    // Dispatches (step 3).
    for tid in &plan.to_dispatch {
        if let Some(st) = by_id.get(tid.as_str()) {
            let result = dispatcher.dispatch(run_id, st).await;
            // One rule, one place: any outcome other than another drain
            // deferral ends the row's deferral episode, so the NEXT deferral of
            // this row announces itself instead of being swallowed by a stale
            // memo. See `ends_drain_defer_episode`.
            if ends_drain_defer_episode(&result) {
                drain_defer_log().clear(run_id, tid);
            }
            match result {
                Ok(trid) => {
                    info!("conductor: dispatched {tid} → worker {trid} (run {run_id})");
                    outcome.dispatched.push(tid.clone());
                }
                // Expected for as long as coord's device drain holds, and
                // recorded as a transient failure: the row is waiting on a
                // drain that will lift, so `tick_exit` re-classifies it onto
                // the long `transient_stall_after_secs` window and a drain of
                // ordinary length can never write a healthy run `stalled`.
                //
                // Logged at `info!` — the DEFAULT filter level — but ONCE per
                // row and again only when the deferral EPISODE changes, not
                // once per tick and NOT on every rewording of one unchanged
                // condition (`DeferEpisode` says why that distinction is the
                // whole mechanism). It used to be `debug!`, on the reading that a line
                // per queued subtask per tick is noise. The reading was right
                // about the frequency and wrong about the level: below the
                // default filter this arm produced no line AT ALL, so a
                // drain-deferred subtask sat `Submitted` tick after tick with
                // nothing in the log to say why, indistinguishable from a hung
                // dispatcher. Its sibling arm below has always been visible at
                // the default level; the rate limiter is how this one joins it
                // without the noise.
                Err(DispatchError::DeferredByDrain { message, class }) => {
                    if drain_defer_log().should_log(run_id, tid, class, &message) {
                        info!("conductor: {tid} deferred by the device drain — {message}");
                    } else {
                        debug!(
                            "apply_tick: dispatch {tid} deferred by the device drain: {message}"
                        );
                    }
                    outcome.transient_failures.push(tid.clone());
                }
                Err(e) if e.transient() => {
                    // The fleet's declared fan-out bound was full. The subtask
                    // stays `Submitted` and a later tick dispatches it once a
                    // slot frees — waiting, not stuck, exactly as ready work
                    // beyond THIS RUN's own cap is. `tick_exit` replaces the
                    // row's fingerprint entries (the `R:` this tick put there)
                    // with a `T:`, so the row takes the long
                    // `transient_stall_after_secs` window and a busy gate can
                    // never write a healthy run `stalled` — while a bound that
                    // never frees is eventually named instead of leaving the
                    // run unbounded.
                    //
                    // Logged every tick, deliberately unlike the drain arm
                    // above: the message interpolates the bound and the
                    // accumulated wait, so the repetition IS the signal an
                    // operator reads the queue depth from.
                    info!("conductor: {tid} queued — {e}");
                    outcome.transient_failures.push(tid.clone());
                }
                Err(e) => {
                    // The subtask stays `Submitted` (`dispatch_subtask` flips it
                    // only on success) so a later tick retries — and re-decides
                    // it identically, forever, if the cause is permanent. The
                    // row is already `R:`-fingerprinted (this tick decided to
                    // dispatch it) and the non-outcome is what stops that retry
                    // reading as life.
                    //
                    // NOT "before the worker was live", which this comment used
                    // to claim: `dispatch_subtask` spawns the CLI, acquires the
                    // worktree, registers the session and binds coord identity
                    // BEFORE it upserts `task_run_id` + `Working`, so a PG
                    // refusal at that last step fails with a fully live worker.
                    // It is `dispatch_subtask`'s own teardown — not this retry —
                    // that makes re-dispatch safe: it closes and unregisters the
                    // session it could not bind before returning `Err`. Without
                    // that, a 5s tick against a 300s stall window spawned ~60
                    // orphaned CLI sessions and took ~60 worktree acquisitions
                    // before the run stalled.
                    warn!("apply_tick: dispatch {tid}: {e}");
                    outcome.apply_failures.push(format!("dispatch:{tid}"));
                }
            }
        }
    }

    // Harvest already-Completed-but-unharvested elaborators (resume / safety
    // net). The completion path above splices BEFORE flipping an elaborator to
    // Completed, so in steady state this list is empty. It still fires for an
    // elaborator that became Completed in a PRIOR process (a crash after the
    // flip but before — under the old ordering — the splice, or a row migrated
    // in already-Completed): the stateless reconciler re-derives it as
    // `unharvested` and harvests it here. Idempotent (insert-if-not-exists).
    for tid in &plan.to_harvest {
        if let Some(st) = by_id.get(tid.as_str()) {
            match harvest_elaboration(pg, run_id, st).await {
                Ok(n) if n > 0 => {
                    info!("conductor: late-harvested {n} seed(s) from completed elaborator {tid} (run {run_id})")
                }
                Ok(_) => {}
                Err(e) => {
                    warn!("apply_tick: harvest {tid}: {e}");
                    outcome.apply_failures.push(format!("harvest:{tid}"));
                }
            }
        }
    }

    // ---- Phase 6: coord gate registration (best-effort) -----------------
    // Register a gate for each classified subtask and persist gate_id +
    // status=open. The subtask STAYS `Submitted` (no new state variant) — the
    // gate_id column annotates it blocked. On a register failure the row stays
    // ungated so the NEXT tick retries registration, and the failure is RECORDED
    // on the row as the typed block `gate_status = coord_unreachable` (no device
    // JWT / transport down / a 401) or `coord_error` (coord answered without
    // registering it), so EVERY failure is visible per-subtask and counts toward a
    // stall. A failure that changed nothing on the row was the hole: the retry
    // read as progress and the run polled forever with nothing surfaced.
    for tid in &plan.to_register_gate {
        let Some(st) = by_id.get(tid.as_str()) else {
            continue;
        };
        let Some(predicate) = classify_gate(&st.expected_output, st.repo.as_deref()) else {
            continue;
        };
        match gate_client.register_gate(run_id, tid, &predicate).await {
            Ok(gate_id) => {
                outcome.answered.push(tid.clone());
                if let Err(e) = pg
                    .set_subtask_gate(run_id, tid, Some(&gate_id), Some("open"))
                    .await
                {
                    // coord registered a gate this row will never be told
                    // about: it stays ungated, so `needs_gate_registration`
                    // still holds and the NEXT tick registers ANOTHER one. One
                    // leaked coord gate row per tick, with the run reading
                    // `running` and nothing on the subtask to show for it —
                    // precisely the shape `E:` exists for, since the failing
                    // write IS the durable marker.
                    warn!("apply_tick: persist gate for {tid}: {e}");
                    outcome.apply_failures.push(format!("gate_persist:{tid}"));
                } else {
                    info!(
                        "conductor: {tid} blocked on {} gate {gate_id} (run {run_id})",
                        predicate.kind_label()
                    );
                }
            }
            Err(e) => {
                let token = coord_block_token(&e);
                warn!(
                    "apply_tick: register {} gate for {tid}: {e}; recording {token}, will retry next tick",
                    predicate.kind_label()
                );
                record_coord_block(pg, run_id, st, token, &mut outcome).await;
            }
        }
    }

    // ---- Phase 6: poll open gates (re-attach + clearance) ----------------
    // Poll each blocked-on-gate subtask and persist the new status. `cleared`
    // unblocks dispatch on the NEXT tick (the column is the durable record);
    // `failed` fails the subtask on the next tick (`gate_failed`). Every poll
    // that returns `Ok` carries a verdict coord actually gave, and persisting it
    // is what clears a typed block on recovery. A poll that produced no answer
    // — including one whose verdict token the runner does not understand, which
    // is no more an answer than a 500 — is recorded as the typed
    // block `coord_unreachable` / `coord_error` (gate_id kept, so recovery
    // resumes polling the same gate) and counts toward a stall — it is NEVER
    // written back as `open`, which would be a coord verdict coord never gave.
    for tid in &plan.to_poll_gate {
        let Some(st) = by_id.get(tid.as_str()) else {
            continue;
        };
        let Some(gate_id) = st.gate_id.as_deref() else {
            continue;
        };
        match gate_client.poll_gate(gate_id).await {
            Ok(status) => {
                outcome.answered.push(tid.clone());
                let col = status.as_column();
                // Only write when the status changed, to avoid needless updates.
                if st.gate_status.as_deref() != Some(col) {
                    if let Err(e) = pg
                        .set_subtask_gate(run_id, tid, Some(gate_id), Some(col))
                        .await
                    {
                        // coord gave a verdict the row will never carry. A
                        // `cleared` that does not persist leaves `gate_blocked`
                        // true, so the row is excluded from the fingerprint as
                        // legitimate waiting — forever, on a gate coord has
                        // already opened.
                        warn!("apply_tick: persist gate status for {tid}: {e}");
                        outcome.apply_failures.push(format!("gate_persist:{tid}"));
                    } else if matches!(status, GateStatus::Cleared) {
                        info!("conductor: gate {gate_id} CLEARED — {tid} now dispatchable (run {run_id})");
                    } else if matches!(status, GateStatus::Failed) {
                        warn!("conductor: gate {gate_id} FAILED — {tid} will be failed (run {run_id})");
                    }
                }
            }
            Err(e) => {
                let token = coord_block_token(&e);
                warn!("apply_tick: poll gate {gate_id} for {tid}: {e}; recording {token}");
                record_coord_block(pg, run_id, st, token, &mut outcome).await;
            }
        }
    }

    // ---- Phase 6: DriftVerdict verify (read → complete | remediate) ------
    // A verify subtask is ReadyIdle+artifact (its worker run finished) but its
    // verdict is not yet recorded (artifact.artifacts["drift_verdict"]). Read the
    // Digital-Twin DriftVerdict:
    //   - NO DRIFT → store the verdict and complete the verify subtask.
    //   - DRIFT    → splice a remediation subtask depending on the verify (and a
    //     re-verify that depends on the remediation), then store the verdict,
    //     which completes the verify next tick, so the run continues into
    //     remediation, while the rows behind the verify wait for its last
    //     re-verify (`dependency`). (Chosen over a bare Fail: remediation is more
    //     powerful — it gives the run a path to converge rather than dead-ending.)
    //     It does fail when that path is closed: MAX_DRIFT_REMEDIATION_ROUNDS are
    //     behind it, or the plan names no sub-space, so there is nothing it asked
    //     to have remediated.
    //   - NO VERDICT → ask again after a pause (`ReadyIdleTimers::answered_lately`),
    //     and fail the verify once coord has answered without one for long enough
    //     (`ReadyIdleTimers::verdict_overdue`).
    for tid in &plan.to_verify_drift {
        let Some(st) = by_id.get(tid.as_str()) else {
            continue;
        };
        let named = named_drift_subspace(&st.expected_output);
        let subspace = named.as_deref().unwrap_or(DEFAULT_DRIFT_SUBSPACE);
        if drift_subspace_tool(subspace).is_none() {
            // No answer can ever come, so there is nothing to wait for.
            let reason =
                format!("this runner knows no drift check for a twin sub-space `{subspace}`");
            fail_verify(pg, run_id, tid, &reason, &mut outcome).await;
            continue;
        }
        // Coord can answer from its last observation. One from before the row's worker
        // reported shows neither what that worker did nor what a remediation before it did.
        let written = st.updated_at.timestamp();
        let reported = |worker| timers.since_report(worker, written, plan.now, config);
        let max_age = st
            .task_run_id
            .map_or(0, reported)
            .min(MAX_DRIFT_READING_AGE_SECS);
        let answer = gate_client.drift_verdict(subspace, max_age).await;
        if !matches!(&answer, Err(e) if e.is_unreachable()) {
            outcome.answered.push(tid.clone());
        }
        match answer {
            Ok(DriftClass::NoDrift) => {
                clear_coord_block(pg, run_id, st, &mut outcome).await;
                if let Err(e) = store_drift_verdict(pg, run_id, st, subspace, "none").await {
                    // The verdict is read and thrown away: the row stays
                    // ReadyIdle-with-artifact and no `drift_verdict` key, so the
                    // next tick reads the SAME verdict and drops it again. A
                    // verify row is diverted before the §5 timers, so nothing
                    // else bounds it.
                    warn!("apply_tick: store no-drift verdict for {tid}: {e}");
                    outcome.apply_failures.push(format!("drift_store:{tid}"));
                    continue;
                }
                if let Err(e) = pg
                    .set_subtask_state(run_id, tid, SubtaskState::Completed)
                    .await
                {
                    warn!("apply_tick: complete verify {tid}: {e}");
                    outcome.apply_failures.push(format!("complete:{tid}"));
                } else {
                    info!("conductor: verify {tid} — DriftVerdict[{subspace}] shows NO DRIFT → Completed (run {run_id})");
                }
            }
            Ok(DriftClass::Drift { class, seen }) => {
                clear_coord_block(pg, run_id, st, &mut outcome).await;
                let closed = if named.is_none() {
                    Some("its plan names no sub-space to remediate (`subspace=<id>`)".to_string())
                } else if drift_remediation_rounds(st, &by_id) == MAX_DRIFT_REMEDIATION_ROUNDS {
                    Some(format!(
                        "{MAX_DRIFT_REMEDIATION_ROUNDS} remediation rounds did not end it"
                    ))
                } else {
                    None
                };
                if let Some(why) = closed {
                    let reason = format!("twin sub-space `{subspace}` shows drift: {seen}; {why}");
                    fail_verify(pg, run_id, tid, &reason, &mut outcome).await;
                    continue;
                }
                // Splice BEFORE storing: the stored verdict is what lets the
                // verify complete, so a splice that failed after it would pass
                // the drift as verified. A store that fails after the splice loses
                // nothing: with the re-verify in the ledger the verify completes too.
                match splice_drift_remediation(pg, run_id, st, subspace, &class, &seen).await {
                    Ok(n) => info!(
                        "conductor: verify {tid} — DriftVerdict[{subspace}] DRIFT: {seen} → spliced {n} remediation row(s) (run {run_id})"
                    ),
                    Err(e) => {
                        warn!("apply_tick: splice remediation for {tid}: {e}");
                        outcome.apply_failures.push(format!("drift_splice:{tid}"));
                        continue;
                    }
                }
                if let Err(e) = store_drift_verdict(pg, run_id, st, subspace, &class).await {
                    // Not the shape of the no-drift arm: with its re-verify in the
                    // ledger the verify completes next tick without another read. (A
                    // row of the plan that has the re-verify's name is none, and then
                    // it is read again.)
                    warn!("apply_tick: store drift verdict for {tid}: {e}");
                    outcome.apply_failures.push(format!("drift_store:{tid}"));
                }
            }
            Err(e) => {
                // A verdict read failure leaves the verify subtask
                // ReadyIdle+artifact (no verdict recorded) so a later tick
                // retries the read — never wedges, never fabricates a verdict.
                // The failure IS recorded on the row as the same typed block the
                // gate calls use: a read that keeps failing would otherwise
                // retry silently, with no hint that the twin read was the thing
                // failing. It is said once, when the row's token changes, and
                // not again on every tick of the wait.
                let token = coord_block_token(&e);
                if st.gate_status.as_deref() == Some(token) {
                    debug!("apply_tick: drift verdict[{subspace}] for {tid}: {e}");
                } else {
                    warn!(
                        "apply_tick: drift verdict[{subspace}] for {tid}: {e}; recording {token}"
                    );
                }
                record_coord_block(pg, run_id, st, token, &mut outcome).await;
                let overdue = st
                    .task_run_id
                    .and_then(|worker| timers.verdict_overdue(worker, &e, plan.now, config));
                if let Some(waited) = overdue {
                    let reason = format!("no drift verdict after {waited}s of waiting: {e}");
                    fail_verify(pg, run_id, tid, &reason, &mut outcome).await;
                } else {
                    outcome.no_verdict.push(tid.clone());
                }
            }
        }
    }

    Ok(outcome)
}

/// Fail a DriftVerdict verify that has no way on, saying why on the row. A run
/// that finishes quotes that reason.
async fn fail_verify(
    pg: &Arc<PgDb>,
    run_id: Uuid,
    task_id: &str,
    reason: &str,
    outcome: &mut TickOutcome,
) {
    if let Err(e) = pg.fail_subtask(run_id, task_id, reason).await {
        warn!("apply_tick: fail {task_id}: {e}");
        outcome.apply_failures.push(format!("fail:{task_id}"));
    } else {
        warn!("conductor: verify {task_id} → Failed (run {run_id}): {reason}");
        outcome.failed.push(task_id.to_string());
    }
}

/// The durable `gate_status` token a [`CoordGateError`] is recorded as:
/// [`GATE_STATUS_COORD_UNREACHABLE`] when the runner could not ask coord at all
/// (no credential, dead transport, a 401/403/5xx), [`GATE_STATUS_COORD_ERROR`]
/// when coord answered and refused the call or gave no verdict. Both mean "no
/// answer about this row".
fn coord_block_token(err: &CoordGateError) -> &'static str {
    if err.is_unreachable() {
        GATE_STATUS_COORD_UNREACHABLE
    } else {
        GATE_STATUS_COORD_ERROR
    }
}

/// Persist the typed coord block on a subtask, keeping whatever `gate_id` the
/// row has (a registered gate resumes polling once coord is back; an
/// unregistered one is re-registered — `needs_gate_registration` still holds).
/// Idempotent: a row already carrying THIS token is not rewritten, while a row
/// carrying the OTHER one is corrected, so the operator never reads "pair this
/// runner" about a coord that is answering.
///
/// A write that FAILS here is the `E:` mechanism's own justifying case — the
/// durable marker for "no coord answer" cannot be written because the durable
/// store is what is failing — so it is recorded in the [`TickOutcome`] instead.
/// Without it the row keeps whatever `gate_status` it had (usually none), so an
/// unregistered row registers a NEW coord gate every tick and a polled one is
/// read as legitimately waiting, with nothing anywhere saying the run cannot
/// move.
async fn record_coord_block(
    pg: &Arc<PgDb>,
    run_id: Uuid,
    subtask: &Subtask,
    token: &str,
    outcome: &mut TickOutcome,
) {
    if subtask.gate_status.as_deref() == Some(token) {
        return;
    }
    if let Err(e) = pg
        .set_subtask_gate(
            run_id,
            &subtask.task_id,
            subtask.gate_id.as_deref(),
            Some(token),
        )
        .await
    {
        warn!("apply_tick: persist {token} for {}: {e}", subtask.task_id);
        outcome
            .apply_failures
            .push(format!("gate_persist:{}", subtask.task_id));
    }
}

/// Clear a typed coord block after a call that DID get an answer, on a path
/// that writes no `gate_status` of its own (the DriftVerdict read; the gate
/// paths clear it by writing the polled/registered status). A no-op on a row
/// that carries no block.
///
/// Without this a row tagged while the runner was unpaired kept the token
/// forever once it was paired: the row stayed in the stall fingerprint, and the
/// eventual stall reason pointed the operator at pairing while coord was up.
async fn clear_coord_block(
    pg: &Arc<PgDb>,
    run_id: Uuid,
    subtask: &Subtask,
    outcome: &mut TickOutcome,
) {
    let Some(stale) = coord_block(subtask) else {
        return;
    };
    if let Err(e) = pg
        .set_subtask_gate(run_id, &subtask.task_id, subtask.gate_id.as_deref(), None)
        .await
    {
        // The row keeps a coord block coord has just DISPROVED, which is worse
        // than an unrecorded one: the stall reason would point the operator at
        // coord while coord is answering.
        warn!("apply_tick: clear {stale} for {}: {e}", subtask.task_id);
        outcome
            .apply_failures
            .push(format!("gate_persist:{}", subtask.task_id));
    }
}

// ============================================================================
// Run exit — the terminal outcome written to `orchestration.runs`
// ============================================================================

/// The terminal outcome of a conductor run, and the ONLY thing that may end
/// the run loop. Every variant is written to `orchestration.runs.status` (+
/// `status_reason`) through [`finish_run`] before the loop returns, so the
/// durable row and the in-memory [`LoopPhase`] can never disagree about
/// whether a run is still running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunExit {
    /// Every subtask `Completed` and nothing un-harvested.
    Complete,
    /// A hard error (a DAG cycle, or the DESIGN bootstrap failing before a
    /// single subtask existed), or a finished run with a row that did not
    /// complete ([`RunExit::for_finished`]). `reason` says which.
    Failed { reason: String },
    /// The stall detector fired over an unchanged actionable fingerprint.
    /// `reason` names the pattern and any subtasks blocked on coord.
    Stalled { reason: String },
}

impl RunExit {
    /// `orchestration.runs.status` token for a completed run.
    pub const STATUS_COMPLETE: &'static str = "complete";
    /// `orchestration.runs.status` token for a failed run.
    pub const STATUS_FAILED: &'static str = "failed";
    /// `orchestration.runs.status` token for a stalled run.
    pub const STATUS_STALLED: &'static str = "stalled";

    /// The exit for a run whose rows are all terminal. `Complete` only when
    /// every row `Completed`; any `Failed`/`Canceled` row makes the run
    /// `failed`, with a reason naming each such row and why it ended. Writing
    /// `complete` over failed rows was an honesty defect in the durable row,
    /// and the dependency cascade (P1-3) makes that shape common (plan
    /// `2026-09-23-conductor-e2e-phase1-defects`, Phase 3).
    ///
    /// ROOT failures are listed first — a row that failed for its own reason,
    /// before the rows the dependency cascade failed after it — so the cause
    /// leads the sentence however long the cascade was.
    pub fn for_finished(subtasks: &[Subtask]) -> Self {
        let mut unsuccessful: Vec<(bool, String)> = subtasks
            .iter()
            .filter(|s| matches!(s.state, SubtaskState::Failed | SubtaskState::Canceled))
            .map(|s| {
                let cascaded = s
                    .state_reason
                    .as_deref()
                    .is_some_and(|r| r.starts_with("dependency "));
                let line = match s.state_reason.as_deref() {
                    Some(r) => format!("{} {}: {r}", s.task_id, s.state.as_str()),
                    None => format!("{} {}", s.task_id, s.state.as_str()),
                };
                (cascaded, line)
            })
            .collect();
        // Stable: within each group the rows keep their persisted order.
        unsuccessful.sort_by_key(|(cascaded, _)| *cascaded);
        let unsuccessful: Vec<String> = unsuccessful.into_iter().map(|(_, l)| l).collect();
        if unsuccessful.is_empty() {
            return RunExit::Complete;
        }
        RunExit::Failed {
            reason: format!(
                "{} of {} subtask(s) did not complete: {}",
                unsuccessful.len(),
                subtasks.len(),
                unsuccessful.join("; ")
            ),
        }
    }

    /// A fatal tick error (today: the DAG cycle `topo_order` surfaces).
    pub fn failed(reason: impl Into<String>) -> Self {
        RunExit::Failed {
            reason: reason.into(),
        }
    }

    /// The DESIGN bootstrap failed, so the run has no subtasks to drive. The
    /// run is `failed` with the design error — never "complete on zero
    /// subtasks", which is what ticking an empty run to done would say.
    pub fn design_failed(error: impl std::fmt::Display) -> Self {
        RunExit::Failed {
            reason: format!("DESIGN bootstrap failed: {error}"),
        }
    }

    /// The stall watch fired. `blocked_on_coord` (from the tick's plan) is
    /// folded into the reason so the row names the rows that did not move; the
    /// evidence itself carries the fingerprint, whose `C:<token>:` entries say
    /// WHICH coord failure each one hit.
    pub fn stalled(evidence: impl std::fmt::Display, blocked_on_coord: &[String]) -> Self {
        let mut reason = format!("Stall detected: {evidence}");
        if !blocked_on_coord.is_empty() {
            reason.push_str(&format!(
                "; blocked on coord: {}",
                blocked_on_coord.join(", ")
            ));
        }
        RunExit::Stalled { reason }
    }

    /// The `orchestration.runs.status` token this exit writes.
    pub fn status(&self) -> &'static str {
        match self {
            RunExit::Complete => Self::STATUS_COMPLETE,
            RunExit::Failed { .. } => Self::STATUS_FAILED,
            RunExit::Stalled { .. } => Self::STATUS_STALLED,
        }
    }

    /// The `orchestration.runs.status_reason` this exit writes (`None` for a
    /// completed run).
    pub fn reason(&self) -> Option<&str> {
        match self {
            RunExit::Complete => None,
            RunExit::Failed { reason } | RunExit::Stalled { reason } => Some(reason),
        }
    }

    /// The live [`LoopPhase`] mirroring this exit for the status strip. There
    /// is no `Stalled` phase in the shared enum; a stall is an `Error` whose
    /// reason is carried in `LoopState::error` (and durably in `status_reason`).
    pub fn loop_phase(&self) -> LoopPhase {
        match self {
            RunExit::Complete => LoopPhase::Complete,
            RunExit::Failed { .. } | RunExit::Stalled { .. } => LoopPhase::Error,
        }
    }
}

/// What a fired [`StallWatch`] saw: the stuck rows, the reasons, and how long
/// the longest-stuck row has been continuously stuck. This is the whole stall
/// verdict — a run is stalled when a row the reconciler cannot move has been
/// stuck for `stall_after_secs` of wall clock, and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallEvidence {
    /// The reason entries of the stuck set (see [`stall_fingerprint`]).
    pub fingerprint: String,
    /// The keys that have been stuck for the full window — the rows that fired.
    pub stuck_keys: Vec<String>,
    /// Wall-clock seconds the longest-stuck of those has been continuously
    /// stuck.
    pub unchanged_for_secs: i64,
}

impl std::fmt::Display for StallEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} stuck for {}s: {}",
            self.stuck_keys.join(","),
            self.unchanged_for_secs,
            self.fingerprint
        )
    }
}

/// Wall-clock stall accounting over the conductor's own fingerprint — the ONE
/// rule that may write a run `stalled`.
///
/// It replaces the shared [`StallDetector`](super::stall_detector::StallDetector)
/// here, which the conductor was feeding a `None` output hash: that made three
/// of its five arms count TICKS rather than unchanged state (its no-progress arm
/// fired on the 3rd record, its timeout arm measured from construction and never
/// reset, its step-limit arm counted 100 records of any kind), so the effective
/// verdict was "~20 s of anything the fingerprint mentions". A conductor tick is
/// 5 s and a worker's own recovery deadline is 90 s; a stall rule must be sized
/// against the second, not the first. The shared detector stays where it fits —
/// `loop_engine`'s workflow/pipeline loops, whose actions really are discrete
/// repeated steps.
///
/// Its cross-tick memory is rebuilt from empty on restart (the worst case is that
/// the windows restart, which errs toward NOT declaring a stall).
///
/// **It tracks each stuck row SEPARATELY, and there is no run-wide progress
/// veto.** Both properties exist because a single run-wide window is maskable:
/// with one window over the whole set, a run where row X is permanently stuck
/// and row Y keeps moving resets the window every time Y moves, so X never
/// accumulates a second — which is the defect this phase exists to remove,
/// re-created one level up. Per-row continuity needs no progress term at all:
/// [`stall_fingerprint`] already excludes everything that is legitimately
/// waiting, so a row that stays in it for the whole window is stuck whatever
/// the rest of the run is doing, and a row that gets unstuck simply leaves the
/// set.
#[derive(Debug, Default)]
pub struct StallWatch {
    /// Per stuck key, the epoch second it has been CONTINUOUSLY stuck since.
    /// A key absent from a tick's fingerprint is dropped, so re-appearing
    /// restarts its window.
    seen_since: HashMap<String, i64>,
    /// Per key stuck for a reason of its own, the epoch second since which that has
    /// been so without a break. Dropped as soon as the key only waits, for coord or
    /// for a slot.
    own_since: HashMap<String, i64>,
    /// The stuck-key set [`tick_exit`]'s in-flight-worker guard last ANNOUNCED
    /// it was holding the run open on, or `None` when the guard is not
    /// currently holding it open.
    ///
    /// The guard's condition is an ordinary one — one long-running worker plus
    /// one row behind a fleet bound held by peers is a normal busy box — and
    /// it is re-evaluated every 5 s tick, so an unconditional `warn!` there is
    /// hours of identical lines. This is what makes it edge-triggered: it
    /// announces the TRANSITION into holding open, and any later change of
    /// WHICH rows it is holding open for, and says nothing in between.
    held_open_for: Option<Vec<String>>,
    /// How many times the guard has ANNOUNCED, i.e. how many `warn!` lines it
    /// has emitted. Test-only, because "it warns once rather than every tick"
    /// is a claim about a count and nothing else in the struct records one —
    /// `held_open_for` cannot distinguish "not re-announced" from
    /// "re-announced with the same value".
    #[cfg(test)]
    held_open_announcements: u32,
}

/// The three stall windows [`StallWatch::observe`] selects between, NAMED.
///
/// They used to be three adjacent positional `i64` parameters. Swapping two of
/// them compiles silently; [`OrchestrationRunConfig::default`] gives the coord
/// and transient windows the same 1800 s value, so production could not detect
/// the swap either; and the only asymmetric pair is `row` against the other
/// two, which a caller reaching for "the window" gets wrong in exactly the
/// direction that ends healthy runs. Named fields make the class unspellable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StallWindows {
    /// The row-sized default: a row stuck for a reason of its own.
    pub row: i64,
    /// A row whose ONLY reasons are coord blocks.
    pub coord: i64,
    /// A row whose ONLY reasons are transient dispatch refusals.
    pub transient: i64,
}

impl StallWindows {
    /// The windows a run is configured with.
    pub fn from_config(config: &OrchestrationRunConfig) -> Self {
        Self {
            row: config.stall_after_secs,
            coord: config.coord_block_stall_after_secs,
            transient: config.transient_stall_after_secs,
        }
    }
}

impl StallWatch {
    /// Observe one tick. Returns evidence once ANY single key has been stuck for
    /// its own window without interruption. Three windows, selected per key by
    /// the reasons that key carries:
    ///
    /// - [`StallWindows::coord`] for a key whose ONLY reasons are coord blocks
    ///   ([`StallFingerprint::coord_only_keys`]);
    /// - [`StallWindows::transient`] for a key whose ONLY reasons are transient
    ///   dispatch refusals ([`StallFingerprint::transient_only_keys`]);
    /// - [`StallWindows::row`] for every other key.
    ///
    /// The two long windows are for conditions that are FLEET-WIDE rather than
    /// properties of the row — coord not answering, the fan-out bound being
    /// occupied by peers — which every affected row observes at once and none
    /// can influence. The two classes are mutually exclusive by construction
    /// (a key's entries all share one prefix or it takes the default), so the
    /// order of the first two arms is immaterial.
    ///
    /// The two long windows run off ONE continuity memory: a key's `seen_since`
    /// is set on the tick it ENTERS the stuck set and survives every later tick
    /// it is present for, whichever class it carries then. So a row whose reason
    /// keeps changing is still bounded, by a long window.
    ///
    /// The row-sized window is measured from [`Self::own_since`] instead, which
    /// leaves out what the key waited for coord or for a slot before. Measured
    /// from the start of that wait, a row that had waited longer than this window
    /// ended the run the moment it was no longer waiting: one failed write after
    /// an outage did it, and so did the `R:` of the very dispatch that succeeded
    /// at last, whose worker was then orphaned.
    pub fn observe(
        &mut self,
        fingerprint: &StallFingerprint,
        now: i64,
        windows: StallWindows,
    ) -> Option<StallEvidence> {
        let keys = fingerprint.keys();
        let coord_only = fingerprint.coord_only_keys();
        let transient_only = fingerprint.transient_only_keys();
        // Drop anything no longer stuck — that row moved, so its window is over.
        self.seen_since.retain(|k, _| keys.contains(k));
        self.own_since.retain(|k, _| {
            keys.contains(k) && !coord_only.contains(k) && !transient_only.contains(k)
        });
        let mut fired: Vec<(String, i64)> = Vec::new();
        for key in &keys {
            let seen_since = *self.seen_since.entry(key.clone()).or_insert(now);
            let (since, window) = if coord_only.contains(key) {
                (seen_since, windows.coord)
            } else if transient_only.contains(key) {
                (seen_since, windows.transient)
            } else {
                let own_since = *self.own_since.entry(key.clone()).or_insert(now);
                (own_since, windows.row)
            };
            let stuck_for = now - since;
            if stuck_for >= window {
                fired.push((key.clone(), stuck_for));
            }
        }
        if fired.is_empty() {
            return None;
        }
        let unchanged_for_secs = fired.iter().map(|(_, s)| *s).max().unwrap_or(0);
        let mut stuck_keys: Vec<String> = fired.into_iter().map(|(k, _)| k).collect();
        stuck_keys.sort();
        Some(StallEvidence {
            fingerprint: fingerprint.evidence(),
            stuck_keys,
            unchanged_for_secs,
        })
    }

    /// Record that the in-flight-worker guard is holding the run open on
    /// `stuck_keys`, returning `true` when that is news — the first tick of a
    /// hold, or a change to the set being held open for. See
    /// [`Self::held_open_for`].
    fn announce_held_open(&mut self, stuck_keys: &[String]) -> bool {
        if self.held_open_for.as_deref() == Some(stuck_keys) {
            return false;
        }
        self.held_open_for = Some(stuck_keys.to_vec());
        #[cfg(test)]
        {
            self.held_open_announcements += 1;
        }
        true
    }

    /// The guard is not holding the run open this tick, so the next hold is a
    /// fresh episode and announces itself.
    fn clear_held_open(&mut self) {
        self.held_open_for = None;
    }

    /// The keys currently under watch, sorted (diagnostics + tests).
    pub fn watching(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.seen_since.keys().cloned().collect();
        keys.sort();
        keys
    }
}

/// Decide whether this tick ENDS the run. Pure over the plan, the tick's APPLIED
/// [`TickOutcome`] and the watch's memory, so tests drive it tick by tick:
///
/// - a fatal plan (a DAG cycle) → [`RunExit::Failed`] with the error;
/// - any single stuck row held for `config.stall_after_secs` → [`RunExit::Stalled`]
///   with the evidence (and the coord-blocked rows).
///
/// It runs AFTER `apply_tick`, not before, because the outcome is what decides
/// whether the tick moved anything — see [`TickOutcome`]. The outcome also
/// CONTRIBUTES fingerprint entries: an `E:<op>:<task_id>` for every side effect
/// that was attempted and did not land. That is the one stuck shape a durable
/// per-row marker cannot record (when the row write is what is failing, so is
/// the marker), so it is carried in memory instead, and because the same failure
/// recurs every tick the entry is stable and accumulates exactly like any other.
/// It also RE-CLASSIFIES rows: a side effect that failed transiently
/// ([`TickOutcome::transient_failures`]) has its whole row replaced by a single
/// `T:<task_id>` — `remove_key` first, so the `R:` this tick pushed goes, then
/// the `T:` — which puts the row on the long
/// [`OrchestrationRunConfig::transient_stall_after_secs`] window instead of the
/// row-sized default. It is no longer REMOVED: an exemption is only sound while
/// the transient condition clears, and one that never did left the run
/// unbounded and invisible to this function entirely.
///
/// A row that coord ANSWERED or that STARTED this tick ([`TickOutcome::answered`],
/// [`TickOutcome::dispatched`]) is removed. The plan counted it as stuck before the
/// call was made, and the run must not end in the very tick in which the wait does.
///
/// A tick whose only "no progress" is legitimate waiting — a working worker, an
/// open gate, a dependency that can still be satisfied, a saturated concurrency
/// cap — contributes NO fingerprint entry at all, so a healthy run can never be
/// written `stalled`. A fleet fan-out bound that is momentarily full is the one
/// case that contributes an entry and is still forgiven: it is forgiven by the
/// SIZE of its window (30 minutes, far above ordinary contention) rather than
/// by exclusion, so that a bound which never frees is eventually named.
///
/// One further refusal, the in-flight guard: a run is NOT ended on coord blocks
/// or transient dispatch refusals ALONE while it still has live workers. A
/// stall exit is terminal and the reconciler RETURNS, so it orphans every
/// session the run spawned (`finish_run` touches no session); doing that to
/// three healthy workers because a fourth row's gate poll cannot reach coord
/// trades the whole run for a diagnosis. The transient arm is in the guard on
/// the ORPHANING argument and nothing else — see
/// [`TickPlan::in_flight_workers`] for why "the bound will free when these
/// workers finish" is not available as a second reason, the bound being
/// fleet-wide. The defect the transient window exists to catch is a run with
/// NOTHING live and a row that never clears, and in that state the guard does
/// not hold.
///
/// The guard's `warn!` is EDGE-TRIGGERED ([`StallWatch::announce_held_open`]):
/// it speaks on the transition into holding open and on any change of the
/// held-open set, and `debug!`s in between. Since the transient arm joined it
/// the guard's condition is an ordinary one — one live worker beside one row
/// queued behind a peer-held bound — re-evaluated every tick, so an
/// unconditional line here is hours of identical output.
///
/// The guard does not wedge in any case the reconciler can observe, but the
/// bound is weaker than "every `Working` row times out". A `Working` row is
/// bounded by [`OrchestrationRunConfig::working_silence_secs`] OR by the §5
/// recovery deadlines, whichever reaches it first — and neither is guaranteed
/// to: the silence deadline measures from `SignalSource::last_activity`, which
/// every emitted CLI line resets, and the §5 deadlines fire only from
/// `ReadyIdle`/`Gone`. So a worker that is wedged but still CHATTY resets its
/// own deadline forever, and with coord unreachable at the same time the run
/// holds open instead of stalling at `coord_block_stall_after_secs`.
///
/// That is deliberately the safer of the two failure modes — a stall exit is
/// terminal and orphans the sessions, while holding open leaves them reachable
/// — and `stop_orchestration_run` still ends the run. Note the warning is
/// EDGE-TRIGGERED (see `announce_held_open`): it fires when the hold starts and
/// when the held-open set changes, NOT every tick, so the absence of a fresh
/// line is not evidence the run stopped being held open. `apply_tick`'s
/// per-tick summary carries `waiting-for-a-slot=<rows>` if you need the live
/// view. In
/// every case where a `Working` row DOES reach a deadline, the in-flight set
/// drains on its own, and because the window keeps accumulating underneath the
/// guard, the stall fires the moment it does.
pub fn tick_exit(
    plan: &TickPlan,
    outcome: &TickOutcome,
    watch: &mut StallWatch,
    now: i64,
    config: &OrchestrationRunConfig,
) -> Option<RunExit> {
    if let Some(fatal) = &plan.fatal {
        return Some(RunExit::failed(fatal.clone()));
    }
    let mut fingerprint = plan.stall_fingerprint.clone();
    // The plan is from before this tick: a row that coord has answered or that has
    // started since is not stuck. That comes before the failures of this tick, because
    // a row whose answer could not be written is stuck, on its own account.
    for tid in outcome.answered.iter().chain(&outcome.dispatched) {
        fingerprint.remove_key(tid);
    }
    for failure in &outcome.apply_failures {
        // `<op>:<task_id>` — the key is the row, so a row that fails a dispatch
        // one tick and a state write the next is continuously stuck, not two
        // half-windows.
        let task_id = failure.split_once(':').map(|(_, t)| t).unwrap_or(failure);
        fingerprint.push(task_id.to_string(), format!("E:{failure}"));
    }
    // ...and a row whose only failure was transient is waiting rather than
    // stuck, so it is RE-CLASSIFIED rather than dropped. Remove-then-push, and
    // the order is load-bearing: the row is `R:`-fingerprinted too (this tick
    // decided to dispatch it) and the removal is the only thing that clears it,
    // which is what leaves the row carrying `T:` alone so
    // `transient_only_keys` puts it on the long window. Leaving the `R:` behind
    // would time the row on the 300 s default and stall the run on exactly the
    // condition the long window exists to forgive; dropping the key outright —
    // what this used to do — took the row out of the stuck set forever, so a
    // transient condition that never cleared could never end the run.
    for tid in &outcome.transient_failures {
        fingerprint.remove_key(tid);
        fingerprint.push(tid.clone(), format!("T:{tid}"));
    }
    let Some(evidence) = watch.observe(&fingerprint, now, StallWindows::from_config(config)) else {
        watch.clear_held_open();
        return None;
    };
    // The plan does not know of a worker that has started in this very tick.
    let live: Vec<&str> = plan
        .in_flight_workers
        .iter()
        .chain(&outcome.dispatched)
        .map(String::as_str)
        .collect();
    if !live.is_empty() {
        let coord_only = fingerprint.coord_only_keys();
        let transient_only = fingerprint.transient_only_keys();
        if evidence
            .stuck_keys
            .iter()
            .all(|k| coord_only.contains(k) || transient_only.contains(k))
        {
            // EDGE-TRIGGERED. The guard now holds on `coord_only OR
            // transient_only`, and the transient arm makes its condition an
            // ordinary one: one long-running worker beside one row queued
            // behind a fleet bound held by peers satisfies it, for as long as
            // the worker lasts. Unconditional, that is this `warn!` every 5 s
            // for hours. The transition and any change of the held-open set
            // are the information; the repetition is not.
            let message = format!(
                "holding the run OPEN despite {} — every stuck row is blocked on coord or \
                 queued behind the fleet fan-out bound, and {} worker(s) are still live \
                 ({}). Neither alone ends a run with work in flight; the window keeps \
                 running underneath.",
                evidence,
                live.len(),
                live.join(",")
            );
            if watch.announce_held_open(&evidence.stuck_keys) {
                warn!("conductor: {message}");
            } else {
                debug!("tick_exit: {message}");
            }
            return None;
        }
    }
    watch.clear_held_open();
    let mut blocked_on_coord = plan.blocked_on_coord.clone();
    blocked_on_coord
        .retain(|tid| !outcome.answered.contains(tid) || outcome.no_verdict.contains(tid));
    Some(RunExit::stalled(evidence, &blocked_on_coord))
}

/// Write a run's terminal outcome — the durable row FIRST (`status` +
/// `status_reason` through [`PgDb::set_run_status_if_running`]), then the
/// in-memory loop state the status strip reads while the process lives. This is
/// the single exit path of [`run_orchestration`]; a `return` from the loop that
/// bypasses it leaves the row lying `running`, which is the defect this exists
/// to close.
///
/// It can only close it for an exit the reconciler REACHES: a killed or crashed
/// runner never runs this. The row it left behind reads `running` until the
/// same instance boots again and its boot sweep relaunches the run (module
/// docs, step 7).
///
/// The write is CONDITIONAL on the row still reading `running`, the same guard
/// `stop_orchestration_run` uses and for the mirror-image reason. The two
/// writers race one tick wide: the operator presses Stop, the row moves
/// `running → stopped`, and the reconciler — already mid-tick with its exit
/// decided — would overwrite that with `stalled`/`complete`. Whoever leaves
/// `running` first wins, and the loser says so instead of clobbering.
async fn finish_run(pg: &Arc<PgDb>, loop_state: &SharedLoopState, run_id: Uuid, exit: RunExit) {
    match &exit {
        RunExit::Complete => info!("conductor: run {run_id} complete — every subtask completed"),
        RunExit::Failed { reason } => error!("conductor: run {run_id} failed: {reason}"),
        RunExit::Stalled { reason } => warn!("conductor: run {run_id} stalled: {reason}"),
    }
    match pg
        .set_run_status_if_running(run_id, exit.status(), exit.reason())
        .await
    {
        Ok(true) => {}
        Ok(false) => warn!(
            "conductor: run {run_id} was stopped out from under the reconciler; keeping \
             `stopped` rather than writing status={}",
            exit.status()
        ),
        Err(e) => error!(
            "conductor: run {run_id} could not persist status={} (row still reads running): {e}",
            exit.status()
        ),
    }
    let mut st = loop_state.lock().await;
    st.error = exit.reason().map(str::to_string);
    st.phase = exit.loop_phase();
    st.running = false;
}

/// Store a read DriftVerdict on a verify subtask's artifact under
/// `artifact.artifacts["drift_verdict"]` (contract §4), preserving any existing
/// artifact body. Persists via `write_subtask_artifact` (the same JSONB column).
async fn store_drift_verdict(
    pg: &Arc<PgDb>,
    run_id: Uuid,
    subtask: &Subtask,
    subspace: &str,
    drift_class: &str,
) -> Result<(), String> {
    let mut report = subtask
        .artifact
        .clone()
        .unwrap_or_else(default_verify_report);
    let verdict = serde_json::json!({
        "subspace": subspace,
        "drift_class": drift_class,
        "no_drift": drift_class.eq_ignore_ascii_case("none"),
    });
    report
        .artifacts
        .insert(DRIFT_VERDICT_ARTIFACT_KEY.to_string(), verdict);
    pg.write_subtask_artifact(run_id, &subtask.task_id, &report)
        .await
}

/// A minimal `CompletionReport` for a verify subtask that completed its worker
/// run but somehow lost its artifact (defensive — the §5 guard usually means
/// `artifact` is `Some`, but a verdict store must never panic on `None`).
fn default_verify_report() -> crate::database::pg::completion_reports::CompletionReport {
    crate::database::pg::completion_reports::CompletionReport {
        summary_md: "Digital-Twin DriftVerdict verify".to_string(),
        deliverables: vec![],
        breaking_changes: vec![],
        follow_ups: vec![],
        artifacts: std::collections::HashMap::new(),
    }
}

/// On a DRIFT verdict, splice (idempotently) a remediation subtask + a re-verify
/// subtask via the SHARED `splice_org_chart` path with `produced_by = verify
/// task_id` (so the splice is the same monotonic-growth operation Phase 4 uses).
///
/// - `remediate-<verify>` depends on the verify subtask: it does the corrective
///   work for the observed drift class.
/// - `reverify-<verify>` depends on the remediation: it re-reads the DriftVerdict
///   for the same sub-space (its `expected_output` is a fresh drift-verify
///   string), closing the loop, for at most [`MAX_DRIFT_REMEDIATION_ROUNDS`].
///   Idempotent: a re-tick re-splices 0 (the `(run_id, task_id)` rows already
///   exist).
async fn splice_drift_remediation(
    pg: &Arc<PgDb>,
    run_id: Uuid,
    verify: &Subtask,
    subspace: &str,
    drift_class: &str,
    seen: &str,
) -> Result<u64, String> {
    let remediate_id = format!("{REMEDIATION_PREFIX}{}", verify.task_id);
    let seeds = vec![
        OrgChartSeed {
            id: remediate_id.clone(),
            title: format!("Remediate {subspace} drift ({drift_class})"),
            brief: format!(
                "The Digital-Twin DriftVerdict for sub-space `{subspace}` reported drift ({seen}) \
                 after verify `{}`. Investigate and remediate the declared-vs-actual drift so the \
                 next DriftVerdict shows no drift.",
                verify.task_id
            ),
            phase: verify.phase.clone(),
            // `splice_org_chart` appends the producing parent (the verify) as a
            // dependency automatically (produced_by wiring), so the remediation
            // depends on the verify subtask.
            depends_on: vec![],
            expected_output: format!(
                "the {subspace} drift is remediated (the corrective change is applied)"
            ),
            repo: verify.repo.clone(),
            emits_subtasks: false,
        },
        OrgChartSeed {
            id: reverify_id(&verify.task_id),
            title: format!("Re-verify {subspace} DriftVerdict"),
            brief: format!(
                "Re-read the Digital-Twin DriftVerdict for sub-space `{subspace}` after the \
                 remediation and confirm it now shows no drift."
            ),
            phase: verify.phase.clone(),
            // Depends on the remediation (a cross-edge the seed declares). The
            // verify-parent dep is added by `splice_org_chart` on top.
            depends_on: vec![remediate_id],
            expected_output: format!("DriftVerdict shows no drift subspace={subspace}"),
            repo: verify.repo.clone(),
            emits_subtasks: false,
        },
    ];
    super::org_chart::splice_org_chart(pg, run_id, &seeds, Some(verify.task_id.as_str())).await
}

/// The live conductor background task. Stateless over the ledger: each tick
/// reloads ALL rows and re-derives everything (statelessness / resume).
///
/// Drives the run to terminal state. Every exit but an operator stop goes
/// through [`finish_run`], which writes `orchestration.runs.status` +
/// `status_reason` (`complete` / `failed` / `stalled`) before updating the
/// [`SharedLoopState`] phase for the status surface. (A stop is written as
/// `stopped` by `loop_engine::stop_orchestration_run`, the one that sends the
/// signal.)
///
/// ## Phase 6 restart re-attach (gate durability)
///
/// The conductor holds NO gate state in memory. A subtask's gate association is
/// the durable `gate_id` + `gate_status` columns; on EVERY tick the observe step
/// (`list_subtasks`) re-reads them, and `compute_tick`'s [`gate_blocked_subtasks`]
/// re-derives every `Submitted` row with a non-null `gate_id` whose status is not
/// `cleared`/`failed` as blocked-on-gate and re-polls it (`to_poll_gate`). So a
/// kill+restart mid-wait resumes polling the SAME coord gate without
/// re-registering it (the gate row is the single source of truth) — exactly the
/// statelessness invariant Phase 3 established, extended to gates.
#[allow(clippy::too_many_arguments)]
pub async fn run_orchestration<D: Dispatcher, S: SignalSource, G: CoordGateClient>(
    loop_state: SharedLoopState,
    run_id: Uuid,
    pg: Arc<PgDb>,
    dispatcher: D,
    signals: S,
    gate_client: G,
    mut config: OrchestrationRunConfig,
    mut stop_rx: watch::Receiver<bool>,
) {
    info!(
        "conductor: run {run_id} starting (cap={}, tick={}s)",
        config.concurrency_cap, config.tick_interval_secs
    );

    // Bounds the process-global `DRAIN_DEFER_LOG` to LIVE runs. RAII rather
    // than a call before each `return`, because this function leaves by three
    // of them — the stop channel, `done`, `tick_exit` — plus an unwind, and
    // the ordinary way a DRAINED run ends is with rows still deferred, so the
    // `apply_tick` arms that call `clear` are exactly the ones that do not
    // fire on the run that leaks.
    let _drain_defer_guard = DrainDeferRunGuard(run_id);

    // Stall watch — fires only on the conductor's OWN stuck-state fingerprint,
    // and only after it has held unchanged for `stall_after_secs` of wall
    // clock. Never on legitimate waiting (a working worker, an open gate, an
    // unmet dep, a saturated cap all produce no fingerprint entry at all).
    let mut stall_watch = StallWatch::default();

    // The ONLY cross-tick memory (recovery debounce timers; rebuilt on restart).
    let mut timers = ReadyIdleTimers::default();
    let mut tick: u32 = 0;

    loop {
        if *stop_rx.borrow() {
            info!("conductor: run {run_id} stopped by signal");
            // Record the stop HERE, not only at the door that sent it:
            // `stop_all_loops` and `stop_loop_by_id` signal this loop and write
            // nothing, and a row left `running` is one the boot sweep
            // relaunches on the next start (Phase 2 of
            // `2026-09-23-conductor-e2e-phase1-defects`). Conditional, so a
            // terminal verdict already written — or `stop_orchestration_run`'s
            // own identical write — is never overwritten.
            if let Err(e) = pg
                .set_run_status_if_running(run_id, "stopped", Some("stop requested"))
                .await
            {
                warn!("conductor: run {run_id} could not record its stop: {e}");
            }
            let mut st = loop_state.lock().await;
            st.phase = LoopPhase::Stopped;
            st.running = false;
            return;
        }
        tick += 1;

        // observe — reload ALL rows (no in-memory carry-over).
        {
            let mut st = loop_state.lock().await;
            st.phase = LoopPhase::Reconciling;
            st.current_iteration = tick;
        }
        let subtasks = match pg.list_subtasks(run_id).await {
            Ok(rows) => rows,
            Err(e) => {
                error!("conductor: run {run_id} list_subtasks failed: {e}");
                sleep_or_stop(&config, &mut stop_rx).await;
                continue;
            }
        };

        // Refresh the registry's declared parallel fan-out bound for THIS tick.
        // Served clause `agent-spawn-authorization`: "Parallel fan-out: bound
        // declared up front (registry default 15)." It is re-read rather than
        // captured at run start so a user changing it mid-run takes effect, and
        // it is folded into the dispatch cap below (never carried in memory as
        // an in-flight count, which is what makes it leak-proof). Cache-backed
        // — one coord round-trip per registry TTL, not per tick.
        let refreshed_bound = crate::agent_authorization::current_fanout_bound(None).await;
        if config.fanout_bound != Some(refreshed_bound) {
            info!(
                "conductor: run {run_id} parallel fan-out bound {:?} → {refreshed_bound} \
                 (effective dispatch cap {})",
                config.fanout_bound,
                config
                    .concurrency_cap
                    .min(refreshed_bound.max(1) as usize)
                    .max(1)
            );
            config.fanout_bound = Some(refreshed_bound);
        }

        let now = Utc::now().timestamp();
        let plan = compute_tick(&subtasks, &signals, &mut timers, &config, now);

        // Surface dispatching phase when we are about to spawn workers.
        if !plan.to_dispatch.is_empty() {
            let mut st = loop_state.lock().await;
            st.phase = LoopPhase::DispatchingWorker;
        }
        if !plan.to_harvest.is_empty() {
            let mut st = loop_state.lock().await;
            st.phase = LoopPhase::Elaborating;
        }

        // Apply FIRST, then decide the exit from what actually landed. The
        // order is load-bearing: stall accounting reads the APPLIED outcome
        // (see `TickOutcome`), and a tick's intent — "we decided to dispatch
        // it", "we decided to poll that gate" — is not evidence anything moved.
        let outcome = match apply_tick(
            &plan,
            &subtasks,
            run_id,
            &pg,
            &dispatcher,
            &gate_client,
            &config,
            &mut timers,
        )
        .await
        {
            Ok(o) => o,
            Err(e) => {
                error!("conductor: run {run_id} apply_tick failed: {e}");
                TickOutcome::default()
            }
        };
        let summary = outcome.summary();
        if !summary.is_empty() {
            info!("conductor: run {run_id} tick {tick} applied: {summary}");
        }

        if outcome.done {
            // `done` read the persisted rows this tick started from, so they
            // carry every row's final state and reason.
            finish_run(&pg, &loop_state, run_id, RunExit::for_finished(&subtasks)).await;
            return;
        }

        // Fatal (DAG cycle) or stall (§3.5, over the stuck-rows-only
        // fingerprint; see `tick_exit`) ends the run — and is WRITTEN to the
        // run row before the loop returns, so the ledger says `failed` /
        // `stalled` with the reason rather than lying `running` forever.
        if let Some(exit) = tick_exit(&plan, &outcome, &mut stall_watch, now, &config) {
            finish_run(&pg, &loop_state, run_id, exit).await;
            return;
        }

        sleep_or_stop(&config, &mut stop_rx).await;
    }
}

/// Sleep the tick interval, returning early if the stop signal fires.
async fn sleep_or_stop(config: &OrchestrationRunConfig, stop_rx: &mut watch::Receiver<bool>) {
    let dur = Duration::from_secs(config.tick_interval_secs);
    tokio::select! {
        _ = tokio::time::sleep(dur) => {}
        _ = stop_rx.changed() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord_drain_state::DeferClass;
    use crate::database::pg::completion_reports::CompletionReport;
    use std::collections::HashMap as Map;
    use std::sync::Mutex as StdMutex;

    fn report() -> CompletionReport {
        CompletionReport {
            summary_md: "done".to_string(),
            deliverables: vec![],
            breaking_changes: vec![],
            follow_ups: vec![],
            artifacts: Map::new(),
        }
    }

    fn mk(task_id: &str, idx: i32, depends_on: &[&str], state: SubtaskState) -> Subtask {
        Subtask {
            task_id: task_id.to_string(),
            run_id: Uuid::nil(),
            idx,
            title: format!("t-{task_id}"),
            brief: "b".to_string(),
            phase: "implement".to_string(),
            repo: None,
            depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
            expected_output: "x".to_string(),
            emits_subtasks: false,
            state,
            task_run_id: None,
            artifact: None,
            produced_by: None,
            gate_id: None,
            gate_status: None,
            state_reason: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Scripted signal source keyed by task_run_id. Reports NO activity stamp —
    /// the conservative arm, where the `Working`-silence deadline measures from
    /// the first tick a row was seen `Working`. Use [`FakeActivity`] to script
    /// the output stamps that reset it.
    struct FakeSignals(Map<Uuid, WorkerSignal>);
    impl SignalSource for FakeSignals {
        fn signal(&self, task_run_id: Uuid) -> WorkerSignal {
            self.0
                .get(&task_run_id)
                .copied()
                .unwrap_or(WorkerSignal::Gone)
        }
        fn last_activity(&self, _task_run_id: Uuid) -> Option<i64> {
            None
        }
    }

    /// A signal source that also scripts the worker's OUTPUT stamp — the thing
    /// that distinguishes a busy mid-turn worker from a wedged one, since both
    /// sit at `WorkerSignal::Working` forever.
    struct FakeActivity {
        signal: WorkerSignal,
        activity: StdMutex<i64>,
    }
    impl FakeActivity {
        fn working(at: i64) -> Self {
            FakeActivity {
                signal: WorkerSignal::Working,
                activity: StdMutex::new(at),
            }
        }
        /// The worker emitted a line at `at`.
        fn emit(&self, at: i64) {
            *self.activity.lock().unwrap() = at;
        }
    }
    impl SignalSource for FakeActivity {
        fn signal(&self, _task_run_id: Uuid) -> WorkerSignal {
            self.signal
        }
        fn last_activity(&self, _task_run_id: Uuid) -> Option<i64> {
            Some(*self.activity.lock().unwrap())
        }
    }

    /// Records dispatch/reprompt calls; never spawns. Either side effect can be
    /// scripted to FAIL, which is what drives `apply_tick` down the arms that
    /// produce `apply_failures` / `transient_failures` — the arms every
    /// hand-built `TickOutcome` in this module skips over.
    #[derive(Default)]
    struct FakeDispatcher {
        dispatched: StdMutex<Vec<String>>,
        reprompted: StdMutex<Vec<Uuid>>,
        next_trid: StdMutex<Vec<Uuid>>,
        dispatch_err: StdMutex<Option<DispatchError>>,
        reprompt_err: StdMutex<Option<String>>,
    }
    impl FakeDispatcher {
        /// Every dispatch is ATTEMPTED and fails with `err`.
        fn dispatch_failing(err: DispatchError) -> Self {
            FakeDispatcher {
                dispatch_err: StdMutex::new(Some(err)),
                ..Default::default()
            }
        }
        /// Every re-prompt is ATTEMPTED and fails — the live shape is a CLI
        /// whose stdin write fails, which leaves the FSM at `Ready` because
        /// `send_user_message` only transitions AFTER the write.
        fn reprompt_failing(msg: &str) -> Self {
            FakeDispatcher {
                reprompt_err: StdMutex::new(Some(msg.to_string())),
                ..Default::default()
            }
        }
    }
    #[async_trait]
    impl Dispatcher for FakeDispatcher {
        async fn dispatch(&self, _run_id: Uuid, subtask: &Subtask) -> Result<Uuid, DispatchError> {
            self.dispatched
                .lock()
                .unwrap()
                .push(subtask.task_id.clone());
            if let Some(e) = self.dispatch_err.lock().unwrap().clone() {
                return Err(e);
            }
            let trid = self
                .next_trid
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(Uuid::new_v4);
            Ok(trid)
        }
        async fn reprompt(&self, task_run_id: Uuid, _message: &str) -> Result<(), String> {
            self.reprompted.lock().unwrap().push(task_run_id);
            if let Some(e) = self.reprompt_err.lock().unwrap().clone() {
                return Err(e);
            }
            Ok(())
        }
    }

    fn cfg() -> OrchestrationRunConfig {
        OrchestrationRunConfig::default()
    }

    // --- topo / readiness -------------------------------------------------

    #[test]
    fn linear_dag_only_root_ready_initially() {
        // A → B → C, all Submitted. Only A is ready.
        let rows = vec![
            mk("A", 0, &[], SubtaskState::Submitted),
            mk("B", 1, &["A"], SubtaskState::Submitted),
            mk("C", 2, &["B"], SubtaskState::Submitted),
        ];
        let order = topo_order(&rows).unwrap();
        let ready: Vec<_> = ready_subtasks(&rows, &order)
            .iter()
            .map(|s| s.task_id.clone())
            .collect();
        assert_eq!(ready, vec!["A".to_string()], "only the root is ready");
    }

    #[test]
    fn b_ready_only_after_a_completed() {
        let rows = vec![
            mk("A", 0, &[], SubtaskState::Completed),
            mk("B", 1, &["A"], SubtaskState::Submitted),
            mk("C", 2, &["B"], SubtaskState::Submitted),
        ];
        let order = topo_order(&rows).unwrap();
        let ready: Vec<_> = ready_subtasks(&rows, &order)
            .iter()
            .map(|s| s.task_id.clone())
            .collect();
        assert_eq!(
            ready,
            vec!["B".to_string()],
            "B ready once A Completed; C still blocked"
        );
    }

    #[test]
    fn cycle_is_fatal() {
        let rows = vec![
            mk("A", 0, &["C"], SubtaskState::Submitted),
            mk("B", 1, &["A"], SubtaskState::Submitted),
            mk("C", 2, &["B"], SubtaskState::Submitted),
        ];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert!(plan.fatal.is_some(), "a dependency cycle must be fatal");
    }

    // --- tick: dispatch + concurrency cap ---------------------------------

    #[test]
    fn first_tick_dispatches_only_root_in_linear_dag() {
        let rows = vec![
            mk("A", 0, &[], SubtaskState::Submitted),
            mk("B", 1, &["A"], SubtaskState::Submitted),
            mk("C", 2, &["B"], SubtaskState::Submitted),
        ];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(plan.to_dispatch, vec!["A".to_string()]);
        assert!(!plan.done);
    }

    #[test]
    fn concurrency_cap_limits_parallel_dispatch() {
        // 5 independent roots, cap = 2 → only 2 dispatched this tick.
        let rows = vec![
            mk("A", 0, &[], SubtaskState::Submitted),
            mk("B", 1, &[], SubtaskState::Submitted),
            mk("C", 2, &[], SubtaskState::Submitted),
            mk("D", 3, &[], SubtaskState::Submitted),
            mk("E", 4, &[], SubtaskState::Submitted),
        ];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let mut c = cfg();
        c.concurrency_cap = 2;
        let plan = compute_tick(&rows, &signals, &mut timers, &c, 0);
        assert_eq!(plan.to_dispatch.len(), 2, "cap limits dispatch to 2");
    }

    /// The served clause's declared parallel fan-out bound must actually bind
    /// on dispatch — this is where the registry's `fanout_bound` stops being
    /// decorative. It can only ever LOWER the run's own cap, and the surplus
    /// ready work stays queued (degrade to sequential) rather than failing.
    #[test]
    fn the_registry_fanout_bound_caps_dispatch() {
        struct Case {
            name: &'static str,
            concurrency_cap: usize,
            fanout_bound: Option<u32>,
            want_dispatched: usize,
        }

        let cases = [
            Case {
                name: "no resolved bound → only the run's own cap applies",
                concurrency_cap: 4,
                fanout_bound: None,
                want_dispatched: 4,
            },
            Case {
                name: "a lower registry bound caps the run",
                concurrency_cap: 4,
                fanout_bound: Some(2),
                want_dispatched: 2,
            },
            Case {
                name: "a higher registry bound never RAISES the run's cap",
                concurrency_cap: 2,
                fanout_bound: Some(15),
                want_dispatched: 2,
            },
            Case {
                name: "a bound of 1 is sequential, not a stall",
                concurrency_cap: 4,
                fanout_bound: Some(1),
                want_dispatched: 1,
            },
            Case {
                name: "a bound of 0 degrades to sequential, never to zero",
                concurrency_cap: 4,
                fanout_bound: Some(0),
                want_dispatched: 1,
            },
        ];

        for c in cases {
            let rows = vec![
                mk("A", 0, &[], SubtaskState::Submitted),
                mk("B", 1, &[], SubtaskState::Submitted),
                mk("C", 2, &[], SubtaskState::Submitted),
                mk("D", 3, &[], SubtaskState::Submitted),
                mk("E", 4, &[], SubtaskState::Submitted),
            ];
            let signals = FakeSignals(Map::new());
            let mut timers = ReadyIdleTimers::default();
            let mut cf = cfg();
            cf.concurrency_cap = c.concurrency_cap;
            cf.fanout_bound = c.fanout_bound;
            let plan = compute_tick(&rows, &signals, &mut timers, &cf, 0);
            assert_eq!(
                plan.to_dispatch.len(),
                c.want_dispatched,
                "case: {}",
                c.name
            );
            // Never a failure: the surplus stays queued for a later tick.
            assert!(plan.to_fail.is_empty(), "case: {}", c.name);
            assert!(!plan.done, "case: {}", c.name);
        }
    }

    #[test]
    fn cap_accounts_for_in_flight_workers() {
        // 1 Working (in-flight), 3 ready roots, cap 3 → only 2 slots free.
        let trid = Uuid::new_v4();
        let mut working = mk("W", 0, &[], SubtaskState::Working);
        working.task_run_id = Some(trid);
        let rows = vec![
            working,
            mk("A", 1, &[], SubtaskState::Submitted),
            mk("B", 2, &[], SubtaskState::Submitted),
            mk("C", 3, &[], SubtaskState::Submitted),
        ];
        // The Working worker is still busy.
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::Working);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(
            plan.to_dispatch.len(),
            2,
            "3-cap minus 1 in-flight = 2 slots"
        );
        assert!(plan.to_complete.is_empty());
    }

    // --- tick: §5 completion guard ----------------------------------------

    #[test]
    fn ready_with_artifact_completes() {
        let trid = Uuid::new_v4();
        let mut w = mk("A", 0, &[], SubtaskState::Working);
        w.task_run_id = Some(trid);
        w.artifact = Some(report());
        let rows = vec![w];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(plan.to_complete, vec!["A".to_string()]);
        // `done` is re-derived from PERSISTED state — A is still `Working` in
        // the rows this tick (completion is APPLIED to the DB after compute),
        // so the run reads done only on the NEXT tick once A is Completed.
        // Statelessness: the exit predicate never reads queued-but-unwritten
        // transitions. Simulate the write + re-derive:
        assert!(
            !plan.done,
            "done is re-derived next tick after the DB write"
        );
        let mut applied = rows.clone();
        applied[0].state = SubtaskState::Completed;
        let plan2 = compute_tick(&applied, &signals, &mut timers, &cfg(), 1);
        assert!(
            plan2.done,
            "after A is persisted Completed, the run is done"
        );
    }

    #[test]
    fn ready_without_artifact_does_not_complete_and_eventually_reprompts_then_fails() {
        let trid = Uuid::new_v4();
        let mut w = mk("A", 0, &[], SubtaskState::Working);
        w.task_run_id = Some(trid);
        // NO artifact.
        let rows = vec![w];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let c = cfg();

        // t=0: ready-no-artifact observed, not yet past timeout → nothing.
        let p0 = compute_tick(&rows, &signals, &mut timers, &c, 0);
        assert!(p0.to_complete.is_empty());
        assert!(p0.to_reprompt.is_empty());
        assert!(p0.to_fail.is_empty());

        // t=timeout: re-prompt once.
        let p1 = compute_tick(&rows, &signals, &mut timers, &c, c.report_timeout_secs);
        assert_eq!(p1.to_reprompt.len(), 1, "re-prompt after first timeout");
        // simulate the live loop recording the reprompt timer:
        timers.reprompted_at.insert(trid, c.report_timeout_secs);

        // t=timeout+grace: still no artifact → Failed.
        let p2 = compute_tick(
            &rows,
            &signals,
            &mut timers,
            &c,
            c.report_timeout_secs + c.report_reprompt_grace_secs,
        );
        assert_eq!(
            p2.to_fail,
            vec!["A".to_string()],
            "fail after reprompt grace"
        );
    }

    #[test]
    fn errored_signal_fails_subtask() {
        let trid = Uuid::new_v4();
        let mut w = mk("A", 0, &[], SubtaskState::Working);
        w.task_run_id = Some(trid);
        let rows = vec![w];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::Errored);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(plan.to_fail, vec!["A".to_string()]);
    }

    #[test]
    fn gone_worker_fails_only_after_grace() {
        let trid = Uuid::new_v4();
        let mut w = mk("A", 0, &[], SubtaskState::Working);
        w.task_run_id = Some(trid);
        let rows = vec![w];
        let signals = FakeSignals(Map::new()); // unknown ⇒ Gone
        let mut timers = ReadyIdleTimers::default();
        let c = cfg();
        let p0 = compute_tick(&rows, &signals, &mut timers, &c, 0);
        assert!(p0.to_fail.is_empty(), "gone tolerated within grace");
        let p1 = compute_tick(&rows, &signals, &mut timers, &c, c.gone_grace_secs);
        assert_eq!(p1.to_fail, vec!["A".to_string()], "gone-past-grace fails");
    }

    /// A worker that reported and then vanished (the runner restarted between
    /// the report and the idle signal) completes on the FIRST tick, through
    /// the same path as `ReadyIdle` + artifact — never failed after grace.
    #[test]
    fn a_gone_worker_whose_report_landed_completes_at_once() {
        let trid = Uuid::new_v4();
        let mut w = mk("A", 0, &[], SubtaskState::Working);
        w.task_run_id = Some(trid);
        w.artifact = Some(report());
        let rows = vec![w];
        let signals = FakeSignals(Map::new()); // unknown ⇒ Gone
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(plan.to_complete, vec!["A".to_string()]);
        assert!(plan.to_fail.is_empty());
    }

    /// ...and a drift-verify row in that state still has its verdict read
    /// before it may complete.
    #[test]
    fn a_gone_drift_verify_with_a_report_is_still_diverted() {
        let trid = Uuid::new_v4();
        let mut v = mk("verify", 0, &[], SubtaskState::Working);
        v.expected_output = "DriftVerdict shows no drift".to_string();
        v.task_run_id = Some(trid);
        v.artifact = Some(report());
        let rows = vec![v];
        let signals = FakeSignals(Map::new()); // unknown ⇒ Gone
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(plan.to_verify_drift, vec!["verify".to_string()]);
        assert!(plan.to_complete.is_empty());
        assert!(plan.to_fail.is_empty());
    }

    // --- KILL + RESTART RESUME (statelessness proof) ----------------------

    #[tokio::test]
    async fn resume_does_not_redispatch_working_nor_rerun_completed() {
        // Mid-run snapshot AS PERSISTED IN THE LEDGER:
        //   A = Completed (done — must NOT be re-run)
        //   B = Working with a bound task_run_id (in-flight — must NOT be re-dispatched)
        //   C = Submitted depends_on B (blocked — must NOT dispatch)
        let b_trid = Uuid::new_v4();
        let mut b = mk("B", 1, &["A"], SubtaskState::Working);
        b.task_run_id = Some(b_trid);
        let rows = vec![
            mk("A", 0, &[], SubtaskState::Completed),
            b,
            mk("C", 2, &["B"], SubtaskState::Submitted),
        ];

        // Fresh process: timers EMPTY (all in-memory state dropped). B is still
        // working per its FSM.
        let mut sigs = Map::new();
        sigs.insert(b_trid, WorkerSignal::Working);
        let signals = FakeSignals(sigs);
        let dispatcher = FakeDispatcher::default();
        let mut timers = ReadyIdleTimers::default();

        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        // No re-dispatch of B (already Working) and no re-run of A (Completed);
        // C is blocked on B.
        assert!(
            plan.to_dispatch.is_empty(),
            "nothing dispatched on resume — B in-flight, C blocked, A done"
        );
        assert!(plan.to_complete.is_empty());
        assert!(plan.to_fail.is_empty());
        assert!(!plan.done, "B still in-flight ⇒ not done");

        // Now B reports + goes Ready. Next tick (still a fresh-state derivation)
        // completes B and dispatches C — no duplication.
        let b_trid2 = b_trid;
        let mut b2 = mk("B", 1, &["A"], SubtaskState::Working);
        b2.task_run_id = Some(b_trid2);
        b2.artifact = Some(report());
        let rows2 = vec![
            mk("A", 0, &[], SubtaskState::Completed),
            b2,
            mk("C", 2, &["B"], SubtaskState::Submitted),
        ];
        let mut sigs2 = Map::new();
        sigs2.insert(b_trid2, WorkerSignal::ReadyIdle);
        let signals2 = FakeSignals(sigs2);
        let plan2 = compute_tick(&rows2, &signals2, &mut timers, &cfg(), 1);
        assert_eq!(plan2.to_complete, vec!["B".to_string()]);
        // C is NOT dispatched this same tick: its dep B is still PERSISTED
        // `Working` (B's completion is written to the DB only after compute).
        // This is the stateless invariant — dispatch reads committed state, so
        // C waits for the tick AFTER B's completion lands. No duplication.
        assert!(
            plan2.to_dispatch.is_empty(),
            "C waits until B's Completed is persisted (next tick), never double-dispatched"
        );

        // Simulate the applied write: B Completed. THEN C becomes ready.
        let mut rows3 = rows2.clone();
        rows3[1].state = SubtaskState::Completed;
        let signals3 = FakeSignals(Map::new());
        let plan3 = compute_tick(&rows3, &signals3, &mut timers, &cfg(), 2);
        assert_eq!(
            plan3.to_dispatch,
            vec!["C".to_string()],
            "C dispatched once B persisted Completed"
        );
        assert!(
            plan3.to_complete.is_empty(),
            "A and B already Completed — not re-completed"
        );

        // The fake dispatcher was never invoked by compute_tick (pure).
        assert!(dispatcher.dispatched.lock().unwrap().is_empty());
    }

    // --- Phase 4: progressive elaboration exit guard (contract §3.5) -------

    /// Helper: build an `emits_subtasks` elaborator row in the given state,
    /// optionally with an artifact.
    fn mk_elaborator(task_id: &str, idx: i32, state: SubtaskState, with_artifact: bool) -> Subtask {
        let mut s = mk(task_id, idx, &[], state);
        s.emits_subtasks = true;
        if with_artifact {
            s.artifact = Some(report());
        }
        s
    }

    #[test]
    fn run_not_done_while_elaborator_non_terminal() {
        // A single Working elaborator → not terminal → not done.
        let trid = Uuid::new_v4();
        let mut e = mk_elaborator("E", 0, SubtaskState::Working, false);
        e.task_run_id = Some(trid);
        let rows = vec![e];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::Working);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert!(
            !plan.done,
            "a non-terminal elaborator must keep the run not-done"
        );
    }

    #[test]
    fn run_not_done_while_completed_elaborator_unharvested() {
        // A Completed elaborator whose children are NOT yet spliced (no row
        // carries produced_by == "E"). all_terminal() is true, but the §3.5
        // guard must keep the run not-done until the seeds are harvested.
        let rows = vec![mk_elaborator("E", 0, SubtaskState::Completed, true)];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert!(
            !plan.done,
            "a Completed-but-unharvested elaborator must keep the run not-done (plan can still grow)"
        );
        assert_eq!(
            plan.to_harvest,
            vec!["E".to_string()],
            "the unharvested elaborator is queued for harvest"
        );
    }

    #[test]
    fn run_done_once_elaborator_harvested_and_children_terminal() {
        // E Completed AND a child row carries produced_by == "E" AND that child
        // is terminal → all_terminal && nothing unharvested → done.
        let mut child = mk("child", 1, &["E"], SubtaskState::Completed);
        child.produced_by = Some("E".to_string());
        let rows = vec![mk_elaborator("E", 0, SubtaskState::Completed, true), child];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert!(
            plan.to_harvest.is_empty(),
            "E now has a produced_by child ⇒ harvested"
        );
        assert!(
            plan.done,
            "harvested elaborator + all children terminal ⇒ run done"
        );
    }

    #[test]
    fn run_not_done_while_harvested_child_still_in_flight() {
        // E Completed + harvested, but the spliced child is still Submitted →
        // not all terminal → not done (the grown DAG must finish).
        let mut child = mk("child", 1, &["E"], SubtaskState::Submitted);
        child.produced_by = Some("E".to_string());
        let rows = vec![mk_elaborator("E", 0, SubtaskState::Completed, true), child];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert!(
            !plan.done,
            "a still-Submitted harvested child keeps the run not-done"
        );
        // The child becomes ready to dispatch once E is Completed (its dep).
        assert_eq!(plan.to_dispatch, vec!["child".to_string()]);
    }

    #[test]
    fn harvest_parses_two_seeds_with_parent_dep_and_idx() {
        // Verify the harvest READ path (artifact → seeds → rows) without a DB:
        // parse_next_subtasks + seeds_to_subtasks compose to exactly 2 child
        // rows, each produced_by = parent, depends_on contains the parent, and
        // idx after the parent's idx.
        use crate::orchestration_loop::org_chart::{parse_next_subtasks, seeds_to_subtasks};
        let run_id = Uuid::new_v4();
        let mut e = mk_elaborator("spec", 0, SubtaskState::Completed, false);
        let mut artifact = report();
        artifact.artifacts.insert(
            "orchestration".to_string(),
            serde_json::json!({
                "next_subtasks": [
                    {"id": "build-a", "title": "A", "brief": "b", "phase": "implement",
                     "depends_on": [], "expected_output": "x", "repo": "qontinui-mobile"},
                    {"id": "build-b", "title": "B", "brief": "b", "phase": "implement",
                     "depends_on": ["build-a"], "expected_output": "x"}
                ]
            }),
        );
        e.artifact = Some(artifact);

        let seeds = parse_next_subtasks(e.artifact.as_ref().unwrap()).unwrap();
        assert_eq!(seeds.len(), 2, "exactly 2 build seeds harvested");

        // start_idx after the parent (idx 0) → 1.
        let rows = seeds_to_subtasks(run_id, &seeds, Some(&e.task_id), e.idx + 1);
        assert_eq!(rows.len(), 2);
        for r in &rows {
            assert_eq!(
                r.produced_by.as_deref(),
                Some("spec"),
                "produced_by = parent"
            );
            assert!(
                r.depends_on.contains(&"spec".to_string()),
                "parent dep wired in"
            );
        }
        assert_eq!(rows[0].idx, 1, "idx after the parent");
        assert_eq!(rows[1].idx, 2);
        assert!(
            rows[1].depends_on.contains(&"build-a".to_string()),
            "cross-edge preserved"
        );
    }

    #[test]
    fn all_terminal_run_is_done() {
        let rows = vec![
            mk("A", 0, &[], SubtaskState::Completed),
            mk("B", 1, &["A"], SubtaskState::Failed),
        ];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert!(plan.done, "Completed+Failed are both terminal ⇒ done");
        assert!(plan.to_dispatch.is_empty());
    }

    // --- Phase 3 (2026-09-23-conductor-e2e-phase1-defects): failed deps ------

    /// A failed dependency fails its dependents in ONE tick, transitively, each
    /// with a reason naming its own direct dependency — not after the stall
    /// window as a `B:` row.
    #[test]
    fn a_failed_dependency_fails_its_dependents_transitively_in_one_tick() {
        let rows = vec![
            mk("A", 0, &[], SubtaskState::Failed),
            mk("B", 1, &["A"], SubtaskState::Submitted),
            mk("C", 2, &["B"], SubtaskState::Submitted),
            mk("D", 3, &[], SubtaskState::Submitted),
        ];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(plan.to_fail, vec!["B".to_string(), "C".to_string()]);
        assert_eq!(plan.dependency_failed, plan.to_fail);
        assert_eq!(plan.fail_reasons["B"], "dependency A failed");
        assert_eq!(plan.fail_reasons["C"], "dependency B failed");
        assert_eq!(
            plan.to_dispatch,
            vec!["D".to_string()],
            "independent work still dispatches"
        );
    }

    /// A canceled dependency is named as canceled; a dependency naming NO row
    /// stays on the `B:` stall path, since a later splice can still add it.
    #[test]
    fn a_canceled_dep_cascades_and_a_missing_dep_still_stalls() {
        let rows = vec![
            mk("A", 0, &[], SubtaskState::Canceled),
            mk("B", 1, &["A"], SubtaskState::Submitted),
            mk("X", 2, &["nope"], SubtaskState::Submitted),
        ];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(plan.to_fail, vec!["B".to_string()]);
        assert_eq!(plan.fail_reasons["B"], "dependency A canceled");
        assert!(plan.stall_fingerprint.evidence().contains("B:X:nope"));
    }

    /// Every worker-side fail arm carries a reason too.
    #[test]
    fn an_errored_worker_is_failed_with_a_reason() {
        let trid = Uuid::new_v4();
        let mut w = mk("A", 0, &[], SubtaskState::Working);
        w.task_run_id = Some(trid);
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::Errored);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&[w], &signals, &mut timers, &cfg(), 0);
        assert_eq!(plan.to_fail, vec!["A".to_string()]);
        assert_eq!(plan.fail_reasons["A"], "worker session errored");
        assert!(plan.dependency_failed.is_empty());
    }

    /// A finished run exits `complete` only when every row completed; a failed
    /// or canceled row makes it `failed`, naming each such row and its reason.
    #[test]
    fn a_finished_run_with_a_failed_row_exits_failed() {
        let all_ok = vec![
            mk("A", 0, &[], SubtaskState::Completed),
            mk("B", 1, &["A"], SubtaskState::Completed),
        ];
        assert_eq!(RunExit::for_finished(&all_ok), RunExit::Complete);

        let mut a = mk("A", 0, &[], SubtaskState::Failed);
        a.state_reason = Some("worker session errored".to_string());
        let mut b = mk("B", 1, &["A"], SubtaskState::Failed);
        b.state_reason = Some("dependency A failed".to_string());
        let c = mk("C", 2, &[], SubtaskState::Completed);
        let exit = RunExit::for_finished(&[a, b, c]);
        assert_eq!(exit.status(), RunExit::STATUS_FAILED);
        assert_eq!(
            exit.reason(),
            Some(
                "2 of 3 subtask(s) did not complete: A failed: worker session errored; \
                 B failed: dependency A failed"
            )
        );

        // The root failure leads, whatever order the rows are stored in.
        let mut cascaded = mk("B", 0, &["A"], SubtaskState::Failed);
        cascaded.state_reason = Some("dependency A failed".to_string());
        let mut root = mk("A", 1, &[], SubtaskState::Failed);
        root.state_reason = Some("worker session errored".to_string());
        assert_eq!(
            RunExit::for_finished(&[cascaded, root]).reason(),
            Some(
                "2 of 2 subtask(s) did not complete: A failed: worker session errored; \
                 B failed: dependency A failed"
            )
        );

        // A row with no recorded reason (it failed before the column existed)
        // is still named.
        let legacy = vec![mk("A", 0, &[], SubtaskState::Canceled)];
        assert_eq!(
            RunExit::for_finished(&legacy).reason(),
            Some("1 of 1 subtask(s) did not complete: A canceled")
        );
    }

    // --- stall fingerprint excludes legitimately-blocked rows (§3.5) ------

    // --- Phase 4: DB-gated end-to-end harvest (count + idempotency) --------

    /// Harvest a Completed elaborator whose artifact carries 2 build seeds:
    /// the FIRST harvest splices exactly 2 rows (each `produced_by = parent`,
    /// `depends_on` containing the parent, `idx` after the parent); the SECOND
    /// harvest of the SAME artifact inserts 0 (insert-if-not-exists ⇒
    /// idempotent across the stateless reconciler's re-reads).
    #[tokio::test]
    async fn harvest_splices_then_is_idempotent() {
        let pg = PgDb::new_for_test().await;
        let run_id = Uuid::new_v4();
        pg.create_run(
            run_id,
            "elaborate",
            None,
            &["plan".to_string(), "implement".to_string()],
            "running",
        )
        .await
        .expect("create_run");

        // Persist a Completed elaborator "spec" (idx 0) carrying 2 build seeds.
        let mut elaborator = mk_elaborator("spec", 0, SubtaskState::Completed, false);
        elaborator.run_id = run_id;
        let mut artifact = report();
        artifact.artifacts.insert(
            "orchestration".to_string(),
            serde_json::json!({
                "next_subtasks": [
                    {"id": "build-a", "title": "A", "brief": "b", "phase": "implement",
                     "depends_on": [], "expected_output": "x", "repo": "qontinui-mobile"},
                    {"id": "build-b", "title": "B", "brief": "b", "phase": "implement",
                     "depends_on": ["build-a"], "expected_output": "x"}
                ]
            }),
        );
        elaborator.artifact = Some(artifact);
        pg.upsert_subtask(&elaborator)
            .await
            .expect("upsert elaborator");

        // First harvest: exactly 2 NEW rows.
        let n1 = harvest_elaboration(&pg, run_id, &elaborator)
            .await
            .expect("first harvest");
        assert_eq!(n1, 2, "first harvest splices exactly 2 seeds");

        let rows = pg.list_subtasks(run_id).await.expect("list");
        let a = rows
            .iter()
            .find(|s| s.task_id == "build-a")
            .expect("build-a present");
        let b = rows
            .iter()
            .find(|s| s.task_id == "build-b")
            .expect("build-b present");
        assert_eq!(a.produced_by.as_deref(), Some("spec"));
        assert_eq!(b.produced_by.as_deref(), Some("spec"));
        assert!(
            a.depends_on.contains(&"spec".to_string()),
            "parent dep on build-a"
        );
        assert!(
            b.depends_on.contains(&"spec".to_string()),
            "parent dep on build-b"
        );
        assert!(
            b.depends_on.contains(&"build-a".to_string()),
            "cross-edge preserved"
        );
        assert!(a.idx > elaborator.idx, "child idx after parent");
        assert!(b.idx > a.idx, "children sequential");
        assert_eq!(a.state, SubtaskState::Submitted);

        // Second harvest of the SAME artifact: 0 new rows (idempotent).
        let n2 = harvest_elaboration(&pg, run_id, &elaborator)
            .await
            .expect("second harvest");
        assert_eq!(n2, 0, "re-reading the same artifact splices 0 (idempotent)");
        let rows2 = pg.list_subtasks(run_id).await.expect("list2");
        assert_eq!(
            rows2.len(),
            3,
            "still elaborator + 2 children — no duplicates"
        );

        // Cleanup (FK CASCADE removes subtasks with the run).
        let conn = pg.pool().get().await.expect("conn");
        let _ = conn
            .execute(
                "DELETE FROM orchestration.runs WHERE run_id = $1",
                &[&run_id],
            )
            .await;
    }

    #[test]
    fn a_working_worker_and_a_dep_blocked_row_are_both_excluded() {
        // A Working, B Submitted-blocked-on-A: NOTHING is stuck. A live worker
        // is legitimate waiting, and B is waiting on A. An empty fingerprint is
        // what stops the run being written `stalled` while a healthy worker
        // works.
        //
        // What BOUNDS the live worker is the per-worker silence deadline
        // (`working_silence_secs`), NOT the §5 recovery deadlines: those fire
        // from `ReadyIdle`/`Gone` only, and a wedged CLI sits at `Processing`
        // (→ `WorkerSignal::Working`) forever, which no §5 timer reaches.
        //
        // And that silence deadline bounds a worker that goes QUIET, not every
        // `Working` worker: every emitted line resets it. A wedged CLI that
        // keeps TALKING is bounded by nothing here — see
        // `a_worker_that_keeps_working_is_never_written_stalled`, which drives
        // 5000 s of emitting ticks past `working_silence_secs` and asserts no
        // stall. That is deliberate (a stall exit orphans the sessions) and
        // `stop_orchestration_run` remains the way out.
        let trid = Uuid::new_v4();
        let mut a = mk("A", 0, &[], SubtaskState::Working);
        a.task_run_id = Some(trid);
        let rows = vec![a, mk("B", 1, &["A"], SubtaskState::Submitted)];
        let order = topo_order(&rows).unwrap();
        let fp = stall_fingerprint(&rows, &order, &[]);
        assert!(
            fp.is_empty(),
            "a working worker + a dep-blocked row is not stuck state: {:?}",
            fp.evidence()
        );
    }

    #[test]
    fn only_the_rows_a_tick_decided_to_dispatch_are_fingerprinted() {
        // A ready row is `R:`-fingerprinted iff THIS tick decided to dispatch
        // it: if it is still Submitted next tick the dispatch did not land, and
        // the reconciler will re-decide it identically forever. Ready work the
        // cap could not admit is waiting on a slot a live worker holds — the
        // same legitimate waiting as an unmet dependency. (The predicate used to
        // be the run-wide `dispatch_capped` flag, which mis-classified the
        // surplus rows of a partially-admitted ready set as stuck.)
        let rows = vec![mk("X", 0, &[], SubtaskState::Submitted)];
        let order = topo_order(&rows).unwrap();
        assert_eq!(
            stall_fingerprint(&rows, &order, &["X".to_string()]).evidence(),
            "R:X"
        );
        assert!(
            stall_fingerprint(&rows, &order, &[]).is_empty(),
            "ready work this tick did not decide to dispatch is not stuck state"
        );
    }

    /// A dependency that can still be satisfied is waiting; one that can NEVER
    /// be satisfied is stuck, and used to be invisible in both directions — the
    /// row is excluded from `ready_subtasks` AND (before `B:`) from the
    /// fingerprint, while `all_terminal` stayed false, so the run looped at
    /// `running` forever with no diagnosis.
    #[test]
    fn a_dependency_that_can_never_be_satisfied_is_stuck_not_waiting() {
        // A dep naming no row at all.
        let missing = vec![mk("X", 0, &["nope"], SubtaskState::Submitted)];
        let order = topo_order(&missing).unwrap();
        assert_eq!(
            stall_fingerprint(&missing, &order, &[]).evidence(),
            "B:X:nope",
            "a dep naming no row is surfaced as a stall, as topo_order's doc promises"
        );

        // A dep that FAILED: its dependent can never become ready, and the run
        // can never be done (the dependent is non-terminal forever).
        let stranded = vec![
            mk("A", 0, &[], SubtaskState::Failed),
            mk("B", 1, &["A"], SubtaskState::Submitted),
        ];
        let order = topo_order(&stranded).unwrap();
        assert_eq!(
            stall_fingerprint(&stranded, &order, &[]).evidence(),
            "B:B:A"
        );
        assert!(!all_terminal(&stranded), "the run cannot finish either");

        // Contrast: a dep that is merely not Completed YET is ordinary waiting.
        let mut live = mk("A", 0, &[], SubtaskState::Working);
        live.task_run_id = Some(Uuid::new_v4());
        let waiting = vec![live, mk("B", 1, &["A"], SubtaskState::Submitted)];
        let order = topo_order(&waiting).unwrap();
        assert!(stall_fingerprint(&waiting, &order, &[]).is_empty());
    }

    // ======================================================================
    // Phase 6 — coord gates + DriftVerdict verify
    // ======================================================================

    use super::super::coord_gate::{
        CoordGateClient, CoordGateError, DriftClass, GatePredicateSpec, GateStatus,
    };
    use std::sync::Mutex as GateMutex;

    /// A subtask with an `expected_output` that drives the gate classifier, and
    /// optional pre-set gate columns (simulating a prior tick's persistence).
    fn mk_gated(
        task_id: &str,
        idx: i32,
        deps: &[&str],
        expected_output: &str,
        gate_id: Option<&str>,
        gate_status: Option<&str>,
    ) -> Subtask {
        let mut s = mk(task_id, idx, deps, SubtaskState::Submitted);
        s.expected_output = expected_output.to_string();
        s.repo = Some("qontinui-web".to_string());
        s.gate_id = gate_id.map(|g| g.to_string());
        s.gate_status = gate_status.map(|g| g.to_string());
        s
    }

    /// Scripted coord client: returns a fixed gate_id on register, a scripted
    /// status on poll, and a scripted drift verdict. Records calls for assertions.
    #[derive(Default)]
    struct FakeCoordGateClient {
        registered: GateMutex<Vec<String>>,
        polled: GateMutex<Vec<String>>,
        verdict_subspaces: GateMutex<Vec<String>>,
        /// The age up to which each of those reads takes a reading.
        max_ages: GateMutex<Vec<i64>>,
        next_gate_id: String,
        poll_status: GateMutex<Option<GateStatus>>,
        drift: GateMutex<Option<DriftClass>>,
        /// When set, every call fails with this typed error.
        err: GateMutex<Option<CoordGateError>>,
    }

    /// Drift of one class, from an answer without surfaces.
    fn drift(class: &str) -> DriftClass {
        DriftClass::Drift {
            class: class.to_string(),
            seen: format!("`{class}`"),
        }
    }

    impl FakeCoordGateClient {
        fn with_gate_id(id: &str) -> Self {
            FakeCoordGateClient {
                next_gate_id: id.to_string(),
                ..Default::default()
            }
        }
        fn set_poll(&self, s: GateStatus) {
            *self.poll_status.lock().unwrap() = Some(s);
        }
        fn set_drift(&self, d: DriftClass) {
            *self.drift.lock().unwrap() = Some(d);
        }
        /// Every call fails as if the runner were unpaired.
        fn set_unreachable(&self, on: bool) {
            *self.err.lock().unwrap() = on.then(|| {
                CoordGateError::Unreachable("runner has no device JWT (unpaired)".to_string())
            });
        }
        /// Every call fails with coord ANSWERING and refusing (a 404, an
        /// unmapped predicate) — the arm that used to change nothing on the row.
        fn set_failed(&self, on: bool) {
            *self.err.lock().unwrap() = on.then(|| {
                CoordGateError::Failed("coord_gate: poll gate-abc: 404: gone".to_string())
            });
        }
        fn gate_err(&self) -> Option<CoordGateError> {
            self.err.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CoordGateClient for FakeCoordGateClient {
        async fn register_gate(
            &self,
            _run_id: Uuid,
            task_id: &str,
            _predicate: &GatePredicateSpec,
        ) -> Result<String, CoordGateError> {
            self.registered.lock().unwrap().push(task_id.to_string());
            if let Some(e) = self.gate_err() {
                return Err(e);
            }
            Ok(self.next_gate_id.clone())
        }
        async fn poll_gate(&self, gate_id: &str) -> Result<GateStatus, CoordGateError> {
            self.polled.lock().unwrap().push(gate_id.to_string());
            if let Some(e) = self.gate_err() {
                return Err(e);
            }
            Ok(self.poll_status.lock().unwrap().unwrap_or(GateStatus::Open))
        }
        async fn drift_verdict(
            &self,
            subspace: &str,
            max_age_secs: i64,
        ) -> Result<DriftClass, CoordGateError> {
            self.verdict_subspaces
                .lock()
                .unwrap()
                .push(subspace.to_string());
            self.max_ages.lock().unwrap().push(max_age_secs);
            if let Some(e) = self.gate_err() {
                return Err(e);
            }
            Ok(self
                .drift
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(DriftClass::NoDrift))
        }
    }

    // --- classifier-driven compute_tick decisions (pure, no DB) -----------

    #[test]
    fn ci_green_subtask_needs_gate_then_is_not_dispatched() {
        // A test-phase subtask whose expected_output is "CI green" and which has
        // NO gate yet: compute_tick must queue it for gate REGISTRATION and must
        // NOT dispatch it.
        let rows = vec![mk_gated(
            "test",
            0,
            &[],
            "CI green on this repo",
            None,
            None,
        )];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(
            plan.to_register_gate,
            vec!["test".to_string()],
            "a CI-green subtask with no gate must register one"
        );
        assert!(
            plan.to_dispatch.is_empty(),
            "a subtask awaiting gate registration must NOT dispatch"
        );
        assert!(
            !plan.done,
            "run not done while a gate-bound subtask is unresolved"
        );
    }

    #[test]
    fn blocked_on_open_gate_polls_and_does_not_dispatch() {
        // Gate registered (gate_id set), status open → re-poll, no dispatch.
        let rows = vec![mk_gated(
            "test",
            0,
            &[],
            "CI green",
            Some("gate-123"),
            Some("open"),
        )];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(
            plan.to_poll_gate,
            vec!["test".to_string()],
            "open gate is re-polled"
        );
        assert!(
            plan.to_dispatch.is_empty(),
            "blocked-on-open-gate is not dispatchable"
        );
        assert!(
            plan.to_register_gate.is_empty(),
            "already registered — no re-register"
        );
        assert!(!plan.done);
    }

    #[test]
    fn cleared_gate_unblocks_dispatch() {
        // Gate cleared → the subtask is dispatchable; no further poll/register.
        let rows = vec![mk_gated(
            "test",
            0,
            &[],
            "CI green",
            Some("gate-123"),
            Some("cleared"),
        )];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(
            plan.to_dispatch,
            vec!["test".to_string()],
            "a cleared gate makes the subtask dispatchable"
        );
        assert!(
            plan.to_poll_gate.is_empty(),
            "cleared gate is no longer polled"
        );
        assert!(plan.to_register_gate.is_empty());
    }

    #[test]
    fn failed_gate_fails_subtask() {
        let rows = vec![mk_gated(
            "test",
            0,
            &[],
            "CI green",
            Some("gate-123"),
            Some("failed"),
        )];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(
            plan.to_fail,
            vec!["test".to_string()],
            "a failed gate fails the subtask"
        );
        assert!(plan.to_dispatch.is_empty());
        assert!(
            plan.to_poll_gate.is_empty(),
            "a failed gate is not re-polled"
        );
    }

    #[test]
    fn restart_reattaches_to_persisted_gate_without_reregister() {
        // RESTART RE-ATTACH: a subtask persisted with gate_id set + status open is
        // recognized as gate-blocked on a fresh load (fresh empty timers) — NOT
        // re-registered (gate_id present), NOT dispatched (status not cleared).
        let rows = vec![mk_gated(
            "test",
            0,
            &[],
            "CI green",
            Some("gate-persisted"),
            Some("open"),
        )];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default(); // fresh process
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert!(
            plan.to_register_gate.is_empty(),
            "a persisted gate_id must NOT be re-registered on restart"
        );
        assert_eq!(
            plan.to_poll_gate,
            vec!["test".to_string()],
            "restart re-attaches by re-polling the durable gate"
        );
        assert!(
            plan.to_dispatch.is_empty(),
            "still blocked — not dispatched on restart"
        );
    }

    #[test]
    fn gate_wait_only_tick_does_not_trip_stall_fingerprint() {
        // A subtask blocked on an open gate must be EXCLUDED from the actionable
        // stall fingerprint (it's legitimately waiting on coord). With only a
        // gate-blocked row present, the fingerprint is empty → no stall accrual.
        let rows = vec![mk_gated(
            "test",
            0,
            &[],
            "CI green",
            Some("gate-123"),
            Some("open"),
        )];
        let order = topo_order(&rows).unwrap();
        let fp = stall_fingerprint(&rows, &order, &[]);
        assert!(
            fp.is_empty(),
            "a gate-blocked-only set has empty actionable fingerprint (no stall): {:?}",
            fp.evidence()
        );
        // And a needs-registration row is likewise excluded.
        let rows2 = vec![mk_gated("test", 0, &[], "CI green", None, None)];
        let order2 = topo_order(&rows2).unwrap();
        assert!(
            stall_fingerprint(&rows2, &order2, &[]).is_empty(),
            "a needs-gate-registration row is excluded from the stall fingerprint"
        );
    }

    #[test]
    fn drift_verify_subtask_is_diverted_not_completed() {
        // A verify subtask that is ReadyIdle+artifact but whose verdict is NOT yet
        // recorded must route to `to_verify_drift`, NOT `to_complete`.
        let trid = Uuid::new_v4();
        let mut v = mk("verify", 0, &[], SubtaskState::Working);
        v.expected_output = "DriftVerdict shows no drift".to_string();
        v.task_run_id = Some(trid);
        v.artifact = Some(report()); // artifact present, but no drift_verdict key
        let rows = vec![v];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(
            plan.to_verify_drift,
            vec!["verify".to_string()],
            "an unrecorded-verdict verify subtask diverts to the verify path"
        );
        assert!(
            plan.to_complete.is_empty(),
            "a verify subtask must not complete before its verdict is read"
        );
        assert!(!plan.done, "run not done while a verify is pending");
    }

    #[test]
    fn drift_verify_with_recorded_verdict_completes_normally() {
        // Once the no-drift verdict is recorded in the artifact, the verify
        // subtask completes normally (not re-diverted).
        let trid = Uuid::new_v4();
        let mut v = mk("verify", 0, &[], SubtaskState::Working);
        v.expected_output = "DriftVerdict shows no drift".to_string();
        v.task_run_id = Some(trid);
        let mut rep = report();
        rep.artifacts.insert(
            DRIFT_VERDICT_ARTIFACT_KEY.to_string(),
            serde_json::json!({"drift_class": "none", "no_drift": true}),
        );
        v.artifact = Some(rep);
        let rows = vec![v];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert_eq!(
            plan.to_complete,
            vec!["verify".to_string()],
            "a verify with a recorded verdict completes normally"
        );
        assert!(plan.to_verify_drift.is_empty(), "not re-diverted");
    }

    // --- apply_tick PG-fixture end-to-end (gate persistence + remediation) ---

    #[tokio::test]
    async fn gate_register_persists_and_clears_then_dispatches() {
        let pg = PgDb::new_for_test().await;
        let run_id = Uuid::new_v4();
        pg.create_run(run_id, "gate run", None, &["test".to_string()], "running")
            .await
            .expect("create_run");

        // Persist a CI-green test subtask with NO gate yet.
        let mut st = mk_gated("test", 0, &[], "CI green", None, None);
        st.run_id = run_id;
        pg.upsert_subtask(&st).await.expect("upsert");

        let dispatcher = FakeDispatcher::default();
        let gate = FakeCoordGateClient::with_gate_id("gate-abc");
        let mut timers = ReadyIdleTimers::default();
        let c = cfg();

        // Tick 1: register the gate. apply_tick persists gate_id + status=open.
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 0);
        assert_eq!(plan.to_register_gate, vec!["test".to_string()]);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let after = pg.list_subtasks(run_id).await.unwrap();
        let row = after.iter().find(|s| s.task_id == "test").unwrap();
        assert_eq!(
            row.gate_id.as_deref(),
            Some("gate-abc"),
            "gate_id persisted"
        );
        assert_eq!(
            row.gate_status.as_deref(),
            Some("open"),
            "status persisted open"
        );
        assert!(
            dispatcher.dispatched.lock().unwrap().is_empty(),
            "not dispatched while open"
        );

        // Tick 2: gate still open → re-poll, no dispatch.
        gate.set_poll(GateStatus::Open);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 1);
        assert_eq!(plan.to_poll_gate, vec!["test".to_string()]);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        assert!(
            dispatcher.dispatched.lock().unwrap().is_empty(),
            "still not dispatched"
        );

        // Tick 3: gate clears → apply_tick persists status=cleared.
        gate.set_poll(GateStatus::Cleared);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 2);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let after = pg.list_subtasks(run_id).await.unwrap();
        let row = after.iter().find(|s| s.task_id == "test").unwrap();
        assert_eq!(
            row.gate_status.as_deref(),
            Some("cleared"),
            "status now cleared"
        );

        // Tick 4: cleared → dispatched.
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 3);
        assert_eq!(
            plan.to_dispatch,
            vec!["test".to_string()],
            "cleared → dispatch"
        );
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        assert_eq!(
            dispatcher.dispatched.lock().unwrap().as_slice(),
            &["test".to_string()]
        );

        // Cleanup.
        let conn = pg.pool().get().await.unwrap();
        let _ = conn
            .execute(
                "DELETE FROM orchestration.runs WHERE run_id = $1",
                &[&run_id],
            )
            .await;
    }

    /// DriftVerdict: no-drift → verify Completed + artifact["drift_verdict"] set;
    /// drift → a remediation subtask spliced (depends on verify) + verdict stored.
    #[tokio::test]
    async fn drift_verify_no_drift_completes_drift_splices_remediation() {
        let pg = PgDb::new_for_test().await;
        let dispatcher = FakeDispatcher::default();
        let mut timers = ReadyIdleTimers::default();
        let c = cfg();

        // ---- Case A: NO DRIFT → verify Completed + verdict stored. ----
        let run_a = Uuid::new_v4();
        pg.create_run(run_a, "verify run", None, &["test".to_string()], "running")
            .await
            .unwrap();
        let trid = Uuid::new_v4();
        let mut v = mk("verify", 0, &[], SubtaskState::Working);
        v.run_id = run_a;
        v.expected_output = "DriftVerdict shows no drift subspace=health".to_string();
        v.task_run_id = Some(trid);
        v.artifact = Some(report());
        pg.upsert_subtask(&v).await.unwrap();

        let gate = FakeCoordGateClient::default();
        gate.set_drift(DriftClass::NoDrift);
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);

        let rows = pg.list_subtasks(run_a).await.unwrap();
        let plan = compute_tick(&rows, &signals, &mut timers, &c, 0);
        assert_eq!(plan.to_verify_drift, vec!["verify".to_string()]);
        apply_tick(
            &plan,
            &rows,
            run_a,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let after = pg.list_subtasks(run_a).await.unwrap();
        let vrow = after.iter().find(|s| s.task_id == "verify").unwrap();
        assert_eq!(vrow.state, SubtaskState::Completed, "no drift → Completed");
        let stored = vrow
            .artifact
            .as_ref()
            .and_then(|a| a.artifacts.get(DRIFT_VERDICT_ARTIFACT_KEY))
            .expect("drift_verdict stored on artifact");
        assert_eq!(
            stored.get("drift_class").and_then(|v| v.as_str()),
            Some("none")
        );
        assert_eq!(
            gate.verdict_subspaces.lock().unwrap().as_slice(),
            &["health".to_string()]
        );

        // ---- Case B: DRIFT → remediation spliced + verdict stored. ----
        let run_b = Uuid::new_v4();
        pg.create_run(
            run_b,
            "verify run b",
            None,
            &["test".to_string()],
            "running",
        )
        .await
        .unwrap();
        let trid_b = Uuid::new_v4();
        let mut vb = mk("verify", 0, &[], SubtaskState::Working);
        vb.run_id = run_b;
        vb.expected_output = "DriftVerdict shows no drift subspace=schema".to_string();
        vb.task_run_id = Some(trid_b);
        vb.artifact = Some(report());
        pg.upsert_subtask(&vb).await.unwrap();

        let gate_b = FakeCoordGateClient::default();
        gate_b.set_drift(drift("active_negation"));
        let mut sigs_b = Map::new();
        sigs_b.insert(trid_b, WorkerSignal::ReadyIdle);
        let signals_b = FakeSignals(sigs_b);

        let rows = pg.list_subtasks(run_b).await.unwrap();
        let plan = compute_tick(&rows, &signals_b, &mut timers, &c, 0);
        apply_tick(
            &plan,
            &rows,
            run_b,
            &pg,
            &dispatcher,
            &gate_b,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let after = pg.list_subtasks(run_b).await.unwrap();
        // verify subtask is NOT Completed (drift → remediate path).
        let vrow = after.iter().find(|s| s.task_id == "verify").unwrap();
        assert_ne!(
            vrow.state,
            SubtaskState::Completed,
            "drift → verify not Completed"
        );
        let stored = vrow
            .artifact
            .as_ref()
            .and_then(|a| a.artifacts.get(DRIFT_VERDICT_ARTIFACT_KEY))
            .expect("drift_verdict stored");
        assert_eq!(
            stored.get("drift_class").and_then(|v| v.as_str()),
            Some("active_negation")
        );
        // A remediation subtask depending on the verify was spliced.
        let rem = after
            .iter()
            .find(|s| s.task_id == "remediate-verify")
            .expect("remediation subtask spliced");
        assert_eq!(
            rem.produced_by.as_deref(),
            Some("verify"),
            "produced_by = verify"
        );
        assert!(
            rem.depends_on.contains(&"verify".to_string()),
            "remediation depends on the verify subtask"
        );
        let rev = after
            .iter()
            .find(|s| s.task_id == "reverify-verify")
            .expect("re-verify subtask spliced");
        assert!(
            rev.depends_on.contains(&"remediate-verify".to_string()),
            "re-verify depends on the remediation"
        );

        // Cleanup.
        let conn = pg.pool().get().await.unwrap();
        for r in [run_a, run_b] {
            let _ = conn
                .execute("DELETE FROM orchestration.runs WHERE run_id = $1", &[&r])
                .await;
        }
    }

    // ======================================================================
    // Phase 2 (2026-09-12 consolidate onto conductor) — run-exit honesty
    // ======================================================================

    /// A DAG cycle is a fatal tick: the run exits `failed`, and the reason the
    /// row gets is the cycle error itself — not an empty `failed`.
    #[test]
    fn fatal_cycle_exit_is_written_failed_with_reason() {
        let rows = vec![
            mk("A", 0, &["C"], SubtaskState::Submitted),
            mk("B", 1, &["A"], SubtaskState::Submitted),
            mk("C", 2, &["B"], SubtaskState::Submitted),
        ];
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &cfg(), 0);
        let mut watch = StallWatch::default();

        let exit = tick_exit(&plan, &TickOutcome::default(), &mut watch, 0, &cfg())
            .expect("a cycle ends the run on tick 1");
        assert_eq!(exit.status(), "failed");
        assert_eq!(exit.status(), RunExit::STATUS_FAILED);
        assert_eq!(
            exit.reason(),
            Some("Circular dependency detected in subtask DAG"),
            "the written reason is the fatal error text"
        );
        assert_eq!(exit.loop_phase(), LoopPhase::Error);
        assert!(
            watch.watching().is_empty(),
            "a fatal exit is decided before the stall watch sees anything"
        );
    }

    /// **The regression this phase's blocker was.** A worker that is simply
    /// WORKING must never be written `stalled`, however long it works.
    ///
    /// Before the fix the fingerprint carried `W:<task_id>:<task_run_id>` for
    /// every in-flight row. A dispatched worker signalling `Working` produced
    /// that same string every tick with nothing completing, so the tick read as
    /// no-progress, the detector counted five identical records, and the run was
    /// written `stalled` with a `status_reason` — durably, operator-visibly —
    /// about 25 s after dispatch, abandoning a live worker. It also
    /// contradicted the §5 recovery deadlines in the same file, which give that
    /// worker 90 s of quiet before even a re-prompt.
    ///
    /// A worker that keeps EMITTING is never touched, however long it runs. What
    /// bounds one that goes silent is `working_silence_secs` —
    /// `a_worker_wedged_mid_turn_is_failed_on_its_silence_deadline` — not this
    /// and not the §5 deadlines, which fire from `ReadyIdle`/`Gone` only.
    #[test]
    fn a_worker_that_keeps_working_is_never_written_stalled() {
        let trid = Uuid::new_v4();
        let mut a = mk("A", 0, &[], SubtaskState::Working);
        a.task_run_id = Some(trid);
        let rows = vec![a];
        let signals = FakeActivity::working(0);
        let mut timers = ReadyIdleTimers::default();
        let mut watch = StallWatch::default();
        let c = cfg();

        // 1000 ticks = 5000 s at the 5 s tick interval: far past the old
        // 5-identical-action window, past `stall_after_secs`, and past
        // `working_silence_secs` — which this worker keeps resetting by
        // emitting, as a live CLI does.
        for tick in 1..=1000u32 {
            let now = tick as i64 * c.tick_interval_secs as i64;
            signals.emit(now);
            let plan = compute_tick(&rows, &signals, &mut timers, &c, now);
            assert!(
                plan.stall_fingerprint.is_empty(),
                "tick {tick}: a working worker is not stuck state: {:?}",
                plan.stall_fingerprint.evidence()
            );
            assert!(plan.to_fail.is_empty(), "tick {tick}: nor is it failed");
            assert_eq!(
                tick_exit(&plan, &TickOutcome::default(), &mut watch, now, &c),
                None,
                "tick {tick} ({now}s in): a healthy worker must never end the run"
            );
        }
    }

    /// **BLOCKER 2 of round 2.** A worker whose CLI wedges mid-turn sits at
    /// `SessionState::Processing`, which `signal_from_state` maps to
    /// `WorkerSignal::Working`. Nothing else in the system bounds that — and
    /// this deadline bounds it only while it stays QUIET, since any emitted line
    /// resets the clock (`a_worker_that_keeps_working_is_never_written_stalled`
    /// is the other side of that, and is green). The §5
    /// deadlines fire from `ReadyIdle`/`Gone`, `compute_tick`'s `Working` arm
    /// CLEARS both of their timers, and no timeout in `claude_session` moves a
    /// session out of `Processing`. With the `W:` fingerprint entry removed such
    /// a worker held its concurrency slot forever, and once the cap saturated
    /// every other ready row was excluded as "waiting on a slot" — so the whole
    /// run went invisible and ticked at `running` indefinitely.
    #[test]
    fn a_worker_wedged_mid_turn_is_failed_on_its_silence_deadline() {
        let trid = Uuid::new_v4();
        let mut a = mk("A", 0, &[], SubtaskState::Working);
        a.task_run_id = Some(trid);
        let rows = vec![a];
        // Last output at t=0 and never again: the CLI is alive (the FSM still
        // says Processing) but it has stopped producing anything.
        let signals = FakeActivity::working(0);
        let mut timers = ReadyIdleTimers::default();
        let c = cfg();

        let mut failed_at = None;
        for tick in 1..=1000u32 {
            let now = tick as i64 * c.tick_interval_secs as i64;
            let plan = compute_tick(&rows, &signals, &mut timers, &c, now);
            if !plan.to_fail.is_empty() {
                assert_eq!(plan.to_fail, vec!["A".to_string()]);
                assert_eq!(
                    plan.silent_workers,
                    vec!["A".to_string()],
                    "and the reason travels with it"
                );
                failed_at = Some(now);
                break;
            }
            assert!(
                now < c.working_silence_secs,
                "tick {tick}: not failed at {now}s, past the {}s deadline",
                c.working_silence_secs
            );
        }
        let failed_at = failed_at.expect("a permanently silent worker must be bounded");
        assert!(
            failed_at >= c.working_silence_secs,
            "never before the deadline: {failed_at}s vs {}s",
            c.working_silence_secs
        );
        assert!(
            failed_at >= c.report_timeout_secs + c.report_reprompt_grace_secs,
            "and never before the §5 recovery path could have run to its own conclusion"
        );

        // One emitted line resets the whole stretch — a long tool call that
        // finally prints is not a wedge.
        let mut timers = ReadyIdleTimers::default();
        let signals = FakeActivity::working(0);
        for tick in 1..=1000u32 {
            let now = tick as i64 * c.tick_interval_secs as i64;
            if now % 600 == 0 {
                signals.emit(now);
            }
            let plan = compute_tick(&rows, &signals, &mut timers, &c, now);
            assert!(
                plan.to_fail.is_empty(),
                "tick {tick} ({now}s): a worker emitting every 600s is not wedged"
            );
        }
    }

    /// The one `Working` shape that IS stuck: a row with no `task_run_id`, which
    /// the tick cannot reconcile at all (no signal to read, so no §5 deadline
    /// reaches it). It stays fingerprinted.
    #[test]
    fn a_working_row_with_no_worker_id_is_still_fingerprinted() {
        let rows = vec![mk("A", 0, &[], SubtaskState::Working)];
        let order = topo_order(&rows).unwrap();
        assert_eq!(stall_fingerprint(&rows, &order, &[]).evidence(), "W!:A");
    }

    /// Ready work the concurrency cap cannot admit is waiting on a SLOT, which
    /// is legitimate waiting. Excluding `W:` rows alone would have left this
    /// false stall behind: cap=1, one worker working, three ready rows emitting
    /// an unchanged `R:b|R:c|R:d` every tick with no dispatch possible.
    #[test]
    fn ready_work_waiting_on_a_concurrency_slot_is_never_stalled() {
        let trid = Uuid::new_v4();
        let mut a = mk("a", 0, &[], SubtaskState::Working);
        a.task_run_id = Some(trid);
        let rows = vec![
            a,
            mk("b", 1, &[], SubtaskState::Submitted),
            mk("c", 2, &[], SubtaskState::Submitted),
            mk("d", 3, &[], SubtaskState::Submitted),
        ];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::Working);
        let signals = FakeSignals(sigs);
        let c = OrchestrationRunConfig {
            concurrency_cap: 1,
            ..cfg()
        };
        let mut timers = ReadyIdleTimers::default();
        let mut watch = StallWatch::default();

        for tick in 1..=200u32 {
            let now = tick as i64 * c.tick_interval_secs as i64;
            let plan = compute_tick(&rows, &signals, &mut timers, &c, now);
            assert!(plan.to_dispatch.is_empty(), "tick {tick}: cap is saturated");
            assert!(
                plan.stall_fingerprint.is_empty(),
                "tick {tick}: queued-behind-the-cap is not stuck state: {:?}",
                plan.stall_fingerprint.evidence()
            );
            assert_eq!(
                tick_exit(&plan, &TickOutcome::default(), &mut watch, now, &c),
                None,
                "tick {tick}"
            );
        }
    }

    /// The same exclusion one step further in: a ready set the cap admits only
    /// PARTIALLY. The surplus rows are waiting on a slot exactly as above, and
    /// the run is plainly healthy — it dispatches one row per tick. Under the
    /// old run-wide `dispatch_capped` flag those surplus rows WERE fingerprinted
    /// (slots > 0), and only the run-wide progress veto kept the run alive;
    /// with progress no longer a veto, mis-classifying them would stall a
    /// perfectly busy run.
    #[test]
    fn ready_work_beyond_a_partially_admitting_cap_is_not_stuck() {
        let rows = vec![
            mk("a", 0, &[], SubtaskState::Submitted),
            mk("b", 1, &[], SubtaskState::Submitted),
            mk("c", 2, &[], SubtaskState::Submitted),
        ];
        let c = OrchestrationRunConfig {
            concurrency_cap: 1,
            ..cfg()
        };
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 0);
        assert_eq!(plan.to_dispatch.len(), 1, "one slot, one dispatch decided");
        let decided = plan.to_dispatch[0].clone();
        assert_eq!(
            plan.stall_fingerprint.keys(),
            std::slice::from_ref(&decided),
            "only the decided row is fingerprinted; the other two wait on a slot"
        );
    }

    /// A genuinely stuck run — nothing dispatched, nothing completing, nothing
    /// working, and a row the runner has no coord answer about — still exits
    /// `stalled`, with the reason naming the elapsed window, the fingerprint
    /// (including WHICH coord failure) and the blocked row.
    ///
    /// The row's only reason is a coord block, so it is timed on
    /// `coord_block_stall_after_secs` rather than the row-sized window — the
    /// run still stalls, it just is not ended by an ordinary coord blip.
    #[test]
    fn a_genuinely_stuck_run_is_written_stalled_with_reason() {
        let rows = vec![mk_gated(
            "test",
            0,
            &[],
            "CI green",
            None,
            Some(GATE_STATUS_COORD_UNREACHABLE),
        )];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let mut watch = StallWatch::default();
        let c = cfg();

        let mut exit = None;
        let mut fired_at = None;
        for tick in 1..=500u32 {
            let now = tick as i64 * c.tick_interval_secs as i64;
            let plan = compute_tick(&rows, &signals, &mut timers, &c, now);
            assert_eq!(
                plan.stall_fingerprint.evidence(),
                "C:coord_unreachable:test"
            );
            // Retrying a coord-blocked row moves nothing, so the tick lands no
            // outcome — which is what lets the window accumulate.
            if let Some(e) = tick_exit(&plan, &TickOutcome::default(), &mut watch, now, &c) {
                exit = Some(e);
                fired_at = Some(now);
                break;
            }
        }
        let exit = exit.expect("a stuck run must eventually stall");
        let fired_at = fired_at.unwrap();
        assert!(
            fired_at >= c.coord_block_stall_after_secs,
            "never before the coord window: fired at {fired_at}s, window {}s",
            c.coord_block_stall_after_secs
        );
        assert!(
            fired_at > c.report_timeout_secs.max(c.gone_grace_secs),
            "and never before the §5 recovery deadlines it used to contradict"
        );
        assert_eq!(exit.status(), RunExit::STATUS_STALLED);
        let reason = exit.reason().expect("a stall carries its reason");
        assert!(
            reason.starts_with("Stall detected: test stuck for ")
                && reason.contains("C:coord_unreachable:test")
                && reason.ends_with("; blocked on coord: test"),
            "reason names the row, the window, the stuck state and the block: {reason:?}"
        );
        assert_eq!(exit.loop_phase(), LoopPhase::Error);
    }

    /// **BLOCKER 1 of round 2.** One healthy row must not hide a stuck one.
    ///
    /// Subtask `X`'s gate registration is refused by coord (422 →
    /// `coord_error`); subtask `Y` waits on a gate coord legitimately holds
    /// open. Every tick `to_poll_gate = [Y]` and `blocked_on_coord = [X]`, so
    /// the old run-wide `progressed()` read TRUE because of Y, the window reset,
    /// and X's entry never accumulated a second — the run polled forever at
    /// `runs.status = 'running'`, which is the exact defect this phase exists to
    /// remove, re-created whenever the run had one other answering gate.
    #[test]
    fn a_row_coord_answers_about_does_not_mask_one_it_does_not() {
        let rows = vec![
            mk_gated("X", 0, &[], "CI green", None, Some(GATE_STATUS_COORD_ERROR)),
            mk_gated("Y", 1, &[], "CI green", Some("gate-y"), Some("open")),
        ];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let mut watch = StallWatch::default();
        let c = cfg();

        let mut fired_at = None;
        for tick in 1..=500u32 {
            let now = tick as i64 * c.tick_interval_secs as i64;
            let plan = compute_tick(&rows, &signals, &mut timers, &c, now);
            // The shape the old test built and then only half-checked.
            assert_eq!(plan.to_poll_gate, vec!["Y".to_string()]);
            assert_eq!(plan.blocked_on_coord, vec!["X".to_string()]);
            assert_eq!(plan.stall_fingerprint.evidence(), "C:coord_error:X");
            assert_eq!(
                plan.stall_fingerprint.keys(),
                ["X".to_string()],
                "Y is legitimately waiting; X is stuck"
            );
            // Y's poll lands (coord answers about it) — under the old rule THIS
            // is what reset the window. It changes nothing on Y's row, so it is
            // not even an outcome.
            if let Some(e) = tick_exit(&plan, &TickOutcome::default(), &mut watch, now, &c) {
                assert!(e.reason().unwrap().contains("C:coord_error:X"));
                fired_at = Some(now);
                break;
            }
        }
        assert!(
            fired_at.is_some_and(|f| f >= c.coord_block_stall_after_secs),
            "X must stall on its own clock however healthy Y is: {fired_at:?}"
        );
    }

    /// The other half of BLOCKER 1: `to_dispatch` is a DECISION, not an
    /// outcome. A dispatch that keeps failing leaves the row `Submitted`, so the
    /// next tick re-decides it identically — forever, under a rule that read the
    /// decision as life. Now the row is `R:`-fingerprinted and the failed
    /// dispatch lands no outcome, so the two agree and the run stalls.
    #[test]
    fn a_dispatch_that_never_lands_is_not_mistaken_for_progress() {
        let rows = vec![mk("A", 0, &[], SubtaskState::Submitted)];
        let signals = FakeSignals(Map::new());
        let mut timers = ReadyIdleTimers::default();
        let mut watch = StallWatch::default();
        let c = cfg();
        // What `apply_tick` returns when `dispatcher.dispatch` errored.
        let failed_dispatch = TickOutcome {
            apply_failures: vec!["dispatch:A".to_string()],
            ..Default::default()
        };

        let mut fired_at = None;
        for tick in 1..=200u32 {
            let now = tick as i64 * c.tick_interval_secs as i64;
            let plan = compute_tick(&rows, &signals, &mut timers, &c, now);
            assert_eq!(plan.to_dispatch, vec!["A".to_string()], "re-decided");
            assert_eq!(plan.stall_fingerprint.evidence(), "R:A");
            if let Some(e) = tick_exit(&plan, &failed_dispatch, &mut watch, now, &c) {
                let reason = e.reason().unwrap();
                assert!(
                    reason.contains("R:A") && reason.contains("E:dispatch:A"),
                    "{reason}"
                );
                fired_at = Some(now);
                break;
            }
        }
        assert!(
            fired_at.is_some_and(|f| f >= c.stall_after_secs),
            "{fired_at:?}"
        );

        // A dispatch that LANDS leaves the row Working next tick, so nothing is
        // fingerprinted and nothing accumulates.
        let mut working = mk("A", 0, &[], SubtaskState::Working);
        working.task_run_id = Some(Uuid::new_v4());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&[working], &FakeActivity::working(0), &mut timers, &c, 0);
        assert!(plan.stall_fingerprint.is_empty());
    }

    /// A state write that keeps failing is the one stuck shape that cannot be
    /// recorded on the row — when the row write is what is failing, so is any
    /// marker written the same way. It is carried in the tick OUTCOME instead
    /// and folded into the fingerprint by `tick_exit`.
    #[test]
    fn a_durable_write_that_keeps_failing_is_stall_counted() {
        let trid = Uuid::new_v4();
        let mut a = mk("A", 0, &[], SubtaskState::Working);
        a.task_run_id = Some(trid);
        a.artifact = Some(report());
        let rows = vec![a];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let mut watch = StallWatch::default();
        let c = cfg();
        let write_failed = TickOutcome {
            apply_failures: vec!["complete:A".to_string()],
            ..Default::default()
        };

        let mut fired_at = None;
        for tick in 1..=200u32 {
            let now = tick as i64 * c.tick_interval_secs as i64;
            let plan = compute_tick(&rows, &signals, &mut timers, &c, now);
            assert_eq!(plan.to_complete, vec!["A".to_string()], "re-decided");
            assert!(
                plan.stall_fingerprint.is_empty(),
                "a Working row is not fingerprinted by itself — the outcome is what says it is stuck"
            );
            if let Some(e) = tick_exit(&plan, &write_failed, &mut watch, now, &c) {
                assert!(e.reason().unwrap().contains("E:complete:A"));
                fired_at = Some(now);
                break;
            }
        }
        assert!(
            fired_at.is_some_and(|f| f >= c.stall_after_secs),
            "{fired_at:?}"
        );
    }

    /// The residual arm: a tick that decides nothing, has nothing in flight and
    /// is not done. `InputRequired` is today's instance — no arm dispatches,
    /// completes or fails such a row, and `all_terminal` is false forever.
    #[test]
    fn a_run_with_nothing_actionable_and_nothing_in_flight_is_stuck() {
        let rows = vec![mk("A", 0, &[], SubtaskState::InputRequired)];
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &cfg(), 0);
        assert!(!plan.done, "an InputRequired row is not terminal");
        assert_eq!(
            plan.stall_fingerprint.keys(),
            [NOTHING_ACTIONABLE_KEY.to_string()]
        );
        assert_eq!(
            plan.stall_fingerprint.evidence(),
            "Z:nothing-actionable:A",
            "and it names the rows that will never move"
        );

        // It never fires while something specific IS diagnosed, so it can only
        // ever ADD a verdict, never replace one.
        let diagnosed = vec![mk_gated(
            "A",
            0,
            &[],
            "CI green",
            None,
            Some(GATE_STATUS_COORD_ERROR),
        )];
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&diagnosed, &FakeSignals(Map::new()), &mut timers, &cfg(), 0);
        assert_eq!(plan.stall_fingerprint.evidence(), "C:coord_error:A");
    }

    /// A [`StallFingerprint`] with one entry per key, for driving the watch.
    fn fp(entries: &[(&str, &str)]) -> StallFingerprint {
        let mut f = StallFingerprint::default();
        for (key, entry) in entries {
            f.push(key.to_string(), entry.to_string());
        }
        f
    }

    /// The watch measures how long each ROW has been continuously stuck. A row
    /// that leaves the stuck set restarts its own window on re-entry; a row that
    /// stays fires on its own clock.
    #[test]
    fn stall_watch_measures_each_row_continuously() {
        // The row under test carries `C:` entries, so it is timed on
        // `StallWindows::coord` — and the three windows are DISTINCT here on
        // purpose. Every window test used to set all three to one value, which
        // meant no test could tell the three apart and a swapped pair was
        // invisible to production (`Default` gives coord and transient the
        // same 1800 s) and to the suite alike. Here the assertions below only
        // hold if `coord` is the field that is read.
        let window = 300;
        let windows = StallWindows {
            row: 11,
            coord: window,
            transient: 9_999,
        };
        let mut w = StallWatch::default();
        assert_eq!(w.observe(&fp(&[("x", "C:x")]), 0, windows), None, "first");
        assert_eq!(w.watching(), vec!["x".to_string()]);
        assert_eq!(
            w.observe(&fp(&[("x", "C:x")]), 299, windows),
            None,
            "1 s short — and NOT fired at t=11, which is what `row` would give"
        );
        // x leaves the stuck set — it moved, so its window is over.
        assert_eq!(w.observe(&StallFingerprint::default(), 300, windows), None);
        assert!(w.watching().is_empty());
        // ...and re-entering starts a fresh window rather than inheriting one.
        assert_eq!(w.observe(&fp(&[("x", "C:x")]), 301, windows), None);
        assert_eq!(w.observe(&fp(&[("x", "C:x")]), 599, windows), None);
        let ev = w
            .observe(&fp(&[("x", "C:x")]), 601, windows)
            .expect("300 s continuous");
        assert_eq!(ev.stuck_keys, vec!["x".to_string()]);
        assert_eq!(ev.unchanged_for_secs, 300);
        assert_eq!(ev.fingerprint, "C:x");

        // The same for a reason of the row's own, which the short window times.
        let mut w = StallWatch::default();
        let own = || fp(&[("x", "E:complete:x")]);
        for now in [0, 10] {
            assert_eq!(w.observe(&own(), now, windows), None, "at {now}");
        }
        assert_eq!(w.observe(&StallFingerprint::default(), 11, windows), None);
        for now in [12, 22] {
            assert_eq!(w.observe(&own(), now, windows), None, "at {now}");
        }
        assert!(w.observe(&own(), 23, windows).is_some());
    }

    /// **SHOULD-FIX 4 of round 2.** An OSCILLATING reason must not defeat the
    /// window. A coord behind a load balancer whose instances answer 503 (→
    /// `coord_unreachable`) and 422 (→ `coord_error`) alternately made the
    /// fingerprint STRING change every tick; when the watch keyed on that
    /// string it restarted every 5 s and a 100%-blocked run never stalled. The
    /// key is the row; the token rides along in the evidence only.
    #[test]
    fn an_oscillating_reason_does_not_defeat_the_window() {
        let window = 300;
        // One window for every class — the claim under test is that the KEY,
        // not the reason string, is what continuity is measured on, and the
        // oscillating tokens are both `C:`, so the selection is not in play.
        let windows = StallWindows {
            row: window,
            coord: window,
            transient: window,
        };
        let mut w = StallWatch::default();
        let mut fired = None;
        for tick in 1..=200i64 {
            let now = tick * 5;
            // Alternate the token exactly as the two coord instances would.
            let token = if tick % 2 == 0 {
                "C:coord_unreachable:x"
            } else {
                "C:coord_error:x"
            };
            if let Some(ev) = w.observe(&fp(&[("x", token)]), now, windows) {
                assert_eq!(ev.stuck_keys, vec!["x".to_string()]);
                assert_eq!(ev.fingerprint, token, "the evidence carries WHICH failure");
                fired = Some(now);
                break;
            }
        }
        assert_eq!(
            fired,
            Some(305),
            "the row is stuck throughout — first seen at t=5, fires 300 s later"
        );
    }

    /// And a busy neighbour cannot hold the window open for a stuck row — the
    /// per-row rule stated directly, without the conductor around it.
    #[test]
    fn one_rows_churn_does_not_reset_another_rows_window() {
        let window = 300;
        let windows = StallWindows {
            row: window,
            coord: window,
            transient: window,
        };
        let mut w = StallWatch::default();
        let mut fired = None;
        for tick in 1..=200i64 {
            let now = tick * 5;
            // `stuck` is present every tick; `churn-<n>` is a different row each
            // time, which under a set-equality rule changed the watched value
            // every tick and reset everything.
            let churn = format!("churn-{tick}");
            let entry = format!("R:{churn}");
            if let Some(ev) = w.observe(
                &fp(&[("stuck", "C:x:stuck"), (&churn, &entry)]),
                now,
                windows,
            ) {
                assert_eq!(ev.stuck_keys, vec!["stuck".to_string()]);
                fired = Some(now);
                break;
            }
        }
        assert_eq!(fired, Some(305), "first seen at t=5");
    }

    /// What a row waited for coord or for a slot before does not count towards the
    /// short window. A row that keeps changing between the two kinds of reason is
    /// still bounded, by a long window.
    #[test]
    fn the_short_window_leaves_out_an_earlier_wait() {
        let windows = StallWindows {
            row: 300,
            coord: 1_800,
            transient: 1_800,
        };
        let own = "E:complete:x";
        for waiting in ["C:coord_unreachable:x", "T:x"] {
            let mut w = StallWatch::default();
            for (now, entry) in [(0, waiting), (1_000, waiting), (1_005, own), (1_304, own)] {
                let seen = w.observe(&fp(&[("x", entry)]), now, windows);
                assert_eq!(seen, None, "{entry} at {now}");
            }
            let ev = w.observe(&fp(&[("x", own)]), 1_305, windows);
            assert_eq!(ev.expect("300 s of its own").unchanged_for_secs, 300);

            let mut w = StallWatch::default();
            let fired = (0..9_000).step_by(5).find(|now| {
                let entry = if now % 10 == 0 { waiting } else { own };
                w.observe(&fp(&[("x", entry)]), *now, windows).is_some()
            });
            assert_eq!(fired, Some(1_800), "{waiting} every other tick");
        }
    }

    /// A row that coord answered this tick is not blocked on it any more, and one that
    /// started is not stuck, whatever the plan of the tick says. If the answer could not
    /// be written, that is what the row is stuck on.
    #[test]
    fn an_answer_or_a_start_takes_its_row_out_of_the_stuck_set() {
        let c = cfg();
        let on_coord = ["answered", "unwritten", "silent"];
        let mut stuck = on_coord.map(|row| (row, "C:coord_unreachable")).to_vec();
        stuck.push(("started", "R:started"));
        let plan = TickPlan {
            stall_fingerprint: fp(&stuck),
            blocked_on_coord: on_coord.map(String::from).to_vec(),
            ..Default::default()
        };
        let mut watch = StallWatch::default();
        let nothing = TickOutcome::default();
        assert_eq!(tick_exit(&plan, &nothing, &mut watch, 0, &c), None);
        let outcome = TickOutcome {
            answered: vec!["answered".to_string(), "unwritten".to_string()],
            dispatched: vec!["started".to_string()],
            apply_failures: vec!["gate_persist:unwritten".to_string()],
            ..Default::default()
        };
        let now = c.coord_block_stall_after_secs;
        // A worker that has just started is in flight, so the run goes on.
        assert_eq!(tick_exit(&plan, &outcome, &mut watch, now, &c), None);
        assert_eq!(watch.watching(), vec!["silent", "unwritten"]);
        let outcome = TickOutcome {
            dispatched: Vec::new(),
            ..outcome
        };
        let plan = TickPlan {
            stall_fingerprint: fp(&stuck[..3]),
            ..plan
        };
        let exit =
            tick_exit(&plan, &outcome, &mut watch, now + 5, &c).expect("coord is silent on one");
        let reason = exit.reason().unwrap();
        assert!(reason.contains("silent stuck for 1805s"), "{reason}");
        assert!(reason.ends_with("; blocked on coord: silent"), "{reason}");
        assert_eq!(watch.watching(), vec!["silent", "unwritten"]);
    }

    /// A verify that coord answered without a verdict still waits for coord, and the
    /// reason of a run that ends in that tick says so.
    #[tokio::test]
    async fn the_reason_names_a_verify_that_still_waits() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        *run.gate.err.lock().unwrap() = Some(CoordGateError::Failed("no verdict".into()));
        let (outcome, _) = run.tick(0).await;
        assert_eq!(outcome.answered, vec!["verify"]);
        let plan = TickPlan {
            stall_fingerprint: fp(&[("other", "C:coord_unreachable")]),
            blocked_on_coord: vec!["other".to_string(), "verify".to_string()],
            ..Default::default()
        };
        let mut watch = StallWatch::default();
        let c = cfg();
        assert_eq!(tick_exit(&plan, &outcome, &mut watch, 0, &c), None);
        let now = c.coord_block_stall_after_secs;
        let exit = tick_exit(&plan, &outcome, &mut watch, now, &c).expect("one is stuck");
        let reason = exit.reason().unwrap();
        assert!(
            reason.ends_with("; blocked on coord: other, verify"),
            "{reason}"
        );
    }

    // --- the transient window (plan
    // `2026-09-27-a-transient-dispatch-failure-that-never-clears-leaves-a-conductor-run-unbounded`)

    /// A [`TickOutcome`] carrying nothing but one transient dispatch failure,
    /// which is the shape every test below drives `tick_exit` with.
    fn transient_outcome(task_id: &str) -> TickOutcome {
        TickOutcome {
            transient_failures: vec![task_id.to_string()],
            ..Default::default()
        }
    }

    /// **The defect.** A transient dispatch failure that never clears used to
    /// take the row OUT of the stall fingerprint entirely, so the one row that
    /// was not moving was the one row the detector could never see and the run
    /// ticked at `running` forever (measured: run `68809b35`, 123 ticks, 96
    /// minted `task_run_id`s, no terminal state). It now takes a window.
    #[test]
    fn a_transient_failure_that_never_clears_eventually_ends_the_run() {
        let c = cfg();
        let plan = TickPlan::default();
        let outcome = transient_outcome("A");
        let mut watch = StallWatch::default();

        // Every tick inside the window: still waiting, exactly as before.
        let mut now = 0;
        while now < c.transient_stall_after_secs {
            assert!(
                tick_exit(&plan, &outcome, &mut watch, now, &c).is_none(),
                "t={now}: inside the window a queued row is still waiting"
            );
            now += c.tick_interval_secs as i64;
        }
        // ...and past it, the run is ENDED and the reason names the row.
        let exit = tick_exit(
            &plan,
            &outcome,
            &mut watch,
            c.transient_stall_after_secs,
            &c,
        )
        .expect("a transient condition that never clears is bounded");
        assert_eq!(exit.status(), RunExit::STATUS_STALLED);
        let reason = exit.reason().unwrap();
        assert!(reason.contains("T:A"), "{reason}");
        assert!(
            reason.starts_with("Stall detected: A stuck for"),
            "{reason}"
        );
    }

    /// The other half of the same claim, stated on its own so a regression that
    /// shortened the window would fail HERE rather than only in a slow loop:
    /// ordinary fleet contention — anything short of the window — never ends a
    /// run. The 300 s row-sized window is the wrong one and this pins it.
    ///
    /// **A FORWARD regression only, not a pin on this change.** It passes
    /// against the pre-change code too, where the row was dropped from the
    /// fingerprint outright and so also never ended the run. What the change
    /// is pinned by is
    /// `a_transient_failure_that_never_clears_eventually_ends_the_run` (the
    /// other end of the window) and
    /// `a_transient_row_carries_only_a_t_entry_and_takes_the_long_window` (the
    /// mechanism). This one guards the direction those two could break.
    #[test]
    fn a_transient_failure_inside_the_window_does_not_end_the_run() {
        let c = cfg();
        assert!(
            c.transient_stall_after_secs > c.stall_after_secs,
            "the transient window must be the LONG one, or this test proves nothing"
        );
        let plan = TickPlan::default();
        let outcome = transient_outcome("A");
        let mut watch = StallWatch::default();
        assert!(tick_exit(&plan, &outcome, &mut watch, 0, &c).is_none());
        for now in [
            c.stall_after_secs,
            c.stall_after_secs * 2,
            c.transient_stall_after_secs - 1,
        ] {
            assert!(
                tick_exit(&plan, &outcome, &mut watch, now, &c).is_none(),
                "t={now}: a busy fleet is not a stalled run"
            );
        }
    }

    /// A row that dispatches on one tick and is refused on the next never
    /// accrues a window: leaving the fingerprint is what resets continuity, and
    /// that is unchanged by the `T:` entry. A fleet that is intermittently full
    /// — the normal case — therefore cannot stall a run however long the run
    /// lasts.
    ///
    /// **A FORWARD regression only**, on the same reading as the test above:
    /// the pre-change code passes it as well, because a dropped row also never
    /// accrues a window. Its job is to stop a future change buying boundedness
    /// at the cost of stalling every intermittently-contended run.
    #[test]
    fn alternating_transient_failure_and_progress_never_accrues_a_window() {
        let c = cfg();
        let plan = TickPlan::default();
        let refused = transient_outcome("A");
        let moved = TickOutcome::default();
        let mut watch = StallWatch::default();
        // 4x the window in wall clock, alternating every tick.
        let mut now = 0;
        let mut tick = 0;
        while now < c.transient_stall_after_secs * 4 {
            let outcome = if tick % 2 == 0 { &refused } else { &moved };
            assert!(
                tick_exit(&plan, outcome, &mut watch, now, &c).is_none(),
                "t={now}: the row moved every other tick — it is not stuck"
            );
            now += c.tick_interval_secs as i64;
            tick += 1;
        }
    }

    /// **Pins the remove-then-push ORDER.** The plan's fingerprint already
    /// carries `R:A` for the dispatch this tick decided; `tick_exit` must drop
    /// the whole row before pushing `T:A`, or the row carries both entries,
    /// [`StallFingerprint::transient_only_keys`] does not return it, and it
    /// silently takes the 300 s default window instead of the long one — ending
    /// healthy runs, which is the failure mode this plan exists to prevent.
    #[test]
    fn a_transient_row_carries_only_a_t_entry_and_takes_the_long_window() {
        let c = cfg();
        let plan = TickPlan {
            stall_fingerprint: fp(&[("A", "R:A")]),
            ..Default::default()
        };
        let outcome = transient_outcome("A");
        let mut watch = StallWatch::default();

        // The row is watched from the first tick...
        assert!(tick_exit(&plan, &outcome, &mut watch, 0, &c).is_none());
        assert_eq!(watch.watching(), vec!["A".to_string()]);
        // ...and it is NOT on the row-sized window, which only holds if the
        // `R:` the plan pushed was removed.
        assert!(
            tick_exit(&plan, &outcome, &mut watch, c.stall_after_secs, &c).is_none(),
            "a `T:`-only row is NOT on the row-sized window"
        );
        // Past the long window it fires, and the EVIDENCE is read back out of
        // the exit `tick_exit` actually produced — never out of a fingerprint
        // the test rebuilt for itself. This block used to clone the plan's
        // fingerprint and re-run `remove_key` + `push` inline before asserting
        // on the result, which asserts on two lines of the test rather than on
        // the two lines under review: delete the production change and it
        // still passed.
        let exit = tick_exit(
            &plan,
            &outcome,
            &mut watch,
            c.transient_stall_after_secs,
            &c,
        )
        .expect("it is on the long one");
        let reason = exit.reason().unwrap();
        assert!(reason.contains("T:A"), "{reason}");
        assert!(
            !reason.contains("R:A"),
            "the `R:` the plan pushed must be GONE — with it the row is not \
             transient-only and would have fired 1500 s earlier: {reason}"
        );
    }

    /// The "EVERY reason" rule, stated on the predicate itself: a row carrying
    /// a `T:` AND an `E:` is stuck for a reason of its own and is NOT
    /// transient-only, so it takes the short window — exactly as
    /// [`StallFingerprint::coord_only_keys`] treats the same shape.
    ///
    /// Note what this does and does not say about [`tick_exit`]. There, the
    /// `E:` loop runs BEFORE the transient loop, and the transient loop's
    /// `remove_key` discards it — so a row that transient-failed a dispatch and
    /// failed another op the same tick reaches the watch carrying `T:` alone
    /// and takes the LONG window. That is the plan's disclosed residual,
    /// accepted knowingly: today such a row gets no window at all, so it is
    /// strictly better. This test pins the predicate, which is what would have
    /// to change to close the residual.
    #[test]
    fn a_row_with_a_non_transient_reason_beside_it_is_not_transient_only() {
        let mut f = fp(&[("A", "T:A")]);
        assert_eq!(f.transient_only_keys(), vec!["A".to_string()]);
        f.push("A".to_string(), "E:complete:A".to_string());
        assert!(
            f.transient_only_keys().is_empty(),
            "a row stuck for a reason of its own gets the short window"
        );
    }

    /// **D1a.** A fired transient window does NOT end a run that still has live
    /// workers: a stall exit returns from the reconciler and orphans their
    /// sessions. NOT because the condition "was about to lift" — the fan-out
    /// bound is fleet-wide, so this run's workers finishing may free nothing
    /// ([`TickPlan::in_flight_workers`]). The window keeps accumulating
    /// underneath the guard, so the stall fires the moment the run has nothing
    /// live — which is the state the defect actually occurred in, and which is
    /// what keeps the guard from being an exemption in disguise.
    #[test]
    fn a_fired_transient_window_does_not_end_a_run_with_a_live_worker() {
        let c = cfg();
        let busy = TickPlan {
            in_flight_workers: vec!["W".to_string()],
            ..Default::default()
        };
        let outcome = transient_outcome("A");
        let mut watch = StallWatch::default();
        for now in [
            0,
            c.transient_stall_after_secs,
            c.transient_stall_after_secs * 4,
        ] {
            assert!(
                tick_exit(&busy, &outcome, &mut watch, now, &c).is_none(),
                "t={now}: a queued row must not kill a run with a healthy worker in it"
            );
        }
        // The worker finishes. Nothing is live, and the window that has been
        // running underneath the guard fires immediately — no extra wait.
        let idle = TickPlan::default();
        assert!(
            tick_exit(
                &idle,
                &outcome,
                &mut watch,
                c.transient_stall_after_secs * 4,
                &c
            )
            .is_some(),
            "and the moment the run has nothing live, the accumulated window fires"
        );
    }

    /// **The in-flight guard's `warn!` is EDGE-TRIGGERED.** Before the
    /// transient arm existed the guard needed the whole fired set to be
    /// coord-blocked, which is a rare condition; a `T:` row now qualifies, so
    /// one long-running worker beside one row queued behind a fleet bound held
    /// by peers satisfies it — and that is an ordinary busy box, re-evaluated
    /// every 5 s for as long as the worker lasts. The transition and any
    /// change of the held-open set are the information; the repetition is not.
    ///
    /// Asserted on the memo rather than on the log line, which is what a test
    /// can actually see: [`StallWatch::announce_held_open`] returns `true`
    /// exactly when the guard warns.
    #[test]
    fn the_in_flight_guard_warns_on_the_edge_not_every_tick() {
        let c = cfg();
        let busy = TickPlan {
            in_flight_workers: vec!["W".to_string()],
            ..Default::default()
        };
        let outcome = transient_outcome("A");
        let mut watch = StallWatch::default();

        // Inside the window nothing fires, so the guard is not reached and has
        // announced nothing.
        assert!(tick_exit(&busy, &outcome, &mut watch, 0, &c).is_none());
        assert_eq!(watch.held_open_for, None, "the window has not fired yet");

        assert_eq!(watch.held_open_announcements, 0);

        // The window fires: the guard holds the run open and SAYS so — ONCE,
        // across 200 further ticks of the identical condition. Unconditional,
        // that is 201 `warn!` lines.
        let mut now = c.transient_stall_after_secs;
        assert!(tick_exit(&busy, &outcome, &mut watch, now, &c).is_none());
        assert_eq!(watch.held_open_for.as_deref(), Some(&["A".to_string()][..]));
        assert_eq!(watch.held_open_announcements, 1);
        for _ in 0..200 {
            now += c.tick_interval_secs as i64;
            assert!(tick_exit(&busy, &outcome, &mut watch, now, &c).is_none());
        }
        assert_eq!(
            watch.held_open_announcements, 1,
            "200 ticks of the same hold are one line, not 201"
        );

        // A SECOND row appears. On the tick it joins it has served none of its
        // own window, so the guard is still holding open for `A` alone and
        // says nothing new...
        let both = TickOutcome {
            transient_failures: vec!["A".to_string(), "B".to_string()],
            ..Default::default()
        };
        now += c.tick_interval_secs as i64;
        assert!(tick_exit(&busy, &both, &mut watch, now, &c).is_none());
        assert_eq!(watch.held_open_for.as_deref(), Some(&["A".to_string()][..]));
        assert_eq!(watch.held_open_announcements, 1);

        // ...and once `B` has served ITS window the held-open set changes,
        // which IS news and speaks again.
        now += c.transient_stall_after_secs;
        assert!(tick_exit(&busy, &both, &mut watch, now, &c).is_none());
        assert_eq!(
            watch.held_open_for.as_deref(),
            Some(&["A".to_string(), "B".to_string()][..]),
            "a changed held-open set re-announces"
        );
        assert_eq!(watch.held_open_announcements, 2);

        // The worker finishes: the guard no longer applies, the run ends, and
        // the memo is cleared so a LATER hold is a fresh episode.
        let idle = TickPlan::default();
        assert!(tick_exit(&idle, &both, &mut watch, now, &c).is_some());
        assert_eq!(watch.held_open_for, None);
    }

    /// A mixed run is not held open by the guard: the guard covers `C:`/`T:`
    /// rows only, so a row stuck for a reason of its OWN still ends the run
    /// while workers are live — otherwise a single queued subtask would make
    /// any run with a worker in it unstallable.
    #[test]
    fn a_row_stuck_on_its_own_account_still_ends_a_run_with_a_live_worker() {
        let c = cfg();
        let busy = TickPlan {
            in_flight_workers: vec!["W".to_string()],
            ..Default::default()
        };
        let outcome = TickOutcome {
            transient_failures: vec!["A".to_string()],
            apply_failures: vec!["complete:B".to_string()],
            ..Default::default()
        };
        let mut watch = StallWatch::default();
        assert!(tick_exit(&busy, &outcome, &mut watch, 0, &c).is_none());
        let exit = tick_exit(&busy, &outcome, &mut watch, c.stall_after_secs, &c)
            .expect("B is stuck on its own account and the guard does not cover it");
        assert!(exit.reason().unwrap().contains("E:complete:B"));
    }

    /// `transient_stall_after_secs` deserializes from a stored `runs.config`
    /// row written before the knob existed — `#[serde(default)]` on the struct,
    /// so the boot sweep relaunches an old run rather than refusing it.
    #[test]
    fn a_stored_config_without_the_transient_knob_still_deserializes() {
        let stored = r#"{"tick_interval_secs":5,"concurrency_cap":3,
            "report_timeout_secs":90,"report_reprompt_grace_secs":90,
            "gone_grace_secs":60,"working_silence_secs":1800,
            "stall_after_secs":300,"coord_block_stall_after_secs":1800}"#;
        let c: OrchestrationRunConfig = serde_json::from_str(stored).expect("stored config");
        assert_eq!(
            c.transient_stall_after_secs,
            OrchestrationRunConfig::default().transient_stall_after_secs,
            "a knob added after the row was written comes from Default"
        );
    }

    // --- the drain-deferral log rate limiter (Phase 3) ---------------------

    /// The `DeferredByDrain` arm is logged at `info!` — the DEFAULT filter
    /// level, where it used to emit nothing at all — but ONCE per deferral
    /// episode rather than once per 5 s tick, which is what the `debug!` it
    /// replaced was avoiding. First deferral logs; the same episode on every
    /// later tick does not; a CHANGED episode logs again, because a different
    /// drain (or a drain state that became unreadable) is new information.
    #[test]
    fn a_drain_deferral_logs_once_per_episode_not_once_per_tick() {
        let mut log = DrainDeferLog::default();
        let run = Uuid::new_v4();
        let reason = "device drained until 2026-09-27T12:00:00Z";

        assert!(
            log.should_log(run, "A", DeferClass::Drained, reason),
            "the first deferral speaks"
        );
        for tick in 0..100 {
            assert!(
                !log.should_log(run, "A", DeferClass::Drained, reason),
                "tick {tick}: the same episode is not re-announced"
            );
        }
        assert!(
            log.should_log(run, "A", DeferClass::Unknown, "drain state unreadable"),
            "a drain that became unreadable is a different episode"
        );
        assert!(!log.should_log(run, "A", DeferClass::Unknown, "drain state unreadable"));
    }

    /// **The defect the reviewer found in the rate limiter: it was inert in
    /// the most likely drain state.** The memo keyed on the reason STRING, and
    /// two of the three producers of an `Unknown` reason interpolate a number
    /// that moves every tick — `DrainTracker::miss` the consecutive-miss
    /// count, `effective_state` the heartbeat's age in seconds. With the
    /// heartbeat dead the text was therefore never twice the same and the
    /// limiter suppressed nothing: `info!` per queued subtask per tick, at the
    /// default filter level, which is the noise the `debug!` existed to avoid.
    ///
    /// The episode, not the text, is the key. This test drives the two real
    /// generators' shapes.
    #[test]
    fn a_reason_that_moves_every_tick_is_still_one_episode() {
        let mut log = DrainDeferLog::default();
        let run = Uuid::new_v4();

        // `effective_state`: the age is recomputed on every read.
        assert!(log.should_log(
            run,
            "A",
            DeferClass::Unknown,
            "no drain read for 5s (the heartbeat is not ticking)"
        ));
        for age in (10..600).step_by(5) {
            let reason = format!("no drain read for {age}s (the heartbeat is not ticking)");
            assert!(
                !log.should_log(run, "A", DeferClass::Unknown, &reason),
                "age={age}: a re-worded Unknown is not a new episode"
            );
        }
        // `DrainTracker::miss`: the miss count only ever increases.
        for misses in 3..200 {
            let reason = format!("{misses} consecutive failed drain read(s); last: timeout");
            assert!(
                !log.should_log(run, "A", DeferClass::Unknown, &reason),
                "misses={misses}: still the same unreadable-drain episode"
            );
        }
        // ...and coord answering again with a real drain IS a new episode.
        assert!(log.should_log(
            run,
            "A",
            DeferClass::Drained,
            "coord has drained this device until 2026-09-27T12:00:00Z"
        ));
    }

    /// The other side of the same coin: for a `Drained` deferral the reason IS
    /// stable — built from the drain's `until` and the operator's text, both
    /// fixed for the life of one drain — so it is kept in the episode key, and
    /// a SECOND drain with a different expiry announces itself. This is what
    /// the memo would otherwise need the `until` plumbed through for.
    #[test]
    fn a_different_drain_is_a_different_episode() {
        let mut log = DrainDeferLog::default();
        let run = Uuid::new_v4();
        let first = "coord has drained this device until 2026-09-27T12:00:00Z (rebuild)";
        let second = "coord has drained this device until 2026-09-27T18:00:00Z (rebuild)";

        assert!(log.should_log(run, "A", DeferClass::Drained, first));
        assert!(!log.should_log(run, "A", DeferClass::Drained, first));
        assert!(
            log.should_log(run, "A", DeferClass::Drained, second),
            "a drain with a different expiry is new information"
        );
    }

    /// The memo is per ROW and per RUN, and [`DrainDeferLog::clear`] starts a
    /// new episode for a row.
    ///
    /// **Scope, stated because the name used to overreach.** This exercises
    /// `DrainDeferLog` in isolation — it calls `clear` itself, so it says
    /// nothing about `apply_tick` calling it. That wiring is one line now, not
    /// three: `apply_tick` asks [`ends_drain_defer_episode`] once per dispatch
    /// result and clears on `true`, and the predicate is pinned exhaustively
    /// by `every_dispatch_outcome_but_another_deferral_ends_the_episode`.
    #[test]
    fn the_drain_deferral_memo_is_keyed_per_row_and_per_run() {
        let mut log = DrainDeferLog::default();
        let run = Uuid::new_v4();
        let other_run = Uuid::new_v4();
        let reason = "device drained";

        assert!(log.should_log(run, "A", DeferClass::Drained, reason));
        assert!(
            log.should_log(run, "B", DeferClass::Drained, reason),
            "a different row speaks"
        );
        assert!(
            log.should_log(other_run, "A", DeferClass::Drained, reason),
            "the same row in a different run speaks"
        );
        assert!(!log.should_log(run, "A", DeferClass::Drained, reason));

        // The row dispatched (or failed for another reason) — the episode is
        // over, so the next deferral is announced rather than swallowed.
        log.clear(run, "A");
        assert!(
            log.should_log(run, "A", DeferClass::Drained, reason),
            "a new episode speaks"
        );
        assert!(
            !log.should_log(run, "B", DeferClass::Drained, reason),
            "and B is unaffected"
        );
    }

    /// The rule `apply_tick` applies to every dispatch result, exhaustively
    /// over the four shapes. Only another drain deferral KEEPS the memo.
    #[test]
    fn every_dispatch_outcome_but_another_deferral_ends_the_episode() {
        assert!(ends_drain_defer_episode(&Ok(Uuid::new_v4())), "dispatched");
        assert!(
            ends_drain_defer_episode(&Err(DispatchError::Transient("bound full".into()))),
            "a full fan-out bound is a different condition — the drain episode is over"
        );
        assert!(
            ends_drain_defer_episode(&Err(DispatchError::Failed("no worktree".into()))),
            "a hard failure ends it too"
        );
        assert!(
            !ends_drain_defer_episode(&Err(DispatchError::DeferredByDrain {
                message: "drained".into(),
                class: DeferClass::Drained,
            })),
            "still deferred — the episode continues and must stay quiet"
        );
    }

    /// **The memo is bounded by the RUN, not by the dispatch arms.** `clear`
    /// fires only from `apply_tick`, so a row still deferred when its run ends
    /// — the ordinary way a drained run ends — was never reached by it, and
    /// its entry survived for the life of a process that lives for days. The
    /// doc comment claimed the opposite ("only rows currently deferred are
    /// held"). `clear_run` is what actually bounds it, and
    /// [`DrainDeferRunGuard`] calls it from `Drop` so every exit path of
    /// `run_orchestration` is covered rather than the subset that was
    /// annotated.
    #[test]
    fn a_runs_deferral_memos_do_not_outlive_the_run() {
        let mut log = DrainDeferLog::default();
        let ending = Uuid::new_v4();
        let peer = Uuid::new_v4();
        for row in ["A", "B", "C"] {
            assert!(log.should_log(ending, row, DeferClass::Drained, "drained"));
            assert!(log.should_log(peer, row, DeferClass::Drained, "drained"));
        }
        assert_eq!(log.len(), 6);

        log.clear_run(ending);
        assert_eq!(log.len(), 3, "only the ending run's rows go");
        assert!(
            log.should_log(ending, "A", DeferClass::Drained, "drained"),
            "the ended run left nothing behind"
        );
        assert!(
            !log.should_log(peer, "A", DeferClass::Drained, "drained"),
            "a LIVE peer run's memo is untouched — this reaps by run, not globally"
        );
    }

    /// The guard is dropped on every exit of `run_orchestration`, including
    /// the ones that `return` without touching the memo. Driven here over the
    /// process-global map the real guard uses, with run ids unique to this
    /// test so it cannot collide with a peer test.
    #[test]
    fn the_run_guard_reaps_the_memo_on_any_exit() {
        let run = Uuid::new_v4();
        {
            let _guard = DrainDeferRunGuard(run);
            assert!(drain_defer_log().should_log(run, "A", DeferClass::Drained, "drained"));
            assert!(!drain_defer_log().should_log(run, "A", DeferClass::Drained, "drained"));
        }
        assert!(
            drain_defer_log().should_log(run, "A", DeferClass::Drained, "drained"),
            "the guard's Drop reaped the run's rows"
        );
        drain_defer_log().clear_run(run);
    }

    /// A DESIGN failure is a `failed` run carrying the design error — never a
    /// `complete` on zero subtasks.
    #[test]
    fn design_failure_exit_is_failed_with_the_error() {
        let exit = RunExit::design_failed("design AI call failed: claude --print exited 1");
        assert_eq!(exit.status(), "failed");
        assert_eq!(
            exit.reason(),
            Some("DESIGN bootstrap failed: design AI call failed: claude --print exited 1")
        );
        assert_eq!(exit.loop_phase(), LoopPhase::Error);
        // And the one exit that carries no reason is completion.
        assert_eq!(RunExit::Complete.status(), "complete");
        assert_eq!(RunExit::Complete.reason(), None);
        assert_eq!(RunExit::Complete.loop_phase(), LoopPhase::Complete);
    }

    /// A subtask the runner has no coord ANSWER about is a TYPED block in both
    /// flavours: `coord_unreachable` (could not ask) and `coord_error` (coord
    /// answered and refused). Both are still retried, neither retry is
    /// progress, both rows are IN the stall fingerprint carrying their token —
    /// unlike a gate coord is genuinely holding open, which is excluded.
    #[test]
    fn coord_blocked_rows_are_typed_and_count_toward_stall() {
        struct Case {
            name: &'static str,
            token: &'static str,
            gate_id: Option<&'static str>,
            want_in_register: bool,
            want_in_poll: bool,
        }
        let cases = [
            Case {
                name: "registration unreachable → re-registered, fingerprinted",
                token: GATE_STATUS_COORD_UNREACHABLE,
                gate_id: None,
                want_in_register: true,
                want_in_poll: false,
            },
            Case {
                name: "poll unreachable → re-polled (same gate), fingerprinted",
                token: GATE_STATUS_COORD_UNREACHABLE,
                gate_id: Some("gate-1"),
                want_in_register: false,
                want_in_poll: true,
            },
            Case {
                name: "registration refused by a reachable coord → fingerprinted",
                token: GATE_STATUS_COORD_ERROR,
                gate_id: None,
                want_in_register: true,
                want_in_poll: false,
            },
            Case {
                name: "poll refused by a reachable coord → fingerprinted",
                token: GATE_STATUS_COORD_ERROR,
                gate_id: Some("gate-1"),
                want_in_register: false,
                want_in_poll: true,
            },
        ];
        for c in &cases {
            let rows = vec![mk_gated(
                "test",
                0,
                &[],
                "CI green",
                c.gate_id,
                Some(c.token),
            )];
            assert!(blocked_on_coord(&rows[0]), "{}", c.name);
            assert_eq!(coord_block(&rows[0]), Some(c.token), "{}", c.name);
            let order = topo_order(&rows).unwrap();
            assert_eq!(
                stall_fingerprint(&rows, &order, &[]).evidence(),
                format!("C:{}:test", c.token),
                "{}: the coord-blocked row is IN the fingerprint, with its token",
                c.name
            );

            let mut timers = ReadyIdleTimers::default();
            let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &cfg(), 0);
            assert_eq!(
                plan.blocked_on_coord,
                vec!["test".to_string()],
                "{}",
                c.name
            );
            assert_eq!(
                plan.to_register_gate.contains(&"test".to_string()),
                c.want_in_register,
                "{}: retry-by-registration",
                c.name
            );
            assert_eq!(
                plan.to_poll_gate.contains(&"test".to_string()),
                c.want_in_poll,
                "{}: retry-by-poll",
                c.name
            );
            assert!(plan.to_dispatch.is_empty(), "{}: never dispatched", c.name);
        }

        // Contrast: the same row with an OPEN gate (coord answered) is excluded
        // from the fingerprint — unchanged §3.5. It is NOT excluded because the
        // poll "counts as progress"; it is excluded because coord told us to
        // wait, which is the only reason that ever justified it.
        let open = vec![mk_gated(
            "test",
            0,
            &[],
            "CI green",
            Some("gate-1"),
            Some("open"),
        )];
        let order = topo_order(&open).unwrap();
        assert!(stall_fingerprint(&open, &order, &[]).is_empty());
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&open, &FakeSignals(Map::new()), &mut timers, &cfg(), 0);
        assert!(plan.blocked_on_coord.is_empty());
        assert_eq!(plan.to_poll_gate, vec!["test".to_string()]);
    }

    /// A DriftVerdict verify whose verdict read keeps failing is `Working`, so
    /// the §5 worker deadlines never touch it (it is diverted to the verify path
    /// before them) and — once `W:` rows left the fingerprint — nothing else
    /// would either while coord cannot be reached. Its typed coord block is what
    /// keeps it visible and stall-counted, in a lifecycle state the
    /// `Submitted`-only predicate could not see. While coord does answer, the
    /// verify has a deadline of its own and is no entry.
    #[test]
    fn a_verify_whose_verdict_read_keeps_failing_is_fingerprinted() {
        let trid = Uuid::new_v4();
        let mut v = mk("verify", 0, &[], SubtaskState::Working);
        v.expected_output = "DriftVerdict shows no drift".to_string();
        v.task_run_id = Some(trid);
        v.artifact = Some(report());
        // The same row WITHOUT the token, to contrast against.
        let healthy = v.clone();
        let mut answered = v.clone();
        answered.gate_status = Some(GATE_STATUS_COORD_ERROR.to_string());
        v.gate_status = Some(GATE_STATUS_COORD_UNREACHABLE.to_string());

        let order = topo_order(&[v.clone()]).unwrap();
        assert_eq!(
            stall_fingerprint(&[v.clone()], &order, &[]).evidence(),
            "C:coord_unreachable:verify"
        );
        assert!(stall_fingerprint(&[answered], &order, &[]).is_empty());
        // Without the token the same row is a healthy in-flight worker: excluded.
        assert!(stall_fingerprint(&[healthy], &order, &[]).is_empty());

        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&[v], &FakeSignals(sigs), &mut timers, &cfg(), 0);
        assert_eq!(plan.to_verify_drift, vec!["verify".to_string()]);
        assert_eq!(plan.blocked_on_coord, vec!["verify".to_string()]);
    }

    /// What an outcome says, and what it deliberately does not. Only things that
    /// LANDED are listed; a side effect that was attempted and failed is an
    /// `apply_failures` entry, which `tick_exit` turns into a fingerprint entry
    /// rather than into evidence of life.
    /// The two designs this type merged disagree only on WHICH failures are
    /// transient, and every caller reads that through one accessor: `apply_tick`
    /// to decide `transient_failures` vs `apply_failures`, and `tick_exit` to
    /// decide WHICH WINDOW the row's stall-fingerprint key is timed on. A drain
    /// deferral is as transient as a full fan-out bound — in both the row is
    /// queued and will dispatch once a condition OUTSIDE this run clears — so
    /// both take the long `transient_stall_after_secs` window, and counting
    /// either on the row-sized one would stall a healthy run.
    #[test]
    fn a_drain_deferral_is_as_transient_as_a_full_fanout_bound() {
        assert!(
            DispatchError::DeferredByDrain {
                message: "drained".to_string(),
                class: DeferClass::Drained,
            }
            .transient(),
            "a device drain lifts on its own; the subtask stays Submitted"
        );
        assert!(
            DispatchError::Transient("bound full".to_string()).transient(),
            "the fleet-wide fan-out bound frees on its own"
        );
        assert!(
            !DispatchError::Failed("worktree acquisition failed".to_string()).transient(),
            "everything else re-decides identically forever and must accrue stall time"
        );
        assert!(
            !DispatchError::from("a bare string is a hard failure".to_string()).transient(),
            "From<String> maps to Failed, so an untyped error is never forgiven"
        );
    }

    #[test]
    fn an_outcome_lists_what_landed_and_names_what_did_not() {
        let empty = TickOutcome::default();
        assert_eq!(empty.summary(), "", "a tick that did nothing says nothing");

        let o = TickOutcome {
            dispatched: vec!["a".to_string()],
            completed: vec!["b".to_string()],
            failed: vec![],
            apply_failures: vec!["dispatch:c".to_string()],
            transient_failures: vec!["d".to_string()],
            answered: vec!["e".to_string()],
            no_verdict: vec![],
            done: false,
        };
        assert_eq!(
            o.summary(),
            "dispatched=a completed=b did-not-land=dispatch:c waiting-for-a-slot=d",
            "a transient failure is REPORTED but is not a did-not-land"
        );

        // The failure becomes a stall-counted fingerprint entry KEYED ON THE
        // ROW, so a row that fails a dispatch one tick and a state write the
        // next is continuously stuck rather than two half-windows.
        let mut watch = StallWatch::default();
        let plan = TickPlan::default();
        let c = cfg();
        assert_eq!(tick_exit(&plan, &o, &mut watch, 0, &c), None);
        // BOTH rows are watched. `d` used to be dropped from the fingerprint
        // outright — the exemption that left a never-clearing transient
        // condition invisible to the detector forever. It is now kept, on its
        // own long window: `c` fires at `stall_after_secs` and `d` not until
        // `transient_stall_after_secs`, which the asserts below pin.
        assert_eq!(
            watch.watching(),
            vec!["c".to_string(), "d".to_string()],
            "the did-not-land row AND the transient row are both watched"
        );
        let other = TickOutcome {
            apply_failures: vec!["complete:c".to_string()],
            ..Default::default()
        };
        let exit = tick_exit(&plan, &other, &mut watch, c.stall_after_secs, &c)
            .expect("the row was stuck across both attempts");
        let reason = exit.reason().unwrap();
        assert!(reason.contains("E:complete:c"));
        assert!(
            reason.starts_with("Stall detected: c stuck for"),
            "`c` alone ended the run: {reason}"
        );
        // Why `d` is absent, stated exactly. NOT "it is on the long transient
        // window and nowhere near it" — that was the reason this assert used
        // to give and it is the wrong one. `other` carries no
        // `transient_failures`, so the second tick's fingerprint has no `d`
        // key at all, `seen_since.retain` dropped it, and it left the watch
        // entirely. The long window is why `d` did not fire on the FIRST
        // tick's 300 s; it is not why `d` is missing from this evidence.
        assert_eq!(
            watch.watching(),
            vec!["c".to_string()],
            "`d` stopped failing, so it left the stuck set — the transient \
             window never came into it"
        );
    }

    /// `finish_run` writes the exit to the run ROW (status + reason) before it
    /// touches the in-memory loop state; `orchestration_run_status`'s
    /// reader then finds the reason after the reconciler is gone.
    #[tokio::test]
    async fn finish_run_writes_status_and_reason_to_the_run_row() {
        let pg = PgDb::new_for_test().await;
        let cases: [(RunExit, &str, Option<&str>, LoopPhase); 3] = [
            (
                RunExit::failed("Circular dependency detected in subtask DAG"),
                "failed",
                Some("Circular dependency detected in subtask DAG"),
                LoopPhase::Error,
            ),
            (
                RunExit::stalled(
                    StallEvidence {
                        fingerprint: "C:coord_unreachable:test".to_string(),
                        stuck_keys: vec!["test".to_string()],
                        unchanged_for_secs: 300,
                    },
                    &["test".to_string()],
                ),
                "stalled",
                Some(
                    "Stall detected: test stuck for 300s: \
                     C:coord_unreachable:test; blocked on coord: test",
                ),
                LoopPhase::Error,
            ),
            (RunExit::Complete, "complete", None, LoopPhase::Complete),
        ];
        for (exit, want_status, want_reason, want_phase) in cases {
            let run_id = Uuid::new_v4();
            pg.create_run(run_id, "exit run", None, &["test".to_string()], "running")
                .await
                .expect("create_run");
            let loop_state: SharedLoopState = Arc::new(tokio::sync::Mutex::new(
                super::super::loop_engine::LoopState::new(),
            ));
            {
                let mut st = loop_state.lock().await;
                st.running = true;
                st.phase = LoopPhase::Reconciling;
            }

            finish_run(&pg, &loop_state, run_id, exit).await;

            let row = pg.get_run(run_id).await.expect("get_run").expect("row");
            assert_eq!(row.status, want_status, "durable status for {want_status}");
            assert_eq!(
                row.status_reason.as_deref(),
                want_reason,
                "durable reason for {want_status}"
            );
            let st = loop_state.lock().await;
            assert!(!st.running);
            assert_eq!(st.phase, want_phase);
            assert_eq!(st.error.as_deref(), want_reason);
            drop(st);

            let conn = pg.pool().get().await.expect("conn");
            let _ = conn
                .execute(
                    "DELETE FROM orchestration.runs WHERE run_id = $1",
                    &[&run_id],
                )
                .await;
        }
    }

    /// The mirror image of the Stop-overwrites-a-stall fix: the RECONCILER must
    /// not overwrite a `stopped` either. The operator presses Stop, the row
    /// moves `running → stopped`, and the conductor is mid-tick with its exit
    /// already decided — one tick wide, and `finish_run`'s write used to be
    /// unconditional, so `stopped` became `stalled`/`complete`.
    #[tokio::test]
    async fn finish_run_does_not_overwrite_a_run_stopped_out_from_under_it() {
        let pg = PgDb::new_for_test().await;
        for exit in [
            RunExit::stalled(
                StallEvidence {
                    fingerprint: "C:coord_error:test".to_string(),
                    stuck_keys: vec!["test".to_string()],
                    unchanged_for_secs: 300,
                },
                &[],
            ),
            RunExit::Complete,
        ] {
            let run_id = Uuid::new_v4();
            pg.create_run(
                run_id,
                "stopped run",
                None,
                &["test".to_string()],
                "running",
            )
            .await
            .expect("create_run");
            // The operator's Stop lands first (this is exactly what
            // `stop_orchestration_run` writes).
            assert!(pg
                .set_run_status_if_running(run_id, "stopped", Some("stop requested"))
                .await
                .expect("stop write"));

            let loop_state: SharedLoopState = Arc::new(tokio::sync::Mutex::new(
                super::super::loop_engine::LoopState::new(),
            ));
            finish_run(&pg, &loop_state, run_id, exit).await;

            let row = pg.get_run(run_id).await.expect("get_run").expect("row");
            assert_eq!(row.status, "stopped", "the operator's verdict survives");
            assert_eq!(row.status_reason.as_deref(), Some("stop requested"));
            // The in-memory state still settles — the reconciler HAS returned.
            let st = loop_state.lock().await;
            assert!(!st.running);
            drop(st);

            let conn = pg.pool().get().await.expect("conn");
            let _ = conn
                .execute(
                    "DELETE FROM orchestration.runs WHERE run_id = $1",
                    &[&run_id],
                )
                .await;
        }
    }

    /// A DriftVerdict read that fails is recorded on the VERIFY row (which is
    /// `Working`, so no §5 deadline and no `W:` fingerprint entry bound it),
    /// and a later successful read clears the block before the verdict lands.
    #[tokio::test]
    async fn drift_verdict_failure_is_recorded_on_the_verify_row_then_cleared() {
        let pg = PgDb::new_for_test().await;
        let run_id = Uuid::new_v4();
        pg.create_run(run_id, "verify run", None, &["test".to_string()], "running")
            .await
            .expect("create_run");
        let trid = Uuid::new_v4();
        let mut v = mk("verify", 0, &[], SubtaskState::Working);
        v.run_id = run_id;
        v.expected_output = "DriftVerdict shows no drift".to_string();
        v.task_run_id = Some(trid);
        v.artifact = Some(report());
        pg.upsert_subtask(&v).await.expect("upsert verify");

        let dispatcher = FakeDispatcher::default();
        let gate = FakeCoordGateClient::with_gate_id("unused");
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let c = cfg();
        let verify_row = |rows: &[Subtask]| {
            rows.iter()
                .find(|s| s.task_id == "verify")
                .cloned()
                .expect("verify row")
        };

        // The twin read fails (coord answered, refused) → typed block on the row.
        gate.set_failed(true);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &signals, &mut timers, &c, 0);
        assert_eq!(plan.to_verify_drift, vec!["verify".to_string()]);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let r = verify_row(&pg.list_subtasks(run_id).await.unwrap());
        assert_eq!(r.gate_status.as_deref(), Some(GATE_STATUS_COORD_ERROR));
        assert_eq!(r.state, SubtaskState::Working, "no verdict was fabricated");
        assert!(!drift_verdict_recorded(&r), "and none was recorded");

        // Which the verify's own wait bounds, not the stall watch.
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &signals, &mut timers, &c, 1);
        assert!(plan.stall_fingerprint.is_empty());
        assert!(plan.to_verify_drift.is_empty(), "coord has just answered");

        // The twin answers → block cleared and the verdict lands.
        gate.set_failed(false);
        gate.set_drift(DriftClass::NoDrift);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &signals, &mut timers, &c, 60);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let r = verify_row(&pg.list_subtasks(run_id).await.unwrap());
        assert_eq!(
            r.gate_status, None,
            "the block is cleared once coord answers"
        );
        assert!(drift_verdict_recorded(&r), "the verdict is recorded");
        assert_eq!(r.state, SubtaskState::Completed);

        let conn = pg.pool().get().await.unwrap();
        let _ = conn
            .execute(
                "DELETE FROM orchestration.runs WHERE run_id = $1",
                &[&run_id],
            )
            .await;
    }

    /// A run in the ledger with a DriftVerdict verify whose worker has reported,
    /// ticked the way `run_orchestration` ticks it.
    struct VerifyRun {
        pg: Arc<PgDb>,
        run_id: Uuid,
        signals: FakeSignals,
        dispatcher: FakeDispatcher,
        gate: FakeCoordGateClient,
        config: OrchestrationRunConfig,
        timers: ReadyIdleTimers,
        watch: StallWatch,
    }

    impl VerifyRun {
        async fn new(expected_output: &str) -> Self {
            let run = VerifyRun {
                pg: PgDb::new_for_test().await,
                run_id: Uuid::new_v4(),
                signals: FakeSignals(Map::new()),
                dispatcher: FakeDispatcher::default(),
                gate: FakeCoordGateClient::default(),
                config: cfg(),
                timers: ReadyIdleTimers::default(),
                watch: StallWatch::default(),
            };
            run.pg
                .create_run(
                    run.run_id,
                    "verify run",
                    None,
                    &["test".to_string()],
                    "running",
                )
                .await
                .expect("create_run");
            let mut verify = mk("verify", 0, &[], SubtaskState::Submitted);
            verify.expected_output = expected_output.to_string();
            run.add(verify).await;
            run.reported("verify").await
        }

        async fn add(&self, mut row: Subtask) {
            row.run_id = self.run_id;
            self.pg.upsert_subtask(&row).await.expect("upsert");
        }

        /// The row's worker ran, reported and went idle.
        async fn reported(mut self, task_id: &str) -> Self {
            let mut row = self.row(task_id).await;
            let worker = Uuid::new_v4();
            row.state = SubtaskState::Working;
            row.task_run_id = Some(worker);
            row.artifact = Some(report());
            self.add(row).await;
            self.signals.0.insert(worker, WorkerSignal::ReadyIdle);
            self
        }

        async fn rows(&self) -> Vec<Subtask> {
            self.pg.list_subtasks(self.run_id).await.expect("list")
        }

        async fn row(&self, task_id: &str) -> Subtask {
            let row = self.rows().await.into_iter().find(|s| s.task_id == task_id);
            row.unwrap_or_else(|| panic!("no row {task_id}"))
        }

        async fn tick(&mut self, now: i64) -> (TickOutcome, Option<RunExit>) {
            let rows = self.rows().await;
            self.tick_on(&rows, now).await
        }

        /// A tick that observed `rows`, whatever the ledger holds by now.
        async fn tick_on(&mut self, rows: &[Subtask], now: i64) -> (TickOutcome, Option<RunExit>) {
            let plan = compute_tick(rows, &self.signals, &mut self.timers, &self.config, now);
            let outcome = apply_tick(
                &plan,
                rows,
                self.run_id,
                &self.pg,
                &self.dispatcher,
                &self.gate,
                &self.config,
                &mut self.timers,
            )
            .await
            .expect("apply_tick");
            let exit = tick_exit(&plan, &outcome, &mut self.watch, now, &self.config);
            (outcome, exit)
        }
    }

    /// The ticks from `from` to before `to` at which a verify without a verdict is
    /// asked about again.
    fn answers(from: i64, to: i64) -> impl Iterator<Item = i64> {
        let pause = cfg().stall_after_secs / MIN_GAPS_PER_WINDOW / 2;
        (from..to).step_by(pause as usize)
    }

    /// Coord answers and never says anything about the verify's sub-space. The
    /// verify fails when its wait is over, with coord's answer as its reason, and
    /// the row that waited for its slot is dispatched. Coord is not asked every tick.
    #[tokio::test]
    async fn a_verify_that_never_gets_a_verdict_fails_alone() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        run.add(mk("other", 1, &[], SubtaskState::Submitted)).await;
        run.config.concurrency_cap = 1;
        // Neither of the two other windows of the same length.
        run.config.transient_stall_after_secs += 60;
        run.config.working_silence_secs += 60;
        run.gate.set_failed(true);
        let wait = run.config.coord_block_stall_after_secs;

        for now in (0..wait).step_by(5) {
            let (outcome, exit) = run.tick(now).await;
            assert!(outcome.failed.is_empty(), "waits at {now}");
            assert_eq!(outcome.no_verdict, outcome.answered, "waits at {now}");
            assert!(exit.is_none(), "waits at {now}: {exit:?}");
        }
        assert_eq!(run.row("verify").await.state, SubtaskState::Working);
        let asked = run.gate.verdict_subspaces.lock().unwrap().len();
        assert_eq!(asked, answers(0, wait).count());

        let (outcome, exit) = run.tick(wait).await;
        assert_eq!(outcome.failed, vec!["verify".to_string()]);
        assert!(outcome.no_verdict.is_empty(), "it waits no more");
        assert!(exit.is_none(), "the run goes on: {exit:?}");
        assert_eq!(
            run.row("verify").await.state_reason,
            Some(format!(
                "no drift verdict after {wait}s of waiting: coord_gate: poll gate-abc: 404: gone"
            ))
        );
        assert!(run.dispatcher.dispatched.lock().unwrap().is_empty());
        run.tick(1 + wait).await;
        assert_eq!(
            *run.dispatcher.dispatched.lock().unwrap(),
            vec!["other".to_string()]
        );
        drop_run(&run.pg, run.run_id).await;
    }

    /// Each verify waits from coord's first answer about itself.
    #[tokio::test]
    async fn two_verifies_do_not_share_a_wait() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        run.gate.set_failed(true);
        run.tick(0).await;
        let mut later = mk("later", 1, &[], SubtaskState::Submitted);
        later.expected_output = "DriftVerdict shows no drift subspace=config".to_string();
        run.add(later).await;
        run = run.reported("later").await;
        let wait = run.config.coord_block_stall_after_secs;
        for now in answers(0, wait).skip(1) {
            assert!(
                run.tick(now).await.0.failed.is_empty(),
                "both wait at {now}"
            );
        }
        let (outcome, _) = run.tick(wait).await;
        assert_eq!(outcome.failed, vec!["verify".to_string()]);
        drop_run(&run.pg, run.run_id).await;
    }

    /// A coord nobody can reach says nothing about the row, so no row fails for
    /// it: the run ends `stalled`, as it does for a gate.
    #[tokio::test]
    async fn an_unreachable_coord_stalls_the_run_and_fails_no_verify() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        run.gate.set_unreachable(true);
        let wait = run.config.coord_block_stall_after_secs;
        for now in [0, 1] {
            assert!(run.tick(now).await.1.is_none());
        }
        let (outcome, exit) = run.tick(1 + wait).await;
        assert!(outcome.failed.is_empty());
        match exit {
            Some(RunExit::Stalled { reason }) => {
                assert!(reason.contains("C:coord_unreachable:verify"), "{reason}")
            }
            other => panic!("expected a stall, got {other:?}"),
        }
        assert_eq!(run.row("verify").await.state, SubtaskState::Working);
        let asked = run.gate.verdict_subspaces.lock().unwrap().len();
        assert_eq!(asked, 3, "a coord nobody can reach is tried every tick");
        drop_run(&run.pg, run.run_id).await;
    }

    /// A verify whose worker goes back to work after its report is not stuck, however long
    /// that takes. Coord is asked again once the worker is idle.
    #[tokio::test]
    async fn a_verify_whose_worker_is_back_at_work_is_not_stuck() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        run.gate.set_unreachable(true);
        run.tick(0).await;
        let worker = run.row("verify").await.task_run_id.expect("a worker");
        run.signals.0.insert(worker, WorkerSignal::Working);
        run.gate.set_unreachable(false);
        // How long a worker may be silent is not the point here.
        run.config.working_silence_secs *= 2;
        let wait = run.config.coord_block_stall_after_secs;
        for now in [1, 1 + wait] {
            let (outcome, exit) = run.tick(now).await;
            assert!(outcome.failed.is_empty(), "works at {now}");
            assert!(exit.is_none(), "works at {now}: {exit:?}");
        }
        run.signals.0.insert(worker, WorkerSignal::ReadyIdle);
        run.tick(2 + wait).await;
        assert_eq!(run.row("verify").await.state, SubtaskState::Completed);
        drop_run(&run.pg, run.run_id).await;
    }

    /// Coord answers in the tick in which the outage would end the run, with a verdict
    /// or without one.
    #[tokio::test]
    async fn an_answer_in_the_last_tick_of_an_outage_saves_the_run() {
        for verdict in [true, false] {
            let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
            run.gate.set_unreachable(true);
            for now in [0, 1] {
                assert!(run.tick(now).await.1.is_none());
            }
            run.gate.set_failed(!verdict);
            let now = 1 + run.config.coord_block_stall_after_secs;
            assert_eq!(run.tick(now).await.1, None);
            let state = run.row("verify").await.state;
            assert_eq!(state == SubtaskState::Completed, verdict);
            drop_run(&run.pg, run.run_id).await;
        }
    }

    /// An outage nearly as long as the wait does not fail a verify, and once coord
    /// answers again the stall watch lets go of the row. No worker is live here to
    /// hold `tick_exit` back.
    #[tokio::test]
    async fn an_outage_does_not_use_up_a_verifys_wait() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        let wait = run.config.coord_block_stall_after_secs;
        run.gate.set_unreachable(true);
        for now in [0, 5, wait] {
            assert!(run.tick(now).await.1.is_none(), "holds at {now}");
        }
        // Coord's first answer without a verdict comes at `wait + 4`.
        run.gate.set_failed(true);
        let end = 2 * wait + 4;
        for now in answers(wait + 4, end).chain([end - 1]) {
            let (outcome, exit) = run.tick(now).await;
            assert!(outcome.failed.is_empty(), "waits at {now}");
            assert!(exit.is_none(), "waits at {now}: {exit:?}");
        }
        // The wait is over, but this read does not reach coord.
        run.gate.set_unreachable(true);
        assert!(run.tick(end).await.0.failed.is_empty());
        run.gate.set_failed(true);
        let (outcome, exit) = run.tick(end + 1).await;
        assert_eq!(outcome.failed, vec!["verify".to_string()]);
        assert!(exit.is_none(), "{exit:?}");
        // The row ends with coord's answer, not with the outage before it.
        let row = run.row("verify").await;
        assert_eq!(row.gate_status.as_deref(), Some(GATE_STATUS_COORD_ERROR));
        drop_run(&run.pg, run.run_id).await;
    }

    /// Coord refuses a row's gate, at registration or at every poll. That is no
    /// answer: the row stays stuck, and the run ends.
    #[tokio::test]
    async fn a_gate_that_coord_refuses_ends_the_run() {
        for gate_id in [None, Some("gate-1")] {
            let mut run = VerifyRun::new("DriftVerdict shows no drift").await;
            run.pg
                .set_subtask_state(run.run_id, "verify", SubtaskState::Completed)
                .await
                .expect("complete");
            let status = gate_id.map(|_| "open");
            run.add(mk_gated("gated", 1, &[], "CI green", gate_id, status))
                .await;
            run.gate.set_failed(true);
            let wait = run.config.coord_block_stall_after_secs;
            let mut ended = None;
            for now in (0..=2 * wait).step_by(5) {
                if let (_, Some(exit)) = run.tick(now).await {
                    ended = Some((now, exit.status()));
                    break;
                }
            }
            let stalled = (wait + 5, RunExit::STATUS_STALLED);
            assert_eq!(ended, Some(stalled), "gate {gate_id:?}");
            drop_run(&run.pg, run.run_id).await;
        }
    }

    /// What lies between two answers without a verdict (reads that get none, a
    /// worker busy again, a machine asleep, a clock set back) counts up to a
    /// bound.
    #[test]
    fn a_verifys_wait_runs_from_answer_to_answer() {
        let worker = Uuid::new_v4();
        let mut timers = ReadyIdleTimers::default();
        let c = cfg();
        let answer = CoordGateError::Failed("no verdict".to_string());
        let lost = CoordGateError::Unreachable("timed out".to_string());
        for (err, now, waited) in [
            (&lost, 10, None),
            (&answer, 100, Some(0)),
            (&answer, 105, Some(5)),
            (&lost, 110, Some(5)),
            (&answer, 155, Some(55)),
            (&answer, 9000, Some(355)),
            (&answer, 5400, Some(355)),
            (&answer, 5405, Some(360)),
        ] {
            assert_eq!(timers.verdict_overdue(worker, err, now, &c), None);
            let seen = timers.no_verdict.get(&worker).map(|seen| seen.waited);
            assert_eq!(seen, waited, "at {now}");
        }
        // Coord is asked again after a pause, and at once when the clock is set back.
        for (now, pauses) in [(5404, false), (5405, true), (5429, true), (5430, false)] {
            assert_eq!(timers.answered_lately(worker, now, &c), pauses, "at {now}");
        }
        // The row is over, and so is its wait.
        timers.since_report(worker, 0, 5410, &c);
        compute_tick(&[], &FakeSignals(Map::new()), &mut timers, &c, 5410);
        assert!(timers.no_verdict.is_empty() && timers.reported.is_empty());
        assert!(!timers.answered_lately(worker, 5410, &c));

        // The shorter of the two waits sets the pause: half a sixth of 60 s.
        let mut c = cfg();
        c.coord_block_stall_after_secs = 60;
        assert_eq!(timers.verdict_overdue(worker, &answer, 0, &c), None);
        assert!(timers.answered_lately(worker, 4, &c));
        assert!(!timers.answered_lately(worker, 5, &c));
    }

    /// Coord's own trouble can end in refusals. What came before the first of them
    /// does not count, an answer that is none starts their window again, and an
    /// outage in between neither does that nor uses the window up.
    #[test]
    fn refusals_have_a_window_of_their_own() {
        let error = CoordGateError::Failed("database unavailable".to_string());
        let refused = CoordGateError::Refused("not for this device".to_string());
        let lost = CoordGateError::Unreachable("timed out".to_string());
        let mut timers = ReadyIdleTimers::default();
        // The ticks of `from..=to` at which the wait is over.
        let mut overdue = |err: &CoordGateError, from: i64, to: i64| -> Vec<i64> {
            (from..=to)
                .step_by(5)
                .filter(|now| {
                    let waited = timers.verdict_overdue(Uuid::nil(), err, *now, &cfg());
                    waited.is_some()
                })
                .collect()
        };
        assert!(overdue(&error, 0, 240).is_empty());
        assert!(overdue(&refused, 245, 540).is_empty(), "295 s of refusals");
        assert!(overdue(&error, 545, 545).is_empty());
        assert!(overdue(&refused, 550, 700).is_empty(), "150 s of refusals");
        assert!(overdue(&lost, 705, 1100).is_empty());
        // The gap of 405 s counts for 50, and a clock set back for nothing.
        assert!(
            overdue(&refused, 1105, 1150).is_empty(),
            "245 s of refusals"
        );
        assert_eq!(overdue(&refused, 600, 655), vec![655]);
    }

    /// Coord may refuse only because it cannot look up whose device is asking, so
    /// one refusal does not fail the verify, but the wait is the short one.
    #[tokio::test]
    async fn a_refused_verify_fails_after_the_short_window() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=config").await;
        // Another error comes first. The reason counts it in, the window does not.
        run.gate.set_failed(true);
        assert!(run.tick(0).await.0.failed.is_empty());
        let refused = CoordGateError::Refused("not for this device".to_string());
        *run.gate.err.lock().unwrap() = Some(refused);
        let wait = 50 + run.config.stall_after_secs;
        for now in answers(50, wait) {
            assert!(run.tick(now).await.0.failed.is_empty(), "waits at {now}");
        }
        let (outcome, _) = run.tick(wait).await;
        assert_eq!(outcome.failed, vec!["verify".to_string()]);
        assert_eq!(
            run.row("verify").await.state_reason,
            Some(format!(
                "no drift verdict after {wait}s of waiting: not for this device"
            ))
        );
        drop_run(&run.pg, run.run_id).await;
    }

    /// No answer can come for a sub-space this build has no tool for, so coord is
    /// not asked and the verify does not wait.
    #[tokio::test]
    async fn a_sub_space_without_a_drift_check_fails_its_verify_at_once() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift twin=worktree").await;
        let (outcome, _) = run.tick(0).await;
        assert_eq!(outcome.failed, vec!["verify".to_string()]);
        assert!(run.gate.verdict_subspaces.lock().unwrap().is_empty());
        assert_eq!(
            run.row("verify").await.state_reason.as_deref(),
            Some("this runner knows no drift check for a twin sub-space `worktree`")
        );
        drop_run(&run.pg, run.run_id).await;
    }

    #[test]
    fn a_verify_names_its_sub_space_in_a_sentence() {
        for (expected_output, named) in [
            ("DriftVerdict shows no drift subspace=deps", Some("deps")),
            (
                "DriftVerdict shows no drift (subspace=infra_health).",
                Some("infra_health"),
            ),
            ("no drift in Twin:`Deps`, by DriftVerdict", Some("deps")),
            (
                "DriftVerdict shows no drift sub_space=config",
                Some("config"),
            ),
            ("Digital twin: DriftVerdict shows no drift", None),
        ] {
            let mut verify = mk("verify", 0, &[], SubtaskState::Submitted);
            verify.expected_output = expected_output.to_string();
            assert_eq!(
                named_drift_subspace(&verify.expected_output).as_deref(),
                named,
                "{expected_output}"
            );
        }
    }

    /// A verify whose failure cannot be written is stuck from that write on, not
    /// from the start of its wait, so one failed write does not end the run. So is one
    /// whose answer cannot be written, also right after an outage. Neither pauses, or
    /// the stall watch would lose sight of it.
    #[tokio::test]
    async fn a_verify_that_cannot_be_written_is_timed_from_the_failed_write() {
        for (outage, answered_for, failure) in [
            (false, 0, "gate_persist:verify"),
            (true, 0, "gate_persist:verify"),
            (false, 1_800, "fail:verify"),
        ] {
            let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
            if outage {
                run.gate.set_unreachable(true);
                run.tick(0).await;
            }
            run.gate.set_failed(true);
            for now in answers(0, answered_for) {
                run.tick(now).await;
            }
            let rows = run.rows().await;
            drop_run(&run.pg, run.run_id).await;
            let end = answered_for + run.config.stall_after_secs;
            for now in [answered_for, answered_for + 5, end - 1, end] {
                let (outcome, exit) = run.tick_on(&rows, now).await;
                assert_eq!(outcome.apply_failures, vec![failure], "at {now}");
                assert!(outcome.failed.is_empty(), "nothing was written at {now}");
                assert_eq!(exit.is_some(), now == end, "{now}: {exit:?}");
            }
        }
    }

    /// The work that a verify is about may be only just done, so a reading that coord
    /// took before the row's worker reported is no verdict on it. What the reconciler
    /// writes to the row after that changes nothing about it, and a clock that is set
    /// changes little.
    #[tokio::test]
    async fn a_verify_takes_no_reading_from_before_its_report() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        run.gate.set_failed(true);
        let mut rows = run.rows().await;
        let worker = rows[0].task_run_id.unwrap();
        let report = rows[0].updated_at;
        rows[0].created_at -= chrono::TimeDelta::seconds(1_000);
        // When the tick is, when the row was last written, how old a reading may be:
        // seconds, the first two from the report on.
        for (now, written, age) in [
            (-5, 0, 0),
            (30, 0, 35),
            (75, 70, 80),
            (-3_600, 70, 80),
            (-3_595, 70, 85),
            (90_000, 70, 135),
        ] {
            rows[0].updated_at = report + chrono::TimeDelta::seconds(written);
            run.tick_on(&rows, report.timestamp() + now).await;
            let taken = run.gate.max_ages.lock().unwrap().pop();
            assert_eq!(taken, Some(age), "at {now}");
        }
        // The runner starts again.
        run.timers = ReadyIdleTimers::default();
        run.tick_on(&rows, report.timestamp() + 90_005).await;
        // The worker goes on, and reports once more.
        run.signals.0.insert(worker, WorkerSignal::Working);
        run.tick_on(&rows, report.timestamp() + 90_010).await;
        run.signals.0.insert(worker, WorkerSignal::ReadyIdle);
        rows[0].updated_at = report + chrono::TimeDelta::seconds(90_015);
        run.tick_on(&rows, report.timestamp() + 90_020).await;
        assert_eq!(*run.gate.max_ages.lock().unwrap(), vec![3_600, 5]);
        drop_run(&run.pg, run.run_id).await;
    }

    /// Drift nobody can end gets its remediation rounds and no more: the verify
    /// after the last one fails, and nothing further is spliced.
    #[tokio::test]
    async fn a_drift_that_outlives_its_remediation_rounds_fails_the_verify() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        run.gate.set_drift(DriftClass::Drift {
            class: "divergent".to_string(),
            seen: "ecs `pending`, npm `divergent`".to_string(),
        });
        // The row that planned the verify is no round.
        run.add(mk("design", 0, &[], SubtaskState::Completed)).await;
        let mut planned = run.row("verify").await;
        planned.produced_by = Some("design".to_string());
        run.add(planned).await;
        let mut verify = "verify".to_string();
        for round in 1..=MAX_DRIFT_REMEDIATION_ROUNDS {
            let (outcome, _) = run.tick(0).await;
            assert!(outcome.failed.is_empty(), "round {round}");
            let remediation = run.row(&format!("remediate-{verify}")).await;
            assert!(remediation
                .brief
                .contains("(ecs `pending`, npm `divergent`)"));
            run = run.reported(&remediation.task_id).await;
            verify = format!("reverify-{verify}");
            run = run.reported(&verify).await;
        }
        let (outcome, _) = run.tick(0).await;
        assert_eq!(outcome.failed, vec![verify.clone()]);
        assert_eq!(
            run.row(&verify).await.state_reason.as_deref(),
            Some(
                "twin sub-space `deps` shows drift: ecs `pending`, npm `divergent`; \
                 3 remediation rounds did not end it"
            )
        );
        assert_eq!(
            run.rows().await.len(),
            2 + 2 * MAX_DRIFT_REMEDIATION_ROUNDS,
            "the two rows of the plan, and two a round"
        );
        drop_run(&run.pg, run.run_id).await;
    }

    /// A verify, and the rows of `rounds` remediation rounds behind it.
    fn drift_chain(rounds: usize) -> Vec<Subtask> {
        let mut verify = mk("verify", 0, &[], SubtaskState::Completed);
        verify.expected_output = "DriftVerdict shows no drift subspace=deps".to_string();
        let mut rows = vec![verify];
        for round in 0..rounds {
            let verify = rows[2 * round].task_id.clone();
            let remediation = format!("remediate-{verify}");
            let deps = [remediation.as_str(), verify.as_str()];
            let idx = rows.len() as i32;
            let mut fix = mk(&remediation, idx, &deps[1..], SubtaskState::Completed);
            let mut again = mk(
                &reverify_id(&verify),
                idx + 1,
                &deps,
                SubtaskState::Completed,
            );
            again.expected_output = rows[0].expected_output.clone();
            fix.produced_by = Some(verify.clone());
            again.produced_by = Some(verify);
            rows.extend([fix, again]);
        }
        rows
    }

    fn by_id(rows: &[Subtask]) -> HashMap<&str, &Subtask> {
        rows.iter().map(|s| (s.task_id.as_str(), s)).collect()
    }

    /// A round is a re-verify. A verify that another one only planned starts with
    /// none behind it.
    #[test]
    fn only_a_re_verify_counts_as_a_round() {
        let mut rows = drift_chain(MAX_DRIFT_REMEDIATION_ROUNDS);
        let mut child = mk("child", 10, &["verify"], SubtaskState::Submitted);
        child.expected_output = rows[0].expected_output.clone();
        child.produced_by = Some("verify".to_string());
        rows.push(child);
        let ids = by_id(&rows);
        for (row, rounds) in [
            ("verify", 0),
            ("child", 0),
            ("reverify-verify", 1),
            ("reverify-reverify-reverify-verify", 3),
        ] {
            assert_eq!(drift_remediation_rounds(ids[row], &ids), rounds, "{row}");
        }
    }

    /// Whoever depends on a verify waits for its last re-verify. The rows of a
    /// round wait for the verify that they name, or they would wait for each other.
    #[test]
    fn a_dependency_on_a_verify_means_its_last_re_verify() {
        let mut rows = drift_chain(MAX_DRIFT_REMEDIATION_ROUNDS);
        rows.push(mk(
            "announce",
            9,
            &["verify", "other"],
            SubtaskState::Submitted,
        ));
        // What an elaborating verify planned is no row of its chain.
        let mut child = mk("child", 10, &["verify"], SubtaskState::Submitted);
        child.produced_by = Some("verify".to_string());
        rows.push(child);
        // Named like a remediation, but of a row that is no verify.
        let submitted = SubtaskState::Submitted;
        rows.push(mk("remediate-announce", 11, &["verify"], submitted));
        let ids = by_id(&rows);
        for (row, dep, means) in [
            (
                "announce",
                "verify",
                Some("reverify-reverify-reverify-verify"),
            ),
            ("child", "verify", Some("reverify-reverify-reverify-verify")),
            (
                "remediate-announce",
                "verify",
                Some("reverify-reverify-reverify-verify"),
            ),
            ("announce", "other", None),
            ("remediate-verify", "verify", Some("verify")),
            ("reverify-verify", "verify", Some("verify")),
            (
                "reverify-verify",
                "remediate-verify",
                Some("remediate-verify"),
            ),
            (
                "remediate-reverify-verify",
                "reverify-verify",
                Some("reverify-verify"),
            ),
            (
                "reverify-reverify-verify",
                "reverify-verify",
                Some("reverify-verify"),
            ),
        ] {
            let found = dependency(ids[row], dep, &ids).map(|d| d.task_id.as_str());
            assert_eq!(found, means, "{row} on {dep}");
        }
    }

    /// The last re-verify decides: the row starts once it is `Completed`, and fails
    /// with it. Until then it waits, and is not stuck. Without drift there is none,
    /// and the verify itself decides.
    #[test]
    fn a_row_behind_a_verify_goes_as_the_last_re_verify_goes() {
        for (rounds, state, starts, fails) in [
            (0, SubtaskState::Working, false, false),
            (0, SubtaskState::Completed, true, false),
            (1, SubtaskState::Submitted, false, false),
            (1, SubtaskState::Completed, true, false),
            (1, SubtaskState::Failed, false, true),
        ] {
            let mut rows = drift_chain(rounds);
            rows[2 * rounds].state = state;
            rows.push(mk("announce", 9, &["verify"], SubtaskState::Submitted));
            let mut timers = ReadyIdleTimers::default();
            let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &cfg(), 0);
            let announce = "announce".to_string();
            assert_eq!(
                plan.to_dispatch.contains(&announce),
                starts,
                "{rounds} {state:?}"
            );
            let reason = plan.fail_reasons.get(&announce).map(String::as_str);
            let why = fails.then_some("dependency reverify-verify failed");
            assert_eq!(reason, why, "{state:?}");
            let stuck = plan.stall_fingerprint.evidence();
            assert_eq!(
                stuck.contains("B:announce:reverify-verify"),
                fails,
                "{stuck}"
            );
        }
    }

    /// Only the row that a drift added is a re-verify. A planned row that happens to
    /// have its name holds nobody back, unless the verify planned it and it is a verify
    /// too.
    #[test]
    fn a_planned_row_with_the_name_of_a_re_verify_is_none() {
        let verify = "DriftVerdict shows no drift subspace=deps";
        for (planner, named, again, starts) in [
            (Some("verify"), verify, verify, false),
            (None, verify, verify, true),
            (Some("design"), verify, verify, true),
            (Some("verify"), verify, "the fix is in", true),
            (Some("verify"), "the fix is in", verify, true),
        ] {
            let mut rows = drift_chain(1);
            rows[0].expected_output = named.to_string();
            rows[2].expected_output = again.to_string();
            rows[2].state = SubtaskState::Failed;
            rows[2].produced_by = planner.map(str::to_string);
            rows.push(mk("announce", 9, &["verify"], SubtaskState::Submitted));
            let ids = by_id(&rows);
            assert_eq!(
                deps_satisfied(ids["announce"], &ids),
                starts,
                "{planner:?} {named} {again}"
            );
        }
    }

    /// The plan has a row of its own with the name of the remediation, two steps
    /// behind a row that depends on the verify. The re-verify waits for that row, so
    /// the rows before it do not wait for the re-verify.
    #[test]
    fn a_row_before_the_remediation_does_not_wait_for_the_re_verify() {
        let mut rows = drift_chain(1);
        rows[1].depends_on = vec!["review".to_string()];
        rows[1].produced_by = None;
        let submitted = SubtaskState::Submitted;
        rows.push(mk("announce", 9, &["verify"], submitted));
        rows.push(mk("review", 10, &["verify", "announce"], submitted));
        rows.push(mk("later", 11, &["review", "verify"], submitted));
        let ids = by_id(&rows);
        for (row, means) in [
            ("announce", "verify"),
            ("review", "verify"),
            ("later", "reverify-verify"),
        ] {
            let found = dependency(ids[row], "verify", &ids).map(|d| d.task_id.as_str());
            assert_eq!(found, Some(means), "{row}");
        }
    }

    /// The plan has rows of its own with the names of two remediations, each behind both
    /// verifies. Neither waits for the re-verify of the other one's verify, which waits
    /// for that other one.
    #[test]
    fn planned_remediations_do_not_wait_for_each_other() {
        let submitted = SubtaskState::Submitted;
        let verify = |id: &str, deps: &[&str], state: SubtaskState| {
            let mut row = mk(id, 0, deps, state);
            row.expected_output = "DriftVerdict shows no drift subspace=deps".to_string();
            row
        };
        let mut rows = Vec::new();
        for id in ["a", "b"] {
            let fix = format!("remediate-{id}");
            let mut again = verify(&reverify_id(id), &[&fix, id], submitted);
            again.produced_by = Some(id.to_string());
            rows.push(verify(id, &[], SubtaskState::Completed));
            rows.push(mk(&fix, 1, &["a", "b"], submitted));
            rows.push(again);
        }
        let mut timers = ReadyIdleTimers::default();
        let mut plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &cfg(), 0);
        plan.to_dispatch.sort();
        assert_eq!(plan.to_dispatch, vec!["remediate-a", "remediate-b"]);
        // `a` showed no drift, so the row with its name waits for `reverify-b` like any other.
        rows.retain(|row| row.task_id != "reverify-a");
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &cfg(), 0);
        assert_eq!(plan.to_dispatch, vec!["remediate-b"]);
    }

    /// The remediation is in the ledger, but the write of the verdict failed: the
    /// verify completes without another read, whose answer could be another one.
    #[test]
    fn a_verify_with_a_re_verify_is_not_read_again() {
        let mut rows = drift_chain(1);
        let worker = Uuid::new_v4();
        rows[0].state = SubtaskState::Working;
        rows[0].task_run_id = Some(worker);
        rows[0].artifact = Some(report());
        rows[1].state = SubtaskState::Submitted;
        rows[2].state = SubtaskState::Submitted;
        let signals = FakeSignals(Map::from([(worker, WorkerSignal::ReadyIdle)]));
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &cfg(), 0);
        assert!(plan.to_verify_drift.is_empty());
        assert_eq!(plan.to_complete, vec!["verify".to_string()]);
    }

    /// Through the ledger, each worker reporting as soon as it is started: a row
    /// behind a verify starts after the round that ends the drift.
    #[tokio::test]
    async fn a_row_behind_a_verify_starts_when_the_drift_is_gone() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        run.add(mk("announce", 1, &["verify"], SubtaskState::Submitted))
            .await;
        run.gate.set_drift(drift("in_place"));
        let mut started = Vec::new();
        for now in 0..30 {
            assert_eq!(run.tick(now).await.1, None, "nothing is stuck at {now}");
            let dispatched = run.dispatcher.dispatched.lock().unwrap().clone();
            for task_id in &dispatched[started.len()..] {
                run = run.reported(task_id).await;
            }
            started = dispatched;
            if started.len() == 4 {
                run.gate.set_drift(DriftClass::NoDrift);
            }
        }
        assert_eq!(
            started,
            vec![
                "remediate-verify",
                "reverify-verify",
                "remediate-reverify-verify",
                "reverify-reverify-verify",
                "announce",
            ]
        );
        let rows = run.rows().await;
        assert!(rows.iter().all(|r| r.state == SubtaskState::Completed));
        drop_run(&run.pg, run.run_id).await;
    }

    /// A verify that names no sub-space reads the whole fleet's health. Its plan
    /// did not ask for the fleet to be repaired, so drift there starts no worker.
    #[tokio::test]
    async fn drift_fails_a_verify_that_names_no_sub_space() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift").await;
        run.gate.set_unreachable(true);
        run.tick(0).await;
        run.gate.set_unreachable(false);
        run.gate.set_drift(drift("in_place"));
        let (outcome, _) = run.tick(1).await;
        assert_eq!(outcome.failed, vec!["verify".to_string()]);
        assert_eq!(
            *run.gate.verdict_subspaces.lock().unwrap(),
            vec!["health", "health"]
        );
        let row = run.row("verify").await;
        assert_eq!(
            row.state_reason.as_deref(),
            Some(
                "twin sub-space `health` shows drift: `in_place`; \
                 its plan names no sub-space to remediate (`subspace=<id>`)"
            )
        );
        assert_eq!(row.gate_status, None, "coord did answer");
        assert_eq!(run.rows().await.len(), 1, "nothing was spliced");
        drop_run(&run.pg, run.run_id).await;
    }

    /// A recorded verdict completes the verify, so a drift is recorded only once
    /// its remediation is in the ledger. This run is gone from it, so every write
    /// fails: one that was attempted after the splice would be listed too.
    #[tokio::test]
    async fn drift_is_not_recorded_when_its_remediation_is_not_spliced() {
        let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
        run.gate.set_drift(drift("pending"));
        let rows = run.rows().await;
        drop_run(&run.pg, run.run_id).await;
        let (outcome, _) = run.tick_on(&rows, 0).await;
        assert_eq!(
            outcome.apply_failures,
            vec!["drift_splice:verify".to_string()]
        );
    }

    /// A verdict that the ledger does not take is reported: here it has no such row.
    #[tokio::test]
    async fn a_verdict_that_cannot_be_recorded_is_reported() {
        for verdict in [DriftClass::NoDrift, drift("pending")] {
            let mut run = VerifyRun::new("DriftVerdict shows no drift subspace=deps").await;
            run.gate.set_drift(verdict);
            let mut rows = run.rows().await;
            rows[0].task_id = "gone".to_string();
            let (outcome, _) = run.tick_on(&rows, 0).await;
            assert_eq!(outcome.apply_failures, vec!["drift_store:gone".to_string()]);
            drop_run(&run.pg, run.run_id).await;
        }
    }

    /// An older build took these rows for gates, and one for a gate that is a verify now.
    /// What it left on them holds none of them back: they start without a word to coord, and
    /// their workers count as live, after the report as well. Then only the verify asks coord.
    #[test]
    fn what_an_older_build_left_on_a_row_does_not_hold_it() {
        let texts = [
            "the production schema is right",
            "DriftVerdict shows no drift",
        ];
        let left = [
            (None, GATE_STATUS_COORD_UNREACHABLE),
            (Some("old-gate"), GATE_STATUS_COORD_ERROR),
            (Some("old-gate"), "open"),
            (Some("old-gate"), "failed"),
        ];
        for (text, (gate_id, status)) in texts.iter().flat_map(|t| left.map(|l| (*t, l))) {
            let mut row = mk_gated("row", 0, &[], text, gate_id, Some(status));
            let signals = FakeSignals(Map::new());
            let mut timers = ReadyIdleTimers::default();
            let plan = compute_tick(&[row.clone()], &signals, &mut timers, &cfg(), 0);
            assert_eq!(
                plan.to_dispatch,
                vec!["row"],
                "{text}, {gate_id:?} {status}"
            );
            assert!(plan.to_poll_gate.is_empty(), "{text}, {gate_id:?} {status}");
            assert!(plan.to_fail.is_empty(), "{text}, {gate_id:?} {status}");
            assert!(plan.blocked_on_coord.is_empty(), "{text}, {status}");
            assert_eq!(
                plan.stall_fingerprint.evidence(),
                "R:row",
                "{text}, {status}"
            );

            let worker = Uuid::new_v4();
            row.state = SubtaskState::Working;
            row.task_run_id = Some(worker);
            let signals = FakeSignals(Map::from([(worker, WorkerSignal::Working)]));
            let plan = compute_tick(&[row.clone()], &signals, &mut timers, &cfg(), 1);
            assert_eq!(plan.in_flight_workers, vec!["row"], "{text}, {status}");
            // It has reported, and works on.
            row.artifact = Some(report());
            let plan = compute_tick(&[row.clone()], &signals, &mut timers, &cfg(), 2);
            assert_eq!(plan.in_flight_workers, vec!["row"], "{text}, {status}");
            assert!(plan.stall_fingerprint.is_empty(), "{text}, {status}");
            // Then it is idle: the plain row completes, and the verify asks coord.
            let signals = FakeSignals(Map::from([(worker, WorkerSignal::ReadyIdle)]));
            let plan = compute_tick(&[row.clone()], &signals, &mut timers, &cfg(), 3);
            let (asks, completes): (&[&str], &[&str]) = match is_drift_verify(&row) {
                true => (&["row"], &[]),
                false => (&[], &["row"]),
            };
            assert_eq!(plan.to_verify_drift, asks, "{text}, {status}");
            assert_eq!(plan.to_complete, completes, "{text}, {status}");
            assert!(
                plan.blocked_on_coord.len() <= asks.len(),
                "{text}, {status}"
            );
        }
    }

    /// The other way round: a row that an older build started as plain work can name a gate
    /// for this one. It has started, so no gate is registered or polled for it any more.
    #[test]
    fn a_row_that_has_started_waits_for_no_gate() {
        for (gate_id, status) in [
            (None, None),
            (None, Some(GATE_STATUS_COORD_UNREACHABLE)),
            (Some("gate-1"), Some("open")),
        ] {
            let worker = Uuid::new_v4();
            let mut row = mk_gated("row", 0, &[], "CI green", gate_id, status);
            row.state = SubtaskState::Working;
            row.task_run_id = Some(worker);
            let signals = FakeSignals(Map::from([(worker, WorkerSignal::Working)]));
            let mut timers = ReadyIdleTimers::default();
            let plan = compute_tick(&[row], &signals, &mut timers, &cfg(), 0);
            assert!(plan.to_register_gate.is_empty(), "{gate_id:?} {status:?}");
            assert!(plan.to_poll_gate.is_empty(), "{gate_id:?} {status:?}");
            assert_eq!(
                plan.in_flight_workers,
                vec!["row"],
                "{gate_id:?} {status:?}"
            );
        }
    }

    /// `apply_tick` records EVERY typed register/poll failure on the subtask —
    /// `coord_unreachable` when the runner could not ask, `coord_error` when
    /// coord answered and refused — keeping `gate_id` so a registered gate
    /// resumes polling, correcting a stale token rather than leaving it, and
    /// clearing the block once a call succeeds.
    #[tokio::test]
    async fn coord_blocks_are_recorded_on_the_subtask_and_clear_on_recovery() {
        let pg = PgDb::new_for_test().await;
        let run_id = Uuid::new_v4();
        pg.create_run(
            run_id,
            "unpaired run",
            None,
            &["test".to_string()],
            "running",
        )
        .await
        .expect("create_run");
        let mut st = mk_gated("test", 0, &[], "CI green", None, None);
        st.run_id = run_id;
        pg.upsert_subtask(&st).await.expect("upsert");

        let dispatcher = FakeDispatcher::default();
        let gate = FakeCoordGateClient::with_gate_id("gate-abc");
        let mut timers = ReadyIdleTimers::default();
        let c = cfg();
        let row = |rows: &[Subtask]| rows.iter().find(|s| s.task_id == "test").cloned().unwrap();

        // Tick 1: registration fails Unreachable → typed block recorded, no gate_id.
        gate.set_unreachable(true);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 0);
        assert_eq!(plan.to_register_gate, vec!["test".to_string()]);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let r = row(&pg.list_subtasks(run_id).await.unwrap());
        assert_eq!(r.gate_id, None, "no gate was registered");
        assert_eq!(
            r.gate_status.as_deref(),
            Some(GATE_STATUS_COORD_UNREACHABLE),
            "the typed block is on the row"
        );
        assert_eq!(r.state, SubtaskState::Submitted);

        // Tick 2: still blocked → retried and fingerprinted. The retry lands
        // nothing, so the outcome stays empty and the window accumulates.
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 1);
        assert_eq!(plan.blocked_on_coord, vec!["test".to_string()]);
        assert_eq!(
            plan.stall_fingerprint.evidence(),
            "C:coord_unreachable:test"
        );

        // Tick 3: coord back → registration lands, status open, block cleared.
        gate.set_unreachable(false);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let r = row(&pg.list_subtasks(run_id).await.unwrap());
        assert_eq!(r.gate_id.as_deref(), Some("gate-abc"));
        assert_eq!(r.gate_status.as_deref(), Some("open"));

        // Tick 4: poll fails Unreachable → typed block, gate_id KEPT.
        gate.set_unreachable(true);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 2);
        assert_eq!(plan.to_poll_gate, vec!["test".to_string()]);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let r = row(&pg.list_subtasks(run_id).await.unwrap());
        assert_eq!(
            r.gate_id.as_deref(),
            Some("gate-abc"),
            "gate association survives"
        );
        assert_eq!(
            r.gate_status.as_deref(),
            Some(GATE_STATUS_COORD_UNREACHABLE)
        );

        // Tick 5: coord back, gate cleared → status cleared, then dispatchable.
        gate.set_unreachable(false);
        gate.set_poll(GateStatus::Cleared);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 3);
        assert_eq!(plan.to_poll_gate, vec!["test".to_string()]);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let r = row(&pg.list_subtasks(run_id).await.unwrap());
        assert_eq!(r.gate_status.as_deref(), Some("cleared"));
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 4);
        assert_eq!(plan.to_dispatch, vec!["test".to_string()]);

        // ---- the second flavour: coord ANSWERS and refuses the call --------
        // This arm used to change nothing on the row: the retry read as
        // progress, the row stayed out of the fingerprint, and the run polled
        // forever reading `running`.
        let mut st2 = mk_gated(
            "failing",
            1,
            &[],
            "CI green",
            Some("gate-zzz"),
            Some("open"),
        );
        st2.run_id = run_id;
        pg.upsert_subtask(&st2).await.expect("upsert failing");
        gate.set_failed(true);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 5);
        assert!(plan.to_poll_gate.contains(&"failing".to_string()));
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let r = rows.iter().find(|s| s.task_id == "failing").unwrap();
        assert_eq!(
            r.gate_status.as_deref(),
            Some(GATE_STATUS_COORD_ERROR),
            "a refused poll is recorded, NOT written back as the coord verdict `open`"
        );
        assert_eq!(r.gate_id.as_deref(), Some("gate-zzz"), "gate kept");
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 6);
        assert_eq!(plan.blocked_on_coord, vec!["failing".to_string()]);
        assert!(plan
            .stall_fingerprint
            .evidence()
            .contains("C:coord_error:failing"));

        // A pairing-era `coord_unreachable` is CORRECTED, not left to point the
        // operator at pairing while coord is answering (finding 3).
        pg.set_subtask_gate(
            run_id,
            "failing",
            Some("gate-zzz"),
            Some(GATE_STATUS_COORD_UNREACHABLE),
        )
        .await
        .expect("stale token");
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 7);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let r = rows.iter().find(|s| s.task_id == "failing").unwrap();
        assert_eq!(
            r.gate_status.as_deref(),
            Some(GATE_STATUS_COORD_ERROR),
            "the stale unreachable token is replaced by what is actually happening"
        );

        // And a coord that starts answering clears the block entirely.
        gate.set_failed(false);
        gate.set_poll(GateStatus::Open);
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 8);
        apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .unwrap();
        let rows = pg.list_subtasks(run_id).await.unwrap();
        let r = rows.iter().find(|s| s.task_id == "failing").unwrap();
        assert_eq!(r.gate_status.as_deref(), Some("open"), "block cleared");
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 9);
        assert!(plan.blocked_on_coord.is_empty());
        assert!(
            !plan.stall_fingerprint.evidence().contains("C:"),
            "no coord block left in the fingerprint (the other row is R:, the \
             dispatch this tick decided, which is checked against its OUTCOME \
             rather than being stuck): {:?}",
            plan.stall_fingerprint.evidence()
        );

        let conn = pg.pool().get().await.unwrap();
        let _ = conn
            .execute(
                "DELETE FROM orchestration.runs WHERE run_id = $1",
                &[&run_id],
            )
            .await;
    }

    // --- apply_tick's OWN outcome, driven by a failing dispatcher ----------
    //
    // Everything above that asserts on `apply_failures` hand-builds a
    // `TickOutcome`, so deleting the `outcome.apply_failures.push(...)` lines
    // in `apply_tick` left the suite green. These drive `apply_tick` itself.

    /// A one-row run held in memory, with a `PgDb` whose every `pool.get()`
    /// fails. For the `apply_tick` arms that reach no SQL (a dispatch that
    /// throws or is refused as transient, a re-prompt that will not land):
    /// any statement such an arm did issue would fail, surfacing either as an
    /// extra `apply_failures` entry or as an `Err` from `apply_tick`, so the
    /// `expect("apply_tick")` and the exact-equality asserts on
    /// `apply_failures` below also pin that the arm wrote nothing.
    fn one_row_in_memory(row: Subtask) -> (Arc<PgDb>, Uuid, Vec<Subtask>) {
        let run_id = Uuid::new_v4();
        let mut row = row;
        row.run_id = run_id;
        (PgDb::new_noop_for_test(), run_id, vec![row])
    }

    /// Set up a one-row run in PG and return `(pg, run_id, rows)`.
    async fn one_row_run(row: Subtask) -> (Arc<PgDb>, Uuid, Vec<Subtask>) {
        let pg = PgDb::new_for_test().await;
        let run_id = Uuid::new_v4();
        pg.create_run(
            run_id,
            "apply-tick outcome",
            None,
            &["implement".to_string()],
            "running",
        )
        .await
        .expect("create_run");
        let mut row = row;
        row.run_id = run_id;
        pg.upsert_subtask(&row).await.expect("upsert subtask");
        let rows = pg.list_subtasks(run_id).await.expect("list");
        (pg, run_id, rows)
    }

    async fn drop_run(pg: &Arc<PgDb>, run_id: Uuid) {
        let conn = pg.pool().get().await.expect("conn");
        let _ = conn
            .execute(
                "DELETE FROM orchestration.runs WHERE run_id = $1",
                &[&run_id],
            )
            .await;
    }

    /// A dispatch that THROWS produces `apply_failures = ["dispatch:A"]` and an
    /// empty `dispatched` — the claim the whole `TickOutcome` split rests on,
    /// asserted against a real `apply_tick` rather than a hand-built outcome.
    #[tokio::test]
    async fn apply_tick_records_a_thrown_dispatch_and_lands_nothing() {
        let (pg, run_id, rows) = one_row_in_memory(mk("A", 0, &[], SubtaskState::Submitted));
        let c = cfg();
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 0);
        assert_eq!(plan.to_dispatch, vec!["A".to_string()], "A is ready");

        let dispatcher = FakeDispatcher::dispatch_failing(DispatchError::Failed(
            "worktree acquisition failed".to_string(),
        ));
        let gate = FakeCoordGateClient::with_gate_id("g-1");
        let outcome = apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .expect("apply_tick");

        assert_eq!(
            outcome.apply_failures,
            vec!["dispatch:A".to_string()],
            "a dispatch that threw is an ATTEMPTED side effect that did not land"
        );
        assert!(
            outcome.dispatched.is_empty(),
            "nothing landed: {:?}",
            outcome.dispatched
        );
        assert!(outcome.transient_failures.is_empty(), "not transient");
        assert_eq!(
            *dispatcher.dispatched.lock().unwrap(),
            vec!["A".to_string()],
            "and it really was attempted"
        );
        // The row did not move: the arm issued no write (on this pool a write
        // would have failed, as an `Err` or an extra `apply_failures` entry,
        // and both are asserted away above), so the next tick re-decides the
        // same dispatch.

        // The E: entry is what carries that into the stall reason.
        let mut watch = StallWatch::default();
        assert!(tick_exit(&plan, &outcome, &mut watch, 0, &c).is_none());
        match tick_exit(&plan, &outcome, &mut watch, c.stall_after_secs, &c) {
            Some(RunExit::Stalled { reason }) => assert!(
                reason.contains("E:dispatch:A"),
                "the stall reason names the failed side effect: {reason}"
            ),
            other => panic!("expected a stall, got {other:?}"),
        }
    }

    /// A dispatch refused because the FLEET's fan-out bound is full is
    /// TRANSIENT: no `apply_failures`, and `tick_exit` REPLACES the row's
    /// entries — the `R:` this tick put there included — with a single `T:`,
    /// so the run does not stall on it however long ordinary contention lasts.
    /// The opposite verdict is what
    /// `ready_work_beyond_a_partially_admitting_cap_is_not_stuck` already gives
    /// the run-wide cap; this pins that the fleet-wide bound reads the same.
    ///
    /// The name says "inside its window" because the forgiveness is now a
    /// 30-minute window rather than an exemption. This used to assert the row
    /// was not watched at all, which is exactly how a bound that never freed
    /// left a run ticking at `running` forever with nothing able to see it.
    #[tokio::test]
    async fn a_full_fanout_bound_is_transient_and_never_stalls_a_run_inside_its_window() {
        let (pg, run_id, rows) = one_row_in_memory(mk("A", 0, &[], SubtaskState::Submitted));
        let c = cfg();
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 0);
        assert_eq!(
            plan.stall_fingerprint.keys(),
            ["A".to_string()],
            "the plan alone fingerprints the decided dispatch as R:A"
        );

        let dispatcher = FakeDispatcher::dispatch_failing(DispatchError::Transient(
            "the parallel fan-out bound (15) was fully occupied".to_string(),
        ));
        let gate = FakeCoordGateClient::with_gate_id("g-1");
        let outcome = apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .expect("apply_tick");

        assert!(
            outcome.apply_failures.is_empty(),
            "a full bound is not a did-not-land: {:?}",
            outcome.apply_failures
        );
        assert_eq!(outcome.transient_failures, vec!["A".to_string()]);
        assert!(outcome.dispatched.is_empty());

        let mut watch = StallWatch::default();
        for tick in 0..200i64 {
            assert!(
                tick_exit(&plan, &outcome, &mut watch, tick * 5, &c).is_none(),
                "tick {tick}: a row waiting for a fleet slot is waiting, not stuck"
            );
        }
        // 200 ticks reaches t=995 s, well inside the 1800 s transient window,
        // so no stall — the claim in this test's name still holds for every
        // realistic period of fleet contention.
        //
        // But the row IS watched now, which is the point of the change: the
        // emptiness this used to assert was the exemption that left a bound
        // which never frees invisible to the detector forever. It is watched
        // on the LONG window, carrying only a `T:` entry, and the two asserts
        // below pin both halves.
        assert_eq!(
            watch.watching(),
            vec!["A".to_string()],
            "the row stays under watch — on its own window, not exempt"
        );
        // Past the window, with nothing in flight, the run finally ends —
        // named, instead of ticking at `running` forever. The fingerprint is
        // read out of the exit `tick_exit` produced; this block used to
        // re-run `remove_key` + `push` on a clone here and assert on THAT,
        // which passes with the production change reverted.
        let exit = tick_exit(
            &plan,
            &outcome,
            &mut watch,
            c.transient_stall_after_secs,
            &c,
        )
        .expect("a fan-out bound that never frees is eventually a stall");
        let reason = exit.reason().unwrap();
        assert!(reason.contains("T:A"), "{exit:?}");
        assert!(
            !reason.contains("R:A"),
            "the `R:` the plan pushed is gone, so the row took the long window: {reason}"
        );
    }

    /// A row waits longer for a slot than the short window, or cannot be started for as
    /// long as that window, and starts at last. That tick does not end the run, which
    /// would leave the new worker behind.
    #[tokio::test]
    async fn a_row_that_starts_at_last_does_not_end_the_run() {
        let c = cfg();
        let short = c.stall_after_secs;
        for (error, start) in [
            (DispatchError::Transient("full".to_string()), 2 * short),
            (DispatchError::Failed("no worktree".to_string()), short),
        ] {
            let (pg, run_id, rows) = one_row_in_memory(mk("A", 0, &[], SubtaskState::Submitted));
            let gate = FakeCoordGateClient::default();
            let failing = FakeDispatcher::dispatch_failing(error);
            let working = FakeDispatcher::default();
            let mut timers = ReadyIdleTimers::default();
            let mut watch = StallWatch::default();
            for (now, dispatcher) in [(0, &failing), (start, &working)] {
                let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, now);
                let outcome = apply_tick(
                    &plan,
                    &rows,
                    run_id,
                    &pg,
                    dispatcher,
                    &gate,
                    &c,
                    &mut timers,
                )
                .await
                .expect("apply_tick");
                assert_eq!(tick_exit(&plan, &outcome, &mut watch, now, &c), None);
            }
            assert_eq!(*working.dispatched.lock().unwrap(), vec!["A".to_string()]);
        }
    }

    /// Nobody could ask about a gate for as long as an outage may last. Then coord
    /// answers, and neither that tick nor the one in which the row starts ends the run.
    #[tokio::test]
    async fn a_gate_answered_in_the_last_tick_of_an_outage_goes_on() {
        for gate_id in [None, Some("gate-1")] {
            let expected = "CI green on this repo";
            let row = mk_gated("X", 0, &[], expected, gate_id, gate_id.map(|_| "open"));
            let (pg, run_id, _) = one_row_run(row).await;
            let c = cfg();
            let gate = FakeCoordGateClient::with_gate_id("gate-1");
            gate.set_poll(GateStatus::Cleared);
            let dispatcher = FakeDispatcher::default();
            let mut timers = ReadyIdleTimers::default();
            let mut watch = StallWatch::default();
            let end = 5 + c.coord_block_stall_after_secs;
            let mut ticks = [0, 5].into_iter().chain((end..).step_by(5));
            while dispatcher.dispatched.lock().unwrap().is_empty() {
                let now = ticks.next().unwrap();
                assert!(now < end + 15, "the row starts");
                gate.set_unreachable(now < end);
                let rows = pg.list_subtasks(run_id).await.expect("list");
                let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, now);
                let outcome = apply_tick(
                    &plan,
                    &rows,
                    run_id,
                    &pg,
                    &dispatcher,
                    &gate,
                    &c,
                    &mut timers,
                )
                .await
                .expect("apply_tick");
                assert_eq!(
                    tick_exit(&plan, &outcome, &mut watch, now, &c),
                    None,
                    "{now}"
                );
            }
            drop_run(&pg, run_id).await;
        }
    }

    /// A re-prompt that will not land is recorded. It is the one side effect
    /// nothing else bounds: `reprompted_at` is inserted only on success, so the
    /// §5 deadline that FAILS the row is never armed, the row is `Working` with a
    /// `task_run_id` (excluded from the fingerprint) and `ReadyIdle` (so the
    /// silence deadline was cleared). The plan alone can never end this run.
    #[tokio::test]
    async fn a_reprompt_that_never_lands_is_recorded_and_bounded() {
        let trid = Uuid::new_v4();
        let mut row = mk("A", 0, &[], SubtaskState::Working);
        row.task_run_id = Some(trid);
        row.artifact = None;
        let (pg, run_id, rows) = one_row_in_memory(row);

        let c = OrchestrationRunConfig {
            // The worker has been Ready-without-artifact since the first tick.
            report_timeout_secs: 0,
            ..cfg()
        };
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &c, 0);
        assert_eq!(plan.to_reprompt.len(), 1, "the §5 first deadline fired");
        assert!(
            plan.stall_fingerprint.is_empty(),
            "and the PLAN says nothing is stuck — the row is Working with a task_run_id"
        );

        let dispatcher = FakeDispatcher::reprompt_failing("stdin write failed: broken pipe");
        let gate = FakeCoordGateClient::with_gate_id("g-1");
        let outcome = apply_tick(
            &plan,
            &rows,
            run_id,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .expect("apply_tick");

        assert_eq!(outcome.apply_failures, vec!["reprompt:A".to_string()]);
        assert!(
            timers.reprompted_at.is_empty(),
            "the second §5 deadline is NOT armed, which is why this needs its own bound"
        );
        // ...and the reconciler really does re-decide it forever.
        let plan2 = compute_tick(
            &rows,
            &signals,
            &mut timers,
            &c,
            c.report_timeout_secs + 10_000,
        );
        assert_eq!(plan2.to_reprompt.len(), 1, "re-decided, identically");
        assert!(plan2.to_fail.is_empty(), "and never failed on its own");

        // Only the OUTCOME can end this run.
        let mut plan_only = StallWatch::default();
        assert!(
            tick_exit(
                &plan,
                &TickOutcome::default(),
                &mut plan_only,
                c.stall_after_secs * 100,
                &c
            )
            .is_none(),
            "the plan alone never stalls a Working row"
        );
        let mut watch = StallWatch::default();
        assert!(tick_exit(&plan, &outcome, &mut watch, 0, &c).is_none());
        match tick_exit(&plan, &outcome, &mut watch, c.stall_after_secs, &c) {
            Some(RunExit::Stalled { reason }) => assert!(
                reason.contains("E:reprompt:A"),
                "the stall reason names the re-prompt: {reason}"
            ),
            other => panic!("expected a stall, got {other:?}"),
        }
    }

    /// A gate verdict that coord GAVE and PG would not store is recorded. The
    /// register variant is the expensive one: the row stays ungated, so the next
    /// tick registers a NEW coord gate — one leaked gate row per tick, with the
    /// run reading `running` and nothing on the subtask to show for it.
    #[tokio::test]
    async fn a_gate_verdict_that_will_not_persist_is_recorded() {
        let (pg, run_id, rows) = one_row_run(mk_gated(
            "test",
            0,
            &[],
            "CI green on this repo",
            None,
            None,
        ))
        .await;
        let c = cfg();
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 0);
        assert_eq!(plan.to_register_gate, vec!["test".to_string()]);

        // `set_subtask_gate` writes by (run_id, task_id); a run_id nothing was
        // written under is the cheapest honest "the durable write will not
        // land" — the same class as a PG refusal, and the reason the failure
        // cannot be recorded on the row itself.
        let missing_run = Uuid::new_v4();
        let dispatcher = FakeDispatcher::default();
        let gate = FakeCoordGateClient::with_gate_id("gate-abc");
        let outcome = apply_tick(
            &plan,
            &rows,
            missing_run,
            &pg,
            &dispatcher,
            &gate,
            &c,
            &mut timers,
        )
        .await
        .expect("apply_tick");

        assert_eq!(
            outcome.apply_failures,
            vec!["gate_persist:test".to_string()],
            "coord registered a gate the row will never carry"
        );
        assert_eq!(
            *gate.registered.lock().unwrap(),
            vec!["test".to_string()],
            "and the gate really was registered at coord — this is the leak"
        );
        let after = pg.list_subtasks(run_id).await.expect("list");
        assert!(
            after[0].gate_id.is_none(),
            "the row is still ungated, so the next tick registers ANOTHER gate"
        );
        drop_run(&pg, run_id).await;
    }

    // --- the coord-block window + the in-flight guard ----------------------

    /// A row whose ONLY stuck reason is a coord block is timed on
    /// `coord_block_stall_after_secs`, not the row-sized `stall_after_secs`.
    /// Coord reachability is a runner-wide condition no row can influence, and
    /// a few minutes of it is an ordinary event on this fleet.
    #[test]
    fn a_coord_block_is_timed_on_the_coord_window() {
        let c = cfg();
        let rows = vec![mk_gated(
            "X",
            0,
            &[],
            "CI green on this repo",
            Some("gate-1"),
            Some(GATE_STATUS_COORD_UNREACHABLE),
        )];
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 0);
        assert_eq!(plan.stall_fingerprint.keys(), ["X".to_string()]);
        assert_eq!(
            plan.stall_fingerprint.coord_only_keys(),
            ["X".to_string()],
            "its only reason is C:"
        );
        assert!(
            plan.in_flight_workers.is_empty(),
            "nothing is live, so the in-flight guard does not apply"
        );

        let mut watch = StallWatch::default();
        assert!(tick_exit(&plan, &TickOutcome::default(), &mut watch, 0, &c).is_none());
        assert!(
            tick_exit(
                &plan,
                &TickOutcome::default(),
                &mut watch,
                c.stall_after_secs,
                &c
            )
            .is_none(),
            "the row-sized window must NOT end a run on a coord blip"
        );
        assert!(
            tick_exit(
                &plan,
                &TickOutcome::default(),
                &mut watch,
                c.coord_block_stall_after_secs,
                &c
            )
            .is_some(),
            "but a coord outage still surfaces, on its own window"
        );
    }

    /// ...unless the SAME row is also stuck for a reason of its own, in which
    /// case the short window applies: the long one is for rows whose only
    /// problem is that coord is not answering.
    #[test]
    fn a_coord_blocked_row_that_also_fails_a_write_gets_the_short_window() {
        let c = cfg();
        let rows = vec![mk_gated(
            "X",
            0,
            &[],
            "CI green on this repo",
            Some("gate-1"),
            Some(GATE_STATUS_COORD_ERROR),
        )];
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &FakeSignals(Map::new()), &mut timers, &c, 0);
        let outcome = TickOutcome {
            apply_failures: vec!["gate_persist:X".to_string()],
            ..Default::default()
        };
        let mut watch = StallWatch::default();
        assert!(tick_exit(&plan, &outcome, &mut watch, 0, &c).is_none());
        assert!(
            tick_exit(&plan, &outcome, &mut watch, c.stall_after_secs, &c).is_some(),
            "a row that also cannot be written is stuck on its own account"
        );
    }

    /// A coord block does NOT end a run that still has live workers, however
    /// long coord stays unreachable — a stall exit RETURNS from the reconciler
    /// and orphans every session the run spawned. The window keeps accumulating
    /// underneath the guard, so the stall fires the moment the last worker is
    /// gone.
    #[test]
    fn a_coord_block_alone_does_not_end_a_run_with_live_workers() {
        let c = cfg();
        let trid = Uuid::new_v4();
        let mut worker = mk("A", 0, &[], SubtaskState::Working);
        worker.task_run_id = Some(trid);
        let blocked = mk_gated(
            "X",
            1,
            &[],
            "CI green on this repo",
            Some("gate-1"),
            Some(GATE_STATUS_COORD_UNREACHABLE),
        );
        let rows = vec![worker.clone(), blocked.clone()];
        // A busy mid-turn worker: `Working` with a moving output stamp, so the
        // silence deadline never reaches it either.
        let signals = FakeActivity::working(0);

        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &c, 0);
        assert_eq!(
            plan.in_flight_workers,
            vec!["A".to_string()],
            "A is live and is not the blocked row"
        );
        assert_eq!(plan.stall_fingerprint.keys(), ["X".to_string()]);

        let mut watch = StallWatch::default();
        for now in [
            0,
            c.stall_after_secs,
            c.coord_block_stall_after_secs,
            c.coord_block_stall_after_secs * 4,
        ] {
            signals.emit(now);
            assert!(
                tick_exit(&plan, &TickOutcome::default(), &mut watch, now, &c).is_none(),
                "now={now}: a coord block must not kill a run with a healthy worker in it"
            );
        }

        // The worker finishes. Nothing is in flight, and the window that has
        // been running underneath the guard fires immediately — no extra wait.
        let rows_idle = vec![
            {
                let mut a = worker;
                a.state = SubtaskState::Completed;
                a.task_run_id = None;
                a
            },
            blocked,
        ];
        let plan_idle = compute_tick(
            &rows_idle,
            &signals,
            &mut timers,
            &c,
            c.coord_block_stall_after_secs * 4,
        );
        assert!(plan_idle.in_flight_workers.is_empty());
        assert!(
            tick_exit(
                &plan_idle,
                &TickOutcome::default(),
                &mut watch,
                c.coord_block_stall_after_secs * 4,
                &c
            )
            .is_some(),
            "and the moment the run has nothing live, the accumulated window fires"
        );
    }

    /// A `Working` row that is ITSELF blocked on coord is not counted as live
    /// work — otherwise a coord block would guard itself open forever. The live
    /// shape is a DriftVerdict verify whose verdict read keeps failing.
    #[test]
    fn a_coord_blocked_working_row_does_not_count_as_live_work() {
        let c = cfg();
        let trid = Uuid::new_v4();
        let mut verify = mk("V", 0, &[], SubtaskState::Working);
        verify.expected_output = "DriftVerdict shows no drift".to_string();
        verify.task_run_id = Some(trid);
        verify.artifact = Some(report());
        verify.gate_status = Some(GATE_STATUS_COORD_UNREACHABLE.to_string());
        let rows = vec![verify];
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let signals = FakeSignals(sigs);
        let mut timers = ReadyIdleTimers::default();
        let plan = compute_tick(&rows, &signals, &mut timers, &c, 0);
        assert!(
            plan.in_flight_workers.is_empty(),
            "the blocked row is the stuck row; it cannot vouch for itself"
        );
        let mut watch = StallWatch::default();
        assert!(tick_exit(&plan, &TickOutcome::default(), &mut watch, 0, &c).is_none());
        assert!(
            tick_exit(
                &plan,
                &TickOutcome::default(),
                &mut watch,
                c.coord_block_stall_after_secs,
                &c
            )
            .is_some(),
            "so it still stalls on the coord window"
        );
    }

    /// `run_orchestration` must call `tick_exit` AFTER `apply_tick` and feed it
    /// the OUTCOME. The scenario separates the two orders: the row is `Working`
    /// with a `task_run_id`, so the PLAN's fingerprint is EMPTY and a `tick_exit`
    /// that ran first (or ignored the outcome) would loop at `running` forever.
    /// Only the applied re-prompt failure can end this run.
    #[tokio::test]
    async fn run_orchestration_decides_the_exit_from_the_applied_outcome() {
        let trid = Uuid::new_v4();
        let mut row = mk("A", 0, &[], SubtaskState::Working);
        row.task_run_id = Some(trid);
        row.artifact = None;
        let (pg, run_id, _rows) = one_row_run(row).await;

        let c = OrchestrationRunConfig {
            tick_interval_secs: 1,
            report_timeout_secs: 0,
            stall_after_secs: 0,
            ..cfg()
        };
        let mut sigs = Map::new();
        sigs.insert(trid, WorkerSignal::ReadyIdle);
        let loop_state: SharedLoopState = Arc::new(tokio::sync::Mutex::new(
            super::super::loop_engine::LoopState::new(),
        ));
        let (_stop_tx, stop_rx) = watch::channel(false);

        tokio::time::timeout(
            Duration::from_secs(60),
            run_orchestration(
                loop_state.clone(),
                run_id,
                pg.clone(),
                FakeDispatcher::reprompt_failing("stdin write failed: broken pipe"),
                FakeSignals(sigs),
                FakeCoordGateClient::with_gate_id("g-1"),
                c,
                stop_rx,
            ),
        )
        .await
        .expect("the run must END — a tick_exit that ignored the outcome would loop forever");

        let run = pg.get_run(run_id).await.expect("get_run").expect("row");
        assert_eq!(run.status, "stalled");
        let reason = run.status_reason.unwrap_or_default();
        assert!(
            reason.contains("E:reprompt:A"),
            "the durable reason names the side effect that did not land: {reason}"
        );
        drop_run(&pg, run_id).await;
    }
}
