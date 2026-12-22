//! Coord's session-scope lease (lifecycle plan Phase 26, served):
//! `POST /coord/session-messages/leases {scope:"session", session_id, label,
//! ttl_secs<=600}`, released by `DELETE /coord/session-messages/leases/:id`.
//!
//! The lease is a NON-exclusive message withhold — a same-device holder
//! renews — so it is not this crate's pane exclusion (that is the local
//! flock, [`crate::act::pane_lock`]). What it buys is that coord withholds the
//! session's messages while the host acts on it.
//!
//! Two callers:
//!
//! - [`CoordLease`], the [`Lease`] every `--act` actuator takes before it
//!   touches a pane (journal-then-lease): one lease per operation, labelled
//!   with the operation id, its [`Grant`] expiring a margin BEFORE coord's;
//! - [`restart_lease`], the `lease take|renew|release --prepare-id <id>`
//!   subcommand the restart executor calls (architecture `:2637-2643`):
//!   session-scope leases on every live session under its owning tenant,
//!   renewed until the kill.
//!
//! Every call re-resolves the session's CURRENT agent-session id
//! ([`super::joins::resolve_owner`]): it is re-minted per runner boot, so a
//! cached id would lease a dead session after a restart.
//!
//! What each answer means. `200` with a `lease_id` holds. `404` with coord's
//! JSON `… not found` body is "no session this credential may lease" (absent,
//! another tenant's, or not bound to this device — coord answers all three
//! alike). A `404` or `405` with NO JSON body is an absent route, and `503
//! lease_store_unprovisioned` an absent store: both are `door_absent`, which is
//! the only way that word is produced now. `403 bootstrap_credential_scope`
//! is an anonymous credential, which [`super::credential`] never stages.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;

use serde::Serialize;
use serde_json::json;

use super::credential::{Bearer, Staged};
use super::http::{Answer, CoordHttp, Method};
use super::joins::{resolve_owner, Owner, SessionIndex};
use crate::act::doors::{Grant, Lease, Refusal};

/// Session-scope TTL: coord's default AND ceiling.
pub const SESSION_TTL_SECS: i64 = 600;

/// A grant stops covering anything this long before coord's lease expires, so
/// clock skew and request latency never leave a write outside the lease.
const EXPIRY_MARGIN_SECS: i64 = 5;

/// coord's `validate_label`: 1-64 of `[A-Za-z0-9_.-]`.
pub fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 64
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// One acquire's reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum LeaseAnswer {
    Held {
        lease_id: String,
        renewed: bool,
        /// coord's served `expires_at`, as unix seconds.
        expires_at_unix: i64,
    },
    /// coord's `… not found`: nothing this credential may lease.
    NotLeasable {
        detail: String,
    },
    /// The route or its store is absent on this coord.
    DoorAbsent {
        detail: String,
    },
    /// `403 bootstrap_credential_scope`.
    Anonymous,
    Failed {
        detail: String,
    },
}

fn read_acquire(a: &Answer) -> LeaseAnswer {
    if a.ok() {
        let body = a.body.as_ref();
        let id = body
            .and_then(|b| b.get("lease_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let expiry = body
            .and_then(|b| b.get("expires_at"))
            .and_then(|v| v.as_str())
            .and_then(parse_rfc3339_unix);
        // `renewed` absent is not "renewed": a caller that needs a renewal
        // reads only an explicit true.
        return match (id.filter(|i| valid_lease_id(i)), expiry) {
            (Some(id), Some(expires_at_unix)) => LeaseAnswer::Held {
                lease_id: id.to_string(),
                renewed: body
                    .and_then(|b| b.get("renewed"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                expires_at_unix,
            },
            _ => LeaseAnswer::Failed {
                detail: format!(
                    "HTTP {} without a plain lease_id and an RFC 3339 expires_at",
                    a.status
                ),
            },
        };
    }
    match (a.status, a.code()) {
        (403, Some("bootstrap_credential_scope")) => LeaseAnswer::Anonymous,
        (503, Some("lease_store_unprovisioned")) => LeaseAnswer::DoorAbsent {
            detail: "lease store unprovisioned".into(),
        },
        (404 | 405, _) if a.body.is_none() => LeaseAnswer::DoorAbsent {
            detail: format!("HTTP {} with no body: the lease route is absent", a.status),
        },
        // Only coord's own `… not found` text is "not leasable"; any other
        // JSON 404 (a gateway's, a proxy's) is not coord's answer.
        (404, _)
            if a.error()
                .is_some_and(|e| e.to_ascii_lowercase().contains("not found")) =>
        {
            LeaseAnswer::NotLeasable {
                detail: a.error().unwrap_or_default().to_string(),
            }
        }
        (s, c) => LeaseAnswer::Failed {
            detail: format!(
                "HTTP {s}{}",
                c.map(|c| format!(" ({c})")).unwrap_or_default()
            ),
        },
    }
}

/// Acquire (or renew — same holder and label is one row) a session-scope lease.
pub fn acquire_session_lease(
    http: &dyn CoordHttp,
    bearer: &Bearer,
    agent_session_id: &str,
    label: &str,
    ttl_secs: i64,
) -> LeaseAnswer {
    if !valid_label(label) {
        return LeaseAnswer::Failed {
            detail: format!("label {label:?} is not 1-64 of [A-Za-z0-9_.-]"),
        };
    }
    let body = json!({
        "scope": "session",
        "session_id": agent_session_id,
        "label": label,
        "ttl_secs": ttl_secs,
    });
    match http.call(
        Method::Post,
        "/coord/session-messages/leases",
        bearer,
        Some(&body),
    ) {
        Ok(a) => read_acquire(&a),
        Err(e) => LeaseAnswer::Failed {
            detail: format!("transport: {e}"),
        },
    }
}

/// Release a lease this credential's principal holds. `Err` on any answer
/// but `200 {released: true}`.
pub fn release_session_lease(
    http: &dyn CoordHttp,
    bearer: &Bearer,
    lease_id: &str,
) -> Result<(), String> {
    if !valid_lease_id(lease_id) {
        return Err(format!("lease id {lease_id:?} is not a plain id"));
    }
    let a = http
        .call(
            Method::Delete,
            &format!("/coord/session-messages/leases/{lease_id}"),
            bearer,
            None,
        )
        .map_err(|e| format!("transport: {e}"))?;
    let released = a
        .body
        .as_ref()
        .and_then(|b| b.get("released"))
        .and_then(|v| v.as_bool())
        == Some(true);
    if a.ok() && released {
        Ok(())
    } else {
        Err(format!(
            "release of {lease_id} answered HTTP {}{}",
            a.status,
            a.error().map(|e| format!(" ({e})")).unwrap_or_default()
        ))
    }
}

/// A lease id fit for a path segment: a label that is not only dots.
fn valid_lease_id(id: &str) -> bool {
    valid_label(id) && id.bytes().any(|b| b != b'.')
}

/// `YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)` as unix seconds; `None` for
/// anything else, so an unreadable expiry is never a grant.
pub(crate) fn parse_rfc3339_unix(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = b.get(r)?;
        if t.is_empty() || !t.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(t.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
    };
    let at = |i: usize| b.get(i).copied();
    if at(4) != Some(b'-') || at(7) != Some(b'-') || at(13) != Some(b':') || at(16) != Some(b':') {
        return None;
    }
    if !matches!(at(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut rest = b.get(19..)?;
    if let Some(frac) = rest.strip_prefix(b".") {
        let n = frac.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        rest = frac.get(n..)?;
    }
    let offset = match rest {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let two = |x: u8, y: u8| -> Option<i64> {
                (x.is_ascii_digit() && y.is_ascii_digit())
                    .then(|| i64::from(x - b'0') * 10 + i64::from(y - b'0'))
            };
            let v = two(*h1, *h2)? * 3600 + two(*m1, *m2)? * 60;
            if *sign == b'-' {
                -v
            } else {
                v
            }
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant's algorithm).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se - offset)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

type Stager<'a> = Box<dyn Fn() -> Result<Staged, String> + 'a>;

/// What the id an actuator hands [`Lease::acquire`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseKey {
    /// A runner pane id (exit, residue): joined to its Claude session
    /// through the runner's OPEN session records.
    Pane,
    /// A Claude session id (revive): the session is not live, so there is no
    /// open record to join through; it goes straight to coord's handle.
    ClaudeSession,
}

/// The coord lease the actuators take, one per operation.
pub struct CoordLease<'a> {
    key: LeaseKey,
    http: &'a dyn CoordHttp,
    index: &'a dyn SessionIndex,
    stager: Stager<'a>,
    staged: OnceCell<Result<Staged, String>>,
    clock: fn() -> i64,
    /// lease id → the tenant whose bearer took it, for the release.
    held: RefCell<HashMap<String, String>>,
    /// Releases coord did not confirm; [`Lease::release`] returns nothing, so
    /// the caller reads them here and reports them.
    pub release_failures: RefCell<Vec<String>>,
}

impl<'a> CoordLease<'a> {
    /// `stager` runs at most once, on the first acquire: a shadow run stages
    /// no credential.
    pub fn new(
        http: &'a dyn CoordHttp,
        index: &'a dyn SessionIndex,
        stager: impl Fn() -> Result<Staged, String> + 'a,
    ) -> CoordLease<'a> {
        CoordLease {
            key: LeaseKey::Pane,
            http,
            index,
            stager: Box::new(stager),
            staged: OnceCell::new(),
            clock: unix_now,
            held: RefCell::new(HashMap::new()),
            release_failures: RefCell::new(Vec::new()),
        }
    }

    /// The actuator hands acquire a Claude session id, not a pane id.
    pub fn keyed_by_claude_session(mut self) -> Self {
        self.key = LeaseKey::ClaudeSession;
        self
    }

    #[cfg(test)]
    fn with_clock(mut self, clock: fn() -> i64) -> Self {
        self.clock = clock;
        self
    }

    fn bearers(&self) -> Result<&[Bearer], String> {
        match self.staged.get_or_init(|| (self.stager)()) {
            Ok(s) => Ok(&s.bearers),
            Err(e) => Err(e.clone()),
        }
    }
}

fn unknown(reason: String) -> Refusal {
    Refusal {
        reason: format!("lease_unknown: {reason}"),
        door_absent: false,
        built_by_phase: None,
    }
}

/// The earlier of the asked-for TTL (from the local clock at the ask) and
/// coord's served expiry, less the margin: a grant never outlives either.
fn covers_until(asked_at: i64, served_expiry: i64) -> i64 {
    (asked_at + SESSION_TTL_SECS).min(served_expiry) - EXPIRY_MARGIN_SECS
}

impl Lease for CoordLease<'_> {
    fn acquire(&self, terminal_id: &str, op_id: &str) -> Result<Grant, Refusal> {
        if !valid_label(op_id) {
            return Err(unknown(format!(
                "operation id {op_id:?} is not a lease label"
            )));
        }
        let bearers = self
            .bearers()
            .map_err(|e| unknown(format!("credentials: {e}")))?;
        let claude = match self.key {
            LeaseKey::Pane => self
                .index
                .claude_session_of(terminal_id)
                .map_err(|e| unknown(format!("join: {e}")))?,
            LeaseKey::ClaudeSession => terminal_id.to_string(),
        };
        let (tenant, agent) = match resolve_owner(self.http, bearers, &claude) {
            Owner::Proven {
                tenant,
                agent_session_id,
            } => (tenant, agent_session_id),
            Owner::Unproven { tenants_tried } => {
                return Err(unknown(format!(
                    "no staged tenant owns session {claude} (tried {})",
                    tenants_tried.join(", ")
                )))
            }
            Owner::Unknown { reason } => return Err(unknown(format!("owner: {reason}"))),
        };
        let Some(bearer) = bearers.iter().find(|b| b.tenant() == tenant) else {
            return Err(unknown(format!("tenant {tenant} has no staged bearer")));
        };
        let asked_at = (self.clock)();
        match acquire_session_lease(self.http, bearer, &agent, op_id, SESSION_TTL_SECS) {
            LeaseAnswer::Held {
                lease_id,
                expires_at_unix,
                ..
            } => {
                self.held.borrow_mut().insert(lease_id.clone(), tenant);
                Ok(Grant::new(
                    lease_id,
                    terminal_id,
                    covers_until(asked_at, expires_at_unix),
                ))
            }
            LeaseAnswer::DoorAbsent { detail } => Err(Refusal {
                reason: format!("door_absent: lease ({detail})"),
                door_absent: true,
                built_by_phase: Some(26),
            }),
            LeaseAnswer::NotLeasable { detail } => Err(Refusal {
                reason: format!("lease_not_leasable: {detail}"),
                door_absent: false,
                built_by_phase: None,
            }),
            LeaseAnswer::Anonymous => {
                Err(unknown("coord refused the credential as anonymous".into()))
            }
            LeaseAnswer::Failed { detail } => Err(unknown(detail)),
        }
    }

    fn release(&self, grant: Grant) {
        let id = grant.lease_id().to_string();
        let tenant = self.held.borrow_mut().remove(&id);
        let result = match (tenant, self.bearers()) {
            (Some(t), Ok(bearers)) => match bearers.iter().find(|b| b.tenant() == t) {
                Some(b) => release_session_lease(self.http, b, &id),
                None => Err(format!("no bearer for tenant {t}")),
            },
            (None, _) => Err(format!("lease {id} was not taken by this run")),
            (_, Err(e)) => Err(e),
        };
        if let Err(e) = result {
            self.release_failures.borrow_mut().push(e);
        }
    }
}

/// The restart executor's lease verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseOp {
    Take,
    Renew,
    Release,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SessionOutcome {
    Leased {
        lease_id: String,
        renewed: bool,
        /// Local unix seconds a margin before coord's expiry.
        covers_until_unix: i64,
    },
    Released {
        lease_id: String,
    },
    /// The verb expected a lease that coord did not hold: a `renew` whose
    /// answer is a NEW row (the old one expired, or the agent-session id
    /// changed), or a `release` that found nothing under the label for the
    /// session's current agent session. `lease_id` is the row coord made,
    /// still held after a `renew`, deleted again after a `release`.
    NotHeld {
        lease_id: String,
        reason: String,
    },
    /// No staged tenant proves the session: listed, not leased.
    Unproven,
    Failed {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionLease {
    pub claude_session_id: String,
    pub terminal_id: String,
    pub owner: Owner,
    #[serde(flatten)]
    pub outcome: SessionOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestartLeaseReport {
    pub op: LeaseOp,
    pub prepare_id: String,
    pub label: String,
    pub sessions: Vec<SessionLease>,
    /// Tenants with no staged bearer, and why: a session they own reads
    /// `unproven`.
    pub unstaged_tenants: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 0 every live session leased (or released) · 3 some session unproven ·
    /// 5 a door failure, or a lease the verb expected was not held (the
    /// session reads `not_held` with the reason; the spec's contract is
    /// 0/3/5, so a coverage gap is never read as "proceed").
    pub exit_code: i32,
}

/// The lease label a restart's `prepare_id` maps to: `restart-<prepare_id>`.
pub fn restart_label(prepare_id: &str) -> Result<String, String> {
    let l = format!("restart-{prepare_id}");
    if !prepare_id.is_empty() && valid_label(&l) {
        Ok(l)
    } else {
        Err(format!(
            "prepare id {prepare_id:?} must be 1-56 of [A-Za-z0-9_.-] (lease label {l:?})"
        ))
    }
}

/// `lease take|renew|release --prepare-id <id>` over every live session.
///
/// `take` and `renew` are one coord call (same holder and label renews one
/// row); `renew` is spelled separately so the executor's log reads as what it
/// did. `release` re-takes the label's row for one second, to learn its id
/// without keeping state between runs, then deletes it.
pub fn restart_lease(
    op: LeaseOp,
    prepare_id: &str,
    http: &dyn CoordHttp,
    index: &dyn SessionIndex,
    staged: Result<&Staged, String>,
    now_unix: i64,
) -> RestartLeaseReport {
    let mut report = RestartLeaseReport {
        op,
        prepare_id: prepare_id.to_string(),
        label: String::new(),
        sessions: Vec::new(),
        unstaged_tenants: Vec::new(),
        error: None,
        exit_code: 5,
    };
    let fail = |mut r: RestartLeaseReport, e: String| {
        r.error = Some(e);
        r.exit_code = 5;
        r
    };
    report.label = match restart_label(prepare_id) {
        Ok(l) => l,
        Err(e) => return fail(report, e),
    };
    let staged = match staged {
        Ok(s) => s,
        Err(e) => return fail(report, format!("credentials: {e}")),
    };
    report.unstaged_tenants.clone_from(&staged.unstaged);
    let open = match index.open_sessions() {
        Ok(o) => o,
        Err(e) => return fail(report, e),
    };
    for s in open {
        let owner = resolve_owner(http, &staged.bearers, &s.claude_session_id);
        let outcome = match &owner {
            Owner::Unproven { .. } => SessionOutcome::Unproven,
            Owner::Unknown { reason } => SessionOutcome::Failed {
                reason: reason.clone(),
            },
            Owner::Proven {
                tenant,
                agent_session_id,
            } => {
                let bearer = staged.bearers.iter().find(|b| b.tenant() == tenant);
                match bearer {
                    None => SessionOutcome::Failed {
                        reason: format!("tenant {tenant} has no staged bearer"),
                    },
                    Some(b) => lease_one(op, http, b, agent_session_id, &report.label, now_unix),
                }
            }
        };
        report.sessions.push(SessionLease {
            claude_session_id: s.claude_session_id,
            terminal_id: s.terminal_id,
            owner,
            outcome,
        });
    }
    let failed = report
        .sessions
        .iter()
        .any(|s| matches!(s.outcome, SessionOutcome::Failed { .. }));
    let unproven = report
        .sessions
        .iter()
        .any(|s| s.outcome == SessionOutcome::Unproven);
    let not_held = report
        .sessions
        .iter()
        .any(|s| matches!(s.outcome, SessionOutcome::NotHeld { .. }));
    report.exit_code = if failed || not_held {
        5
    } else if unproven {
        3
    } else {
        0
    };
    report
}

fn lease_one(
    op: LeaseOp,
    http: &dyn CoordHttp,
    bearer: &Bearer,
    agent_session_id: &str,
    label: &str,
    now_unix: i64,
) -> SessionOutcome {
    let ttl = if op == LeaseOp::Release {
        1
    } else {
        SESSION_TTL_SECS
    };
    match acquire_session_lease(http, bearer, agent_session_id, label, ttl) {
        LeaseAnswer::Held {
            lease_id,
            renewed,
            expires_at_unix,
        } => match op {
            LeaseOp::Release => match (release_session_lease(http, bearer, &lease_id), renewed) {
                (Ok(()), true) => SessionOutcome::Released { lease_id },
                (Ok(()), false) => SessionOutcome::NotHeld {
                    lease_id,
                    reason: "no lease under this label was held for the session's current \
                             agent session; the probe row was deleted, and a row an earlier \
                             agent session took (if any) runs to its own expiry"
                        .into(),
                },
                (Err(e), _) => SessionOutcome::Failed { reason: e },
            },
            LeaseOp::Renew if !renewed => SessionOutcome::NotHeld {
                lease_id,
                reason: "coord made a new row rather than renewing: the lease had expired \
                         or the agent-session id changed, so coverage had a gap"
                    .into(),
            },
            LeaseOp::Take | LeaseOp::Renew => SessionOutcome::Leased {
                lease_id,
                renewed,
                covers_until_unix: covers_until(now_unix, expires_at_unix),
            },
        },
        other => SessionOutcome::Failed {
            reason: serde_json::to_string(&other).unwrap_or_else(|_| format!("{other:?}")),
        },
    }
}

#[cfg(test)]
mod tests;
