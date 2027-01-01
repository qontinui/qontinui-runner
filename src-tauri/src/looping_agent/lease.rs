//! Shepherd slot leases — the PURE core of claim-first spawning.
//!
//! Phase 8 of plan `2026-07-17-session-autonomy-fabric.md`, design decision D3.
//! This module is the direct descendant of incident #1025 (the unlandable
//! shepherd spawn storm: 89 agents spawned against one PR because the tier-0
//! dedup CHECK and the tier-1 RECORD disagreed about who had already claimed
//! the work).
//!
//! ## The rule this module exists to make structural
//!
//! **NEVER check-then-spawn. ALWAYS claim-then-spawn.**
//!
//! "Is a shepherd already running?" → spawn-if-not is a TOCTOU race with a
//! window as wide as the check's round-trip. Every runner in the fleet ticks
//! concurrently, so every runner can observe "no shepherd" in the same window
//! and every runner then spawns one. The check is not merely unreliable; it is
//! unfixable — no amount of tightening closes a window that exists by
//! construction.
//!
//! The lease inverts it. Acquiring is an ATOMIC `SET NX PX` in coord's Redis
//! (`claims::acquire`), so exactly one caller can win a given slot, and the
//! WINNING IS THE PERMISSION. There is no separate check to disagree with.
//! [`gate_action`] is where that becomes structural rather than conventional:
//! the supervisor cannot spawn without a lease because the pure decision core
//! rewrites a lease-less spawn into [`Action::None`].
//!
//! ## Why reuse `claims` instead of a new marker table (D3)
//!
//! #1025's fix produced a claim-first marker, but it is PR-shepherd-specific
//! (`coord.pr_unlandable_attempts`). The general lease primitive already
//! exists: `claims::acquire` (SET NX PX) / `heartbeat` (returns `ok`/`stolen`)
//! / `release`, with a `coord.claims_audit` trail for free. D3: wire the
//! existing primitive, don't reinvent it.
//!
//! ## Lifecycle
//!
//! ```text
//! acquire(role:<tenant>:<role>:<slot>)  ──granted/claimed/──> spawn permitted
//!                                         renewed
//!                                       ──held─────────────> another live
//!                                                             shepherd owns
//!                                                             this slot: DO
//!                                                             NOTHING
//! heartbeat every tick while alive      ──ok───────────────> keep it
//!                                       ──stolen───────────> we lost it
//! release on clean stop                                       (frees the slot
//!                                                              immediately)
//! hold + tab dead past the orphan grace ────────────────────> release (a peer
//!                                                              can fill it)
//! hold + slot index >= a coord-lowered count ───────────────> release, re-walk
//! no hold + every slot held for the whole displacement
//!   window + our live unslotted tab ────────────────────────> no nudges, then
//!                                                              retire at idle
//! ```
//!
//! ## The hold tracks the tab
//!
//! Plan `2026-11-05-looping-agent-slot-lease-tracks-tab-liveness`. A slot
//! licenses a TAB. Renewing a slot whose tab is gone strands it: every peer
//! sees `held`, nobody fills it, and coord's placement view reports
//! `holder_without_live_session`. So the hold is conditional on the tab
//! ([`hold_decision`]): a tab that is alive (or being boot-restored) keeps its
//! slot unconditionally; a tab that has been dead for longer than
//! [`orphan_grace_ms`] since it last PROVED itself releases it. And a runner
//! only walks for a slot it can use ([`acquire_permitted`]): to adopt a live
//! tab, or to spawn one it is able and allowed to spawn.
//!
//! A dead runner stops heartbeating, its lease expires on TTL, and the freed
//! slot is acquired by exactly ONE surviving supervisor — one respawn, not a
//! storm, because the atomic acquire admits exactly one winner.

use super::desired_state::{DesiredSource, Exclusion};
use super::policy::{self, Action, Liveness};

/// Coord `ClaimKind` used for slot leases (snake_case wire form).
///
/// `semantic_resource` is the correct existing kind, not a convenient one: it
/// is documented as "a logically-named single-writer resource that lives ACROSS
/// files … reserve a logical slot before you edit the things that materialize
/// it", with the canonical key shape `<class>:<name>` and — critically — the
/// generic `SET NX` mutex IS the reservation (it runs no alembic sibling-fork
/// query). A shepherd slot is exactly that: a logical single-writer slot whose
/// materialization is a spawned session. Adding a bespoke `ClaimKind` would
/// mean a coord deploy to teach it a TTL the caller can already pass.
pub const LEASE_CLAIM_KIND: &str = "semantic_resource";

/// Slot-lease TTL.
///
/// Passed EXPLICITLY rather than taking `semantic_resource`'s 1800s default,
/// which is tuned for "hold while a human composes a change and opens a PR".
/// A shepherd slot is machine-held and heartbeated every supervisor tick (~5s),
/// so the only thing the TTL sizes is **how long a dead runner's slot stays
/// unfillable**. 1800s would strand a tenant's shepherd for 30 minutes after a
/// runner crash; 120s recovers in about two minutes while still tolerating
/// ~24 consecutive missed heartbeats — far more slack than any transient coord
/// blip needs.
pub const LEASE_TTL_SECS: i64 = 120;

/// Who holds a slot lease that is not ours, as coord named it.
///
/// `machine_id` is the holder's runner machine id, as coord parses it from the
/// claim's stored owner token. `session` is the holder's `agent_session_id` when the holding token is
/// session-scoped (`machine:session`); our own token is bare-machine, so a
/// `Some` session on our own machine id means a DIFFERENT session on this box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotHolder {
    pub machine_id: String,
    pub session: Option<String>,
}

/// Outcome of an acquire attempt, folded to the three cases the supervisor can
/// act on.
///
/// Two discriminator vocabularies reach this fold. The slot lease uses
/// `kind = semantic_resource` with no topic, and coord's `claims_acquire`
/// diverts exactly that request shape to the semantic-reserve door
/// (`claims_acquire` → `semantic_reserve_response`), so the LIVE wire is
/// `ReserveOutcome`: `granted` | `renewed` | `held` (holder in `holder`). The
/// plain `AcquireResult` vocabulary — `claimed` | `renewed` | `held` (holder in
/// `current_holder`) — is tolerated too, in case coord ever stops diverting.
/// See [`parse_acquire_body`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireOutcome {
    /// `granted` (reserve door, fresh), `claimed` (plain door, fresh) or
    /// `renewed` (we already held it — an idempotent re-acquire that extends
    /// the TTL). All three mean: this slot is OURS.
    Acquired,
    /// `held` — a DIFFERENT owner holds this slot. Another live shepherd is
    /// filling it; do nothing at all. `holder` is `None` when coord's body named
    /// nobody (key absent or an empty string) — never a fabricated id.
    Held { holder: Option<SlotHolder> },
    /// Transport error, non-2xx, or an unparseable body. NOT permission.
    Unavailable(String),
}

/// Outcome of a heartbeat on a lease we believe we hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatOutcome {
    /// Still ours; TTL extended.
    Ok,
    /// Another owner holds this slot now — coord returned a current holder
    /// (`None` when the body named nobody).
    Stolen { holder: Option<SlotHolder> },
    /// Nothing holds this slot: the grant EXPIRED, or was never taken. Coord
    /// answers this separately from `Stolen` so a lapse is not read as a theft
    /// (plan `2026-09-15-coord-claims-heartbeat-answers-an-expired-claim-as-stolen-with-no-holder`).
    /// Like `Stolen` it means we do NOT hold the slot — unlike `Stolen` it
    /// asserts no rival.
    NotHeld,
    /// Transport error. Says nothing about ownership.
    Unavailable(String),
}

/// The slot lease this supervisor currently holds for one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSlot {
    pub slot: u32,
    pub resource_key: String,
    /// When this supervisor took or re-adopted the slot (`claimed`/`granted`/
    /// `renewed`). After a runner restart this is the `renewed` instant.
    pub acquired_at_ms: i64,
    /// The last tick on which the agent's tab PROVED itself alive: running
    /// past its spawn grace (the supervisor's `spawn_streak_clears`).
    pub last_proven_alive_ms: Option<i64>,
}

impl HeldSlot {
    /// The orphan-grace anchor: `max(acquired_at_ms, last_proven_alive_ms)`.
    ///
    /// Anchored on PROVEN alive, not merely alive: a respawn that reads live
    /// for ten seconds and exits (the trust-dialog / 401 pattern) must not
    /// reset the clock on every attempt.
    pub fn anchor_ms(&self) -> i64 {
        self.last_proven_alive_ms
            .map_or(self.acquired_at_ms, |p| p.max(self.acquired_at_ms))
    }
}

/// How many spawn-failure backoff steps the orphan grace covers.
const ORPHAN_GRACE_BACKOFF_STEPS: u32 = 3;

/// How long a held slot may sit over a tab that is not alive before it is
/// released: one full spawn grace plus the first three spawn-failure backoffs
/// (`(90 + 30 + 60 + 120) s = 300 s` at the default policy). Derived from the
/// existing policy fields rather than a new knob.
///
/// A routine `DeathRespawn` never comes near it — the tab is respawned on the
/// tick it dies and reads alive again within a tick. This is the backstop: a
/// refused spawn or [`MAX_HOLDER_SPAWN_FAILURES`] failed ones release sooner.
pub fn orphan_grace_ms(spawn_grace_secs: u64) -> i64 {
    let backoffs: u64 = (1..=ORPHAN_GRACE_BACKOFF_STEPS)
        .map(policy::spawn_backoff_secs)
        .sum();
    let secs = spawn_grace_secs.saturating_add(backoffs);
    i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000)
}

/// What coord's device drain read says about this device's AGENT lane, this
/// tick (plan `2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap`,
/// D5). Folded by the supervisor from the same `DrainGate` the drain rewrite
/// uses, so the lease and the action gate judge one read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneObs {
    /// The lane is open: coord allows looping-agent work on this device.
    Open,
    /// Coord KNOWN-closed the lane: the device is `Drained`, or its dispatch
    /// role closes the agent lane (`RoleClosed`). A slot held here can never
    /// license a new cycle — the drain rewrite turns every `Nudge`/`Relaunch`
    /// into `None` — so it is handed over at the first idle tick.
    Closed,
    /// The drain state could not be read. Changes nothing: an unread lane is
    /// not evidence of a closed one (served `verification-and-evidence`
    /// `unknown-must-not-render-as-a-default`).
    Unknown,
}

/// The per-tick observation the supervisor hands the lease layer. Resolved
/// ONCE per tick, before the lease reconcile, so the lease and the decision
/// core judge the same tab (two reads per tick could disagree — the #1025
/// shape).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseTickObs {
    pub now_ms: i64,
    pub liveness: Liveness,
    /// The tab proved itself this tick: `Live` and past its spawn grace.
    pub proven_alive: bool,
    /// This runner could spawn a tab this tick: the agent registry permits it,
    /// the device drain allows it, and the spawn-failure backoff has elapsed.
    pub spawn_able: bool,
    pub spawn_grace_secs: u64,
    pub source: DesiredSource,
    pub slots: u32,
    /// The device's agent lane as coord's drain read reports it (D5).
    pub lane: LaneObs,
    /// The tab's turn is complete (`looping_agent::idle`'s raw quiescence
    /// verdict, BEFORE the supervisor's dialog veto) AND it is past its spawn
    /// grace: the first point at which closing it is not mid-run. The dialog
    /// veto is deliberately not applied: a hand-over CLOSES the tab and types
    /// nothing into it, exactly like the displacement retire, so a tab parked
    /// on a dialog on a closed lane must still hand over rather than pin the
    /// slot. The supervisor probes for it only while the lane is
    /// [`LaneObs::Closed`] (the only lane that reads it), so it is `false` on
    /// every other lane and whenever there is no live tab to probe.
    pub idle_past_grace: bool,
    /// Coord's desired-state rules could not be read this tick, so a posture
    /// of "not running" is the local fallback and not coord's answer. See
    /// [`stop_step`].
    pub rule_unread: bool,
    /// Whether coord's rule excludes this device from the role's slots (plan
    /// `2026-10-28-merge-shepherd-slot-is-won-by-any-runner-regardless-of-role-or-load`
    /// D4).
    pub exclusion: Exclusion,
    /// This runner's own resource guard reads CRITICAL, so it would refuse the
    /// spawn a slot licenses (same plan, D3). Read only when there is no tab
    /// alive: a tab that already runs here needs no headroom it does not have.
    /// An UNKNOWN guard reading is `false` — the guard fails open.
    pub guard_critical: bool,
}

/// Why a held slot is being given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseReason {
    /// The tab has not been alive for longer than the orphan grace.
    TabNotAlive,
    /// Coord lowered the count below this slot's index.
    OutOfRange,
    /// The device's agent lane is known-closed (drained or role-closed) and no
    /// tab is alive to retire: nothing will ever run on this slot here, so a
    /// runner on an open device should take it now rather than after the
    /// orphan grace (D5).
    LaneClosed,
    /// Coord excludes this device and no tab is alive to retire: nothing will
    /// run on this slot here (D4).
    Excluded,
    /// No tab is alive and this runner's resource guard is CRITICAL, so it
    /// could not host the tab the slot licenses (D3).
    GuardCritical,
}

/// What to do with a slot we hold, this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldDecision {
    Keep,
    Release(ReleaseReason),
    /// D5: the lane is known-closed and the live tab is idle — RETIRE the tab,
    /// THEN release the slot, and do not respawn. The order matters: releasing
    /// first would let a peer spawn a second shepherd while ours still runs.
    HandOver,
}

/// **Should a slot we hold be kept this tick?** Pure; evaluated before the
/// heartbeat.
///
/// 1. A slot index at or above a COORD-sourced count is released
///    (`OutOfRange`): the count was lowered. Only under `Coord` — the
///    local-registry fallback always reports one slot, so a failed
///    desired-state read must never release slot 1.
/// 2. Under a KNOWN-closed lane ([`LaneObs::Closed`], plan
///    `2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap` D5)
///    the slot is handed over at the first point that is not mid-run: a `Live`
///    tab that is idle past its grace → [`HoldDecision::HandOver`]; no alive
///    tab at all → released at once (`LaneClosed`, no orphan grace — no
///    respawn can come while the lane is shut); a busy or pending-restore tab
///    keeps it until its next idle tick. [`LaneObs::Unknown`] changes nothing.
/// 3. A tab that is alive (`Live` or `PendingRestore`) keeps its slot: never
///    freed by an authz refusal, an unknown drain, a backoff or anything else
///    short of rule 2's known-closed lane.
///    That includes an exclusion: the excluded holder hands over at its
///    relaunch boundary ([`exclusion_action`]), never here.
/// 4. With no tab alive, a slot this runner KNOWS it cannot fill is released at
///    once: the device is excluded (`Excluded`), or its resource guard reads
///    CRITICAL (`GuardCritical`). An unknown exclusion releases nothing.
/// 5. Otherwise (`Dead`/`Exited`) the slot is kept while
///    `now - anchor < orphan_grace` and released (`TabNotAlive`) once the
///    grace has passed. A clock that runs backwards keeps.
pub fn hold_decision(held_slot: u32, anchor_ms: i64, obs: &LeaseTickObs) -> HoldDecision {
    if obs.source == DesiredSource::Coord && held_slot >= obs.slots {
        return HoldDecision::Release(ReleaseReason::OutOfRange);
    }
    if obs.lane == LaneObs::Closed {
        if !obs.liveness.tab_alive() {
            return HoldDecision::Release(ReleaseReason::LaneClosed);
        }
        if obs.liveness == Liveness::Live && obs.idle_past_grace {
            return HoldDecision::HandOver;
        }
        // Busy (or a restore in flight): never mid-run. Next idle tick.
        return HoldDecision::Keep;
    }
    if obs.liveness.tab_alive() {
        return HoldDecision::Keep;
    }
    if obs.exclusion == Exclusion::Excluded {
        return HoldDecision::Release(ReleaseReason::Excluded);
    }
    if obs.guard_critical {
        return HoldDecision::Release(ReleaseReason::GuardCritical);
    }
    if obs.now_ms.saturating_sub(anchor_ms) >= orphan_grace_ms(obs.spawn_grace_secs) {
        HoldDecision::Release(ReleaseReason::TabNotAlive)
    } else {
        HoldDecision::Keep
    }
}

/// What a tick does about a posture of "not running", before anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopStep {
    /// Coord answered, and the posture that follows is OFF: release any held
    /// slot, stop.
    Release,
    /// Not wanted, on an unread rule, and nothing is held: nothing to do.
    Nothing,
    /// Go on to the hold decision (and, when wanted, the walk).
    GoOn,
}

/// **Does a posture of "not running" release a held slot?** Only when coord
/// answered. When its rules could not be read, "not running" is merely the local
/// registry's fallback, and acting on it handed the slot to a peer while this
/// tab kept running, once per failed poll (coord finding `78fcde2d`). The slot
/// is then held and heartbeaten; the posture still starts nothing, so an unread
/// rule is never a licence to spawn. A local switch turned off DURING such an
/// outage waits for coord's next answer too: it cannot be told from a row that
/// was off all along under a coord rule.
pub fn stop_step(running: bool, rule_unread: bool, holds: bool) -> StopStep {
    match (running, rule_unread, holds) {
        (true, _, _) | (false, true, true) => StopStep::GoOn,
        (false, false, _) => StopStep::Release,
        (false, true, false) => StopStep::Nothing,
    }
}

/// Consecutive spawn failures after which a holder with no live tab gives its
/// slot up: this runner has shown it cannot host the tab, and a peer might.
/// Three attempts span about 90 s of backoff, well inside the orphan grace.
/// It bounds spawns that return an error. A tab that starts and then exits at
/// once is a death, and the orphan grace bounds that.
pub const MAX_HOLDER_SPAWN_FAILURES: u32 = 3;

/// How a spawn attempt ended, as far as the slot is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnOutcome {
    Spawned,
    /// The resource guard (CRITICAL) or the workspace-trust gate refused it.
    Refused,
    /// Nothing about this runner was established: the spawn gate deferred it,
    /// the agent registry refused it before the attempt, or a refusal rested on
    /// a coord read that failed. The orphan grace still bounds the hold.
    Deferred,
    /// Any other failure, with the consecutive-failure streak it brings.
    Failed {
        streak: u32,
    },
}

/// **Does a holder release its slot after this spawn attempt?** (D3.) Never
/// while a tab is alive, and never on an outcome that is not about this runner.
pub fn releases_after_spawn(outcome: SpawnOutcome, tab_alive: bool) -> bool {
    !tab_alive
        && match outcome {
            SpawnOutcome::Refused => true,
            SpawnOutcome::Failed { streak } => streak >= MAX_HOLDER_SPAWN_FAILURES,
            SpawnOutcome::Spawned | SpawnOutcome::Deferred => false,
        }
}

/// Whether `now` is still inside the cooldown that follows an orphan release
/// (one lease TTL). At exactly one TTL the cooldown is over.
pub fn in_orphan_cooldown(now_ms: i64, last_orphan_release_ms: Option<i64>) -> bool {
    last_orphan_release_ms.is_some_and(|t| now_ms.saturating_sub(t) < LEASE_TTL_SECS * 1000)
}

/// **May this tick walk the candidate slots at all?** Pure.
///
/// * On a KNOWN-closed lane ([`LaneObs::Closed`], D5) only a `Live` tab may
///   walk. It must: a restarted runner (the held-slot memo is in memory only)
///   renews its OWN slot for a busy restored tab this way, and a holder whose
///   heartbeat lapsed re-adopts — without the walk the TTL would lapse, an
///   open peer would spawn, and two Shepherds would run. The tab then hands
///   the slot over at its first idle tick, as any closed-lane holder does.
///   Nothing else walks there: no spawn can follow, and a just-closed tab
///   that still reads `PendingRestore` while its lifecycle record closes must
///   not re-take the slot it handed over. An `Unknown` lane is not closed.
/// * A live (or restoring) tab may adopt a free slot, within the limits the
///   points below set: adopting is not a spawn, so neither the agent registry
///   nor the drain governs it.
/// * Otherwise only a runner that could actually spawn may take a slot, and
///   not inside the cooldown after it released one for a dead tab. Without
///   that, a runner whose spawns keep failing — or are refused with no backoff
///   (the resource guard, an unread trust dial) — would re-take the slot it
///   just gave up on the next tick.
/// * An EXCLUDED device (D4) walks only for a `Live` tab, for the closed lane's
///   reason: a restarted holder whose tab is mid-turn must renew its own slot,
///   or the TTL lapses and a peer spawns a second shepherd beside it. That tab
///   then hands over at its relaunch boundary ([`exclusion_action`]), so the
///   device never takes a slot for new work.
/// * `PendingRestore` is a tab coming back only while this process has released
///   no slot for a tab it lost. After such a release it is the closed tab's
///   lifecycle record still draining (up to about 3 minutes): nothing runs, and
///   adopting would take back the slot just given up.
/// * A slot wanted for a tab that would have to be SPAWNED is refused while the
///   resource guard reads CRITICAL (D3) and while the exclusion is UNKNOWN:
///   an unread rule is not permission.
pub fn acquire_permitted(obs: &LeaseTickObs, last_orphan_release_ms: Option<i64>) -> bool {
    acquire_refusal(obs, last_orphan_release_ms).is_none()
}

/// [`acquire_permitted`], naming the reason it refused.
pub fn acquire_refusal(
    obs: &LeaseTickObs,
    last_orphan_release_ms: Option<i64>,
) -> Option<&'static str> {
    if obs.exclusion == Exclusion::Excluded && obs.liveness != Liveness::Live {
        return Some("coord's rule excludes this device and no live tab is here to keep");
    }
    if obs.lane == LaneObs::Closed {
        return (obs.liveness != Liveness::Live)
            .then_some("the device's agent lane is closed and no live tab is here to keep");
    }
    if obs.liveness == Liveness::PendingRestore && last_orphan_release_ms.is_some() {
        return Some("the closed tab's record is still open after its slot was released");
    }
    if obs.liveness.tab_alive() {
        return None;
    }
    if in_orphan_cooldown(obs.now_ms, last_orphan_release_ms) {
        return Some("cooling down after releasing a slot for a dead tab");
    }
    if obs.guard_critical {
        return Some("the resource guard reads critical");
    }
    if obs.exclusion == Exclusion::Unknown {
        return Some("whether coord excludes this device could not be read");
    }
    (!obs.spawn_able)
        .then_some("cannot spawn (agent-registry refusal, device drain, or spawn backoff)")
}

/// What one tick's acquire walk established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkVerdict {
    Acquired {
        slot: u32,
    },
    /// Every candidate answered `held`. The only authoritative "no room" answer.
    AllHeld,
    /// A transport/parse failure stopped the walk. Never evidence.
    Unavailable,
    /// The walk did not run (not permitted, no identity, not running, or we
    /// already hold a slot).
    NotWalked,
}

/// Pure fold of a walk's ordered outcomes. Stops at the first `Acquired` or
/// `Unavailable`, exactly as the supervisor's loop does; nothing observed is
/// `NotWalked`.
pub fn walk_verdict(outcomes: &[(u32, AcquireOutcome)]) -> WalkVerdict {
    if outcomes.is_empty() {
        return WalkVerdict::NotWalked;
    }
    for (slot, outcome) in outcomes {
        match outcome {
            AcquireOutcome::Acquired => return WalkVerdict::Acquired { slot: *slot },
            AcquireOutcome::Unavailable(_) => return WalkVerdict::Unavailable,
            AcquireOutcome::Held { .. } => {}
        }
    }
    WalkVerdict::AllHeld
}

// -- Displacement: a live tab whose runner holds no slot (pathology B) --------

/// Minimum consecutive authoritative `held` walks before a displacement is
/// confirmed. Conservative during rollout: an OLD runner may still renew a
/// slot over a dead tab, and only the window below protects against that.
pub const DISPLACED_MIN_HELD_TICKS: u32 = 6;

/// How long every slot must have answered `held` before an unslotted live tab
/// is retired: `max(2 × TTL, orphan_grace + TTL)` — 420 s at the default
/// policy.
///
/// * `≥ 2 × TTL`: a key answered `held` for longer than its PX must have been
///   written (renewed or re-acquired) inside the window, so the holder is a
///   live supervisor, not the leftover of one that crashed.
/// * `> orphan_grace + TTL`: a holder sitting over a DEAD tab releases at its
///   orphan grace ([`hold_decision`]), and even a lost release lapses one TTL
///   later. So a holder whose tab is dead has always freed the slot before a
///   peer could confirm — the peer adopts it with its existing tab instead of
///   retiring the only live shepherd in the tenant.
pub fn displacement_confirm_ms(spawn_grace_secs: u64) -> i64 {
    let ttl_ms = LEASE_TTL_SECS * 1000;
    (2 * ttl_ms).max(orphan_grace_ms(spawn_grace_secs).saturating_add(ttl_ms))
}

/// The displacement memo for one agent: since when, and over how many walks,
/// every slot has answered `held` while our tab was live. In memory only,
/// like the held-slot memo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Displacement {
    pub since_ms: i64,
    pub held_ticks: u32,
}

/// The displacement transition. A memo exists only while the agent is
/// running under a COORD count, its tab is `Live`, and this tick's walk was
/// `AllHeld`. Every other observation — an acquire, an unavailable coord, a
/// missing identity, a tab that is not live, a local-registry count, a
/// stopped agent, a tick that did not walk — resets it. That is the fail-safe
/// direction: an outage of any length restores the nudges and can never build
/// toward a retirement.
pub fn next_displacement(
    prev: Option<Displacement>,
    walk: WalkVerdict,
    obs: &LeaseTickObs,
    running: bool,
) -> Option<Displacement> {
    let displaced = running
        && obs.source == DesiredSource::Coord
        && obs.liveness == Liveness::Live
        && walk == WalkVerdict::AllHeld;
    if !displaced {
        return None;
    }
    Some(match prev {
        Some(d) => Displacement {
            since_ms: d.since_ms,
            held_ticks: d.held_ticks.saturating_add(1),
        },
        None => Displacement {
            since_ms: obs.now_ms,
            held_ticks: 1,
        },
    })
}

/// How displaced an agent is this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Displaced {
    /// No memo: status quo, nudges pass.
    NotDisplaced,
    /// Coord says every slot is held by someone else, not yet for long enough
    /// to act on. No new cycle is started on the tab.
    Suspected,
    /// Held by others for the whole [`displacement_confirm_ms`] window AND at
    /// least [`DISPLACED_MIN_HELD_TICKS`] walks: retire the tab at idle.
    Confirmed,
}

impl Displaced {
    /// Stable lowercase label for logs and the status snapshot.
    pub fn label(self) -> &'static str {
        match self {
            Displaced::NotDisplaced => "not_displaced",
            Displaced::Suspected => "suspected",
            Displaced::Confirmed => "confirmed",
        }
    }
}

/// The displacement verdict. `Confirmed` needs BOTH the window and the tick
/// count; a clock that runs backwards never confirms.
pub fn displaced_verdict(
    d: Option<&Displacement>,
    now_ms: i64,
    spawn_grace_secs: u64,
) -> Displaced {
    match d {
        None => Displaced::NotDisplaced,
        Some(d)
            if now_ms.saturating_sub(d.since_ms) >= displacement_confirm_ms(spawn_grace_secs)
                && d.held_ticks >= DISPLACED_MIN_HELD_TICKS =>
        {
            Displaced::Confirmed
        }
        Some(_) => Displaced::Suspected,
    }
}

/// The displacement rewrite of one tick's action, applied LAST (after
/// [`gate_action`], the drain rewrite and the agent-registry rewrite), so
/// nothing downstream can turn a `Retire` back into a `Nudge`.
///
/// This — not [`gate_action`] — is where `Nudge` is gated: it receives coord's
/// AUTHORITATIVE verdict, where `gate_action` sees only a bool that cannot
/// tell "coord said held" from "coord was unreachable".
///
/// * `NotDisplaced` → the action, unchanged.
/// * `Suspected` → `Nudge` becomes `None` (a turn already in progress runs to
///   its end; no new one starts); everything else is unchanged.
/// * `Confirmed` → `Retire` on a quiescent tick (turn complete, past the spawn
///   grace), `None` otherwise — never mid-turn.
pub fn displacement_action(action: Action, displaced: Displaced, quiescent: bool) -> Action {
    match displaced {
        Displaced::NotDisplaced => action,
        Displaced::Suspected => match action {
            Action::Nudge => Action::None,
            other => other,
        },
        Displaced::Confirmed => {
            if quiescent {
                Action::Retire
            } else {
                Action::None
            }
        }
    }
}

/// D5's action rewrite, applied LAST: a tick on which the reconcile decided
/// [`HoldDecision::HandOver`] retires the tab whatever the decision core
/// wanted. Every other action is unchanged. The `Retire` arm never respawns,
/// and the supervisor releases the slot only after the tab is closed.
pub fn handover_action(action: Action, hand_over: bool) -> Action {
    if hand_over {
        Action::Retire
    } else {
        action
    }
}

/// Is this tab at a relaunch boundary (turn complete, and context-low or out of
/// cycles)? The decision core's own answer, before the lease, drain and registry
/// rewrites, because that is a fact about the tab and not about whether a
/// relaunch is allowed.
///
/// A tab parked on a dialog (`quiescent`, but never nudge-safe `idle`) is at a
/// boundary too, whatever its budget: no nudge can reach it, so its cycle count
/// never rises, and it would keep an excluded device's slot until someone
/// answered it.
pub fn at_relaunch_boundary(input: &policy::TickInput, quiescent: bool) -> bool {
    let parked = input.tab_alive && input.spawn_grace_elapsed && quiescent && !input.idle;
    parked || matches!(policy::decide(input), Action::Relaunch(_))
}

/// D4's action rewrite for an EXCLUDED device; every other exclusion passes
/// `gated` through.
///
/// * Relaunch boundary ([`at_relaunch_boundary`]) → `Retire`: the tab closes,
///   the supervisor then releases the slot, and nothing respawns.
/// * Live tab that coord AUTHORITATIVELY said holds no slot
///   ([`LeaseTick::unslotted`]) → `Retire` at the first quiescent tick, without
///   the displacement window: a peer runs the shepherd. An unanswered walk is
///   not evidence and retires nothing.
/// * `Spawn` → `None`.
/// * Otherwise unchanged: a slotted tab keeps its nudges until its boundary.
///
/// A stopped agent (`running = false`) is never touched.
pub fn exclusion_action(
    gated: Action,
    at_boundary: bool,
    exclusion: Exclusion,
    running: bool,
    unslotted: bool,
    live_and_quiescent: bool,
) -> Action {
    if exclusion != Exclusion::Excluded || !running {
        return gated;
    }
    if at_boundary || (unslotted && live_and_quiescent) {
        return Action::Retire;
    }
    match gated {
        Action::Spawn(_) => Action::None,
        other => other,
    }
}

/// D5 for a tab that coord has AUTHORITATIVELY said holds no slot, on a
/// known-closed lane ([`LeaseTick::unslotted`]: the agent is running, its slot
/// key could be named, and coord answered that the slot is not ours). The
/// drain stops every new cycle, so at its first idle tick it is retired too —
/// with nothing to release. A busy tab runs its turn out first.
///
/// `unslotted` is NOT `!holds`: a tick that could not name a slot (no fleet
/// role, no tenant, no machine id), an agent that is not wanted running, and a
/// walk coord did not answer all hold nothing too, and none of them is
/// evidence that this tab should go.
pub fn retire_unslotted_on_closed_lane(obs: &LeaseTickObs, unslotted: bool) -> bool {
    unslotted
        && obs.lane == LaneObs::Closed
        && obs.liveness == Liveness::Live
        && obs.idle_past_grace
}

/// What the lease reconcile reports to the supervisor for one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseTick {
    /// This supervisor holds a slot lease right now.
    pub holds: bool,
    /// What this tick's acquire walk established (`NotWalked` when it did not
    /// run — including every tick on which we already held a slot).
    pub walk: WalkVerdict,
    /// D5: we still hold the slot, but this tick must retire the idle tab and
    /// then release it ([`HoldDecision::HandOver`]).
    pub hand_over: bool,
    /// The agent is wanted running, its slot could be NAMED (role, tenant and
    /// machine id all resolved), and coord answered authoritatively that no
    /// slot is ours this tick (every candidate `held` by a peer, or our lease
    /// `stolen`/`not_held` at a hand-over). Only this feeds
    /// [`retire_unslotted_on_closed_lane`] and [`exclusion_action`]'s
    /// unslotted arm.
    pub unslotted: bool,
}

impl LeaseTick {
    /// A tick on which we hold no slot and did not walk.
    pub const NOT_HELD: LeaseTick = LeaseTick {
        holds: false,
        walk: WalkVerdict::NotWalked,
        hand_over: false,
        unslotted: false,
    };
    /// A tick on which coord answered that our lease is gone (stolen or
    /// expired at a hand-over) and we did not walk.
    pub const LOST: LeaseTick = LeaseTick {
        holds: false,
        walk: WalkVerdict::NotWalked,
        hand_over: false,
        unslotted: true,
    };
    /// A tick on which we kept the slot we already held.
    pub const HELD: LeaseTick = LeaseTick {
        holds: true,
        walk: WalkVerdict::NotWalked,
        hand_over: false,
        unslotted: false,
    };
    /// A tick on which we hold the slot only until the idle tab is retired.
    pub const HAND_OVER: LeaseTick = LeaseTick {
        holds: true,
        walk: WalkVerdict::NotWalked,
        hand_over: true,
        unslotted: false,
    };

    /// The report for a tick whose walk ran.
    pub fn walked(walk: WalkVerdict) -> LeaseTick {
        LeaseTick {
            holds: matches!(walk, WalkVerdict::Acquired { .. }),
            walk,
            hand_over: false,
            // Only the authoritative "every slot is a peer's" answer; an
            // unavailable walk says nothing about ownership.
            unslotted: matches!(walk, WalkVerdict::AllHeld),
        }
    }
}

/// Build the canonical slot resource key: `role:<tenant>:<role>:<slot>` (D3).
///
/// `<class>` is `role`, matching `semantic_resource`'s `<class>:<name>`
/// convention (coord stores the whole string opaquely and never splits past the
/// kind prefix, so the inner colons are free). The tenant is IN the key because
/// the lease is a per-tenant fleet invariant: two tenants each wanting one
/// shepherd must not contend for one slot.
pub fn slot_resource_key(tenant_id: &str, role: &str, slot: u32) -> String {
    format!("role:{tenant_id}:{role}:{slot}")
}

/// Which slots to attempt this tick, in order.
///
/// Holding a slot already → try only that one (the re-acquire/heartbeat path).
/// Otherwise every slot `0..slots`, ascending: the atomic acquire makes the
/// ORDER irrelevant to correctness (it only affects which runner lands on which
/// index), so a deterministic order keeps the behavior reproducible and the
/// tests honest.
pub fn candidate_slots(slots: u32, held: Option<u32>) -> Vec<u32> {
    match held {
        Some(s) => vec![s],
        None => (0..slots).collect(),
    }
}

/// **The claim-first gate.** Rewrites any session-CREATING action into
/// [`Action::None`] unless this supervisor holds a slot lease.
///
/// This is the structural enforcement of the #1025 lesson, and it is why the
/// supervisor cannot regress into check-then-spawn by accident: the spawn is
/// not guarded by a convention a future edit might forget, it is unreachable
/// without a lease.
///
/// * [`Action::Spawn`] — creates a session. Requires the lease.
/// * [`Action::Relaunch`] — closes the tab and creates a REPLACEMENT session.
///   Also requires the lease: without it we would either spawn an unlicensed
///   session or, worse, close a shepherd and fail to bring it back.
/// * [`Action::Nudge`] / [`Action::None`] — drive an already-licensed tab and
///   create nothing. Ungated, so a coord blip mid-cycle can't wedge a live
///   shepherd's cadence. The AUTHORITATIVE nudge gate — coord said every slot
///   is held by someone else — is [`displacement_action`], not this.
/// * [`Action::Retire`] — closes a tab; creates nothing. Passes through.
pub fn gate_action(action: Action, holds_lease: bool) -> Action {
    if holds_lease {
        return action;
    }
    match action {
        Action::Spawn(_) | Action::Relaunch(_) => Action::None,
        other => other,
    }
}

/// Does this acquire outcome grant permission to spawn? ONLY `Acquired` does.
///
/// Spelled out as its own predicate so the "unavailable is not permission"
/// invariant has exactly one home. A coord we cannot reach must never be read
/// as a free slot — that is the failure mode that manufactures storms.
pub fn spawn_permitted(outcome: &AcquireOutcome) -> bool {
    matches!(outcome, AcquireOutcome::Acquired)
}

/// Fold a heartbeat outcome into "do we still believe we hold this lease?".
///
/// The asymmetry is deliberate:
/// * `Stolen` and `NotHeld` are both COORD'S AUTHORITATIVE ANSWER that we do
///   not hold it → drop it. They differ only in whether a rival exists, which
///   matters for the operator-facing message, never for this predicate.
/// * `Unavailable` is OUR failure to ask → keep believing we hold it. Dropping
///   on a transport blip would make every runner release its slot during a coord
///   hiccup and then all race to re-acquire — self-inflicted churn. If coord is
///   genuinely gone, our TTL expires anyway and the slot frees itself, which is
///   the same outcome via the mechanism that is actually authoritative.
pub fn still_held_after_heartbeat(outcome: &HeartbeatOutcome) -> bool {
    match outcome {
        HeartbeatOutcome::Ok => true,
        HeartbeatOutcome::Stolen { .. } => false,
        HeartbeatOutcome::NotHeld => false,
        HeartbeatOutcome::Unavailable(_) => true,
    }
}

/// The first non-empty string among `keys` on `v`.
///
/// An empty string counts as absent: coord emits `""` when the key vanished
/// between SET-NX and GET (coord `claims::acquire`), and the reserve mapper emits
/// `held` + `""` for any non-claim acquire variant (`semantic_reserve_response`).
fn first_non_empty_str(v: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| v.get(*k).and_then(|s| s.as_str()))
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

/// The holder named by an acquire/heartbeat body.
///
/// Precedence: `holder` (the semantic-reserve shape — today's live wire), then
/// `current_holder` (the plain `AcquireResult` / `HeartbeatResult::Stolen`
/// shape). The session is read from `current_holder_session` on both shapes,
/// and only once a machine id was found — a session with no machine is not a
/// holder.
fn holder_from_body(v: &serde_json::Value) -> Option<SlotHolder> {
    let machine_id = first_non_empty_str(v, &["holder", "current_holder"])?;
    let session = first_non_empty_str(v, &["current_holder_session"]);
    Some(SlotHolder {
        machine_id,
        session,
    })
}

/// Parse a decoded `/claims/acquire` body (either door's shape — see
/// [`AcquireOutcome`]).
pub fn parse_acquire_body(v: &serde_json::Value) -> AcquireOutcome {
    let Some(result) = v.get("result").and_then(|r| r.as_str()) else {
        return AcquireOutcome::Unavailable("body missing `result` discriminator".to_string());
    };
    match result {
        // `granted` is the reserve door's fresh-grant word; `claimed` the plain
        // door's. Both are coord's authoritative grant to OUR owner token —
        // mapping `granted` is not fail-open, it is the same thing `claimed`
        // means. Leaving it unmapped stranded every fresh grant for one tick.
        "claimed" | "granted" | "renewed" => AcquireOutcome::Acquired,
        "held" => AcquireOutcome::Held {
            holder: holder_from_body(v),
        },
        // Topic/tenant/invalid results can't arise for this call shape (no
        // topic, no explicit tenant), but an unknown discriminator is NEVER
        // silently treated as permission.
        other => AcquireOutcome::Unavailable(format!("unexpected acquire result `{other}`")),
    }
}

/// Parse a decoded `/claims/heartbeat` body. The heartbeat is NOT diverted to
/// the reserve door, so `stolen` carries the plain `current_holder` /
/// `current_holder_session` (coord `HeartbeatResult`); the same precedence as
/// [`parse_acquire_body`] applies so a future divert parses too.
pub fn parse_heartbeat_body(v: &serde_json::Value) -> HeartbeatOutcome {
    let Some(result) = v.get("result").and_then(|r| r.as_str()) else {
        return HeartbeatOutcome::Unavailable("body missing `result` discriminator".to_string());
    };
    match result {
        "ok" => HeartbeatOutcome::Ok,
        "stolen" => HeartbeatOutcome::Stolen {
            holder: holder_from_body(v),
        },
        // An expired or absent claim. coord spelled this `stolen` with a null
        // holder until the plan above; an unmapped word here would fall to
        // `Unavailable`, which `still_held_after_heartbeat` reads as STILL
        // HELD — so a lapse would leave this supervisor running on a slot a
        // peer can take. That is the regression this arm exists to prevent.
        "not_held" => HeartbeatOutcome::NotHeld,
        other => HeartbeatOutcome::Unavailable(format!("unexpected heartbeat result `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::looping_agent::policy::{RelaunchReason, SpawnReason};

    #[test]
    fn resource_key_is_the_d3_shape() {
        assert_eq!(
            slot_resource_key("11111111-1111-1111-1111-111111111111", "merge_shepherd", 0),
            "role:11111111-1111-1111-1111-111111111111:merge_shepherd:0"
        );
    }

    #[test]
    fn resource_keys_are_distinct_per_tenant_and_per_slot() {
        // Two tenants each wanting one shepherd must not contend for one slot.
        assert_ne!(
            slot_resource_key("tenant-a", "merge_shepherd", 0),
            slot_resource_key("tenant-b", "merge_shepherd", 0)
        );
        assert_ne!(
            slot_resource_key("t", "merge_shepherd", 0),
            slot_resource_key("t", "merge_shepherd", 1)
        );
        assert_ne!(
            slot_resource_key("t", "merge_shepherd", 0),
            slot_resource_key("t", "merge_fixer", 0)
        );
    }

    // -- Claim-first ordering: NO SPAWN WITHOUT AN ACQUIRE ------------------

    #[test]
    fn spawn_is_impossible_without_a_lease() {
        // The heart of the phase. Every session-creating action is rewritten to
        // None when we hold no lease.
        for action in [
            Action::Spawn(SpawnReason::FirstSpawn),
            Action::Spawn(SpawnReason::DeathRespawn),
            Action::Relaunch(RelaunchReason::ContextLow),
            Action::Relaunch(RelaunchReason::CycleBudget),
        ] {
            assert_eq!(
                gate_action(action, false),
                Action::None,
                "{action:?} must be impossible without a slot lease (claim-first)"
            );
        }
    }

    #[test]
    fn spawn_passes_through_once_the_lease_is_held() {
        assert_eq!(
            gate_action(Action::Spawn(SpawnReason::FirstSpawn), true),
            Action::Spawn(SpawnReason::FirstSpawn)
        );
        assert_eq!(
            gate_action(Action::Relaunch(RelaunchReason::ContextLow), true),
            Action::Relaunch(RelaunchReason::ContextLow)
        );
    }

    #[test]
    fn non_creating_actions_are_never_gated() {
        // A live shepherd's cadence must not wedge just because a lease call
        // failed this tick. (The authoritative-only nudge gate is
        // `displacement_action`.)
        assert_eq!(gate_action(Action::Nudge, false), Action::Nudge);
        assert_eq!(gate_action(Action::None, false), Action::None);
    }

    fn holder(machine_id: &str, session: Option<&str>) -> Option<SlotHolder> {
        Some(SlotHolder {
            machine_id: machine_id.to_string(),
            session: session.map(str::to_string),
        })
    }

    fn acquire(body: &str) -> AcquireOutcome {
        parse_acquire_body(&serde_json::from_str(body).expect("fixture is valid JSON"))
    }

    fn heartbeat(body: &str) -> HeartbeatOutcome {
        parse_heartbeat_body(&serde_json::from_str(body).expect("fixture is valid JSON"))
    }

    #[test]
    fn only_an_acquired_outcome_grants_permission() {
        assert!(spawn_permitted(&AcquireOutcome::Acquired));
        assert!(!spawn_permitted(&AcquireOutcome::Held {
            holder: holder("other-machine", None)
        }));
        assert!(!spawn_permitted(&AcquireOutcome::Held { holder: None }));
        // "I couldn't reach coord" is NOT "the slot is free" — this assertion
        // is the storm-prevention invariant in one line.
        assert!(!spawn_permitted(&AcquireOutcome::Unavailable(
            "connection refused".into()
        )));
    }

    #[test]
    fn held_means_another_live_shepherd_owns_the_slot_so_do_nothing() {
        let outcome = acquire(r#"{"result":"held","current_holder":"machine-b"}"#);
        assert_eq!(
            outcome,
            AcquireOutcome::Held {
                holder: holder("machine-b", None)
            }
        );
        assert!(
            !spawn_permitted(&outcome),
            "a held slot must never be spawned into — that IS the storm"
        );
        assert_eq!(
            gate_action(Action::Spawn(SpawnReason::FirstSpawn), false),
            Action::None
        );
    }

    // -- parse_acquire_body: literal bodies in coord's serde shapes ----------
    //
    // Reserve shape = `ReserveOutcome` (coord `semantic_reserve`,
    // internally tagged on `result`, augmented with kind/resource_key/class/
    // name/grammar). Plain shape = `AcquireResult` (coord `claims`).

    /// The LIVE wire: the reserve door's `held` names the holder in `holder`.
    /// A mutation dropping the `"holder"` lookup turns this red.
    #[test]
    fn reserve_held_with_holder_and_session_names_both() {
        let outcome = acquire(
            r#"{"result":"held","holder":"3e7e4b04-75de-4efb-b718-c8ce8fcf7b17","current_holder_session":"5d7c3a7e-0b8b-4f3e-9d43-1c2a7e9b0f11","kind":"semantic_resource","resource_key":"role:c231d9da-0ca8-4fe4-bd81-0e3d6c20339a:merge_shepherd:0","class":"role","name":"c231d9da-0ca8-4fe4-bd81-0e3d6c20339a:merge_shepherd:0","grammar":"class_name"}"#,
        );
        assert_eq!(
            outcome,
            AcquireOutcome::Held {
                holder: holder(
                    "3e7e4b04-75de-4efb-b718-c8ce8fcf7b17",
                    Some("5d7c3a7e-0b8b-4f3e-9d43-1c2a7e9b0f11")
                )
            }
        );
        assert!(!spawn_permitted(&outcome));
    }

    #[test]
    fn reserve_held_without_session_key_has_no_session() {
        let outcome = acquire(
            r#"{"result":"held","holder":"3e7e4b04-75de-4efb-b718-c8ce8fcf7b17","kind":"semantic_resource","resource_key":"role:t:merge_shepherd:0"}"#,
        );
        assert_eq!(
            outcome,
            AcquireOutcome::Held {
                holder: holder("3e7e4b04-75de-4efb-b718-c8ce8fcf7b17", None)
            }
        );
        assert!(!spawn_permitted(&outcome));
    }

    #[test]
    fn legacy_plain_held_reads_current_holder_and_session() {
        let outcome = acquire(
            r#"{"result":"held","current_holder":"machine-legacy","current_holder_session":"sess-legacy"}"#,
        );
        assert_eq!(
            outcome,
            AcquireOutcome::Held {
                holder: holder("machine-legacy", Some("sess-legacy"))
            }
        );
        assert!(!spawn_permitted(&outcome));
    }

    #[test]
    fn when_both_keys_are_present_holder_wins() {
        let outcome = acquire(
            r#"{"result":"held","holder":"machine-reserve","current_holder":"machine-plain"}"#,
        );
        assert_eq!(
            outcome,
            AcquireOutcome::Held {
                holder: holder("machine-reserve", None)
            }
        );
        assert!(!spawn_permitted(&outcome));
    }

    #[test]
    fn held_with_no_holder_key_is_held_with_unknown_holder() {
        let outcome = acquire(r#"{"result":"held","kind":"semantic_resource"}"#);
        assert_eq!(outcome, AcquireOutcome::Held { holder: None });
        assert!(
            !spawn_permitted(&outcome),
            "an unnamed holder is still held"
        );
    }

    #[test]
    fn held_with_an_empty_holder_is_never_some_empty_string() {
        // The vanish race / non-claim reserve variant: `held` + `""`. A session
        // with no machine id is not a holder either.
        let outcome = acquire(r#"{"result":"held","holder":"","current_holder_session":"s"}"#);
        assert_eq!(outcome, AcquireOutcome::Held { holder: None });
        assert!(!spawn_permitted(&outcome));

        // An empty `holder` falls through to a non-empty legacy key.
        let outcome = acquire(r#"{"result":"held","holder":"","current_holder":"machine-c"}"#);
        assert_eq!(
            outcome,
            AcquireOutcome::Held {
                holder: holder("machine-c", None)
            }
        );
        assert!(!spawn_permitted(&outcome));
    }

    /// The reserve door's fresh-grant word. A mutation dropping `"granted"`
    /// turns this red.
    #[test]
    fn reserve_granted_is_acquired() {
        let outcome = acquire(
            r#"{"result":"granted","ttl_seconds":120,"kind":"semantic_resource","resource_key":"role:t:merge_shepherd:0","class":"role","name":"t:merge_shepherd:0"}"#,
        );
        assert_eq!(outcome, AcquireOutcome::Acquired);
        assert!(spawn_permitted(&outcome));
    }

    #[test]
    fn plain_claimed_and_renewed_are_acquired() {
        assert_eq!(
            acquire(r#"{"result":"claimed","ttl_seconds":120}"#),
            AcquireOutcome::Acquired
        );
        // `renewed` = we already hold it (restart / re-acquire) — still ours.
        assert_eq!(
            acquire(r#"{"result":"renewed","ttl_seconds":120}"#),
            AcquireOutcome::Acquired
        );
    }

    #[test]
    fn acquire_unknown_empty_or_missing_result_is_unavailable_never_permission() {
        for body in [
            r#"{"result":"tenant_not_bound"}"#,
            r#"{"result":""}"#,
            r#"{"ttl_seconds":120}"#,
            r#"{"result":7}"#,
            r#"null"#,
        ] {
            let outcome = acquire(body);
            assert!(
                matches!(outcome, AcquireOutcome::Unavailable(_)),
                "{body} must be Unavailable, got {outcome:?}"
            );
            assert!(
                !spawn_permitted(&outcome),
                "{body} must never be permission"
            );
        }
        assert_eq!(
            acquire(r#"{"ttl_seconds":120}"#),
            AcquireOutcome::Unavailable("body missing `result` discriminator".into())
        );
        assert_eq!(
            acquire(r#"{"result":"tenant_not_bound"}"#),
            AcquireOutcome::Unavailable("unexpected acquire result `tenant_not_bound`".into())
        );
    }

    // -- parse_heartbeat_body: plain `HeartbeatResult` (coord `claims`) --

    #[test]
    fn heartbeat_stolen_names_the_new_holder() {
        let outcome = heartbeat(
            r#"{"result":"stolen","current_holder":"3e7e4b04-75de-4efb-b718-c8ce8fcf7b17","current_holder_session":"sess-x"}"#,
        );
        assert_eq!(
            outcome,
            HeartbeatOutcome::Stolen {
                holder: holder("3e7e4b04-75de-4efb-b718-c8ce8fcf7b17", Some("sess-x"))
            }
        );
        assert!(!still_held_after_heartbeat(&outcome));
    }

    #[test]
    fn heartbeat_stolen_without_a_holder_is_stolen_with_none() {
        let outcome = heartbeat(r#"{"result":"stolen"}"#);
        assert_eq!(outcome, HeartbeatOutcome::Stolen { holder: None });
        assert!(!still_held_after_heartbeat(&outcome));
        assert_eq!(
            heartbeat(r#"{"result":"stolen","current_holder":null}"#),
            HeartbeatOutcome::Stolen { holder: None }
        );
    }

    #[test]
    fn heartbeat_ok_keeps_the_lease_and_a_transport_error_does_too() {
        assert_eq!(
            heartbeat(r#"{"result":"ok","ttl_seconds":120}"#),
            HeartbeatOutcome::Ok
        );
        assert!(still_held_after_heartbeat(&heartbeat(r#"{"result":"ok"}"#)));
        assert!(
            !still_held_after_heartbeat(&heartbeat(r#"{"result":"stolen"}"#)),
            "stolen is coord's authoritative answer that we do not hold it"
        );
        assert!(
            still_held_after_heartbeat(&HeartbeatOutcome::Unavailable("timeout".into())),
            "a transport blip must not make every runner drop and re-race its slot"
        );
        assert!(matches!(
            heartbeat(r#"{"ttl_seconds":120}"#),
            HeartbeatOutcome::Unavailable(_)
        ));
        assert!(matches!(
            heartbeat(r#"{"result":"wat"}"#),
            HeartbeatOutcome::Unavailable(_)
        ));
    }

    /// An EXPIRED claim drops the lease exactly as a stolen one does, and is
    /// parsed as its own verdict rather than falling through to `Unavailable`.
    ///
    /// The second assertion is the load-bearing one: `Unavailable` reads as
    /// STILL HELD, so an unmapped `not_held` would leave this supervisor
    /// believing it owns a slot coord has just said nobody owns — and a peer
    /// acquiring the same slot then runs a second agent on it. A mutation
    /// deleting the `"not_held"` arm turns this red.
    #[test]
    fn heartbeat_not_held_drops_the_lease_and_is_not_an_unavailable() {
        let outcome = heartbeat(r#"{"result":"not_held"}"#);
        assert_eq!(outcome, HeartbeatOutcome::NotHeld);
        assert!(
            !still_held_after_heartbeat(&outcome),
            "an expired claim is not held, however politely coord says so"
        );
        assert!(
            !matches!(outcome, HeartbeatOutcome::Stolen { .. }),
            "an expiry must stay distinguishable from a theft on the wire"
        );
    }

    #[test]
    fn candidate_slots_targets_only_the_held_slot_once_we_hold_one() {
        assert_eq!(candidate_slots(4, Some(2)), vec![2]);
        assert_eq!(candidate_slots(3, None), vec![0, 1, 2]);
        assert!(
            candidate_slots(0, None).is_empty(),
            "zero slots = nothing to chase"
        );
    }

    // -- Fleet simulation: the storm regression ----------------------------

    /// A minimal model of coord's `SET NX PX` slot mutex — the ONLY property
    /// the storm argument depends on: at most one owner per key at a time, and
    /// expiry frees the key.
    struct FakeCoordMutex {
        owners: std::collections::HashMap<String, (String, i64)>, // key -> (owner, expires_at)
    }

    impl FakeCoordMutex {
        fn new() -> Self {
            Self {
                owners: std::collections::HashMap::new(),
            }
        }
        fn acquire(&mut self, key: &str, owner: &str, now: i64) -> AcquireOutcome {
            match self.owners.get(key) {
                Some((holder, expires)) if *expires > now && holder != owner => {
                    AcquireOutcome::Held {
                        holder: Some(SlotHolder {
                            machine_id: holder.clone(),
                            session: None,
                        }),
                    }
                }
                // Free, expired, or already ours (renew).
                _ => {
                    self.owners
                        .insert(key.to_string(), (owner.to_string(), now + LEASE_TTL_SECS));
                    AcquireOutcome::Acquired
                }
            }
        }
    }

    /// One supervisor's claim-first tick, exactly as the real one composes it:
    /// acquire a candidate slot, then gate the spawn on the outcome. Returns
    /// whether it spawned.
    fn supervisor_tick(
        coord: &mut FakeCoordMutex,
        machine: &str,
        slots: u32,
        held: &mut Option<u32>,
        now: i64,
    ) -> bool {
        for slot in candidate_slots(slots, *held) {
            let key = slot_resource_key("tenant-x", "merge_shepherd", slot);
            let outcome = coord.acquire(&key, machine, now);
            if spawn_permitted(&outcome) {
                *held = Some(slot);
                let action = gate_action(Action::Spawn(SpawnReason::FirstSpawn), true);
                return matches!(action, Action::Spawn(_));
            }
        }
        // No lease → the gate makes a spawn structurally impossible.
        matches!(
            gate_action(Action::Spawn(SpawnReason::FirstSpawn), false),
            Action::Spawn(_)
        )
    }

    #[test]
    fn five_runners_racing_one_slot_produce_exactly_one_shepherd() {
        // The #1025 storm, replayed. Five supervisors tick concurrently against
        // N=1. Check-then-spawn gives five shepherds; claim-first gives one.
        let mut coord = FakeCoordMutex::new();
        let mut held = [None; 5];
        let spawns: usize = (0..5)
            .filter(|i| supervisor_tick(&mut coord, &format!("machine-{i}"), 1, &mut held[*i], 0))
            .count();
        assert_eq!(spawns, 1, "exactly one runner may fill a single slot");

        // And it stays one across subsequent ticks — the holder renews, the
        // losers keep losing. No drift, no second shepherd.
        let spawns: usize = (0..5)
            .filter(|i| supervisor_tick(&mut coord, &format!("machine-{i}"), 1, &mut held[*i], 5))
            .count();
        assert_eq!(spawns, 1, "the holder renews; nobody else may spawn");
    }

    #[test]
    fn n_slots_admit_exactly_n_shepherds_fleet_wide() {
        let mut coord = FakeCoordMutex::new();
        let mut held = [None; 5];
        let spawns: usize = (0..5)
            .filter(|i| supervisor_tick(&mut coord, &format!("machine-{i}"), 2, &mut held[*i], 0))
            .count();
        assert_eq!(
            spawns, 2,
            "count=2 must admit exactly two shepherds fleet-wide"
        );
    }

    #[test]
    fn an_expired_lease_yields_exactly_one_respawn_not_a_storm() {
        // machine-0 wins the only slot, then its runner DIES (it stops
        // heartbeating). The lease expires. The four survivors all notice on
        // the same tick — the #1025 shape exactly.
        let mut coord = FakeCoordMutex::new();
        let mut held: Vec<Option<u32>> = vec![None; 5];
        assert!(supervisor_tick(&mut coord, "machine-0", 1, &mut held[0], 0));

        // Before expiry, nobody may take over.
        let takeovers: usize = (1..5)
            .filter(|i| supervisor_tick(&mut coord, &format!("machine-{i}"), 1, &mut held[*i], 10))
            .count();
        assert_eq!(takeovers, 0, "a live lease must not be stolen");

        // After expiry (machine-0 is gone and never renews), the survivors race.
        let now = LEASE_TTL_SECS + 1;
        let respawns: usize = (1..5)
            .filter(|i| supervisor_tick(&mut coord, &format!("machine-{i}"), 1, &mut held[*i], now))
            .count();
        assert_eq!(
            respawns, 1,
            "an expired lease must yield EXACTLY ONE respawn — four would be the #1025 storm"
        );
    }

    #[test]
    fn a_restarted_runner_renews_its_own_lease_rather_than_deadlocking_on_it() {
        // machine-0 holds the slot, then its supervisor restarts and forgets
        // (`held = None`). Its re-acquire must return Acquired (renew), NOT
        // Held-by-itself — otherwise a restart would permanently strand the
        // slot behind the runner's own lease.
        let mut coord = FakeCoordMutex::new();
        let mut held = None;
        assert!(supervisor_tick(&mut coord, "machine-0", 1, &mut held, 0));

        let mut held_after_restart = None;
        assert!(
            supervisor_tick(&mut coord, "machine-0", 1, &mut held_after_restart, 5),
            "a runner must be able to re-acquire (renew) its OWN lease after a restart"
        );
        assert_eq!(held_after_restart, Some(0));
    }

    // -- The hold tracks the tab (plan 2026-11-05-…-tracks-tab-liveness) ----

    const GRACE_SECS: u64 = 90;
    const TICK_MS: i64 = 5_000;
    const TTL_MS: i64 = LEASE_TTL_SECS * 1000;

    fn obs(now_ms: i64, liveness: Liveness) -> LeaseTickObs {
        LeaseTickObs {
            now_ms,
            liveness,
            proven_alive: false,
            spawn_able: true,
            spawn_grace_secs: GRACE_SECS,
            source: DesiredSource::Coord,
            slots: 1,
            lane: LaneObs::Open,
            idle_past_grace: false,
            rule_unread: false,
            exclusion: Exclusion::NotExcluded,
            guard_critical: false,
        }
    }

    fn held() -> AcquireOutcome {
        AcquireOutcome::Held { holder: None }
    }

    #[test]
    fn orphan_grace_is_spawn_grace_plus_three_backoffs() {
        assert_eq!(orphan_grace_ms(90), 300_000);
        // One ordinary failed respawn (grace + first backoff) never costs the slot.
        assert!(
            orphan_grace_ms(90)
                > (GRACE_SECS as i64) * 1000 + (policy::spawn_backoff_secs(1) as i64) * 1000
        );
        assert_eq!(
            orphan_grace_ms(u64::MAX),
            i64::MAX,
            "saturates, never panics"
        );
    }

    #[test]
    fn the_anchor_is_the_later_of_acquire_and_last_proof() {
        let mut h = HeldSlot {
            slot: 0,
            resource_key: "k".into(),
            acquired_at_ms: 1_000,
            last_proven_alive_ms: None,
        };
        assert_eq!(h.anchor_ms(), 1_000);
        h.last_proven_alive_ms = Some(500);
        assert_eq!(h.anchor_ms(), 1_000, "a proof older than the acquire");
        h.last_proven_alive_ms = Some(9_000);
        assert_eq!(h.anchor_ms(), 9_000);
    }

    #[test]
    fn a_live_or_pending_tab_keeps_its_slot_at_any_age() {
        // The authz-refusal invariant: tab liveness — never `spawn_able` — is
        // what keeps the slot.
        let ten_days = 10 * 24 * 3_600 * 1000;
        for l in [Liveness::Live, Liveness::PendingRestore] {
            let o = LeaseTickObs {
                spawn_able: false,
                ..obs(ten_days, l)
            };
            assert_eq!(hold_decision(0, 0, &o), HoldDecision::Keep, "{l:?}");
        }
    }

    #[test]
    fn a_dead_tab_keeps_its_slot_inside_the_grace() {
        let g = orphan_grace_ms(GRACE_SECS);
        for l in [Liveness::Dead, Liveness::Exited] {
            assert_eq!(hold_decision(0, 0, &obs(g - 1, l)), HoldDecision::Keep);
        }
    }

    #[test]
    fn a_dead_tab_releases_past_the_grace() {
        let g = orphan_grace_ms(GRACE_SECS);
        for l in [Liveness::Dead, Liveness::Exited] {
            assert_eq!(
                hold_decision(0, 1_000, &obs(1_000 + g, l)),
                HoldDecision::Release(ReleaseReason::TabNotAlive),
                "{l:?}: the grace boundary is inclusive"
            );
        }
    }

    #[test]
    fn clock_skew_never_releases() {
        assert_eq!(
            hold_decision(0, 10_000_000, &obs(0, Liveness::Dead)),
            HoldDecision::Keep
        );
    }

    #[test]
    fn an_out_of_range_slot_releases_only_under_a_coord_count() {
        assert_eq!(
            hold_decision(1, 0, &obs(0, Liveness::Live)),
            HoldDecision::Release(ReleaseReason::OutOfRange),
            "even with a live tab"
        );
        let local = LeaseTickObs {
            source: DesiredSource::LocalRegistry,
            ..obs(0, Liveness::Live)
        };
        assert_eq!(
            hold_decision(1, 0, &local),
            HoldDecision::Keep,
            "a failed desired-state read (local fallback = 1 slot) never releases slot 1"
        );
        assert_eq!(
            hold_decision(0, 0, &obs(0, Liveness::Live)),
            HoldDecision::Keep
        );
    }

    // -- D5: a lane-closed holder hands its slot over at its first idle tick --

    /// A `Live` tab past its grace on a device whose lane reads `lane`.
    fn lane_obs(lane: LaneObs, idle_past_grace: bool) -> LeaseTickObs {
        LeaseTickObs {
            lane,
            idle_past_grace,
            ..obs(1_000_000, Liveness::Live)
        }
    }

    #[test]
    fn a_drained_holder_with_an_idle_tab_retires_and_releases() {
        // Mutation guard: a hold_decision that keeps the slot on a drain (the
        // pre-D5 rule 2) fails here.
        assert_eq!(
            hold_decision(0, 0, &lane_obs(LaneObs::Closed, true)),
            HoldDecision::HandOver
        );
        // The hand-over retires, whatever the decision core wanted...
        for a in ALL_ACTIONS {
            assert_eq!(handover_action(a, true), Action::Retire, "{a:?}");
            assert_eq!(handover_action(a, false), a, "{a:?}");
        }
        // ...and with the tab gone the slot is released at once, never held
        // through the orphan grace, and never re-walked into a respawn: a
        // closed lane leaves the runner nothing it may spawn.
        for l in [Liveness::Dead, Liveness::Exited] {
            let gone = LeaseTickObs {
                lane: LaneObs::Closed,
                spawn_able: false,
                ..obs(1, l)
            };
            assert_eq!(
                hold_decision(0, 0, &gone),
                HoldDecision::Release(ReleaseReason::LaneClosed),
                "{l:?}"
            );
            // Discriminating: even a runner that COULD spawn takes no slot on
            // a closed lane (a stale spawn_able must not reopen it).
            let able = LeaseTickObs {
                spawn_able: true,
                ..gone
            };
            assert!(!acquire_permitted(&able, None), "{l:?}: no respawn");
            assert!(
                acquire_permitted(
                    &LeaseTickObs {
                        lane: LaneObs::Open,
                        ..able
                    },
                    None
                ),
                "{l:?}: the same observation on an open lane may walk"
            );
        }
        // A LIVE tab on a closed lane may walk: a restarted runner renews its
        // own slot for a busy restored tab, a lapsed holder re-adopts.
        assert!(acquire_permitted(&lane_obs(LaneObs::Closed, false), None));
        // The tab just closed can read PendingRestore for a tick or two; that
        // must not re-adopt the slot just handed over.
        let restoring = LeaseTickObs {
            lane: LaneObs::Closed,
            ..obs(1, Liveness::PendingRestore)
        };
        assert!(!acquire_permitted(&restoring, None));
        assert!(acquire_permitted(
            &LeaseTickObs {
                lane: LaneObs::Unknown,
                ..restoring
            },
            None
        ));
        // An out-of-range slot is still released as OutOfRange first.
        assert_eq!(
            hold_decision(1, 0, &lane_obs(LaneObs::Closed, true)),
            HoldDecision::Release(ReleaseReason::OutOfRange)
        );
    }

    #[test]
    fn an_unslotted_idle_tab_on_a_closed_lane_retires() {
        // `walked` reports unslotted only for coord's authoritative all-held.
        assert!(LeaseTick::walked(WalkVerdict::AllHeld).unslotted);
        for w in [
            WalkVerdict::Acquired { slot: 0 },
            WalkVerdict::Unavailable,
            WalkVerdict::NotWalked,
        ] {
            assert!(!LeaseTick::walked(w).unslotted, "{w:?}");
        }
        const { assert!(!LeaseTick::NOT_HELD.unslotted && LeaseTick::LOST.unslotted) };
        assert!(retire_unslotted_on_closed_lane(
            &lane_obs(LaneObs::Closed, true),
            true
        ));
        // Not without coord's "not ours" answer, not busy, not on an open or
        // unknown lane, not without a live tab.
        assert!(!retire_unslotted_on_closed_lane(
            &lane_obs(LaneObs::Closed, true),
            false
        ));
        assert!(!retire_unslotted_on_closed_lane(
            &lane_obs(LaneObs::Closed, false),
            true
        ));
        for lane in [LaneObs::Open, LaneObs::Unknown] {
            assert!(!retire_unslotted_on_closed_lane(
                &lane_obs(lane, true),
                true
            ));
        }
        let pending = LeaseTickObs {
            liveness: Liveness::PendingRestore,
            ..lane_obs(LaneObs::Closed, true)
        };
        assert!(!retire_unslotted_on_closed_lane(&pending, true));
    }

    #[test]
    fn a_drained_holder_with_a_busy_tab_keeps_its_slot() {
        assert_eq!(
            hold_decision(0, 0, &lane_obs(LaneObs::Closed, false)),
            HoldDecision::Keep,
            "never mid-run: a busy tab keeps the slot until its next idle tick"
        );
        // A restore in flight is not idle either.
        let pending = LeaseTickObs {
            lane: LaneObs::Closed,
            idle_past_grace: true,
            ..obs(1_000_000, Liveness::PendingRestore)
        };
        assert_eq!(hold_decision(0, 0, &pending), HoldDecision::Keep);
        // The tick the busy tab goes idle, it hands over.
        assert_eq!(
            hold_decision(0, 0, &lane_obs(LaneObs::Closed, true)),
            HoldDecision::HandOver
        );
    }

    #[test]
    fn an_unknown_lane_releases_nothing() {
        // An idle live tab keeps its slot at any age.
        let ten_days = 10 * 24 * 3_600 * 1000;
        let idle = LeaseTickObs {
            now_ms: ten_days,
            ..lane_obs(LaneObs::Unknown, true)
        };
        assert_eq!(hold_decision(0, 0, &idle), HoldDecision::Keep);
        // A dead tab under an unknown lane still gets the full orphan grace —
        // the unknown read never shortens it to the closed-lane release.
        let g = orphan_grace_ms(GRACE_SECS);
        let dead = LeaseTickObs {
            lane: LaneObs::Unknown,
            ..obs(g - 1, Liveness::Dead)
        };
        assert_eq!(hold_decision(0, 0, &dead), HoldDecision::Keep);
        // And an open lane behaves exactly as before D5.
        assert_eq!(
            hold_decision(0, 0, &lane_obs(LaneObs::Open, true)),
            HoldDecision::Keep
        );
    }

    #[test]
    fn acquire_permitted_matrix() {
        let now = 1_000_000;
        // Alive → adopt, even when this runner could not spawn.
        for l in [Liveness::Live, Liveness::PendingRestore] {
            let o = LeaseTickObs {
                spawn_able: false,
                ..obs(now, l)
            };
            assert!(acquire_permitted(&o, None), "{l:?}");
            // After a release for a lost tab, a pending record is that tab's.
            assert_eq!(
                acquire_permitted(&o, Some(now - 10 * TTL_MS)),
                l == Liveness::Live
            );
        }
        for l in [Liveness::Dead, Liveness::Exited] {
            assert!(acquire_permitted(&obs(now, l), None));
            let refused = LeaseTickObs {
                spawn_able: false,
                ..obs(now, l)
            };
            assert!(!acquire_permitted(&refused, None));
            // Inside the cooldown after an orphan release.
            assert!(!acquire_permitted(&obs(now, l), Some(now - TTL_MS + 1)));
            // The boundary: exactly one TTL later the cooldown is over.
            assert!(acquire_permitted(&obs(now, l), Some(now - TTL_MS)));
        }
    }

    #[test]
    fn walk_verdict_folds() {
        let unavailable = || AcquireOutcome::Unavailable("timeout".into());
        assert_eq!(
            walk_verdict(&[(0, held()), (1, held())]),
            WalkVerdict::AllHeld
        );
        assert_eq!(
            walk_verdict(&[(0, held()), (1, unavailable())]),
            WalkVerdict::Unavailable
        );
        assert_eq!(
            walk_verdict(&[(0, held()), (1, AcquireOutcome::Acquired)]),
            WalkVerdict::Acquired { slot: 1 }
        );
        assert_eq!(
            walk_verdict(&[(0, unavailable())]),
            WalkVerdict::Unavailable
        );
        assert_eq!(walk_verdict(&[]), WalkVerdict::NotWalked);
        // A `held` naming nobody is still held.
        assert_eq!(
            walk_verdict(&[(0, AcquireOutcome::Held { holder: None })]),
            WalkVerdict::AllHeld
        );
    }

    // -- Fleet simulations --------------------------------------------------

    /// A richer model of coord's slot mutex than [`FakeCoordMutex`]: TTLs in
    /// MILLISECONDS, heartbeat/release, and an outage switch under which every
    /// call answers `Unavailable`.
    struct SimCoord {
        owners: std::collections::HashMap<String, (String, i64)>,
        outage: bool,
    }

    impl SimCoord {
        fn new() -> Self {
            Self {
                owners: std::collections::HashMap::new(),
                outage: false,
            }
        }
        fn live_owner(&self, key: &str, now: i64) -> Option<&str> {
            self.owners
                .get(key)
                .filter(|(_, exp)| *exp > now)
                .map(|(o, _)| o.as_str())
        }
        fn acquire(&mut self, key: &str, owner: &str, now: i64) -> AcquireOutcome {
            if self.outage {
                return AcquireOutcome::Unavailable("outage".into());
            }
            match self.live_owner(key, now) {
                Some(h) if h != owner => AcquireOutcome::Held {
                    holder: Some(SlotHolder {
                        machine_id: h.to_string(),
                        session: None,
                    }),
                },
                _ => {
                    self.owners
                        .insert(key.to_string(), (owner.to_string(), now + TTL_MS));
                    AcquireOutcome::Acquired
                }
            }
        }
        fn heartbeat(&mut self, key: &str, owner: &str, now: i64) -> HeartbeatOutcome {
            if self.outage {
                return HeartbeatOutcome::Unavailable("outage".into());
            }
            match self.live_owner(key, now) {
                Some(h) if h == owner => {
                    self.owners
                        .insert(key.to_string(), (owner.to_string(), now + TTL_MS));
                    HeartbeatOutcome::Ok
                }
                Some(_) => HeartbeatOutcome::Stolen { holder: None },
                None => HeartbeatOutcome::NotHeld,
            }
        }
        fn release(&mut self, key: &str, owner: &str) {
            if self.outage {
                return; // best effort: the TTL is the backstop
            }
            if self.owners.get(key).is_some_and(|(o, _)| o == owner) {
                self.owners.remove(key);
            }
        }
    }

    /// How a runner's spawns behave.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SpawnBehavior {
        /// The spawn succeeds and the tab stays up.
        Ok,
        /// Every spawn fails (bad account) and takes the backoff.
        Fails,
        /// Every spawn is refused by the resource guard: no backoff.
        Refused,
        /// Every spawn is deferred (a loaded machine, an unread dial): no
        /// backoff, and nothing established about this runner.
        Deferred,
        /// The spawn succeeds, then the tab exits one tick later (the
        /// trust-dialog / 401 pattern) — an early exit takes the backoff.
        ExitsEarly,
    }

    struct SimRunner {
        name: &'static str,
        held: Option<HeldSlot>,
        tab: Liveness,
        last_spawn_at: Option<i64>,
        spawn: SpawnBehavior,
        /// The agent registry permits a spawn (the authz opt-in).
        authz: bool,
        /// The idle probe reads turn-complete.
        idle: bool,
        /// The device's agent lane (D5). `Open` in every pre-D5 simulation.
        lane: LaneObs,
        /// The resolved posture, and whether coord's rules were unread.
        running: bool,
        rule_unread: bool,
        exclusion: Exclusion,
        /// This runner's resource guard reads CRITICAL (it refuses spawns).
        guard_critical: bool,
        /// The decision core reaches a relaunch boundary at the next idle tick.
        context_low: bool,
        /// Closing the tab fails (the supervisor's `TerminalManager::close`
        /// error arm): the tab stays up and a hand-over keeps the slot.
        close_fails: bool,
        /// A tab closed here reads `PendingRestore` until the test ends it: its
        /// lifecycle record closes later than its process.
        record_lingers: bool,
        failures: u32,
        next_spawn_at: i64,
        last_orphan_release: Option<i64>,
        displacement: Option<Displacement>,
        spawns: u32,
        nudges: u32,
        retires: u32,
        releases: Vec<(i64, ReleaseReason)>,
    }

    impl SimRunner {
        fn new(name: &'static str, tab: Liveness, spawn: SpawnBehavior) -> Self {
            Self {
                name,
                held: None,
                tab,
                last_spawn_at: None,
                spawn,
                authz: true,
                idle: true,
                lane: LaneObs::Open,
                running: true,
                rule_unread: false,
                exclusion: Exclusion::NotExcluded,
                guard_critical: false,
                context_low: false,
                close_fails: false,
                record_lingers: false,
                failures: 0,
                next_spawn_at: 0,
                last_orphan_release: None,
                displacement: None,
                spawns: 0,
                nudges: 0,
                retires: 0,
                releases: Vec::new(),
            }
        }
        /// Start the runner already holding `slot`, its tab proven at `at`.
        fn holding(mut self, slot: u32, at: i64) -> Self {
            self.held = Some(HeldSlot {
                slot,
                resource_key: key(slot),
                acquired_at_ms: at,
                last_proven_alive_ms: Some(at),
            });
            self
        }
        fn live_tab(&self) -> bool {
            self.tab == Liveness::Live
        }
        /// What a tab reads as on the tick after this runner closed it.
        fn closed_tab(&self) -> Liveness {
            if self.record_lingers {
                Liveness::PendingRestore
            } else {
                Liveness::Dead
            }
        }
        /// The supervisor's `do_spawn` + `release_slot_after_spawn`.
        fn spawn_tab(&mut self, coord: &mut SimCoord, now: i64, old_tab_alive: bool) {
            let outcome = match self.spawn {
                SpawnBehavior::Refused => SpawnOutcome::Refused,
                SpawnBehavior::Deferred => SpawnOutcome::Deferred,
                SpawnBehavior::Fails => {
                    self.failures += 1;
                    self.next_spawn_at =
                        now + (policy::spawn_backoff_secs(self.failures) as i64) * 1000;
                    SpawnOutcome::Failed {
                        streak: self.failures,
                    }
                }
                SpawnBehavior::Ok | SpawnBehavior::ExitsEarly => {
                    self.tab = Liveness::Live;
                    self.last_spawn_at = Some(now);
                    self.spawns += 1;
                    SpawnOutcome::Spawned
                }
            };
            if releases_after_spawn(outcome, old_tab_alive) {
                self.last_orphan_release = Some(now);
                if let Some(h) = self.held.take() {
                    coord.release(&h.resource_key, self.name);
                    self.releases.push((now, ReleaseReason::TabNotAlive));
                }
            }
        }
    }

    fn key(slot: u32) -> String {
        slot_resource_key("tenant-x", "merge_shepherd", slot)
    }

    /// What one simulated tick did.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct SimTick {
        action: Action,
        walk: WalkVerdict,
        displaced: Displaced,
    }

    /// One supervisor tick over the PURE core, composed in the order the real
    /// supervisor composes it: liveness first; `hold_decision`, then the
    /// heartbeat; `acquire_permitted`, then the walk and its verdict;
    /// `next_displacement`; then `decide` → `gate_action` →
    /// `displacement_action`; then the action is applied to the tab.
    fn sim_tick(
        coord: &mut SimCoord,
        r: &mut SimRunner,
        slots: u32,
        source: DesiredSource,
        now: i64,
    ) -> SimTick {
        // An early-exit tab dies on the tick after its spawn and backs off.
        if r.spawn == SpawnBehavior::ExitsEarly
            && r.tab == Liveness::Live
            && r.last_spawn_at.is_some_and(|t| t < now)
        {
            r.tab = Liveness::Exited;
            r.failures += 1;
            r.next_spawn_at = now + (policy::spawn_backoff_secs(r.failures) as i64) * 1000;
        }

        let grace_elapsed = policy::spawn_grace_elapsed(now, r.last_spawn_at, GRACE_SECS);
        let backoff_elapsed = now >= r.next_spawn_at;
        let o = LeaseTickObs {
            now_ms: now,
            liveness: r.tab,
            proven_alive: r.tab == Liveness::Live && grace_elapsed,
            // The drain gate allows only an open lane (an unknown one defers).
            spawn_able: r.running && r.authz && backoff_elapsed && r.lane == LaneObs::Open,
            spawn_grace_secs: GRACE_SECS,
            source,
            slots,
            lane: r.lane,
            // Probed only on a closed lane, as the supervisor does.
            idle_past_grace: r.lane == LaneObs::Closed
                && r.tab == Liveness::Live
                && r.idle
                && grace_elapsed,
            rule_unread: r.rule_unread,
            exclusion: r.exclusion,
            guard_critical: r.running && r.guard_critical && !r.tab.tab_alive(),
        };

        // -- Clean stop, as the supervisor's first branch. --
        let stop = stop_step(r.running, r.rule_unread, r.held.is_some());
        if stop == StopStep::Release {
            r.last_orphan_release = None;
            if let Some(h) = r.held.take() {
                coord.release(&h.resource_key, r.name);
            }
        }

        // -- Hold. --
        let mut holds = false;
        let mut hand_over = false;
        let mut unslotted = false;
        let mut may_walk = true;
        if let Some(h) = r.held.as_mut() {
            if o.proven_alive {
                h.last_proven_alive_ms = Some(now);
            }
            match hold_decision(h.slot, h.anchor_ms(), &o) {
                HoldDecision::Release(reason) => {
                    coord.release(&h.resource_key, r.name);
                    r.releases.push((now, reason));
                    r.held = None;
                    match reason {
                        ReleaseReason::TabNotAlive | ReleaseReason::GuardCritical => {
                            r.last_orphan_release = Some(now);
                            may_walk = false; // never re-take the slot just given up
                        }
                        ReleaseReason::LaneClosed | ReleaseReason::Excluded => may_walk = false,
                        ReleaseReason::OutOfRange => {}
                    }
                }
                HoldDecision::HandOver => {
                    // As the supervisor: heartbeat until the Retire arm has
                    // closed the tab; a lease already lost walks nothing.
                    if still_held_after_heartbeat(&coord.heartbeat(&h.resource_key, r.name, now)) {
                        holds = true;
                        hand_over = true;
                    } else {
                        r.held = None;
                        unslotted = true;
                    }
                    may_walk = false;
                }
                HoldDecision::Keep => {
                    if still_held_after_heartbeat(&coord.heartbeat(&h.resource_key, r.name, now)) {
                        holds = true;
                        may_walk = false;
                    } else {
                        r.held = None;
                    }
                }
            }
        }

        // -- Acquire walk. --
        let mut walk = WalkVerdict::NotWalked;
        if may_walk && stop == StopStep::GoOn && acquire_permitted(&o, r.last_orphan_release) {
            let mut outcomes = Vec::new();
            for slot in candidate_slots(slots, None) {
                let outcome = coord.acquire(&key(slot), r.name, now);
                let stop = !matches!(outcome, AcquireOutcome::Held { .. });
                outcomes.push((slot, outcome));
                if stop {
                    break;
                }
            }
            walk = walk_verdict(&outcomes);
            unslotted = walk == WalkVerdict::AllHeld;
            if let WalkVerdict::Acquired { slot } = walk {
                r.held = Some(HeldSlot {
                    slot,
                    resource_key: key(slot),
                    acquired_at_ms: now,
                    last_proven_alive_ms: o.proven_alive.then_some(now),
                });
                holds = true;
            }
        }

        // -- Displacement. --
        r.displacement = next_displacement(r.displacement, walk, &o, r.running);
        let displaced = displaced_verdict(r.displacement.as_ref(), now, GRACE_SECS);

        // -- Decide → gate. --
        let input = policy::TickInput {
            enabled: r.running,
            desired_running: r.running,
            tab_alive: r.tab.tab_alive(),
            ever_spawned: true,
            spawn_backoff_elapsed: backoff_elapsed,
            spawn_grace_elapsed: grace_elapsed,
            // Probed on a live tab only.
            idle: r.live_tab() && r.idle,
            context_low: r.live_tab() && r.context_low,
            cadence_elapsed: true,
            cycles_since_relaunch: 1,
            relaunch_every_cycles: 1_000,
        };
        let action = gate_action(policy::decide(&input), holds);
        let action = if !r.authz && matches!(action, Action::Spawn(_) | Action::Relaunch(_)) {
            Action::None // the supervisor's Phase 4c rewrite
        } else {
            action
        };
        // The device drain: nothing starts or continues on a lane that is not
        // known open.
        let action = if r.lane != LaneObs::Open
            && matches!(
                action,
                Action::Spawn(_) | Action::Relaunch(_) | Action::Nudge
            ) {
            Action::None
        } else {
            action
        };
        let action = displacement_action(action, displaced, r.idle && grace_elapsed);
        let action = exclusion_action(
            action,
            at_relaunch_boundary(&input, r.live_tab() && r.idle),
            r.exclusion,
            r.running,
            unslotted,
            r.live_tab() && r.idle && grace_elapsed,
        );
        let action = handover_action(
            action,
            hand_over || (r.running && retire_unslotted_on_closed_lane(&o, unslotted)),
        );

        // -- Act. --
        match action {
            Action::Spawn(_) => r.spawn_tab(coord, now, false),
            // Close, then respawn whether or not the close worked.
            Action::Relaunch(_) => {
                let old_tab_alive = r.close_fails;
                if !old_tab_alive {
                    r.tab = r.closed_tab();
                }
                r.spawn_tab(coord, now, old_tab_alive);
            }
            Action::Nudge => r.nudges += 1,
            Action::Retire if r.close_fails => {} // slot kept; retried next tick
            Action::Retire => {
                r.tab = r.closed_tab();
                r.last_orphan_release = Some(now);
                r.displacement = None;
                r.retires += 1;
                // D5: the slot is released only once the tab is closed.
                if hand_over || r.exclusion == Exclusion::Excluded {
                    if let Some(h) = r.held.take() {
                        coord.release(&h.resource_key, r.name);
                        r.releases.push((
                            now,
                            if hand_over {
                                ReleaseReason::LaneClosed
                            } else {
                                ReleaseReason::Excluded
                            },
                        ));
                    }
                }
            }
            Action::None => {}
        }
        SimTick {
            action,
            walk,
            displaced,
        }
    }

    fn slotted_live_tabs(runners: &[&SimRunner]) -> usize {
        runners
            .iter()
            .filter(|r| r.held.is_some() && r.live_tab())
            .count()
    }

    /// Runners with a live tab that holds a slot, plus runners with a live
    /// tab at all: D5's invariant is that the second never exceeds one while a
    /// single slot is wanted, at every instant of a hand-over.
    fn live_tabs_anywhere(runners: &[&SimRunner]) -> usize {
        runners.iter().filter(|r| r.live_tab()).count()
    }

    // -- Where the slot may live (plan 2026-10-28-merge-shepherd-slot-…, D2-D4) --

    /// The 2026-10 flap: coord's rule poll fails, the locally-disabled
    /// holder falls back to "not running", and used to release the slot while
    /// its tab ran on. An unknown releases nothing.
    #[test]
    fn an_unread_rule_releases_nothing_and_starts_nothing() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        assert!(r0.held.is_some());
        r0.running = false;
        r0.rule_unread = true;
        r0.exclusion = Exclusion::Unknown;
        let nudges = r0.nudges;
        // Far past both the lease TTL and the orphan grace.
        for i in 1..=200 {
            let now = i * TICK_MS;
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::LocalRegistry, now);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
        }
        assert!(r0.held.is_some(), "the slot is held and heartbeaten");
        assert!(r0.releases.is_empty());
        assert_eq!((r0.spawns, r0.nudges), (0, nudges), "and nothing starts");
        assert_eq!(live_tabs_anywhere(&[&r0, &r1]), 1);
        // Coord answers again, and its answer is OFF: now it is released.
        r0.rule_unread = false;
        r0.exclusion = Exclusion::NotExcluded;
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 201 * TICK_MS);
        assert!(r0.held.is_none());
    }

    /// An unread rule on a KNOWN-closed lane: the lane is an answer, so the idle
    /// tab is retired and the slot handed over; a busy one keeps both.
    #[test]
    fn an_unread_rule_still_hands_over_on_a_closed_lane() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        r0.running = false;
        r0.rule_unread = true;
        r0.exclusion = Exclusion::Unknown;
        r0.lane = LaneObs::Closed;
        r0.idle = false;
        sim_tick(
            &mut coord,
            &mut r0,
            1,
            DesiredSource::LocalRegistry,
            TICK_MS,
        );
        assert!(r0.held.is_some() && r0.live_tab());
        r0.idle = true;
        let now = 2 * TICK_MS;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::LocalRegistry, now);
        assert_eq!(t.action, Action::Retire);
        assert!(r0.held.is_none() && !r0.live_tab());
    }

    #[test]
    fn a_read_stop_releases_and_an_unread_one_does_not() {
        for holds in [true, false] {
            assert_eq!(stop_step(false, false, holds), StopStep::Release);
            for unread in [true, false] {
                assert_eq!(stop_step(true, unread, holds), StopStep::GoOn);
            }
        }
        assert_eq!(stop_step(false, true, true), StopStep::GoOn);
        assert_eq!(stop_step(false, true, false), StopStep::Nothing);
    }

    /// An unread rule is an unknown exclusion, and an unknown exclusion is not
    /// permission to take a slot for a tab that would have to be spawned.
    #[test]
    fn an_unknown_exclusion_keeps_a_hold_and_an_adoption_but_takes_no_slot_to_spawn() {
        let o = |l| LeaseTickObs {
            exclusion: Exclusion::Unknown,
            ..obs(0, l)
        };
        assert!(!acquire_permitted(&o(Liveness::Dead), None));
        assert!(acquire_permitted(&o(Liveness::Live), None));
        for l in [Liveness::Live, Liveness::PendingRestore, Liveness::Dead] {
            assert_eq!(hold_decision(0, 0, &o(l)), HoldDecision::Keep, "{l:?}");
        }
    }

    #[test]
    fn an_excluded_device_claims_only_to_keep_a_live_tab() {
        for l in [
            Liveness::Live,
            Liveness::PendingRestore,
            Liveness::Dead,
            Liveness::Exited,
        ] {
            for lane in [LaneObs::Open, LaneObs::Closed, LaneObs::Unknown] {
                let o = LeaseTickObs {
                    exclusion: Exclusion::Excluded,
                    lane,
                    ..obs(0, l)
                };
                assert_eq!(
                    acquire_permitted(&o, None),
                    l == Liveness::Live,
                    "{l:?} {lane:?}"
                );
            }
        }
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Dead, SpawnBehavior::Ok);
        r0.exclusion = Exclusion::Excluded;
        for i in 0..100 {
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, i * TICK_MS);
        }
        assert!(r0.held.is_none() && r0.spawns == 0);
    }

    /// A holder that becomes excluded keeps its slot and its nudges, hands over
    /// at its relaunch boundary, and the peer fills the slot with no overlap.
    #[test]
    fn an_excluded_holder_hands_over_at_its_relaunch_boundary() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        r0.exclusion = Exclusion::Excluded;
        for i in 1..=100 {
            let now = i * TICK_MS;
            let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert_eq!(t.action, Action::Nudge, "idle alone is not the boundary");
            assert!(r0.held.is_some() && r1.spawns == 0);
        }
        r0.context_low = true;
        let now = 101 * TICK_MS;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert_eq!(t.action, Action::Retire);
        assert_eq!(r0.releases, vec![(now, ReleaseReason::Excluded)]);
        sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
        assert_eq!((r1.spawns, r0.spawns), (1, 0));
        for i in 102..200 {
            let now = i * TICK_MS;
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert_eq!(live_tabs_anywhere(&[&r0, &r1]), 1);
        }
        assert!(r0.held.is_none() && r0.spawns == 0, "and never comes back");
    }

    /// A close that fails keeps the slot, so no peer spawns beside the tab.
    #[test]
    fn an_excluded_holder_whose_close_fails_keeps_the_slot() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        r0.exclusion = Exclusion::Excluded;
        r0.context_low = true;
        r0.close_fails = true;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, TICK_MS);
        assert_eq!(t.action, Action::Retire);
        assert!(r0.held.is_some() && r0.live_tab());
        r0.close_fails = false;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 2 * TICK_MS);
        assert_eq!(t.action, Action::Retire, "retried");
        assert!(r0.held.is_none() && !r0.live_tab());
    }

    /// A busy excluded holder whose held-slot memo is gone — its runner
    /// restarted, or its lease lapsed in a coord outage — renews its slot. If it
    /// could not, the peer would spawn a second shepherd one TTL later.
    #[test]
    fn a_busy_excluded_holder_without_its_memo_renews_its_own_slot() {
        for outage in [false, true] {
            let mut coord = SimCoord::new();
            coord.owners.insert(key(0), ("r0".into(), TTL_MS));
            let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
            r0.exclusion = Exclusion::Excluded;
            r0.idle = false;
            let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);
            let mut now = 0;
            if outage {
                r0 = r0.holding(0, 0);
                coord.outage = true;
                while now <= 2 * TTL_MS {
                    sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
                    sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
                    now += TICK_MS;
                }
                coord.outage = false;
            }
            let end = now + 3 * TTL_MS;
            while now < end {
                sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
                sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
                assert!(r0.held.is_some(), "outage={outage} t={now}");
                assert_eq!(live_tabs_anywhere(&[&r0, &r1]), 1);
                now += TICK_MS;
            }
            // Its boundary still hands over, and the peer takes the slot.
            r0.idle = true;
            r0.context_low = true;
            let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            assert_eq!(t.action, Action::Retire);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert_eq!((r0.live_tab(), r1.spawns), (false, 1));
        }
    }

    /// A relaunch closes the tab and its spawn is refused. The slot goes to a
    /// peer, and the closed tab's lingering record never takes it back.
    #[test]
    fn a_refused_relaunch_releases_and_its_lingering_record_takes_nothing_back() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Refused);
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        r0.context_low = true;
        r0.record_lingers = true;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, TICK_MS);
        assert!(matches!(t.action, Action::Relaunch(_)));
        assert!(r0.held.is_none());
        // Nobody else wants the slot, and the record outlives the cooldown.
        for i in 2..=(TTL_MS / TICK_MS + 20) {
            let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, i * TICK_MS);
            assert_eq!(t.walk, WalkVerdict::NotWalked, "i={i}");
        }
        // The same relaunch with a failed close releases nothing.
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Refused);
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        r0.context_low = true;
        r0.close_fails = true;
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, TICK_MS);
        assert!(r0.held.is_some() && r0.live_tab());
    }

    /// An excluded device retires its tab, then the next rules poll fails: the
    /// lingering record of the tab it closed must not re-adopt the slot.
    #[test]
    fn an_unread_rule_after_an_excluded_hand_over_takes_nothing_back() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        r0.exclusion = Exclusion::Excluded;
        r0.context_low = true;
        r0.record_lingers = true;
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, TICK_MS);
        assert!(r0.held.is_none());
        r0.exclusion = Exclusion::Unknown;
        r0.rule_unread = true;
        for i in 2..60 {
            sim_tick(
                &mut coord,
                &mut r0,
                1,
                DesiredSource::LocalRegistry,
                i * TICK_MS,
            );
            assert!(r0.held.is_none() && r0.spawns == 0, "i={i}");
        }
    }

    /// A holder whose respawns keep failing gives the slot up at the third
    /// failure, well before the orphan grace, and a peer fills it.
    #[test]
    fn a_holder_whose_spawns_keep_failing_releases_before_the_grace() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Dead, SpawnBehavior::Fails).holding(0, 0);
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);
        let mut now = 0;
        while r0.releases.is_empty() && now < orphan_grace_ms(GRACE_SECS) {
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            now += TICK_MS;
        }
        assert_eq!(r0.failures, MAX_HOLDER_SPAWN_FAILURES);
        assert_eq!(r0.releases.len(), 1);
        assert!(r1.live_tab() && r1.held.is_some());
    }

    /// An excluded device's live tab whose slot a peer holds is retired once its
    /// turn is over, without the displacement window. A coord that does not
    /// answer is not evidence and retires nothing.
    #[test]
    fn an_excluded_unslotted_tab_is_retired_at_idle_never_mid_run() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
        coord.owners.insert(key(0), ("peer".into(), 10 * TTL_MS));
        r0.exclusion = Exclusion::Excluded;
        r0.idle = false;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        assert_eq!(t.action, Action::None);
        r0.idle = true;
        coord.outage = true;
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        assert!(r0.live_tab());
        coord.outage = false;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, TICK_MS);
        assert_eq!(t.action, Action::Retire);
        // A stopped agent's tab is left alone.
        assert_eq!(
            exclusion_action(Action::None, true, Exclusion::Excluded, false, true, true),
            Action::None
        );
    }

    /// A tab parked on a dialog is quiescent but never nudge-safe idle. It is
    /// still at its boundary, so an excluded device's slot is not pinned there.
    #[test]
    fn a_tab_parked_on_a_dialog_reaches_its_relaunch_boundary() {
        let input = |idle, context_low, grace| policy::TickInput {
            enabled: true,
            desired_running: true,
            tab_alive: true,
            ever_spawned: true,
            spawn_backoff_elapsed: true,
            spawn_grace_elapsed: grace,
            idle,
            context_low,
            cadence_elapsed: true,
            cycles_since_relaunch: 1,
            relaunch_every_cycles: 1_000,
        };
        let parked = |low, grace| input(false, low, grace);
        for low in [true, false] {
            assert_eq!(policy::decide(&parked(low, true)), Action::None);
            assert!(at_relaunch_boundary(&parked(low, true), true));
            assert!(!at_relaunch_boundary(&parked(low, true), false), "mid-turn");
            assert!(!at_relaunch_boundary(&parked(low, false), true), "booting");
        }
        // A tab that can be nudged waits for its budget.
        assert!(at_relaunch_boundary(&input(true, true, true), true));
        assert!(
            !at_relaunch_boundary(&input(true, false, true), true),
            "mid-budget"
        );
    }

    #[test]
    fn a_critical_runner_never_claims_and_a_peer_takes_the_slot() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Dead, SpawnBehavior::Ok);
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);
        r0.guard_critical = true;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        assert_eq!(t.walk, WalkVerdict::NotWalked);
        sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, 0);
        assert_eq!((r0.spawns, r1.spawns), (0, 1));
        // The load clearing is enough to claim again.
        let mut alone = SimCoord::new();
        r0.guard_critical = false;
        sim_tick(&mut alone, &mut r0, 1, DesiredSource::Coord, TICK_MS);
        assert_eq!(r0.spawns, 1);
    }

    #[test]
    fn a_critical_holder_releases_only_with_no_live_tab() {
        let o = |l| LeaseTickObs {
            guard_critical: true,
            ..obs(0, l)
        };
        for l in [Liveness::Dead, Liveness::Exited] {
            assert_eq!(
                hold_decision(0, 0, &o(l)),
                HoldDecision::Release(ReleaseReason::GuardCritical)
            );
        }
        for l in [Liveness::Live, Liveness::PendingRestore] {
            assert_eq!(hold_decision(0, 0, &o(l)), HoldDecision::Keep);
        }
    }

    #[test]
    fn a_refused_holder_with_no_live_tab_releases() {
        use SpawnOutcome::{Deferred, Failed, Refused, Spawned};
        assert!(releases_after_spawn(Refused, false));
        assert!(!releases_after_spawn(Refused, true), "its tab still runs");
        let n = MAX_HOLDER_SPAWN_FAILURES;
        assert!(!releases_after_spawn(Failed { streak: n - 1 }, false));
        assert!(releases_after_spawn(Failed { streak: n }, false));
        assert!(!releases_after_spawn(Failed { streak: n }, true));
        for o in [Spawned, Deferred] {
            assert!(!releases_after_spawn(o, false), "{o:?}");
        }
    }

    /// D5: the holder's device is drained mid-run. Its busy tab keeps the
    /// slot; at its first idle tick it retires and releases; the open device
    /// takes the slot within a tick; never two live shepherds; the drained
    /// device never takes it back.
    #[test]
    fn a_closed_lane_holder_hands_the_slot_to_the_open_device() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        r0.lane = LaneObs::Closed;
        r0.idle = false; // mid-run when the drain lands
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);

        let mut now = 0;
        for _ in 0..10 {
            let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert_eq!(t0.action, Action::None, "never mid-run, never a nudge");
            assert!(r0.held.is_some() && r0.live_tab());
            assert_eq!(r1.spawns, 0);
            assert!(live_tabs_anywhere(&[&r0, &r1]) <= 1);
            now += TICK_MS;
        }

        // First idle tick: retire, then release; no respawn on r0.
        r0.idle = true;
        let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert_eq!(t0.action, Action::Retire);
        assert!(r0.held.is_none() && !r0.live_tab());
        assert_eq!(r0.releases, vec![(now, ReleaseReason::LaneClosed)]);

        // r0's closed tab may read PendingRestore while its record closes.
        // Ticked FIRST, with slot 0 free, it must not re-take what it just
        // handed over.
        r0.tab = Liveness::PendingRestore;
        let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert_eq!(t0.walk, WalkVerdict::NotWalked);
        assert_eq!(coord.live_owner(&key(0), now), None);
        // Nor when the lane reopens, or can no longer be read, meanwhile.
        for lane in [LaneObs::Unknown, LaneObs::Open] {
            r0.lane = lane;
            let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            assert_eq!(t0.walk, WalkVerdict::NotWalked, "{lane:?}");
        }
        r0.lane = LaneObs::Closed;

        let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
        assert_eq!(t1.walk, WalkVerdict::Acquired { slot: 0 });
        assert_eq!(r1.spawns, 1);
        assert_eq!(live_tabs_anywhere(&[&r0, &r1]), 1);

        // With a second slot free the whole time, r0 still takes none — nor
        // spawns — for as long as its lane is shut.
        for i in 0..200 {
            now += TICK_MS;
            if i == 2 {
                r0.tab = Liveness::Dead;
            }
            let t0 = sim_tick(&mut coord, &mut r0, 2, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r1, 2, DesiredSource::Coord, now);
            assert_eq!(t0.walk, WalkVerdict::NotWalked, "t={now}");
            assert!(r0.held.is_none(), "t={now}");
            assert_eq!(coord.live_owner(&key(1), now), None, "t={now}");
            assert_eq!(r0.spawns, 0, "t={now}");
            assert!(r1.held.is_some(), "the slot ends on the open device");
            assert_eq!(slotted_live_tabs(&[&r0, &r1]), 1);
        }
    }

    /// Round-2 A3: a runner restarted on a closed lane (its held-slot memo is
    /// in memory only) re-walks for its busy restored tab and RENEWS its own
    /// slot, so the TTL never lapses into a second Shepherd on the open
    /// device; at the first idle tick it hands over as usual.
    #[test]
    fn a_restarted_busy_holder_on_a_closed_lane_renews_its_own_slot() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok); // no memo
        r0.lane = LaneObs::Closed;
        r0.idle = false;
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);

        let mut now = 0;
        let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert_eq!(t0.walk, WalkVerdict::Acquired { slot: 0 }, "renewed");
        assert_eq!(t0.action, Action::None);
        // Several TTLs of a busy tab: r1 never gets in, never two Shepherds.
        while now < 3 * TTL_MS {
            now += TICK_MS;
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert!(r0.held.is_some() && r0.live_tab(), "t={now}");
            assert_eq!(t1.walk, WalkVerdict::AllHeld, "t={now}");
            assert_eq!(live_tabs_anywhere(&[&r0, &r1]), 1);
        }
        now += TICK_MS;
        r0.idle = true;
        assert_eq!(
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now).action,
            Action::Retire
        );
        let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
        assert_eq!(t1.walk, WalkVerdict::Acquired { slot: 0 });
        assert_eq!(live_tabs_anywhere(&[&r0, &r1]), 1);
    }

    /// D5: a failed close keeps the slot (heartbeated) and the hand-over is
    /// retried at the next idle tick; the open device is never let in while
    /// the old tab still runs.
    #[test]
    fn a_failed_hand_over_close_keeps_the_slot_and_retries() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        r0.lane = LaneObs::Closed;
        r0.close_fails = true;
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);

        let mut now = 0;
        // Several lease TTLs of failed closes: the heartbeat keeps the slot.
        while now < 3 * TTL_MS {
            let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert_eq!(t0.action, Action::Retire);
            assert!(r0.held.is_some() && r0.live_tab(), "t={now}");
            assert_eq!(t1.walk, WalkVerdict::AllHeld, "t={now}");
            assert_eq!(r1.spawns, 0);
            now += TICK_MS;
        }
        r0.close_fails = false;
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert!(r0.held.is_none() && !r0.live_tab());
        let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
        assert_eq!(t1.walk, WalkVerdict::Acquired { slot: 0 });
        assert_eq!(live_tabs_anywhere(&[&r0, &r1]), 1);
    }

    /// D5: the lease is lost on the hand-over tick (a peer took it). The
    /// closed-lane runner walks nothing — it never re-adopts a free slot — and
    /// still retires its now-unslotted idle tab, releasing nothing it does not
    /// own.
    #[test]
    fn a_lease_lost_at_hand_over_walks_nothing_and_retires_the_unslotted_tab() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("peer".into(), 10 * TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        r0.lane = LaneObs::Closed;

        let t0 = sim_tick(&mut coord, &mut r0, 2, DesiredSource::Coord, 0);
        assert_eq!(
            t0.walk,
            WalkVerdict::NotWalked,
            "slot 1 is free, and untouched"
        );
        assert!(r0.held.is_none());
        assert_eq!(t0.action, Action::Retire);
        assert!(!r0.live_tab());
        assert!(r0.releases.is_empty());
        assert_eq!(coord.live_owner(&key(0), 0), Some("peer"));
        assert_eq!(coord.live_owner(&key(1), 0), None);
    }

    /// S1: the holder's tab died and every respawn is deferred. It keeps the slot
    /// through the grace, releases it at the grace, a peer fills it within a
    /// tick, and the releaser does not take it back.
    #[test]
    fn a_dead_tab_holder_releases_and_a_peer_fills_the_slot() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Dead, SpawnBehavior::Deferred).holding(0, 0);
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);
        let grace = orphan_grace_ms(GRACE_SECS);

        let mut now = 0;
        while now < grace {
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert!(r0.held.is_some(), "kept inside the grace (t={now})");
            assert_eq!(t1.walk, WalkVerdict::AllHeld);
            assert_eq!(r1.spawns, 0, "no spawn without the slot");
            now += TICK_MS;
        }
        // The tick at the grace: R0 releases, R1 acquires and spawns.
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert_eq!(r0.releases, vec![(grace, ReleaseReason::TabNotAlive)]);
        let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
        assert_eq!(t1.walk, WalkVerdict::Acquired { slot: 0 });
        assert_eq!(r1.spawns, 1);

        // R0 never takes it back — not in its cooldown, not after it.
        for _ in 0..200 {
            now += TICK_MS;
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert!(r0.held.is_none());
            assert_eq!(slotted_live_tabs(&[&r0, &r1]), 1);
        }
    }

    /// The cooldown, on its own: a releaser whose spawns are refused WITHOUT a
    /// backoff (resource guard, unread trust dial) stays out of the race for
    /// one TTL instead of re-taking the slot on the next tick.
    #[test]
    fn a_releaser_stays_out_of_the_race_for_one_ttl() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Dead, SpawnBehavior::Deferred).holding(0, 0);
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        // No backoff: a refusal that retries every tick.
        let grace = orphan_grace_ms(GRACE_SECS);
        let mut now = grace;
        r0.next_spawn_at = 0;
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert!(r0.held.is_none(), "released at the grace");
        while now < grace + TTL_MS {
            r0.next_spawn_at = 0; // spawn_able stays true
            let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            assert_eq!(t.walk, WalkVerdict::NotWalked, "cooldown (t={now})");
            now += TICK_MS;
        }
        r0.next_spawn_at = 0;
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert_eq!(t.walk, WalkVerdict::Acquired { slot: 0 }, "after one TTL");
    }

    /// S8: a long-lived tab dies and is respawned on the same tick. The slot
    /// is never vacated across two graces.
    #[test]
    fn a_normal_death_respawn_keeps_the_slot() {
        let mut coord = SimCoord::new();
        let hours = 6 * 3_600 * 1000;
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        r0.last_spawn_at = Some(-hours);
        let grace = orphan_grace_ms(GRACE_SECS);
        let mut now = 0;
        while now < 2 * grace {
            if now == 60_000 {
                r0.tab = Liveness::Dead; // the routine death
            }
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            assert!(r0.held.is_some(), "t={now}");
            assert!(r0.releases.is_empty());
            now += TICK_MS;
        }
        assert_eq!(r0.spawns, 1, "one DeathRespawn");
        assert!(r0.live_tab());
    }

    /// S9: every respawn reads live for one tick and exits, with the backoff
    /// escalating. The release lands at last PROOF of life + grace — not when
    /// the backoff alone has outgrown the grace.
    #[test]
    fn an_early_exit_loop_releases_on_the_proven_alive_clock() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        // Proven alive at t=0 (an adopted tab: no spawn recorded), dies at t=5s.
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::ExitsEarly).holding(0, 0);
        let grace = orphan_grace_ms(GRACE_SECS);
        let mut now = 0;
        while r0.releases.is_empty() && now < 10 * grace {
            if now == TICK_MS {
                r0.tab = Liveness::Dead;
            }
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            now += TICK_MS;
        }
        assert!(r0.spawns >= 3, "it kept trying: {} spawns", r0.spawns);
        let (at, reason) = r0.releases[0];
        assert_eq!(reason, ReleaseReason::TabNotAlive);
        assert!(
            (grace..grace + 2 * TICK_MS).contains(&at),
            "released at {at}, expected last proof (0) + grace ({grace})"
        );
    }

    /// S10: an authz-refused runner with a live tab keeps its slot forever.
    #[test]
    fn a_refused_runner_with_a_live_tab_keeps_its_slot_forever() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        r0.authz = false;
        let grace = orphan_grace_ms(GRACE_SECS);
        let mut now = 0;
        while now < 10 * grace {
            let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            assert!(r0.held.is_some() && r0.releases.is_empty(), "t={now}");
            assert_eq!(t.action, Action::Nudge, "nudging is not spawning");
            now += TICK_MS;
        }
        assert!(r0.nudges > 0 && r0.spawns == 0);
    }

    /// S3 (release side): a coord outage of ten TTLs never releases a hold and
    /// never lets anybody spawn.
    #[test]
    fn a_coord_outage_never_releases_and_nobody_spawns() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        let mut r1 = SimRunner::new("r1", Liveness::Live, SpawnBehavior::Ok);
        let mut r2 = SimRunner::new("r2", Liveness::Dead, SpawnBehavior::Ok);
        coord.outage = true;
        let mut now = 0;
        while now < 10 * TTL_MS {
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            let t2 = sim_tick(&mut coord, &mut r2, 1, DesiredSource::Coord, now);
            assert!(r0.held.is_some(), "a heartbeat Unavailable keeps the hold");
            assert_eq!(t1.walk, WalkVerdict::Unavailable);
            assert_eq!(t2.walk, WalkVerdict::Unavailable);
            now += TICK_MS;
        }
        assert_eq!(r0.spawns + r1.spawns + r2.spawns, 0);
        assert!(r0.releases.is_empty());
    }

    /// S11 (release side): coord lowers the count 2 → 1. The holder of slot 1
    /// releases it (`OutOfRange`) and re-walks the lower slots, which are held.
    #[test]
    fn lowering_the_count_releases_the_out_of_range_slot() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        coord.owners.insert(key(1), ("r1".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        let mut r1 = SimRunner::new("r1", Liveness::Live, SpawnBehavior::Ok).holding(1, 0);
        sim_tick(&mut coord, &mut r0, 2, DesiredSource::Coord, 0);
        sim_tick(&mut coord, &mut r1, 2, DesiredSource::Coord, 0);
        assert!(r1.held.is_some());

        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, TICK_MS);
        let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, TICK_MS);
        assert_eq!(r1.releases, vec![(TICK_MS, ReleaseReason::OutOfRange)]);
        assert_eq!(t1.walk, WalkVerdict::AllHeld, "falls through to the walk");
        assert!(coord.live_owner(&key(1), TICK_MS).is_none(), "slot 1 freed");
        assert_eq!(r0.held.as_ref().map(|h| h.slot), Some(0));

        // A local-registry fallback (a failed desired-state read) never does.
        let mut r2 = SimRunner::new("r2", Liveness::Live, SpawnBehavior::Ok).holding(1, 0);
        coord
            .owners
            .insert(key(1), ("r2".into(), 2 * TICK_MS + TTL_MS));
        sim_tick(
            &mut coord,
            &mut r2,
            1,
            DesiredSource::LocalRegistry,
            2 * TICK_MS,
        );
        assert!(r2.releases.is_empty() && r2.held.is_some());
    }

    // -- Displacement (pathology B) ------------------------------------------

    const ALL_ACTIONS: [Action; 7] = [
        Action::None,
        Action::Spawn(SpawnReason::FirstSpawn),
        Action::Spawn(SpawnReason::DeathRespawn),
        Action::Nudge,
        Action::Relaunch(RelaunchReason::ContextLow),
        Action::Relaunch(RelaunchReason::CycleBudget),
        Action::Retire,
    ];

    fn window() -> i64 {
        displacement_confirm_ms(GRACE_SECS)
    }

    // A constant floor, so it is checked where constants are: a violation
    // fails compilation of the test target (`cargo check --all-targets`,
    // `clippy --all-targets`, `cargo test`), not a test run.
    const _: () = assert!(DISPLACED_MIN_HELD_TICKS >= 6);

    #[test]
    fn the_confirmation_window_outlasts_two_ttls_and_a_dead_tab_holders_grace() {
        assert_eq!(window(), 420_000);
        assert!(window() >= 2 * TTL_MS);
        assert!(window() >= orphan_grace_ms(GRACE_SECS) + TTL_MS);
    }

    #[test]
    fn displacement_starts_only_on_all_held_with_a_live_tab_under_a_coord_count() {
        let o = obs(7_000, Liveness::Live);
        let prev = Some(Displacement {
            since_ms: 0,
            held_ticks: 3,
        });
        assert_eq!(
            next_displacement(None, WalkVerdict::AllHeld, &o, true),
            Some(Displacement {
                since_ms: 7_000,
                held_ticks: 1
            })
        );
        assert_eq!(
            next_displacement(prev, WalkVerdict::AllHeld, &o, true),
            Some(Displacement {
                since_ms: 0,
                held_ticks: 4
            })
        );
        // Each axis perturbed alone resets the memo.
        for walk in [
            WalkVerdict::Acquired { slot: 0 },
            WalkVerdict::Unavailable,
            WalkVerdict::NotWalked,
        ] {
            assert_eq!(next_displacement(prev, walk, &o, true), None, "{walk:?}");
        }
        for l in [Liveness::PendingRestore, Liveness::Dead, Liveness::Exited] {
            let o = obs(7_000, l);
            assert_eq!(
                next_displacement(prev, WalkVerdict::AllHeld, &o, true),
                None,
                "{l:?}"
            );
        }
        let local = LeaseTickObs {
            source: DesiredSource::LocalRegistry,
            ..o
        };
        assert_eq!(
            next_displacement(prev, WalkVerdict::AllHeld, &local, true),
            None
        );
        assert_eq!(
            next_displacement(prev, WalkVerdict::AllHeld, &o, false),
            None
        );
    }

    #[test]
    fn an_unavailable_tick_resets_a_displacement_in_progress() {
        let almost = Some(Displacement {
            since_ms: 0,
            held_ticks: DISPLACED_MIN_HELD_TICKS - 1,
        });
        let now = window() - 1;
        let o = obs(now, Liveness::Live);
        let d = next_displacement(almost, WalkVerdict::Unavailable, &o, true);
        assert_eq!(d, None);
        let o = obs(now + TICK_MS, Liveness::Live);
        assert_eq!(
            next_displacement(d, WalkVerdict::AllHeld, &o, true),
            Some(Displacement {
                since_ms: now + TICK_MS,
                held_ticks: 1
            }),
            "the window restarts from zero"
        );
    }

    #[test]
    fn confirmation_needs_both_the_window_and_k_ticks() {
        let w = window();
        let d = |held_ticks| Displacement {
            since_ms: 0,
            held_ticks,
        };
        let k = DISPLACED_MIN_HELD_TICKS;
        assert_eq!(
            displaced_verdict(None, w, GRACE_SECS),
            Displaced::NotDisplaced
        );
        assert_eq!(
            displaced_verdict(Some(&d(k - 1)), w, GRACE_SECS),
            Displaced::Suspected,
            "window elapsed, too few ticks"
        );
        assert_eq!(
            displaced_verdict(Some(&d(k)), w - 1, GRACE_SECS),
            Displaced::Suspected,
            "enough ticks, inside the window"
        );
        assert_eq!(
            displaced_verdict(Some(&d(k)), w, GRACE_SECS),
            Displaced::Confirmed
        );
        // A clock that runs backwards never confirms.
        let future = Displacement {
            since_ms: 10 * w,
            held_ticks: 1_000,
        };
        assert_eq!(
            displaced_verdict(Some(&future), 0, GRACE_SECS),
            Displaced::Suspected
        );
    }

    #[test]
    fn displacement_action_rewrites() {
        for a in ALL_ACTIONS {
            assert_eq!(displacement_action(a, Displaced::NotDisplaced, true), a);
            assert_eq!(displacement_action(a, Displaced::NotDisplaced, false), a);
            let suspected = displacement_action(a, Displaced::Suspected, true);
            if a == Action::Nudge {
                assert_eq!(suspected, Action::None, "no new cycle on an unslotted tab");
            } else {
                assert_eq!(suspected, a);
            }
            assert_eq!(
                displacement_action(a, Displaced::Confirmed, true),
                Action::Retire
            );
            assert_eq!(
                displacement_action(a, Displaced::Confirmed, false),
                Action::None,
                "never mid-turn"
            );
        }
    }

    // -- Displacement fleet simulations ---------------------------------------

    fn live_tabs(runners: &[&SimRunner]) -> usize {
        runners.iter().filter(|r| r.live_tab()).count()
    }

    /// S2: an unslotted live tab stops being nudged on its first authoritative
    /// `held` walk, and is retired at the first quiescent tick once the window
    /// and the tick count are both met. A busy stretch of N ticks across the
    /// confirmation point delays the retire by exactly N ticks.
    #[test]
    fn an_unslotted_live_tab_retires_after_k_held_ticks_over_the_window() {
        fn run(busy_ticks: i64) -> (i64, SimRunner, SimRunner) {
            let mut coord = SimCoord::new();
            coord.owners.insert(key(0), ("r0".into(), TTL_MS));
            let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
            let mut r1 = SimRunner::new("r1", Liveness::Live, SpawnBehavior::Ok);
            let mut now = 0;
            loop {
                r1.idle = !(window()..window() + busy_ticks * TICK_MS).contains(&now);
                let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
                let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
                assert_eq!(
                    t0.action,
                    Action::Nudge,
                    "the slotted shepherd is untouched"
                );
                if now == 0 {
                    assert_eq!(t1.displaced, Displaced::Suspected, "from the first tick");
                }
                if t1.action == Action::Retire {
                    return (now, r0, r1);
                }
                assert_eq!(t1.action, Action::None, "never nudged while displaced");
                now += TICK_MS;
                assert!(now < 10 * window(), "never retired");
            }
        }
        let (at, r0, r1) = run(0);
        assert_eq!(at, window(), "retired at the first tick past the window");
        assert_eq!(r1.nudges, 0);
        assert_eq!(live_tabs(&[&r0, &r1]), 1);
        assert!(r0.live_tab() && r0.held.is_some());
        let (busy_at, _, _) = run(4);
        assert_eq!(
            busy_at,
            at + 4 * TICK_MS,
            "a busy tab is never closed mid-turn"
        );
    }

    /// S3: a coord outage never builds toward a retire, and restarts the
    /// confirmation window from zero when it ends.
    #[test]
    fn a_coord_outage_never_releases_and_never_retires() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        let mut r1 = SimRunner::new("r1", Liveness::Live, SpawnBehavior::Ok);
        let mut r2 = SimRunner::new("r2", Liveness::Dead, SpawnBehavior::Ok);
        let mut tick = |coord: &mut SimCoord, now| {
            sim_tick(coord, &mut r0, 1, DesiredSource::Coord, now);
            let t1 = sim_tick(coord, &mut r1, 1, DesiredSource::Coord, now);
            sim_tick(coord, &mut r2, 1, DesiredSource::Coord, now);
            t1
        };
        // A displacement builds to one tick short of confirmation…
        let mut now = 0;
        while now < window() - TICK_MS {
            assert_eq!(tick(&mut coord, now).displaced, Displaced::Suspected);
            now += TICK_MS;
        }
        // …then coord goes dark for ten TTLs.
        coord.outage = true;
        let outage_end = now + 10 * TTL_MS;
        while now < outage_end {
            let t1 = tick(&mut coord, now);
            assert_eq!(t1.displaced, Displaced::NotDisplaced, "status quo");
            assert_eq!(t1.action, Action::Nudge, "nudges pass during an outage");
            now += TICK_MS;
        }
        coord.outage = false;
        // The window restarts from zero at the first authoritative tick.
        let restart = now;
        loop {
            let t1 = tick(&mut coord, now);
            if t1.action == Action::Retire {
                break;
            }
            assert_eq!(t1.displaced, Displaced::Suspected, "t={now}");
            now += TICK_MS;
        }
        assert_eq!(now, restart + window());
        assert!(r0.held.is_some() && r0.releases.is_empty());
        assert_eq!(r0.spawns + r1.spawns + r2.spawns, 0, "nobody spawned");
    }

    /// S4: a runner restarted within the TTL renews its own slot and adopts
    /// its restored tab: no displacement, no retire, no spawn.
    #[test]
    fn a_restart_within_the_ttl_keeps_the_slot_and_the_tab() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        assert_eq!(t.walk, WalkVerdict::Acquired { slot: 0 });
        // Restart: the memos are gone; boot settle (45 s) + 30 s of restore.
        r0.held = None;
        r0.displacement = None;
        let back = 45_000 + 30_000;
        let mut now = TICK_MS;
        while now < back {
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            now += TICK_MS;
        }
        let t = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert_eq!(t.walk, WalkVerdict::Acquired { slot: 0 }, "renewed");
        for _ in 0..200 {
            now += TICK_MS;
            let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert_eq!(t0.displaced, Displaced::NotDisplaced);
            assert_ne!(t0.action, Action::Retire);
        }
        assert_eq!(r0.spawns + r1.spawns, 0, "the restored tab was adopted");
        assert_eq!(r0.retires, 0);
    }

    /// S5: a runner dark for longer than the TTL loses its slot to a peer that
    /// spawns; when it returns with its restored tab, that tab is retired
    /// after the window. Never more than two live tabs, and exactly one at
    /// the end.
    #[test]
    fn a_restart_beyond_the_ttl_ends_with_exactly_one_shepherd() {
        let mut coord = SimCoord::new();
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok);
        let mut r1 = SimRunner::new("r1", Liveness::Dead, SpawnBehavior::Ok);
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, 0);
        sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, 0);
        r0.held = None;
        r0.displacement = None;
        let back = TTL_MS + 30_000;
        let mut now = TICK_MS;
        let mut returned_at = None;
        let mut retired_at = None;
        while now < back + 3 * window() {
            if now >= back {
                let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
                returned_at.get_or_insert(now);
                if t0.action == Action::Retire {
                    retired_at = Some(now);
                }
            }
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert!(live_tabs(&[&r0, &r1]) <= 2, "t={now}");
            now += TICK_MS;
        }
        assert_eq!(r1.spawns, 1, "the peer filled the lapsed slot");
        assert_eq!(retired_at, Some(returned_at.unwrap() + window()));
        assert_eq!(live_tabs(&[&r0, &r1]), 1);
        assert_eq!(slotted_live_tabs(&[&r0, &r1]), 1);
        assert_eq!(
            coord.owners.values().filter(|(_, exp)| *exp > now).count(),
            1,
            "exactly one slot held"
        );
    }

    /// S6: the 2026-11-05 fleet — three live tabs, count 1, one slotted.
    #[test]
    fn the_2026_11_05_fleet_converges_to_one() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        let mut r1 = SimRunner::new("r1", Liveness::Live, SpawnBehavior::Ok);
        let mut r2 = SimRunner::new("r2", Liveness::Live, SpawnBehavior::Ok);
        let mut now = 0;
        while now <= 2 * window() {
            let t0 = sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            assert_eq!(
                t0.action,
                Action::Nudge,
                "the slotted shepherd is untouched"
            );
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r2, 1, DesiredSource::Coord, now);
            now += TICK_MS;
        }
        assert_eq!((r1.retires, r2.retires), (1, 1));
        assert_eq!(live_tabs(&[&r0, &r1, &r2]), 1);
        assert!(r0.live_tab() && r0.held.is_some() && r0.retires == 0);
        assert_eq!(r0.spawns + r1.spawns + r2.spawns, 0);
    }

    /// S7: the 2026-11-03 fleet — the holder's tab is dead and its spawns
    /// are deferred; a peer runs a live unslotted tab. The peer is held quiet until the
    /// holder's grace passes, then ADOPTS the freed slot with its existing tab:
    /// no new spawn, no retire, nudges resume.
    #[test]
    fn the_2026_11_03_fleet_converges_without_a_new_spawn() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Dead, SpawnBehavior::Deferred).holding(0, 0);
        let mut r1 = SimRunner::new("r1", Liveness::Live, SpawnBehavior::Ok);
        let grace = orphan_grace_ms(GRACE_SECS);
        let mut now = 0;
        while now < grace {
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            assert_eq!(t1.displaced, Displaced::Suspected, "t={now}");
            assert_eq!(t1.action, Action::None, "no nudges while displaced");
            now += TICK_MS;
        }
        sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
        assert_eq!(r0.releases, vec![(grace, ReleaseReason::TabNotAlive)]);
        let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
        assert_eq!(t1.walk, WalkVerdict::Acquired { slot: 0 }, "adopted");
        assert_eq!(t1.displaced, Displaced::NotDisplaced);
        assert_eq!(t1.action, Action::Nudge, "nudges resume");
        for _ in 0..200 {
            now += TICK_MS;
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
        }
        assert_eq!(r1.spawns + r1.retires, 0, "kept its existing tab");
        assert_eq!(slotted_live_tabs(&[&r0, &r1]), 1);
        assert!(r1.held.is_some() && r0.held.is_none());
    }

    /// S11: coord lowers the count 2 → 1. The holder of slot 1 releases it,
    /// finds slot 0 held, and its tab is retired after the window.
    #[test]
    fn lowering_the_count_converges() {
        let mut coord = SimCoord::new();
        coord.owners.insert(key(0), ("r0".into(), TTL_MS));
        coord.owners.insert(key(1), ("r1".into(), TTL_MS));
        let mut r0 = SimRunner::new("r0", Liveness::Live, SpawnBehavior::Ok).holding(0, 0);
        let mut r1 = SimRunner::new("r1", Liveness::Live, SpawnBehavior::Ok).holding(1, 0);
        sim_tick(&mut coord, &mut r0, 2, DesiredSource::Coord, 0);
        sim_tick(&mut coord, &mut r1, 2, DesiredSource::Coord, 0);
        let mut now = TICK_MS;
        let mut retired_at = None;
        while now < 3 * window() {
            sim_tick(&mut coord, &mut r0, 1, DesiredSource::Coord, now);
            let t1 = sim_tick(&mut coord, &mut r1, 1, DesiredSource::Coord, now);
            if now == TICK_MS {
                assert_eq!(t1.displaced, Displaced::Suspected);
            }
            if t1.action == Action::Retire {
                retired_at = Some(now);
            }
            now += TICK_MS;
        }
        assert_eq!(r1.releases, vec![(TICK_MS, ReleaseReason::OutOfRange)]);
        assert_eq!(retired_at, Some(TICK_MS + window()));
        assert_eq!(live_tabs(&[&r0, &r1]), 1);
        assert_eq!(slotted_live_tabs(&[&r0, &r1]), 1);
    }
}
