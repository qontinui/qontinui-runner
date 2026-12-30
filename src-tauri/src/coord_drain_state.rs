//! Coord's device drain, as THIS runner sees it — and the one gate every
//! autonomous local spawn passes through.
//!
//! Plan `2026-09-13-drained-runner-never-reaches-idle`, Phase 3 (D1, D2, D3,
//! D7). Coord's `POST /coord/fleet/drain` is the single quiesce lever for a
//! device. Coord enforces it at its own publish seam, but a runner also spawns
//! work coord never publishes — looping agents, stewards, boot resume and
//! restore, the scheduler, the continuation claim-error arm — so the runner
//! reads the drain too and defers those spawns itself (D1). There is no second,
//! runner-local switch: one lever, two enforcement points.
//!
//! ## Where the state comes from (D2)
//!
//! * The 30 s `POST /coord/devices/register` heartbeat response carries
//!   `drain: {state: clear|drained|unreadable, until?}` — no `reason` (the route
//!   is anonymous). [`HeartbeatOutcome::Registered`] feeds it in.
//! * `GET /coord/devices/me/drain` (device JWT) answers
//!   `{device_id, as_of, state, until?, reason?}`. Read once at boot
//!   ([`boot_read`]) before any restore or resume, and on every transition INTO
//!   `drained` so the banner can show the operator's reason. A secondary
//!   instance sends no heartbeat (the primary owns the machine payload), so it
//!   reads this route on the heartbeat's cadence instead.
//!
//! ## The cached state
//!
//! [`CoordDrainState`]:
//! * `Clear` — autonomous spawns run.
//! * `Drained { until, reason }` — autonomous spawns are DEFERRED, never
//!   discarded. An `until` in the past becomes `Clear` on the next read.
//! * `Unknown { since, cause }` — an unreadable/absent/unparseable drain
//!   answer, three missed heartbeats in a row, or no heartbeat tick for three
//!   intervals. FAIL-CLOSED for autonomous spawns (the same posture as coord's
//!   `DrainVerdict::Unreadable`), and never a trigger for wind-down. An absent
//!   field is NOT read as clear — served policy `verification-and-evidence`
//!   `unknown-must-not-render-as-a-default`. Only a successful read ends it: a
//!   failed read after a silence does not bring back the state from before
//!   the silence ([`DrainTracker::adopt_stale`]). One heartbeat tick that hangs
//!   to its timeout therefore reads `Unknown` until the next good read; the
//!   three-miss allowance covers reads that fail, not a silence. `since` is
//!   fixed for the whole episode, and the banner keys its dismissal on it; the
//!   `cause` is detail and is rewritten without an event ([`same_episode`]).
//! * `NotEnrolled { why }` — this runner is not a coord device at all (no
//!   `machine.json`, no coord URL, no tenant binding), so no device drain can
//!   exist for it. Autonomous spawns run. This is a KNOWN state, not an unknown
//!   one: coord has no device row it could drain, and treating a standalone
//!   runner as permanently "unknown" would silently switch its autonomy off.
//!
//! Operator-initiated spawns (the runner UI's own Tauri commands) always pass,
//! whatever the state (D3): an operator sitting at the runner must never find
//! their own "new terminal" button dead. The UI shows a draining banner instead.
//!
//! ## The dispatch role (a second, standing reason to defer)
//!
//! Coord serves the device's operator-chosen dispatch role BESIDE the drain on
//! both reads, as `dispatch_role` (`workhorse` | `bench` | `ci_node`; plan
//! `2026-10-02-fleet-machine-roles-workhorse-bench-ci-node`). A `bench` or
//! `ci_node` role closes the AGENT lane: coord sends that machine no sessions.
//! Coord enforces that on its own dispatch paths, but the runner's LOCAL
//! autonomous paths (boot tab restore, AI-session boot resume, steward
//! restart-after-drain, workflow auto-resume, looping agents, the scheduler)
//! never pass through coord, so the runner closes them itself: every autonomous
//! origin is deferred with [`DeferClass::RoleClosed`] while the last read role
//! closes the agent lane.
//!
//! The role is deliberately NOT folded into [`CoordDrainState`]. `state` stays
//! the drain's answer, so a role never triggers the drained-runner wind-down
//! (coord's `DeviceDrainWire` makes the same split: the sessions an operator
//! started at the box's own terminal are never governed). Operator origins pass
//! as they do under a drain. The CI lane is untouched: CI jobs are not
//! [`SpawnOrigin`]s and never reach this gate.
//!
//! A read that serves the key replaces the cached role; a read that omits it
//! (coord's failed role read, or any failed drain read) keeps it. A served
//! spelling this build does not know is a KNOWN role that closes nothing: the
//! drain alone decides.
//!
//! ### The role survives a restart, and an unread role fails closed
//!
//! Every role coord serves is persisted, with when it was observed and which
//! device it was served for, to `<runner_dir>/coord-dispatch-role.json`
//! ([`ROLE_FILE_NAME`]), and the cache is seeded from that file at boot before
//! the first read is folded ([`ensure_seeded`]). Without it a `ci_node` box
//! whose FIRST read after a restart omits the role (coord's role read failing
//! at that moment, while its drain read answers `clear`) would open every
//! autonomous door for that read, and for as long as coord kept failing.
//!
//! When there is neither a persisted role nor a served one, the role is
//! [`RoleReading::Unknown`], and that DEFERS autonomous spawns
//! ([`DeferClass::Unknown`]), exactly as an unknown drain does. Three reasons,
//! in order:
//!
//! 1. It is the posture coord itself takes on the same fact. Coord's
//!    `dispatch_role` module composes a failed role read into
//!    `LaneState::Unknown`, and its dispatchers refuse on it: "I could not
//!    read the roles" is not evidence the machine is a workhorse, and failing
//!    open would break the bench guarantee exactly while the operator is
//!    rebuilding the box. The runner's local lane would otherwise be the one
//!    door that fails open on a fact coord fails closed on.
//! 2. It is this module's own drain posture (`Unknown` defers; served policy
//!    `verification-and-evidence` `unknown-must-not-render-as-a-default`, whose
//!    consumer rule for a GATING consumer is "withhold clearance"), and
//!    `engineering-priorities` `capability-ships-enabled` BOUNDS: an unknown
//!    read retains the last known value and is never resolved to the
//!    permissive default.
//! 3. Its autonomy cost is bounded to a window that cannot recur: coord serves
//!    the key on every read whose role half succeeds (`workhorse` for a
//!    machine with no row), so the first such read resolves it, and from then
//!    on the persisted value covers every later restart. Only a runner that
//!    has NEVER been served a role, booting while coord's role read is
//!    failing, is held, and coord is holding the same machine at that moment.
//!
//! Operator origins pass as ever. A runner that is not a coord device (state
//! `NotEnrolled`, which the heartbeat reports only for a positively ABSENT
//! `machine.json`) has no role coord could serve it, so no reading holds it;
//! its reading is still kept in memory, so a box that turns out to be enrolled
//! after all finds its seeded role on the next read.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// Tauri event emitted on every state change (and whenever the deferred-work
/// count grows). Payload: [`CoordDrainSnapshot`].
pub const COORD_DRAIN_STATE_EVENT: &str = "coord-drain-state-changed";

/// Missed heartbeats in a row after which the cached state becomes `Unknown`
/// (D2: three × 30 s = 90 s).
pub const MISSED_HEARTBEATS_TO_UNKNOWN: u32 = 3;

/// Timeout for one `GET /coord/devices/me/drain`.
const ME_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Spawn origin (D7) and the drain gate (D3)
// ---------------------------------------------------------------------------

/// Why a session is being spawned — the D7 vocabulary, stamped by the spawner
/// rather than reconstructed later. The wire values ([`Self::as_wire`]) are the
/// contract's `intent.spawn_origin` vocabulary (C2). Coord checks only a
/// value's SHAPE, not its vocabulary (an earlier version of this comment
/// claimed it rejected anything else), so this enum is the only place the
/// vocabulary is closed. The run ledger sends them as the `spawn_origin` fact
/// of `POST /coord/session-runs` (plan
/// `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
/// Phase 4), where coord maps them to an initiator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnOrigin {
    /// A gate continuation delivered by coord.
    GateContinuation,
    /// A work-unit continuation delivered by coord.
    UnitContinuation,
    /// Any other coord-dispatched spawn (`spawn_requested`, condition checks,
    /// cross-machine handoffs). Coord's `dispatch_source` names the kind.
    CoordDispatch,
    /// A looping agent's spawn, relaunch or respawn.
    LoopingAgent,
    /// A steward started by anything other than the runner UI.
    Steward,
    /// A coord respawn request materialized on this device.
    Respawn,
    /// A scheduled task.
    Scheduler,
    /// Orchestration-loop fan-out.
    Orchestration,
    /// Boot-time resume or terminal-tab restore.
    BootResume,
    /// The runner UI's "new terminal" (and its other terminal commands).
    OperatorTerminal,
    /// The runner UI's "new chat".
    OperatorChat,
    /// A caller whose reason this runner cannot name (an HTTP or relay door).
    /// Treated as autonomous: fail closed.
    Unknown,
}

impl SpawnOrigin {
    /// Every variant, in declaration order.
    pub const ALL: [SpawnOrigin; 12] = [
        SpawnOrigin::GateContinuation,
        SpawnOrigin::UnitContinuation,
        SpawnOrigin::CoordDispatch,
        SpawnOrigin::LoopingAgent,
        SpawnOrigin::Steward,
        SpawnOrigin::Respawn,
        SpawnOrigin::Scheduler,
        SpawnOrigin::Orchestration,
        SpawnOrigin::BootResume,
        SpawnOrigin::OperatorTerminal,
        SpawnOrigin::OperatorChat,
        SpawnOrigin::Unknown,
    ];

    /// The `intent.spawn_origin` wire value (contract C2).
    pub fn as_wire(self) -> &'static str {
        match self {
            SpawnOrigin::GateContinuation => "gate_continuation",
            SpawnOrigin::UnitContinuation => "unit_continuation",
            SpawnOrigin::CoordDispatch => "coord_dispatch",
            SpawnOrigin::LoopingAgent => "looping_agent",
            SpawnOrigin::Steward => "steward",
            SpawnOrigin::Respawn => "respawn",
            SpawnOrigin::Scheduler => "scheduler",
            SpawnOrigin::Orchestration => "orchestration",
            SpawnOrigin::BootResume => "boot_resume",
            SpawnOrigin::OperatorTerminal => "operator_terminal",
            SpawnOrigin::OperatorChat => "operator_chat",
            SpawnOrigin::Unknown => "unknown",
        }
    }

    /// `false` only for the two operator origins — spawns an operator sitting
    /// at this runner asked for. Everything else, `Unknown` included, is
    /// autonomous and honours the drain.
    pub fn is_autonomous(self) -> bool {
        !matches!(
            self,
            SpawnOrigin::OperatorTerminal | SpawnOrigin::OperatorChat
        )
    }
}

impl std::fmt::Display for SpawnOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_wire())
    }
}

/// The operator-chosen kind of work coord sends this machine: coord's
/// `DispatchRole` (`qontinui-coord` `dispatch_role.rs`), as served in the
/// `dispatch_role` key beside the drain. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DispatchRole {
    /// Every lane open.
    Workhorse,
    /// No lane open: coord sends no CI and no sessions.
    Bench,
    /// CI only: the agent lane is closed.
    CiNode,
}

impl DispatchRole {
    /// Parse coord's wire spelling. `None` for a spelling this build does not
    /// know, which the caller treats exactly like an absent role.
    pub fn parse(s: &str) -> Option<DispatchRole> {
        match s {
            "workhorse" => Some(DispatchRole::Workhorse),
            "bench" => Some(DispatchRole::Bench),
            "ci_node" => Some(DispatchRole::CiNode),
            _ => None,
        }
    }

    /// Coord's wire spelling.
    pub fn as_wire(self) -> &'static str {
        match self {
            DispatchRole::Workhorse => "workhorse",
            DispatchRole::Bench => "bench",
            DispatchRole::CiNode => "ci_node",
        }
    }

    /// Whether this role closes the AGENT lane: coord's
    /// `lane_open(role, DrainLane::Agent) == false`.
    pub fn closes_agent_lane(self) -> bool {
        matches!(self, DispatchRole::Bench | DispatchRole::CiNode)
    }
}

/// What this runner knows about its dispatch role. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleReading {
    /// No coord read folded by this process has served a role, and no earlier
    /// one is persisted. Defers autonomous spawns: fail closed.
    Unknown,
    /// Known: `Some` for a role this build knows; `None` when coord served a
    /// spelling it does not know, or this runner is no coord device. `None`
    /// closes nothing.
    Known(Option<DispatchRole>),
}

impl RoleReading {
    /// The role, when one is known.
    pub fn role(self) -> Option<DispatchRole> {
        match self {
            RoleReading::Known(r) => r,
            RoleReading::Unknown => None,
        }
    }

    /// Whether a KNOWN role closes the agent lane.
    pub fn closes_agent_lane(self) -> bool {
        self.role().is_some_and(DispatchRole::closes_agent_lane)
    }

    /// Whether this reading withholds autonomous spawns: a closing role, or no
    /// reading at all.
    pub fn withholds_agent_lane(self) -> bool {
        matches!(self, RoleReading::Unknown) || self.closes_agent_lane()
    }
}

impl From<Option<DispatchRole>> for RoleReading {
    fn from(role: Option<DispatchRole>) -> Self {
        RoleReading::Known(role)
    }
}

/// Declares [`DeferClass`] and [`DeferClass::ALL`] from ONE list of variants,
/// so a class cannot be added without being in `ALL`, the list
/// [`DeferClass::from_code`] searches.
macro_rules! defer_classes {
    ($($(#[$attr:meta])* $variant:ident),+ $(,)?) => {
        /// Why the drain deferred a spawn: coord said `drained`, or the state is
        /// unknown. `Unknown` (code `drain_unreadable`) covers an unknown dispatch
        /// role as well as an unknown drain, exactly as coord's own
        /// `LaneState::Unknown` composes a failed role read and a failed drain read
        /// into one answer; the reason text says which. Carried on the deferral itself so every surface reporting it (a
        /// 409 body, a continuation stamp) names the class the DECISION saw, never a
        /// later re-read that may already have moved.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum DeferClass {
            $($(#[$attr])* $variant),+
        }

        impl DeferClass {
            /// Every class, in declaration order.
            pub const ALL: [DeferClass; [$(DeferClass::$variant),+].len()] =
                [$(DeferClass::$variant),+];
        }
    };
}

defer_classes! {
    Drained,
    Unknown,
    /// The device's dispatch role closes the agent lane (`bench` / `ci_node`).
    RoleClosed,
}

impl DeferClass {
    /// The class whose [`Self::code`] is `code` — the reading a caller of a
    /// spawn door needs to tell the door's drain-gate deferral (a 409 whose
    /// body carries this code) from any other refusal.
    pub fn from_code(code: &str) -> Option<DeferClass> {
        Self::ALL.into_iter().find(|class| class.code() == code)
    }

    /// The refusal code, matching coord's own 409 vocabulary (contract C5).
    pub fn code(self) -> &'static str {
        match self {
            DeferClass::Drained => "device_drained",
            DeferClass::Unknown => "drain_unreadable",
            // Coord's own refusal code for the same condition
            // (`dispatch_role::ROLE_CLOSES_AGENT_LANE`).
            DeferClass::RoleClosed => "role_closes_agent_lane",
        }
    }

    /// The [`CoordDrainState::label`] of the state that deferred, or
    /// `role_closed` when the dispatch role did.
    pub fn label(self) -> &'static str {
        match self {
            DeferClass::Drained => "drained",
            DeferClass::Unknown => "unknown",
            DeferClass::RoleClosed => "role_closed",
        }
    }
}

/// The drain gate's answer for one spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainGate {
    /// Spawn.
    Allow,
    /// Do not spawn now; leave the work where it will be picked up again once
    /// the drain lifts. `reason` is operator-readable.
    Defer { reason: String, class: DeferClass },
}

impl DrainGate {
    pub fn allows(&self) -> bool {
        matches!(self, DrainGate::Allow)
    }
}

/// The gate for `origin` against the CURRENT cached state and dispatch role.
/// Cheap and synchronous; never performs I/O.
pub fn drain_gate(origin: SpawnOrigin) -> DrainGate {
    let (state, role) = current_with_role();
    gate_with_role_at(&state, role, origin, Utc::now())
}

/// [`drain_gate`], also recording a deferral of `work_key` so the banner's
/// deferred-work count includes it. Use a key that identifies the WORK (a gate
/// id, an agent id, a steward kind), so a supervisor asking every tick counts
/// once.
pub fn drain_gate_for_work(origin: SpawnOrigin, work_key: &str) -> DrainGate {
    let gate = drain_gate(origin);
    if !gate.allows() {
        record_deferral(origin, work_key);
    }
    gate
}

/// Longest caller-supplied component a deferral key may carry verbatim.
/// Anything longer is digested by [`bounded_work_key`].
pub const MAX_WORK_KEY_TAIL: usize = 48;

/// Hard cap on distinct deferral keys held at once (see [`record_deferral`]).
pub const MAX_DEFERRED_KEYS: usize = 512;

/// Build a deferral key whose caller-supplied half is BOUNDED.
///
/// Several doors key their deferral on a string the CALLER chose — a terminal
/// title, a relay `request_id`. Left verbatim, a caller could grow the banner's
/// `deferred` set (and each key's length) without limit simply by varying that
/// string, which is a remote-influenced allocation in a process an operator is
/// watching. The caller-supplied tail is therefore passed through only while it
/// is short and made of key-safe characters; anything else is replaced by a
/// fixed-width digest of it, so the key stays stable per distinct caller value,
/// stays readable for the ordinary case, and can never exceed
/// `prefix.len() + 1 + MAX_WORK_KEY_TAIL`.
///
/// CARDINALITY is bounded separately, by [`MAX_DEFERRED_KEYS`] — a digest keeps
/// each key small but a caller varying its input still produces distinct keys.
pub fn bounded_work_key(prefix: &str, raw: &str) -> String {
    let plain = raw.len() <= MAX_WORK_KEY_TAIL
        && !raw.is_empty()
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'));
    if plain {
        return format!("{prefix}:{raw}");
    }
    // FNV-1a — a stable, dependency-free digest. This is a bounding device, not
    // a security boundary: a collision merges two callers' deferrals into one
    // banner row, which costs a count, not a decision.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in raw.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{prefix}:#{hash:016x}")
}

/// PURE: the gate for `origin` against `state`.
pub fn gate_for(state: &CoordDrainState, origin: SpawnOrigin) -> DrainGate {
    gate_for_at(state, origin, Utc::now())
}

/// PURE: [`gate_for`] at `now`. A drain whose `until` has passed is over, so it
/// allows — whether or not a read has folded the expiry in yet.
pub fn gate_for_at(state: &CoordDrainState, origin: SpawnOrigin, now: DateTime<Utc>) -> DrainGate {
    if !origin.is_autonomous() {
        return DrainGate::Allow;
    }
    match state {
        CoordDrainState::Clear | CoordDrainState::NotEnrolled { .. } => DrainGate::Allow,
        CoordDrainState::Drained { until: Some(u), .. } if *u <= now => DrainGate::Allow,
        CoordDrainState::Drained { until, reason } => {
            let until = until
                .map(|u| format!(" until {}", u.to_rfc3339()))
                .unwrap_or_default();
            let reason = reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            DrainGate::Defer {
                reason: format!(
                    "coord has drained this device{until}{reason} — the autonomous {origin} \
                     spawn is deferred and runs once the drain lifts"
                ),
                class: DeferClass::Drained,
            }
        }
        CoordDrainState::Unknown { cause, .. } => DrainGate::Defer {
            reason: format!(
                "coord drain state unknown ({cause}) — autonomous spawns paused, so the \
                 {origin} spawn is deferred until the state is read again"
            ),
            class: DeferClass::Unknown,
        },
    }
}

/// PURE: the KNOWN dispatch role's half of the gate. Defers an autonomous
/// `origin` when a known role closes the agent lane; allows otherwise. An
/// [`RoleReading::Unknown`] role is not decided here but in
/// [`gate_with_role_at`], AFTER the drain, so a drained device still reports
/// its drain (and its reason) rather than the unknown role.
pub fn role_gate(role: impl Into<RoleReading>, origin: SpawnOrigin) -> DrainGate {
    match role.into().role() {
        Some(role) if origin.is_autonomous() && role.closes_agent_lane() => DrainGate::Defer {
            // Same shape as the drain reasons: the state, then ONE " — " tail
            // carrying the promise, which `relay_create_drain_message` strips.
            reason: format!(
                "coord's dispatch role for this device is `{}`, which closes the agent \
                 lane — the autonomous {origin} spawn is deferred and runs only if the \
                 role changes",
                role.as_wire()
            ),
            class: DeferClass::RoleClosed,
        },
        _ => DrainGate::Allow,
    }
}

/// PURE: the full gate: a known closing role, then the drain, then an unknown
/// role. A known closing role is checked first because it is the standing fact
/// (coord reports a role over a drain when both close a lane, for the same
/// reason). An unknown role defers last, as [`DeferClass::Unknown`] — the
/// class coord's own `LaneState::Unknown` composes a failed role read into.
pub fn gate_with_role_at(
    state: &CoordDrainState,
    role: impl Into<RoleReading>,
    origin: SpawnOrigin,
    now: DateTime<Utc>,
) -> DrainGate {
    let role = role.into();
    // A runner that is no coord device has no role coord could serve it, so
    // no reading — known, persisted or unknown — holds it. (The reading is
    // still KEPT in memory, so a later enrolled read finds it.)
    if matches!(state, CoordDrainState::NotEnrolled { .. }) {
        return gate_for_at(state, origin, now);
    }
    if let defer @ DrainGate::Defer { .. } = role_gate(role, origin) {
        return defer;
    }
    match gate_for_at(state, origin, now) {
        DrainGate::Allow if role == RoleReading::Unknown && origin.is_autonomous() => {
            DrainGate::Defer {
                // One " — " tail, like every other reason
                // (`relay_create_drain_message` strips it).
                reason: format!(
                    "coord's dispatch role for this device is unknown (not served since the \
                     runner started, and none persisted) — autonomous spawns paused, so the \
                     {origin} spawn is deferred until coord serves the role"
                ),
                class: DeferClass::Unknown,
            }
        }
        gate => gate,
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// The cached drain state. See the module docs for each variant's meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordDrainState {
    Clear,
    Drained {
        until: Option<DateTime<Utc>>,
        /// Served only by `GET /coord/devices/me/drain` (and the `read_back` of
        /// a `me/hold` / `me/release` answer). `None` both before that read
        /// lands and when the operator gave no reason;
        /// [`current_with_reason_read`] tells the two apart.
        reason: Option<String>,
    },
    Unknown {
        since: DateTime<Utc>,
        cause: String,
    },
    NotEnrolled {
        why: &'static str,
    },
}

impl CoordDrainState {
    /// Stable label: `clear` | `drained` | `unknown` | `not_enrolled`.
    pub fn label(&self) -> &'static str {
        match self {
            CoordDrainState::Clear => "clear",
            CoordDrainState::Drained { .. } => "drained",
            CoordDrainState::Unknown { .. } => "unknown",
            CoordDrainState::NotEnrolled { .. } => "not_enrolled",
        }
    }

    /// Whether AUTONOMOUS spawns may run — `Clear` or `NotEnrolled`.
    pub fn allows_autonomous_spawns(&self) -> bool {
        matches!(
            self,
            CoordDrainState::Clear | CoordDrainState::NotEnrolled { .. }
        )
    }
}

/// One read of coord's drain answer, before it is folded into the state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainObservation {
    Clear,
    Drained {
        until: Option<DateTime<Utc>>,
        reason: Option<String>,
    },
    /// Coord answered `state: "unreadable"`.
    Unreadable,
    /// The response carried no drain object, or one this build cannot parse.
    Absent {
        detail: String,
    },
    /// This runner is not a coord device.
    NotEnrolled {
        why: &'static str,
    },
}

#[derive(Debug, Deserialize)]
struct DrainWire {
    state: String,
    #[serde(default)]
    until: Option<DateTime<Utc>>,
    #[serde(default)]
    reason: Option<String>,
}

fn observation_from_wire(value: &serde_json::Value) -> DrainObservation {
    match serde_json::from_value::<DrainWire>(value.clone()) {
        Ok(w) => match w.state.as_str() {
            "clear" => DrainObservation::Clear,
            "drained" => DrainObservation::Drained {
                until: w.until,
                reason: w.reason.filter(|r| !r.trim().is_empty()),
            },
            "unreadable" => DrainObservation::Unreadable,
            other => DrainObservation::Absent {
                detail: format!("unrecognised drain state {other:?}"),
            },
        },
        Err(e) => DrainObservation::Absent {
            detail: format!("drain object did not parse: {e}"),
        },
    }
}

/// What one drain read said about the dispatch role.
///
/// Two different absences, kept apart because coord gives them different
/// meanings (`qontinui-coord` `dispatch_role::device_drain_wire_from`): when
/// coord's ROLE read succeeds it ALWAYS serves a role (`workhorse` for a
/// machine with no row), and it omits the key only when that read FAILED,
/// while still serving a readable drain `state`. So a missing key is a failed
/// read of the role, never "the role is gone": it keeps the cached role. A
/// coord that predates the role feature never sends the key, so a runner that
/// has never been served a role keeps it [`RoleReading::Unknown`] and defers
/// autonomous spawns for as long as it talks to that coord — the deliberate
/// fail-closed posture of the module docs, not a compatibility mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServedRole {
    /// The key is absent (or not a string, or the body did not parse): the
    /// role was not read. Keeps the cached role.
    NotServed,
    /// The key is present: `Some` for a spelling this build knows, `None` for
    /// one it does not (a KNOWN role that closes nothing: the drain decides).
    Served(Option<DispatchRole>),
}

/// PURE: the `dispatch_role` key of a drain object.
fn role_from_wire(value: &serde_json::Value) -> ServedRole {
    match value.get("dispatch_role").and_then(|v| v.as_str()) {
        Some(s) => ServedRole::Served(DispatchRole::parse(s)),
        None => ServedRole::NotServed,
    }
}

/// PURE: the dispatch role out of a `POST /coord/devices/register` response
/// body (the `dispatch_role` key of its `drain` object).
pub fn parse_register_role(body: &str) -> ServedRole {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|json| json.get("drain").map(role_from_wire))
        .unwrap_or(ServedRole::NotServed)
}

/// PURE: the dispatch role out of a `GET /coord/devices/me/drain` 200 body.
pub fn parse_me_drain_role(body: &str) -> ServedRole {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .map(|json| role_from_wire(&json))
        .unwrap_or(ServedRole::NotServed)
}

/// PURE: the `drain` object out of a `POST /coord/devices/register` response
/// body. A body with no `drain` key is `Absent`, never `Clear`.
pub fn parse_register_response(body: &str) -> DrainObservation {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        return DrainObservation::Absent {
            detail: "register response is not JSON".to_string(),
        };
    };
    match json.get("drain") {
        Some(drain) if !drain.is_null() => observation_from_wire(drain),
        _ => DrainObservation::Absent {
            detail: "register response carried no `drain` object (coord predates Phase 2?)"
                .to_string(),
        },
    }
}

/// PURE: a `GET /coord/devices/me/drain` 200 body (the drain object flattened
/// beside `device_id` / `as_of`).
pub fn parse_me_drain_response(body: &str) -> DrainObservation {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(json) => observation_from_wire(&json),
        Err(_) => DrainObservation::Absent {
            detail: "me/drain response is not JSON".to_string(),
        },
    }
}

/// PURE: one drain object as coord serves it (`DeviceDrainWire`), wherever it
/// is nested, with the dispatch role beside it — e.g. the `read_back` of a
/// `me/hold` or `me/release` answer.
pub(crate) fn parse_drain_object(value: &serde_json::Value) -> (DrainObservation, ServedRole) {
    (observation_from_wire(value), role_from_wire(value))
}

/// What one fold changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Transition {
    /// From [`DrainTracker`]: the tracked state is different from before. From
    /// [`fold`]: the current state is a different episode from the last one
    /// announced ([`same_episode`]), so it is worth an event and a log line.
    pub changed: bool,
    /// The state became `Drained` from something else, or its `until` moved —
    /// the caller should read `me/drain` for the reason.
    pub entered_drained: bool,
}

/// PURE state machine over observations and missed reads.
#[derive(Debug, Clone)]
pub struct DrainTracker {
    state: CoordDrainState,
    misses: u32,
    /// The drain (`until`, `reason`) an `Unknown` interrupted, kept while the
    /// state stays `Unknown`. The heartbeat never carries `reason`, so when the
    /// same drain comes back this is where its reason is found. Otherwise the
    /// banner would depend on one `me/drain` read that is never retried.
    interrupted_drain: Option<(Option<DateTime<Utc>>, Option<String>)>,
    /// The `until` of the drain whose reason a `me/drain` read has supplied
    /// ([`Self::observe_read`]), so a `reason: None` under it means "the
    /// operator gave none" rather than "not read yet". Forgotten by
    /// [`Self::replace_state`] whenever the state leaves `Drained` or its
    /// `until` moves.
    reason_read_for: Option<Option<DateTime<Utc>>>,
}

impl DrainTracker {
    /// The boot state: `Unknown` until the first read lands.
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            state: CoordDrainState::Unknown {
                since: now,
                cause: "coord drain state not read yet".to_string(),
            },
            misses: 0,
            interrupted_drain: None,
            reason_read_for: None,
        }
    }

    /// The single writer of `state`, which keeps `interrupted_drain` and
    /// `reason_read_for` in step.
    fn replace_state(&mut self, next: CoordDrainState) {
        let same_drain = matches!(
            (&self.state, &next),
            (
                CoordDrainState::Drained { until: a, .. },
                CoordDrainState::Drained { until: b, .. },
            ) if a == b
        );
        if !same_drain {
            self.reason_read_for = None;
        }
        match (&self.state, &next) {
            (CoordDrainState::Drained { until, reason }, CoordDrainState::Unknown { .. }) => {
                self.interrupted_drain = Some((*until, reason.clone()));
            }
            (CoordDrainState::Unknown { .. }, CoordDrainState::Unknown { .. }) => {}
            _ => self.interrupted_drain = None,
        }
        self.state = next;
    }

    /// The reason last read for the drain ending at `until`, if this tracker
    /// still remembers that drain.
    fn remembered_reason(&self, until: Option<DateTime<Utc>>) -> Option<String> {
        match (&self.state, &self.interrupted_drain) {
            (CoordDrainState::Drained { until: u, reason }, _) if *u == until => reason.clone(),
            (CoordDrainState::Unknown { .. }, Some((u, reason))) if *u == until => reason.clone(),
            _ => None,
        }
    }

    pub fn state(&self) -> &CoordDrainState {
        &self.state
    }

    /// Whether the current state is `Drained` and a `me/drain` read has
    /// supplied the reason for THIS drain (same `until`) — so its `reason` is
    /// what coord serves, including `None` for a drain given no reason.
    pub fn reason_read(&self) -> bool {
        matches!(
            &self.state,
            CoordDrainState::Drained { until, .. } if self.reason_read_for == Some(*until)
        )
    }

    fn unknown_since(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        match &self.state {
            CoordDrainState::Unknown { since, .. } => *since,
            _ => now,
        }
    }

    /// Take over an `Unknown` that staleness produced ([`effective_state`])
    /// while the tracked state still holds the last known one. Call it before
    /// folding the next read.
    ///
    /// Without it, two things go wrong on the first read after a silence:
    ///
    /// * a FAILED read restores the stale `Clear`. A miss under the
    ///   three-miss budget leaves the tracked state alone, and the fold resets
    ///   the staleness clock, so the state goes back to `Clear` even though
    ///   nothing was read. That is fail-open.
    /// * an `Unknown` that IS tracked (an `unreadable` answer, or a third miss)
    ///   takes `since = now`. The episode has been unknown since the last fold,
    ///   and the banner keys its dismissal on `since`, so the dismissal resets.
    ///
    /// A drain it replaces is remembered (`interrupted_drain`), so that drain's
    /// reason survives the silence.
    pub fn adopt_stale(&mut self, effective: &CoordDrainState) {
        if matches!(effective, CoordDrainState::Unknown { .. })
            && !matches!(self.state, CoordDrainState::Unknown { .. })
        {
            self.replace_state(effective.clone());
        }
    }

    fn set(&mut self, next: CoordDrainState) -> Transition {
        let entered_drained = match (&self.state, &next) {
            (
                CoordDrainState::Drained { until: a, .. },
                CoordDrainState::Drained { until: b, .. },
            ) => a != b,
            (_, CoordDrainState::Drained { .. }) => true,
            _ => false,
        };
        let changed = self.state != next;
        self.replace_state(next);
        Transition {
            changed,
            entered_drained,
        }
    }

    /// Fold one successful read.
    pub fn observe(&mut self, obs: DrainObservation, now: DateTime<Utc>) -> Transition {
        self.fold(obs, now, true)
    }

    /// Fold one successful `me/drain` read and — when the folded state is
    /// `Drained` — record that this drain's reason has been read. Unlike
    /// [`Self::observe`] it carries no earlier reason forward: the read's
    /// reason is what coord serves now, so a reason coord stopped serving for
    /// the same `until` is dropped rather than kept and marked read. The
    /// register heartbeat never carries `reason`, so it folds through plain
    /// [`Self::observe`] and leaves the mark alone.
    pub fn observe_read(&mut self, obs: DrainObservation, now: DateTime<Utc>) -> Transition {
        let t = self.fold(obs, now, false);
        if let CoordDrainState::Drained { until, .. } = &self.state {
            self.reason_read_for = Some(*until);
        }
        t
    }

    /// The shared fold. `carry_reason` keeps the remembered reason for the same
    /// drain when the observation has none — right for the register heartbeat,
    /// wrong for a `me/drain` read (see [`Self::observe_read`]).
    fn fold(
        &mut self,
        obs: DrainObservation,
        now: DateTime<Utc>,
        carry_reason: bool,
    ) -> Transition {
        self.misses = 0;
        let next = match obs {
            DrainObservation::Clear => CoordDrainState::Clear,
            DrainObservation::Drained { until, reason } => {
                if until.is_some_and(|u| u <= now) {
                    // An expired drain is over, whatever the payload still says.
                    CoordDrainState::Clear
                } else {
                    // The heartbeat never carries `reason`; keep the one the
                    // last me/drain read supplied for this same drain, also
                    // across an `Unknown` that interrupted it.
                    let reason = match reason {
                        None if carry_reason => self.remembered_reason(until),
                        served => served,
                    };
                    CoordDrainState::Drained { until, reason }
                }
            }
            DrainObservation::Unreadable => CoordDrainState::Unknown {
                since: self.unknown_since(now),
                cause: "coord answered drain state `unreadable`".to_string(),
            },
            DrainObservation::Absent { detail } => CoordDrainState::Unknown {
                since: self.unknown_since(now),
                cause: detail,
            },
            DrainObservation::NotEnrolled { why } => CoordDrainState::NotEnrolled { why },
        };
        self.set(next)
    }

    /// Fold one FAILED read (heartbeat error, me/drain transport failure).
    /// The third consecutive miss makes the state `Unknown`; an already-unknown
    /// state takes the newest cause.
    pub fn miss(&mut self, cause: &str, now: DateTime<Utc>) -> Transition {
        self.misses = self.misses.saturating_add(1);
        if matches!(self.state, CoordDrainState::Unknown { .. })
            || self.misses >= MISSED_HEARTBEATS_TO_UNKNOWN
        {
            let next = CoordDrainState::Unknown {
                since: self.unknown_since(now),
                cause: format!(
                    "{} consecutive failed drain read(s); last: {cause}",
                    self.misses
                ),
            };
            // A cause-only rewrite of an existing Unknown is not a change worth
            // an event per tick.
            let was_unknown = matches!(self.state, CoordDrainState::Unknown { .. });
            let mut t = self.set(next);
            if was_unknown {
                t.changed = false;
            }
            return t;
        }
        Transition::default()
    }
}

/// PURE: apply the no-tick staleness rule. A tracker that has not been folded
/// for `stale_after` reads as `Unknown` — a wedged heartbeat must not leave a
/// stale `Clear` in force.
pub fn effective_state(
    tracked: &CoordDrainState,
    last_fold: Instant,
    last_fold_at: DateTime<Utc>,
    stale_after: Duration,
    now: Instant,
    now_utc: DateTime<Utc>,
) -> CoordDrainState {
    if matches!(tracked, CoordDrainState::Unknown { .. }) {
        return tracked.clone();
    }
    // An expired drain is over the moment its deadline passes, not a heartbeat
    // later.
    if let CoordDrainState::Drained { until: Some(u), .. } = tracked {
        if *u <= now_utc {
            return CoordDrainState::Clear;
        }
    }
    let age = now.saturating_duration_since(last_fold);
    if age > stale_after {
        return CoordDrainState::Unknown {
            since: last_fold_at,
            cause: format!(
                "no drain read for {}s (the heartbeat is not ticking)",
                age.as_secs()
            ),
        };
    }
    tracked.clone()
}

/// PURE: whether `a` and `b` are the same drain episode, so moving from one to
/// the other needs no event and no transition log.
///
/// Two `Unknown`s are the same episode when their `since` matches. The `cause`
/// is rewritten on every read: a miss count, or a stale age in seconds. That is
/// detail, not a new episode. Every other pair is compared in full, so a
/// drained `reason` filled in by `me/drain` is still a change.
pub fn same_episode(a: &CoordDrainState, b: &CoordDrainState) -> bool {
    match (a, b) {
        (CoordDrainState::Unknown { since: x, .. }, CoordDrainState::Unknown { since: y, .. }) => {
            x == y
        }
        _ => a == b,
    }
}

// ---------------------------------------------------------------------------
// Process-global cache
// ---------------------------------------------------------------------------

struct Inner {
    tracker: DrainTracker,
    last_fold: Instant,
    last_fold_at: DateTime<Utc>,
    /// Distinct deferred work items since the drain began, `(origin, key)`.
    deferred: BTreeSet<(SpawnOrigin, String)>,
    /// Whether `deferred` has hit [`MAX_DEFERRED_KEYS`], so its length is a
    /// floor rather than a total. Reported, never hidden.
    deferred_capped: bool,
    /// The state the last event carried, so staleness transitions that happen
    /// between folds are still emitted by the next getter-driven check.
    last_emitted: Option<CoordDrainState>,
    /// Whether any read (or failed read) has been folded since boot.
    folded_once: bool,
    /// The dispatch role: what the last read that SERVED one said, or the
    /// persisted one it was seeded from at boot, or `Unknown`. Kept across
    /// failed reads.
    dispatch_role: RoleReading,
    /// Where `dispatch_role` came from, and when coord served it.
    role_provenance: RoleProvenance,
    /// The `observed_at` this process last persisted, so a steady role is
    /// rewritten at most every [`ROLE_PERSIST_REFRESH`].
    role_persisted_at: Option<DateTime<Utc>>,
}

/// Where the cached dispatch role came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleProvenance {
    /// Nothing: the role is `Unknown`.
    None,
    /// A coord read folded by this process, at `observed_at`.
    Coord { observed_at: DateTime<Utc> },
    /// The persisted file, which coord served at `observed_at`, before this
    /// process started. Not yet re-confirmed by coord.
    Persisted { observed_at: DateTime<Utc> },
}

impl RoleProvenance {
    fn observed_at(self) -> Option<DateTime<Utc>> {
        match self {
            RoleProvenance::Coord { observed_at } | RoleProvenance::Persisted { observed_at } => {
                Some(observed_at)
            }
            RoleProvenance::None => None,
        }
    }
}

/// PURE: the snapshot's `dispatch_role_source`, derived from the state and the
/// reading TOGETHER (never stored), so it always describes what the gate is
/// doing: `not_enrolled` whenever the state is (no role applies), else
/// `unknown` for an unknown role, else where the known role came from.
fn role_source_label(
    state: &CoordDrainState,
    role: RoleReading,
    provenance: RoleProvenance,
) -> &'static str {
    match (state, role, provenance) {
        (CoordDrainState::NotEnrolled { .. }, _, _) => "not_enrolled",
        (_, RoleReading::Unknown, _) => "unknown",
        (_, _, RoleProvenance::Persisted { .. }) => "persisted",
        // A known role is always set by a served read or a seed.
        (_, _, RoleProvenance::Coord { .. } | RoleProvenance::None) => "coord",
    }
}

struct Global {
    inner: Mutex<Inner>,
    tx: tokio::sync::watch::Sender<CoordDrainState>,
    boot_read_done: tokio::sync::Notify,
    boot_read_finished: std::sync::atomic::AtomicBool,
    /// Whether [`ensure_seeded`] has run in this process.
    role_seeded: std::sync::atomic::AtomicBool,
}

fn global() -> &'static Global {
    static GLOBAL: OnceLock<Global> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        let now = Utc::now();
        let tracker = DrainTracker::new(now);
        let (tx, _rx) = tokio::sync::watch::channel(tracker.state().clone());
        Global {
            inner: Mutex::new(Inner {
                tracker,
                last_fold: Instant::now(),
                last_fold_at: now,
                deferred: BTreeSet::new(),
                deferred_capped: false,
                last_emitted: None,
                folded_once: false,
                dispatch_role: RoleReading::Unknown,
                role_provenance: RoleProvenance::None,
                role_persisted_at: None,
            }),
            tx,
            boot_read_done: tokio::sync::Notify::new(),
            boot_read_finished: std::sync::atomic::AtomicBool::new(false),
            role_seeded: std::sync::atomic::AtomicBool::new(false),
        }
    })
}

fn lock_inner() -> std::sync::MutexGuard<'static, Inner> {
    match global().inner.lock() {
        Ok(g) => g,
        // The contents are plain values that stay valid across a panic.
        Err(e) => e.into_inner(),
    }
}

fn heartbeat_interval() -> Duration {
    let secs: u64 = std::env::var("COORD_HEARTBEAT_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30)
        .max(1);
    Duration::from_secs(secs)
}

/// How long without a fold before the cached state reads `Unknown`: three
/// heartbeat intervals plus one read timeout of slack.
fn stale_after() -> Duration {
    heartbeat_interval() * MISSED_HEARTBEATS_TO_UNKNOWN + ME_DRAIN_TIMEOUT
}

fn current_locked(inner: &Inner) -> CoordDrainState {
    current_at(inner, Instant::now(), Utc::now(), stale_after())
}

/// PURE: [`current_locked`] at an explicit clock.
fn current_at(
    inner: &Inner,
    now: Instant,
    now_utc: DateTime<Utc>,
    stale_after: Duration,
) -> CoordDrainState {
    effective_state(
        inner.tracker.state(),
        inner.last_fold,
        inner.last_fold_at,
        stale_after,
        now,
        now_utc,
    )
}

/// Whether autonomous spawns run under `state` and `role` — DEFINED as the
/// gate's answer for an autonomous origin, so the replay edges, the snapshot,
/// the deferral count and the wind-down's undrain hold can never disagree with
/// what a spawn door decides.
pub fn autonomous_allowed(state: &CoordDrainState, role: RoleReading) -> bool {
    gate_with_role_at(state, role, SpawnOrigin::Scheduler, Utc::now()).allows()
}

/// Whether autonomous spawns run right now: the drain AND the dispatch role.
/// The edge detectors that replay deferred work use this rather than
/// [`CoordDrainState::allows_autonomous_spawns`], which sees the drain alone.
pub fn autonomous_spawns_allowed_now() -> bool {
    let (state, role) = current_with_role();
    autonomous_allowed(&state, role)
}

/// The cached dispatch role: served by coord, seeded from the persisted file,
/// or `Unknown`. Cheap and synchronous.
pub fn current_dispatch_role() -> RoleReading {
    lock_inner().dispatch_role
}

/// The current state. Cheap and synchronous: one mutex, no I/O.
pub fn current() -> CoordDrainState {
    current_with_role().0
}

/// [`current`] and the cached dispatch role, read under ONE lock. A live gate
/// must use this rather than `current()` followed by
/// [`current_dispatch_role`]: a fold landing between two separate reads could
/// pair a state from before it with a role from after it, and allow a spawn
/// that neither reading allows.
pub fn current_with_role() -> (CoordDrainState, RoleReading) {
    let (state, role, ()) = current_and(|_| ());
    (state, role)
}

/// [`current`] plus whether its reason has been read
/// ([`DrainTracker::reason_read`]): `true` only when the returned state is
/// `Drained` and that drain's `me/drain` read has landed, so its
/// `reason: None` means the operator gave none. Both come from ONE lock; the
/// flag is forced `false` when staleness or expiry turned the returned state
/// into something other than `Drained`.
pub(crate) fn current_with_reason_read() -> (CoordDrainState, bool) {
    let (state, _, read) = current_and(|inner| inner.tracker.reason_read());
    let read = read && matches!(state, CoordDrainState::Drained { .. });
    (state, read)
}

/// The current state, the cached dispatch role and `also(inner)`, read under
/// ONE lock, publishing a staleness flip a reader observed.
fn current_and<T>(also: impl FnOnce(&Inner) -> T) -> (CoordDrainState, RoleReading, T) {
    let (state, role, extra, emit) = {
        let mut inner = lock_inner();
        let (state, emit) = read_locked(&mut inner, Instant::now(), Utc::now(), stale_after());
        let role = inner.dispatch_role;
        let extra = also(&inner);
        if emit {
            // Published under the lock, so a fold that lands right after this
            // read cannot have its newer state overwritten by this older one.
            // Lock order is `inner` then the watch; no watch borrow is ever
            // held across a call into this module.
            global().tx.send_replace(state.clone());
        }
        (state, role, extra, emit)
    };
    if emit {
        // A staleness flip observed by a reader, not by a fold.
        log_transition(&state, role);
        emit_snapshot();
    }
    (state, role, extra)
}

/// PURE: [`current`]'s locked half at an explicit clock. Returns the state and
/// whether it is a new episode to announce. Nothing is announced before the
/// first fold.
fn read_locked(
    inner: &mut Inner,
    now: Instant,
    now_utc: DateTime<Utc>,
    stale_after: Duration,
) -> (CoordDrainState, bool) {
    let state = current_at(inner, now, now_utc, stale_after);
    // `same_episode`, not `!=`: a stale `Unknown`'s cause carries its age in
    // seconds, so a full compare would emit on every call.
    let emit = inner
        .last_emitted
        .as_ref()
        .is_some_and(|last| !same_episode(last, &state));
    if emit {
        inner.last_emitted = Some(state.clone());
        if autonomous_allowed(&state, inner.dispatch_role) {
            inner.deferred.clear();
            inner.deferred_capped = false;
        }
    }
    (state, emit)
}

/// Everything the UI and `/restart-readiness` render.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoordDrainSnapshot {
    /// `clear` | `drained` | `unknown` | `not_enrolled`.
    pub state: &'static str,
    /// Whether autonomous spawns run right now: the drain AND the dispatch role
    /// both allow them.
    pub autonomous_spawns_allowed: bool,
    /// The cached dispatch role (`workhorse` | `bench` | `ci_node`); `None`
    /// when none is known, or coord served a spelling this build does not know.
    pub dispatch_role: Option<&'static str>,
    /// Where that role came from: `coord` (a read this process folded),
    /// `persisted` (the file a previous run wrote, not yet re-confirmed),
    /// `not_enrolled` (no coord device, so no role), or `unknown` (nothing:
    /// autonomous spawns are deferred until coord serves one).
    pub dispatch_role_source: &'static str,
    /// When coord served the role (for `coord` and `persisted`).
    pub dispatch_role_observed_at: Option<DateTime<Utc>>,
    /// `true` when that role closes the agent lane, which defers every
    /// autonomous spawn whatever `state` says.
    pub agent_lane_closed_by_role: bool,
    /// Whether THIS runner owns the device's shared root state (the primary).
    /// The drain is device-wide, so a secondary reads the primary's account hold;
    /// the banner needs this to say whose accounts it is about.
    pub owns_shared_root_state: bool,
    pub until: Option<DateTime<Utc>>,
    pub reason: Option<String>,
    /// For `unknown`: since when.
    pub since: Option<DateTime<Utc>>,
    /// For `unknown`: why; for `not_enrolled`: what is missing.
    pub cause: Option<String>,
    /// Distinct autonomous work items deferred since the drain began.
    pub deferred_count: usize,
    /// `true` once the [`MAX_DEFERRED_KEYS`] cap was hit, which makes
    /// `deferred_count` a FLOOR rather than a total. `false` in every ordinary
    /// drain.
    pub deferred_capped: bool,
    /// The same count split by `SpawnOrigin` wire value.
    pub deferred_by_origin: BTreeMap<String, usize>,
    /// When the state was last folded from a coord read (or a failed one).
    pub last_read_at: DateTime<Utc>,
    /// `true` while the boot read has not finished AND nothing has been folded
    /// yet — the `unknown` it reports is "not read yet", which the banner does
    /// not flash at boot.
    pub boot_read_pending: bool,
}

fn snapshot_of(state: &CoordDrainState, inner: &Inner) -> CoordDrainSnapshot {
    let mut by_origin: BTreeMap<String, usize> = BTreeMap::new();
    for (origin, _) in &inner.deferred {
        *by_origin.entry(origin.as_wire().to_string()).or_default() += 1;
    }
    let (until, reason, since, cause) = match state {
        CoordDrainState::Clear => (None, None, None, None),
        CoordDrainState::Drained { until, reason } => (*until, reason.clone(), None, None),
        CoordDrainState::Unknown { since, cause } => {
            (None, None, Some(*since), Some(cause.clone()))
        }
        CoordDrainState::NotEnrolled { why } => (None, None, None, Some((*why).to_string())),
    };
    CoordDrainSnapshot {
        state: state.label(),
        autonomous_spawns_allowed: autonomous_allowed(state, inner.dispatch_role),
        dispatch_role: inner.dispatch_role.role().map(DispatchRole::as_wire),
        dispatch_role_source: role_source_label(state, inner.dispatch_role, inner.role_provenance),
        dispatch_role_observed_at: inner.role_provenance.observed_at(),
        // A runner that is not a coord device has no agent lane for a role to
        // close: the role kept in memory does not gate it (see
        // `gate_with_role_at`), so the banner must not say it does.
        agent_lane_closed_by_role: !matches!(state, CoordDrainState::NotEnrolled { .. })
            && inner.dispatch_role.closes_agent_lane(),
        owns_shared_root_state: crate::instance::owns_shared_root_state(),
        until,
        reason,
        since,
        cause,
        deferred_count: inner.deferred.len(),
        deferred_capped: inner.deferred_capped,
        deferred_by_origin: by_origin,
        last_read_at: inner.last_fold_at,
        boot_read_pending: !inner.folded_once
            && !global()
                .boot_read_finished
                .load(std::sync::atomic::Ordering::SeqCst),
    }
}

/// A snapshot of `state` with nothing deferred and a fixed read time — for
/// tests of the surfaces that embed a snapshot (`/restart-readiness`).
#[cfg(test)]
pub fn snapshot_fixture(state: &CoordDrainState) -> CoordDrainSnapshot {
    let inner = Inner {
        tracker: DrainTracker::new(DateTime::<Utc>::UNIX_EPOCH),
        last_fold: Instant::now(),
        last_fold_at: DateTime::<Utc>::UNIX_EPOCH,
        deferred: BTreeSet::new(),
        deferred_capped: false,
        last_emitted: None,
        folded_once: true,
        // A fixture describes a drain state, so its role is a known open one,
        // served at the same fixed time as the read.
        dispatch_role: RoleReading::Known(None),
        role_provenance: RoleProvenance::Coord {
            observed_at: DateTime::<Utc>::UNIX_EPOCH,
        },
        role_persisted_at: None,
    };
    snapshot_of(state, &inner)
}

/// Serialises the tests that drive the process-global cache through the REAL
/// fold path, so one test's reading is never another's input. ANY test that
/// asserts on the process-global gate (`drain_gate`, `drain_admission`,
/// `autonomous_spawns_allowed_now`) must take it too, or it can observe a
/// reading another test folded.
#[cfg(test)]
pub(crate) static GLOBAL_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The persisted-role file a test points the global at, or `None` (the
/// default) for no persistence at all, so no test reads or writes a real one.
#[cfg(test)]
static TEST_ROLE_FILE: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

/// Point the process-global cache's persisted-role file at `path` (`None`:
/// no persistence). Hold [`GLOBAL_TEST_LOCK`].
#[cfg(test)]
pub(crate) fn set_role_file_for_test(path: Option<std::path::PathBuf>) {
    *TEST_ROLE_FILE.lock().unwrap_or_else(|e| e.into_inner()) = path;
}

/// Put the process-global cache back to its boot state: no read folded, no
/// role, `Unknown` "not read yet", not yet seeded. For a test that drives the
/// REAL fold path (`note_heartbeat`) and must not leave its reading behind for
/// the rest of the test binary.
#[cfg(test)]
pub(crate) fn reset_global_for_test() {
    let now = Utc::now();
    let mut inner = lock_inner();
    *inner = Inner {
        tracker: DrainTracker::new(now),
        last_fold: Instant::now(),
        last_fold_at: now,
        deferred: BTreeSet::new(),
        deferred_capped: false,
        last_emitted: None,
        folded_once: false,
        dispatch_role: RoleReading::Unknown,
        role_provenance: RoleProvenance::None,
        role_persisted_at: None,
    };
    global()
        .role_seeded
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let state = current_locked(&inner);
    drop(inner);
    // A subscriber must not keep reading the test's state after the reset.
    global().tx.send_replace(state);
}

/// The current snapshot.
pub fn snapshot() -> CoordDrainSnapshot {
    let state = current();
    let inner = lock_inner();
    snapshot_of(&state, &inner)
}

/// Subscribe to state changes. The value is the state as of the last change.
///
/// Drop any borrow of the receiver before calling back into this module.
/// `fold` and `current` publish while holding the `inner` lock, so a held
/// borrow plus one of those calls is a lock-order inversion.
pub fn subscribe() -> tokio::sync::watch::Receiver<CoordDrainState> {
    global().tx.subscribe()
}

fn emit_snapshot() {
    let Some(handle) = crate::tauri_app_handle::current() else {
        return;
    };
    use tauri::Emitter;
    if let Err(e) = handle.emit(COORD_DRAIN_STATE_EVENT, snapshot()) {
        debug!("coord_drain_state: emit {COORD_DRAIN_STATE_EVENT} failed: {e}");
    }
}

/// What a fold does to the cached dispatch role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleUpdate {
    /// A failed read, or one that did not serve the key: keep the cached role.
    Keep,
    /// Coord SERVED the key: replace the role with it (`None` for a spelling
    /// this build does not know) and persist it.
    Served(Option<DispatchRole>),
    /// The local files say this runner is no coord device. KEEPS the cached
    /// role in memory (the gate ignores every reading while the state is
    /// `NotEnrolled`), so that if the box turns out to be enrolled after all,
    /// the next read that omits the role still finds a seeded `ci_node`.
    NotEnrolled,
}

/// PURE: the role update one read implies. Only a read that SERVED the key
/// replaces the cached role. A missing key is coord's failed role read (see
/// [`ServedRole`]) and keeps it, so a `ci_node` box whose role read fails once
/// stays closed rather than reopening every autonomous door until the next
/// good read. A read whose drain object was absent or did not parse, or that
/// coord answered `unreadable`, is not a successful read either and keeps it
/// too; the drain itself folds to `Unknown` and defers either way.
fn role_update_for(obs: &DrainObservation, role: ServedRole) -> RoleUpdate {
    match (obs, role) {
        (DrainObservation::Absent { .. } | DrainObservation::Unreadable, _) => RoleUpdate::Keep,
        (_, ServedRole::NotServed) => RoleUpdate::Keep,
        (_, ServedRole::Served(r)) => RoleUpdate::Served(r),
    }
}

/// PURE: the role after `update`, and whether it changed.
fn apply_role_update(current: RoleReading, update: RoleUpdate) -> (RoleReading, bool) {
    match update {
        RoleUpdate::Keep | RoleUpdate::NotEnrolled => (current, false),
        RoleUpdate::Served(r) => {
            let next = RoleReading::Known(r);
            (next, next != current)
        }
    }
}

/// How long a steady served role goes before this process rewrites its
/// persisted `observed_at`. A changed role is written at once.
pub const ROLE_PERSIST_REFRESH: Duration = Duration::from_secs(60 * 60);

/// PURE: whether a served role should be written now.
fn role_write_due(
    role_changed: bool,
    persisted_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    role_changed
        || persisted_at.is_none_or(|at| {
            now.signed_duration_since(at)
                .to_std()
                // A persisted time AHEAD of now is a clock step back: rewrite
                // once, so the stamp is re-anchored rather than frozen.
                .map_or(true, |age| age >= ROLE_PERSIST_REFRESH)
        })
}

/// Fold with no role update (a failed read keeps the cached role).
fn fold(f: impl FnOnce(&mut DrainTracker, DateTime<Utc>) -> Transition) -> Transition {
    fold_with_role(RoleUpdate::Keep, f)
}

/// [`fold`], also applying a dispatch-role update, then publish under the lock
/// and log/emit outside it. A role change is a change: it publishes and emits
/// like a state change, so a waiter re-checks its gate and the frontend re-runs
/// a deferred restore. The role is applied BEFORE the locked fold so its
/// deferred-set clearing sees the new role. A SERVED role is persisted
/// (outside the lock) when it changed, on the first served read of this
/// process, and every [`ROLE_PERSIST_REFRESH`] after that.
fn fold_with_role(
    role: RoleUpdate,
    f: impl FnOnce(&mut DrainTracker, DateTime<Utc>) -> Transition,
) -> Transition {
    let now = Utc::now();
    let (transition, episode_changed, state, next_role, role_changed, persist) = {
        let mut inner = lock_inner();
        let (next_role, role_changed) = apply_role_update(inner.dispatch_role, role);
        inner.dispatch_role = next_role;
        let persist = match role {
            RoleUpdate::Keep | RoleUpdate::NotEnrolled => None,
            RoleUpdate::Served(served) => {
                inner.role_provenance = RoleProvenance::Coord { observed_at: now };
                if role_write_due(role_changed, inner.role_persisted_at, now) {
                    inner.role_persisted_at = Some(now);
                    let seq = ROLE_FOLD_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    Some((served, seq))
                } else {
                    None
                }
            }
        };
        let (mut transition, state) =
            fold_locked(&mut inner, f, Instant::now(), now, stale_after());
        let episode_changed = transition.changed;
        transition.changed |= role_changed;
        if transition.changed {
            // Under the lock for the same reason as in `current`.
            global().tx.send_replace(state.clone());
        }
        (
            transition,
            episode_changed,
            state,
            next_role,
            role_changed,
            persist,
        )
    };
    if role_changed {
        log_role(next_role);
    }
    if let Some((served, seq)) = persist {
        persist_role(served, now, seq);
    }
    if episode_changed {
        log_transition(&state, next_role);
    }
    if transition.changed {
        emit_snapshot();
    }
    transition
}

/// PURE: [`fold`]'s locked half at an explicit clock. Returns the transition
/// and the state as of now. `changed` means "a different episode from the last
/// one announced" ([`same_episode`] against `last_emitted`), which is the same
/// rule [`current`] emits by. The state before the fold is not the baseline: a
/// stale `Unknown` nobody has read yet was never announced, so the fold that
/// adopts it has to announce it.
fn fold_locked(
    inner: &mut Inner,
    f: impl FnOnce(&mut DrainTracker, DateTime<Utc>) -> Transition,
    now: Instant,
    now_utc: DateTime<Utc>,
    stale_after: Duration,
) -> (Transition, CoordDrainState) {
    let before = current_at(inner, now, now_utc, stale_after);
    // A silence that already read as `Unknown` stays that episode until a
    // successful read ends it (see `adopt_stale`).
    inner.tracker.adopt_stale(&before);
    let transition = f(&mut inner.tracker, now_utc);
    inner.folded_once = true;
    inner.last_fold = now;
    inner.last_fold_at = now_utc;
    let after = current_at(inner, now, now_utc, stale_after);
    let changed = inner
        .last_emitted
        .as_ref()
        .is_none_or(|last| !same_episode(last, &after));
    if autonomous_allowed(&after, inner.dispatch_role) {
        inner.deferred.clear();
        inner.deferred_capped = false;
    }
    if changed {
        inner.last_emitted = Some(after.clone());
    }
    (
        Transition {
            changed,
            entered_drained: transition.entered_drained,
        },
        after,
    )
}

fn log_transition(state: &CoordDrainState, role: RoleReading) {
    match state {
        CoordDrainState::Clear if role.withholds_agent_lane() => {
            info!("coord_drain_state: clear — but the dispatch role still defers autonomous spawns")
        }
        CoordDrainState::Clear => info!("coord_drain_state: clear — autonomous spawns run"),
        CoordDrainState::Drained { until, reason } => warn!(
            until = ?until,
            reason = reason.as_deref().unwrap_or("-"),
            "coord_drain_state: DRAINED by coord — autonomous spawns are deferred"
        ),
        CoordDrainState::Unknown { since, cause } => warn!(
            since = %since,
            "coord_drain_state: UNKNOWN ({cause}) — autonomous spawns paused (fail-closed)"
        ),
        CoordDrainState::NotEnrolled { why } => {
            info!("coord_drain_state: not a coord device ({why}) — no device drain applies")
        }
    }
}

fn log_role(role: RoleReading) {
    match role {
        RoleReading::Known(Some(r)) if r.closes_agent_lane() => warn!(
            dispatch_role = r.as_wire(),
            "coord_drain_state: dispatch role closes the agent lane; autonomous spawns are deferred"
        ),
        RoleReading::Known(Some(r)) => info!(
            dispatch_role = r.as_wire(),
            "coord_drain_state: dispatch role opens the agent lane"
        ),
        RoleReading::Known(None) => info!(
            "coord_drain_state: no known dispatch role closes the lane; the drain alone decides"
        ),
        RoleReading::Unknown => warn!(
            "coord_drain_state: dispatch role UNKNOWN; autonomous spawns are deferred until coord serves one"
        ),
    }
}

// ---------------------------------------------------------------------------
// The persisted dispatch role
// ---------------------------------------------------------------------------

/// The file, under the runner's app-data dir (`ambient::runner_dir`), that
/// carries the last coord-served dispatch role across restarts.
pub const ROLE_FILE_NAME: &str = "coord-dispatch-role.json";

/// The persisted file's schema version. A file with any other is ignored.
const ROLE_FILE_SCHEMA: u32 = 1;

/// The persisted dispatch role. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedRole {
    pub schema: u32,
    /// The `machine.json` device the role was served for, when it was readable.
    pub device_id: Option<String>,
    /// The coord base that served it, when one resolved. A named or temp
    /// runner on the same device talking to ANOTHER coord (a dev coord with no
    /// role row answers `workhorse`) must not open the primary's lane.
    #[serde(default)]
    pub coord_base: Option<String>,
    /// Coord's wire spelling, or `null` for a spelling this build did not know.
    pub dispatch_role: Option<String>,
    /// When coord served it.
    pub observed_at: DateTime<Utc>,
}

impl PersistedRole {
    pub fn new(
        role: Option<DispatchRole>,
        device_id: Option<String>,
        coord_base: Option<String>,
        at: DateTime<Utc>,
    ) -> Self {
        PersistedRole {
            schema: ROLE_FILE_SCHEMA,
            device_id,
            coord_base,
            dispatch_role: role.map(|r| r.as_wire().to_string()),
            observed_at: at,
        }
    }
}

/// PURE: the reading a persisted role seeds, given the device this runner is
/// now and the coord base it talks to (`None` when either does not resolve).
///
/// A role that CLOSES the agent lane is honoured whatever the device or coord:
/// it can only hold autonomous spawns, and only until coord serves a role. A
/// role that does not close it would OPEN what `Unknown` holds, so it is
/// honoured only for the same, positively named device AND coord: a
/// re-enrolled box, a file copied from another machine, or a reading another
/// instance took from a different coord must not open the lane. A file of
/// another schema seeds nothing.
pub fn seed_reading(
    persisted: &PersistedRole,
    device_id: Option<&str>,
    coord_base: Option<&str>,
) -> Option<RoleReading> {
    if persisted.schema != ROLE_FILE_SCHEMA {
        return None;
    }
    let role = persisted
        .dispatch_role
        .as_deref()
        .and_then(DispatchRole::parse);
    if role.is_some_and(DispatchRole::closes_agent_lane) {
        return Some(RoleReading::Known(role));
    }
    let same = |a: Option<&str>, b: Option<&str>| matches!((a, b), (Some(a), Some(b)) if a == b);
    (same(persisted.device_id.as_deref(), device_id)
        && same(persisted.coord_base.as_deref(), coord_base))
    .then_some(RoleReading::Known(role))
}

/// Read the persisted role. `Ok(None)` when the file is absent; `Err` when it
/// exists but cannot be read or parsed (which seeds nothing: `Unknown`).
pub fn read_persisted_role(path: &std::path::Path) -> Result<Option<PersistedRole>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("parse {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

/// Write the persisted role atomically: a sibling temp file, then a rename
/// over the old one, so a reader (another instance's boot) never sees a torn
/// file.
pub fn write_persisted_role(path: &std::path::Path, role: &PersistedRole) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(role).map_err(|e| format!("serialize: {e}"))?;
    // Unique per WRITE, not per process: two writers in one process must not
    // share a temp file.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), path.display())
    })
}

/// Where the process-global cache persists its role. In a test binary this is
/// `None` (no persistence) unless a test points it somewhere.
fn role_file_path() -> Option<std::path::PathBuf> {
    #[cfg(test)]
    {
        TEST_ROLE_FILE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    #[cfg(not(test))]
    {
        qontinui_runner_lib::ambient::runner_dir().map(|d| d.join(ROLE_FILE_NAME))
    }
}

/// This runner's `machine.json` device id, when it can be read.
fn current_device_id() -> Option<String> {
    qontinui_runner_lib::ambient::try_read_machine_json()
        .ok()
        .and_then(|m| m.device_id)
}

/// The coord base this runner talks to, when one resolves.
fn current_coord_base() -> Option<String> {
    qontinui_runner_lib::profiles::connected_coord_base()
}

/// The fold sequence of the newest reading this process has written. Writes
/// run outside the state lock and from several tasks (boot read, heartbeat,
/// reason refresh), so they are serialised here and an OLDER reading never
/// overwrites a newer one: a `workhorse` landing after a newer `ci_node` would
/// open the lane on the next boot. Ordered by a sequence taken UNDER the state
/// lock, never by wall-clock time, which can step backwards.
static PERSIST_ORDER: Mutex<u64> = Mutex::new(0);

/// The source of those sequence numbers (incremented under the state lock).
static ROLE_FOLD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Persist a served role. A failure is logged and costs only the next
/// restart's seed: the cached role in this process is unaffected.
fn persist_role(role: Option<DispatchRole>, at: DateTime<Utc>, seq: u64) {
    let Some(path) = role_file_path() else {
        return;
    };
    let record = PersistedRole::new(role, current_device_id(), current_coord_base(), at);
    let mut last = PERSIST_ORDER.lock().unwrap_or_else(|e| e.into_inner());
    if *last > seq {
        return;
    }
    let written = write_persisted_role(&path, &record);
    if written.is_ok() {
        *last = seq;
    }
    drop(last);
    match written {
        Ok(()) => debug!(
            path = %path.display(),
            dispatch_role = record.dispatch_role.as_deref().unwrap_or("-"),
            "coord_drain_state: persisted the served dispatch role"
        ),
        Err(e) => {
            // Let the next served read retry rather than wait out the refresh.
            lock_inner().role_persisted_at = None;
            warn!(
                "coord_drain_state: could not persist the dispatch role ({e}); a restart \
                 will not be seeded with it"
            );
        }
    }
}

/// Seed the cached role from the persisted file, once per process, BEFORE the
/// first read is folded: every entry point that folds a coord read calls this
/// first. Never overwrites a role a coord read already set.
pub fn ensure_seeded() {
    if global()
        .role_seeded
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    let Some(path) = role_file_path() else {
        return;
    };
    let persisted = match read_persisted_role(&path) {
        Ok(Some(p)) => p,
        Ok(None) => {
            info!(
                "coord_drain_state: no persisted dispatch role; it is unknown until coord \
                 serves one"
            );
            return;
        }
        Err(e) => {
            warn!(
                "coord_drain_state: persisted dispatch role unreadable ({e}); it is unknown \
                 until coord serves one"
            );
            return;
        }
    };
    let device = current_device_id();
    let base = current_coord_base();
    let Some(reading) = seed_reading(&persisted, device.as_deref(), base.as_deref()) else {
        info!(
            path = %path.display(),
            persisted_device = persisted.device_id.as_deref().unwrap_or("-"),
            device = device.as_deref().unwrap_or("-"),
            persisted_coord = persisted.coord_base.as_deref().unwrap_or("-"),
            coord = base.as_deref().unwrap_or("-"),
            "coord_drain_state: the persisted dispatch role does not apply to this device; \
             it is unknown until coord serves one"
        );
        return;
    };
    let seeded = {
        let mut inner = lock_inner();
        if inner.dispatch_role == RoleReading::Unknown {
            inner.dispatch_role = reading;
            inner.role_provenance = RoleProvenance::Persisted {
                observed_at: persisted.observed_at,
            };
            // Published under the lock, like every other publish here, so a
            // fold landing right after cannot be overwritten by this state.
            global().tx.send_replace(current_locked(&inner));
            true
        } else {
            false
        }
    };
    if seeded {
        info!(
            path = %path.display(),
            dispatch_role = persisted.dispatch_role.as_deref().unwrap_or("-"),
            observed_at = %persisted.observed_at,
            "coord_drain_state: seeded the dispatch role from the persisted reading"
        );
        emit_snapshot();
    }
}

/// Record that the autonomous `origin` work `key` was deferred by the drain.
/// Idempotent per `(origin, key)`; cleared when autonomous spawns resume.
///
/// BOUNDED at [`MAX_DEFERRED_KEYS`] distinct keys. Some doors key their
/// deferral on a caller-supplied string (see [`bounded_work_key`]), so an
/// unbounded set is a remote-influenced allocation during a long drain. At the
/// cap nothing further is stored and `deferred_capped` goes true, which makes
/// `deferred_count` a FLOOR — the banner reads "512+ deferred work items"
/// rather than a total it cannot support.
///
/// The cap deliberately records a FLAG and not a count of what it refused. A
/// counter would have to be incremented on every refused call, and a call at
/// the cap is exactly the repeated one a bounded set cannot deduplicate — so it
/// would emit a Tauri snapshot per call for the drain's duration (an emit storm
/// on the remote-reachable doors this cap exists to defend), and the number
/// would count CALLS beside a distinct-KEY count, which is not comparable to
/// the figure it qualifies.
pub fn record_deferral(origin: SpawnOrigin, key: &str) {
    let emit = {
        let mut inner = lock_inner();
        if autonomous_allowed(&current_locked(&inner), inner.dispatch_role) {
            false
        } else if inner.deferred.len() >= MAX_DEFERRED_KEYS {
            // At the cap. Flip the flag ONCE (that transition is worth an
            // emit); every later refused call is silent.
            let first = !inner.deferred_capped;
            inner.deferred_capped = true;
            first
        } else {
            inner.deferred.insert((origin, key.to_string()))
        }
    };
    if emit {
        emit_snapshot();
    }
}

/// Resolve once autonomous spawns of `origin` may run. Wakes on every state
/// change and re-checks every heartbeat interval (staleness is time-based).
pub async fn wait_until_allowed(origin: SpawnOrigin) {
    let mut rx = subscribe();
    loop {
        if drain_gate(origin).allows() {
            return;
        }
        match tokio::time::timeout(heartbeat_interval(), rx.changed()).await {
            Ok(Ok(())) | Err(_) => {}
            // The sender lives in a static and is never dropped; a closed
            // channel is unreachable, but must not become a busy loop.
            Ok(Err(_)) => tokio::time::sleep(heartbeat_interval()).await,
        }
    }
}

// ---------------------------------------------------------------------------
// Staggered release (the thundering-herd bound)
// ---------------------------------------------------------------------------

/// Minimum spacing between two HELD work items starting after a drain lifts.
///
/// The wave is paced, not capped, so the LAST of N held tasks waits about
/// `N * RELEASE_SPACING`: a drain that accumulated 1000 of them releases over
/// roughly 25 minutes. That is the intended behaviour and not a hang — every
/// task is queued, none is dropped, and each one logs its own release.
pub const RELEASE_SPACING: Duration = Duration::from_millis(1_500);

/// Upper bound on the random jitter added to each release slot, so a release
/// wave does not land on a fixed grid either.
pub const RELEASE_JITTER: Duration = Duration::from_millis(750);

/// The next release slot, as a monotonic instant. `None` until the first
/// staggered release; reset is unnecessary because a slot in the past is
/// simply overtaken by `now`.
fn release_slot() -> &'static Mutex<Option<tokio::time::Instant>> {
    static SLOT: OnceLock<Mutex<Option<tokio::time::Instant>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// PURE: the slot a release claims, given the previously claimed one.
///
/// `spacing + jitter` past the last claimed slot, or `now` when that is already
/// behind us. Monotone by construction: a caller that claims LATER never gets
/// an earlier slot.
///
/// The spacing is a MINIMUM between two claims, as [`RELEASE_SPACING`] says,
/// including a claim that arrives just after the previous slot has passed.
/// Until plan `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`
/// (Phase 2) this returned `now` for ANY past slot, so two claims 1 s apart
/// with nothing queued both started at once. `unattended_spawn_gate` paces on
/// this same function and its burst fixture (19 requests within 17 s) is what
/// exposed it.
///
/// That orders releases by CLAIM order, which is mutex-acquisition order after
/// `tx.send_replace` wakes every waiter at once — scheduler order, not the
/// order the tasks arrived at the hold, which can be hours apart. Pacing is the
/// property this buys; fairness is not, and nothing downstream needs it.
pub fn next_release_slot(
    now: tokio::time::Instant,
    last: Option<tokio::time::Instant>,
    spacing: Duration,
    jitter: Duration,
) -> tokio::time::Instant {
    match last {
        Some(last) => now.max(last + spacing + jitter),
        None => now,
    }
}

/// Claim this task's release slot and wait for it.
///
/// **Why this exists (independent review S5).** `held_until_allowed` is applied
/// INSIDE already-spawned workflow tasks, so over a long drain N of them pile
/// up — each holding a `WorkflowDropGuard` and a task-run row that reads
/// *running* with no progress. `tx.send_replace` then wakes ALL N in the same
/// instant. The machine-load backstop (`agent_runtime::admit_launch` /
/// `resource_guard::probe_for_spawn`) sits on the COORD-LAUNCH path and does not see this
/// one, so nothing downstream bounds the wave.
///
/// **What bounds it here, exactly:** the release RATE, to one task per
/// [`RELEASE_SPACING`] plus up to [`RELEASE_JITTER`] — a single global slot
/// cursor that each releasing task advances before sleeping until its own slot.
/// N tasks therefore start spread over roughly `N * RELEASE_SPACING`, in
/// arrival order, instead of simultaneously. It is a PACER, not a cap: nothing
/// is dropped and no permit is held across the work itself, so a long-running
/// workflow never blocks the next release.
async fn stagger_release() {
    let jitter = {
        use rand::Rng;
        let millis = u64::try_from(RELEASE_JITTER.as_millis()).unwrap_or(0);
        Duration::from_millis(rand::rng().random_range(0..=millis))
    };
    let slot = {
        let mut guard = match release_slot().lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let slot = next_release_slot(tokio::time::Instant::now(), *guard, RELEASE_SPACING, jitter);
        *guard = Some(slot);
        slot
    };
    tokio::time::sleep_until(slot).await;
}

/// Run `fut` once autonomous spawns of `origin` may run: a HOLD, never a
/// refusal. For fire-once autonomous launches that have nowhere to leave the
/// work pending (workflow triggers): while the device is drained or its drain
/// state is unknown the future waits, counted on the banner under `work_key`,
/// and starts the moment the drain lifts. Nothing inside `fut` runs — no
/// `claude` process exists — until then.
///
/// A hold that actually waited is released through [`stagger_release`], which
/// paces the wave — read its doc comment for what bounds it.
pub async fn held_until_allowed<F: std::future::Future>(
    origin: SpawnOrigin,
    work_key: String,
    fut: F,
) -> F::Output {
    if let DrainGate::Defer { reason, .. } = drain_gate_for_work(origin, &work_key) {
        info!("coord_drain_state: holding {work_key} — {reason}");
        wait_until_allowed(origin).await;
        stagger_release().await;
        info!("coord_drain_state: releasing {work_key} — autonomous spawns allowed again");
    }
    fut.await
}

/// The HTTP refusal body for a drain deferral: the reason, with the
/// `device_drained` / `drain_unreadable` code the deferring state implies.
pub fn api_refusal(reason: &str, class: DeferClass) -> crate::mcp::types::ApiResponse<()> {
    let mut body = crate::mcp::types::api_error(reason.to_string());
    body.code = Some(class.code().to_string());
    body
}

// ---------------------------------------------------------------------------
// Coord reads
// ---------------------------------------------------------------------------

/// What the heartbeat tick learned, handed to [`note_heartbeat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatOutcome {
    /// Coord accepted the register POST; its body's `drain` object and the
    /// `dispatch_role` served inside it.
    Registered {
        drain: DrainObservation,
        dispatch_role: ServedRole,
    },
    /// No register POST was sent although this runner IS a coord device: a
    /// secondary instance (the primary owns the machine payload), or a device
    /// with no tenant binding yet. It still reads `me/drain` on its device JWT;
    /// a failed read is a miss that trends to `Unknown`, never `NotEnrolled`.
    NotSent { why: &'static str },
    /// No heartbeat is possible because this runner is not a coord device: no
    /// `machine.json` or no coord URL.
    NotEnrolled { why: &'static str },
}

/// What the local files say about this runner's coord enrollment.
///
/// THREE answers, not two, and the third is the whole point. `NotEnrolled`
/// ALLOWS autonomous spawns — it is the "this box has no coord, nothing can
/// drain it" arm — so anything that cannot be established must NOT land there.
/// Both local reads return `Option` and swallow the difference between *absent*
/// and *unreadable*: `machine.json` under a momentary lock (a concurrent
/// `qontinui_profile device init`, an AV scan, a half-written file) read as
/// "missing", and so did an unreadable `settings.json`, whose own
/// `UnknownTierProdDefault` arm exists to say "we could not read your tier".
/// Either one made [`fold`] see `allows_autonomous_spawns()`, clear `deferred`,
/// and wake every held spawn at once on a device coord still holds DRAINED.
///
/// So an indeterminate local read is `Indeterminate`, which the callers fold as
/// a MISS — trending to `Unknown`, which defers. Absent stays `NotEnrolled`.
/// The network direction already had this right: every non-2xx and transport
/// error is an `Err` from [`read_me_drain`] and folds as a miss.
enum Enrollment {
    /// A coord device, with this base.
    Enrolled(String),
    /// Positively NOT a coord device: the file is genuinely absent, or names no
    /// device, or no coord is configured. Autonomous spawns run.
    NotEnrolled(&'static str),
    /// Could not be established. Fails CLOSED — folded as a miss, not as
    /// `NotEnrolled`.
    Indeterminate(String),
}

/// Why this runner is not a coord device, the base if it is, or that the local
/// files could not answer. See [`Enrollment`].
fn enrollment() -> Enrollment {
    use qontinui_runner_lib::ambient::MachineJsonError;

    let machine = match qontinui_runner_lib::ambient::try_read_machine_json() {
        Ok(machine) => machine,
        // The one arm that is genuinely "no device file": ENOENT.
        Err(e) if e.is_missing() => {
            return Enrollment::NotEnrolled("~/.qontinui/machine.json is missing")
        }
        // No home dir at all: there is no device identity to have, and no
        // amount of retrying produces one.
        Err(MachineJsonError::NoHomeDir) => {
            return Enrollment::NotEnrolled("no home directory, so there is no machine.json")
        }
        // A permission error, a mid-write truncation, invalid JSON: the file
        // may well name a drained device. Fail closed.
        Err(e) => {
            return Enrollment::Indeterminate(format!(
                "~/.qontinui/machine.json could not be read: {e}"
            ))
        }
    };
    let Some(device_id) = machine.device_id.as_deref() else {
        return Enrollment::NotEnrolled("machine.json names no device_id");
    };
    if uuid::Uuid::parse_str(device_id).is_err() {
        // STATED but garbage — a device that is probably enrolled behind a
        // corrupt file, which is not the same claim as "not a coord device".
        return Enrollment::Indeterminate(
            "machine.json device_id is stated but is not a UUID".to_string(),
        );
    }
    // A tenant binding is NOT required: a device with `machine.json` and a coord
    // URL is a coord device coord can drain, and `me/drain` answers on the
    // device JWT alone. Treating an unpaired device as not-enrolled would let
    // it spawn autonomously while coord holds it drained.
    if let Some(base) = qontinui_runner_lib::profiles::connected_coord_base() {
        return Enrollment::Enrolled(base);
    }
    // `connected_coord_base` said "isolated". That is only NotEnrolled when the
    // tier was actually READ; the `UnknownTierProdDefault` arm means
    // settings.json was UNREADABLE and prod was a guess, which is indeterminate.
    match qontinui_runner_lib::profiles::coord_base_policy().1 {
        qontinui_runner_lib::profiles::CoordBaseSource::UnknownTierProdDefault => {
            Enrollment::Indeterminate(
                "settings.json could not be read, so the coord base is unknown".to_string(),
            )
        }
        _ => Enrollment::NotEnrolled("the active profile has no coord_url"),
    }
}

/// The coord base when this runner is positively an enrolled coord device, else
/// `None` (not enrolled, or the local files could not answer).
pub(crate) fn enrolled_coord_base() -> Option<String> {
    match enrollment() {
        Enrollment::Enrolled(base) => Some(base),
        Enrollment::NotEnrolled(_) | Enrollment::Indeterminate(_) => None,
    }
}

/// A per-call client for this module's coord calls.
///
/// Per call, like the heartbeat's: the caller may run on the heartbeat's
/// dedicated current-thread runtime, and a pooled connection must not outlive
/// the runtime that opened it. OS resolver (`outbound_net::os_dns`): the
/// hickory resolver this replaced spent the whole timeout on DNS on a VPN box.
fn device_client() -> Result<reqwest::Client, String> {
    qontinui_runner_lib::outbound_net::os_dns::client_builder()
        .timeout(ME_DRAIN_TIMEOUT)
        .build()
        .map_err(|e| format!("reqwest builder: {e}"))
}

/// The bearer scope this module's device-level coord calls present: the one the
/// register heartbeat presents ([`crate::fleet::LocalBindingSet::bearer_scope`]).
/// The `me/drain` read and the account hold's `me/hold` / `me/release` writes all
/// go out under it, so a device whose binding set came from the per-tenant slots
/// (its legacy slot dead or empty) sends a live per-tenant token rather than
/// none. With no binding set resolvable the default binding is the only choice
/// left.
fn heartbeat_bearer_scope() -> crate::auth::TenantScope {
    heartbeat_bearer_scope_with(&crate::fleet::BindingSources::production())
}

/// [`heartbeat_bearer_scope`] over injected binding sources.
fn heartbeat_bearer_scope_with(src: &crate::fleet::BindingSources<'_>) -> crate::auth::TenantScope {
    crate::fleet::resolve_heartbeat_binding_set_with(src)
        .map(|b| b.bearer_scope())
        .unwrap_or(crate::auth::TenantScope::Device)
}

/// `GET {base}/coord/devices/me/drain` → an observation and the dispatch role
/// served beside it, or the failure cause.
///
/// Presented under [`heartbeat_bearer_scope`]. coord answers `me/drain` for the
/// DEVICE the JWT names, over every tenant's drain map, so the scope decides only
/// which credential authenticates the read, never which drain it returns (plan
/// `2026-11-05-account-hold-me-drain-read-uses-the-dead-default-binding-and-re-reads-a-reasonless-drain`).
pub(crate) async fn read_me_drain(base: &str) -> Result<(DrainObservation, ServedRole), String> {
    let url = format!("{}/coord/devices/me/drain", base.trim_end_matches('/'));
    let client = device_client()?;
    let resp = crate::auth::attach_device_auth_for(client.get(&url), heartbeat_bearer_scope())
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let excerpt: String = body.chars().take(200).collect();
        return Err(format!("GET {url} returned {status}: {excerpt}"));
    }
    Ok((parse_me_drain_response(&body), parse_me_drain_role(&body)))
}

/// Send a JSON POST and hand back the status and body as coord gave them (any
/// status — the caller maps them), or the transport failure.
async fn send_device_json(
    rb: reqwest::RequestBuilder,
    url: &str,
    body: &serde_json::Value,
) -> Result<(u16, String), String> {
    let resp = rb
        .json(body)
        .send()
        .await
        .map_err(|e| format!("POST {url}: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Ok((status, text))
}

/// `POST {base}{path}` with a JSON body under the device JWT → the status and
/// body as coord gave them, or the transport failure. For the account hold's
/// `me/hold` and `me/release`.
///
/// coord writes a self-hold into the drain map of the bearer's TENANT, so the
/// bearer is [`heartbeat_bearer_scope`]: the hold lands in the tenant the
/// heartbeat reports the lane under, and a device whose legacy slot is dead still
/// sends a live per-tenant token. The `me/drain` read the hold makes before every
/// write goes out under the same scope ([`read_me_drain`]).
pub(crate) async fn post_device_json(
    base: &str,
    path: &str,
    body: &serde_json::Value,
) -> Result<(u16, String), String> {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let client = device_client()?;
    let rb = crate::auth::attach_device_auth_for(client.post(&url), heartbeat_bearer_scope());
    send_device_json(rb, &url, body).await
}

/// [`post_device_json`] under ONE named tenant's credential, for the account
/// hold's release. A self-hold lives in the drain map of the tenant whose token
/// wrote it, so a release presented under another tenant's token answers
/// `absent`, or `not_owner` when that tenant's lane has a drain of its own.
/// The first release names the tenant coord recorded the hold under,
/// when one is known; the later attempts name each other bound tenant.
pub(crate) async fn post_device_json_for_tenant(
    base: &str,
    path: &str,
    body: &serde_json::Value,
    tenant: uuid::Uuid,
) -> Result<(u16, String), String> {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let client = device_client()?;
    let scope = crate::auth::TenantScope::Owned(tenant);
    let rb = crate::auth::attach_device_auth_for(client.post(&url), scope);
    send_device_json(rb, &url, body).await
}

/// Fold one successful `me/drain` read, with the dispatch role served beside it.
/// Also what the account hold calls after each of its writes, so the cached state
/// and the banner follow the write at once rather than a heartbeat later.
///
/// A me/drain read (or the `read_back` of a hold / release answer, which coord
/// builds from the same drain wire) carries the reason, so it marks this drain's
/// reason as read.
pub(crate) fn observe_me_drain(obs: DrainObservation, role: ServedRole) {
    ensure_seeded();
    let update = role_update_for(&obs, role);
    fold_with_role(update, |tr, now| tr.observe_read(obs, now));
}

/// Fold one heartbeat tick's result. Reads `me/drain` when the tick shows a
/// transition into `drained` (for `reason`), and on a secondary instance.
pub async fn note_heartbeat(outcome: HeartbeatOutcome) {
    ensure_seeded();
    match outcome {
        HeartbeatOutcome::Registered {
            drain,
            dispatch_role,
        } => {
            let update = role_update_for(&drain, dispatch_role);
            let t = fold_with_role(update, |tr, now| tr.observe(drain, now));
            if t.entered_drained {
                refresh_reason().await;
            }
        }
        HeartbeatOutcome::NotSent { why } => match enrollment() {
            Enrollment::Enrolled(base) => match read_me_drain(&base).await {
                Ok((obs, role)) => observe_me_drain(obs, role),
                Err(e) => {
                    fold(|tr, now| tr.miss(&format!("{why}; me/drain: {e}"), now));
                }
            },
            Enrollment::NotEnrolled(not) => {
                fold_with_role(RoleUpdate::NotEnrolled, |tr, now| {
                    tr.observe(DrainObservation::NotEnrolled { why: not }, now)
                });
            }
            Enrollment::Indeterminate(cause) => {
                fold(|tr, now| tr.miss(&format!("{why}; {cause}"), now));
            }
        },
        HeartbeatOutcome::NotEnrolled { why } => {
            fold_with_role(RoleUpdate::NotEnrolled, |tr, now| {
                tr.observe(DrainObservation::NotEnrolled { why }, now)
            });
        }
    }
}

/// Fold one FAILED heartbeat tick.
pub fn note_heartbeat_failure(cause: &str) {
    ensure_seeded();
    fold(|tr, now| tr.miss(cause, now));
}

/// On a transition into `drained`: read `me/drain` for the operator's reason.
/// A failed read leaves the drained state as the heartbeat reported it.
async fn refresh_reason() {
    let Enrollment::Enrolled(base) = enrollment() else {
        return;
    };
    match read_me_drain(&base).await {
        Ok((obs @ (DrainObservation::Drained { .. } | DrainObservation::Clear), role)) => {
            observe_me_drain(obs, role);
        }
        Ok(other) => debug!("coord_drain_state: me/drain reason read answered {other:?}; kept the heartbeat's state"),
        Err(e) => debug!("coord_drain_state: me/drain reason read failed ({e}); kept the heartbeat's state"),
    }
}

/// The boot read: `GET /coord/devices/me/drain` once, before any restore or
/// resume. Idempotent — the first call reads, later calls return at once.
pub async fn boot_read() {
    // Before the read: a read that omits the role must find the persisted one.
    ensure_seeded();
    let g = global();
    if g.boot_read_finished
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    match enrollment() {
        Enrollment::Enrolled(base) => match read_me_drain(&base).await {
            Ok((obs, role)) => observe_me_drain(obs, role),
            Err(e) => {
                fold(|tr, now| tr.miss(&format!("boot read: {e}"), now));
            }
        },
        Enrollment::Indeterminate(cause) => {
            fold(|tr, now| tr.miss(&format!("boot read: {cause}"), now));
        }
        Enrollment::NotEnrolled(why) => {
            fold_with_role(RoleUpdate::NotEnrolled, |tr, now| {
                tr.observe(DrainObservation::NotEnrolled { why }, now)
            });
        }
    }
    g.boot_read_finished
        .store(true, std::sync::atomic::Ordering::SeqCst);
    g.boot_read_done.notify_waiters();
    info!(
        state = current().label(),
        "coord_drain_state: boot read complete"
    );
}

/// Wait (bounded) for [`boot_read`] to have completed, so a boot resume or
/// restore decides against a real read rather than the not-yet-read state.
/// Returns on timeout too — the gate then sees `Unknown` and defers.
pub async fn await_boot_read(timeout: Duration) {
    let g = global();
    // Register interest BEFORE reading the flag: `notify_waiters` wakes only a
    // future that is already enabled, so a boot read finishing between the
    // flag check and the first poll would otherwise be missed and cost the
    // whole timeout.
    let notified = g.boot_read_done.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if g.boot_read_finished
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    let _ = tokio::time::timeout(timeout, notified).await;
}

/// `coord_drain_state_get` — the banner's getter.
#[tauri::command]
pub fn coord_drain_state_get() -> CoordDrainSnapshot {
    snapshot()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal body's code reads back as the class that wrote it, for every
    /// class, and no two classes share a code. `ALL` is declared from the same
    /// variant list as the enum (`defer_classes!`), so a new class is in it by
    /// construction; this pins that `from_code` and `code` agree on every one.
    #[test]
    fn every_defer_class_round_trips_through_its_code() {
        let codes: std::collections::HashSet<&str> =
            DeferClass::ALL.iter().map(|class| class.code()).collect();
        assert_eq!(
            codes.len(),
            DeferClass::ALL.len(),
            "two classes share a code"
        );
        for class in DeferClass::ALL {
            assert_eq!(DeferClass::from_code(class.code()), Some(class));
        }
        assert_eq!(DeferClass::from_code("device_busy"), None);
    }

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-09-14T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn spawn_origin_wire_vocabulary_is_exactly_the_contract() {
        let wire: Vec<&str> = SpawnOrigin::ALL.iter().map(|o| o.as_wire()).collect();
        assert_eq!(
            wire,
            vec![
                "gate_continuation",
                "unit_continuation",
                "coord_dispatch",
                "looping_agent",
                "steward",
                "respawn",
                "scheduler",
                "orchestration",
                "boot_resume",
                "operator_terminal",
                "operator_chat",
                "unknown",
            ]
        );
        for o in SpawnOrigin::ALL {
            assert_eq!(serde_json::to_value(o).unwrap(), o.as_wire());
        }
    }

    #[test]
    fn only_the_operator_origins_are_not_autonomous() {
        let operator: Vec<_> = SpawnOrigin::ALL
            .into_iter()
            .filter(|o| !o.is_autonomous())
            .collect();
        assert_eq!(
            operator,
            vec![SpawnOrigin::OperatorTerminal, SpawnOrigin::OperatorChat]
        );
        assert!(SpawnOrigin::Unknown.is_autonomous(), "unknown fails closed");
    }

    #[test]
    fn gate_defers_autonomous_while_drained_or_unknown_and_never_the_operator() {
        let drained = CoordDrainState::Drained {
            until: None,
            reason: Some("rebuild".into()),
        };
        let unknown = CoordDrainState::Unknown {
            since: t0(),
            cause: "x".into(),
        };
        for state in [&drained, &unknown] {
            for o in SpawnOrigin::ALL {
                let g = gate_for(state, o);
                assert_eq!(g.allows(), !o.is_autonomous(), "{state:?} {o:?}");
            }
        }
        for state in [
            CoordDrainState::Clear,
            CoordDrainState::NotEnrolled { why: "no coord" },
        ] {
            for o in SpawnOrigin::ALL {
                assert_eq!(gate_for(&state, o), DrainGate::Allow);
            }
        }
        match gate_for(&drained, SpawnOrigin::Steward) {
            DrainGate::Defer { reason, class } => {
                assert_eq!(class, DeferClass::Drained);
                assert!(
                    reason.contains("rebuild") && reason.contains("steward"),
                    "{reason}"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn register_response_parses_each_state_and_absence_is_not_clear() {
        assert_eq!(
            parse_register_response(r#"{"tenant_ids":[],"drain":{"state":"clear"}}"#),
            DrainObservation::Clear
        );
        assert_eq!(
            parse_register_response(
                r#"{"drain":{"state":"drained","until":"2026-09-14T12:00:00Z"}}"#
            ),
            DrainObservation::Drained {
                until: Some(t0() + chrono::Duration::hours(2)),
                reason: None
            }
        );
        assert_eq!(
            parse_register_response(r#"{"drain":{"state":"unreadable"}}"#),
            DrainObservation::Unreadable
        );
        for body in [
            r#"{"tenant_ids":[]}"#,
            r#"{"drain":null}"#,
            r#"{"drain":{"state":"paused"}}"#,
            r#"{"drain":{"until":"x"}}"#,
            "not json",
        ] {
            assert!(
                matches!(
                    parse_register_response(body),
                    DrainObservation::Absent { .. }
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn me_drain_response_carries_reason() {
        let body = r#"{"device_id":"eb2155ed-4152-4a91-be82-5d4346f717fc","as_of":"2026-09-14T10:00:00Z","state":"drained","until":"2026-09-14T12:00:00Z","reason":"rebuild runner"}"#;
        assert_eq!(
            parse_me_drain_response(body),
            DrainObservation::Drained {
                until: Some(t0() + chrono::Duration::hours(2)),
                reason: Some("rebuild runner".into())
            }
        );
    }

    #[test]
    fn tracker_starts_unknown_and_folds_observations() {
        let mut tr = DrainTracker::new(t0());
        assert!(matches!(tr.state(), CoordDrainState::Unknown { .. }));
        let t = tr.observe(DrainObservation::Clear, t0());
        assert!(t.changed && !t.entered_drained);
        assert_eq!(tr.state(), &CoordDrainState::Clear);

        let until = Some(t0() + chrono::Duration::hours(1));
        let t = tr.observe(
            DrainObservation::Drained {
                until,
                reason: None,
            },
            t0(),
        );
        assert!(t.changed && t.entered_drained);
        // me/drain supplies the reason; a later heartbeat without one keeps it.
        let t = tr.observe(
            DrainObservation::Drained {
                until,
                reason: Some("rebuild".into()),
            },
            t0(),
        );
        assert!(t.changed && !t.entered_drained);
        let t = tr.observe(
            DrainObservation::Drained {
                until,
                reason: None,
            },
            t0(),
        );
        assert!(!t.changed);
        assert_eq!(
            tr.state(),
            &CoordDrainState::Drained {
                until,
                reason: Some("rebuild".into())
            }
        );
        // A re-drain with a new deadline asks for the reason again.
        let later = Some(t0() + chrono::Duration::hours(3));
        let t = tr.observe(
            DrainObservation::Drained {
                until: later,
                reason: None,
            },
            t0(),
        );
        assert!(t.entered_drained);
        assert_eq!(
            tr.state(),
            &CoordDrainState::Drained {
                until: later,
                reason: None
            }
        );
    }

    #[test]
    fn an_expired_until_becomes_clear_on_the_next_read() {
        let mut tr = DrainTracker::new(t0());
        let until = Some(t0() + chrono::Duration::minutes(5));
        tr.observe(
            DrainObservation::Drained {
                until,
                reason: None,
            },
            t0(),
        );
        tr.observe(
            DrainObservation::Drained {
                until,
                reason: None,
            },
            t0() + chrono::Duration::minutes(6),
        );
        assert_eq!(tr.state(), &CoordDrainState::Clear);
    }

    #[test]
    fn unreadable_and_absent_are_unknown_never_clear() {
        let mut tr = DrainTracker::new(t0());
        tr.observe(DrainObservation::Clear, t0());
        tr.observe(DrainObservation::Unreadable, t0());
        assert!(matches!(tr.state(), CoordDrainState::Unknown { .. }));
        tr.observe(DrainObservation::Clear, t0());
        tr.observe(
            DrainObservation::Absent {
                detail: "no drain".into(),
            },
            t0(),
        );
        assert!(
            matches!(tr.state(), CoordDrainState::Unknown { cause, .. } if cause == "no drain")
        );
    }

    #[test]
    fn three_missed_heartbeats_become_unknown_and_a_read_resets_the_count() {
        let mut tr = DrainTracker::new(t0());
        tr.observe(DrainObservation::Clear, t0());
        assert!(!tr.miss("timeout", t0()).changed);
        assert!(!tr.miss("timeout", t0()).changed);
        assert_eq!(tr.state(), &CoordDrainState::Clear);
        tr.observe(DrainObservation::Clear, t0());
        tr.miss("timeout", t0());
        tr.miss("timeout", t0());
        assert_eq!(
            tr.state(),
            &CoordDrainState::Clear,
            "the read reset the streak"
        );
        let t = tr.miss("timeout", t0());
        assert!(t.changed);
        assert!(
            matches!(tr.state(), CoordDrainState::Unknown { cause, .. } if cause.contains("3 consecutive"))
        );
    }

    #[test]
    fn a_miss_while_drained_keeps_the_drain_until_the_third() {
        let mut tr = DrainTracker::new(t0());
        let d = DrainObservation::Drained {
            until: None,
            reason: None,
        };
        tr.observe(d, t0());
        tr.miss("x", t0());
        tr.miss("x", t0());
        assert!(matches!(tr.state(), CoordDrainState::Drained { .. }));
        tr.miss("x", t0());
        assert!(matches!(tr.state(), CoordDrainState::Unknown { .. }));
    }

    #[test]
    fn not_enrolled_allows_autonomous_spawns() {
        let mut tr = DrainTracker::new(t0());
        tr.observe(DrainObservation::NotEnrolled { why: "no coord" }, t0());
        assert!(tr.state().allows_autonomous_spawns());
    }

    /// …which is exactly why an UNREADABLE local file must not reach that arm.
    /// The review found the two local reads swallowing the difference between
    /// *absent* and *unreadable*, so a momentary lock on `machine.json` (a
    /// concurrent `qontinui_profile device init`, an AV scan, a half-written
    /// file) released every held spawn on a device coord still held DRAINED.
    ///
    /// This pins the fold each arm gets, which is the part that decides it: an
    /// indeterminate read is a MISS (trending to `Unknown`, which defers), never
    /// an observation of `NotEnrolled`.
    #[test]
    fn an_indeterminate_local_read_defers_while_an_absent_one_allows() {
        // Absent: positively not a coord device — spawns run.
        let mut absent = DrainTracker::new(t0());
        absent.observe(
            DrainObservation::NotEnrolled {
                why: "~/.qontinui/machine.json is missing",
            },
            t0(),
        );
        assert!(
            absent.state().allows_autonomous_spawns(),
            "a box with no machine.json has no coord that could drain it"
        );

        // Indeterminate, folded as a miss: after the miss budget the state is
        // Unknown, which DEFERS. The drained device stays deferred.
        let mut unreadable = DrainTracker::new(t0());
        for _ in 0..3 {
            unreadable.miss(
                "~/.qontinui/machine.json could not be read: permission denied",
                t0(),
            );
        }
        assert!(
            matches!(unreadable.state(), CoordDrainState::Unknown { .. }),
            "an unreadable machine.json must trend to Unknown, got {:?}",
            unreadable.state()
        );
        assert!(
            !unreadable.state().allows_autonomous_spawns(),
            "an unreadable local file must FAIL CLOSED — it may well name a drained device"
        );
    }

    #[test]
    fn staleness_turns_a_known_state_unknown_after_three_intervals() {
        let base = Instant::now();
        let stale = Duration::from_secs(95);
        let clear = CoordDrainState::Clear;
        assert_eq!(
            effective_state(
                &clear,
                base,
                t0(),
                stale,
                base + Duration::from_secs(60),
                t0()
            ),
            clear
        );
        assert!(matches!(
            effective_state(&clear, base, t0(), stale, base + Duration::from_secs(96), t0()),
            CoordDrainState::Unknown { since, .. } if since == t0()
        ));
        let drained = CoordDrainState::Drained {
            until: None,
            reason: None,
        };
        assert!(matches!(
            effective_state(
                &drained,
                base,
                t0(),
                stale,
                base + Duration::from_secs(200),
                t0()
            ),
            CoordDrainState::Unknown { .. }
        ));
    }

    const STALE: Duration = Duration::from_secs(95);

    /// A cache that last folded a successful `Clear` read at `t0()` / `base`,
    /// and has announced it.
    fn inner_read_clear_at(base: Instant) -> Inner {
        let mut tracker = DrainTracker::new(t0());
        tracker.observe(DrainObservation::Clear, t0());
        Inner {
            tracker,
            last_fold: base,
            last_fold_at: t0(),
            deferred: BTreeSet::new(),
            deferred_capped: false,
            last_emitted: Some(CoordDrainState::Clear),
            folded_once: true,
            dispatch_role: RoleReading::Known(None),
            role_provenance: RoleProvenance::None,
            role_persisted_at: None,
        }
    }

    /// `base` and `t0()` advanced by the same `secs`.
    fn after(base: Instant, secs: u64) -> (Instant, DateTime<Utc>) {
        (
            base + Duration::from_secs(secs),
            t0() + chrono::Duration::seconds(secs as i64),
        )
    }

    #[test]
    fn a_failed_read_after_a_silence_stays_unknown_and_never_restores_clear() {
        // The heartbeat went silent past `stale_after`, so the state already
        // reads Unknown. The next tick then FAILS. Before the fix, that miss
        // (the first of three) left the tracked `Clear` alone and reset the
        // staleness clock, which brought `Clear` back on a read that saw
        // nothing.
        let base = Instant::now();
        let mut inner = inner_read_clear_at(base);
        let (now, now_utc) = after(base, 600);
        assert!(matches!(
            current_at(&inner, now, now_utc, STALE),
            CoordDrainState::Unknown { .. }
        ));

        let (t, state) = fold_locked(
            &mut inner,
            |tr, now| tr.miss("network unreachable", now),
            now,
            now_utc,
            STALE,
        );
        assert!(
            !state.allows_autonomous_spawns(),
            "a failed read must not end a silence: got {state:?}"
        );
        // Unknown since the last read that DID land, not since this miss.
        assert!(
            matches!(&state, CoordDrainState::Unknown { since, .. } if *since == t0()),
            "got {state:?}"
        );
        // Nothing had announced the stale Unknown, so this fold does.
        assert!(t.changed);
    }

    #[test]
    fn a_tracked_unknown_after_a_silence_keeps_the_silences_since() {
        // The banner keys an unknown episode on `since`. An `unreadable`
        // answer after a silence is the same episode, so `since` must not
        // jump to the moment of the answer.
        let base = Instant::now();
        let mut inner = inner_read_clear_at(base);
        let (now, now_utc) = after(base, 600);
        // A reader saw the silence first, so it was announced.
        inner.last_emitted = Some(current_at(&inner, now, now_utc, STALE));

        let (t, state) = fold_locked(
            &mut inner,
            |tr, now| tr.observe(DrainObservation::Unreadable, now),
            now,
            now_utc,
            STALE,
        );
        assert!(
            matches!(&state, CoordDrainState::Unknown { since, .. } if *since == t0()),
            "got {state:?}"
        );
        assert!(!t.changed, "the same unknown episode is not a new event");
    }

    #[test]
    fn a_successful_read_ends_a_silence() {
        let base = Instant::now();
        let mut inner = inner_read_clear_at(base);
        let (now, now_utc) = after(base, 600);
        inner.last_emitted = Some(current_at(&inner, now, now_utc, STALE));

        let (t, state) = fold_locked(
            &mut inner,
            |tr, now| tr.observe(DrainObservation::Clear, now),
            now,
            now_utc,
            STALE,
        );
        assert_eq!(state, CoordDrainState::Clear);
        assert!(t.changed);
    }

    #[test]
    fn a_miss_inside_the_budget_keeps_a_fresh_known_state() {
        // The three-miss budget is unchanged when there was no silence.
        let base = Instant::now();
        let mut inner = inner_read_clear_at(base);
        let (now, now_utc) = after(base, 30);
        let (t, state) = fold_locked(
            &mut inner,
            |tr, now| tr.miss("timeout", now),
            now,
            now_utc,
            STALE,
        );
        assert_eq!(state, CoordDrainState::Clear);
        assert!(!t.changed);
    }

    #[test]
    fn a_cause_only_unknown_rewrite_is_not_a_change() {
        // `miss` says a cause-only rewrite of an Unknown is not worth an event
        // per tick. The fold used to override that by comparing the causes.
        let base = Instant::now();
        let mut inner = inner_read_clear_at(base);
        let mut clock = 0;
        let mut last = None;
        for _ in 0..5 {
            clock += 30;
            let (now, now_utc) = after(base, clock);
            last = Some(fold_locked(
                &mut inner,
                |tr, now| tr.miss("timeout", now),
                now,
                now_utc,
                STALE,
            ));
        }
        let (t, state) = last.expect("folded");
        assert!(
            matches!(&state, CoordDrainState::Unknown { cause, .. } if cause.contains("5 consecutive")),
            "got {state:?}"
        );
        assert!(!t.changed, "the 5th miss rewrote the cause only");
    }

    /// A cache that last folded a successful drained read (until X, reason R)
    /// at `t0()` / `base`, and has announced it.
    fn inner_read_drained_at(base: Instant) -> (Inner, Option<DateTime<Utc>>) {
        let until = Some(t0() + chrono::Duration::hours(4));
        let mut inner = inner_read_clear_at(base);
        inner.tracker.observe(
            DrainObservation::Drained {
                until,
                reason: Some("rebuild".into()),
            },
            t0(),
        );
        inner.last_emitted = Some(inner.tracker.state().clone());
        (inner, until)
    }

    #[test]
    fn a_failed_read_after_a_silence_does_not_bring_a_drain_back_either() {
        let base = Instant::now();
        let (mut inner, _) = inner_read_drained_at(base);
        let (now, now_utc) = after(base, 600);
        let (_, state) = fold_locked(
            &mut inner,
            |tr, now| tr.miss("timeout", now),
            now,
            now_utc,
            STALE,
        );
        assert!(
            matches!(&state, CoordDrainState::Unknown { since, .. } if *since == t0()),
            "got {state:?}"
        );
    }

    #[test]
    fn a_drains_reason_survives_a_silence_that_interrupted_it() {
        // The heartbeat never carries `reason`. When the same drain comes back
        // after the silence, the reason read before it must still be there:
        // the one `me/drain` re-read is not retried if it fails.
        let base = Instant::now();
        let (mut inner, until) = inner_read_drained_at(base);
        let (now, now_utc) = after(base, 600);
        let (t, state) = fold_locked(
            &mut inner,
            |tr, now| {
                tr.observe(
                    DrainObservation::Drained {
                        until,
                        reason: None,
                    },
                    now,
                )
            },
            now,
            now_utc,
            STALE,
        );
        assert_eq!(
            state,
            CoordDrainState::Drained {
                until,
                reason: Some("rebuild".into())
            }
        );
        assert!(t.entered_drained, "the reason is still re-read once");
    }

    #[test]
    fn a_drains_reason_survives_three_misses_too() {
        let mut tr = DrainTracker::new(t0());
        let until = Some(t0() + chrono::Duration::hours(4));
        tr.observe(
            DrainObservation::Drained {
                until,
                reason: Some("rebuild".into()),
            },
            t0(),
        );
        for _ in 0..4 {
            tr.miss("timeout", t0());
        }
        assert!(matches!(tr.state(), CoordDrainState::Unknown { .. }));
        tr.observe(
            DrainObservation::Drained {
                until,
                reason: None,
            },
            t0(),
        );
        assert_eq!(
            tr.state(),
            &CoordDrainState::Drained {
                until,
                reason: Some("rebuild".into())
            }
        );
        // A DIFFERENT drain is not given the old one's reason.
        let mut tr2 = tr.clone();
        tr2.miss("x", t0());
        tr2.miss("x", t0());
        tr2.miss("x", t0());
        tr2.observe(
            DrainObservation::Drained {
                until: Some(t0() + chrono::Duration::hours(9)),
                reason: None,
            },
            t0(),
        );
        assert!(
            matches!(tr2.state(), CoordDrainState::Drained { reason: None, .. }),
            "got {:?}",
            tr2.state()
        );
        // A clear in between forgets the drain.
        tr.miss("x", t0());
        tr.miss("x", t0());
        tr.miss("x", t0());
        tr.observe(DrainObservation::Clear, t0());
        tr.observe(
            DrainObservation::Drained {
                until,
                reason: None,
            },
            t0(),
        );
        assert!(
            matches!(tr.state(), CoordDrainState::Drained { reason: None, .. }),
            "got {:?}",
            tr.state()
        );
    }

    #[test]
    fn a_failed_local_read_after_a_silence_keeps_a_non_coord_box_unknown() {
        // NotEnrolled + silence + an INDETERMINATE local read (folded as a
        // miss) stays Unknown: the same fail-closed posture as
        // `an_indeterminate_local_read_defers_while_an_absent_one_allows`.
        // The next positive NotEnrolled read ends it.
        let base = Instant::now();
        let mut inner = inner_read_clear_at(base);
        inner.tracker.observe(
            DrainObservation::NotEnrolled {
                why: "no machine.json",
            },
            t0(),
        );
        inner.last_emitted = Some(inner.tracker.state().clone());
        let (now, now_utc) = after(base, 600);
        let (_, state) = fold_locked(
            &mut inner,
            |tr, now| tr.miss("machine.json unreadable", now),
            now,
            now_utc,
            STALE,
        );
        assert!(!state.allows_autonomous_spawns(), "got {state:?}");
        let (now, now_utc) = after(base, 630);
        let (_, state) = fold_locked(
            &mut inner,
            |tr, now| {
                tr.observe(
                    DrainObservation::NotEnrolled {
                        why: "no machine.json",
                    },
                    now,
                )
            },
            now,
            now_utc,
            STALE,
        );
        assert!(state.allows_autonomous_spawns(), "got {state:?}");
    }

    #[test]
    fn a_reader_announces_a_silence_once_not_once_per_second() {
        // The stale cause carries its age in seconds. Compared in full, every
        // `current()` call during the silence was a new state to announce.
        let base = Instant::now();
        let mut inner = inner_read_clear_at(base);
        let (now, now_utc) = after(base, 100);
        let (state, emit) = read_locked(&mut inner, now, now_utc, STALE);
        assert!(matches!(state, CoordDrainState::Unknown { .. }));
        assert!(emit, "the first read of the silence announces it");
        for secs in [101, 150, 400] {
            let (now, now_utc) = after(base, secs);
            let (state, emit) = read_locked(&mut inner, now, now_utc, STALE);
            assert!(
                matches!(&state, CoordDrainState::Unknown { cause, .. } if cause.contains(&format!("{secs}s"))),
                "got {state:?}"
            );
            assert!(!emit, "{secs}s: same silence, same episode");
        }
        // And nothing is announced before the first fold.
        let mut fresh = inner_read_clear_at(base);
        fresh.last_emitted = None;
        let (now, now_utc) = after(base, 100);
        assert!(!read_locked(&mut fresh, now, now_utc, STALE).1);
    }

    #[test]
    fn same_episode_ignores_an_unknowns_cause_and_nothing_else() {
        let unknown = |since, cause: &str| CoordDrainState::Unknown {
            since,
            cause: cause.to_string(),
        };
        assert!(same_episode(
            &unknown(t0(), "no drain read for 96s"),
            &unknown(t0(), "no drain read for 97s"),
        ));
        assert!(!same_episode(
            &unknown(t0(), "x"),
            &unknown(t0() + chrono::Duration::seconds(1), "x"),
        ));
        let until = Some(t0() + chrono::Duration::hours(1));
        // A reason filled in by me/drain is still worth an event.
        assert!(!same_episode(
            &CoordDrainState::Drained {
                until,
                reason: None
            },
            &CoordDrainState::Drained {
                until,
                reason: Some("rebuild".into())
            },
        ));
        assert!(!same_episode(&CoordDrainState::Clear, &unknown(t0(), "x")));
    }

    #[test]
    fn snapshot_serializes_camel_case_with_counts() {
        let inner = Inner {
            tracker: DrainTracker::new(t0()),
            last_fold: Instant::now(),
            last_fold_at: t0(),
            deferred: [
                (SpawnOrigin::Steward, "merge-train".to_string()),
                (SpawnOrigin::LoopingAgent, "a1".to_string()),
                (SpawnOrigin::LoopingAgent, "a2".to_string()),
            ]
            .into_iter()
            .collect(),
            deferred_capped: false,
            last_emitted: None,
            folded_once: true,
            dispatch_role: RoleReading::Known(None),
            role_provenance: RoleProvenance::Coord { observed_at: t0() },
            role_persisted_at: None,
        };
        let snap = snapshot_of(
            &CoordDrainState::Drained {
                until: None,
                reason: Some("rebuild".into()),
            },
            &inner,
        );
        let json = serde_json::to_value(&snap).unwrap();
        assert_eq!(json["state"], "drained");
        assert_eq!(json["autonomousSpawnsAllowed"], false);
        assert_eq!(json["reason"], "rebuild");
        assert_eq!(json["deferredCount"], 3);
        assert_eq!(json["deferredByOrigin"]["looping_agent"], 2);
        assert_eq!(json["deferredByOrigin"]["steward"], 1);
        assert!(json["ownsSharedRootState"].is_boolean(), "{json}");
    }

    #[test]
    fn a_drain_past_its_until_allows_before_any_read_folds_it() {
        let until = Some(t0() + chrono::Duration::minutes(5));
        let drained = CoordDrainState::Drained {
            until,
            reason: None,
        };
        assert!(!gate_for_at(&drained, SpawnOrigin::Steward, t0()).allows());
        assert!(gate_for_at(
            &drained,
            SpawnOrigin::Steward,
            t0() + chrono::Duration::minutes(5)
        )
        .allows());
        let base = Instant::now();
        assert_eq!(
            effective_state(
                &drained,
                base,
                t0(),
                Duration::from_secs(95),
                base,
                t0() + chrono::Duration::minutes(6)
            ),
            CoordDrainState::Clear
        );
    }

    #[test]
    fn a_deferral_names_the_class_of_the_state_that_deferred_it() {
        let unknown = CoordDrainState::Unknown {
            since: t0(),
            cause: "x".into(),
        };
        match gate_for(&unknown, SpawnOrigin::Scheduler) {
            DrainGate::Defer { class, .. } => {
                assert_eq!(class, DeferClass::Unknown);
                assert_eq!(class.code(), "drain_unreadable");
                assert_eq!(class.label(), "unknown");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(DeferClass::Drained.code(), "device_drained");
        let body = serde_json::to_value(api_refusal("r", DeferClass::Unknown)).unwrap();
        assert_eq!(body["code"], "drain_unreadable");
        assert_eq!(body["error"], "r");
    }

    #[tokio::test]
    async fn held_until_allowed_runs_the_future_at_once_when_nothing_defers() {
        // A non-autonomous origin never defers, whatever the global state is.
        let out = held_until_allowed(SpawnOrigin::OperatorChat, "k".into(), async { 7 }).await;
        assert_eq!(out, 7);
    }

    /// Review N4: a caller-supplied key component is passed through only while
    /// it is short and key-safe; anything else becomes a fixed-width digest, so
    /// the key length is bounded whatever the caller sends.
    #[test]
    fn a_work_key_is_bounded_however_long_the_callers_half_is() {
        assert_eq!(
            bounded_work_key("http_terminal", "merge-train"),
            "http_terminal:merge-train"
        );
        let long = "x".repeat(10_000);
        let key = bounded_work_key("relay_terminal", &long);
        assert!(
            key.len() <= "relay_terminal".len() + 1 + MAX_WORK_KEY_TAIL,
            "unbounded key: {} bytes",
            key.len()
        );
        // Stable per distinct value, and distinct values stay distinct.
        assert_eq!(key, bounded_work_key("relay_terminal", &long));
        assert_ne!(key, bounded_work_key("relay_terminal", &"y".repeat(10_000)));
        // A newline or a control character is digested rather than embedded in
        // a key that is logged and rendered.
        assert!(bounded_work_key("proxy_terminal", "a\nb").contains(":#"));
        assert!(bounded_work_key("proxy_terminal", "").contains(":#"));
    }

    /// Review S5: the release pacer is monotone and spaces successive claims,
    /// so N held tasks start spread out instead of all at once.
    #[test]
    fn the_release_pacer_spaces_successive_claims_and_never_moves_backwards() {
        let spacing = Duration::from_millis(1_500);
        let jitter = Duration::from_millis(100);
        let t0 = tokio::time::Instant::now();

        // Nothing queued: start now.
        assert_eq!(next_release_slot(t0, None, spacing, jitter), t0);
        // A slot already claimed for now: the next one is spacing + jitter later.
        let second = next_release_slot(t0, Some(t0), spacing, jitter);
        assert_eq!(second, t0 + spacing + jitter);
        // ...and a third stacks on the second, so ten tasks take ~10 * spacing.
        let third = next_release_slot(t0, Some(second), spacing, jitter);
        assert_eq!(third, second + spacing + jitter);
        // A stale slot (already past) does not hold anything back.
        let later = t0 + Duration::from_secs(60);
        assert_eq!(next_release_slot(later, Some(t0), spacing, jitter), later);
        // …but one that passed LESS than a spacing ago still does: a claim 1 s
        // after a release waits out the rest of the spacing (plan 2026-10-28
        // Phase 2 — this returned `t0 + 1 s` before).
        let one_s_later = t0 + Duration::from_secs(1);
        assert_eq!(
            next_release_slot(one_s_later, Some(t0), spacing, jitter),
            t0 + spacing + jitter
        );
    }

    // -- Dispatch role ------------------------------------------------------

    #[test]
    fn dispatch_role_parses_coords_three_spellings_and_nothing_else() {
        assert_eq!(
            DispatchRole::parse("workhorse"),
            Some(DispatchRole::Workhorse)
        );
        assert_eq!(DispatchRole::parse("bench"), Some(DispatchRole::Bench));
        assert_eq!(DispatchRole::parse("ci_node"), Some(DispatchRole::CiNode));
        assert_eq!(DispatchRole::parse("CI_NODE"), None);
        assert_eq!(DispatchRole::parse("mystery"), None);
        for r in [
            DispatchRole::Workhorse,
            DispatchRole::Bench,
            DispatchRole::CiNode,
        ] {
            assert_eq!(DispatchRole::parse(r.as_wire()), Some(r));
        }
        assert!(!DispatchRole::Workhorse.closes_agent_lane());
        assert!(DispatchRole::Bench.closes_agent_lane());
        assert!(DispatchRole::CiNode.closes_agent_lane());
    }

    #[test]
    fn the_role_is_read_from_both_wires_and_absence_or_an_unknown_spelling_is_none() {
        // The me/drain answer coord serves a ci_node device with a clear drain.
        assert_eq!(
            parse_me_drain_role(r#"{"state":"clear","dispatch_role":"ci_node"}"#),
            ServedRole::Served(Some(DispatchRole::CiNode))
        );
        assert_eq!(
            parse_register_role(r#"{"drain":{"state":"clear","dispatch_role":"bench"}}"#),
            ServedRole::Served(Some(DispatchRole::Bench))
        );
        // A missing key is a role that was NOT read, never "no role".
        assert_eq!(
            parse_me_drain_role(r#"{"state":"clear"}"#),
            ServedRole::NotServed
        );
        assert_eq!(
            parse_register_role(r#"{"drain":{"state":"clear"}}"#),
            ServedRole::NotServed
        );
        assert_eq!(
            parse_register_role(r#"{"drain":{"state":"clear","dispatch_role":7}}"#),
            ServedRole::NotServed
        );
        // A served spelling this build does not know is served-but-unknown.
        assert_eq!(
            parse_register_role(r#"{"drain":{"state":"clear","dispatch_role":"mystery"}}"#),
            ServedRole::Served(None)
        );
        assert_eq!(
            parse_register_role(r#"{"dispatch_role":"ci_node"}"#),
            ServedRole::NotServed,
            "only the drain object's key counts on the register wire"
        );
        assert_eq!(parse_me_drain_role("not json"), ServedRole::NotServed);
        // The role never changes how the drain itself parses.
        assert_eq!(
            parse_me_drain_response(r#"{"state":"clear","dispatch_role":"ci_node"}"#),
            DrainObservation::Clear
        );
    }

    /// The defect this exists for: coord answers `clear` + `ci_node`, and the
    /// runner used to read only `clear` and let every autonomous path run.
    #[test]
    fn a_role_that_closes_the_agent_lane_defers_every_autonomous_origin_while_the_drain_is_clear() {
        for role in [DispatchRole::CiNode, DispatchRole::Bench] {
            // No coord device has a role coord could serve it: never held.
            for o in SpawnOrigin::ALL {
                assert_eq!(
                    gate_with_role_at(
                        &CoordDrainState::NotEnrolled { why: "x" },
                        Some(role),
                        o,
                        t0()
                    ),
                    DrainGate::Allow,
                    "{role:?} {o:?}"
                );
            }
            for state in [CoordDrainState::Clear] {
                for o in SpawnOrigin::ALL {
                    let g = gate_with_role_at(&state, Some(role), o, t0());
                    if o.is_autonomous() {
                        match g {
                            DrainGate::Defer { reason, class } => {
                                assert_eq!(class, DeferClass::RoleClosed, "{role:?} {o:?}");
                                assert!(reason.contains(role.as_wire()), "{reason}");
                            }
                            DrainGate::Allow => panic!("{role:?} {state:?} allowed {o:?}"),
                        }
                    } else {
                        assert_eq!(
                            g,
                            DrainGate::Allow,
                            "{role:?} must not touch the operator's {o:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_role_reason_carries_exactly_one_promise_tail_like_the_drain_reasons() {
        match role_gate(Some(DispatchRole::CiNode), SpawnOrigin::Unknown) {
            DrainGate::Defer { reason, .. } => {
                let (head, tail) = reason.rsplit_once(" — ").expect("a \" — \" tail");
                assert!(
                    head.contains("ci_node") && head.contains("agent lane"),
                    "{head}"
                );
                assert!(tail.contains("runs only if the role changes"), "{tail}");
                assert_eq!(reason.matches(" — ").count(), 1, "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_read_whose_drain_object_did_not_parse_keeps_the_role() {
        use ServedRole::{NotServed, Served};
        let ci = Some(DispatchRole::CiNode);
        let absent = DrainObservation::Absent { detail: "x".into() };
        assert_eq!(role_update_for(&absent, NotServed), RoleUpdate::Keep);
        assert_eq!(role_update_for(&absent, Served(ci)), RoleUpdate::Keep);
        assert_eq!(
            role_update_for(&DrainObservation::Unreadable, Served(ci)),
            RoleUpdate::Keep
        );
        assert_eq!(
            role_update_for(&DrainObservation::Clear, Served(ci)),
            RoleUpdate::Served(ci)
        );
        // Served, but a spelling this build does not know: today's behaviour.
        assert_eq!(
            role_update_for(&DrainObservation::Clear, Served(None)),
            RoleUpdate::Served(None)
        );
        assert_eq!(
            role_update_for(
                &DrainObservation::Drained {
                    until: None,
                    reason: None
                },
                Served(Some(DispatchRole::Bench))
            ),
            RoleUpdate::Served(Some(DispatchRole::Bench))
        );
    }

    /// Review S1: coord omits `dispatch_role` exactly when its ROLE read
    /// failed, and still serves a readable `clear`. That must not reopen the
    /// agent lane on a `ci_node` box: the cached role is kept.
    #[test]
    fn a_readable_drain_that_omits_the_role_keeps_a_closing_role() {
        let ci = RoleReading::Known(Some(DispatchRole::CiNode));
        let update = role_update_for(
            &DrainObservation::Clear,
            parse_me_drain_role(r#"{"state":"clear"}"#),
        );
        assert_eq!(update, RoleUpdate::Keep);
        assert_eq!(apply_role_update(ci, update), (ci, false));
        // The next read that serves the key does replace it.
        let reopened = role_update_for(
            &DrainObservation::Clear,
            parse_me_drain_role(r#"{"state":"clear","dispatch_role":"workhorse"}"#),
        );
        assert_eq!(
            apply_role_update(ci, reopened),
            (RoleReading::Known(Some(DispatchRole::Workhorse)), true)
        );
    }

    #[test]
    fn a_known_open_role_keeps_todays_behaviour_exactly() {
        let drained = CoordDrainState::Drained {
            until: None,
            reason: Some("rebuild".into()),
        };
        let unknown = CoordDrainState::Unknown {
            since: t0(),
            cause: "x".into(),
        };
        for role in [None, Some(DispatchRole::Workhorse)] {
            for state in [
                CoordDrainState::Clear,
                CoordDrainState::NotEnrolled { why: "x" },
                drained.clone(),
                unknown.clone(),
            ] {
                for o in SpawnOrigin::ALL {
                    assert_eq!(
                        gate_with_role_at(&state, role, o, t0()),
                        gate_for_at(&state, o, t0()),
                        "{role:?} {state:?} {o:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_role_is_reported_over_a_drain_when_both_close() {
        let drained = CoordDrainState::Drained {
            until: None,
            reason: None,
        };
        match gate_with_role_at(
            &drained,
            Some(DispatchRole::CiNode),
            SpawnOrigin::Steward,
            t0(),
        ) {
            DrainGate::Defer { class, .. } => assert_eq!(class, DeferClass::RoleClosed),
            other => panic!("{other:?}"),
        }
        assert_eq!(DeferClass::RoleClosed.code(), "role_closes_agent_lane");
        assert_eq!(DeferClass::RoleClosed.label(), "role_closed");
    }

    #[test]
    fn a_failed_read_keeps_the_role_and_a_successful_read_replaces_it() {
        let ci_role = Some(DispatchRole::CiNode);
        let ci = RoleReading::Known(ci_role);
        let none = RoleReading::Known(None);
        assert_eq!(apply_role_update(ci, RoleUpdate::Keep), (ci, false));
        assert_eq!(
            apply_role_update(ci, RoleUpdate::Served(ci_role)),
            (ci, false)
        );
        assert_eq!(
            apply_role_update(none, RoleUpdate::Served(ci_role)),
            (ci, true)
        );
        // Unknown is replaced by the first served role, and kept by a failed read.
        assert_eq!(
            apply_role_update(RoleReading::Unknown, RoleUpdate::Served(ci_role)),
            (ci, true)
        );
        assert_eq!(
            apply_role_update(RoleReading::Unknown, RoleUpdate::Keep),
            (RoleReading::Unknown, false)
        );
        // "Not enrolled" keeps whatever is known: a transient unreadable
        // machine.json must not wipe a seeded ci_node.
        assert_eq!(
            apply_role_update(RoleReading::Unknown, RoleUpdate::NotEnrolled),
            (RoleReading::Unknown, false)
        );
        assert_eq!(apply_role_update(ci, RoleUpdate::NotEnrolled), (ci, false));
        // A served role this build does not know: today's behaviour.
        assert_eq!(
            apply_role_update(ci, RoleUpdate::Served(None)),
            (none, true)
        );
    }

    #[test]
    fn the_snapshot_says_autonomous_spawns_are_off_under_a_closing_role() {
        let mut inner = Inner {
            tracker: DrainTracker::new(DateTime::<Utc>::UNIX_EPOCH),
            last_fold: Instant::now(),
            last_fold_at: DateTime::<Utc>::UNIX_EPOCH,
            deferred: BTreeSet::new(),
            deferred_capped: false,
            last_emitted: None,
            folded_once: true,
            dispatch_role: RoleReading::Known(Some(DispatchRole::CiNode)),
            role_provenance: RoleProvenance::Coord {
                observed_at: DateTime::<Utc>::UNIX_EPOCH,
            },
            role_persisted_at: None,
        };
        let snap = snapshot_of(&CoordDrainState::Clear, &inner);
        assert_eq!(
            snap.state, "clear",
            "the role never rewrites the drain state"
        );
        assert!(!snap.autonomous_spawns_allowed);
        assert!(snap.agent_lane_closed_by_role);
        assert_eq!(snap.dispatch_role, Some("ci_node"));

        assert_eq!(snap.dispatch_role_source, "coord");

        // A runner that is not a coord device keeps the role in memory, but no
        // lane is closed by it, and the snapshot must not say one is.
        let snap = snapshot_of(&CoordDrainState::NotEnrolled { why: "test" }, &inner);
        assert!(snap.autonomous_spawns_allowed);
        assert!(!snap.agent_lane_closed_by_role);

        inner.dispatch_role = RoleReading::Known(None);
        let snap = snapshot_of(&CoordDrainState::Clear, &inner);
        assert!(snap.autonomous_spawns_allowed);
        assert!(!snap.agent_lane_closed_by_role);
        assert_eq!(snap.dispatch_role, None);

        // An UNKNOWN role: nothing closes the lane by name, and autonomous
        // spawns are still off, and the snapshot says why.
        inner.dispatch_role = RoleReading::Unknown;
        inner.role_provenance = RoleProvenance::None;
        let snap = snapshot_of(&CoordDrainState::Clear, &inner);
        assert!(!snap.autonomous_spawns_allowed);
        assert!(!snap.agent_lane_closed_by_role);
        assert_eq!(snap.dispatch_role, None);
        assert_eq!(snap.dispatch_role_source, "unknown");
        assert_eq!(snap.dispatch_role_observed_at, None);
        // The source is derived from the state too: not enrolled says so,
        // whatever reading is kept, and spawns run.
        let snap = snapshot_of(&CoordDrainState::NotEnrolled { why: "x" }, &inner);
        assert_eq!(snap.dispatch_role_source, "not_enrolled");
        assert!(snap.autonomous_spawns_allowed);
        // A persisted reading says so.
        inner.dispatch_role = RoleReading::Known(Some(DispatchRole::CiNode));
        inner.role_provenance = RoleProvenance::Persisted {
            observed_at: DateTime::<Utc>::UNIX_EPOCH,
        };
        let snap = snapshot_of(&CoordDrainState::Clear, &inner);
        assert_eq!(snap.dispatch_role_source, "persisted");
        assert_eq!(
            snap.dispatch_role_observed_at,
            Some(DateTime::<Utc>::UNIX_EPOCH)
        );
    }

    // -- Phase 1 of plan 2026-10-19-ci-nodes-run-the-tauri-runner-always-on-as-ci-node-role --
    //
    // These drive the LIVE process-global cache (the thing every spawn door
    // reads), not the pure `gate_with_role_at`: they go red if the heartbeat
    // stops caching the role or a door stops reading it.

    /// The autonomous origins of the plan's list: boot tab restore, AI-session
    /// boot resume and workflow auto-resume (`BootResume`), steward
    /// restart-after-drain (`Steward`), looping agents, the scheduler.
    const NAMED_AUTONOMOUS: [SpawnOrigin; 4] = [
        SpawnOrigin::BootResume,
        SpawnOrigin::Steward,
        SpawnOrigin::LoopingAgent,
        SpawnOrigin::Scheduler,
    ];

    /// Reset the global cache to a no-coord device with no role.
    async fn reset_global_role() {
        reset_global_for_test();
        assert_eq!(current_dispatch_role(), RoleReading::Unknown);
    }

    /// Cache a role the way `POST /coord/devices/register` delivers it.
    async fn cache_role_from_register(body: &str) {
        note_heartbeat(HeartbeatOutcome::Registered {
            drain: parse_register_response(body),
            dispatch_role: parse_register_role(body),
        })
        .await;
    }

    /// Cache a role the way `GET /coord/devices/me/drain` delivers it (the
    /// `NotSent` arm of `note_heartbeat`, minus the HTTP).
    fn cache_role_from_me_drain(body: &str) {
        let obs = parse_me_drain_response(body);
        let update = role_update_for(&obs, parse_me_drain_role(body));
        fold_with_role(update, |tr, now| tr.observe(obs, now));
    }

    fn assert_every_autonomous_origin_is_role_deferred() {
        assert!(!autonomous_spawns_allowed_now());
        for o in SpawnOrigin::ALL {
            let g = drain_gate(o);
            if o.is_autonomous() {
                match g {
                    DrainGate::Defer { class, .. } => {
                        assert_eq!(class, DeferClass::RoleClosed, "{o:?}");
                        assert_eq!(class.code(), "role_closes_agent_lane");
                    }
                    DrainGate::Allow => panic!("autonomous {o:?} was allowed on a closed lane"),
                }
            } else {
                assert_eq!(g, DrainGate::Allow, "operator origin {o:?} must pass");
            }
        }
        for o in NAMED_AUTONOMOUS {
            assert!(!drain_gate(o).allows(), "{o:?}");
        }
    }

    #[tokio::test]
    async fn a_ci_node_role_cached_from_either_wire_defers_every_autonomous_origin_live() {
        let _g = GLOBAL_TEST_LOCK.lock().await;
        for role in ["ci_node", "bench"] {
            // Source 1: POST /coord/devices/register.
            reset_global_role().await;
            cache_role_from_register(&format!(
                r#"{{"drain":{{"state":"clear","dispatch_role":"{role}"}}}}"#
            ))
            .await;
            assert_eq!(
                current_dispatch_role().role().map(DispatchRole::as_wire),
                Some(role)
            );
            assert_every_autonomous_origin_is_role_deferred();

            // Source 2: GET /coord/devices/me/drain.
            reset_global_role().await;
            cache_role_from_me_drain(&format!(r#"{{"state":"clear","dispatch_role":"{role}"}}"#));
            assert_eq!(
                current_dispatch_role().role().map(DispatchRole::as_wire),
                Some(role)
            );
            assert_every_autonomous_origin_is_role_deferred();
        }
        reset_global_role().await;
    }

    #[tokio::test]
    async fn an_omitted_role_keeps_a_closing_role_and_workhorse_reopens_live() {
        let _g = GLOBAL_TEST_LOCK.lock().await;
        reset_global_role().await;
        // A ci_node box first, so the allow below is a CHANGE, not a default.
        cache_role_from_register(r#"{"drain":{"state":"clear","dispatch_role":"ci_node"}}"#).await;
        assert!(!autonomous_spawns_allowed_now());
        // coord omits dispatch_role when its ROLE read failed and still serves
        // a readable clear: that must KEEP the cached ci_node, on both wires.
        cache_role_from_register(r#"{"drain":{"state":"clear"}}"#).await;
        assert_eq!(current_dispatch_role().role(), Some(DispatchRole::CiNode));
        assert_every_autonomous_origin_is_role_deferred();
        cache_role_from_me_drain(r#"{"state":"clear"}"#);
        assert_eq!(current_dispatch_role().role(), Some(DispatchRole::CiNode));
        assert_every_autonomous_origin_is_role_deferred();
        // Only a SERVED role replaces it.
        cache_role_from_me_drain(r#"{"state":"clear","dispatch_role":"workhorse"}"#);
        assert_eq!(
            current_dispatch_role().role(),
            Some(DispatchRole::Workhorse)
        );
        for o in SpawnOrigin::ALL {
            assert_eq!(drain_gate(o), DrainGate::Allow, "{o:?}");
        }
        reset_global_role().await;
    }

    /// The other half of what a `ci_node` box needs: the role closes the AGENT
    /// lane only, so coord-dispatched CI builds keep running. They do because
    /// the CI-node lane (`src/ci_node/`) never consults this gate or the spawn
    /// authorization at all. A tripwire on DIRECT references only (a helper
    /// elsewhere that gates internally would not trip it): a CI lane that
    /// started asking the drain gate would be closed by `ci_node`, the very
    /// role that exists to run it.
    #[test]
    fn the_ci_node_lane_never_consults_the_agent_lane_gate() {
        fn rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read ci_node dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    rs_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ci_node");
        let mut files = Vec::new();
        rs_files(&root, &mut files);
        assert!(files.len() >= 5, "found only {files:?} under {root:?}");
        for file in &files {
            let text = std::fs::read_to_string(file).expect("read ci_node source");
            for needle in [
                "coord_drain_state",
                "agent_authorization",
                "drain_gate",
                "authorize_spawn",
                "SpawnOrigin",
            ] {
                assert!(
                    !text.contains(needle),
                    "{} references `{needle}`: the CI-node lane must stay outside the \
                     agent-lane gate, or a `ci_node` dispatch role closes CI too",
                    file.display()
                );
            }
        }
    }

    /// No served role and none persisted: autonomous spawns defer as
    /// `Unknown` (coord's own `LaneState::Unknown` posture), the operator's
    /// pass, a drain is still reported as the drain, and a runner that is no
    /// coord device is never held by a role it cannot have.
    #[test]
    fn an_unknown_role_defers_every_autonomous_origin_after_the_drain() {
        for o in SpawnOrigin::ALL {
            let g = gate_with_role_at(&CoordDrainState::Clear, RoleReading::Unknown, o, t0());
            if o.is_autonomous() {
                match g {
                    DrainGate::Defer { reason, class } => {
                        assert_eq!(class, DeferClass::Unknown, "{o:?}");
                        assert!(reason.contains("dispatch role"), "{reason}");
                        assert_eq!(reason.matches(" — ").count(), 1, "{reason}");
                    }
                    DrainGate::Allow => panic!("an unknown role let {o:?} spawn"),
                }
            } else {
                assert_eq!(g, DrainGate::Allow, "the operator's {o:?} passes");
            }
            assert_eq!(
                gate_with_role_at(
                    &CoordDrainState::NotEnrolled { why: "x" },
                    RoleReading::Unknown,
                    o,
                    t0()
                ),
                DrainGate::Allow,
                "no coord device, no role: {o:?}"
            );
        }
        let drained = CoordDrainState::Drained {
            until: None,
            reason: Some("rebuild".into()),
        };
        match gate_with_role_at(&drained, RoleReading::Unknown, SpawnOrigin::Steward, t0()) {
            DrainGate::Defer { class, reason } => {
                assert_eq!(class, DeferClass::Drained);
                assert!(reason.contains("rebuild"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        assert!(!autonomous_allowed(
            &CoordDrainState::Clear,
            RoleReading::Unknown
        ));
        assert!(autonomous_allowed(
            &CoordDrainState::NotEnrolled { why: "x" },
            RoleReading::Unknown
        ));
        assert!(autonomous_allowed(
            &CoordDrainState::NotEnrolled { why: "x" },
            Some(DispatchRole::CiNode).into()
        ));
    }

    /// `autonomous_allowed` (the replay edges, the snapshot, the deferral
    /// count) must agree with the gate for every state and reading.
    #[test]
    fn autonomous_allowed_agrees_with_the_gate_everywhere() {
        let states = [
            CoordDrainState::Clear,
            CoordDrainState::NotEnrolled { why: "x" },
            CoordDrainState::Drained {
                until: None,
                reason: None,
            },
            // An expired drain is over, whether or not a read folded it yet.
            CoordDrainState::Drained {
                until: Some(t0() - chrono::Duration::hours(1)),
                reason: None,
            },
            CoordDrainState::Drained {
                until: Some(Utc::now() + chrono::Duration::hours(1)),
                reason: None,
            },
            CoordDrainState::Unknown {
                since: t0(),
                cause: "x".into(),
            },
        ];
        let readings = [
            RoleReading::Unknown,
            RoleReading::Known(None),
            RoleReading::Known(Some(DispatchRole::Workhorse)),
            RoleReading::Known(Some(DispatchRole::Bench)),
            RoleReading::Known(Some(DispatchRole::CiNode)),
        ];
        for state in &states {
            for role in readings {
                for o in SpawnOrigin::ALL.into_iter().filter(|o| o.is_autonomous()) {
                    assert_eq!(
                        autonomous_allowed(state, role),
                        gate_with_role_at(state, role, o, t0()).allows(),
                        "{state:?} {role:?} {o:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_persisted_closing_role_seeds_anywhere_and_an_open_one_only_for_its_own_device() {
        let at = t0();
        let dev = || Some("dev-a".to_string());
        let prod = || Some("https://coord.example".to_string());
        let ci = PersistedRole::new(Some(DispatchRole::CiNode), dev(), prod(), at);
        let bench = PersistedRole::new(Some(DispatchRole::Bench), None, None, at);
        let work = PersistedRole::new(Some(DispatchRole::Workhorse), dev(), prod(), at);
        let unrecognised = PersistedRole::new(None, dev(), prod(), at);
        let ci_r = Some(RoleReading::Known(Some(DispatchRole::CiNode)));
        let p = Some("https://coord.example");
        for device in [Some("dev-a"), Some("dev-b"), None] {
            for base in [p, Some("http://127.0.0.1:9000"), None] {
                assert_eq!(seed_reading(&ci, device, base), ci_r, "{device:?} {base:?}");
                assert_eq!(
                    seed_reading(&bench, device, base),
                    Some(RoleReading::Known(Some(DispatchRole::Bench))),
                    "{device:?} {base:?}"
                );
            }
        }
        assert_eq!(
            seed_reading(&work, Some("dev-a"), p),
            Some(RoleReading::Known(Some(DispatchRole::Workhorse)))
        );
        assert_eq!(
            seed_reading(&work, Some("dev-b"), p),
            None,
            "another device's reading"
        );
        assert_eq!(seed_reading(&work, None, p), None, "an unnamed device");
        assert_eq!(
            seed_reading(&work, Some("dev-a"), Some("http://127.0.0.1:9000")),
            None,
            "another coord's reading"
        );
        assert_eq!(
            seed_reading(&work, Some("dev-a"), None),
            None,
            "an unresolved coord"
        );
        let mut legacy = work.clone();
        legacy.coord_base = None;
        assert_eq!(
            seed_reading(&legacy, Some("dev-a"), p),
            None,
            "a file naming no coord"
        );
        assert_eq!(
            seed_reading(&unrecognised, Some("dev-a"), p),
            Some(RoleReading::Known(None))
        );
        let mut future = ci.clone();
        future.schema = 2;
        assert_eq!(
            seed_reading(&future, Some("dev-a"), p),
            None,
            "another schema"
        );
        // A spelling a later build wrote and this one does not know closes
        // nothing, so it is held to the same-device-and-coord rule.
        let mut odd = work.clone();
        odd.dispatch_role = Some("frobnicator".into());
        assert_eq!(seed_reading(&odd, Some("dev-b"), p), None);
        assert_eq!(
            seed_reading(&odd, Some("dev-a"), p),
            Some(RoleReading::Known(None))
        );
    }

    #[test]
    fn the_persisted_role_round_trips_and_an_unreadable_file_seeds_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join(ROLE_FILE_NAME);
        assert_eq!(read_persisted_role(&path), Ok(None), "absent");
        let record =
            PersistedRole::new(Some(DispatchRole::CiNode), Some("dev-a".into()), None, t0());
        write_persisted_role(&path, &record).expect("write");
        assert_eq!(read_persisted_role(&path), Ok(Some(record.clone())));
        // The rename leaves no temp file behind.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(ROLE_FILE_NAME)]);
        // Overwrite in place.
        let next = PersistedRole::new(
            Some(DispatchRole::Workhorse),
            Some("dev-a".into()),
            None,
            t0(),
        );
        write_persisted_role(&path, &next).expect("overwrite");
        assert_eq!(read_persisted_role(&path), Ok(Some(next)));
        // Torn or foreign content is an error, never a role.
        std::fs::write(&path, b"{\"schema\":1,").unwrap();
        assert!(read_persisted_role(&path).is_err());
    }

    #[test]
    fn a_steady_role_is_rewritten_hourly_and_a_changed_one_at_once() {
        let now = t0();
        assert!(
            role_write_due(false, None, now),
            "first served read of the process"
        );
        assert!(role_write_due(true, Some(now), now), "a change");
        assert!(!role_write_due(
            false,
            Some(now - chrono::Duration::minutes(59)),
            now
        ));
        assert!(role_write_due(
            false,
            Some(now - chrono::Duration::minutes(60)),
            now
        ));
        // A persisted_at in the future (a clock step back) re-anchors at once.
        assert!(role_write_due(
            false,
            Some(now + chrono::Duration::minutes(5)),
            now
        ));
    }

    // -----------------------------------------------------------------------
    // The bearer of this module's device-level calls (plan
    // 2026-11-05-account-hold-me-drain-read-uses-the-dead-default-binding-and-re-reads-a-reasonless-drain)
    // -----------------------------------------------------------------------

    fn tenant(n: u128) -> uuid::Uuid {
        uuid::Uuid::from_u128(n)
    }

    /// The binding set came from the per-tenant slots (no file, the legacy slot
    /// empty or dead): the default's own slot, never the dead legacy one.
    #[test]
    fn the_bearer_is_the_default_tenants_slot_when_the_set_came_from_the_tenant_slots() {
        for legacy in [None, Some((tenant(9), false))] {
            let legacy_fn = move || legacy;
            let scope = heartbeat_bearer_scope_with(&crate::fleet::BindingSources {
                file: &|| None,
                legacy: &legacy_fn,
                slots: &|| Some(vec![tenant(4), tenant(5)]),
                bound: &|| qontinui_runner_lib::pair::CoordBoundTenantsRead::Unknown("unrecorded"),
                active: &|| None,
            });
            assert_eq!(
                scope,
                crate::auth::TenantScope::Owned(tenant(5)),
                "{legacy:?}"
            );
        }
    }

    /// `paired_user.json` or the legacy slot's claim answered: the legacy slot
    /// can answer, so the default binding (`Device`); and with no source at all
    /// the default binding is the only choice left.
    #[test]
    fn the_bearer_is_the_default_binding_for_the_file_the_legacy_claim_and_no_source() {
        let file = crate::fleet::BindingSources {
            file: &|| Some((tenant(1), vec![tenant(1), tenant(2)])),
            legacy: &|| None,
            slots: &|| panic!("the slots are not read when the file answers"),
            bound: &|| panic!("the bound set is not read when the file answers"),
            active: &|| panic!("the active tenant is not read when the file answers"),
        };
        assert_eq!(
            heartbeat_bearer_scope_with(&file),
            crate::auth::TenantScope::Device,
            "PairedUserFile"
        );
        for legacy in [(tenant(3), true), (tenant(3), false)] {
            let legacy_fn = move || Some(legacy);
            let scope = heartbeat_bearer_scope_with(&crate::fleet::BindingSources {
                file: &|| None,
                legacy: &legacy_fn,
                slots: &|| None,
                bound: &|| qontinui_runner_lib::pair::CoordBoundTenantsRead::Unknown("unrecorded"),
                active: &|| None,
            });
            assert_eq!(
                scope,
                crate::auth::TenantScope::Device,
                "LegacySlotClaim {legacy:?}"
            );
        }
        let nothing = crate::fleet::BindingSources {
            file: &|| None,
            legacy: &|| None,
            slots: &|| None,
            bound: &|| qontinui_runner_lib::pair::CoordBoundTenantsRead::Unknown("unrecorded"),
            active: &|| None,
        };
        assert_eq!(
            heartbeat_bearer_scope_with(&nothing),
            crate::auth::TenantScope::Device,
            "no binding set"
        );
    }

    /// The fake coord in the account hold's tests does not check
    /// `Authorization`, so this pins the wiring: the `me/drain` read and the
    /// hold's writes both present [`heartbeat_bearer_scope`], and neither goes
    /// through the defaulting `attach_device_auth`.
    #[test]
    fn the_me_drain_read_and_the_hold_writes_present_the_heartbeat_bearer() {
        let src = include_str!("coord_drain_state.rs");
        let body_of = |sig: &str| -> &str {
            let at = src.find(sig).unwrap_or_else(|| panic!("`{sig}` not found"));
            let rest = src.get(at..).expect("a char boundary");
            let end = rest.find("\n}\n").expect("the fn's closing brace");
            rest.get(..end).expect("a char boundary")
        };
        for sig in [
            "pub(crate) async fn read_me_drain(",
            "pub(crate) async fn post_device_json(",
        ] {
            let body = body_of(sig);
            assert!(
                body.contains("attach_device_auth_for(")
                    && body.contains("heartbeat_bearer_scope()"),
                "`{sig}` must present heartbeat_bearer_scope() through attach_device_auth_for:\n{body}"
            );
            assert!(
                !body.contains("attach_device_auth("),
                "`{sig}` must not take the defaulting attach_device_auth:\n{body}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Whether a drain's reason has been read
    // -----------------------------------------------------------------------

    fn drained(until: Option<DateTime<Utc>>, reason: Option<&str>) -> DrainObservation {
        DrainObservation::Drained {
            until,
            reason: reason.map(str::to_string),
        }
    }

    #[test]
    fn a_drain_folded_only_from_the_heartbeat_has_no_reason_read() {
        let mut tr = DrainTracker::new(t0());
        assert!(!tr.reason_read(), "the boot state");
        let until = Some(t0() + chrono::Duration::hours(2));
        tr.observe(drained(until, None), t0());
        assert!(
            !tr.reason_read(),
            "the register heartbeat carries no reason"
        );
    }

    #[test]
    fn a_me_drain_read_marks_the_reason_read_with_or_without_a_reason() {
        let until = Some(t0() + chrono::Duration::hours(2));
        for reason in [None, Some("operator: disk replacement")] {
            let mut tr = DrainTracker::new(t0());
            tr.observe(drained(until, None), t0());
            tr.observe_read(drained(until, reason), t0());
            assert!(tr.reason_read(), "{reason:?}");
            assert!(matches!(
                tr.state(),
                CoordDrainState::Drained { reason: r, .. } if r.as_deref() == reason
            ));
        }
        // A read that is the first fold of the drain marks it too.
        let mut tr = DrainTracker::new(t0());
        tr.observe_read(drained(None, None), t0());
        assert!(tr.reason_read(), "an open-ended drain");
    }

    #[test]
    fn a_register_heartbeat_of_the_same_drain_keeps_the_mark() {
        let until = Some(t0() + chrono::Duration::hours(2));
        let mut tr = DrainTracker::new(t0());
        tr.observe_read(drained(until, None), t0());
        tr.observe(drained(until, None), t0());
        assert!(tr.reason_read());
    }

    #[test]
    fn a_me_drain_read_that_serves_no_reason_drops_the_one_it_had() {
        // A read is coord's answer now: a reason it stopped serving for the
        // same `until` must not be carried forward and marked read (an own
        // hold's stale prefix would otherwise force a read every tick).
        let until = Some(t0() + chrono::Duration::hours(2));
        let mut tr = DrainTracker::new(t0());
        tr.observe_read(drained(until, Some("operator: disk replacement")), t0());
        tr.observe_read(drained(until, None), t0());
        assert!(tr.reason_read());
        assert!(matches!(
            tr.state(),
            CoordDrainState::Drained { reason: None, .. }
        ));
        // The heartbeat path still carries a read reason forward.
        let mut tr = DrainTracker::new(t0());
        tr.observe_read(drained(until, Some("operator: disk replacement")), t0());
        tr.observe(drained(until, None), t0());
        assert!(matches!(
            tr.state(),
            CoordDrainState::Drained {
                reason: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn a_moved_until_or_a_cleared_drain_forgets_the_mark() {
        let until = Some(t0() + chrono::Duration::hours(2));
        let mut tr = DrainTracker::new(t0());
        tr.observe_read(drained(until, None), t0());
        tr.observe(drained(Some(t0() + chrono::Duration::hours(3)), None), t0());
        assert!(!tr.reason_read(), "the until moved: a different drain");
        // Moving back is still a new drain, so the clear in `replace_state`
        // must have run.
        tr.observe(drained(until, None), t0());
        assert!(
            !tr.reason_read(),
            "moved back to the first until: still unread"
        );

        let mut tr = DrainTracker::new(t0());
        tr.observe_read(drained(until, None), t0());
        tr.observe(DrainObservation::Clear, t0());
        tr.observe(drained(until, None), t0());
        assert!(
            !tr.reason_read(),
            "cleared then re-drained with the SAME until: a new drain, unread"
        );
    }

    #[test]
    fn a_miss_keeps_the_mark_until_the_one_that_turns_the_state_unknown() {
        let until = Some(t0() + chrono::Duration::hours(2));
        let mut tr = DrainTracker::new(t0());
        tr.observe_read(drained(until, None), t0());
        for _ in 1..MISSED_HEARTBEATS_TO_UNKNOWN {
            tr.miss("x", t0());
            assert!(tr.reason_read(), "a miss below the threshold");
        }
        tr.miss("x", t0());
        assert!(matches!(tr.state(), CoordDrainState::Unknown { .. }));
        assert!(!tr.reason_read());
        // The same drain observed again by the heartbeat reads unread again.
        tr.observe(drained(until, None), t0());
        assert!(matches!(tr.state(), CoordDrainState::Drained { .. }));
        assert!(!tr.reason_read(), "the Unknown in between forgot the read");
    }
}
