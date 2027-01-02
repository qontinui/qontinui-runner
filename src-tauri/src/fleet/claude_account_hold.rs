//! While no Claude account on this runner is credential-valid, hold the
//! runner's own agent lane so coord stops placing work here.
//!
//! Plan
//! `2026-11-03-a-runner-with-no-logged-in-claude-account-keeps-an-open-agent-lane-so-coord-burns-spawns-on-it`,
//! Phase 3 (Design B). A runner with no logged-in account still reported an open
//! agent lane, so coord kept placing spawns on it: the emptiest lane in the
//! fleet, and one that refuses every spawn. coord has no capability token for
//! "holds an authenticated Claude account", and adding one would put a second
//! predicate at every coord door. The device drain is already the one lever
//! every door reads, and coord already serves a door a device may use on its
//! OWN drain: `POST /coord/devices/me/hold` and `POST /coord/devices/me/release`
//! (qontinui-coord `crates/coord/src/device_self_hold.rs`). This module calls
//! that door from inside the runner.
//!
//! ## What it writes
//!
//! A hold with `prepare_id` [`PREPARE_ID`], reason [`HOLD_REASON`] and an
//! `until` [`HOLD_FOR`] ahead. coord stores the reason as
//! `restart-hold:<prepare_id>: <reason>`, so "own hold" here means a `me/drain`
//! reason starting [`OWN_REASON_PREFIX`]. That makes boot need no separate
//! path: a runner restarted (or logged in while down) reads its own hold back
//! and applies the same table.
//!
//! The door bounds what a hold can do: it writes only an empty lane or this
//! hold's own record (`409 lane_held_by_other` otherwise), and a release
//! removes only this hold's own record (`not_owner` otherwise). So an operator
//! drain is never overwritten and never cleared by this module.
//!
//! ## The decision table
//!
//! [`decide_hold_action`] is the table, as a pure function; [`account_hold_tick`]
//! gathers its inputs and carries out what it returns.
//!
//! | Case | Action |
//! |---|---|
//! | not the primary (`owns_shared_root_state()` false) | nothing — the drain is device-wide |
//! | not enrolled | nothing — no lever exists |
//! | drain unknown, or the role not served by this read ([`RoleReading::Unknown`]) | nothing — an unread lane is never written |
//! | [`RoleReading::closes_agent_lane`] (`bench` / `ci_node`) | nothing, ready or not — the role already closes the lane; an own hold left there lapses, or is released once the role opens. A role spelling this build does not know closes nothing |
//! | not ready on 2 consecutive ticks, `clear`, no unexpired recorded `until` | hold |
//! | not ready, own hold, under [`RENEW_UNDER`] left | hold again with a new `until` (extends only) |
//! | not ready, own hold, more left | nothing — so a repeat writes nothing |
//! | not ready, drained by any other owner | nothing |
//! | not ready, `clear`, recorded `until` still ahead | nothing, logged once: an operator undrained, respected until that `until` |
//! | ready, own hold | release, on the first ready reading |
//!
//! Then the answers: `released` ends it, and so do `not_owner` and `absent` once
//! the own reason is gone from the device's drain. While it is still served, both
//! mean the hold is in another tenant's drain map: the release is retried under
//! each bound tenant, then the hold is left to its `until`. (The plan's row reads
//! "`not_owner`: done". That row is deviated from on purpose: an operator drain in
//! the tenant asked would otherwise leave a hold in another tenant to its
//! deadline.)
//! An answer of `unreadable`, a 5xx and a transport error retry next
//! tick; a 409 over a drain waits for a state change (the drain reads differently
//! from what the 409 reported, or an account comes back); a 409 that left nothing
//! to wait for (`lane_unreadable`, or a lane that reads clear) retries after
//! [`WRITE_BACKOFF`]; a 401/403 is retried under the other credentials for a
//! release, then (like another refusal) warns once and retries every
//! [`WRITE_BACKOFF`].
//!
//! "Ready" here is [`lane_ready`]: a valid Claude account, or a runner that can
//! run agents without one (another provider, or a launchable ACP agent that is
//! not handed the Claude account). The
//! drain closes the whole lane, scheduled work and ACP continuations included,
//! so holding such a runner would stop work that needs no Claude login. The
//! price is paid on that runner's Claude-only work: gate continuations are still
//! deferred one by one before their claim, but coord's agent spawns and scheduled
//! prompts have no check of their own and fail there, as they did before this
//! module. Only the runner's default provider counts: one on the Claude CLI whose
//! workflows name another provider per step is still held.
//!
//! One not-ready reading never holds, because a hold pauses every autonomous
//! spawn and arms the wind-down of idle looping agents, and a single bad read
//! of a credentials file must not do that.
//!
//! ## A timer caller of coord's door
//!
//! `device_self_hold.rs` (the module doc's "How the runner recognises its own
//! hold") said, before this plan, that the runner re-holds "on an operator action of its own … and when
//! it boots again …, never on a timer". This module is a bounded timer caller,
//! and that is the doc's concern answered rather than ignored: it re-holds only
//! while no account is valid, never after an operator undrain until the
//! recorded `until` passes, and a renewal is about one write per 18 h. The coord
//! half of this plan amends that doc to name this caller.
//!
//! ## What a tick costs the accounts
//!
//! The account part of it is the spawn's own, `spawn_account_ready`. The check
//! beneath it may START a background token refresh for a login near or past
//! expiry, on a thread of its own, deduplicated per config dir and backed off
//! after a failure; it never waits for one. This loop asks every heartbeat
//! interval, so it is usually this loop that queues the refresh.
//!
//! An expired login whose refresh token has not been rejected reads READY at
//! once: the check trusts that a refresh can bring it back. It reads not ready
//! only after the token endpoint has rejected the grant (or when there is no
//! refresh token), so a revoked login is held after that rejection, not at its
//! expiry.
//!
//! ## Only the primary
//!
//! A temp or named runner shares the device with the primary, and the drain is
//! device-wide: a secondary with no login holding the lane would close the
//! primary's lane too. So only the runner that owns the shared root state acts
//! ([`crate::instance::owns_shared_root_state`]).

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::coord_drain_state::{CoordDrainState, DrainObservation, RoleReading, ServedRole};

/// The hold's `prepare_id`: what coord keys the owner label, the stored reason
/// and the release on.
pub(crate) const PREPARE_ID: &str = "no-claude-account";

/// The caller reason sent with the hold.
pub(crate) const HOLD_REASON: &str = "no authenticated Claude account on this runner — run /login";

/// The prefix of the stored reason that marks the hold as this module's own:
/// coord writes `restart-hold:<prepare_id>: <reason>`.
pub(crate) const OWN_REASON_PREFIX: &str = "restart-hold:no-claude-account:";

/// How far ahead each hold's `until` is set. A dead runner, or a build rolled
/// back to one without this module, lapses within this.
pub(crate) const HOLD_FOR: chrono::Duration = chrono::Duration::hours(24);

/// An own hold with less than this left is renewed; with more, nothing is
/// written. 24 h minus 6 h is about one write per 18 h per held device.
pub(crate) const RENEW_UNDER: chrono::Duration = chrono::Duration::hours(6);

/// Consecutive not-ready readings before the first hold.
pub(crate) const NOT_READY_TICKS_TO_HOLD: u32 = 2;

/// After a 401/403 (or another refusal) the next write waits this long.
pub(crate) const WRITE_BACKOFF: chrono::Duration = chrono::Duration::minutes(10);

/// How long the loop waits for the boot drain read before its first tick.
const BOOT_READ_WAIT: Duration = Duration::from_secs(15);

/// The 409 code for a drain coord could not read.
const LANE_UNREADABLE: &str = "lane_unreadable";

/// An account read still running after this long is warned about.
const HUNG_READ_WARN_AFTER: Duration = Duration::from_secs(5 * 60);

/// ...and again each time this much more passes.
const HUNG_READ_WARN_EVERY: Duration = Duration::from_secs(60 * 60);

const HOLD_PATH: &str = "/coord/devices/me/hold";
const RELEASE_PATH: &str = "/coord/devices/me/release";

/// Whether a `me/drain` reason is this module's own hold.
pub(crate) fn is_own_reason(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| r.starts_with(OWN_REASON_PREFIX))
}

// ---------------------------------------------------------------------------
// Inputs and memory
// ---------------------------------------------------------------------------

/// The agent lane as one `me/drain` read showed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaneView {
    Clear,
    Drained {
        until: Option<DateTime<Utc>>,
        reason: Option<String>,
    },
}

impl LaneView {
    /// The own hold's `until`, when the lane is held by this module.
    fn own_until(&self) -> Option<Option<DateTime<Utc>>> {
        match self {
            LaneView::Drained { until, reason } if is_own_reason(reason.as_deref()) => Some(*until),
            _ => None,
        }
    }
}

/// What the tick knows about coord's drain for this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DrainView {
    /// This runner is not a coord device.
    NotEnrolled,
    /// The drain could not be read (or read `unreadable`).
    Unknown,
    /// A `me/drain` read, with what THAT read said about the dispatch role.
    Read { lane: LaneView, role: RoleReading },
}

/// Everything [`decide_hold_action`] reads besides [`HoldMemory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HoldInputs {
    pub owns_shared_root_state: bool,
    /// `Some(ready)` when the account predicate was read this tick; `None` when
    /// it was not (or its read did not finish), which is no evidence either way.
    pub ready: Option<bool>,
    pub drain: DrainView,
    pub now: DateTime<Utc>,
}

/// The hold this process last wrote and coord accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordedHold {
    pub until: DateTime<Utc>,
    /// The tenant whose drain map holds it — the one to release under.
    pub tenant_id: Option<Uuid>,
}

/// What the loop remembers between ticks. Process memory only: it resets at
/// boot, which coord's door doc allows (a hold is a record, not an intent).
///
/// Three accepted limits follow from that. An operator undrain made while the
/// runner is DOWN is invisible to the next process: it reads a clear lane and
/// holds again once two ticks read no account. And an operator drain that
/// REPLACED the own hold and then expired before the own `until` reads as an
/// undrain of the own hold, so the lane stays open until that `until`.
///
/// The third is the credential check's memory, not this one: which refresh
/// tokens the token endpoint rejected is also forgotten at boot. A runner
/// restarted with a revoked grant therefore reads ready on its first tick and
/// releases the hold the previous run left, then holds again once the refresh
/// that tick started has been rejected and two ticks read not ready. The table
/// releases on the first ready reading, so the lane is open for that window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HoldMemory {
    /// Consecutive not-ready readings.
    pub not_ready_streak: u32,
    /// The own hold this process knows to be on the lane: one coord accepted
    /// from it, or one it read back from the lane (the previous run's, or one
    /// whose 200 was lost). A `clear` lane before its `until` is an operator
    /// undrain. Dropped when the `until` passes or this module released it.
    pub recorded: Option<RecordedHold>,
    /// A read already showed the lane without `recorded`, so a ready tick has
    /// nothing left to look for and skips its read.
    pub recorded_off_lane: bool,
    /// A release was sent and its end is not known yet. Set BEFORE the POST: the
    /// tick can be cut off by its timeout with the release already applied. A
    /// lane then read without the own hold was cleared by this module, not by an
    /// operator.
    pub release_sent: bool,
    /// A hold was answered 409 while the drain read this; no hold until a read
    /// says something else or an account comes back. Never `Clear`, which is the
    /// state the hold wants: a 409 beside a clear lane backs off instead.
    pub conflict_on: Option<DrainObservation>,
    /// No write before this (after a 401/403, another refusal, or a 409 with no
    /// drain to wait on).
    pub backoff_until: Option<DateTime<Utc>>,
    /// Whether the refusal that set the backoff was already warned about.
    pub refusal_warned: bool,
    /// An own hold whose release found nothing under any bound tenant: left to
    /// this `until` rather than retried every tick.
    pub release_left_to: Option<Option<DateTime<Utc>>>,
    /// The recorded `until` an operator undrain was last logged for.
    pub undrain_logged_for: Option<DateTime<Utc>>,
}

impl HoldMemory {
    /// Count one account reading into the debounce. An account coming back is
    /// the state change a 409 waits for, and it ends a refused hold's backoff,
    /// which must not delay the release. The backoff of a refused RELEASE stays:
    /// it was set on a tick that already read ready.
    pub(crate) fn observe_readiness(&mut self, ready: bool) {
        if ready {
            if self.not_ready_streak > 0 {
                self.backoff_until = None;
            }
            self.not_ready_streak = 0;
            self.conflict_on = None;
        } else {
            self.not_ready_streak = self.not_ready_streak.saturating_add(1);
        }
    }

    /// Record an own hold the lane shows, so a hold this process did not see
    /// accepted — one left by the previous run, or one whose 200 was lost to a
    /// transport error or the tick timeout — still marks a later `Clear` as an
    /// operator undrain rather than as a lane to hold again.
    pub(crate) fn record_own(&mut self, lane: &LaneView) {
        if let Some(Some(until)) = lane.own_until() {
            self.recorded = Some(match self.recorded {
                Some(rec) => RecordedHold {
                    until: rec.until.max(until),
                    tenant_id: rec.tenant_id,
                },
                None => RecordedHold {
                    until,
                    tenant_id: None,
                },
            });
            self.recorded_off_lane = false;
        }
    }

    /// Fold one `me/drain` read made by this tick: `obs` as coord answered it,
    /// `lane` as the table sees it.
    pub(crate) fn note_read(&mut self, obs: &DrainObservation, lane: &LaneView) {
        if self.conflict_on.as_ref().is_some_and(|c| c != obs) {
            self.conflict_on = None;
        }
        self.record_own(lane);
        if lane.own_until().is_none() {
            if self.release_sent {
                // The release landed although its answer was lost.
                self.recorded = None;
            }
            self.recorded_off_lane = self.recorded.is_some();
        }
        // Either way the read has settled what the last release did.
        self.release_sent = false;
        if self.release_left_to.is_some() && lane.own_until() != self.release_left_to {
            self.release_left_to = None;
        }
    }

    fn backing_off(&self, now: DateTime<Utc>) -> bool {
        self.backoff_until.is_some_and(|b| now < b)
    }
}

// ---------------------------------------------------------------------------
// The decision
// ---------------------------------------------------------------------------

/// Why a tick wrote nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Idle {
    /// A temp or named runner: the drain is device-wide and the primary's.
    Secondary,
    NotEnrolled,
    DrainUnknown,
    /// The account predicate was not read this tick.
    ReadinessUnread,
    /// The read served no `dispatch_role`: coord's role read failed.
    RoleUnread,
    /// `bench` / `ci_node`.
    RoleClosesLane,
    /// An account is valid and there is no own hold to release.
    Ready,
    /// Not ready, but fewer than [`NOT_READY_TICKS_TO_HOLD`] readings in a row.
    Debouncing,
    /// Own hold with more than [`RENEW_UNDER`] left.
    HeldWithMargin,
    DrainedByOther,
    /// The lane reads clear while the hold this process recorded is unexpired:
    /// an operator undrained. Respected until that `until`.
    OperatorUndrained {
        until: DateTime<Utc>,
    },
    /// A 409 answered the last hold and nothing has changed since.
    WaitingOnConflict,
    /// Inside [`WRITE_BACKOFF`] after a refusal, or a 409 with no drain to wait on.
    WriteBackoff,
    /// The release found nothing under any bound tenant; the hold lapses at its
    /// `until`.
    ReleaseLeftToDeadline,
}

/// What one tick does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HoldAction {
    Nothing(Idle),
    /// A fresh hold.
    Hold {
        until: DateTime<Utc>,
    },
    /// Extend the own hold's deadline.
    Renew {
        until: DateTime<Utc>,
    },
    /// Release the own hold, first under `tenant` when one was recorded.
    Release {
        tenant: Option<Uuid>,
    },
}

/// A deadline [`HOLD_FOR`] from `now`, whole seconds (coord's repeat tolerance
/// compares seconds, and a stable value keeps the wire readable).
pub(crate) fn hold_deadline(now: DateTime<Utc>) -> DateTime<Utc> {
    let at = now + HOLD_FOR;
    DateTime::from_timestamp(at.timestamp(), 0).unwrap_or(at)
}

/// PURE: Design B's table. See the module doc.
pub(crate) fn decide_hold_action(mem: &HoldMemory, inp: &HoldInputs) -> HoldAction {
    use HoldAction::Nothing;
    if !inp.owns_shared_root_state {
        return Nothing(Idle::Secondary);
    }
    let (lane, role) = match &inp.drain {
        DrainView::NotEnrolled => return Nothing(Idle::NotEnrolled),
        DrainView::Unknown => return Nothing(Idle::DrainUnknown),
        DrainView::Read { lane, role } => (lane, *role),
    };
    if role == RoleReading::Unknown {
        return Nothing(Idle::RoleUnread);
    }
    if role.closes_agent_lane() {
        return Nothing(Idle::RoleClosesLane);
    }
    let Some(ready) = inp.ready else {
        return Nothing(Idle::ReadinessUnread);
    };
    let own_until = lane.own_until();

    if ready {
        let Some(until) = own_until else {
            return Nothing(Idle::Ready);
        };
        if mem.release_left_to == Some(until) {
            return Nothing(Idle::ReleaseLeftToDeadline);
        }
        if mem.backing_off(inp.now) {
            return Nothing(Idle::WriteBackoff);
        }
        return HoldAction::Release {
            tenant: mem.recorded.and_then(|r| r.tenant_id),
        };
    }

    if mem.conflict_on.is_some() {
        return Nothing(Idle::WaitingOnConflict);
    }

    match lane {
        LaneView::Drained { until, .. } if own_until.is_some() => {
            let Some(until) = until else {
                // coord always serves a held lane's deadline; one with none
                // cannot be running short.
                return Nothing(Idle::HeldWithMargin);
            };
            if *until - inp.now >= RENEW_UNDER {
                return Nothing(Idle::HeldWithMargin);
            }
            if mem.backing_off(inp.now) {
                return Nothing(Idle::WriteBackoff);
            }
            HoldAction::Renew {
                until: hold_deadline(inp.now),
            }
        }
        LaneView::Drained { .. } => Nothing(Idle::DrainedByOther),
        LaneView::Clear => {
            if let Some(rec) = mem.recorded {
                if rec.until > inp.now {
                    return Nothing(Idle::OperatorUndrained { until: rec.until });
                }
            }
            if mem.not_ready_streak < NOT_READY_TICKS_TO_HOLD {
                return Nothing(Idle::Debouncing);
            }
            if mem.backing_off(inp.now) {
                return Nothing(Idle::WriteBackoff);
            }
            HoldAction::Hold {
                until: hold_deadline(inp.now),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wire answers
// ---------------------------------------------------------------------------

/// The device's merged drain as a hold or release answer serves it, with the
/// dispatch role beside it. `None` when the answer carried none.
pub(crate) type ReadBack = Option<(DrainObservation, ServedRole)>;

fn read_back_of(value: Option<&serde_json::Value>) -> ReadBack {
    value
        .filter(|v| !v.is_null())
        .map(crate::coord_drain_state::parse_drain_object)
}

/// Whether a read-back says what the lane holds (`unreadable` does not).
fn is_readable(obs: &DrainObservation) -> bool {
    matches!(
        obs,
        DrainObservation::Clear | DrainObservation::Drained { .. }
    )
}

/// coord's answer to `POST /coord/devices/me/hold`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HoldReply {
    /// 200: the record that now holds the lane.
    Held {
        tenant_id: Option<Uuid>,
        until: DateTime<Utc>,
        /// `false` when the lane already held exactly this record.
        changed: bool,
    },
    /// 409 (`lane_held_by_other`, `lane_unreadable`, `hold_expired`).
    Conflict { code: String, read_back: ReadBack },
    /// 401 / 403: the credential is not accepted for this door.
    Forbidden { status: u16 },
    /// Another 4xx (a 400 or 422 means this build sent something coord refuses).
    Rejected { status: u16, detail: String },
    /// 5xx.
    ServerError { status: u16 },
    /// A 2xx this build cannot read.
    Unparseable { status: u16, detail: String },
}

#[derive(Deserialize)]
struct HoldWire {
    #[serde(default)]
    tenant_id: Option<Uuid>,
    until: DateTime<Utc>,
    #[serde(default = "default_true")]
    changed: bool,
}

fn default_true() -> bool {
    true
}

fn excerpt(body: &str) -> String {
    body.chars().take(200).collect()
}

/// PURE: a `me/hold` 409 body.
fn parse_conflict(body: &str) -> HoldReply {
    let json: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let field = |key: &str| json.as_ref().and_then(|v| v.get(key));
    HoldReply::Conflict {
        code: field("error")
            .and_then(|e| e.as_str())
            .unwrap_or("unknown")
            .to_string(),
        read_back: read_back_of(field("read_back")),
    }
}

fn describe_read_back(read_back: &ReadBack) -> String {
    match read_back {
        Some((DrainObservation::Clear, _)) => "clear".to_string(),
        Some((DrainObservation::Drained { until, reason }, _)) => format!(
            "drained until {} ({})",
            until.map_or_else(|| "?".to_string(), |u| u.to_string()),
            reason.as_deref().unwrap_or("no reason")
        ),
        Some((other, _)) => format!("{other:?}"),
        None => "not served".to_string(),
    }
}

impl HoldReply {
    /// One line for the log, naming every field.
    pub(crate) fn describe(&self) -> String {
        match self {
            HoldReply::Held {
                tenant_id,
                until,
                changed,
            } => format!(
                "200 held until {until} in tenant {} ({})",
                tenant_id.map_or_else(|| "?".to_string(), |t| t.to_string()),
                if *changed {
                    "written"
                } else {
                    "a repeat, nothing written"
                }
            ),
            HoldReply::Conflict { code, read_back } => {
                format!("409 {code}, device now {}", describe_read_back(read_back))
            }
            HoldReply::Forbidden { status } => format!("{status} refused the credential"),
            HoldReply::Rejected { status, detail } => format!("{status} rejected: {detail}"),
            HoldReply::ServerError { status } => format!("{status} server error"),
            HoldReply::Unparseable { status, detail } => format!("{status} unreadable: {detail}"),
        }
    }
}

/// PURE: a `me/hold` status and body.
pub(crate) fn parse_hold_reply(status: u16, body: &str) -> HoldReply {
    match status {
        200..=299 => match serde_json::from_str::<HoldWire>(body) {
            Ok(w) => HoldReply::Held {
                tenant_id: w.tenant_id,
                until: w.until,
                changed: w.changed,
            },
            Err(e) => HoldReply::Unparseable {
                status,
                detail: format!("{e}: {}", excerpt(body)),
            },
        },
        409 => parse_conflict(body),
        401 | 403 => HoldReply::Forbidden { status },
        500..=599 => HoldReply::ServerError { status },
        _ => HoldReply::Rejected {
            status,
            detail: excerpt(body),
        },
    }
}

/// The agent-lane outcome of a release, as coord gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseOutcome {
    Released,
    NotOwner,
    Absent,
    Unreadable,
    /// An outcome this build does not know.
    Other(String),
}

/// coord's answer to `POST /coord/devices/me/release`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseReply {
    /// 200.
    Answered {
        outcome: ReleaseOutcome,
        tenant_id: Option<Uuid>,
        /// The device's merged drain after the call, when served.
        read_back: ReadBack,
    },
    Forbidden {
        status: u16,
    },
    Rejected {
        status: u16,
        detail: String,
    },
    ServerError {
        status: u16,
    },
    Unparseable {
        status: u16,
        detail: String,
    },
}

#[derive(Deserialize)]
struct ReleaseWire {
    outcome: String,
    #[serde(default)]
    tenant_id: Option<Uuid>,
    #[serde(default)]
    read_back: Option<serde_json::Value>,
}

impl ReleaseReply {
    /// One line for the log, naming every field.
    pub(crate) fn describe(&self) -> String {
        match self {
            ReleaseReply::Answered {
                outcome,
                tenant_id,
                read_back,
            } => format!(
                "200 {outcome:?} in tenant {}, device now {}",
                tenant_id.map_or_else(|| "?".to_string(), |t| t.to_string()),
                describe_read_back(read_back)
            ),
            ReleaseReply::Forbidden { status } => format!("{status} refused the credential"),
            ReleaseReply::Rejected { status, detail } => format!("{status} rejected: {detail}"),
            ReleaseReply::ServerError { status } => format!("{status} server error"),
            ReleaseReply::Unparseable { status, detail } => {
                format!("{status} unreadable: {detail}")
            }
        }
    }
}

/// PURE: a `me/release` status and body.
pub(crate) fn parse_release_reply(status: u16, body: &str) -> ReleaseReply {
    match status {
        200..=299 => match serde_json::from_str::<ReleaseWire>(body) {
            Ok(w) => ReleaseReply::Answered {
                outcome: match w.outcome.as_str() {
                    "released" => ReleaseOutcome::Released,
                    "not_owner" => ReleaseOutcome::NotOwner,
                    "absent" => ReleaseOutcome::Absent,
                    "unreadable" => ReleaseOutcome::Unreadable,
                    other => ReleaseOutcome::Other(other.to_string()),
                },
                tenant_id: w.tenant_id,
                read_back: read_back_of(w.read_back.as_ref()),
            },
            Err(e) => ReleaseReply::Unparseable {
                status,
                detail: format!("{e}: {}", excerpt(body)),
            },
        },
        401 | 403 => ReleaseReply::Forbidden { status },
        500..=599 => ReleaseReply::ServerError { status },
        _ => ReleaseReply::Rejected {
            status,
            detail: excerpt(body),
        },
    }
}

/// What follows one release answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseNext {
    /// `released`; `not_owner` (an operator drain written over the hold survives)
    /// or `absent`, with the own reason gone from the read-back.
    Done,
    /// `not_owner` or `absent` while the device's read-back still shows the own
    /// reason: the hold lives in another tenant's drain map.
    RetryUnderOtherTenants,
    /// `unreadable`, an unknown outcome, a 5xx or an unreadable answer; or an
    /// `absent` with no readable drain beside it, which says nothing about
    /// whether the own hold is gone.
    RetryNextTick,
    /// 401 / 403 or another refusal.
    Backoff,
}

/// PURE: the release-outcome rows of the table.
pub(crate) fn after_release(reply: &ReleaseReply) -> ReleaseNext {
    match reply {
        ReleaseReply::Answered {
            outcome, read_back, ..
        } => match outcome {
            ReleaseOutcome::Released => ReleaseNext::Done,
            ReleaseOutcome::NotOwner | ReleaseOutcome::Absent => match read_back {
                Some((DrainObservation::Drained { reason, .. }, _))
                    if is_own_reason(reason.as_deref()) =>
                {
                    ReleaseNext::RetryUnderOtherTenants
                }
                Some((obs, _)) if is_readable(obs) => ReleaseNext::Done,
                // coord did find another owner's record, so with no drain beside
                // it that still ends the release; `absent` alone proves nothing.
                _ if *outcome == ReleaseOutcome::NotOwner => ReleaseNext::Done,
                _ => ReleaseNext::RetryNextTick,
            },
            ReleaseOutcome::Unreadable | ReleaseOutcome::Other(_) => ReleaseNext::RetryNextTick,
        },
        ReleaseReply::Forbidden { .. } | ReleaseReply::Rejected { .. } => ReleaseNext::Backoff,
        ReleaseReply::ServerError { .. } | ReleaseReply::Unparseable { .. } => {
            ReleaseNext::RetryNextTick
        }
    }
}

/// What applying a hold answer to the memory means for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldEffect {
    Held,
    /// A 409 over a drain: wait until the drain reads differently.
    Conflict,
    /// A 409 with no drain to wait on: retry after [`WRITE_BACKOFF`].
    ConflictBackoff,
    /// A refusal; `warn` is true the first time since the last success.
    Refused {
        warn: bool,
    },
    RetryNextTick,
}

impl HoldMemory {
    /// Fold a hold answer. `obs` is the drain read the write was decided against.
    pub(crate) fn apply_hold_reply(
        &mut self,
        reply: &HoldReply,
        obs: &DrainObservation,
        now: DateTime<Utc>,
    ) -> HoldEffect {
        match reply {
            HoldReply::Held {
                tenant_id, until, ..
            } => {
                self.recorded = Some(RecordedHold {
                    until: *until,
                    tenant_id: *tenant_id,
                });
                self.recorded_off_lane = false;
                self.release_sent = false;
                self.conflict_on = None;
                self.backoff_until = None;
                self.refusal_warned = false;
                self.release_left_to = None;
                HoldEffect::Held
            }
            HoldReply::Conflict { code, read_back } => {
                // What coord saw when it answered, else what this tick read. The
                // raw observation, not the lane: a drain past its `until` by this
                // clock but not coord's still reads `drained` until coord drops it.
                let seen = read_back.as_ref().map_or(obs, |(o, _)| o);
                // A clear lane, or one coord could not read, may go on reading as
                // it does now while the next hold would be accepted: waiting for
                // it to change would never hold again.
                if code == LANE_UNREADABLE || *seen == DrainObservation::Clear {
                    self.backoff_until = Some(now + WRITE_BACKOFF);
                    return HoldEffect::ConflictBackoff;
                }
                self.conflict_on = Some(seen.clone());
                HoldEffect::Conflict
            }
            HoldReply::Forbidden { .. } | HoldReply::Rejected { .. } => self.refused(now),
            HoldReply::ServerError { .. } | HoldReply::Unparseable { .. } => {
                HoldEffect::RetryNextTick
            }
        }
    }

    fn refused(&mut self, now: DateTime<Utc>) -> HoldEffect {
        self.backoff_until = Some(now + WRITE_BACKOFF);
        let warn = !self.refusal_warned;
        self.refusal_warned = true;
        HoldEffect::Refused { warn }
    }

    /// The hold is gone (or no longer this process's to release).
    fn released(&mut self) {
        self.recorded = None;
        self.recorded_off_lane = false;
        self.release_sent = false;
        self.release_left_to = None;
        self.backoff_until = None;
        self.refusal_warned = false;
    }
}

// ---------------------------------------------------------------------------
// The tick
// ---------------------------------------------------------------------------

/// The tick's reads of this process, injectable so a test can drive the real
/// tick against a fake coord. [`HoldEnv::production`] is the real set.
pub(crate) struct HoldEnv {
    pub owns_shared_root_state: fn() -> bool,
    /// Whether the lane has an agent it can run ([`lane_ready`]). Run on the
    /// blocking pool.
    pub account_ready: fn() -> bool,
    /// Every tenant this device is bound to, for the release sweep.
    pub bound_tenants: fn() -> Vec<Uuid>,
}

/// Whether this runner's lane has an agent it can run: one that needs no Claude
/// account, or a credential-valid account for the spawn. Blocking.
pub(crate) fn lane_ready() -> bool {
    runs_agents_without_claude_account(&crate::settings::get_ai_settings(), |program| {
        crate::acp_session::resolve_program(program).is_some()
    }) || crate::ai_provider::spawn_account_ready()
}

/// PURE over the settings and the probe: whether autonomous work can run here
/// with no Claude login. True for a provider the agentic loop drives without one,
/// and for an ACP agent this runner advertises to coord (the same test, so an
/// entry that cannot be launched does not count). An ACP entry with an
/// `env_account_var` is handed the picked Claude account, so it is assumed to need
/// a login too.
fn runs_agents_without_claude_account(
    settings: &crate::settings::AiSettings,
    launchable: impl Fn(&str) -> bool,
) -> bool {
    use crate::settings::AiProvider;
    let provider_runs = match settings.provider {
        // Ollama is not wired into the agentic loop (`ai_provider::routing`), so
        // such a runner has nothing to run but Claude.
        AiProvider::ClaudeCli | AiProvider::Ollama => false,
        AiProvider::ClaudeApi
        | AiProvider::GeminiCli
        | AiProvider::GeminiApi
        | AiProvider::PiCli
        | AiProvider::OpenAiCompatible => true,
    };
    if provider_runs {
        return true;
    }
    let without_account = settings
        .acp_agents
        .iter()
        .filter(|(_, agent)| {
            // Blank reads as unset, as the ACP launcher reads it.
            let var = agent.env_account_var.as_deref().unwrap_or_default();
            var.trim().is_empty()
        })
        .map(|(id, agent)| (id.clone(), agent.clone()))
        .collect();
    !super::acp_agent_capabilities(&without_account, launchable).is_empty()
}

impl HoldEnv {
    pub(crate) fn production() -> Self {
        Self {
            owns_shared_root_state: crate::instance::owns_shared_root_state,
            account_ready: lane_ready,
            bound_tenants: || {
                super::resolve_heartbeat_binding_set()
                    .map(|b| b.tenant_ids)
                    .unwrap_or_default()
            },
        }
    }
}

/// The account predicate's read on the blocking pool. Kept across ticks: a read
/// that hangs outlives the tick that started it (the tick is cut off, its blocking
/// thread is not), and starting another every tick would take one more thread of
/// the pool the heartbeat's own probes run on each time.
#[derive(Debug, Default)]
pub(crate) struct AccountRead {
    in_flight: Option<InFlightRead>,
}

#[derive(Debug)]
struct InFlightRead {
    handle: tokio::task::JoinHandle<bool>,
    started: std::time::Instant,
    /// How long it had run when it was last warned about.
    warned_at: Option<Duration>,
}

/// PURE: whether a read that has run for `running_for`, last warned about at
/// `warned_at`, is due a warning.
fn hung_read_warning_due(running_for: Duration, warned_at: Option<Duration>) -> bool {
    match warned_at {
        None => running_for >= HUNG_READ_WARN_AFTER,
        Some(at) => running_for.saturating_sub(at) >= HUNG_READ_WARN_EVERY,
    }
}

impl AccountRead {
    /// Read the predicate. `None` is no evidence about the accounts: the read
    /// panicked, or an earlier one has not finished, in which case no new one is
    /// started. An earlier read that has finished since is dropped rather than
    /// used, because its answer may be from long before it returned.
    async fn ready(&mut self, account_ready: fn() -> bool) -> Option<bool> {
        if let Some(read) = self.in_flight.as_mut().filter(|r| !r.handle.is_finished()) {
            let running_for = read.started.elapsed();
            if hung_read_warning_due(running_for, read.warned_at) {
                read.warned_at = Some(running_for);
                warn!(
                    "fleet::claude_account_hold: the account check has not returned for {}s; until \
                     it does, this runner neither holds nor releases its agent lane",
                    running_for.as_secs()
                );
            }
            return None;
        }
        // Stored before the await, so a tick cut off here leaves the handle behind.
        let current = self.in_flight.insert(InFlightRead {
            handle: qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(account_ready),
            started: std::time::Instant::now(),
            warned_at: None,
        });
        let read = (&mut current.handle).await;
        self.in_flight = None;
        match read {
            Ok(ready) => Some(ready),
            Err(e) => {
                warn!("fleet::claude_account_hold: account read did not finish ({e}); skipping this tick");
                None
            }
        }
    }
}

/// A `me/drain` read as the table sees it: an expired drain is clear, and an
/// `unreadable` or unparseable one is unknown.
fn lane_of(obs: &DrainObservation, now: DateTime<Utc>) -> Option<LaneView> {
    match obs {
        DrainObservation::Clear => Some(LaneView::Clear),
        DrainObservation::Drained { until, .. } if until.is_some_and(|u| u <= now) => {
            Some(LaneView::Clear)
        }
        DrainObservation::Drained { until, reason } => Some(LaneView::Drained {
            until: *until,
            reason: reason.clone(),
        }),
        DrainObservation::Unreadable
        | DrainObservation::Absent { .. }
        | DrainObservation::NotEnrolled { .. } => None,
    }
}

/// Re-read `me/drain` after a write and fold it into the cached drain state, so
/// the spawn gate and the banner follow the write at once.
async fn refold(base: &str) {
    match crate::coord_drain_state::read_me_drain(base).await {
        Ok((obs, role)) => crate::coord_drain_state::observe_me_drain(obs, role),
        Err(e) => debug!("fleet::claude_account_hold: me/drain re-read failed ({e}); the heartbeat will catch up"),
    }
}

/// Fold the drain a hold or release answer served. An `unreadable` one is left
/// out: it would turn the cached drain unknown, and this module writes nothing
/// under an unknown drain, so the retry the table asks for next tick would wait
/// on the heartbeat instead.
fn fold_read_back(read_back: &ReadBack) {
    if let Some((obs, role)) = read_back {
        if is_readable(obs) {
            crate::coord_drain_state::observe_me_drain(obs.clone(), *role);
        }
    }
}

fn hold_body(until: DateTime<Utc>) -> serde_json::Value {
    serde_json::json!({
        "reason": HOLD_REASON,
        "until": until,
        "prepare_id": PREPARE_ID,
    })
}

fn release_body() -> serde_json::Value {
    serde_json::json!({ "prepare_id": PREPARE_ID })
}

/// One tick: read the account predicate and the drain, decide, act. Returns
/// what was decided.
///
/// The account predicate runs on every tick of the primary whose drain is known,
/// and may start (never wait for) a background token refresh; see the module doc.
///
/// This is what [`spawn_claude_account_hold`] runs on every interval.
pub(crate) async fn account_hold_tick(
    mem: &mut HoldMemory,
    account: &mut AccountRead,
    env: &HoldEnv,
) -> HoldAction {
    let now = Utc::now();
    let mut inputs = HoldInputs {
        owns_shared_root_state: (env.owns_shared_root_state)(),
        ready: None,
        drain: DrainView::Unknown,
        now,
    };
    if !inputs.owns_shared_root_state {
        return decide_hold_action(mem, &inputs);
    }
    let (cached, reason_read) = crate::coord_drain_state::current_with_reason_read();
    match &cached {
        CoordDrainState::NotEnrolled { .. } => {
            inputs.drain = DrainView::NotEnrolled;
            return decide_hold_action(mem, &inputs);
        }
        CoordDrainState::Unknown { .. } => return decide_hold_action(mem, &inputs),
        CoordDrainState::Clear | CoordDrainState::Drained { .. } => {}
    }

    if mem.recorded.is_some_and(|r| r.until <= now) {
        mem.recorded = None;
    }
    // The heartbeat's cached drain may already show the own hold (a hold whose
    // 200 was lost, read back by the heartbeat before this tick): record it too,
    // so an undrain that follows is not taken for a lane to hold. This relies on
    // a release folding its `read_back` into the cache (`write_release`), so a
    // released hold is not still cached here; a release with no `read_back`
    // re-reads the drain for the same reason.
    if let CoordDrainState::Drained { until, reason } = &cached {
        if is_own_reason(reason.as_deref()) {
            mem.record_own(&LaneView::Drained {
                until: *until,
                reason: reason.clone(),
            });
        }
    }
    inputs.ready = account.ready(env.account_ready).await;
    let Some(ready) = inputs.ready else {
        return HoldAction::Nothing(Idle::ReadinessUnread);
    };
    mem.observe_readiness(ready);
    // Ready, and neither the cached drain nor a record this process still has to
    // look for says there is an own hold: there is nothing to release, so the
    // table can only say "nothing" — skip the read.
    //
    // A cached drain whose reason was never read (the boot read and the
    // heartbeat's one refresh both failed) may be the own hold, and so may a
    // recorded hold not yet seen off the lane: read in both cases rather than
    // leave the hold to its 24 h deadline. A reason READ as absent does not force
    // a read. The own hold always carries `OWN_REASON_PREFIX`, so that read has
    // proved the drain is not the own hold, and a reason-less operator drain
    // costs one read for its life, not one per tick.
    let cached_maybe_own = matches!(
        &cached,
        CoordDrainState::Drained { reason, .. }
            if (reason.is_none() && !reason_read) || is_own_reason(reason.as_deref())
    );
    let recorded_maybe_on_lane = mem.recorded.is_some() && !mem.recorded_off_lane;
    if ready && !cached_maybe_own && !recorded_maybe_on_lane {
        return HoldAction::Nothing(Idle::Ready);
    }

    let Some(base) = crate::coord_drain_state::enrolled_coord_base() else {
        return decide_hold_action(mem, &inputs);
    };
    let (obs, role) = match crate::coord_drain_state::read_me_drain(&base).await {
        Ok(read) => read,
        Err(e) => {
            debug!("fleet::claude_account_hold: me/drain read failed ({e}); nothing this tick");
            return decide_hold_action(mem, &inputs);
        }
    };
    crate::coord_drain_state::observe_me_drain(obs.clone(), role);
    if let Some(lane) = lane_of(&obs, now) {
        mem.note_read(&obs, &lane);
        inputs.drain = DrainView::Read {
            lane,
            // What THIS read served. A read that omitted the role is an unread
            // lane even while a role is cached.
            role: match role {
                ServedRole::NotServed => RoleReading::Unknown,
                ServedRole::Served(r) => RoleReading::Known(r),
            },
        };
    }

    let action = decide_hold_action(mem, &inputs);
    match (&action, &inputs.drain) {
        (HoldAction::Hold { until }, _) => {
            write_hold(mem, &base, *until, &obs, false, now).await;
        }
        (HoldAction::Renew { until }, _) => {
            write_hold(mem, &base, *until, &obs, true, now).await;
        }
        (HoldAction::Release { tenant }, DrainView::Read { lane, .. }) => {
            write_release(mem, env, &base, *tenant, lane, now).await;
        }
        (HoldAction::Nothing(Idle::OperatorUndrained { until }), _)
            if mem.undrain_logged_for != Some(*until) =>
        {
            mem.undrain_logged_for = Some(*until);
            info!(
                "fleet::claude_account_hold: the agent lane reads clear while this runner's \
                 no-account hold runs to {until}: an operator undrained it. Not re-holding \
                 before then; the pre-claim check still defers continuations meanwhile."
            );
        }
        _ => {}
    }
    action
}

async fn write_hold(
    mem: &mut HoldMemory,
    base: &str,
    until: DateTime<Utc>,
    obs: &DrainObservation,
    renew: bool,
    now: DateTime<Utc>,
) {
    let verb = if renew { "renew" } else { "hold" };
    let reply = match crate::coord_drain_state::post_device_json(base, HOLD_PATH, &hold_body(until))
        .await
    {
        Ok((status, body)) => parse_hold_reply(status, &body),
        Err(e) => {
            debug!("fleet::claude_account_hold: {verb} POST failed ({e}); retrying next tick");
            return;
        }
    };
    let said = reply.describe();
    match mem.apply_hold_reply(&reply, obs, now) {
        HoldEffect::Held => {
            info!(
                "fleet::claude_account_hold: {verb}: no Claude account on this runner is \
                 credential-valid, so its agent lane is held until {until} (prepare_id={PREPARE_ID}, \
                 answer: {said}). It is released on the first valid account."
            );
            refold(base).await;
        }
        effect @ (HoldEffect::Conflict | HoldEffect::ConflictBackoff) => {
            if effect == HoldEffect::Conflict {
                info!(
                    "fleet::claude_account_hold: {verb} answered {said}. Waiting for the drain to \
                     change before holding again."
                );
            } else {
                info!(
                    "fleet::claude_account_hold: {verb} answered {said}. Retrying in {} min.",
                    WRITE_BACKOFF.num_minutes()
                );
            }
            if let HoldReply::Conflict { read_back, .. } = &reply {
                fold_read_back(read_back);
            }
        }
        HoldEffect::Refused { warn: true } => warn!(
            "fleet::claude_account_hold: {verb} refused ({said}); retrying every {} min",
            WRITE_BACKOFF.num_minutes()
        ),
        HoldEffect::Refused { warn: false } => {
            debug!("fleet::claude_account_hold: {verb} refused again ({said})")
        }
        HoldEffect::RetryNextTick => {
            debug!("fleet::claude_account_hold: {verb} answered {said}; retrying next tick")
        }
    }
}

async fn post_release(base: &str, tenant: Option<Uuid>) -> Option<ReleaseReply> {
    let body = release_body();
    let sent = match tenant {
        Some(t) => {
            crate::coord_drain_state::post_device_json_for_tenant(base, RELEASE_PATH, &body, t)
                .await
        }
        None => crate::coord_drain_state::post_device_json(base, RELEASE_PATH, &body).await,
    };
    match sent {
        Ok((status, body)) => Some(parse_release_reply(status, &body)),
        Err(e) => {
            debug!("fleet::claude_account_hold: release POST failed ({e}); retrying next tick");
            None
        }
    }
}

/// One release attempt, with the drain it left. A `not_owner` or `absent` answer
/// whose read-back is missing or unreadable is completed by a `me/drain` read: only the
/// drain says whether the own hold is still there. `None` is a transport failure.
async fn release_under(base: &str, tenant: Option<Uuid>) -> Option<ReleaseReply> {
    let mut reply = post_release(base, tenant).await?;
    if let ReleaseReply::Answered {
        outcome: ReleaseOutcome::NotOwner | ReleaseOutcome::Absent,
        read_back,
        ..
    } = &mut reply
    {
        if !read_back.as_ref().is_some_and(|(obs, _)| is_readable(obs)) {
            *read_back = crate::coord_drain_state::read_me_drain(base).await.ok();
        }
    }
    Some(reply)
}

/// Release under `tenant`, then under every other credential the hold may answer
/// to, until one settles it. `None` is a transport failure.
///
/// Two kinds of answer move on to the next credential: a `not_owner` or `absent`
/// while the own hold is still served (it lives in another tenant's drain map), and a 401/403, which
/// says only that THIS credential is not accepted. A refusal of a recorded tenant
/// is followed first by the heartbeat's bearer, the one that wrote the hold, and
/// then by each bound tenant not asked yet. When none settles it and any was
/// refused, the result is a backoff: the hold is not left to its deadline while a
/// tenant has not been asked.
async fn release_sweep(
    env: &HoldEnv,
    base: &str,
    tenant: Option<Uuid>,
) -> Option<(ReleaseReply, ReleaseNext)> {
    let mut asked: Vec<Uuid> = Vec::new();
    let mut refused: Option<ReleaseReply> = None;
    let mut others: Option<std::vec::IntoIter<Uuid>> = None;
    let mut attempt = tenant;
    loop {
        let reply = release_under(base, attempt).await?;
        asked.extend(attempt);
        if let ReleaseReply::Answered {
            tenant_id: Some(t), ..
        } = &reply
        {
            asked.push(*t);
        }
        let next = after_release(&reply);
        let forbidden = matches!(reply, ReleaseReply::Forbidden { .. });
        if !forbidden && next != ReleaseNext::RetryUnderOtherTenants {
            return Some((reply, next));
        }
        if forbidden {
            refused = Some(reply.clone());
            if attempt.is_some() && others.is_none() {
                attempt = None;
                // The bound tenants come next, whatever this one answers.
                others = Some((env.bound_tenants)().into_iter());
                continue;
            }
        }
        let rest = others.get_or_insert_with(|| (env.bound_tenants)().into_iter());
        attempt = match rest.find(|t| !asked.contains(t)) {
            Some(t) => Some(t),
            None => {
                return Some(match refused {
                    Some(r) => (r, ReleaseNext::Backoff),
                    None => (reply, next),
                })
            }
        };
    }
}

async fn write_release(
    mem: &mut HoldMemory,
    env: &HoldEnv,
    base: &str,
    tenant: Option<Uuid>,
    lane: &LaneView,
    now: DateTime<Utc>,
) {
    // Before the POST: this tick can be cut off with the release applied.
    mem.release_sent = true;
    let Some((reply, next)) = release_sweep(env, base, tenant).await else {
        return;
    };
    if let ReleaseReply::Answered { read_back, .. } = &reply {
        fold_read_back(read_back);
    }
    let said = reply.describe();
    match next {
        ReleaseNext::Done => {
            mem.released();
            // With no read-back folded, the cache may still show the released
            // hold, and the next tick would record it again from there.
            if !matches!(
                &reply,
                ReleaseReply::Answered {
                    read_back: Some((obs, _)),
                    ..
                } if is_readable(obs)
            ) {
                refold(base).await;
            }
            info!(
                "fleet::claude_account_hold: a Claude account is valid again; this runner's \
                 agent-lane hold is over ({said})"
            );
        }
        ReleaseNext::RetryUnderOtherTenants => {
            mem.release_left_to = lane.own_until();
            warn!(
                "fleet::claude_account_hold: the hold could not be released under any bound \
                 tenant ({said}); it lapses at its deadline {:?}",
                lane.own_until().flatten()
            );
        }
        ReleaseNext::RetryNextTick => {
            debug!("fleet::claude_account_hold: release answered {said}; retrying next tick")
        }
        ReleaseNext::Backoff => {
            if let HoldEffect::Refused { warn: true } = mem.refused(now) {
                warn!(
                    "fleet::claude_account_hold: release refused ({said}); retrying every {} min",
                    WRITE_BACKOFF.num_minutes()
                );
            }
        }
    }
}

/// The loop body: wait up to `boot_wait` for the boot drain read, then tick on
/// `interval`.
async fn run_account_hold_loop(
    interval: Duration,
    boot_wait: Duration,
    env: HoldEnv,
    on_tick: impl Fn(),
) {
    crate::coord_drain_state::await_boot_read(boot_wait).await;
    let limit = super::heartbeat_loop::tick_timeout(interval);
    let mut mem = HoldMemory::default();
    let mut account = AccountRead::default();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        on_tick();
        if tokio::time::timeout(limit, account_hold_tick(&mut mem, &mut account, &env))
            .await
            .is_err()
        {
            warn!(
                "fleet::claude_account_hold: tick did not finish within {}s; the next tick \
                 re-reads the drain",
                limit.as_secs()
            );
        }
    }
}

/// Start the account-hold loop: a supervised task beside
/// [`super::spawn_heartbeat`], at the heartbeat's interval, after the boot drain
/// read. See the module doc.
pub fn spawn_claude_account_hold() {
    let interval = super::heartbeat_loop::heartbeat_interval();
    info!(
        "fleet::claude_account_hold: starting, interval={}s",
        interval.as_secs()
    );
    crate::worker_supervisor::spawn_supervised_with_heartbeat(
        "fleet.claude_account_hold",
        move |hb| async move {
            run_account_hold_loop(interval, BOOT_READ_WAIT, HoldEnv::production(), move || {
                hb.tick()
            })
            .await;
        },
    );
}

#[cfg(test)]
mod tests;
