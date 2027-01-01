//! Tier-0 looping-agent supervisor — the impure glue (plan
//! `merge-shepherd-fixer-PLAN.md`, Phase 1).
//!
//! Composes the PURE cores in `qontinui_runner_lib::looping_agent` (registry,
//! idle/context-low predicates, per-tick decision policy, bundled playbook +
//! prompts) over the runner's existing substrate:
//!
//! - **Spawn** reuses the `run_continuation_terminal` recipe verbatim
//!   ([`crate::agent_runtime`]): docked visible tab whose PTY child IS an
//!   interactive `claude` (never `--print`), account pinned via
//!   `pick_best_account`, pre-pinned `--session-id`, `.mcp.json` + fleet
//!   slash-commands provisioned into the agent's home dir, durable lifecycle
//!   capture via `create_tracked_terminal_session_backend`.
//! - **Idle detection** reads each tab's rendered VT grid (the fleet's proven
//!   grid-scan approach — Ink's synchronized-output batching hides raw-byte
//!   windows) and applies the conservative lib predicate with a short
//!   two-read quiescence debounce.
//! - **Self-heal** follows `mcp/task_supervisor.rs`: the supervisor loop
//!   itself runs under `spawn_supervised`, so a panic in a tick respawns the
//!   loop with backoff instead of silently killing the feature.
//!
//! Never-expire mechanics (all decided by the pure policy core):
//! (a) cadence + idle-nudge — when the tab is idle and the cadence elapsed,
//!     submit "run your next cycle" via `TerminalSession::submit_prompt`;
//! (b) context-low / every-K-cycles relaunch — close the tab and respawn a
//!     FRESH `--session-id` claude pointed at the same playbook + journal
//!     (NO `--resume`, NO summarization — the journal is the memory);
//! (c) death-respawn — a dead tab whose `desired_state=running` is respawned
//!     (with escalating backoff on spawn failures);
//! (d) account exhaustion — left entirely to the existing
//!     `terminal/usage_limit.rs` + `account_migration.rs` machinery.
//!
//! Restart safety: runtime bookkeeping (terminal id + pinned claude session
//! id) is persisted in the registry, so after a runner restart the supervisor
//! RE-ATTACHES to a boot-restored tab (via the session lifecycle store)
//! instead of spawning a duplicate shepherd; while the lifecycle record is
//! still open but unmatched (a restore may be mid-flight) it WAITS — the
//! lifecycle poll closes truly-dead records within a few ticks, which then
//! triggers a clean fresh respawn.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tauri::Manager;
use tracing::{debug, info, warn};

use qontinui_runner_lib::looping_agent::desired_state::{
    self, CoordDesiredState, DesiredSource, EffectiveDesired,
};
use qontinui_runner_lib::looping_agent::holder::{
    self, HolderObservation, HolderViewsByKey, ObservationPlan, SlotHolderView,
};
use qontinui_runner_lib::looping_agent::idle::{
    snapshot_context_low, snapshot_looks_idle, snapshot_shows_dialog,
};
use qontinui_runner_lib::looping_agent::lease::{self, HeldSlot, SlotHolder};
use qontinui_runner_lib::looping_agent::playbook;
use qontinui_runner_lib::looping_agent::policy::{
    self, Action, Liveness, SpawnReason, TabProbe, TickInput,
};
use qontinui_runner_lib::looping_agent::registry::{
    DesiredState, LoopingAgentDef, LoopingAgentRecord, LoopingAgentRegistry, MERGE_SHEPHERD_ID,
    OVERLORD_ID,
};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

use crate::claude_session::spawn_preconditions::SpawnStalledBody;
use crate::session::claude_session_registry::{self, RegistryRow, RowValidity};

/// Supervisor tick interval. Overridable via
/// `QONTINUI_LOOPING_AGENT_TICK_MS` (floored at 500ms). 5s is well under any
/// sane cadence while costing one grid snapshot per enabled agent per tick.
fn tick_interval() -> Duration {
    let ms = std::env::var("QONTINUI_LOOPING_AGENT_TICK_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n >= 500)
        .unwrap_or(5_000);
    Duration::from_millis(ms)
}

/// Delay before the FIRST tick after boot, so the boot-restore machinery
/// (durable-session resurrection + the reconcile backstop) has settled before
/// the supervisor judges liveness — prevents a restart from double-spawning a
/// shepherd whose old tab is being restored.
const BOOT_SETTLE_DELAY: Duration = Duration::from_secs(45);

/// Two-read idle quiescence debounce: both reads must look idle AND render
/// identical text (nothing streaming between them). Mirrors the PTY idle gate
/// in `mcp/session_message_poller.rs`.
const IDLE_QUIESCENCE_DEBOUNCE: Duration = Duration::from_millis(1500);

/// Holds the supervisor's shutdown sender for the process lifetime (never
/// signalled today; exists so a future orderly-shutdown path can stop the
/// loop cleanly).
static SHUTDOWN_TX: OnceLock<tokio::sync::watch::Sender<bool>> = OnceLock::new();

/// Per-agent spawn-failure streaks: `agent_id -> (consecutive_failures,
/// next_attempt_unix_ms)`. In-memory only (a restart retries immediately,
/// which is correct — the failure cause may have been the dying process).
/// Option-wrapped so the static is const-initializable (house style).
static SPAWN_FAILURES: Mutex<Option<HashMap<String, (u32, i64)>>> = Mutex::new(None);

/// Slot leases this supervisor currently holds: `agent_id -> HeldSlot`
/// (Phase 8).
///
/// In-memory ONLY, and that is correct rather than a gap: coord's Redis is the
/// authority on who holds a slot, and this map is just a local memo of what we
/// believe. A runner restart forgets it, re-acquires on the next tick, and gets
/// `renewed` back for its own still-live lease (the owner token is
/// machine-scoped — see `looping_agent_coord::claim_body`), so the slot is
/// re-adopted rather than stranded. Persisting it would create a second,
/// disagreeing source of truth — the exact tier-0-CHECK-vs-tier-1-RECORD
/// mismatch that produced the #1025 spawn storm.
///
/// The memo also carries the hold's LIVENESS CLOCK (`acquired_at_ms`,
/// `last_proven_alive_ms` — the anchor of the orphan grace, see
/// [`lease::hold_decision`]). It is in memory only for the same reason, and a
/// restart resets it to the `renewed` instant, which only ever lengthens the
/// grace a restarted runner gives its own tab.
static HELD_SLOTS: Mutex<Option<HashMap<String, HeldSlot>>> = Mutex::new(None);

/// When this supervisor last released an agent's slot because its tab was not
/// alive past the orphan grace (`agent_id -> unix ms`). Drives the one-TTL
/// cooldown in [`lease::acquire_permitted`]. In memory only: a restart forgets
/// it, which costs at most one early re-acquire.
static LAST_ORPHAN_RELEASE: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);

fn last_orphan_release_for(agent_id: &str) -> Option<i64> {
    let guard = LAST_ORPHAN_RELEASE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|m| m.get(agent_id)).copied()
}

fn set_last_orphan_release(agent_id: &str, at_ms: i64) {
    let mut guard = LAST_ORPHAN_RELEASE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .insert(agent_id.to_string(), at_ms);
}

fn clear_last_orphan_release(agent_id: &str) {
    let mut guard = LAST_ORPHAN_RELEASE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(agent_id);
    }
}

/// Displacement memos (`agent_id -> lease::Displacement`): since when every
/// slot has answered `held` while this agent's tab was live. In memory only,
/// like [`HELD_SLOTS`] — a restart forgets it and the window restarts, which is
/// the fail-safe direction.
static DISPLACEMENT: Mutex<Option<HashMap<String, lease::Displacement>>> = Mutex::new(None);

/// Last-logged displacement verdict per agent, so the displacement lines are
/// edge-triggered (the `LAST_POSTURE` / `LAST_DIALOG` discipline).
static LAST_DISPLACEMENT: Mutex<Option<HashMap<String, lease::Displaced>>> = Mutex::new(None);

fn clear_displacement(agent_id: &str) {
    let mut guard = DISPLACEMENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(agent_id);
    }
}

fn last_displaced_for(agent_id: &str) -> Option<lease::Displaced> {
    let guard = LAST_DISPLACEMENT.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|m| m.get(agent_id)).copied()
}

/// Fold this tick's walk into the agent's displacement memo and return the
/// verdict (plan `2026-11-05-looping-agent-slot-lease-tracks-tab-liveness`,
/// D3). Every observation that is not an authoritative all-`held` walk over a
/// live tab under a coord count resets the memo ([`lease::next_displacement`]).
fn update_displacement(
    agent_id: &str,
    walk: lease::WalkVerdict,
    obs: &lease::LeaseTickObs,
    running: bool,
) -> lease::Displaced {
    let next = {
        let mut guard = DISPLACEMENT.lock().unwrap_or_else(|e| e.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        let next = lease::next_displacement(map.get(agent_id).copied(), walk, obs, running);
        match next {
            Some(d) => map.insert(agent_id.to_string(), d),
            None => map.remove(agent_id),
        };
        next
    };
    let verdict = lease::displaced_verdict(next.as_ref(), obs.now_ms, obs.spawn_grace_secs);
    log_displacement_transition(agent_id, verdict, walk, obs);
    verdict
}

fn log_displacement_transition(
    agent_id: &str,
    verdict: lease::Displaced,
    walk: lease::WalkVerdict,
    obs: &lease::LeaseTickObs,
) {
    let mut guard = LAST_DISPLACEMENT.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let prev = map
        .insert(agent_id.to_string(), verdict)
        .unwrap_or(lease::Displaced::NotDisplaced);
    if prev == verdict {
        return;
    }
    match verdict {
        lease::Displaced::Suspected if prev == lease::Displaced::NotDisplaced => info!(
            agent = %agent_id,
            slots = obs.slots,
            window_ms = lease::displacement_confirm_ms(obs.spawn_grace_secs),
            "looping_agent_supervisor: slot displaced — every slot is held by another runner; \
             suspending nudges (confirming over the displacement window)"
        ),
        lease::Displaced::Confirmed => info!(
            agent = %agent_id,
            slots = obs.slots,
            "looping_agent_supervisor: slot displacement confirmed — the unslotted tab will be \
             retired at its next idle tick"
        ),
        lease::Displaced::NotDisplaced => {
            let why = match walk {
                lease::WalkVerdict::Acquired { .. } => "acquired a slot",
                lease::WalkVerdict::Unavailable => "coord unavailable",
                _ if obs.liveness != Liveness::Live => "tab not live",
                _ if obs.source != DesiredSource::Coord => "count not from coord",
                _ => "no authoritative walk this tick",
            };
            info!(
                agent = %agent_id,
                ?walk,
                "looping_agent_supervisor: displacement cleared — {why}; nudges resume"
            );
        }
        lease::Displaced::Suspected => {}
    }
}

/// Update the held-slot memo in place (e.g. stamp `last_proven_alive_ms`).
fn touch_held_slot(agent_id: &str, f: impl FnOnce(&mut HeldSlot)) {
    let mut guard = HELD_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = guard.as_mut().and_then(|m| m.get_mut(agent_id)) {
        f(slot);
    }
}

fn held_slot_for(agent_id: &str) -> Option<HeldSlot> {
    let guard = HELD_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|m| m.get(agent_id)).cloned()
}

fn set_held_slot(agent_id: &str, slot: HeldSlot) {
    let mut guard = HELD_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .insert(agent_id.to_string(), slot);
}

fn clear_held_slot(agent_id: &str) -> Option<HeldSlot> {
    let mut guard = HELD_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut().and_then(|m| m.remove(agent_id))
}

/// Last observed `(running, tab_alive, idle, cadence_elapsed)` per agent, for
/// edge-triggered tick-state logging (see [`log_tick_state`]).
#[allow(clippy::type_complexity)]
static LAST_TICK_STATE: Mutex<Option<HashMap<String, (bool, bool, bool, bool)>>> = Mutex::new(None);

/// When each agent last got the "cadence elapsed but the tab never looks idle"
/// warning, so a stuck gate is reported every [`STUCK_IDLE_WARN_EVERY_MS`], not
/// every 5s tick.
static LAST_STUCK_IDLE_WARN: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);

/// Re-warn interval for a tab that is overdue for a nudge but not idle.
const STUCK_IDLE_WARN_EVERY_MS: i64 = 10 * 60 * 1000;

/// Latest holder observation per slot `resource_key` — the cache that bounds
/// the `/coord/claims/by-resource` fallback to one read per lease TTL per key
/// (`holder::holder_lookup_due`). Failed reads are cached too, so a down coord
/// costs one retry per TTL rather than one per tick.
///
/// In-memory only, in the `HELD_SLOTS` idiom and for the same reason: coord is
/// the authority, this is an informational memo. A restart re-observes on the
/// next held tick.
static SLOT_HOLDER_OBS: Mutex<Option<HashMap<String, HolderObservation>>> = Mutex::new(None);

fn slot_holder_obs_for(resource_key: &str) -> Option<HolderObservation> {
    let guard = SLOT_HOLDER_OBS.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|m| m.get(resource_key)).cloned()
}

fn set_slot_holder_obs(resource_key: &str, obs: HolderObservation) {
    let mut guard = SLOT_HOLDER_OBS.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .insert(resource_key.to_string(), obs);
}

/// Log a lost slot lease, naming who holds the slot now when the heartbeat
/// said. Expired, stolen-by-a-peer, stolen-by-this-machine (another session
/// on this box) and unknown-holder losses log apart. `context` is appended to
/// the message (empty for the ordinary keep path).
fn log_lost_lease(
    agent_id: &str,
    resource_key: &str,
    machine_id: &uuid::Uuid,
    outcome: &lease::HeartbeatOutcome,
    context: &str,
) {
    let (holder, holder_session, what) = match outcome {
        lease::HeartbeatOutcome::Stolen { holder: Some(h) } => (
            h.machine_id.clone(),
            h.session.clone().unwrap_or_else(|| "none".to_string()),
            if h.machine_id.eq_ignore_ascii_case(&machine_id.to_string()) {
                "slot lease lost (stolen) — another session on this machine owns this slot now"
            } else {
                "slot lease lost (stolen) — another runner owns this slot now"
            },
        ),
        lease::HeartbeatOutcome::NotHeld => (
            "none (expired)".to_string(),
            "none".to_string(),
            "slot lease lost (expired) — no runner holds it now",
        ),
        _ => (
            "unknown".to_string(),
            "unknown".to_string(),
            "slot lease lost — its new holder is unknown",
        ),
    };
    warn!(
        agent = %agent_id,
        %resource_key,
        %holder,
        %holder_session,
        "looping_agent_supervisor: {what}{context}"
    );
}

/// Drop a slot's cached observation when this runner takes or loses the slot:
/// a holder observed before that is not evidence about the slot after it.
fn forget_slot_holder_obs(resource_key: &str) {
    let mut guard = SLOT_HOLDER_OBS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(resource_key);
    }
}

/// Observe who holds `resource_key` on the `Held` arm.
///
/// * The acquire reply named the holder → record it (`source = Acquire`).
/// * Else, a fallback read is due (no observation yet, or the last one is at
///   least one lease TTL old) → `GET /coord/claims/by-resource` and record
///   `ByResource`, `NotHeldAtLookup` or `LookupFailed`.
/// * Else, the reply named nobody and the prior name came from an EARLIER
///   acquire reply → UNKNOWN (`acquire_unnamed`), never that earlier name: the
///   holder may have turned over. No extra read, so the bound holds.
/// * Else → reuse the prior observation.
///
/// The result is informational: it feeds a log line and the status surface,
/// never the spawn decision. `tenant_id` is the tenant the key is built from.
async fn observe_slot_holder(
    resource_key: &str,
    acquire_holder: Option<&SlotHolder>,
    tenant_id: uuid::Uuid,
) -> HolderObservation {
    let now = std::time::Instant::now();
    let ttl = holder::holder_observation_ttl();
    let prior = slot_holder_obs_for(resource_key);
    // The decision is `holder::plan_observation` (pure, tested there); this
    // function keeps only the cache and the read.
    let obs = match holder::plan_observation(acquire_holder, prior.as_ref(), now, ttl) {
        ObservationPlan::Serve(o) => return o,
        ObservationPlan::Record(o) => o,
        ObservationPlan::Lookup => HolderObservation::from_lookup(
            crate::looping_agent_coord::lookup_slot_holder(resource_key, tenant_id).await,
            now,
        ),
    };
    set_slot_holder_obs(resource_key, obs.clone());
    obs
}

/// The last slot-holder view per agent: `agent_id -> SlotHolderView`, served
/// as `LoopingAgentStatus.slotHolder`. With more than one held slot it is the
/// last slot found Held in the walk.
///
/// Cleared whenever the agent is not currently looking at a held slot: on
/// acquire, on a clean stop, on an `Unavailable` acquire when no earlier slot
/// in that walk was Held, on an `acquire_permitted` refusal (agent registry, device
/// drain, spawn backoff, orphan cooldown), and when the slot
/// cannot be named (no role / tenant / session registry). So the field is
/// `None` whenever this runner holds the slot or no slot could be observed
/// this tick. A view can be up to about one lease TTL old;
/// `observedAtUnixMs` says when it was observed.
static LAST_SLOT_HOLDER: Mutex<Option<HashMap<String, SlotHolderView>>> = Mutex::new(None);

/// The last-LOGGED holder per agent per slot resource key — the INFO edge.
/// Kept apart from `LAST_SLOT_HOLDER` because the edge must be per slot: a
/// per-agent memo compared slot 1's holder against slot 0's and logged a
/// "change" on every tick once two slots were held. Cleared on acquire and
/// clean stop (so the next Held logs again), and pruned to the walked keys
/// after a walk in which every slot was Held. An `Unavailable` acquire never
/// touches it, so a transient one does not re-log an unchanged holder.
static LAST_LOGGED_HOLDER: Mutex<Option<HashMap<String, HolderViewsByKey>>> = Mutex::new(None);

fn last_slot_holder_for(agent_id: &str) -> Option<SlotHolderView> {
    let guard = LAST_SLOT_HOLDER.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|m| m.get(agent_id)).cloned()
}

/// Drop the agent's status view only (it is not looking at a held slot now).
fn clear_slot_holder_status(agent_id: &str) {
    let mut guard = LAST_SLOT_HOLDER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(agent_id);
    }
}

/// Drop the status view AND the INFO edge memo, so the next Held logs again.
fn forget_slot_holder(agent_id: &str) {
    clear_slot_holder_status(agent_id);
    let mut guard = LAST_LOGGED_HOLDER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(agent_id);
    }
}

/// Keep only the INFO-memo entries for `walked` resource keys.
fn prune_logged_holder_keys(agent_id: &str, walked: &[String]) {
    let mut guard = LAST_LOGGED_HOLDER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(per_key) = guard.as_mut().and_then(|m| m.get_mut(agent_id)) {
        holder::retain_holder_keys(per_key, walked);
    }
}

/// Record the agent's current slot-holder view, emitting ONE INFO line when
/// this slot's holder changed (`holder::record_holder_view`, per resource key).
fn note_slot_holder(agent_id: &str, view: SlotHolderView) {
    let changed = {
        let mut guard = LAST_LOGGED_HOLDER.lock().unwrap_or_else(|e| e.into_inner());
        let per_key = guard
            .get_or_insert_with(HashMap::new)
            .entry(agent_id.to_string())
            .or_default();
        holder::record_holder_view(per_key, &view)
    };
    if changed {
        let holder_machine = view.holder_label();
        // No machine id means the holder is UNKNOWN, so its session is too.
        let holder_session = view
            .session
            .as_deref()
            .unwrap_or(if view.machine_id.is_some() {
                "none"
            } else {
                "unknown"
            });
        match view.is_this_machine {
            Some(true) => info!(
                agent = %agent_id,
                resource_key = %view.resource_key,
                %holder_machine,
                holder_session,
                source = view.source,
                this_machine = true,
                "looping_agent_supervisor: slot held by another session on this machine (holder changed)"
            ),
            Some(false) => info!(
                agent = %agent_id,
                resource_key = %view.resource_key,
                %holder_machine,
                holder_session,
                source = view.source,
                this_machine = false,
                "looping_agent_supervisor: slot held by another runner (holder changed)"
            ),
            None => info!(
                agent = %agent_id,
                resource_key = %view.resource_key,
                %holder_machine,
                holder_session,
                source = view.source,
                "looping_agent_supervisor: slot held by an unidentified holder (holder changed)"
            ),
        }
    }
    let mut guard = LAST_SLOT_HOLDER.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .insert(agent_id.to_string(), view);
}

/// Last-logged effective posture per agent, so the posture line is
/// edge-triggered rather than emitted every 5s tick (the same
/// log-only-on-transition discipline `fleet_policy_poller` uses).
#[allow(clippy::type_complexity)]
static LAST_POSTURE: Mutex<Option<HashMap<String, (bool, u32, DesiredSource)>>> = Mutex::new(None);

/// Launch observation memos (plan
/// `2026-10-28-merge-shepherd-slot-is-won-by-any-runner-regardless-of-role-or-load`
/// D6): `agent_id -> unix millis of the last transcript probe`, so a hung
/// launch is swept for its transcript at most once per
/// [`TRANSCRIPT_PROBE_INTERVAL_MS`] instead of on every 5 s tick.
static LAST_TRANSCRIPT_PROBE: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);

/// `agent_id -> claude_session_id` whose stalled launch has already been
/// warned about, so the warning fires once per spawn, not once per tick.
static STALL_WARNED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// How often a launch with no transcript yet is re-checked for one. The probe
/// sweeps every Claude config dir on the machine, so it runs off the tick path
/// and no more often than this.
const TRANSCRIPT_PROBE_INTERVAL_MS: i64 = 30_000;

/// Registry file path, port-namespaced like the session lifecycle store so a
/// temp/secondary runner (9877+) never adopts — or double-spawns — the
/// primary's agents.
fn registry_path() -> PathBuf {
    let api_port = crate::mcp::types::get_mcp_api_port();
    let file_name = if api_port == 9876 {
        "looping-agents.json".to_string()
    } else {
        format!("looping-agents-{api_port}.json")
    };
    qontinui_runner_lib::ambient::runner_dir_or_cwd().join(file_name)
}

/// A looping agent's home dir: its cwd, `.mcp.json` + fleet-command
/// provisioning target, and default journal location. Deliberately NOT a repo
/// checkout — the shepherd drives `gh`/coord tools and spawns its own
/// isolated worktrees for fixes, and provisioning into a private dir never
/// clobbers operator files in a shared checkout.
fn agent_home_dir(agent_id: &str) -> PathBuf {
    qontinui_runner_lib::looping_agent::home_root().join(agent_id)
}

/// Default journal path for a seeded built-in agent.
fn default_journal_path(agent_id: &str) -> String {
    agent_home_dir(agent_id)
        .join("journal.jsonl")
        .to_string_lossy()
        .to_string()
}

/// Open (or fall back for) the registry, seed the built-in Merge Shepherd
/// (ENABLED by default — the operator turns it off with
/// `looping_agent_set_enabled`) and the built-in Overlord (DISABLED and
/// STOPPED — only coord's armed `overlord` rule or an operator's explicit
/// local enable starts it); an existing row is
/// never reseeded. Then manage the registry in Tauri state for the
/// control-surface commands, and start the supervised tick loop. Call once
/// from `main.rs` setup.
pub(crate) fn start(app: &tauri::AppHandle) {
    let path = registry_path();
    let registry = match LoopingAgentRegistry::open(&path) {
        Ok(r) => Arc::new(r),
        Err(e) => {
            warn!(
                error = %e,
                path = %path.display(),
                "looping_agent_supervisor: registry open failed — using ephemeral fallback"
            );
            let fallback = std::env::temp_dir().join("qontinui-runner-looping-agents.json");
            match LoopingAgentRegistry::open(&fallback) {
                Ok(r) => Arc::new(r),
                Err(e) => {
                    warn!(
                        error = %e,
                        "looping_agent_supervisor: ephemeral registry open failed — \
                         looping agents disabled this run"
                    );
                    return;
                }
            }
        }
    };
    if registry.seed_merge_shepherd(default_journal_path(MERGE_SHEPHERD_ID)) {
        info!(
            "looping_agent_supervisor: seeded built-in '{MERGE_SHEPHERD_ID}' \
             (enabled — disable via looping_agent_set_enabled)"
        );
    }
    if registry.seed_overlord(default_journal_path(OVERLORD_ID)) {
        info!(
            "looping_agent_supervisor: seeded built-in '{OVERLORD_ID}' \
             (disabled and stopped — it runs only when coord arms its `overlord` role \
             or an operator enables it)"
        );
    }
    app.manage(registry);
    if instance_may_hold_fleet_slots() {
        info!("looping_agent_supervisor: this instance races for fleet looping-agent slots");
    } else {
        info!(
            "looping_agent_supervisor: this is not the primary runner instance — fleet-role \
             looping agents (merge-shepherd, overlord) will NOT race for a fleet slot here; \
             set {}=1 to opt in",
            desired_state::ALLOW_SECONDARY_ENV
        );
    }

    let (tx, rx) = tokio::sync::watch::channel(false);
    let _ = SHUTDOWN_TX.set(tx);
    // Self-heal posture: the loop runs under the shared task supervisor so a
    // panicking tick respawns the loop (with backoff) instead of killing the
    // feature until the next runner restart. `spawn_supervised` calls
    // `tokio::spawn`, which needs a live runtime context — enter one via
    // `tauri::async_runtime::spawn` (setup runs on the main thread, outside
    // any reactor).
    tauri::async_runtime::spawn(async move {
        crate::mcp::task_supervisor::spawn_supervised("looping-agent-supervisor", rx, run_loop);
    });
    info!("looping_agent_supervisor: started");
}

/// May this runner instance hold a fleet looping-agent slot? The primary
/// (fail-closed [`crate::instance::owns_shared_root_state`]) or an explicit
/// [`desired_state::ALLOW_SECONDARY_ENV`]`=1` opt-in. Both inputs are fixed at
/// process spawn.
fn instance_may_hold_fleet_slots() -> bool {
    desired_state::instance_may_hold_fleet_slots(
        crate::instance::owns_shared_root_state(),
        std::env::var(desired_state::ALLOW_SECONDARY_ENV)
            .ok()
            .as_deref(),
    )
}

/// The supervisor loop body: boot-settle delay, then tick forever. Runs under
/// `spawn_supervised`, so returning/panicking respawns it.
async fn run_loop() {
    tokio::time::sleep(BOOT_SETTLE_DELAY).await;
    let mut ticker = tokio::time::interval(tick_interval());
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        tick_once().await;
    }
}

/// One supervisor pass over every agent.
///
/// Phase 8: the pass no longer short-circuits on the local registry flag. COORD
/// is now the declared source of truth ("this tenant wants N merge shepherds,
/// armed"), so an agent whose LOCAL flag is off may still be running per coord
/// — and, just as importantly, an agent that is locally enabled but holds a
/// slot lease it must release when coord disarms still needs a visit. The pure
/// [`desired_state::resolve`] does the fold per agent; the fail-safe direction
/// (disarmed/absent/unreachable → the local posture, whose seed is
/// `enabled=false`) lives there and is unit-tested there.
async fn tick_once() {
    let Some(app) = crate::tauri_app_handle::current() else {
        return; // headless/unit-test context — nothing to supervise
    };
    let Some(registry) = app
        .try_state::<Arc<LoopingAgentRegistry>>()
        .map(|s| s.inner().clone())
    else {
        return;
    };

    // One poll per tick, shared by every agent (cached ~45s inside).
    let coord_rules = crate::looping_agent_coord::desired_state_rules().await;

    for rec in registry.list() {
        supervise_one(&app, &registry, &rec, coord_rules.as_deref()).await;
    }
}

/// Map a registry `playbook_ref` to its coord `agent_playbook` document name
/// and its `coord.sessions.role` wire value.
///
/// The built-in agents are few, so this is a match rather than a registry
/// column; adding a role means adding an arm here and a variant to coord's
/// `SessionRole`. An unknown ref yields `None` and the agent is supervised
/// purely from its local registry posture — it can never chase a coord slot,
/// because a lease key needs a role to be built from.
///
/// The Overlord's `overlord` role is what lets coord arm it (plan
/// `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
/// Phase 3). Until coord's `SessionRole` admits `overlord`, no such rule can be
/// authored, so the Overlord resolves to its local posture: stopped as seeded,
/// running only after an operator's explicit local enable.
fn role_for_agent(playbook_ref: &str) -> Option<&'static str> {
    match playbook_ref {
        MERGE_SHEPHERD_ID => Some("merge_shepherd"),
        OVERLORD_ID => Some("overlord"),
        _ => None,
    }
}

/// The effective posture of one agent this tick: coord's rule for the agent's
/// role (when coord answered and the agent has a role) folded over the local
/// registry, then gated on whether this instance may hold a fleet slot. Pure,
/// so the "a built-in never runs unless asked" postures are unit-testable.
fn agent_posture(
    def: &LoopingAgentDef,
    coord_rules: Option<&[CoordDesiredState]>,
    instance_may_hold_fleet_slots: bool,
) -> EffectiveDesired {
    let role = role_for_agent(&def.playbook_ref);
    let coord_rule = match (coord_rules, role) {
        (Some(rules), Some(role)) => desired_state::rule_for_role(rules, role),
        // No coord answer (unreachable / never polled) or an agent with no
        // fleet role → the resolver's local-registry fallback.
        _ => None,
    };
    let effective = desired_state::resolve(
        def.enabled,
        def.desired_state == DesiredState::Running,
        coord_rule,
    );
    // A non-primary instance (supervisor temp runner, named/nameless
    // secondary) never races for a FLEET slot unless opted in — plan
    // `2026-12-05-a-temp-runner-wins-the-fleet-merge-shepherd-slot`. This is
    // the one deliberate exception to "never zero `effective`" in
    // `supervise_one`: it is constant for the process's lifetime, so it can
    // never release a slot whose tab is alive.
    desired_state::gate_instance(effective, role.is_some(), instance_may_hold_fleet_slots)
}

/// Resolve the agent's live tab: direct terminal-id hit first, then re-attach
/// through the durable lifecycle record (whose terminal id a boot-restore
/// rewrites). Returns the pure [`Liveness`], the live session handle (only for
/// a tab whose process is RUNNING), and the id of a registered tab whose
/// process has EXITED — the stale pane to close. On [`Liveness::Exited`] that
/// is the pane the death-respawn arm closes before respawning; on a
/// [`Liveness::Live`] re-attach through the lifecycle record it is the
/// abandoned direct pane, closed by the re-attach bookkeeping
/// ([`stale_tab_to_close`]).
///
/// "Registered" alone used to mean live, so a tab whose `claude` had exited
/// read [`Liveness::Live`] and the supervisor nudged into its dead PTY every
/// tick for hours instead of respawning (coord finding `9089767f`). What the
/// tab holds now decides ([`probe_agent_in_tab`]).
#[allow(clippy::type_complexity)]
async fn resolve_live_session(
    app: &tauri::AppHandle,
    rec: &LoopingAgentRecord,
) -> (
    Liveness,
    Option<(String, Arc<crate::terminal::session::TerminalSession>)>,
    Option<String>,
) {
    let Some(tm) = app.try_state::<Arc<crate::terminal::TerminalManager>>() else {
        // No terminal manager managed (shouldn't happen in a real runner):
        // treat as pending — NEVER spawn into a half-initialized app.
        return (Liveness::PendingRestore, None, None);
    };
    let tm = tm.inner();

    let mut live: Option<(String, Arc<crate::terminal::session::TerminalSession>)> = None;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut exited: Option<String> = None;
    let mut direct = TabProbe::Absent;
    if let Some(tid) = rec.runtime.terminal_id.as_deref() {
        if let Some(s) = tm.get(tid) {
            direct = probe_agent_in_tab(&s, rec, now_ms).await;
            match direct {
                TabProbe::Running => live = Some((tid.to_string(), s)),
                _ => exited = Some(tid.to_string()),
            }
        }
    }

    let mut lifecycle_open = false;
    let mut lifecycle_tab = TabProbe::Absent;
    if direct != TabProbe::Running {
        if let (Some(store), Some(csid)) = (
            app.try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>(),
            rec.runtime.claude_session_id.as_deref(),
        ) {
            if let Some(lrec) = store.inner().get(csid) {
                if lrec.state == "open" {
                    lifecycle_open = true;
                    if let Some(s) = tm.get(&lrec.terminal_id) {
                        lifecycle_tab = probe_agent_in_tab(&s, rec, now_ms).await;
                        match lifecycle_tab {
                            TabProbe::Running => live = Some((lrec.terminal_id.clone(), s)),
                            _ => {
                                exited.get_or_insert_with(|| lrec.terminal_id.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    let liveness = policy::resolve_liveness(direct, lifecycle_open, lifecycle_tab);
    let live_id = live.as_ref().map(|(tid, _)| tid.as_str());
    let exited = stale_tab_to_close(liveness, exited.as_deref(), live_id);
    (liveness, live, exited)
}

/// Does the agent still run in `tab`? A tab restored after a restart runs its
/// `claude` under a shell, which outlives it: a bare shell counts as exited.
///
/// Everything short of that proof counts as running, because "exited" starts a
/// second session: a look that failed, a tab without a local process, another
/// program left in the tab, a tab so new that its `claude` may still be coming
/// up, and a shell a person typed in a moment ago.
async fn probe_agent_in_tab(
    tab: &crate::terminal::session::TerminalSession,
    rec: &LoopingAgentRecord,
    now_ms: i64,
) -> TabProbe {
    use crate::terminal::graceful_exit::{pane_holds, PaneHolds};
    if !tab.is_alive() {
        return TabProbe::Exited;
    }
    let opened_at_ms = i64::try_from(tab.info().created_at).unwrap_or(i64::MAX);
    let started_at_ms = rec.runtime.last_spawn_at_ms.max(Some(opened_at_ms));
    let grace_secs = rec.def.lifecycle_policy.spawn_grace_secs;
    if !policy::spawn_grace_elapsed(now_ms, started_at_ms, grace_secs) {
        return TabProbe::Running;
    }
    let Some(pid) = tab.child_pid() else {
        return TabProbe::Running;
    };
    let holds = pane_holds(pid).await;
    // Read after the look, which takes a while.
    let typed_lately = tab
        .persons_use()
        .last_used()
        .is_some_and(|at| now_ms.saturating_sub(at) < SHELL_IN_USE_MS);
    match holds {
        Ok(PaneHolds::NoClaude { program: None }) if !typed_lately => TabProbe::Exited,
        _ => TabProbe::Running,
    }
}

/// How long after a person's last input a bare shell still counts as in use.
const SHELL_IN_USE_MS: i64 = 5 * 60 * 1000;

/// Is the tab found exited at the start of the tick still so? The tick has
/// waited for other work since, and closing the tab ends what was started in its
/// shell meanwhile. A tab that is gone holds nothing.
async fn has_still_exited(
    tm: &crate::terminal::TerminalManager,
    terminal_id: &str,
    rec: &LoopingAgentRecord,
) -> bool {
    let Some(tab) = tm.get(terminal_id) else {
        return true;
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    probe_agent_in_tab(&tab, rec, now_ms).await == TabProbe::Exited
}

/// Why an agent that reads as ended may not be started again yet: its session
/// runs somewhere else, or `read` (Claude Code's own records of the sessions
/// that run on this computer) could not tell. An empty shell, or no tab at all,
/// does not show that an agent has ended: after a restart the restore resumes no
/// session that runs elsewhere, nor one it could not read.
async fn why_respawn_waits(
    reason: SpawnReason,
    rec: &LoopingAgentRecord,
    read: impl std::future::Future<Output = Option<Vec<RegistryRow>>>,
) -> Option<&'static str> {
    let session_id = match reason {
        SpawnReason::FirstSpawn => return None,
        SpawnReason::DeathRespawn => rec.runtime.claude_session_id.as_deref()?,
    };
    const UNREAD: &str = "whether its session still runs could not be read";
    let Some(rows) = read.await else {
        return Some(UNREAD);
    };
    // A record that could not be read has no session id and may be this one's.
    let may_be_its = |row: &&RegistryRow| row.session_id == session_id || row.session_id.is_empty();
    let its: Vec<RowValidity> = rows.iter().filter(may_be_its).map(|r| r.validity).collect();
    if its.iter().any(|validity| validity.is_valid()) {
        Some("its session runs outside its tab")
    } else if its.iter().any(|validity| validity.is_unknown()) {
        Some(UNREAD)
    } else {
        None
    }
}

/// The records for [`why_respawn_waits`], each held against the process it names,
/// so that one left behind by a dead process does not count. `None` when the
/// processes could not be read.
async fn read_session_records() -> Option<Vec<RegistryRow>> {
    let config_dirs = crate::terminal::transcript::find_transcript_config_dirs(
        &qontinui_runner_lib::cli_profile::claude::PROFILE,
    );
    let snapshot = crate::process_capture::process_tree::snapshot_process_table_fresh().await;
    claude_session_registry::live_pids_from_snapshot(&snapshot).ok()?;
    let read = move || claude_session_registry::read_registry_rows(&config_dirs, &snapshot);
    spawn_blocking_tracked(read).await.ok()
}

/// Which registered-but-exited tab, if any, the supervisor should close this
/// tick. `Exited` hands its stale pane to the death-respawn arm. `Live` via a
/// lifecycle re-attach hands over the abandoned DIRECT pane, which would
/// otherwise stay registered as a frozen frame over a dead PTY for the life of
/// the runner. Never the live tab itself, and nothing on `PendingRestore` or
/// `Dead`.
fn stale_tab_to_close(
    liveness: Liveness,
    exited: Option<&str>,
    live_id: Option<&str>,
) -> Option<String> {
    match liveness {
        Liveness::Exited | Liveness::Live => exited
            .filter(|stale| Some(*stale) != live_id)
            .map(str::to_string),
        Liveness::PendingRestore | Liveness::Dead => None,
    }
}

/// The supervisor's NUDGE-SAFE idle read over one settled grid: the shared
/// turn-complete predicate's verdict (`probe_idle`) AND no dialog on screen.
/// Returns the verdict plus, when a dialog vetoed it, the marker that did.
///
/// The second conjunct is the fix for coord finding `9089767f`: Claude Code's
/// workspace-trust dialog reads idle to [`snapshot_looks_idle`] (no working
/// indicator, its selection pointer is the input caret's `❯`), the nudge's
/// keystrokes answered the dialog with "No, exit", and `claude` exited. A
/// dialog is never a screen to type a prompt into.
fn nudge_safe_idle(probe_idle: bool, lines: &[String]) -> (bool, Option<&'static str>) {
    if !probe_idle {
        return (false, None);
    }
    match snapshot_shows_dialog(lines) {
        Some(marker) => (false, Some(marker)),
        None => (true, None),
    }
}

/// Per-agent "a dialog is on screen" memo, so the warning is edge-triggered
/// rather than repeated every 5 s tick (the `LAST_POSTURE` discipline).
static LAST_DIALOG: Mutex<Option<HashMap<String, bool>>> = Mutex::new(None);

fn log_dialog_transition(agent_id: &str, terminal_id: &str, dialog: Option<&'static str>) {
    let mut guard = LAST_DIALOG.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let now = dialog.is_some();
    // An agent never seen before counts as "no dialog", so its first clean
    // tick after boot does not log a spurious "dialog cleared".
    if map.insert(agent_id.to_string(), now).unwrap_or(false) == now {
        return;
    }
    match dialog {
        Some(marker) => warn!(
            agent = %agent_id,
            terminal = %terminal_id,
            marker,
            "looping_agent_supervisor: a Claude Code dialog is on screen — NOT nudging into it \
             (an Enter would answer the dialog); the tab needs the dialog answered"
        ),
        None => info!(
            agent = %agent_id,
            terminal = %terminal_id,
            "looping_agent_supervisor: dialog cleared — nudges resume"
        ),
    }
}

/// Did a tab's process exit inside the spawn grace? Measured from the spawn
/// to the process's own exit instant, not to the tick that noticed, so the
/// answer does not depend on tick timing. An early exit is evidence of a
/// broken spawn (bad account, a dialog answered "No") and takes the
/// escalating backoff; respawning it every tick would hot-spin `claude`.
fn exited_within_grace(
    last_spawn_at_ms: Option<i64>,
    exit_at_ms: Option<i64>,
    grace_secs: u64,
) -> bool {
    match (last_spawn_at_ms, exit_at_ms) {
        (Some(spawned), Some(exited)) => {
            exited.saturating_sub(spawned) < (grace_secs as i64).saturating_mul(1000)
        }
        // No spawn recorded (an adopted tab) or no exit instant: nothing
        // shows the spawn itself was broken.
        _ => false,
    }
}

/// What the death-respawn arm does with an EXITED tab once it has closed it:
/// `true` = back off (count a failed spawn, respawn on a later tick), `false`
/// = respawn now. Only an exit inside the spawn grace that the AGENT caused
/// backs off — a runner-initiated close (`close_requested`: a relaunch, a
/// wind-down, an operator closing the pane) says nothing about the spawn.
fn exited_tab_backs_off(early: bool, close_requested: bool) -> bool {
    early && !close_requested
}

/// Whether this tick clears the spawn-failure streak: only once a spawn has
/// PROVEN itself — its tab still running past the spawn grace. Clearing at
/// spawn time reset the streak for a `claude` that dies a second after every
/// spawn, so an early-exit loop could never escalate past the first step.
fn spawn_streak_clears(liveness: Liveness, spawn_grace_elapsed: bool) -> bool {
    liveness == Liveness::Live && spawn_grace_elapsed
}

/// Is a trust-gate spawn refusal a STANDING verdict worth the escalating
/// backoff? Not when the tenant's dial could not be READ: that refusal is a
/// failed coord read (Withhold, promoted to a block on the interactive PTY),
/// and backing it off would keep the agent down for up to 15 minutes after
/// coord recovers — the same reason the resource-guard refusal takes none.
///
/// Decided from the refusal TEXT, which names the dial the gate actually
/// decided on ([`crate::claude_session::trust_gate::annotate_unread_dial`]),
/// never from a second peek: the dial cache can refresh or expire between the
/// gate's decision and this read.
fn trust_refusal_backs_off(refusal: &str) -> bool {
    !crate::claude_session::trust_gate::refusal_rests_on_unread_dial(refusal)
}

/// Supervise a single agent for one tick: observe, decide (pure), act.
///
/// Phase 8 threads two new things through the same observe→decide→act shape:
/// the coord-declared desired state (which replaces the local flag as the
/// posture input) and the claim-first slot lease (which gates every
/// session-creating action).
async fn supervise_one(
    app: &tauri::AppHandle,
    registry: &Arc<LoopingAgentRegistry>,
    rec: &LoopingAgentRecord,
    coord_rules: Option<&[CoordDesiredState]>,
) {
    let now_ms = chrono::Utc::now().timestamp_millis();

    // -- Posture: coord's declaration folded over the local registry (pure). --
    let effective = agent_posture(&rec.def, coord_rules, instance_may_hold_fleet_slots());
    log_posture_transition(&rec.def.id, &effective);

    // Agent-registry spawn authorization (plan
    // `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c, served clause
    // `agent-spawn-authorization`). A looping agent is the archetypal spawn
    // that OUTLIVES the request: it relaunches itself indefinitely on the
    // user's own AI quota. Standing per-path opt-in, default OFF for a fresh
    // user.
    //
    // Resolved here, applied in TWO precise places below — deliberately NOT by
    // zeroing `effective` (the `InstanceIneligible` gate above is the one
    // exception: it is fixed for the whole process, so the hazard below — a
    // decision that changes mid-life releasing a live tab's slot — cannot
    // arise from it):
    //   * Zeroing the posture would send `reconcile_slot_lease` down its
    //     "clean stop" branch, RELEASING the fleet slot lease of an agent whose
    //     tab is still alive. Another runner on a stale-but-valid registry
    //     snapshot would then acquire the freed slot and spawn a second copy —
    //     the #1025 double-spawn this lease exists to prevent, re-opened by a
    //     fleet-wide decision that reaches runners at different times.
    //   * So instead: a refusal stops us taking a NEW lease for a tab we would
    //     have to spawn ([`lease::acquire_permitted`] — adopting a free slot
    //     for a tab that is already alive is not a spawn and stays allowed);
    //     an existing hold keeps heart-beating for as long as its tab is ALIVE
    //     ([`lease::hold_decision`]); and the action gate below rewrites
    //     Spawn/Relaunch to None.
    //   * The invariant is therefore: a slot whose tab is alive is never
    //     released by a refusal; a slot whose tab is dead past the orphan grace
    //     is released whatever the reason. (This used to keep a refused
    //     agent's slot warm even over an exited tab, on the assumption that
    //     every peer was refused too. Authorization is a per-runner standing
    //     opt-in, so that is not guaranteed — and the slot then ran no
    //     shepherd at all: coord's `holder_without_live_session`.)
    //
    // A refusal therefore stops NEW spawns and relaunches without killing or
    // orphaning a live session. That is the correct reading: the clause governs
    // whether a spawn HAPPENS, and the runner-lifecycle clause forbids killing
    // a live session to enforce it. `Action::Nudge` is left alone — continuing
    // an existing conversation is not a spawn.
    //
    // Only asked when the agent is actually wanted running: an agent the
    // operator has switched off can never spawn, so asking every tick would be
    // a pointless coord read and pointless log volume.
    let authz = if effective.running {
        crate::agent_authorization::authorize_spawn(
            Some(&rec.def.name),
            crate::agent_authorization::SpawnPath::StandingContinuation,
            crate::agent_authorization::DrainAdmission::work(
                crate::coord_drain_state::SpawnOrigin::LoopingAgent,
                looping_agent_work_key(&rec.def.id),
            ),
        )
        .await
    } else {
        crate::agent_authorization::SpawnDecision::Allow
    };
    let authz_permits_spawn = authz.allows_spawn();

    // Liveness is resolved BEFORE the lease reconcile (plan
    // `2026-11-05-looping-agent-slot-lease-tracks-tab-liveness`, D1): the hold
    // decision needs to know whether the tab the slot licenses is alive. One
    // observation per tick, threaded through — never a second read inside the
    // lease code that could disagree with this one. The resolution reads only
    // the runtime record, the TerminalManager, the lifecycle store and the
    // process table, none of which the lease reconcile touches, so the swap
    // changes no other behaviour.
    let (liveness, live, exited_tab) = resolve_live_session(app, rec).await;

    // Re-attach bookkeeping: adopt a lifecycle-resolved terminal id so the
    // next tick (and the status command) hit it directly.
    if let Some((tid, _)) = &live {
        if rec.runtime.terminal_id.as_deref() != Some(tid.as_str()) {
            let tid = tid.clone();
            info!(
                agent = %rec.def.id,
                terminal = %tid,
                "looping_agent_supervisor: re-attached to boot-restored tab"
            );
            registry.update_runtime(&rec.def.id, |rt| rt.terminal_id = Some(tid));
        }
        // The direct id this record held pointed at a tab whose process
        // exited; the agent lives on in the re-attached tab. Close the frozen
        // pane so it does not sit in the tab bar over a dead PTY.
        if let (Some(stale), Some(tm)) = (
            exited_tab.as_deref(),
            app.try_state::<Arc<crate::terminal::TerminalManager>>(),
        ) {
            let tm = tm.inner().clone();
            if has_still_exited(&tm, stale, rec).await {
                info!(
                    agent = %rec.def.id,
                    terminal = %stale,
                    live = %tid,
                    "looping_agent_supervisor: closing the exited tab the re-attach abandoned"
                );
                if let Err(e) = tm.close(stale) {
                    warn!(
                        agent = %rec.def.id,
                        terminal = %stale,
                        error = %e,
                        "looping_agent_supervisor: closing the abandoned exited tab failed"
                    );
                }
            }
        }
    }

    let spawn_grace_elapsed = policy::spawn_grace_elapsed(
        now_ms,
        rec.runtime.last_spawn_at_ms,
        rec.def.lifecycle_policy.spawn_grace_secs,
    );
    let backoff_elapsed = spawn_backoff_elapsed(&rec.def.id, now_ms);
    // A synchronous read, reused unchanged by the drain rewrite below.
    let drain =
        crate::coord_drain_state::drain_gate(crate::coord_drain_state::SpawnOrigin::LoopingAgent);

    // D5 (plan `2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap`):
    // on a KNOWN-closed lane the hold decision needs this tick's idle verdict
    // (a lane-closed holder hands its slot over at its first idle tick), so
    // the probe runs BEFORE the lease reconcile there. On every other lane it
    // keeps its old place after the reconcile: the 1.5 s debounce must not
    // delay the heartbeat/acquire, nor age the verdict a `Nudge` acts on. One
    // probe per tick either way.
    let early_probe = if lane_obs(&drain) == lease::LaneObs::Closed {
        Some(probe_tab(&rec.def, &live).await)
    } else {
        None
    };
    let (lane, idle_past_grace) = closed_lane_fields(&drain, early_probe, spawn_grace_elapsed);

    // -- Slot lease reconciliation (claim-first — D3 / the #1025 lesson). --
    //
    // MUST happen BEFORE `policy::decide` is acted on: `gate_action` rewrites
    // any session-creating action to `None` unless we hold a lease, so the
    // lease state is an INPUT to acting, never a check performed afterwards.
    let lease_obs = lease::LeaseTickObs {
        now_ms,
        liveness,
        proven_alive: spawn_streak_clears(liveness, spawn_grace_elapsed),
        spawn_able: authz_permits_spawn && drain.allows() && backoff_elapsed,
        spawn_grace_secs: rec.def.lifecycle_policy.spawn_grace_secs,
        source: effective.source,
        slots: effective.slots,
        lane,
        idle_past_grace,
    };
    let lease_tick = reconcile_slot_lease(app, rec, &effective, &lease_obs).await;
    // D3: an authoritative all-`held` walk over our live tab means a live peer
    // fills every slot. Judged after the walk — a restarted runner re-acquires
    // (`renewed`) its own slot first and is never displaced by itself.
    let displaced =
        update_displacement(&rec.def.id, lease_tick.walk, &lease_obs, effective.running);

    // D6: has this spawn actually started? Read from the transcript, never from
    // our own bookkeeping, so a hung launch reports `spawn_stalled`.
    let started_this_tick = observe_launch(app, registry, rec, live.is_some(), now_ms);

    // Observe idle/context-low on the live grid (on a closed lane this tick's
    // probe was already taken above). See [`probe_tab`].
    let GridProbe {
        idle,
        context_low,
        quiescent,
    } = match early_probe {
        Some(p) => p,
        None => probe_tab(&rec.def, &live).await,
    };

    // SHADOW MODE (plan 2026-08-11-agent-bailout-detector-for-finish-to-zero,
    // Phase 2): a confirmed-idle tick is the moment a turn just ENDED, so it is
    // the moment to classify how it ended. Classify and record only — the
    // verdict feeds NOTHING below, and `TickInput` deliberately does not carry
    // it. The false-positive rate on real fleet traffic is unknown; Phase 3
    // reviews the recorded corpus by hand before Phase 4 enables any action.
    //
    // Note this reads the TRANSCRIPT, not the grid `idle` was computed from —
    // the grid's normalizer collapses newlines, so the "last non-empty
    // paragraph" rule cannot be evaluated against it. See `turn_ending_shadow`.
    if idle {
        if let Some(csid) = rec.runtime.claude_session_id.as_deref() {
            let agent_id = rec.def.id.clone();
            let journal_path = rec.def.journal_path.clone();
            let csid = csid.to_string();
            // Off the tick's critical path: the read touches disk and sweeps
            // every Claude config dir on the box, and shadow mode must never
            // slow or perturb the loop it observes.
            // Returns None when this tick saw the SAME ending already
            // journalled — the common case at a 5s tick.
            spawn_blocking_tracked(move || {
                if let Some(ending) = crate::turn_ending_shadow::observe_turn_ending(
                    &agent_id,
                    &journal_path,
                    &csid,
                    now_ms,
                ) {
                    debug!(
                        agent = %agent_id,
                        ending = %ending.kind_label(),
                        "looping_agent_supervisor: turn ending recorded (SHADOW MODE)"
                    );
                }
            });
        }
    }

    let input = TickInput {
        // Phase 8: BOTH posture inputs now come from the resolved effective
        // state, not from the local registry row. `resolve` has already folded
        // `def.enabled` / `def.desired_state` in as the fallback arm, so an
        // armed coord rule can run an agent whose local flag is off, and an
        // armed `count=0` can stop one whose local flag is on.
        enabled: effective.running,
        desired_running: effective.running,
        tab_alive: liveness.tab_alive(),
        ever_spawned: rec.runtime.last_spawn_at_ms.is_some(),
        spawn_backoff_elapsed: backoff_elapsed,
        spawn_grace_elapsed,
        idle,
        context_low,
        cadence_elapsed: policy::cadence_elapsed(
            now_ms,
            rec.runtime.last_cycle_started_at_ms,
            rec.def.cadence_secs,
        ),
        cycles_since_relaunch: rec.runtime.cycles_since_relaunch,
        relaunch_every_cycles: rec.def.lifecycle_policy.relaunch_every_cycles,
    };

    log_tick_state(
        &rec.def.id,
        &input,
        live.is_some(),
        overdue_ms(
            now_ms,
            rec.runtime.last_cycle_started_at_ms,
            rec.def.cadence_secs,
        ),
        rec.def.cadence_secs,
        now_ms,
    );

    // See [`spawn_streak_clears`]: the streak clears only once a spawn has
    // proven itself, never at spawn time.
    if spawn_streak_clears(liveness, input.spawn_grace_elapsed) {
        clear_spawn_failures(&rec.def.id);
    }

    // CLAIM-FIRST: the gate makes a lease-less spawn/relaunch structurally
    // impossible. This is the whole point of the phase — not "check whether a
    // shepherd exists and spawn if not" (a TOCTOU race every runner in the
    // fleet loses simultaneously — #1025), but "you already won the atomic
    // slot, therefore you may spawn".
    let action = lease::gate_action(policy::decide(&input), lease_tick.holds);

    // Coord device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
    // D6 / Phase 3). While the device is drained — or its drain state is
    // unknown — the supervisor starts nothing and continues nothing: `Spawn`,
    // `Relaunch` AND `Nudge` all become `None`. `Nudge` is included even though
    // the registry gate below lets it through, because a nudge begins the next
    // cycle of an autonomous loop, which is the work a drain exists to stop. The
    // loop definition is untouched: the first tick after undrain decides afresh
    // (a `FirstSpawn`/`DeathRespawn` if the tab has gone meanwhile). `drain`
    // was read once above, before the lease reconcile.
    let undrained = action;
    let action = drain_rewrite(undrained, &drain);
    if action != undrained {
        // Counted for the draining banner once per agent (the key is the
        // agent id), and logged at debug: this repeats every tick while the
        // drain holds, and the transition itself is logged by
        // `coord_drain_state`.
        if let crate::coord_drain_state::DrainGate::Defer { reason, .. } = &drain {
            crate::coord_drain_state::record_deferral(
                crate::coord_drain_state::SpawnOrigin::LoopingAgent,
                &looping_agent_work_key(&rec.def.id),
            );
            debug!(
                agent = %rec.def.id,
                suppressed = ?undrained,
                "looping_agent_supervisor: action suppressed by the coord device drain: {reason}"
            );
        }
    }

    // Phase 4c action gate. Applied AFTER `policy::decide` so a refusal cannot
    // reach `Action::Relaunch`, which CLOSES the live tab before respawning —
    // a refusal discovered inside `do_spawn` would kill a running agent and
    // never restart it. `Nudge` and `None` pass through untouched.
    let action = if authz_permits_spawn {
        action
    } else {
        match action {
            Action::Spawn(reason) => {
                warn!(
                    agent = %rec.def.id,
                    ?reason,
                    decision = authz.label(),
                    "looping_agent_supervisor: spawn suppressed by the agent registry: {}",
                    authz.reason().unwrap_or("no reason recorded")
                );
                Action::None
            }
            Action::Relaunch(reason) => {
                warn!(
                    agent = %rec.def.id,
                    ?reason,
                    decision = authz.label(),
                    "looping_agent_supervisor: relaunch suppressed by the agent registry — \
                     the existing tab is left running untouched: {}",
                    authz.reason().unwrap_or("no reason recorded")
                );
                Action::None
            }
            other => other,
        }
    };

    // D3/D5: the displacement rewrite, applied LAST so nothing downstream can
    // turn a `Retire` back into a `Nudge`. While coord says every slot is held
    // by a live peer, no new cycle starts on this unslotted tab; once that has
    // held for the whole window, the tab is retired at an idle, past-grace tick.
    let action = lease::displacement_action(action, displaced, quiescent && spawn_grace_elapsed);
    // D5 (plan `2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap`):
    // a known-closed lane + a held slot + an idle tab retires the tab and then
    // hands the slot over. Applied after everything else, so nothing turns it
    // back into a cycle; the Retire arm never respawns.
    //
    // A tab holding NO slot on that lane is retired at its first idle tick —
    // with nothing to release — but only on coord's authoritative "not ours"
    // answer (`lease_tick.unslotted`: every slot held by a peer, or the lease
    // lost at hand-over). A Live tab may still walk on a closed lane to renew
    // its own slot, so an unanswered walk never retires anything.
    let retire_unslotted = retire_unslotted_tab(effective.running, &lease_tick, &lease_obs);
    let action = lease::handover_action(action, lease_tick.hand_over || retire_unslotted);

    match action {
        Action::None => {}
        Action::Retire => {
            let Some((tid, _)) = &live else { return };
            if lease_tick.hand_over {
                warn!(
                    agent = %rec.def.id,
                    terminal = %tid,
                    lane = ?lease_obs.lane,
                    "looping_agent_supervisor: handing the shepherd slot over — this device's \
                     agent lane is closed (drained or role-closed) and the tab is idle; retiring \
                     the tab, then releasing the slot, with no respawn"
                );
            } else if retire_unslotted {
                warn!(
                    agent = %rec.def.id,
                    terminal = %tid,
                    lane = ?lease_obs.lane,
                    "looping_agent_supervisor: retiring an unslotted shepherd tab — this device's \
                     agent lane is closed and the tab is idle; it holds no slot to release"
                );
            } else {
                warn!(
                    agent = %rec.def.id,
                    terminal = %tid,
                    slots = effective.slots,
                    window_ms = lease::displacement_confirm_ms(rec.def.lifecycle_policy.spawn_grace_secs),
                    "looping_agent_supervisor: retiring unslotted shepherd tab — every slot has been \
                     held by a live peer for the whole displacement window"
                );
            }
            // `TerminalManager::close`, as the Relaunch arm and the stale-tab
            // closes use: `graceful_exit` refuses a pane with a live `claude`
            // until close authority can be minted. "Cleanly" is the timing gate
            // above — idle, past the spawn grace, after a window of no nudges.
            // Deliberately NOT routed through any load pre-check: retiring
            // frees load.
            let Some(tm) = app.try_state::<Arc<crate::terminal::TerminalManager>>() else {
                return;
            };
            if let Err(e) = tm.inner().close(tid) {
                warn!(
                    agent = %rec.def.id,
                    terminal = %tid,
                    error = %e,
                    "looping_agent_supervisor: closing the unslotted tab failed — re-evaluating \
                     next tick"
                );
                return;
            }
            registry.update_runtime(&rec.def.id, |rt| {
                if rt.terminal_id.as_deref() == Some(tid.as_str()) {
                    rt.terminal_id = None;
                }
            });
            // A standby that later regains a tab starts with a clean window.
            clear_displacement(&rec.def.id);
            // D5: only now that the tab is closed is the slot released — never
            // before, or a peer could spawn while ours still ran. A failed close
            // returned above with the slot still held, so the hand-over is
            // retried on the next idle tick.
            if lease_tick.hand_over {
                release_handed_over_slot(app, &rec.def.id).await;
            }
        }
        Action::Spawn(reason) => {
            if reason == SpawnReason::DeathRespawn
                && !started_this_tick
                && hold_respawn_of_unstarted_launch(rec, now_ms)
            {
                // `rec` is the tick-start snapshot: a sighting `observe_launch`
                // applied THIS tick is not in it, so that launch did start.
                warn!(
                    agent = %rec.def.id,
                    claude_session = rec.runtime.claude_session_id.as_deref().unwrap_or("<none>"),
                    "looping_agent_supervisor: the tab died before its first transcript turn — \
                     charged to the spawn backoff; respawning when it elapses"
                );
                return;
            }
            if let Some(why) = why_respawn_waits(reason, rec, read_session_records()).await {
                if nudge_hold_is_news(&LAST_RESPAWN_HOLD, &rec.def.id, why, now_ms) {
                    warn!(
                        agent = %rec.def.id,
                        reason = why,
                        "looping_agent_supervisor: the agent's tab has ended, but no second \
                         session is started (looked at again every tick)"
                    );
                }
                return;
            }
            // A registered tab whose process EXITED (coord finding `9089767f`):
            // close the frozen pane first so the respawn does not leave a dead
            // tab behind it, then decide whether the exit was a broken spawn.
            if let Some(stale) = exited_tab.as_deref() {
                if let Some(tm) = app.try_state::<Arc<crate::terminal::TerminalManager>>() {
                    let tm = tm.inner().clone();
                    if !has_still_exited(&tm, stale, rec).await {
                        info!(
                            agent = %rec.def.id,
                            terminal = %stale,
                            "looping_agent_supervisor: the exited agent's shell is in use by now — \
                             leaving the tab alone this tick"
                        );
                        return;
                    }
                    // The wall-clock exit instant: a FRESH `now` beside
                    // `elapsed()` — the tick's `now_ms` predates this fn's
                    // awaits and would skew the exit early.
                    let snapshot = tm.get(stale).and_then(|s| s.exit_snapshot());
                    let exit_code = snapshot.and_then(|(facts, _)| facts.code);
                    let close_requested = snapshot.is_some_and(|(facts, _)| facts.close_requested);
                    let exit_at_ms = snapshot.map(|(_, at)| {
                        chrono::Utc::now().timestamp_millis().saturating_sub(
                            i64::try_from(at.elapsed().as_millis()).unwrap_or(i64::MAX),
                        )
                    });
                    let early = exited_within_grace(
                        rec.runtime.last_spawn_at_ms,
                        exit_at_ms,
                        rec.def.lifecycle_policy.spawn_grace_secs,
                    );
                    let back_off = exited_tab_backs_off(early, close_requested);
                    info!(
                        agent = %rec.def.id,
                        terminal = %stale,
                        exit_code = ?exit_code,
                        early_exit = early,
                        close_requested,
                        "looping_agent_supervisor: the agent's tab process EXITED — closing the \
                         stale tab and respawning"
                    );
                    if let Err(e) = tm.close(stale) {
                        warn!(
                            agent = %rec.def.id,
                            terminal = %stale,
                            error = %e,
                            "looping_agent_supervisor: closing the exited tab failed — \
                             proceeding to respawn"
                        );
                    }
                    registry.update_runtime(&rec.def.id, |rt| {
                        if rt.terminal_id.as_deref() == Some(stale) {
                            rt.terminal_id = None;
                        }
                    });
                    if back_off {
                        warn!(
                            agent = %rec.def.id,
                            terminal = %stale,
                            exit_code = ?exit_code,
                            grace_secs = rec.def.lifecycle_policy.spawn_grace_secs,
                            "looping_agent_supervisor: the tab exited inside its spawn grace — \
                             treating it as a failed spawn and backing off before the respawn"
                        );
                        note_spawn_failure(&rec.def.id, now_ms);
                        return;
                    }
                }
            }
            let assignment = slot_assignment(&rec.def.id, effective.slots);
            let prompt =
                spawn_prompt(&rec.def, reason != SpawnReason::FirstSpawn, assignment).await;
            let focus = reason == SpawnReason::FirstSpawn;
            do_spawn(app, registry, &rec.def, prompt, focus, false).await;
        }
        Action::Nudge => {
            let Some((tid, session)) = &live else { return };
            match submit_nudge(session, &playbook::nudge_prompt(&rec.def.journal_path)) {
                Ok(()) => {
                    // The hold, if any, is over: the next one is news again.
                    if let Some(holds) = LAST_NUDGE_HOLD
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                    {
                        holds.remove(&rec.def.id);
                    }
                    info!(
                        agent = %rec.def.id,
                        terminal = %tid,
                        cycle = rec.runtime.cycles_since_relaunch + 1,
                        "looping_agent_supervisor: nudged next cycle"
                    );
                    registry.update_runtime(&rec.def.id, |rt| {
                        // No cycle is counted before the spawn's first
                        // transcript turn (D6); `observe_launch` counts the
                        // spawn's own cycle when that turn appears.
                        if rt.first_turn_seen_at_ms.is_some() {
                            rt.cycles_since_relaunch = rt.cycles_since_relaunch.saturating_add(1);
                        }
                        rt.last_cycle_started_at_ms = Some(now_ms);
                    });
                }
                Err(NudgeError::InputNotReady(why)) => {
                    if nudge_hold_is_news(&LAST_NUDGE_HOLD, &rec.def.id, &why, now_ms) {
                        warn!(
                            agent = %rec.def.id,
                            terminal = %tid,
                            reason = %why,
                            "looping_agent_supervisor: nudge held — the input area is not an \
                             empty prompt (retried every tick; logged when the reason changes)"
                        );
                    }
                }
                Err(NudgeError::Submit(e)) => warn!(
                    agent = %rec.def.id,
                    terminal = %tid,
                    error = %e,
                    "looping_agent_supervisor: nudge submit failed (will retry next tick)"
                ),
            }
        }
        Action::Relaunch(reason) => {
            let Some((tid, _)) = &live else { return };
            // The relaunch closes the live tab BEFORE the spawn: on a loaded
            // machine that would leave the agent down for as long as the load
            // lasts. Read the load first (no slot claimed) and keep the running tab
            // until a later tick finds the machine clear.
            if let Err(loaded) = crate::unattended_spawn_gate::load_precheck(
                crate::coord_drain_state::SpawnOrigin::LoopingAgent,
                "looping-agent terminal",
                &looping_agent_work_key(&rec.def.id),
            ) {
                info!(
                    agent = %rec.def.id,
                    terminal = %tid,
                    ?reason,
                    "looping_agent_supervisor: relaunch postponed, the running tab is kept — {}",
                    loaded.reason
                );
                return;
            }
            info!(
                agent = %rec.def.id,
                terminal = %tid,
                ?reason,
                cycles = rec.runtime.cycles_since_relaunch,
                "looping_agent_supervisor: relaunching fresh (kill + fresh --session-id + \
                 re-read journal)"
            );
            if let Some(tm) = app.try_state::<Arc<crate::terminal::TerminalManager>>() {
                if let Err(e) = tm.inner().close(tid) {
                    warn!(
                        agent = %rec.def.id,
                        terminal = %tid,
                        error = %e,
                        "looping_agent_supervisor: closing old tab failed — proceeding to respawn"
                    );
                }
            }
            let assignment = slot_assignment(&rec.def.id, effective.slots);
            let prompt = spawn_prompt(&rec.def, true, assignment).await;
            do_spawn(app, registry, &rec.def, prompt, false, true).await;
        }
    }
}

/// The drain deferral key for a looping agent — its registry id.
fn looping_agent_work_key(agent_id: &str) -> String {
    format!("looping_agent:{agent_id}")
}

/// PURE: the device-drain rewrite of one tick's action (plan
/// `2026-09-13-drained-runner-never-reaches-idle`, D6). While the drain defers
/// the looping-agent origin, every action that starts or continues work —
/// `Spawn`, `Relaunch`, `Nudge` — becomes `None`; the live tab, if any, is left
/// exactly as it is. Under `Allow` the action passes through untouched. A
/// displacement `Retire` passes either way: it stops work rather than starting
/// it (and in practice it is produced after this rewrite runs).
fn drain_rewrite(action: Action, drain: &crate::coord_drain_state::DrainGate) -> Action {
    if drain.allows() {
        return action;
    }
    match action {
        Action::Spawn(_) | Action::Relaunch(_) | Action::Nudge => Action::None,
        Action::None => Action::None,
        // Retiring STOPS work, which is what a drain wants.
        Action::Retire => Action::Retire,
    }
}

/// One tick's reading of the live grid.
#[derive(Debug, Clone, Copy, Default)]
struct GridProbe {
    /// Turn complete AND no dialog on screen ([`nudge_safe_idle`]): every
    /// action this unlocks types into the tab, and Enter on a dialog answers
    /// it (coord finding `9089767f`).
    idle: bool,
    context_low: bool,
    /// The raw turn-complete verdict, BEFORE the dialog veto. It gates only
    /// the actions that CLOSE the tab rather than type into it (the
    /// displacement retire, the D5 hand-over), so a tab stuck on a dialog can
    /// still be retired.
    quiescent: bool,
}

/// Observe idle/context-low on the live grid, through the ONE quiescence
/// debounce (`TerminalSession::idle_quiescence_probe`) — never nudge into a
/// frame that is still streaming. A `None` probe (the first read was not idle)
/// computes neither signal: this used to be a byte-for-byte copy of that
/// debounce, the last one left after the predicate itself was consolidated
/// into `looping_agent::idle`. All `false` when there is no live tab.
async fn probe_tab(
    def: &LoopingAgentDef,
    live: &Option<(String, Arc<crate::terminal::session::TerminalSession>)>,
) -> GridProbe {
    let Some((tid, session)) = live else {
        return GridProbe::default();
    };
    let Some(probe) = session
        .idle_quiescence_probe(IDLE_QUIESCENCE_DEBOUNCE)
        .await
    else {
        return GridProbe::default();
    };
    let (safe, dialog) = nudge_safe_idle(probe.idle, &probe.lines);
    log_dialog_transition(&def.id, tid, dialog);
    GridProbe {
        idle: safe,
        context_low: snapshot_context_low(
            &probe.lines,
            def.lifecycle_policy.context_low_threshold_pct,
        ),
        quiescent: probe.idle,
    }
}

/// PURE: fold the tick's drain read into the lease layer's lane observation
/// (plan `2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap`,
/// D5). `Drained` and `RoleClosed` are coord's KNOWN answers that the agent
/// lane is shut; `Unknown` is an unread state and must stay distinct, because
/// it may not release anything.
fn lane_obs(drain: &crate::coord_drain_state::DrainGate) -> lease::LaneObs {
    use crate::coord_drain_state::{DeferClass, DrainGate};
    match drain {
        DrainGate::Allow => lease::LaneObs::Open,
        DrainGate::Defer {
            class: DeferClass::Drained | DeferClass::RoleClosed,
            ..
        } => lease::LaneObs::Closed,
        DrainGate::Defer {
            class: DeferClass::Unknown,
            ..
        } => lease::LaneObs::Unknown,
    }
}

/// PURE: the two D5 fields of the tick's lease observation. `lane` is the
/// drain read's fold ([`lane_obs`]). `idle_past_grace` is the early probe's RAW
/// turn-complete verdict, not the dialog-vetoed `idle`: a hand-over closes the
/// tab and types nothing, like the displacement retire, so a tab parked on a
/// dialog still hands over. The probe is taken early only on a closed lane, so
/// on every other lane this is `false`.
fn closed_lane_fields(
    drain: &crate::coord_drain_state::DrainGate,
    early_probe: Option<GridProbe>,
    spawn_grace_elapsed: bool,
) -> (lease::LaneObs, bool) {
    let lane = lane_obs(drain);
    let idle = lane == lease::LaneObs::Closed && early_probe.is_some_and(|p| p.quiescent);
    (lane, idle && spawn_grace_elapsed)
}

/// PURE: whether this tick retires a tab that holds no slot on a closed lane
/// (D5). Only for an agent that is WANTED running — decide's rule (1): a
/// disabled agent's tab is never touched — and only on coord's authoritative
/// "not ours" ([`lease::LeaseTick::unslotted`]), never on a tick that could
/// not name a slot at all.
fn retire_unslotted_tab(running: bool, tick: &lease::LeaseTick, obs: &lease::LeaseTickObs) -> bool {
    running && lease::retire_unslotted_on_closed_lane(obs, tick.unslotted)
}

/// D5's second step: release the slot whose tab the Retire arm just closed.
/// The memo is cleared first so no later path in this process heartbeats a
/// slot we have given up. No orphan cooldown is set: what keeps this runner
/// from re-taking the slot — even while the closed tab still reads
/// `PendingRestore` — is [`lease::acquire_permitted`] refusing every walk on a
/// known-closed lane, and that refusal lifts the moment the lane reopens.
async fn release_handed_over_slot(app: &tauri::AppHandle, agent_id: &str) {
    let Some(slot) = clear_held_slot(agent_id) else {
        return;
    };
    let Some(machine_id) = app
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .map(|s| s.inner().machine_id())
    else {
        // Cannot name ourselves to coord; the lease lapses on its TTL, which
        // is still a hand-over, only slower.
        warn!(
            agent = %agent_id,
            resource_key = %slot.resource_key,
            "looping_agent_supervisor: no machine id to release the handed-over slot — it \
             lapses on its TTL instead"
        );
        return;
    };
    info!(
        agent = %agent_id,
        resource_key = %slot.resource_key,
        "looping_agent_supervisor: released the shepherd slot after retiring its idle tab on a \
         closed lane — a runner on an open device may take it"
    );
    crate::looping_agent_coord::release_slot(&slot.resource_key, &machine_id, agent_id).await;
}

/// Build the spawn prompt: the playbook + config + the one-cycle contract;
/// relaunches add the "read your journal and continue" framing.
///
/// Phase 8: the playbook is FETCHED FROM COORD at spawn
/// (`GET /coord/agent-playbook/:name`) so the versioned, web-edited document is
/// the source of truth. The runner-bundled `include_str!` copy remains the seed
/// and the offline fallback — resolved by the pure
/// [`playbook::resolve_playbook`], which is where the "blank body = absent"
/// and "unknown ref still yields a usable playbook" rules are pinned.
///
/// The fetch happens per spawn rather than per tick: spawns are rare (first
/// enable, relaunch, death-respawn) and each one is the exact moment the
/// freshest instructions matter, so there is nothing to cache.
async fn spawn_prompt(
    def: &LoopingAgentDef,
    is_relaunch: bool,
    assignment: Option<playbook::SlotAssignment>,
) -> String {
    let coord_body = crate::looping_agent_coord::fetch_playbook(&def.playbook_ref).await;
    if coord_body.is_none() {
        debug!(
            agent = %def.id,
            playbook_ref = %def.playbook_ref,
            "looping_agent_supervisor: no coord-served playbook — using the bundled fallback"
        );
    }
    let pb = playbook::resolve_playbook(coord_body.as_deref(), &def.playbook_ref);
    if is_relaunch {
        playbook::relaunch_prompt(pb, &def.journal_path, &def.repos, assignment)
    } else {
        playbook::initial_prompt(pb, &def.journal_path, &def.repos, assignment)
    }
}

/// The Shepherd slot this agent's tab is spawned under: the lease it holds and
/// the resolved slot count. `None` when no lease is held, which the spawn gate
/// (`gate_action`) normally makes unreachable; the prompt then tells the agent
/// every repo is its own rather than inventing a partition.
fn slot_assignment(agent_id: &str, slots: u32) -> Option<playbook::SlotAssignment> {
    held_slot_for(agent_id).map(|held| playbook::SlotAssignment {
        slot: held.slot,
        count: slots,
    })
}

/// Reconcile this agent's slot lease for one tick and report whether we hold
/// one. **The claim-first heart of Phase 8** (D3).
///
/// Lifecycle:
/// * Not running (disarmed / locally stopped) + we hold a lease → RELEASE it,
///   so a peer can fill the slot immediately instead of waiting out the TTL.
/// * Running + we hold a lease → first [`lease::hold_decision`] (plan
///   `2026-11-05-looping-agent-slot-lease-tracks-tab-liveness`): a slot above
///   a coord-lowered count is released and the walk re-run; a slot whose tab
///   has not been alive for the orphan grace is released and NOT re-walked
///   this tick. Otherwise HEARTBEAT: `stolen`/`not_held` drops it (coord's
///   authoritative answer); a transport error keeps it (see
///   `lease::still_held_after_heartbeat`).
/// * Running + no lease → ACQUIRE, if [`lease::acquire_permitted`] (a live
///   tab to adopt, or a tab this runner can spawn and is not cooling down
///   from an orphan release), walking the candidate slots in order. The FIRST
///   `claimed`/`renewed` is ours and is the permission to spawn. All slots
///   `held` → other live shepherds own them → we do nothing at all.
///
/// Reports `holds: true` only when this supervisor genuinely holds a slot.
/// Every "can't tell" path reports `false`, because the one thing that must
/// never happen is spawning on an assumption.
async fn reconcile_slot_lease(
    app: &tauri::AppHandle,
    rec: &LoopingAgentRecord,
    effective: &EffectiveDesired,
    obs: &lease::LeaseTickObs,
) -> lease::LeaseTick {
    const NOT_HELD: lease::LeaseTick = lease::LeaseTick::NOT_HELD;
    const HELD: lease::LeaseTick = lease::LeaseTick::HELD;
    let agent_id = &rec.def.id;

    // Identity needed to build the lease key. Missing either one means we
    // cannot name the slot — so we cannot hold it, so we must not spawn.
    // (A tenant-less runner is unpaired; a role-less agent has no fleet slot.)
    let Some(role) = role_for_agent(&rec.def.playbook_ref) else {
        clear_slot_holder_status(agent_id);
        return NOT_HELD;
    };
    let Some(tenant_id) = crate::fleet::resolve_tenant_id() else {
        clear_slot_holder_status(agent_id);
        debug!(
            agent = %agent_id,
            "looping_agent_supervisor: no tenant binding — cannot claim a slot lease, not spawning"
        );
        return NOT_HELD;
    };
    let Some(machine_id) = app
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .map(|s| s.inner().machine_id())
    else {
        clear_slot_holder_status(agent_id);
        return NOT_HELD;
    };

    let held = held_slot_for(agent_id);
    let claude_session_id = rec.runtime.claude_session_id.clone();

    // -- Clean stop: release what we hold. --
    if !effective.running {
        clear_last_orphan_release(agent_id);
        // A stopped agent observes no holder; the next Held logs at INFO again.
        forget_slot_holder(agent_id);
        if let Some(slot) = clear_held_slot(agent_id) {
            info!(
                agent = %agent_id,
                resource_key = %slot.resource_key,
                "looping_agent_supervisor: agent is no longer desired — releasing its slot lease"
            );
            crate::looping_agent_coord::release_slot(&slot.resource_key, &machine_id, agent_id)
                .await;
        }
        return NOT_HELD;
    }

    // -- Hold: keep it only while the tab backs it, then heartbeat it. --
    if let Some(mut slot) = held {
        if obs.proven_alive {
            slot.last_proven_alive_ms = Some(obs.now_ms);
            touch_held_slot(agent_id, |s| s.last_proven_alive_ms = Some(obs.now_ms));
        }
        match lease::hold_decision(slot.slot, slot.anchor_ms(), obs) {
            lease::HoldDecision::Release(reason) => {
                warn!(
                    agent = %agent_id,
                    resource_key = %slot.resource_key,
                    ?reason,
                    slot = slot.slot,
                    slots = obs.slots,
                    anchor_age_ms = obs.now_ms.saturating_sub(slot.anchor_ms()),
                    liveness = ?obs.liveness,
                    "looping_agent_supervisor: releasing the slot lease — it no longer licenses \
                     a live tab (TabNotAlive), is above coord's count (OutOfRange), or sits on a \
                     closed agent lane with no tab to retire (LaneClosed)"
                );
                clear_held_slot(agent_id);
                crate::looping_agent_coord::release_slot(&slot.resource_key, &machine_id, agent_id)
                    .await;
                match reason {
                    lease::ReleaseReason::TabNotAlive => {
                        // Never walk on the tick we gave a slot up: we would
                        // take back the slot we just released. The cooldown
                        // keeps us out of the race for one TTL after this.
                        set_last_orphan_release(agent_id, obs.now_ms);
                        return NOT_HELD;
                    }
                    // A closed lane: nothing here may use a slot, so no walk —
                    // and no cooldown either, so the first tick after the lane
                    // reopens may take one again.
                    lease::ReleaseReason::LaneClosed => return NOT_HELD,
                    // OutOfRange: a live tab may re-home onto a lower free slot.
                    lease::ReleaseReason::OutOfRange => {}
                }
            }
            lease::HoldDecision::HandOver => {
                // Keep the lease alive until the action stage has closed the
                // tab (which then releases it): if the close fails, the slot is
                // still ours and still backs a live tab.
                let outcome = crate::looping_agent_coord::heartbeat_slot(
                    &slot.resource_key,
                    &machine_id,
                    agent_id,
                    claude_session_id.as_deref(),
                )
                .await;
                if lease::still_held_after_heartbeat(&outcome) {
                    return lease::LeaseTick::HAND_OVER;
                }
                // Already lost: there is nothing left to hand over. This path
                // deliberately does not walk — the peer that took the slot runs
                // the shepherd, and re-adopting would only hand it back a tick
                // later. The now-unslotted tab is retired at idle by the action
                // stage (`LeaseTick::LOST` carries `unslotted`).
                log_lost_lease(
                    agent_id,
                    &slot.resource_key,
                    &machine_id,
                    &outcome,
                    " (before the lane-closed hand-over)",
                );
                forget_slot_holder_obs(&slot.resource_key);
                clear_held_slot(agent_id);
                return lease::LeaseTick::LOST;
            }
            lease::HoldDecision::Keep => {
                let outcome = crate::looping_agent_coord::heartbeat_slot(
                    &slot.resource_key,
                    &machine_id,
                    agent_id,
                    claude_session_id.as_deref(),
                )
                .await;
                if lease::still_held_after_heartbeat(&outcome) {
                    return HELD;
                }
                // Stolen / expired: another supervisor owns this slot now, or
                // nobody does. Drop our memo and fall through to the acquire
                // path — if a slot is genuinely free we take it, otherwise we do
                // nothing this tick.
                log_lost_lease(agent_id, &slot.resource_key, &machine_id, &outcome, "");
                forget_slot_holder_obs(&slot.resource_key);
                clear_held_slot(agent_id);
            }
        }
    }

    // -- Acquire: claim-first. The FIRST win is the permission to spawn. --
    //
    // Only for a slot this runner can use: to adopt a tab that is already
    // alive (not a spawn — no refusal governs it), or to spawn one it is
    // allowed and able to spawn, outside the cooldown after an orphan release.
    // A runner that cannot use a slot must not take one: it would starve the
    // rest of the fleet of a slot nothing fills.
    let last_orphan_release = last_orphan_release_for(agent_id);
    if !lease::acquire_permitted(obs, last_orphan_release) {
        let why = if lease::in_orphan_cooldown(obs.now_ms, last_orphan_release) {
            "cooling down after releasing a slot for a dead tab"
        } else {
            "cannot spawn (agent-registry refusal, device drain, or spawn backoff)"
        };
        clear_slot_holder_status(agent_id);
        debug!(
            agent = %agent_id,
            liveness = ?obs.liveness,
            "looping_agent_supervisor: no live tab to adopt and {why} — not acquiring a slot lease"
        );
        return NOT_HELD;
    }
    let keys: Vec<(u32, String)> = lease::candidate_slots(effective.slots, None)
        .into_iter()
        .map(|slot| {
            let key = lease::slot_resource_key(&tenant_id.to_string(), role, slot);
            (slot, key)
        })
        .collect();
    let machine = &machine_id;
    let session = claude_session_id.as_deref();
    walk_slots(
        agent_id,
        keys,
        obs.now_ms,
        obs.proven_alive,
        |key: String| async move {
            crate::looping_agent_coord::acquire_slot(&key, machine, agent_id, session).await
        },
        |key: String, holder: Option<SlotHolder>| async move {
            let obs = observe_slot_holder(&key, holder.as_ref(), tenant_id).await;
            let age_ms = i64::try_from(obs.observed_at.elapsed().as_millis()).unwrap_or(i64::MAX);
            let observed_at_unix_ms = chrono::Utc::now().timestamp_millis().saturating_sub(age_ms);
            SlotHolderView::from_observation(&key, &obs, &machine.to_string(), observed_at_unix_ms)
        },
    )
    .await
}

/// The acquire walk over `keys`, in order, stopping at the first slot taken or
/// unreachable. Coord's two calls are passed in (`acquire`, and `view_of` for a
/// Held slot's holder) so the walk's holder bookkeeping can be tested.
async fn walk_slots<A, AF, V, VF>(
    agent_id: &str,
    keys: Vec<(u32, String)>,
    now_ms: i64,
    proven_alive: bool,
    mut acquire: A,
    mut view_of: V,
) -> lease::LeaseTick
where
    A: FnMut(String) -> AF,
    AF: std::future::Future<Output = lease::AcquireOutcome>,
    V: FnMut(String, Option<SlotHolder>) -> VF,
    VF: std::future::Future<Output = SlotHolderView>,
{
    let mut outcomes: Vec<(u32, lease::AcquireOutcome)> = Vec::new();
    // Keys found Held this walk: a later `Unavailable` must not erase a holder
    // just observed, and the INFO memo is pruned to the keys walked.
    let mut walked_held: Vec<String> = Vec::new();
    for (slot, resource_key) in keys {
        let outcome = acquire(resource_key.clone()).await;
        let stop = match &outcome {
            _ if lease::spawn_permitted(&outcome) => {
                info!(
                    agent = %agent_id,
                    %resource_key,
                    "looping_agent_supervisor: acquired slot lease — spawn permitted"
                );
                forget_slot_holder_obs(&resource_key);
                set_held_slot(
                    agent_id,
                    HeldSlot {
                        slot,
                        resource_key: resource_key.clone(),
                        acquired_at_ms: now_ms,
                        last_proven_alive_ms: proven_alive.then_some(now_ms),
                    },
                );
                forget_slot_holder(agent_id);
                true
            }
            lease::AcquireOutcome::Held { holder } => {
                // FAIL-OPEN INVARIANT: the holder observation below is
                // INFORMATIONAL ONLY. It is never passed to
                // `lease::spawn_permitted` / `gate_action`, and it never changes
                // this arm's control flow — a Held slot stays held and we fall
                // through to "try the next slot" whatever the lookup says
                // (named, not-held-at-lookup, or failed).
                let view = view_of(resource_key.clone(), holder.clone()).await;
                match view.is_this_machine {
                    Some(true) => debug!(
                        agent = %agent_id,
                        %resource_key,
                        holder = %view.holder_label(),
                        "looping_agent_supervisor: slot held by another session on this machine — trying the next"
                    ),
                    Some(false) => debug!(
                        agent = %agent_id,
                        %resource_key,
                        holder = %view.holder_label(),
                        "looping_agent_supervisor: slot held by another runner — trying the next"
                    ),
                    None => debug!(
                        agent = %agent_id,
                        %resource_key,
                        holder = %view.holder_label(),
                        "looping_agent_supervisor: slot held by an unidentified holder — trying the next"
                    ),
                }
                note_slot_holder(agent_id, view);
                walked_held.push(resource_key.clone());
                false
            }
            lease::AcquireOutcome::Unavailable(e) => {
                // Coord unreachable is NOT a free slot. Stop walking (the rest
                // will fail identically) and spawn nothing.
                debug!(
                    agent = %agent_id,
                    %resource_key,
                    error = %e,
                    "looping_agent_supervisor: slot acquire unavailable — not spawning"
                );
                // A held slot 0 followed by an unreachable slot 1 still has
                // an observed holder to show.
                if !holder::walk_saw_held(&outcomes) {
                    clear_slot_holder_status(agent_id);
                }
                true
            }
            // `spawn_permitted` already covered Acquired.
            lease::AcquireOutcome::Acquired => unreachable!(),
        };
        outcomes.push((slot, outcome));
        if stop {
            break;
        }
    }
    // Every walked slot was Held: drop memo entries for keys no longer walked
    // (the slot count shrank), so a later regrowth logs again. A walk that was
    // cut short says nothing about the keys it never reached.
    if holder::walk_all_held(&outcomes) {
        prune_logged_holder_keys(agent_id, &walked_held);
    }
    lease::LeaseTick::walked(lease::walk_verdict(&outcomes))
}

/// Make the nudge gate observable. Without this a tab that is overdue for its
/// next cycle but never looks idle (a processing indicator or spinner glyph on
/// screen, no `❯` prompt row, or a dialog — see `looping_agent::idle` and
/// [`nudge_safe_idle`]) produces no log line at all, so "no further cycles"
/// cannot be told apart from "the agent is disabled".
///
/// Edge-triggered at info on any change of
/// `(running, tab_alive, idle, cadence_elapsed)` ([`tick_state_changed`]), plus a rate-limited warn
/// ([`stuck_idle_warn_due`]) once a probed tab has been held back by the idle
/// gate alone for a long time.
fn log_tick_state(
    agent_id: &str,
    input: &TickInput,
    probed: bool,
    overdue_ms: Option<i64>,
    cadence_secs: u64,
    now_ms: i64,
) {
    if let Some((running, tab_alive, idle, cadence_elapsed)) =
        tick_state_changed(&LAST_TICK_STATE, agent_id, input)
    {
        info!(
            agent = %agent_id,
            running,
            tab_alive,
            idle,
            cadence_elapsed,
            "looping_agent_supervisor: tick state changed"
        );
    }
    if stuck_idle_warn_due(
        &LAST_STUCK_IDLE_WARN,
        agent_id,
        input,
        probed,
        overdue_ms,
        now_ms,
    ) {
        warn!(
            agent = %agent_id,
            cadence_secs,
            overdue_secs = overdue_ms.map(|ms| ms / 1000),
            "looping_agent_supervisor: next cycle is overdue but the tab has not looked idle \
             (processing text / spinner on screen, no input prompt row, or a dialog) — \
             not nudging"
        );
    }
}

/// The agent's `(running, tab_alive, idle, cadence_elapsed)` when it differs
/// from the last tick's (recording it in `memo`), `None` when unchanged. A stopped agent is
/// recorded with `idle` and `cadence_elapsed` folded to `false`: `decide` never
/// acts on them, so their flips are not news.
#[allow(clippy::type_complexity)]
fn tick_state_changed(
    memo: &Mutex<Option<HashMap<String, (bool, bool, bool, bool)>>>,
    agent_id: &str,
    input: &TickInput,
) -> Option<(bool, bool, bool, bool)> {
    let running = input.enabled && input.desired_running;
    let state = (
        running,
        input.tab_alive,
        running && input.idle,
        running && input.cadence_elapsed,
    );
    let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if map.get(agent_id) == Some(&state) {
        return None;
    }
    map.insert(agent_id.to_string(), state);
    Some(state)
}

/// How long past its cadence the next cycle is: `now - (last start + cadence)`.
/// `None` when no cycle has started yet (the first cycle has no due time).
fn overdue_ms(
    now_ms: i64,
    last_cycle_started_at_ms: Option<i64>,
    cadence_secs: u64,
) -> Option<i64> {
    last_cycle_started_at_ms.map(|t| {
        now_ms
            .saturating_sub(t)
            .saturating_sub((cadence_secs as i64).saturating_mul(1000))
    })
}

/// Whether the "overdue but not idle" warning fires this tick.
///
/// Only on the exact branch where [`policy::decide`] withholds a nudge because
/// of `idle` alone (running, live tab past its spawn grace, cadence elapsed,
/// not idle), only for a tab whose grid was actually probed (a pending restore
/// reads `tab_alive` with nothing to probe), and only once the cycle is
/// [`STUCK_IDLE_WARN_EVERY_MS`] past due, so an ordinary turn that runs past
/// its cadence is not reported. At most once per that interval per agent; the
/// memo is cleared whenever the condition stops holding, so a new stuck
/// episode is reported on its own schedule.
fn stuck_idle_warn_due(
    memo: &Mutex<Option<HashMap<String, i64>>>,
    agent_id: &str,
    input: &TickInput,
    probed: bool,
    overdue_ms: Option<i64>,
    now_ms: i64,
) -> bool {
    let idle_gate_holds = input.enabled
        && input.desired_running
        && input.tab_alive
        && input.spawn_grace_elapsed
        && input.cadence_elapsed
        && !input.idle;
    let long_overdue = overdue_ms.is_some_and(|ms| ms >= STUCK_IDLE_WARN_EVERY_MS);
    let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if !(idle_gate_holds && probed && long_overdue) {
        map.remove(agent_id);
        return false;
    }
    let due = map
        .get(agent_id)
        // A wall clock stepped backwards re-arms rather than silencing.
        .is_none_or(|at| now_ms < *at || now_ms - *at >= STUCK_IDLE_WARN_EVERY_MS);
    if due {
        map.insert(agent_id.to_string(), now_ms);
    }
    due
}

/// Edge-triggered posture logging: emit a line only when an agent's effective
/// posture CHANGES, never once per 5s tick.
fn log_posture_transition(agent_id: &str, effective: &EffectiveDesired) {
    let mut guard = LAST_POSTURE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let now = (effective.running, effective.slots, effective.source);
    if map.get(agent_id) == Some(&now) {
        return;
    }
    map.insert(agent_id.to_string(), now);
    info!(
        agent = %agent_id,
        running = effective.running,
        slots = effective.slots,
        source = ?effective.source,
        "looping_agent_supervisor: effective desired state changed"
    );
}

/// Whether the agent's spawn-failure backoff window has elapsed.
fn spawn_backoff_elapsed(agent_id: &str, now_ms: i64) -> bool {
    let guard = SPAWN_FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref().and_then(|m| m.get(agent_id)) {
        Some((_, next_attempt_ms)) => now_ms >= *next_attempt_ms,
        None => true,
    }
}

/// Record a spawn failure: bump the streak and schedule the next attempt via
/// the pure escalating backoff.
fn note_spawn_failure(agent_id: &str, now_ms: i64) {
    let mut guard = SPAWN_FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let failures = map
        .get(agent_id)
        .map(|(f, _)| *f)
        .unwrap_or(0)
        .saturating_add(1);
    let delay_ms = (policy::spawn_backoff_secs(failures) as i64).saturating_mul(1000);
    map.insert(
        agent_id.to_string(),
        (failures, now_ms.saturating_add(delay_ms)),
    );
}

/// Clear an agent's spawn-failure streak (a spawn proved itself: its tab is
/// still running past the spawn grace).
fn clear_spawn_failures(agent_id: &str) {
    let mut guard = SPAWN_FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(agent_id);
    }
}

/// The transcript probe's last answer per agent: `agent_id -> (claude_session_id,
/// probe started at, transcript found)`. Written by the off-tick probe ONLY;
/// read and applied on the tick thread, which is the one writer of the
/// registry (its persist is not serialized against a second writer).
type ProbeResults = HashMap<String, (String, i64, bool)>;
static TRANSCRIPT_PROBE_RESULT: Mutex<Option<ProbeResults>> = Mutex::new(None);

/// `agent_id -> claude_session_id` whose death before its first transcript turn
/// has already been charged to the spawn-failure backoff (see
/// [`hold_respawn_of_unstarted_launch`]).
static DEATH_NOTED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Observe whether the current spawn has written its first transcript turn,
/// and report it `spawn_stalled` once when it has not within the grace window
/// (plan `2026-10-28-merge-shepherd-slot-is-won-by-any-runner-regardless-of-role-or-load`
/// D6).
///
/// Runs on the tick thread. It first APPLIES the last probe's answer: a
/// sighting is recorded durably (`first_turn_seen_at_ms`), counts the spawn's
/// own cycle, and clears the spawn-failure streak, because only a session that
/// actually started proves the spawn healthy. A miss is reported
/// `spawn_stalled` only when the probe itself started after the grace window
/// had passed, so a transcript that appears late in the window is not
/// misreported. It then starts the next probe, off the tick path, at most once
/// per [`TRANSCRIPT_PROBE_INTERVAL_MS`], and only while a live tab exists and
/// the turn has not been seen.
///
/// Returns `true` when it applied a sighting THIS tick, which the tick-start
/// snapshot the caller still holds does not reflect.
fn observe_launch(
    app: &tauri::AppHandle,
    registry: &Arc<LoopingAgentRegistry>,
    rec: &LoopingAgentRecord,
    tab_live: bool,
    now_ms: i64,
) -> bool {
    let rt = &rec.runtime;
    let Some(csid) = rt.claude_session_id.clone() else {
        return false;
    };
    if rt.last_spawn_at_ms.is_none() || rt.first_turn_seen_at_ms.is_some() {
        return false;
    }

    let answer = {
        let mut guard = TRANSCRIPT_PROBE_RESULT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get_or_insert_with(HashMap::new)
            .remove(&rec.def.id)
            .filter(|(probed, _, _)| *probed == csid)
    };
    if let Some((_, probe_started_ms, found)) = answer {
        if found {
            registry.update_runtime(&rec.def.id, |rt| {
                // Only for the spawn that was probed: a relaunch has a new id.
                if rt.claude_session_id.as_deref() == Some(csid.as_str())
                    && rt.first_turn_seen_at_ms.is_none()
                {
                    rt.first_turn_seen_at_ms = Some(now_ms);
                    // The spawn prompt's own cycle, counted now that it ran.
                    // `max`, not `+1`: an agent spawned by a build that still
                    // counted it at spawn already holds it.
                    rt.cycles_since_relaunch = rt.cycles_since_relaunch.max(1);
                }
            });
            clear_spawn_failures(&rec.def.id);
            info!(
                agent = %rec.def.id,
                claude_session = %csid,
                "looping_agent_supervisor: first transcript turn observed — launch started"
            );
            return true;
        }
        // A launch whose tab is gone is dead, not stalled; the sighting above is
        // still applied first, so a launch that started and then died is not
        // charged as one that never started.
        if !tab_live {
            return false;
        }
        if policy::spawn_stalled(
            probe_started_ms,
            rt.last_spawn_at_ms,
            rec.def.lifecycle_policy.spawn_grace_secs,
            false,
        ) {
            let first_report = {
                let mut guard = STALL_WARNED.lock().unwrap_or_else(|e| e.into_inner());
                let warned = guard.get_or_insert_with(HashMap::new);
                warned.insert(rec.def.id.clone(), csid.clone()).as_deref() != Some(csid.as_str())
            };
            if first_report {
                report_spawn_stalled(app, rec, &csid, now_ms);
            }
        }
    }

    if !tab_live {
        return false;
    }
    {
        let mut guard = LAST_TRANSCRIPT_PROBE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let last = guard.get_or_insert_with(HashMap::new);
        if let Some(t) = last.get(&rec.def.id) {
            if now_ms.saturating_sub(*t) < TRANSCRIPT_PROBE_INTERVAL_MS {
                return false;
            }
        }
        last.insert(rec.def.id.clone(), now_ms);
    }

    // Also look in the config dir the session was pinned to, in case it is
    // not one the machine-wide sweep finds — otherwise the sighting, and with
    // it the backoff reset, would never come.
    let also_in = app
        .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        .and_then(|s| s.inner().get(&csid))
        .and_then(|l| l.config_dir)
        .map(std::path::PathBuf::from);
    let agent_id = rec.def.id.clone();
    spawn_blocking_tracked(move || {
        let found =
            crate::terminal::transcript::find_transcript_by_session_id(also_in.as_deref(), &csid)
                .is_some();
        let mut guard = TRANSCRIPT_PROBE_RESULT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get_or_insert_with(HashMap::new)
            .insert(agent_id, (csid, now_ms, found));
    });
    false
}

/// Report a looping-agent launch that has written no transcript turn inside
/// its grace window, as the runner's existing `spawn_stalled` body. The
/// `warn!` is the deliverable: a local structured line that answers "why did
/// this launch hang?" on any box, with the trust precondition beside it.
fn report_spawn_stalled(
    app: &tauri::AppHandle,
    rec: &LoopingAgentRecord,
    claude_session_id: &str,
    now_ms: i64,
) {
    let home = agent_home_dir(&rec.def.id);
    // The lifecycle record carries the config dir the session was pinned to;
    // `evaluate`'s `account` is a config-dir pin, so the record's display
    // label is NOT passed as one.
    let config_dir = app
        .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
        .and_then(|s| s.inner().get(claude_session_id))
        .and_then(|l| l.config_dir);
    let pre = crate::claude_session::spawn_preconditions::SpawnPreconditions::evaluate(
        &home.to_string_lossy(),
        None,
        config_dir.as_deref(),
        "looping_agent_lifecycle_record",
    );
    let silent = std::time::Duration::from_millis(
        u64::try_from(now_ms.saturating_sub(rec.runtime.last_spawn_at_ms.unwrap_or(now_ms)))
            .unwrap_or(0),
    );
    let body = SpawnStalledBody::new(&pre, silent, None);
    warn!(
        agent = %rec.def.id,
        claude_session = %claude_session_id,
        phase = body.phase,
        silent_secs = body.silent_secs,
        cwd = %body.preconditions.cwd,
        project_key = body.preconditions.project_key.as_deref().unwrap_or("<underivable>"),
        account_config_dir = body.preconditions.account_config_dir.as_deref().unwrap_or("<ambient>"),
        config_dir_source = %body.preconditions.config_dir_source,
        trust = body.preconditions.trust.label(),
        trust_detail = ?body.preconditions.trust,
        "looping_agent_supervisor: spawn_stalled — no transcript turn within the spawn grace \
         window; no cycle is counted until one appears (the tab may be waiting on a Claude \
         Code dialog). Reported only."
    );
}

/// Whether a death respawn must WAIT one backoff step first (D6).
///
/// A launch that died before its first transcript turn never started a
/// session, so it is a spawn failure in all but name. Without this, an exited
/// tab resolving `Dead` would be respawned on every 5 s tick by a `claude`
/// that keeps dying at startup. The first time such a death is seen it is
/// charged to the spawn-failure backoff (30 s doubling to 900 s) and the
/// respawn is held; once the backoff lets the policy decide `DeathRespawn`
/// again, the same death is not charged twice and the respawn proceeds. A
/// launch that did start (`first_turn_seen_at_ms` set) respawns at once, as
/// before.
fn hold_respawn_of_unstarted_launch(rec: &LoopingAgentRecord, now_ms: i64) -> bool {
    if rec.runtime.first_turn_seen_at_ms.is_some() {
        return false;
    }
    let Some(csid) = rec.runtime.claude_session_id.as_deref() else {
        return false;
    };
    let newly_noted = {
        let mut guard = DEATH_NOTED.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get_or_insert_with(HashMap::new)
            .insert(rec.def.id.clone(), csid.to_string())
            .as_deref()
            != Some(csid)
    };
    if newly_noted {
        note_spawn_failure(&rec.def.id, now_ms);
    }
    newly_noted
}

/// Spawn the agent's visible docked tab — a thin composition of the
/// `run_continuation_terminal` recipe (see the module doc). On success,
/// records the fresh terminal + pinned claude-session ids and resets the
/// cycle counter to 0 (the spawn's own cycle is counted at its first
/// transcript turn, `observe_launch`); on failure, notes the failure for the
/// escalating backoff.
async fn do_spawn(
    app: &tauri::AppHandle,
    registry: &Arc<LoopingAgentRegistry>,
    def: &LoopingAgentDef,
    prompt: String,
    focus: bool,
    is_relaunch: bool,
) {
    let now_ms = chrono::Utc::now().timestamp_millis();

    // Agent-registry backstop. `supervise_one` folds the decision into the
    // posture so a refusal never reaches here in the normal path; this covers
    // any other caller. A refusal is deliberately NOT recorded as a spawn
    // failure — authorization is a standing decision, not a transient fault,
    // and feeding it into the escalating backoff would misreport it as a
    // broken agent.
    let authz = crate::agent_authorization::authorize_spawn(
        Some(&def.name),
        crate::agent_authorization::SpawnPath::StandingContinuation,
        crate::agent_authorization::DrainAdmission::work(
            crate::coord_drain_state::SpawnOrigin::LoopingAgent,
            looping_agent_work_key(&def.id),
        ),
    )
    .await;
    if !authz.allows_spawn() {
        warn!(
            agent = %def.id,
            decision = authz.label(),
            "looping_agent_supervisor: spawn refused by the agent registry: {}",
            authz.reason().unwrap_or("no reason recorded")
        );
        return;
    }
    if let crate::agent_authorization::SpawnDecision::Warn { reason } = &authz {
        warn!(
            agent = %def.id,
            "looping_agent_supervisor: spawning under a warn_proceed disposition: {reason}"
        );
    }

    match spawn_looping_agent_terminal(app, def, prompt).await {
        Ok((terminal_id, claude_session_id)) => {
            info!(
                agent = %def.id,
                terminal = %terminal_id,
                claude_session = %claude_session_id,
                "looping_agent_supervisor: spawned visible looping-agent tab"
            );
            // The failure streak is NOT cleared here: a PTY that started is not
            // a session that started. `observe_launch` clears it at the first
            // transcript turn (D6), so a `claude` that dies at startup keeps
            // backing off instead of respawning every tick.
            registry.update_runtime(&def.id, |rt| {
                rt.terminal_id = Some(terminal_id.clone());
                rt.claude_session_id = Some(claude_session_id.clone());
                // No cycle is counted until the session's first transcript turn
                // is observed (D6): a launch that hangs (on the trust prompt,
                // say) must never read as progress. `observe_launch` counts it
                // to 1 when that turn appears.
                rt.cycles_since_relaunch = 0;
                rt.first_turn_seen_at_ms = None;
                rt.last_spawn_at_ms = Some(now_ms);
                rt.last_cycle_started_at_ms = Some(now_ms);
                if is_relaunch {
                    rt.relaunch_count = rt.relaunch_count.saturating_add(1);
                }
            });
            if focus {
                // First-ever spawn (operator just enabled it): surface the tab.
                // Relaunches/respawns deliberately do NOT yank focus.
                crate::agent_runtime::emit_terminal_focus_request(
                    app,
                    &terminal_id,
                    crate::coord_drain_state::SpawnOrigin::LoopingAgent,
                );
            }
        }
        Err(e) if e.starts_with(crate::resource_guard::CRITICAL_REFUSAL_PREFIX) => {
            // The spawn-time resource guard refused (plan
            // `2026-08-07-runner-resource-guard-and-session-protection` §Part D).
            // Deliberately NOT recorded as a spawn failure, for the same reason
            // the registry-authorization refusal above is not: this is a POLICY
            // VERDICT on the machine's headroom, not evidence of a broken agent.
            // Feeding it into the escalating backoff (30 s doubling to a 900 s
            // cap) would misreport it and, worse, would keep the agent down for
            // up to 15 minutes AFTER the box recovered — the supervisor
            // re-evaluates every tick, so leaving the streak untouched is what
            // makes "as soon as there is commit to spare" true. Nothing hammers
            // the machine either: the next tick re-probes and gets refused again
            // for as long as the box is still under the critical floor.
            warn!(
                agent = %def.id,
                error = %e,
                "looping_agent_supervisor: spawn refused by the resource guard — \
                 retrying on the next tick, no backoff"
            );
        }
        Err(e) if crate::unattended_spawn_gate::is_machine_loaded_refusal(&e) => {
            // The unattended spawn gate deferred the spawn (the machine reads WARN
            // or CRITICAL, or other unattended spawns are queued ahead). Same
            // treatment as the resource-guard refusal above and for the same
            // reason: a verdict on the machine, retried on the next tick with no
            // backoff, the agent's queue ticket kept.
            info!(
                agent = %def.id,
                error = %e,
                "looping_agent_supervisor: spawn deferred by the unattended spawn gate — \
                 retrying on the next tick, no backoff"
            );
        }
        Err(e) if crate::claude_session::trust_gate::is_spawn_blocked_refusal(&e) => {
            // The trust gate refused: workspace trust for the agent's home dir
            // could not be DERIVED for the pinned account and the tenant's
            // autonomy dial forbids minting it. Since the looping-agent home is
            // in the trust scope (coord finding `9089767f`) and is never a git
            // worktree, the derivation conjuncts always fail there, so the DIAL
            // alone decides: `proceed` mints (stamped runner-minted), anything
            // stricter refuses.
            //
            // A policy verdict, not a broken agent. When the dial was READ it is
            // a STANDING verdict — the conjuncts and the dial do not change
            // between ticks — so it takes the backoff; what changes it is an
            // operator trusting the directory for that account, or the dial
            // moving. When the dial could NOT be read the refusal is a failed
            // coord read, not a verdict, and takes no backoff
            // ([`trust_refusal_backs_off`]) — the next tick re-asks, exactly as
            // the resource-guard refusal does.
            if trust_refusal_backs_off(&e) {
                warn!(
                    agent = %def.id,
                    error = %e,
                    "looping_agent_supervisor: spawn refused by the workspace-trust gate — \
                     a policy verdict, backing off; trust the agent's home dir for the pinned \
                     account or move the tenant's autonomy dial"
                );
                note_spawn_failure(&def.id, now_ms);
            } else {
                warn!(
                    agent = %def.id,
                    error = %e,
                    "looping_agent_supervisor: spawn refused by the workspace-trust gate \
                     because the tenant's autonomy dial could not be read — retrying on the \
                     next tick, no backoff"
                );
            }
        }
        Err(e) => {
            warn!(
                agent = %def.id,
                error = %e,
                "looping_agent_supervisor: spawn failed — backing off"
            );
            note_spawn_failure(&def.id, now_ms);
        }
    }
}

/// The spawn recipe itself (mirrors `run_condition_check_terminal`, which is
/// the minimal sibling of `run_continuation_terminal`): visible docked tab,
/// interactive `claude` as the PTY child with the prompt as the trailing
/// positional argv, pinned `--session-id`, best-account pinning with the
/// fail-loud no-credential guard, page spreading, durable lifecycle capture,
/// coord-MCP + fleet slash-command provisioning into the agent's home dir.
async fn spawn_looping_agent_terminal(
    app: &tauri::AppHandle,
    def: &LoopingAgentDef,
    prompt: String,
) -> Result<(String, String), String> {
    // Last-mile agent-registry gate (Phase 4c). `do_spawn` already checked,
    // but this fn IS the spawn recipe — any future caller reaching it directly
    // must not bypass the standing opt-in. The decision is served from the
    // module's TTL cache, so the second check costs no extra coord round-trip.
    let authz = crate::agent_authorization::authorize_spawn(
        Some(&def.name),
        crate::agent_authorization::SpawnPath::StandingContinuation,
        crate::agent_authorization::DrainAdmission::work(
            crate::coord_drain_state::SpawnOrigin::LoopingAgent,
            looping_agent_work_key(&def.id),
        ),
    )
    .await;
    if let Some(refusal) = authz.refusal() {
        return Err(refusal);
    }

    // Spawn-time resource gate, EARLY-OUT arm — the same pre-check
    // `commands::terminal::terminal_create` runs, for the same reason and one
    // extra one. Below the critical floor the PTY seam will refuse this spawn
    // anyway; without this, every refused attempt would first create the agent's
    // home dir, rewrite its coord-MCP + fleet-command provisioning and probe the
    // Claude accounts. That matters here specifically because `do_spawn` does
    // NOT put a resource refusal into the escalating backoff (a policy verdict is
    // not a broken agent), so the supervisor re-attempts on EVERY tick while the
    // box is starved. Retrying every tick is what makes the agent restart the
    // moment there is commit to spare; this is what keeps that retry cheap.
    crate::resource_guard::precheck_spawn("looping-agent session", false)?;
    // The unattended spawn gate's load-only pre-check, beside the resource
    // guard's: on a loaded machine the gate below would only defer, so defer
    // before the home dir, the provisioning, the binary and account resolution,
    // the served-corpus probe and the dial warm — none of it redone every tick
    // while the machine stays loaded. Claims no slot; `do_spawn` does not back
    // off for it.
    crate::unattended_spawn_gate::load_precheck(
        crate::coord_drain_state::SpawnOrigin::LoopingAgent,
        "looping-agent terminal",
        &looping_agent_work_key(&def.id),
    )
    .map_err(|loaded| loaded.refusal_text())?;

    let terminal_manager = app
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|s| s.inner().clone())
        .ok_or_else(|| "TerminalManager state not managed".to_string())?;
    let session_registry = app
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .map(|s| s.inner().clone())
        .ok_or_else(|| "SessionRegistry state not managed".to_string())?;

    // The agent's private home dir is its cwd + provisioning target + journal
    // home (see `agent_home_dir`).
    let home = agent_home_dir(&def.id);
    std::fs::create_dir_all(&home)
        .map_err(|e| format!("failed to create agent home {}: {e}", home.display()))?;
    let workdir = home.to_string_lossy().to_string();

    // Coord MCP + fleet slash commands, same as gate continuations. The
    // actually-bound API port comes from AppState (fail-closed `None` writes
    // a degraded breadcrumb instead of a dead proxy config — the F1 lesson).
    let bound_port = app
        .try_state::<Arc<crate::commands::AppState>>()
        .map(|s| crate::mcp::types::runner_api_port(s.inner()));
    // The per-session provisioning OUTCOME, captured rather than discarded: the
    // briefing built below gates its memory clause on what THIS session was
    // actually given (plan
    // `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`).
    // Provisioning runs before the render here, so the honest value is available.
    let coord_mcp =
        crate::coord_mcp::provision_coord_mcp_for_session_off_worker(&workdir, bound_port, None)
            .await;
    // The fleet pair runs on the blocking pool: each pass joins a registry fetch
    // and polls a `git ls-files` child (plan
    // 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap, D2).
    {
        let wd = workdir.clone();
        crate::spawn_off_worker::run_provisioning_off_worker(&workdir, move || {
            crate::fleet_commands::provision_fleet_commands_for_session(&wd);
            crate::fleet_skills::provision_fleet_skills_for_session(&wd);
        })
        .await;
    }
    {
        // Off the async worker: the ownership probe may run git per destination.
        let wd = workdir.clone();
        let _ = spawn_blocking_tracked(move || {
            crate::agent_runtime::provision_agent_definitions_recorded(&wd)
        })
        .await;
    }

    // Interactive `claude` argv with the prompt as the trailing positional
    // arg (the proven continuation recipe — flags before prompt, `--`
    // terminator, fresh pinned session id per spawn attempt). The canonical
    // runner-context briefing rides `--append-system-prompt` (same as gate
    // continuations); the playbook itself goes in the visible initial prompt
    // so it lives in scrollback and is re-sent verbatim on every fresh
    // relaunch — UNLESS it would push the command line past the budget (the
    // Merge Shepherd's playbook does: os error 206 on Windows, finding
    // 5ee03a46), in which case the builder writes it to a file and the
    // positional prompt points the session at it
    // (`spawn_prompt::fit_argv_to_command_line`).
    //
    // The ABSOLUTE binary, as the gate-continuation twin in `agent_runtime`
    // resolves it: this argv is the PTY child's program (direct
    // `CreateProcessW`, no `cmd.exe /c`), and a bare `claude` PATH-searched in
    // the child's env — identity-shim dir prepended — lands on the
    // extensionless shim script and fails with os error 193. Same defect that
    // lost three account-migration respawns on 2026-09-18.
    let claude_bin = spawn_blocking_tracked(crate::agent_runtime::resolve_claude_bin)
        .await
        .unwrap_or_else(|_| crate::agent_runtime::claude_bin_path());
    let pinned_session_id = uuid::Uuid::new_v4().to_string();

    // Account selection (fail-loud): never spawn a `claude` that dies
    // instantly with a 401 under a quota-exhausted/unauthenticated default.
    // Resolved BEFORE the argv build so its per-account launch command can layer
    // into the shared launch seam.
    // The account is this spawn's OWN pick, never the shared resolved dir read
    // back after it (a sibling's pick may have rewritten it in between).
    let selected_config_dir = crate::agent_runtime::resolve_account_for_spawn(None)
        .await
        .dir;
    let launch_cfg =
        crate::session::launch_spec::LaunchConfig::from_settings(selected_config_dir.as_deref());
    // The briefing, composed with the session tenant's cached policy body into
    // one `--append-system-prompt-file` when that cache exists, inline otherwise
    // (plan `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`).
    // WHOSE body: the tenant a new session in `workdir` resolves to — a stated
    // tenant only (plan
    // `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
    // Design §6).
    let policy_tenant =
        crate::mcp::policy_tenant::new_session_policy_tenant(std::path::Path::new(&workdir)).await;
    let prompt_carrier = crate::session::spawn_prompt::resolve_system_prompt_carrier(
        Some(crate::terminal::runner_context(
            crate::terminal::spawn_seam_api_port(),
            coord_mcp,
            &crate::served_corpus::probe_async(workdir.as_str()).await,
        )),
        policy_tenant,
    );
    // Carried to the child env by the capture hint below; from the SAME
    // carrier the argv uses.
    let policy_delivery = prompt_carrier.as_ref().and_then(|c| c.policy_delivery());
    // One string for `--name`, the tab title and the trailer file.
    let spawn_name =
        crate::session::launch_spec::sanitize_session_name(&format!("loop-{}", def.name));
    let tab_title = spawn_name.clone().unwrap_or_else(|| def.name.clone());
    let argv = crate::agent_runtime::build_continuation_claude_command(
        claude_bin,
        &pinned_session_id,
        spawn_name.as_deref(),
        Vec::new(),
        prompt,
        prompt_carrier,
        // Direct exec — no identity shim in the chain to append `--settings`,
        // so the hook carrier has to be spelled out here or this session runs
        // with no SessionStart/PreCompact/Stop hook at all.
        crate::session::claude_hook::direct_spawn_settings_args(),
        &launch_cfg,
        None,
        None,
    );
    // Withheld when an operator template adds a replacement prompt.
    let policy_delivery =
        crate::session::spawn_prompt::delivery_unless_replacement(policy_delivery, &argv);
    let command = Some(argv);

    if selected_config_dir.is_none()
        && !crate::ai_provider::oauth_refresh::default_location_has_valid_credentials()
    {
        let instance = crate::instance::instance_name().unwrap_or_else(|| "primary".to_string());
        return Err(format!(
            "no authenticated Claude account on this runner — run /login (instance={instance})"
        ));
    }

    // Looping agents (the Merge Shepherd among them) share the stewards'
    // `stewards-<n>` pages (see `terminal::spawn_pages`), under the
    // restore-aware loads of `terminal::page_placement`.
    let placement = crate::terminal::spawn_pages::place(
        crate::terminal::spawn_pages::SpawnGroup::Steward,
        || {
            crate::terminal::page_placement::page_loads(
                &terminal_manager,
                crate::terminal::page_placement::lifecycle_store(app).as_deref(),
            )
        },
    );
    let target_page = placement.page_id().to_string();

    let capture_hint = crate::commands::terminal::SessionCaptureHint {
        config_dir: selected_config_dir,
        working_dir: workdir.clone(),
        title: tab_title.clone(),
        spawn_name: spawn_name.clone(),
        page_id: Some(target_page.clone()),
        claude_session_id: Some(pinned_session_id.clone()),
        zone_index: None,
        // Autonomous agent → pin the agent git identity on the PTY.
        inject_agent_git_identity: true,
        // A looping agent is not a gate continuation — no gate to report to.
        gate_identity: None,
        // No coord parent; the row is keyed by the id this agent runs under so
        // its own `coord_report_status` resolves it.
        coord_lineage: Some(
            crate::commands::terminal::CoordSessionLineage::for_pinned_session(&pinned_session_id),
        ),
        // From the SAME carrier the argv above was built from.
        policy_delivery,
        spawn_origin: crate::coord_drain_state::SpawnOrigin::LoopingAgent,
    };

    // The PTY seam derives workspace trust for `selected_config_dir` through
    // the trust gate's sync door; warm the dial from this async context so the
    // first spawn after a runner start is not decided by a cold cache. Before the
    // gate below, so nothing slow sits between its release and the PTY.
    crate::claude_session::trust_gate::warm_dial().await;

    // Unattended spawn gate (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box,
    // D1), immediately before the PTY opens. DECIDE-ONCE, never a hold: this runs
    // on the supervisor's serial tick, the only thing renewing slot leases, so a
    // hold here could let a lease expire and a peer runner take the slot (the
    // #1025 double spawn). It waits inline at most ONE spacing (3 s, far below
    // the 120 s lease TTL) — enough for the key's kept ticket to take the next
    // slot ahead of a draining backlog instead of deferring on every tick until
    // the backlog is gone. A loaded machine, or a longer queue, is a deferral the
    // next tick retries with the key's place kept; `do_spawn` does not back off
    // for it.
    let unattended_slot = crate::unattended_spawn_gate::admit_or_defer(
        crate::coord_drain_state::SpawnOrigin::LoopingAgent,
        "looping-agent terminal",
        &looping_agent_work_key(&def.id),
        crate::unattended_spawn_gate::UNATTENDED_SPAWN_SPACING,
    )
    .await
    .map_err(|loaded| loaded.refusal_text())?;

    // Synchronous create, run on the blocking pool so it does not hold an async
    // worker for its duration (plan
    // 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap, D2).
    let (tm, sr, create_app) = (terminal_manager, session_registry, app.clone());
    let (topic, repo) = (
        Some(format!("looping-agent:{}", def.id)),
        def.repos.first().cloned(),
    );
    // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-per-device-
    // session-load, Phase 4): the instant before the terminal exists. Taken
    // before the off-worker create closure; the stamp below runs after it.
    let spawn_since = crate::session::run_record_emitter::spawn_clock_ms();
    let created = crate::spawn_off_worker::run_terminal_create_off_worker(move || {
        crate::commands::terminal::create_tracked_terminal_session_backend(
            &tm,
            &sr,
            create_app,
            tab_title,
            workdir,
            None,
            topic,
            repo,
            command,
            None,
            capture_hint,
            Some(target_page),
            // UNATTENDED spawn — respect the critical floor. A looping agent is
            // by construction the one caller that will ask again: the supervisor
            // re-evaluates its definitions on every tick, so a refusal now is a
            // deferral, not a cancellation. `do_spawn` classifies the refusal by
            // its `resource_guard:critical:` prefix and does NOT feed it to
            // `note_spawn_failure`, so the agent restarts on the first tick after
            // the box has commit to spare rather than sitting out an escalating
            // backoff it did nothing to earn — a resource verdict is not a broken
            // agent. (Without that arm the refusal would land in the generic
            // `Err` arm and the fifth one would delay the restart by up to
            // 15 minutes past recovery.) Overriding here would instead let a loop
            // hammer a starved machine with new `claude` processes indefinitely —
            // the exact shape of the 2026-08-06→07 incident.
            false,
        )
    })
    .await;
    // Listed by the manager now (or failed): the reservation would double-count.
    placement.release();
    // No PTY opened (that CRITICAL refusal among the causes): give the gate's
    // slot back, so the next unattended spawn is not paced behind it.
    let (terminal_id, _coord_session) = created.inspect_err(|_| unattended_slot.refund())?;
    // Run ledger: a looping agent's (re)launch; the agent's name is its kind.
    crate::session::run_record_emitter::stamp_spawn_facts(
        app,
        &terminal_id,
        crate::session::run_record_emitter::SpawnFacts::new(
            crate::coord_drain_state::SpawnOrigin::LoopingAgent,
        )
        .spawn_kind("looping_agent")
        .skill(crate::session::run_record_emitter::valid_first_command(
            &def.name,
        )),
        spawn_since,
    );
    Ok((terminal_id, pinned_session_id))
}

// ---------------------------------------------------------------------------
// Status snapshot (consumed by the control-surface commands)
// ---------------------------------------------------------------------------

/// Wire status for one looping agent: the durable record plus live
/// observations.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoopingAgentStatus {
    #[serde(flatten)]
    pub record: LoopingAgentRecord,
    /// A live tab is currently hosting (or being boot-restored for) this
    /// agent.
    pub tab_alive: bool,
    /// Rendered-grid idle read (`None` when there is no live tab). Single
    /// read, no quiescence debounce — status is observational.
    pub idle: Option<bool>,
    /// The dialog marker on screen, if any: says WHY a tab reads
    /// `idle: false` when a Claude Code dialog is waiting to be answered.
    /// Read together with `idle`, which says whether the grid was read at
    /// all:
    /// - `idle: None` (so `dialog: None`): no live tab, nothing was read.
    /// - `idle: Some(_)`, `dialog: None`: the grid was checked and shows no
    ///   dialog.
    /// - `dialog: Some(m)`: dialog marker `m` is on screen, whether or not
    ///   the grid also reads busy.
    ///
    /// `None` never means "not checked" on a live tab: the dialog check runs
    /// on every grid this snapshot reads ([`status_read`]).
    pub dialog: Option<&'static str>,
    /// The supervisor's last displacement verdict (`suspected` / `confirmed`)
    /// when every slot is held by another runner: says WHY a live tab stopped
    /// being nudged. `None` when not displaced.
    pub displaced: Option<&'static str>,
    /// The current spawn is past its grace window with no transcript turn —
    /// the runner's `spawn_stalled` (D6). A hung launch reads this, never as
    /// cycles.
    pub spawn_stalled: bool,
    /// Who holds the slot this runner last found held (`slotHolder`). `None`
    /// whenever this runner holds the slot or has not yet observed a Held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot_holder: Option<SlotHolderView>,
}

/// Assemble the live status for one record.
pub(crate) async fn status_snapshot(
    app: &tauri::AppHandle,
    rec: &LoopingAgentRecord,
) -> LoopingAgentStatus {
    let (liveness, live, _exited) = resolve_live_session(app, rec).await;
    let read = live.as_ref().map(|(_, session)| {
        let (lines, cursor_row) = session.grid_text();
        // Through `status_read`, never `nudge_safe_idle`: the nudge read skips
        // the dialog check on a busy grid, which would make `dialog: None`
        // ambiguous again.
        status_read(&lines, cursor_row)
    });
    LoopingAgentStatus {
        record: rec.clone(),
        tab_alive: liveness.tab_alive(),
        idle: read.map(|(safe, _)| safe),
        dialog: read.and_then(|(_, dialog)| dialog),
        displaced: last_displaced_for(&rec.def.id)
            .filter(|d| *d != lease::Displaced::NotDisplaced)
            .map(lease::Displaced::label),
        spawn_stalled: policy::spawn_stalled(
            chrono::Utc::now().timestamp_millis(),
            rec.runtime.last_spawn_at_ms,
            rec.def.lifecycle_policy.spawn_grace_secs,
            rec.runtime.first_turn_seen_at_ms.is_some(),
        ),
        slot_holder: last_slot_holder_for(&rec.def.id),
    }
}

/// Plan
/// `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
/// Phase 3: the Overlord ships stopped. Coord's armed `overlord` rule, or an
/// operator's explicit local enable, is what starts it; nothing else does, and
/// coord's armed fleet-wide OFF (`count=0`) beats a local enable.
#[cfg(test)]
mod overlord_posture_tests {
    use super::*;
    use qontinui_runner_lib::looping_agent::registry::{builtin_merge_shepherd, builtin_overlord};

    fn rule(role: &str, count: u32, armed: bool) -> CoordDesiredState {
        CoordDesiredState {
            role: role.to_string(),
            count,
            armed,
        }
    }

    fn overlord() -> LoopingAgentDef {
        builtin_overlord("C:/o/journal.jsonl".to_string())
    }

    #[test]
    fn the_overlord_has_its_own_coord_role() {
        assert_eq!(role_for_agent(OVERLORD_ID), Some("overlord"));
        assert_eq!(role_for_agent(MERGE_SHEPHERD_ID), Some("merge_shepherd"));
        assert_eq!(role_for_agent("no-such-agent"), None);
    }

    #[test]
    fn the_seeded_overlord_never_runs_without_an_armed_overlord_rule() {
        let od = overlord();
        for rules in [
            // coord unreachable / never polled
            None,
            // coord answered with no rules at all
            Some(vec![]),
            // an armed SHEPHERD rule arms the shepherd only
            Some(vec![rule("merge_shepherd", 2, true)]),
            // a disarmed overlord rule leaves the local posture in charge
            Some(vec![rule("overlord", 1, false)]),
        ] {
            let p = agent_posture(&od, rules.as_deref(), true);
            assert!(!p.running, "{rules:?} must not start the overlord");
            assert_eq!(p.source, DesiredSource::LocalRegistry);
        }
    }

    #[test]
    fn an_armed_overlord_rule_is_what_starts_it() {
        let p = agent_posture(&overlord(), Some(&[rule("overlord", 1, true)]), true);
        assert!(p.running);
        assert_eq!(p.slots, 1);
        assert_eq!(p.source, DesiredSource::Coord);
        // A secondary that is not opted in is held off even when armed.
        let p = agent_posture(&overlord(), Some(&[rule("overlord", 1, true)]), false);
        assert!(!p.running);
        assert_eq!(p.source, DesiredSource::InstanceIneligible);
        // An armed rule with count 0 is coord's fleet-wide OFF.
        let p = agent_posture(&overlord(), Some(&[rule("overlord", 0, true)]), true);
        assert!(!p.running);
    }

    /// The second arming path: an operator's explicit local enable
    /// (`looping_agent_set_enabled`), which the local-registry fallback honours
    /// where no armed rule answers. It still never runs on a secondary that
    /// is not opted in, and coord's armed fleet-wide OFF beats it.
    #[test]
    fn an_operator_local_enable_starts_it_where_no_rule_is_armed() {
        let mut od = overlord();
        od.enabled = true;
        od.desired_state = DesiredState::Running;
        for rules in [None, Some(vec![]), Some(vec![rule("overlord", 1, false)])] {
            let p = agent_posture(&od, rules.as_deref(), true);
            assert!(p.running, "{rules:?}: a local enable must start it");
            assert_eq!(p.slots, 1);
            assert_eq!(p.source, DesiredSource::LocalRegistry);
        }
        let p = agent_posture(&od, None, false);
        assert!(!p.running, "a secondary that is not opted in never runs it");
        assert_eq!(p.source, DesiredSource::InstanceIneligible);
        let p = agent_posture(&od, Some(&[rule("overlord", 0, true)]), true);
        assert!(!p.running, "coord's armed count=0 beats a local enable");
        assert_eq!(p.source, DesiredSource::Coord);
    }

    #[test]
    fn an_overlord_rule_does_not_move_the_shepherd() {
        let shepherd = builtin_merge_shepherd("C:/j.jsonl".to_string());
        let p = agent_posture(&shepherd, Some(&[rule("overlord", 0, true)]), true);
        // The seeded shepherd keeps its local posture (enabled, running).
        assert!(p.running);
        assert_eq!(p.source, DesiredSource::LocalRegistry);
    }
}

/// Plan `2026-11-18-merge-shepherd-subagents-and-cross-machine-anti-overlap`
/// D3.4: the spawn prompt's `shepherd_slot` comes from the lease this
/// supervisor holds for the agent, beside the resolved slot count.
#[cfg(test)]
mod slot_assignment_tests {
    use super::*;

    #[test]
    fn slot_assignment_reads_the_held_lease_and_the_count() {
        let agent = "slot-assignment-test-agent".to_string();
        assert_eq!(
            slot_assignment(&agent, 3),
            None,
            "no lease held: no assignment"
        );
        set_held_slot(
            &agent,
            HeldSlot {
                slot: 2,
                resource_key: "role:t:merge-shepherd:2".to_string(),
                acquired_at_ms: 0,
                last_proven_alive_ms: None,
            },
        );
        let held = slot_assignment(&agent, 3);
        clear_held_slot(&agent);
        assert_eq!(held, Some(playbook::SlotAssignment { slot: 2, count: 3 }));
        assert_eq!(
            slot_assignment(&agent, 3),
            None,
            "a released lease clears it"
        );
    }
}

/// The status snapshot's per-grid read: the nudge-safe idle verdict, and the
/// dialog marker on screen.
///
/// Unlike [`nudge_safe_idle`], which skips the dialog check on a busy grid
/// (the nudge path needs only the veto), this checks for a dialog on EVERY
/// grid. Status is observational, so a `None` marker must mean "checked, no
/// dialog" and never "not checked"
/// [policy: verification-and-evidence/unknown-must-not-render-as-a-default].
fn status_read(lines: &[String], cursor_row: u16) -> (bool, Option<&'static str>) {
    let dialog = snapshot_shows_dialog(lines);
    let idle = snapshot_looks_idle(lines, cursor_row) && dialog.is_none();
    (idle, dialog)
}

/// Coord finding `9089767f`: the supervisor's nudge-safe idle read and its
/// early-exit classification.
#[cfg(test)]
mod nudge_and_exit_tests {
    use super::*;

    fn lines(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|s| s.to_string()).collect()
    }

    fn tick(tab_alive: bool, idle: bool, cadence_elapsed: bool) -> TickInput {
        TickInput {
            enabled: true,
            desired_running: true,
            tab_alive,
            ever_spawned: true,
            spawn_backoff_elapsed: true,
            spawn_grace_elapsed: true,
            idle,
            context_low: false,
            cadence_elapsed,
            cycles_since_relaunch: 1,
            relaunch_every_cycles: 10,
        }
    }

    /// The "overdue but not idle" warning fires only on the branch where the
    /// idle gate alone withholds the nudge, for a probed tab that is long
    /// overdue, and then at most once per interval per agent.
    #[test]
    fn the_stuck_idle_warning_is_rate_limited_and_only_for_a_long_overdue_busy_tab() {
        let memo = Mutex::new(None);
        let long = Some(STUCK_IDLE_WARN_EVERY_MS);
        let stuck = tick(true, false, true);
        let due = |input: &TickInput, probed: bool, overdue: Option<i64>, now: i64| {
            stuck_idle_warn_due(&memo, "a", input, probed, overdue, now)
        };
        // Not the idle gate: idle, cadence not elapsed, no live tab.
        assert!(!due(&tick(true, true, true), true, long, 0));
        assert!(!due(&tick(true, false, false), true, long, 0));
        assert!(!due(&tick(false, false, true), true, long, 0));
        // Disabled / stopped agents are left alone on purpose.
        assert!(!due(
            &TickInput {
                enabled: false,
                ..stuck
            },
            true,
            long,
            0
        ));
        assert!(!due(
            &TickInput {
                desired_running: false,
                ..stuck
            },
            true,
            long,
            0
        ));
        // Still inside the spawn grace: the grace, not idle, holds the nudge.
        assert!(!due(
            &TickInput {
                spawn_grace_elapsed: false,
                ..stuck
            },
            true,
            long,
            0
        ));
        // A pending restore reads tab_alive with no grid to probe.
        assert!(!due(&stuck, false, long, 0));
        // An ordinary turn running a little past its cadence is not reported,
        // nor is an agent with no cycle started yet.
        assert!(!due(&stuck, true, Some(STUCK_IDLE_WARN_EVERY_MS - 1), 0));
        assert!(!due(&stuck, true, None, 0));
        // First long-overdue tick warns; later ticks inside the interval do not.
        assert!(due(&stuck, true, long, 1_000));
        assert!(!due(&stuck, true, long, 6_000));
        assert!(!due(
            &stuck,
            true,
            long,
            1_000 + STUCK_IDLE_WARN_EVERY_MS - 1
        ));
        // Another agent is tracked separately.
        assert!(stuck_idle_warn_due(&memo, "b", &stuck, true, long, 6_000));
        // Once the interval has passed, it warns again.
        assert!(due(&stuck, true, long, 1_000 + STUCK_IDLE_WARN_EVERY_MS));
        // Leaving the stuck state clears the memo, so a new episode warns at
        // once instead of waiting out the old interval.
        assert!(!due(
            &tick(true, true, true),
            true,
            long,
            1_000 + STUCK_IDLE_WARN_EVERY_MS + 5
        ));
        assert!(due(
            &stuck,
            true,
            long,
            1_000 + STUCK_IDLE_WARN_EVERY_MS + 10
        ));
    }

    #[test]
    fn the_tick_state_line_fires_on_a_change_only() {
        let memo = Mutex::new(None);
        let changed = |id: &str, input: &TickInput| tick_state_changed(&memo, id, input);
        let busy = tick(true, false, true);
        assert_eq!(
            changed("a", &busy),
            Some((true, true, false, true)),
            "first sight logs"
        );
        assert_eq!(changed("a", &busy), None, "same state is quiet");
        assert!(changed("a", &tick(true, true, true)).is_some());
        assert!(changed("a", &tick(true, true, false)).is_some());
        assert!(changed("a", &tick(false, false, false)).is_some());
        assert!(
            changed("b", &tick(false, false, false)).is_some(),
            "per agent"
        );
        // A stopped agent logs once, with idle / cadence folded to false so
        // the line matches what is recorded; their flips are not news.
        let stopped = TickInput {
            enabled: false,
            ..busy
        };
        assert_eq!(changed("c", &stopped), Some((false, true, false, false)));
        assert_eq!(
            changed(
                "c",
                &TickInput {
                    idle: true,
                    ..stopped
                }
            ),
            None
        );
        assert_eq!(
            changed(
                "c",
                &TickInput {
                    cadence_elapsed: false,
                    ..stopped
                }
            ),
            None
        );
        // ...but its tab going away still is.
        assert_eq!(
            changed(
                "c",
                &TickInput {
                    tab_alive: false,
                    ..stopped
                }
            ),
            Some((false, false, false, false))
        );
        // Starting it again is news.
        assert!(changed("c", &busy).is_some());
    }

    #[test]
    fn a_clock_stepped_back_rearms_the_stuck_warning() {
        let memo = Mutex::new(None);
        let stuck = tick(true, false, true);
        let long = Some(STUCK_IDLE_WARN_EVERY_MS);
        assert!(stuck_idle_warn_due(
            &memo, "a", &stuck, true, long, 1_000_000
        ));
        assert!(stuck_idle_warn_due(&memo, "a", &stuck, true, long, 10_000));
        // The re-arm records the new time, so it does not then fire every tick.
        assert!(!stuck_idle_warn_due(&memo, "a", &stuck, true, long, 15_000));
        assert!(stuck_idle_warn_due(
            &memo,
            "a",
            &stuck,
            true,
            long,
            10_000 + STUCK_IDLE_WARN_EVERY_MS
        ));
    }

    #[test]
    fn overdue_is_measured_past_the_cadence_not_from_the_cycle_start() {
        assert_eq!(overdue_ms(100_000, None, 60), None);
        assert_eq!(overdue_ms(100_000, Some(0), 60), Some(40_000));
        assert_eq!(overdue_ms(30_000, Some(0), 60), Some(-30_000));
    }

    /// The status read names a dialog even on a grid that already reads
    /// busy, so `dialog: None` on a live tab always means "checked, none".
    /// Here the cursor sits above the prompt row, so the shared predicate
    /// reads busy, and the trust dialog is still on screen.
    #[test]
    fn the_status_read_names_a_dialog_on_a_busy_grid() {
        let grid = lines(&[
            " Accessing workspace:",
            " Quick safety check: Is this a project you created or one you trust?",
            " Claude Code'll be able to read, edit, and execute files here.",
            " ❯ 1. Yes, I trust this folder",
            "   2. No, exit",
            " Enter to confirm · Esc to cancel",
        ]);
        assert!(
            !snapshot_looks_idle(&grid, 0),
            "fixture must read busy to the shared predicate"
        );
        let (idle, dialog) = status_read(&grid, 0);
        assert!(!idle);
        assert_eq!(dialog, Some("selected numbered choice on a `❯` row"));
    }

    /// A plain idle prompt reads idle with no dialog: the checked-and-clear
    /// case of the tri-state.
    #[test]
    fn the_status_read_of_a_plain_prompt_is_idle_with_no_dialog() {
        let grid = lines(&["some output", "", " ❯ "]);
        assert_eq!(status_read(&grid, 2), (true, None));
    }

    /// The screen the Merge Shepherd sat on when the nudge's Enter answered
    /// "No, exit": the shared predicate calls it idle, the supervisor must not.
    #[test]
    fn the_trust_dialog_is_never_nudge_safe() {
        let grid = lines(&[
            " Accessing workspace:",
            r" C:\Users\jspin\.qontinui\runner\looping-agents\merge-shepherd",
            " Quick safety check: Is this a project you created or one you trust?",
            " Claude Code'll be able to read, edit, and execute files here.",
            " ❯ 1. Yes, I trust this folder",
            "   2. No, exit",
            " Enter to confirm · Esc to cancel",
        ]);
        assert!(
            snapshot_looks_idle(&grid, 4),
            "fixture must fool the shared predicate"
        );
        let (safe, dialog) = nudge_safe_idle(true, &grid);
        assert!(!safe);
        assert_eq!(dialog, Some("selected numbered choice on a `❯` row"));
    }

    #[test]
    fn an_idle_input_prompt_stays_nudge_safe_and_a_busy_one_stays_busy() {
        let grid = lines(&[
            "● Cycle done — journal updated.",
            "╭──────────────────────────────────────────╮",
            "│ ❯                                          │",
            "╰──────────────────────────────────────────╯",
        ]);
        assert_eq!(nudge_safe_idle(true, &grid), (true, None));
        assert_eq!(nudge_safe_idle(false, &grid), (false, None));
    }

    #[test]
    fn a_reattach_closes_the_abandoned_exited_pane_but_never_the_live_one() {
        // The combination the re-attach close exists for: the direct tab
        // exited, the lifecycle record moved to a running tab. It must read
        // Live (so the Spawn arm, which needs Exited/Dead, never also takes the
        // stale pane) AND hand the direct id over for closing.
        assert_eq!(
            policy::resolve_liveness(TabProbe::Exited, true, TabProbe::Running),
            Liveness::Live
        );
        // Exited: the stale pane goes to the death-respawn arm.
        assert_eq!(
            stale_tab_to_close(Liveness::Exited, Some("t1"), None),
            Some("t1".to_string())
        );
        // Live via the lifecycle record: the abandoned direct pane is closed.
        assert_eq!(
            stale_tab_to_close(Liveness::Live, Some("t1"), Some("t2")),
            Some("t1".to_string())
        );
        // Never the live tab itself.
        assert_eq!(
            stale_tab_to_close(Liveness::Live, Some("t2"), Some("t2")),
            None
        );
        assert_eq!(stale_tab_to_close(Liveness::Live, None, Some("t2")), None);
        // Nothing while a restore may be in flight, or with no tab at all.
        for l in [Liveness::PendingRestore, Liveness::Dead] {
            assert_eq!(stale_tab_to_close(l, Some("t1"), None), None, "{l:?}");
        }
    }

    #[test]
    fn only_an_early_agent_caused_exit_backs_off() {
        assert!(exited_tab_backs_off(true, false));
        // A runner-initiated close inside the grace is not a broken spawn.
        assert!(!exited_tab_backs_off(true, true));
        // A session that ran past the grace and died respawns at once.
        assert!(!exited_tab_backs_off(false, false));
        assert!(!exited_tab_backs_off(false, true));
    }

    #[test]
    fn the_failure_streak_clears_only_for_a_tab_live_past_its_grace() {
        assert!(spawn_streak_clears(Liveness::Live, true));
        // Not at spawn time (inside the grace)...
        assert!(!spawn_streak_clears(Liveness::Live, false));
        // ...and never for a tab that is not running.
        for l in [Liveness::Exited, Liveness::Dead, Liveness::PendingRestore] {
            assert!(!spawn_streak_clears(l, true), "{l:?}");
        }
    }

    #[test]
    fn a_trust_refusal_backs_off_unless_the_dial_could_not_be_read() {
        use crate::claude_session::trust_gate::{
            annotate_unread_dial, AutonomyTier, DialResolution, TrustGateDecision,
        };
        let block = || TrustGateDecision::SpawnBlocked {
            rule: "dial-withholds-underived-mint-on-interactive-pty",
            failed: vec!["coord_allocation_row=unsatisfied (no row)".to_string()],
        };
        // The refusal the gate renders from the dial it DECIDED on — never a
        // later peek of the cache.
        let rendered = |dial: DialResolution| {
            annotate_unread_dial(block(), &dial)
                .refusal()
                .expect("a block renders a refusal")
        };
        assert!(!trust_refusal_backs_off(&rendered(
            DialResolution::Unresolved {
                error: "coord unreachable".to_string()
            }
        )));
        assert!(trust_refusal_backs_off(&rendered(DialResolution::Fresh {
            tier: AutonomyTier::DraftRequired
        })));
        assert!(trust_refusal_backs_off(&rendered(DialResolution::Absent)));
    }

    #[test]
    fn an_exit_inside_the_spawn_grace_is_a_failed_spawn() {
        // Spawned at t=10s, grace 90s.
        assert!(exited_within_grace(Some(10_000), Some(10_600), 90));
        assert!(exited_within_grace(Some(10_000), Some(99_999), 90));
        // The incident's shape: exited ~5 min after the spawn — a real
        // session that died, respawned at once.
        assert!(!exited_within_grace(Some(10_000), Some(310_000), 90));
        assert!(!exited_within_grace(Some(10_000), Some(100_000), 90));
        // No spawn recorded (adopted tab) or no exit instant: not evidence.
        assert!(!exited_within_grace(None, Some(10_600), 90));
        assert!(!exited_within_grace(Some(10_000), None, 90));
    }
}

/// Why a nudge was not typed.
#[derive(Debug, PartialEq, Eq)]
enum NudgeError {
    /// The input area is not an empty prompt: a dialog, a draft, or no prompt.
    InputNotReady(String),
    /// The paste itself failed.
    Submit(String),
}

/// The last nudge hold logged per agent: its reason, and when.
#[allow(clippy::type_complexity)]
static LAST_NUDGE_HOLD: Mutex<Option<HashMap<String, (String, i64)>>> = Mutex::new(None);

/// The last respawn hold logged per agent ([`why_respawn_waits`]).
#[allow(clippy::type_complexity)]
static LAST_RESPAWN_HOLD: Mutex<Option<HashMap<String, (String, i64)>>> = Mutex::new(None);

/// Whether a held nudge or respawn is worth a log line: its reason changed, or
/// [`STUCK_IDLE_WARN_EVERY_MS`] passed since the last line. The tick retries
/// every few seconds and an unattended screen does not change.
#[allow(clippy::type_complexity)]
fn nudge_hold_is_news(
    memo: &Mutex<Option<HashMap<String, (String, i64)>>>,
    agent_id: &str,
    why: &str,
    now_ms: i64,
) -> bool {
    let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let known = map.get(agent_id).is_some_and(|(last, at)| {
        // A wall clock stepped backwards re-arms rather than silencing.
        last == why && now_ms >= *at && now_ms - *at < STUCK_IDLE_WARN_EVERY_MS
    });
    if !known {
        map.insert(agent_id.to_string(), (why.to_string(), now_ms));
    }
    !known
}

/// Type the next-cycle nudge into `session` — but only after
/// [`crate::terminal::graceful_exit::nudge_prompt_ready`] passes on the
/// screen read IMMEDIATELY before the write. The tick's verdict is not enough on its own:
/// `snapshot_looks_idle` has no draft or dialog check, and the tick's
/// [`nudge_safe_idle`] adds a dialog check but no draft check, over a screen
/// read earlier in the tick. So an unsent draft under a completed-turn line
/// reads nudge-safe there — and the nudge's paste would be appended to it and
/// submitted, or its Enter would select a dialog's first choice.
fn submit_nudge(
    session: &crate::terminal::session::TerminalSession,
    prompt: &str,
) -> Result<(), NudgeError> {
    crate::terminal::graceful_exit::nudge_prompt_ready(&session.grid_screen())
        .map_err(NudgeError::InputNotReady)?;
    session
        .submit_prompt(
            prompt,
            crate::terminal::session::PtyWriteCaller::LoopingAgentNudge,
        )
        .map(|_| ())
        .map_err(NudgeError::Submit)
}

/// Review M-1 of plan
/// `2026-10-23-wind-down-idle-check-mistakes-the-completed-turn-line-for-a-spinner`:
/// once a completed-turn line stopped reading busy, a stopped looping agent at
/// a permission dialog read idle, and the nudge's Enter would have answered
/// it. Screens SYNTHESIZED (Claude Code 2.1.309 shapes).
#[cfg(test)]
mod nudge_gate_tests {
    use super::*;

    fn pane(
        frame: &str,
    ) -> (
        crate::terminal::session::TerminalSession,
        Arc<Mutex<Vec<u8>>>,
    ) {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let session = crate::terminal::session::tests::make_live_test_session(buf.clone());
        {
            let grid = session.grid();
            let mut g = grid.lock().unwrap();
            g.feed(&mut vte::Parser::new(), frame.as_bytes());
        }
        (session, buf)
    }

    const TURN: &str = "\u{273b} Cooked for 5m 33s \u{b7} done 8:55 PM\r\n";

    #[test]
    fn a_nudge_is_never_typed_into_a_dialog_or_a_draft() {
        // A dialog whose options sit directly under the completed-turn line:
        // the one dialog shape the turn-complete predicate reads idle.
        let dialog = format!("{TURN}\r\n \u{276f} 1. Yes\r\n   2. No\x1b[3;4H");
        let draft = format!("{TURN}\u{276f} draft text not sent");
        for frame in [dialog, draft] {
            let (session, buf) = pane(&frame);
            let (lines, cursor) = session.grid_text();
            assert!(
                snapshot_looks_idle(&lines, cursor),
                "the fixture must read idle to the tick, or it pins nothing: {lines:?}"
            );
            assert!(matches!(
                submit_nudge(&session, "next cycle"),
                Err(NudgeError::InputNotReady(_))
            ));
            assert!(buf.lock().unwrap().is_empty(), "nothing may reach the pty");
        }
    }

    /// Claude Code leaves a DIM suggestion in an idle pane until someone
    /// types; holding the nudge on it would stop the agent for good. The same
    /// text painted normal is a draft.
    #[test]
    fn a_dim_suggestion_is_nudged_through_and_a_typed_draft_is_not() {
        let at_input_start = "\x1b[2;3H";
        let ghost = format!("{TURN}\u{276f} \x1b[2mrun the tests\x1b[0m{at_input_start}");
        let (session, buf) = pane(&ghost);
        assert_eq!(submit_nudge(&session, "next cycle"), Ok(()));
        assert!(!buf.lock().unwrap().is_empty());

        let typed = format!("{TURN}\u{276f} run the tests{at_input_start}");
        let (session, buf) = pane(&typed);
        assert!(matches!(
            submit_nudge(&session, "next cycle"),
            Err(NudgeError::InputNotReady(_))
        ));
        assert!(buf.lock().unwrap().is_empty());
    }

    #[test]
    fn a_nudge_hold_is_logged_on_change_and_then_at_the_stuck_interval() {
        let memo = Mutex::new(None);
        let news = |why: &str, now| nudge_hold_is_news(&memo, "a", why, now);
        assert!(news("draft", 1_000));
        assert!(!news("draft", 6_000));
        assert!(news("dialog", 11_000));
        assert!(!news("dialog", 16_000));
        assert!(news("dialog", 11_000 + STUCK_IDLE_WARN_EVERY_MS));
    }

    #[test]
    fn an_empty_prompt_under_a_completed_turn_is_nudged() {
        let (session, buf) = pane(&format!("{TURN}\u{276f} "));
        assert_eq!(submit_nudge(&session, "next cycle"), Ok(()));
        assert!(!buf.lock().unwrap().is_empty());
    }
}

/// Plan `2026-09-13-drained-runner-never-reaches-idle`, Phase 3.
#[cfg(test)]
mod drain_rewrite_tests {
    use super::*;
    use crate::coord_drain_state::DrainGate;
    use qontinui_runner_lib::looping_agent::policy::RelaunchReason;

    const ACTIONS: [Action; 7] = [
        Action::None,
        Action::Spawn(SpawnReason::FirstSpawn),
        Action::Spawn(SpawnReason::DeathRespawn),
        Action::Nudge,
        Action::Relaunch(RelaunchReason::ContextLow),
        Action::Relaunch(RelaunchReason::CycleBudget),
        Action::Retire,
    ];

    fn defer() -> DrainGate {
        DrainGate::Defer {
            reason: "drained".into(),
            class: crate::coord_drain_state::DeferClass::Drained,
        }
    }

    #[test]
    fn a_deferring_drain_turns_spawn_relaunch_and_nudge_into_none() {
        for action in ACTIONS.into_iter().filter(|a| *a != Action::Retire) {
            assert_eq!(drain_rewrite(action, &defer()), Action::None, "{action:?}");
        }
    }

    #[test]
    fn the_lane_folds_drained_and_role_closed_to_closed_and_keeps_unknown_apart() {
        use crate::coord_drain_state::DeferClass;
        use qontinui_runner_lib::looping_agent::lease::LaneObs;
        let defer = |class| DrainGate::Defer {
            reason: "r".into(),
            class,
        };
        assert_eq!(super::lane_obs(&DrainGate::Allow), LaneObs::Open);
        assert_eq!(
            super::lane_obs(&defer(DeferClass::Drained)),
            LaneObs::Closed
        );
        assert_eq!(
            super::lane_obs(&defer(DeferClass::RoleClosed)),
            LaneObs::Closed
        );
        assert_eq!(
            super::lane_obs(&defer(DeferClass::Unknown)),
            LaneObs::Unknown
        );
    }

    /// D5 for the dispatch-role arm specifically: the fold is driven from a
    /// `RoleClosed` deferral (not a hand-built `Closed`), so dropping
    /// `RoleClosed` from [`lane_obs`] fails here even while drains still work.
    #[test]
    fn a_role_closed_holder_releases_at_idle() {
        use crate::coord_drain_state::DeferClass;
        use qontinui_runner_lib::looping_agent::desired_state::DesiredSource;
        use qontinui_runner_lib::looping_agent::lease::{
            acquire_permitted, hold_decision, HoldDecision, LeaseTickObs, ReleaseReason,
        };
        use qontinui_runner_lib::looping_agent::policy::Liveness;
        let role_closed = DrainGate::Defer {
            reason: "role ci_node closes the agent lane".into(),
            class: DeferClass::RoleClosed,
        };
        let obs = |liveness, idle_past_grace| LeaseTickObs {
            now_ms: 1_000_000,
            liveness,
            proven_alive: false,
            spawn_able: true,
            spawn_grace_secs: 90,
            source: DesiredSource::Coord,
            slots: 1,
            lane: super::lane_obs(&role_closed),
            idle_past_grace,
        };
        assert_eq!(
            hold_decision(0, 0, &obs(Liveness::Live, true)),
            HoldDecision::HandOver
        );
        assert_eq!(
            hold_decision(0, 0, &obs(Liveness::Live, false)),
            HoldDecision::Keep,
            "busy: never mid-run"
        );
        assert_eq!(
            hold_decision(0, 0, &obs(Liveness::Dead, false)),
            HoldDecision::Release(ReleaseReason::LaneClosed)
        );
        assert!(!acquire_permitted(
            &obs(Liveness::PendingRestore, false),
            None
        ));
        // The unknown arm stays apart: an unread role keeps the slot.
        let unknown = LeaseTickObs {
            lane: super::lane_obs(&DrainGate::Defer {
                reason: "unread".into(),
                class: DeferClass::Unknown,
            }),
            ..obs(Liveness::Live, true)
        };
        assert_eq!(hold_decision(0, 0, &unknown), HoldDecision::Keep);
    }

    fn closed(class: crate::coord_drain_state::DeferClass) -> DrainGate {
        DrainGate::Defer {
            reason: "closed".into(),
            class,
        }
    }

    fn grid(quiescent: bool) -> super::GridProbe {
        super::GridProbe {
            // A dialog on screen: the vetoed `idle` is false either way.
            idle: false,
            context_low: false,
            quiescent,
        }
    }

    /// The lease observation the supervisor builds for a closed-lane tick.
    fn closed_lane_obs(
        drain: &DrainGate,
        liveness: qontinui_runner_lib::looping_agent::policy::Liveness,
        probe: super::GridProbe,
    ) -> qontinui_runner_lib::looping_agent::lease::LeaseTickObs {
        let (lane, idle_past_grace) = super::closed_lane_fields(drain, Some(probe), true);
        qontinui_runner_lib::looping_agent::lease::LeaseTickObs {
            now_ms: 1_000_000,
            liveness,
            proven_alive: true,
            spawn_able: drain.allows(),
            spawn_grace_secs: 90,
            source: qontinui_runner_lib::looping_agent::desired_state::DesiredSource::Coord,
            slots: 1,
            lane,
            idle_past_grace,
        }
    }

    #[test]
    fn the_hand_over_reads_the_raw_quiescence_not_the_dialog_veto() {
        use crate::coord_drain_state::DeferClass;
        use qontinui_runner_lib::looping_agent::lease::LaneObs;
        // `grid` has `idle: false` (a dialog): quiescent alone decides.
        assert_eq!(
            super::closed_lane_fields(&closed(DeferClass::Drained), Some(grid(true)), true),
            (LaneObs::Closed, true)
        );
        assert_eq!(
            super::closed_lane_fields(&closed(DeferClass::Drained), Some(grid(true)), false),
            (LaneObs::Closed, false),
            "never inside the spawn grace"
        );
        // Off a closed lane the field is false whatever the probe said.
        for drain in [DrainGate::Allow, closed(DeferClass::Unknown)] {
            assert!(!super::closed_lane_fields(&drain, Some(grid(true)), true).1);
        }
    }

    /// Round-2 A2: a disabled agent on a closed lane is left alone. The
    /// reconcile's clean-stop branch reports `NOT_HELD`, and even a tick
    /// reporting "not ours" must not close a tab the operator switched off.
    #[test]
    fn a_disabled_agent_on_a_closed_lane_is_left_alone() {
        use crate::coord_drain_state::DeferClass;
        use qontinui_runner_lib::looping_agent::lease::LeaseTick;
        use qontinui_runner_lib::looping_agent::policy::Liveness;
        for class in [DeferClass::Drained, DeferClass::RoleClosed] {
            let obs = closed_lane_obs(&closed(class), Liveness::Live, grid(true));
            assert!(obs.idle_past_grace);
            // Clean stop (disabled) and every can't-name-a-slot return.
            assert!(!super::retire_unslotted_tab(
                false,
                &LeaseTick::NOT_HELD,
                &obs
            ));
            assert!(!super::retire_unslotted_tab(
                true,
                &LeaseTick::NOT_HELD,
                &obs
            ));
            assert!(!super::retire_unslotted_tab(false, &LeaseTick::LOST, &obs));
            // A running agent coord says holds nothing IS retired at idle.
            assert!(super::retire_unslotted_tab(true, &LeaseTick::LOST, &obs));
            // And the action stage leaves the disabled tab's action as it was.
            assert_eq!(
                qontinui_runner_lib::looping_agent::lease::handover_action(
                    Action::None,
                    LeaseTick::NOT_HELD.hand_over
                        || super::retire_unslotted_tab(false, &LeaseTick::NOT_HELD, &obs)
                ),
                Action::None
            );
        }
    }

    /// Round-2 A3: a runner restarted on a closed lane has no held-slot memo,
    /// so its busy restored tab must still be allowed to walk and renew its own
    /// slot (else the TTL lapses and an open peer spawns a second Shepherd);
    /// once renewed it keeps the slot while busy. A closing tab reading
    /// `PendingRestore` still may not walk.
    #[test]
    fn a_restarted_busy_live_tab_on_a_closed_lane_renews_its_own_slot() {
        use crate::coord_drain_state::DeferClass;
        use qontinui_runner_lib::looping_agent::lease::{
            acquire_permitted, hold_decision, HoldDecision,
        };
        use qontinui_runner_lib::looping_agent::policy::Liveness;
        for class in [DeferClass::Drained, DeferClass::RoleClosed] {
            let busy = closed_lane_obs(&closed(class), Liveness::Live, grid(false));
            assert!(!busy.spawn_able, "the drain forbids a spawn");
            assert!(acquire_permitted(&busy, None), "{class:?}: renew/adopt");
            assert_eq!(hold_decision(0, 0, &busy), HoldDecision::Keep);
            let closing = closed_lane_obs(&closed(class), Liveness::PendingRestore, grid(false));
            assert!(!acquire_permitted(&closing, None), "{class:?}");
        }
    }

    #[test]
    fn a_deferring_drain_lets_retire_through() {
        assert_eq!(drain_rewrite(Action::Retire, &defer()), Action::Retire);
    }

    #[test]
    fn an_allowing_drain_leaves_every_action_untouched() {
        for action in ACTIONS {
            assert_eq!(drain_rewrite(action, &DrainGate::Allow), action);
        }
    }
}

/// Plan `2026-10-28-merge-shepherd-slot-is-won-by-any-runner-regardless-of-role-or-load`
/// D6: a launch that never started is a spawn failure.
#[cfg(test)]
mod liveness_glue_tests {
    use super::*;
    use qontinui_runner_lib::looping_agent::registry::{
        builtin_merge_shepherd, LoopingAgentRuntime,
    };

    fn record_on(terminal_id: &str) -> LoopingAgentRecord {
        LoopingAgentRecord {
            def: builtin_merge_shepherd("/tmp/merge-shepherd-journal.jsonl".to_string()),
            runtime: LoopingAgentRuntime {
                terminal_id: Some(terminal_id.to_string()),
                claude_session_id: Some("00000000-0000-0000-0000-000000000001".to_string()),
                ..Default::default()
            },
        }
    }

    /// A tab whose shell lives: is the agent still in it?
    #[tokio::test]
    async fn a_tab_has_exited_only_when_a_look_past_the_grace_finds_a_bare_shell() {
        use crate::terminal::session::tests::{
            bare_shell_pane, idle_claude_pane_with_child, shell_pane_with,
        };
        let mut rec = record_on("term-x");
        let spawned = 1_000_000;
        let past = spawned + rec.def.lifecycle_policy.spawn_grace_secs as i64 * 1000;
        rec.runtime.last_spawn_at_ms = Some(spawned);

        let bare = shell_pane_with(&[]);
        assert_eq!(
            probe_agent_in_tab(&bare.session, &rec, past).await,
            TabProbe::Exited
        );
        assert_eq!(
            probe_agent_in_tab(&bare.session, &rec, past - 1).await,
            TabProbe::Running,
            "its claude may still be starting"
        );
        for (pane, holds) in [
            (idle_claude_pane_with_child(78), "a claude"),
            (shell_pane_with(&[(77, "vim")]), "another program"),
            // This fixture has no process table to look at.
            (bare_shell_pane(), "nobody could look"),
        ] {
            let read = probe_agent_in_tab(&pane.session, &rec, past).await;
            assert_eq!(read, TabProbe::Running, "{holds}");
        }
        for (typed, read) in [
            (past - 1, TabProbe::Running),
            // After the look began.
            (past + 1, TabProbe::Running),
            (past - SHELL_IN_USE_MS, TabProbe::Exited),
        ] {
            let pane = shell_pane_with(&[]);
            pane.session.persons_use().used(typed);
            let now = probe_agent_in_tab(&pane.session, &rec, past).await;
            assert_eq!(now, read, "typed at {typed}");
        }
    }

    #[tokio::test]
    async fn an_exited_tab_is_looked_at_again_before_it_is_closed() {
        use crate::terminal::session::tests::shell_pane_with;
        let mut rec = record_on("term-x");
        rec.runtime.last_spawn_at_ms = Some(1_000_000);
        let tm = crate::terminal::TerminalManager::new();
        assert!(has_still_exited(&tm, "term-x", &rec).await, "no such tab");

        let empty = shell_pane_with(&[]);
        tm.insert_for_test("term-x", empty.session.clone());
        assert!(has_still_exited(&tm, "term-x", &rec).await);
        let now = chrono::Utc::now().timestamp_millis();
        empty.session.persons_use().used(now);
        assert!(!has_still_exited(&tm, "term-x", &rec).await, "typed in");

        let busy = shell_pane_with(&[(77, "vim")]);
        tm.insert_for_test("term-x", busy.session.clone());
        assert!(!has_still_exited(&tm, "term-x", &rec).await, "in use");
    }

    #[tokio::test]
    async fn an_agent_is_not_started_again_while_its_session_may_still_run() {
        use crate::session::claude_session_registry::{StaleRow, UnknownRow};
        use SpawnReason::{DeathRespawn, FirstSpawn};
        let mut rec = record_on("term-x");
        let id = rec.runtime.claude_session_id.clone().unwrap();
        let row = |session_id: &str, validity| RegistryRow {
            pid: 77,
            session_id: session_id.to_string(),
            config_dir: PathBuf::new(),
            kind: None,
            validity,
        };
        let stale = RowValidity::Stale(StaleRow::ProcStartMismatch);
        let torn = RowValidity::Unknown(UnknownRow::UnreadableFile);
        let old_cli = RowValidity::Unknown(UnknownRow::NoProcStart);
        let cases = [
            ("nothing was read", None, true),
            ("no session runs", Some(vec![]), false),
            ("it runs", Some(vec![row(&id, RowValidity::Valid)]), true),
            (
                "another runs",
                Some(vec![row("other", RowValidity::Valid)]),
                false,
            ),
            ("its process is gone", Some(vec![row(&id, stale)]), false),
            (
                "its record says too little",
                Some(vec![row(&id, old_cli)]),
                true,
            ),
            ("a record is unreadable", Some(vec![row("", torn)]), true),
        ];
        for (case, rows, waits) in cases {
            let read = std::future::ready(rows);
            let why = why_respawn_waits(DeathRespawn, &rec, read).await;
            assert_eq!(why.is_some(), waits, "{case}: {why:?}");
        }

        let unread = || std::future::ready(None);
        assert_eq!(why_respawn_waits(FirstSpawn, &rec, unread()).await, None);
        rec.runtime.claude_session_id = None;
        assert_eq!(why_respawn_waits(DeathRespawn, &rec, unread()).await, None);
    }

    #[test]
    fn a_launch_that_died_before_its_first_turn_takes_one_backoff_step_before_respawning() {
        // B2: an exited tab now resolves Dead, so a `claude` that dies at
        // startup must not be respawned on every 5 s tick.
        let agent = "test-unstarted-launch-backoff";
        let mut rec = record_on("term-x");
        rec.def.id = agent.to_string();
        let now = 1_000_000;

        assert!(
            hold_respawn_of_unstarted_launch(&rec, now),
            "the first sighting of an unstarted launch's death is held"
        );
        assert!(
            !spawn_backoff_elapsed(agent, now + 1_000),
            "and charged to the spawn backoff"
        );
        assert!(
            !hold_respawn_of_unstarted_launch(&rec, now + 60_000),
            "the same death is charged once: after the backoff the respawn proceeds"
        );

        // A launch that DID start respawns at once, and is never charged.
        let mut started = record_on("term-y");
        started.def.id = "test-started-launch-respawns".to_string();
        started.runtime.first_turn_seen_at_ms = Some(now);
        assert!(!hold_respawn_of_unstarted_launch(&started, now));
        assert!(spawn_backoff_elapsed("test-started-launch-respawns", now));
        clear_spawn_failures(agent);
    }
}

#[cfg(test)]
mod slot_walk_tests {
    use super::*;
    use std::future::ready;

    fn keys(agent: &str, n: u32) -> Vec<(u32, String)> {
        (0..n).map(|i| (i, format!("{agent}:{i}"))).collect()
    }

    fn view(key: String) -> SlotHolderView {
        SlotHolderView {
            resource_key: key,
            machine_id: Some("other".into()),
            session: None,
            source: "acquire",
            is_this_machine: Some(false),
            lookup_error: None,
            observed_at_unix_ms: 0,
        }
    }

    /// Walk `n` slots, answering Held up to `held` and Unavailable after.
    async fn walk(agent: &str, n: u32, held: u32) {
        walk_slots(
            agent,
            keys(agent, n),
            0,
            false,
            |key| {
                let slot: u32 = key.rsplit(':').next().unwrap().parse().unwrap();
                ready(if slot < held {
                    lease::AcquireOutcome::Held { holder: None }
                } else {
                    lease::AcquireOutcome::Unavailable("down".into())
                })
            },
            |key, _| ready(view(key)),
        )
        .await;
    }

    fn logged_keys(agent: &str) -> Vec<String> {
        let guard = LAST_LOGGED_HOLDER.lock().unwrap_or_else(|e| e.into_inner());
        let mut keys: Vec<String> = guard
            .as_ref()
            .and_then(|m| m.get(agent))
            .map(|per_key| per_key.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    #[tokio::test]
    async fn a_later_unavailable_slot_keeps_the_holder_seen_in_the_same_walk() {
        let agent = "walk-keeps-holder";
        walk(agent, 2, 1).await;
        let seen = last_slot_holder_for(agent).map(|v| v.resource_key);
        assert_eq!(seen, Some(format!("{agent}:0")));
    }

    #[tokio::test]
    async fn a_walk_that_saw_no_holder_clears_the_earlier_view() {
        let agent = "walk-clears-view";
        walk(agent, 1, 1).await;
        assert!(last_slot_holder_for(agent).is_some());
        walk(agent, 1, 0).await;
        assert!(last_slot_holder_for(agent).is_none());
    }

    #[tokio::test]
    async fn only_a_complete_walk_forgets_keys_it_no_longer_walks() {
        let agent = "walk-prunes-keys";
        let both = vec![format!("{agent}:0"), format!("{agent}:1")];
        walk(agent, 2, 2).await;
        // Cut short at slot 0: slot 1 was never reached, so its memo stays.
        walk(agent, 2, 0).await;
        assert_eq!(logged_keys(agent), both);
        // The slot count shrank and every walked slot was Held.
        walk(agent, 1, 1).await;
        assert_eq!(logged_keys(agent), vec![format!("{agent}:0")]);
    }

    #[tokio::test]
    async fn acquiring_stops_the_walk_and_forgets_the_holder() {
        let agent = "walk-acquires";
        walk(agent, 1, 1).await;
        let mut asked = Vec::new();
        let tick = walk_slots(
            agent,
            keys(agent, 3),
            0,
            false,
            |key| {
                asked.push(key);
                ready(lease::AcquireOutcome::Acquired)
            },
            |key, _| ready(view(key)),
        )
        .await;
        assert!(tick.holds);
        assert_eq!(asked, vec![format!("{agent}:0")]);
        assert!(last_slot_holder_for(agent).is_none());
        assert!(logged_keys(agent).is_empty());
        clear_held_slot(agent);
    }
}

/// Plan `2026-10-30-looping-agent-slot-holder-is-never-named`, Phase 3: the
/// status payload's `slotHolder` key, as the Tauri commands serve it.
///
/// Bin-target test (`cargo test --bin qontinui-runner slot_holder`), not
/// `--lib`: `LoopingAgentStatus` lives in the bin. The view's own key set is
/// pinned under `--lib` by `holder::tests::slot_holder_view_serializes_camel_case`;
/// this test pins only what the bin adds: the `slotHolder` key and its
/// omission when `None`.
#[cfg(test)]
mod slot_holder_status_tests {
    use super::*;
    use qontinui_runner_lib::looping_agent::holder::HolderSource;
    use qontinui_runner_lib::looping_agent::registry::{
        builtin_merge_shepherd, LoopingAgentRuntime,
    };

    fn record() -> LoopingAgentRecord {
        LoopingAgentRecord {
            def: builtin_merge_shepherd("journal.jsonl".to_string()),
            runtime: LoopingAgentRuntime::default(),
        }
    }

    #[test]
    fn status_serializes_slot_holder_camel_case_and_omits_it_when_none() {
        let obs = HolderObservation {
            holder: Some(SlotHolder {
                machine_id: "3e7e4b04-75de-4efb-b718-c8ce8fcf7b17".to_string(),
                session: None,
            }),
            source: HolderSource::Acquire,
            observed_at: std::time::Instant::now(),
        };
        let view = SlotHolderView::from_observation(
            "role:t:merge_shepherd:0",
            &obs,
            "own-machine",
            1_793_000_000_000,
        );
        let status = LoopingAgentStatus {
            record: record(),
            tab_alive: false,
            idle: None,
            dialog: None,
            displaced: None,
            spawn_stalled: false,
            slot_holder: Some(view),
        };
        let v = serde_json::to_value(&status).unwrap();
        assert_eq!(
            v["slotHolder"],
            serde_json::json!({
                "resourceKey": "role:t:merge_shepherd:0",
                "machineId": "3e7e4b04-75de-4efb-b718-c8ce8fcf7b17",
                "session": null,
                "source": "acquire",
                "isThisMachine": false,
                "observedAtUnixMs": 1_793_000_000_000_i64
            })
        );

        let none = LoopingAgentStatus {
            record: record(),
            tab_alive: false,
            idle: None,
            dialog: None,
            displaced: None,
            spawn_stalled: false,
            slot_holder: None,
        };
        let v = serde_json::to_value(&none).unwrap();
        assert!(
            v.get("slotHolder").is_none(),
            "no observed holder must omit the key, not serialize null"
        );
    }
}
