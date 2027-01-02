//! Remote terminal attach — the relay-side machinery for BOTH roles of plan
//! `2026-08-31-remote-session-tabs-in-runner-terminal` Phase 3c (D6).
//!
//! # Target role — the grant table is the last word
//!
//! A keystroke from another machine reaches this runner's PTY only under a
//! coord-minted **attach grant**: coord publishes `attach_request` on this
//! device's own `qontinui.sessions.<tenant>.<device>.attach_request` subject
//! (and serves the same rows from `GET /sessions/attach-requests` for the
//! catch-up poll), and the web relay forwards the source's frames with a
//! `remote {source_device_id, grant_jti, …}` block attached. Before any
//! `terminal_*` handler in `backend_relay.rs` acts on a frame that carries a
//! `remote` block it calls [`gate_remote_frame`], which admits the frame only
//! when the jti is in [`RemoteAttachGrants`], unexpired, bound to the very
//! terminal the frame names, and the device preference is not `off`. A frame
//! with NO `remote` block is the existing operator-web path and is not
//! touched. The PTY owner enforces; a bug or compromise in the broker cannot
//! type into a session coord did not authorise.
//!
//! # Source role — one client per process, one socket
//!
//! [`RemoteAttachClient`] is the source side's routing table: it owns the
//! outbound queue every [`RemotePaneIo`] writes into (drained onto the backend
//! socket by the relay's connected loop), correlates `remote_terminal_attach`
//! requests with their `remote_terminal_attached` replies, and routes inbound
//! `remote_terminal_output` / `_exit` / `_error` / `_buffer` frames to the
//! pane holding that `grant_jti`. On a relay reconnect it re-presents every
//! live pane's grant and splices the returned ring from the last byte seen.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Weak};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::mcp::remote_create_reaper::{
    ClosingUnderCreateGrant, CreateCloseClaim, RemoteCreateReaper,
};
use crate::settings::{AcceptRemoteAttach, AcceptRemoteCreate};
use crate::terminal::input_funnel::RelayInputProvenance;
use crate::terminal::remote_pane_io::{
    AttachedRing, ReattachArm, RemoteFrameSink, RemotePaneIo, REMOTE_PANE_CLOSED,
};

// ---------------------------------------------------------------------------
// Target role — grants
// ---------------------------------------------------------------------------

/// Upper bound on live grants held in memory. Grants live 15 minutes and a
/// device is attached to by a handful of peers at most; the cap is a leak
/// guard against a misbehaving publisher, not a capacity plan.
pub const MAX_GRANTS: usize = 256;

/// One attach grant as this runner knows it: the coord directive's fields
/// plus the terminal the grant was bound to at first use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachGrant {
    pub grant_jti: String,
    pub source_device_id: String,
    pub session_id: Uuid,
    /// `None` until the first `terminal_attach` binds it.
    pub terminal_id: Option<String>,
    /// Unix seconds.
    pub expires_at: u64,
}

/// Why a `remote` frame was refused. `code()` is the wire spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachRefusal {
    GrantUnknown,
    GrantExpired,
    TerminalMismatch,
    Disabled,
    SessionNotLocal,
    /// The tenant's `egress_terminal_stream` switch is off (plan
    /// 2026-10-10-spec-front-end-phase-9-generic-boundary, Phase 7).
    EgressOff,
    /// The terminal's own create grant has been admitted to close it
    /// ([`admit_create_grant_end`]); binding an attach now would hand the
    /// source a terminal that is about to be killed.
    TerminalClosing,
}

impl AttachRefusal {
    /// Every variant, in declaration order. Adding a variant means adding it
    /// here too — `admit_terminal_attach`'s frame-shape invariant test walks
    /// this list, and the exhaustive match it drives each variant through
    /// will not compile until the new one is handled.
    pub const ALL: [AttachRefusal; 7] = [
        AttachRefusal::GrantUnknown,
        AttachRefusal::GrantExpired,
        AttachRefusal::TerminalMismatch,
        AttachRefusal::Disabled,
        AttachRefusal::SessionNotLocal,
        AttachRefusal::EgressOff,
        AttachRefusal::TerminalClosing,
    ];

    pub fn code(self) -> &'static str {
        match self {
            AttachRefusal::GrantUnknown => "attach_grant_unknown",
            AttachRefusal::GrantExpired => "attach_grant_expired",
            AttachRefusal::TerminalMismatch => "attach_terminal_mismatch",
            AttachRefusal::Disabled => "remote_attach_disabled",
            AttachRefusal::SessionNotLocal => "session_not_local",
            AttachRefusal::EgressOff => "egress_off",
            AttachRefusal::TerminalClosing => "attach_terminal_closing",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            AttachRefusal::GrantUnknown => "no live attach grant with that jti on this device",
            AttachRefusal::GrantExpired => "the attach grant has expired",
            AttachRefusal::TerminalMismatch => {
                "the attach grant is not bound to the terminal this frame names"
            }
            AttachRefusal::Disabled => "this device does not accept remote attach",
            AttachRefusal::SessionNotLocal => "no local terminal hosts that coord session",
            AttachRefusal::EgressOff => "Terminal streaming is off for this project",
            AttachRefusal::TerminalClosing => {
                "the terminal is being closed by the create grant that spawned it"
            }
        }
    }
}

/// The in-memory grant table (target role).
#[derive(Default)]
pub struct RemoteAttachGrants {
    inner: Mutex<HashMap<String, AttachGrant>>,
}

impl RemoteAttachGrants {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a grant coord published. Idempotent on `grant_jti`: a re-insert
    /// (push + poll both delivering the same row) keeps an existing terminal
    /// binding. Expired rows are purged first. Past [`MAX_GRANTS`] the
    /// soonest-expiring UNBOUND row is evicted; a bound row is a live
    /// attachment, and when every row is bound the new grant is refused
    /// (logged) rather than knocking a live tab off — a flood of mints must
    /// not be a way to sever attachments. Returns `false` when refused.
    pub fn insert(&self, grant: AttachGrant, now: u64) -> bool {
        let Ok(mut map) = self.inner.lock() else {
            return false;
        };
        map.retain(|_, g| g.expires_at > now);
        if let Some(existing) = map.get_mut(&grant.grant_jti) {
            if existing.terminal_id.is_none() {
                existing.terminal_id = grant.terminal_id.clone();
            }
            existing.expires_at = grant.expires_at;
            return true;
        }
        if map.len() >= MAX_GRANTS {
            let victim = map
                .iter()
                .filter(|(_, g)| g.terminal_id.is_none())
                .min_by_key(|(_, g)| g.expires_at)
                .map(|(k, _)| k.clone());
            match victim {
                Some(victim) => {
                    warn!(
                        evicted = %victim,
                        cap = MAX_GRANTS,
                        "remote attach: grant table at capacity — evicting the soonest-expiring unbound grant"
                    );
                    map.remove(&victim);
                }
                None => {
                    warn!(
                        refused = %grant.grant_jti,
                        cap = MAX_GRANTS,
                        "remote attach: grant table at capacity and every row is a live binding — refusing the new grant"
                    );
                    return false;
                }
            }
        }
        map.insert(grant.grant_jti.clone(), grant);
        true
    }

    /// Admit or refuse one frame. Order: preference (a disabled device leaks
    /// nothing about which jtis it knows), then presence, then the source
    /// device, then expiry, then the terminal binding. `terminal_id` is the
    /// terminal the FRAME names; an unbound grant admits only a frame naming
    /// no terminal (i.e. the `terminal_attach` that will bind it).
    /// `source_device_id` is the device the FRAME claims to come from — see
    /// [`Self::lookup`] for how it is cross-checked.
    pub fn admit(
        &self,
        grant_jti: &str,
        source_device_id: Option<&str>,
        terminal_id: Option<&str>,
        preference: AcceptRemoteAttach,
        now: u64,
    ) -> Result<AttachGrant, AttachRefusal> {
        let grant = self.lookup(grant_jti, source_device_id, preference, now)?;
        match (grant.terminal_id.as_deref(), terminal_id) {
            (Some(bound), Some(named)) if bound == named => {}
            (Some(_), _) | (None, Some(_)) => return Err(AttachRefusal::TerminalMismatch),
            (None, None) => {}
        }
        Ok(grant)
    }

    /// Presence + source device + expiry + preference, WITHOUT the binding
    /// check — what `terminal_attach` needs, since it resolves the terminal
    /// itself and then binds (a re-attach after a relay drop names no
    /// terminal but the grant is already bound; `bind` settles whether they
    /// agree).
    ///
    /// Source cross-check (defense in depth behind the backend's own
    /// `attach_grant_wrong_source`): when the table row names a source
    /// device AND the frame names one AND they differ, the frame is refused
    /// as `attach_grant_unknown` — the same answer an unknown jti gets, so a
    /// broker forwarding jti J from the wrong device learns nothing about
    /// whether J exists here. Either side empty skips the check (an older
    /// coord or relay that does not carry the field must not lock the
    /// feature out). Checked before expiry for the same reason: a
    /// wrong-source frame never learns the jti was merely expired.
    pub fn lookup(
        &self,
        grant_jti: &str,
        source_device_id: Option<&str>,
        preference: AcceptRemoteAttach,
        now: u64,
    ) -> Result<AttachGrant, AttachRefusal> {
        if preference == AcceptRemoteAttach::Off {
            return Err(AttachRefusal::Disabled);
        }
        let mut map = self.inner.lock().map_err(|_| AttachRefusal::GrantUnknown)?;
        let Some(grant) = map.get(grant_jti) else {
            return Err(AttachRefusal::GrantUnknown);
        };
        if let Some(claimed) = source_device_id.map(str::trim).filter(|s| !s.is_empty()) {
            let expected = grant.source_device_id.trim();
            if !expected.is_empty() && !expected.eq_ignore_ascii_case(claimed) {
                warn!(
                    grant_jti,
                    granted_source = expected,
                    frame_source = claimed,
                    "remote attach: frame's source device is not the one the grant was minted for — refused as unknown"
                );
                return Err(AttachRefusal::GrantUnknown);
            }
        }
        if grant.expires_at <= now {
            map.remove(grant_jti);
            return Err(AttachRefusal::GrantExpired);
        }
        Ok(grant.clone())
    }

    /// Bind an admitted, unbound grant to the terminal it will drive. Returns
    /// `false` when the grant is gone or already bound elsewhere.
    pub fn bind(&self, grant_jti: &str, terminal_id: &str) -> bool {
        let Ok(mut map) = self.inner.lock() else {
            return false;
        };
        match map.get_mut(grant_jti) {
            Some(g) => match g.terminal_id.as_deref() {
                None => {
                    g.terminal_id = Some(terminal_id.to_string());
                    true
                }
                Some(bound) => bound == terminal_id,
            },
            None => false,
        }
    }

    pub fn remove(&self, grant_jti: &str) -> Option<AttachGrant> {
        self.inner.lock().ok()?.remove(grant_jti)
    }

    /// The row for `grant_jti`, expired or not, WITHOUT admitting anything —
    /// a read for bookkeeping (the interactivity reporter reads the session
    /// and source device a just-acked input ran under). Never a gate.
    pub fn get(&self, grant_jti: &str) -> Option<AttachGrant> {
        self.inner.lock().ok()?.get(grant_jti).cloned()
    }

    /// True when this jti names a row in the ATTACH table, expired or not.
    ///
    /// Used by the create gate, and only there: a jti coord minted as an
    /// attach grant must never buy a PTY spawn, however the block reaching
    /// this machine was stamped. Expired rows count — a jti that was an attach
    /// grant does not become a create grant by ageing.
    pub fn contains(&self, grant_jti: &str) -> bool {
        self.inner
            .lock()
            .map(|map| map.contains_key(grant_jti))
            .unwrap_or(false)
    }

    /// [`Self::contains`] that FAILS CLOSED: `Err` when the table cannot be read
    /// (a poisoned lock), instead of answering "not an attach grant". For
    /// [`admit_create_grant_end`] only, which must refuse rather than guess.
    pub fn try_contains(&self, grant_jti: &str) -> Result<bool, ()> {
        self.inner
            .lock()
            .map(|map| map.contains_key(grant_jti))
            .map_err(|_| ())
    }

    /// Clear a grant's terminal binding, keeping the row until it expires.
    /// This is what `terminal_detach` does rather than [`Self::remove`]: the
    /// backend tears the attachment down on every SOURCE socket drop — a
    /// relay blip included — and the source re-presents the SAME grant on
    /// reconnect. Coord's grant is still a live capability until `exp`, and
    /// the backend re-verifies it and the presenting device on every
    /// `remote_terminal_attach`, so a re-attach under it binds afresh here;
    /// a removed row would answer `attach_grant_unknown` instead. Returns the
    /// terminal it was bound to, `None` when unknown or unbound.
    pub fn unbind(&self, grant_jti: &str) -> Option<String> {
        self.inner
            .lock()
            .ok()?
            .get_mut(grant_jti)?
            .terminal_id
            .take()
    }

    /// True when some unexpired grant is bound to `terminal_id` — the
    /// outbound relay forwards that terminal's output even with no web
    /// subscriber, because the backend routes it to the attached source.
    pub fn is_terminal_attached(&self, terminal_id: &str, now: u64) -> bool {
        self.inner
            .lock()
            .map(|map| {
                map.values()
                    .any(|g| g.expires_at > now && g.terminal_id.as_deref() == Some(terminal_id))
            })
            .unwrap_or(false)
    }

    /// Non-blocking, allocation-free twin of [`Self::is_terminal_attached`]
    /// for the PTY reader thread (`terminal::transport_stats`): `Some(true)`
    /// when an unexpired grant is bound to `terminal_id`, `Some(false)` when
    /// none is, and `None` when the table is locked (or poisoned) right now —
    /// an UNKNOWN the caller must not read as either answer.
    pub fn has_bound_try(&self, terminal_id: &str, now: u64) -> Option<bool> {
        let map = self.inner.try_lock().ok()?;
        Some(
            map.values()
                .any(|g| g.expires_at > now && g.terminal_id.as_deref() == Some(terminal_id)),
        )
    }

    /// The jtis of every unexpired grant bound to `terminal_id` — the remote
    /// subscribers of that terminal, which the outbound flow gate consults
    /// per frame.
    pub fn grants_bound_to(&self, terminal_id: &str, now: u64) -> Vec<String> {
        self.inner
            .lock()
            .map(|map| {
                map.values()
                    .filter(|g| g.expires_at > now && g.terminal_id.as_deref() == Some(terminal_id))
                    .map(|g| g.grant_jti.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Is any unexpired grant bound to `terminal_id`? [`Self::grants_bound_to`]
    /// that FAILS CLOSED: `Err` when the table cannot be read, rather than the
    /// empty answer that would read as "not bound". For
    /// [`admit_create_grant_end`] only.
    pub fn try_any_bound_to(&self, terminal_id: &str, now: u64) -> Result<bool, ()> {
        self.inner
            .lock()
            .map(|map| {
                map.values()
                    .any(|g| g.expires_at > now && g.terminal_id.as_deref() == Some(terminal_id))
            })
            .map_err(|_| ())
    }

    /// Poison this table's lock — what a panic while holding it does. Tests
    /// only: the fail-closed reads above need a way to meet a poisoned lock.
    #[cfg(test)]
    pub fn poison_for_test(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = self.inner.lock();
            panic!("poisoning the attach-grant table for a test");
        }));
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn purge_expired(&self, now: u64) {
        if let Ok(mut map) = self.inner.lock() {
            map.retain(|_, g| g.expires_at > now);
        }
    }
}

// ---------------------------------------------------------------------------
// Target role — CREATE grants (plan
// `2026-09-11-headless-runner-parity-from-a-headed-runner`, Phase 3b)
// ---------------------------------------------------------------------------

/// One create grant as this runner knows it, learned from COORD — the
/// `create_request` directive or the `GET /sessions/create-requests` catch-up
/// poll — and never from the frame that presents it.
///
/// **That provenance is the whole point.** Before Phase 3b the target held no
/// create-grant table at all: it read `remote.kind == "create"` off the frame
/// the web relay forwarded and spawned a PTY, so the relay alone decided
/// whether a coord grant existed. A relay defect or a compromised relay then
/// spawned PTYs here. A create grant has no session and no terminal, so the
/// row is just the jti, the source device it was minted for, and its expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateGrant {
    pub grant_jti: String,
    /// The source device coord minted the grant for. **Never empty** — a feed
    /// row that carries no source device is DROPPED at
    /// [`crate::session::create::PendingCreate::into_grant`] rather than
    /// recorded with an empty binding.
    ///
    /// It used to be "empty when the feed did not carry one", and the
    /// cross-check in [`RemoteCreateGrants::resolve`] skips on empty — so a
    /// coord that stopped sending the field, or a feed row a proxy stripped it
    /// from, silently disabled the source binding for that grant. An
    /// unreadable `expires_at` was already fail-closed; this is the same rule
    /// applied to the other half of the row.
    pub source_device_id: String,
    /// The USER coord minted the grant for, empty when the feed carried none.
    ///
    /// Read only by the `same_user` arm of this device's own
    /// `accept_remote_create` dial, and empty there is a REFUSAL rather than a
    /// skip: the local dial is the half coord cannot enforce for us, so it
    /// fails closed. It is deliberately not part of the identity cross-check —
    /// the device binding is what a replay has to beat.
    pub source_user_id: String,
    /// Unix seconds.
    pub expires_at: u64,
}

/// The in-memory create-grant table (target role). The twin of
/// [`RemoteAttachGrants`], minus everything a create has no room for: a LIVE row
/// has no terminal binding (the terminal is what the grant will create) and no
/// session (none exists yet). The terminal is recorded on the row's TOMBSTONE,
/// once the spend has produced one ([`SpentCreateGrant`]).
///
/// **Single-use, and single-use against the FEED as well as against a replay.**
/// [`Self::consume`] removes the row it returns: a create grant buys ONE spawn.
/// But removal alone is not enough, because the row's SOURCE is coord's pending
/// list, and coord's list keeps serving a grant until its `consumed_at` is set:
/// the 60 s catch-up poll would re-insert the jti this process just spent and
/// the "single use" would be a per-minute allowance. So a spent jti is also
/// remembered in [`Self::spent`] and [`Self::insert`] refuses to resurrect it.
///
/// The tombstone is the belt; coord's `POST …/create-requests/{jti}/consume` is
/// the braces, and both are needed. The tombstone alone dies with the process;
/// coord's flip alone leaves the window between the local spend and the flip.
///
/// The relay's Redis `SET NX` claim is neither: it is RELEASED when the create
/// completes, while the grant JWT stays valid for the rest of its 15 minutes.
#[derive(Default)]
pub struct RemoteCreateGrants {
    inner: Mutex<HashMap<String, CreateGrant>>,
    /// jtis this process has already spent. Kept until the grant's own expiry —
    /// past that coord will not serve it either, so the tombstone has nothing
    /// left to guard and is purged with the rest.
    spent: Mutex<HashMap<String, SpentCreateGrant>>,
}

/// The tombstone of a spent create grant — single-use authority, and the ONLY
/// authority a create grant keeps after its spawn: closing the one terminal it
/// created ([`admit_create_grant_end`]), before anyone attaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpentCreateGrant {
    /// Unix seconds, copied from the grant.
    pub expires_at: u64,
    pub source_device_id: String,
    pub source_user_id: String,
    /// The terminal the spend produced. `None` until the create has spawned it
    /// and forever if the spawn failed; such a tombstone closes nothing.
    pub terminal_id: Option<String>,
}

impl RemoteCreateGrants {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a grant coord published. Idempotent on `grant_jti` (push and
    /// poll both deliver the same row); expired rows are purged first; past
    /// [`MAX_GRANTS`] the soonest-expiring row is evicted. No row here is ever
    /// "live" the way a bound attach row is — a create grant is consumed the
    /// moment it is used — so eviction has no attachment to sever and never
    /// refuses. Returns `false` only when the lock is poisoned.
    pub fn insert(&self, grant: CreateGrant, now: u64) -> bool {
        // A jti this process already spent is NEVER re-admitted, however it
        // arrives. Coord keeps serving a grant until its `consumed_at` is set,
        // and the catch-up poll runs every 60 s, so without this the single-use
        // property degrades into "once per poll interval".
        if self.is_spent(&grant.grant_jti, now) {
            warn!(
                grant_jti = %grant.grant_jti,
                "remote create: refusing to re-record a grant this device already spent \\
                 (coord has not marked it consumed yet)"
            );
            return false;
        }
        let Ok(mut map) = self.inner.lock() else {
            return false;
        };
        map.retain(|_, g| g.expires_at > now);
        if let Some(existing) = map.get_mut(&grant.grant_jti) {
            existing.expires_at = grant.expires_at;
            if existing.source_device_id.trim().is_empty() {
                existing.source_device_id = grant.source_device_id;
            }
            if existing.source_user_id.trim().is_empty() {
                existing.source_user_id = grant.source_user_id;
            }
            return true;
        }
        if map.len() >= MAX_GRANTS {
            if let Some(victim) = map
                .iter()
                .min_by_key(|(_, g)| g.expires_at)
                .map(|(k, _)| k.clone())
            {
                warn!(
                    evicted = %victim,
                    cap = MAX_GRANTS,
                    "remote create: grant table at capacity — evicting the soonest-expiring grant"
                );
                map.remove(&victim);
            }
        }
        map.insert(grant.grant_jti.clone(), grant);
        true
    }

    /// Presence + source device + expiry, WITHOUT consuming. The read a test
    /// or a diagnostic wants; the admission path calls [`Self::consume`].
    ///
    /// Order, and the reason for it, is [`RemoteAttachGrants::lookup`]'s: a
    /// source-device mismatch answers the SAME refusal as an unknown jti, so a
    /// broker replaying jti J from the wrong device learns nothing about
    /// whether J exists here; and it is checked BEFORE expiry so a wrong-source
    /// frame never learns the jti was merely expired.
    pub fn lookup(
        &self,
        grant_jti: &str,
        source_device_id: Option<&str>,
        now: u64,
    ) -> Result<CreateGrant, CreateRefusal> {
        self.resolve(grant_jti, source_device_id, now, false)
    }

    /// [`Self::lookup`] and REMOVE the row, **atomically** — the admission
    /// path. See the type docs for why a create grant is single-use.
    ///
    /// One lock spans the check and the removal, deliberately: a check that
    /// released the lock before removing would let two concurrent frames
    /// carrying the same jti both pass and both spawn, which is precisely the
    /// double-spend this table exists to prevent. Exactly one caller can see
    /// `Ok` for a given jti.
    pub fn consume(
        &self,
        grant_jti: &str,
        source_device_id: Option<&str>,
        now: u64,
    ) -> Result<CreateGrant, CreateRefusal> {
        self.resolve(grant_jti, source_device_id, now, true)
    }

    /// The one implementation behind [`Self::lookup`] and [`Self::consume`],
    /// so the two can never drift into checking different things — and so the
    /// consume is one critical section rather than two.
    ///
    /// A POISONED lock answers [`CreateRefusal::GrantUnknown`]: the table's
    /// contents are then unknowable, and "unknown" is the fail-closed reading.
    fn resolve(
        &self,
        grant_jti: &str,
        source_device_id: Option<&str>,
        now: u64,
        take: bool,
    ) -> Result<CreateGrant, CreateRefusal> {
        // A zero clock means [`now_epoch_secs`] could not read the system time.
        // Every `expires_at <= 0` comparison is then false, i.e. every grant
        // reads as unexpired — fail-OPEN on an expiry check. Refuse instead.
        if now == 0 {
            warn!(
                grant_jti,
                "remote create: refused — this device cannot read its clock, so no grant's \
                 expiry can be evaluated"
            );
            return Err(CreateRefusal::GrantUnknown);
        }
        if self.is_spent(grant_jti, now) {
            return Err(CreateRefusal::GrantUnknown);
        }
        let mut map = self.inner.lock().map_err(|_| CreateRefusal::GrantUnknown)?;
        let Some(grant) = map.get(grant_jti) else {
            return Err(CreateRefusal::GrantUnknown);
        };
        // The source binding is REQUIRED, not merely checked when offered.
        //
        // The relay is the party this whole check defends against, and it is
        // the party that stamps `remote.source_device_id`. A "check it if
        // present" rule is therefore opt-out BY THE ADVERSARY: omit the key and
        // the binding evaporates. Coord's ledger column is `UUID NOT NULL` and
        // its directive always carries the field, so a grant whose row names a
        // source can only meet a frame that names one too — unless something
        // stripped it.
        //
        // And a row that names NO source is refused as well, rather than
        // skipping the check: the feed drops such a row at
        // [`crate::session::create::PendingCreate::into_grant`], so one
        // reaching here at all means something built a grant by hand. Skipping
        // on empty is how a stripped field turns a required binding into no
        // binding (review finding 9); the second reader of the same rule.
        let expected = grant.source_device_id.trim();
        match source_device_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(claimed) if !expected.is_empty() && expected.eq_ignore_ascii_case(claimed) => {}
            claimed => {
                warn!(
                    grant_jti,
                    granted_source = expected,
                    frame_source = claimed.unwrap_or("<absent>"),
                    "remote create: the frame's source device is not the one the grant was \
                     minted for (or either side names none at all) — refused as unknown"
                );
                return Err(CreateRefusal::GrantUnknown);
            }
        }
        if grant.expires_at <= now {
            map.remove(grant_jti);
            return Err(CreateRefusal::GrantExpired);
        }
        let grant = grant.clone();
        if take {
            map.remove(grant_jti);
            drop(map);
            self.mark_spent(&grant, now);
        }
        Ok(grant)
    }

    /// True when this process already spent `grant_jti` and the grant has not
    /// yet expired. Expired tombstones are purged on the way past: coord stops
    /// serving an expired grant too, so there is nothing left to guard.
    ///
    /// A poisoned tombstone lock answers `true` — fail CLOSED. The cost is
    /// refusing creates on a process whose lock is already broken; the
    /// alternative is admitting a spent grant.
    fn is_spent(&self, grant_jti: &str, now: u64) -> bool {
        let Ok(mut spent) = self.spent.lock() else {
            return true;
        };
        spent.retain(|_, tombstone| tombstone.expires_at > now);
        spent.contains_key(grant_jti)
    }

    fn mark_spent(&self, grant: &CreateGrant, now: u64) {
        if let Ok(mut spent) = self.spent.lock() {
            spent.retain(|_, tombstone| tombstone.expires_at > now);
            spent.insert(
                grant.grant_jti.clone(),
                SpentCreateGrant {
                    expires_at: grant.expires_at,
                    source_device_id: grant.source_device_id.clone(),
                    source_user_id: grant.source_user_id.clone(),
                    terminal_id: None,
                },
            );
        }
    }

    /// Record the terminal `grant_jti`'s spend produced. First bind wins: one
    /// grant buys one spawn, so a second, different terminal is never recorded.
    /// `false` when there is no tombstone to bind (it expired during the
    /// create), the lock is poisoned, or a different terminal is already bound;
    /// the close is then refused and the attach-deadline reaper is the backstop.
    pub fn bind_spent_terminal(&self, grant_jti: &str, terminal_id: &str) -> bool {
        let Ok(mut spent) = self.spent.lock() else {
            return false;
        };
        let Some(tombstone) = spent.get_mut(grant_jti) else {
            return false;
        };
        match tombstone.terminal_id.as_deref() {
            None => {
                tombstone.terminal_id = Some(terminal_id.to_string());
                true
            }
            Some(bound) => bound == terminal_id,
        }
    }

    /// The tombstone of `grant_jti`, only while it is unexpired AND the frame's
    /// source device is the one the grant was minted for. The source binding is
    /// REQUIRED on both sides and a zero clock is refused, exactly as in
    /// [`Self::resolve`], whose comments give the reasons. `None` covers every
    /// refusal so a wrong-source frame learns nothing about the jti.
    pub fn spent_for_close(
        &self,
        grant_jti: &str,
        source_device_id: Option<&str>,
        now: u64,
    ) -> Option<SpentCreateGrant> {
        if now == 0 {
            warn!(
                grant_jti,
                "remote create: close refused — this device cannot read its clock, so no \
                 grant's expiry can be evaluated"
            );
            return None;
        }
        let mut spent = self.spent.lock().ok()?;
        spent.retain(|_, tombstone| tombstone.expires_at > now);
        let tombstone = spent.get(grant_jti)?;
        let expected = tombstone.source_device_id.trim();
        match source_device_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(claimed) if !expected.is_empty() && expected.eq_ignore_ascii_case(claimed) => {
                Some(tombstone.clone())
            }
            claimed => {
                warn!(
                    grant_jti,
                    granted_source = expected,
                    frame_source = claimed.unwrap_or("<absent>"),
                    "remote create: a close's source device is not the one the grant was minted \
                     for (or either side names none at all) — refused as unknown"
                );
                None
            }
        }
    }

    /// True when this jti names a row here, expired or not. The mirror of
    /// [`RemoteAttachGrants::contains`], and used for the same kind of
    /// cross-check.
    pub fn contains(&self, grant_jti: &str) -> bool {
        self.inner
            .lock()
            .map(|map| map.contains_key(grant_jti))
            .unwrap_or(false)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn purge_expired(&self, now: u64) {
        if let Ok(mut map) = self.inner.lock() {
            map.retain(|_, g| g.expires_at > now);
        }
        if let Ok(mut spent) = self.spent.lock() {
            spent.retain(|_, tombstone| tombstone.expires_at > now);
        }
    }

    /// How many spent-jti tombstones are live — a diagnostic, and what the
    /// resurrection tests assert against.
    pub fn spent_len(&self, now: u64) -> usize {
        self.spent
            .lock()
            .map(|mut s| {
                s.retain(|_, tombstone| tombstone.expires_at > now);
                s.len()
            })
            .unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// Target role — flow control across the wire (Phase 5)
// ---------------------------------------------------------------------------

/// What one `remote_terminal_flow` frame did to a subscriber's gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowTransition {
    /// Emission to this subscriber is now withheld.
    Paused,
    /// Emission resumed; `skipped` says whether any frame was withheld while
    /// paused — when true the target owes the source a ring resync so it can
    /// splice what it missed from its last offset.
    Resumed { skipped: bool },
    /// The frame changed nothing (same state twice, or an unknown grant
    /// resuming — nothing was ever withheld from it).
    Unchanged,
}

#[derive(Debug, Default, Clone, Copy)]
struct FlowState {
    paused: bool,
    skipped: bool,
}

/// Per-remote-subscriber emission gates on the TARGET, keyed by `grant_jti`.
///
/// This is the wire-side projection of the SOURCE's `EmissionGate`
/// (`terminal/session.rs`): the hysteresis — watermarks, ack accounting — runs
/// exactly once, on the source, whose local gate decides `paused` and sends it
/// here as `remote_terminal_flow`. The target holds no second policy; it
/// mirrors the flag, withholds that subscriber's `terminal_output` frames
/// while it is set, and remembers that it did so. The PTY read on the target
/// is never touched (the shipped invariant at `session.rs` — "gate emission,
/// never pause reads"): withheld bytes are still in the target's scrollback
/// ring, which the resume-time resync replays from.
#[derive(Default)]
pub struct RemoteFlowGates {
    inner: Mutex<HashMap<String, FlowState>>,
}

impl RemoteFlowGates {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one `remote_terminal_flow {paused}` for `grant_jti`.
    pub fn set_paused(&self, grant_jti: &str, paused: bool) -> FlowTransition {
        let Ok(mut map) = self.inner.lock() else {
            return FlowTransition::Unchanged;
        };
        if paused {
            let st = map.entry(grant_jti.to_string()).or_default();
            if st.paused {
                return FlowTransition::Unchanged;
            }
            st.paused = true;
            st.skipped = false;
            FlowTransition::Paused
        } else {
            match map.remove(grant_jti) {
                Some(st) if st.paused => FlowTransition::Resumed {
                    skipped: st.skipped,
                },
                _ => FlowTransition::Unchanged,
            }
        }
    }

    /// True when emission to `grant_jti` is currently withheld.
    pub fn is_paused(&self, grant_jti: &str) -> bool {
        self.inner
            .lock()
            .map(|m| m.get(grant_jti).is_some_and(|s| s.paused))
            .unwrap_or(false)
    }

    /// Record that a frame was withheld from a paused `grant_jti`.
    pub fn note_skipped(&self, grant_jti: &str) {
        if let Ok(mut map) = self.inner.lock() {
            if let Some(st) = map.get_mut(grant_jti) {
                if st.paused {
                    st.skipped = true;
                }
            }
        }
    }

    /// Forget a subscriber's gate (its grant detached, expired or was
    /// removed).
    pub fn remove(&self, grant_jti: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(grant_jti);
        }
    }

    /// Decide whether one `terminal_output` frame for a terminal should still
    /// go to the relay on behalf of its REMOTE subscribers, given their jtis:
    /// forwarded when at least one is not paused; every paused one is marked
    /// skipped. With no remote subscriber at all the answer is `false` — the
    /// caller's web-subscriber check is the other reason to forward.
    pub fn admit_remote_output(&self, grant_jtis: &[String]) -> bool {
        if grant_jtis.is_empty() {
            return false;
        }
        let Ok(mut map) = self.inner.lock() else {
            return true;
        };
        let mut any_open = false;
        for jti in grant_jtis {
            match map.get_mut(jti) {
                Some(st) if st.paused => st.skipped = true,
                _ => any_open = true,
            }
        }
        any_open
    }
}

static FLOW_GATES: OnceLock<RemoteFlowGates> = OnceLock::new();

/// The process-wide per-subscriber flow gates (target role).
pub fn flow_gates() -> &'static RemoteFlowGates {
    FLOW_GATES.get_or_init(RemoteFlowGates::new)
}

/// How much of the target ring an attach reply ships (Phase 5, lazy
/// scrollback). The rest stays fetchable through
/// `remote_terminal_buffer {from_offset, to_offset}` and is announced to the
/// source through `ring_start_offset` on the reply.
pub const REMOTE_ATTACH_TAIL_BYTES: usize = 64 * 1024;

/// The bounded tail of a ring snapshot `(data, start_offset)`: returns the
/// tail bytes and the absolute offset of the tail's first byte.
pub fn attach_tail(data: &[u8], start_offset: u64, cap: usize) -> (&[u8], u64) {
    if data.len() <= cap {
        return (data, start_offset);
    }
    let skip = data.len() - cap;
    (&data[skip..], start_offset.saturating_add(skip as u64))
}

/// Slice a ring snapshot `(data, start_offset)` to the absolute range
/// `[from, to)`, clamped to what the ring holds. Returns the bytes and the
/// absolute offset of the first returned byte (which is `max(from, start)`,
/// or the ring end when the range lies entirely outside it).
pub fn slice_ring(
    data: &[u8],
    start_offset: u64,
    from: Option<u64>,
    to: Option<u64>,
) -> (&[u8], u64) {
    let end_offset = start_offset.saturating_add(data.len() as u64);
    let lo = from.unwrap_or(start_offset).clamp(start_offset, end_offset);
    let hi = to.unwrap_or(end_offset).clamp(lo, end_offset);
    let a = (lo - start_offset) as usize;
    let b = (hi - start_offset) as usize;
    (&data[a..b], lo)
}

static GRANTS: OnceLock<RemoteAttachGrants> = OnceLock::new();

/// The process-wide grant table.
pub fn grants() -> &'static RemoteAttachGrants {
    GRANTS.get_or_init(RemoteAttachGrants::new)
}

static CREATE_GRANTS: OnceLock<RemoteCreateGrants> = OnceLock::new();

/// The process-wide CREATE grant table — deliberately a SECOND table rather
/// than a `kind` column on the attach one. The two capabilities have disjoint
/// lifecycles (an attach row is bound and re-bound and lives to `exp`; a create
/// row is consumed by its one use) and disjoint shapes, and keeping them apart
/// is what makes `attach_grants.contains(jti)` a meaningful cross-check.
pub fn create_grants() -> &'static RemoteCreateGrants {
    CREATE_GRANTS.get_or_init(RemoteCreateGrants::new)
}

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Which capability the grant behind a `remote` block claims.
///
/// The web relay stamps `kind` from the grant's own `sub_type` — `attach_grant`
/// → [`RemoteGrantKind::Attach`], `create_grant` → [`RemoteGrantKind::Create`]
/// — and the two are NOT interchangeable here: an attach grant drives a PTY
/// the operator already opened, a create grant spawns one. Anything the relay
/// did not stamp `create` (absent, misspelled, a non-string) reads as
/// [`RemoteGrantKind::Attach`], the narrower of the two, so an unrecognised
/// value can only ever lose capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteGrantKind {
    #[default]
    Attach,
    Create,
}

impl RemoteGrantKind {
    /// The wire spelling the relay stamps.
    pub fn as_str(self) -> &'static str {
        match self {
            RemoteGrantKind::Attach => "attach",
            RemoteGrantKind::Create => "create",
        }
    }
}

/// The `remote` block the web relay attaches to a forwarded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBlock {
    pub grant_jti: String,
    pub source_device_id: Option<String>,
    pub session_id: Option<Uuid>,
    pub terminal_id: Option<String>,
    /// What the grant behind this block is for. Fails closed to
    /// [`RemoteGrantKind::Attach`] — see [`RemoteGrantKind`].
    pub kind: RemoteGrantKind,
}

/// `None` when the frame carries no `remote` block (the operator-web path);
/// `Some(Err(()))` when it carries one with no usable `grant_jti` — which is
/// refused as an unknown grant, never treated as absent.
pub fn parse_remote_block(data: &Value) -> Option<Result<RemoteBlock, ()>> {
    let block = data.get("remote")?;
    if block.is_null() {
        return None;
    }
    let Some(obj) = block.as_object() else {
        return Some(Err(()));
    };
    let grant_jti = match obj.get("grant_jti").and_then(|v| v.as_str()) {
        Some(j) if !j.trim().is_empty() => j.trim().to_string(),
        _ => return Some(Err(())),
    };
    Some(Ok(RemoteBlock {
        grant_jti,
        source_device_id: obj
            .get("source_device_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        session_id: obj
            .get("session_id")
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok()),
        terminal_id: obj
            .get("terminal_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        kind: match obj.get("kind").and_then(|v| v.as_str()).map(str::trim) {
            Some("create") => RemoteGrantKind::Create,
            _ => RemoteGrantKind::Attach,
        },
    }))
}

/// Gate one inbound target-side frame. `Ok(None)` = no `remote` block, act as
/// today. `Ok(Some(grant))` = a remote frame coord authorised for
/// `terminal_id`. `Err` = refuse, do NOT touch the terminal.
///
/// `preference` is a thunk, evaluated only when a `remote` block is present:
/// the operator-web path must not pay a settings read per keystroke.
pub fn gate_remote_frame<P: FnOnce() -> AcceptRemoteAttach>(
    grants: &RemoteAttachGrants,
    preference: P,
    data: &Value,
    terminal_id: Option<&str>,
    now: u64,
) -> Result<Option<AttachGrant>, AttachRefusal> {
    match parse_remote_block(data) {
        None => Ok(None),
        // A remote frame streams this terminal to another device: the
        // `egress_terminal_stream` switch of the tenant whose session is on
        // that terminal (every bound tenant's when none is known) is checked
        // before any grant work.
        Some(_)
            if !crate::egress::permit_or_count_session(
                crate::egress::Flow::TerminalStream,
                terminal_id.map_or(
                    crate::egress::SessionScope::Unresolved,
                    crate::egress::terminal_session_tenant,
                ),
            ) =>
        {
            Err(AttachRefusal::EgressOff)
        }
        Some(Err(())) => {
            if preference() == AcceptRemoteAttach::Off {
                Err(AttachRefusal::Disabled)
            } else {
                Err(AttachRefusal::GrantUnknown)
            }
        }
        Some(Ok(block)) => grants
            .admit(
                &block.grant_jti,
                block.source_device_id.as_deref(),
                terminal_id,
                preference(),
                now,
            )
            .map(Some),
    }
}

/// Gate a target-side `terminal_resize` / `_close` / `_buffer` frame on its
/// `remote` block. `Some(frame)` is the typed refusal to send back — the
/// caller returns it WITHOUT touching the terminal; `None` means proceed
/// (either no `remote` block — the operator-web path — or an admitted
/// grant). Pure so the "refused means untouched" ordering is testable
/// without a `TerminalManager`.
pub fn refuse_remote_frame<P: FnOnce() -> AcceptRemoteAttach>(
    grants: &RemoteAttachGrants,
    preference: P,
    data: &Value,
    terminal_id: &str,
    now: u64,
) -> Option<Value> {
    match gate_remote_frame(grants, preference, data, Some(terminal_id), now) {
        Ok(_) => None,
        Err(refusal) => {
            warn!(
                terminal_id,
                code = refusal.code(),
                msg_type = data.get("type").and_then(|v| v.as_str()).unwrap_or(""),
                "remote attach: refused frame"
            );
            Some(refusal_frame(refusal, data, Some(terminal_id)))
        }
    }
}

/// The admission half `terminal_attach` and `terminal_end` share (target
/// role), pure over the grant table and a terminal resolver: parse the
/// `remote` block (REQUIRED — a frame with none is refused
/// `remote_block_required`, because [`gate_remote_frame`] passes such frames
/// as the operator-web path; an end without one never comes this far), look the
/// grant up (source device cross-checked), and resolve the grant ROW's session —
/// never the frame's — to a local terminal through `resolve_terminal`. Binds
/// nothing.
///
/// `Ok` carries the block, the grant, and the resolver's answer: `None` when no
/// local terminal hosts that session, which each caller answers in its own
/// vocabulary (attach refuses `session_not_local`; end answers `not_found`).
/// `Err` is the exact refusal frame to send back.
///
/// `frame_type` names the frame in the `remote_block_required` message only.
fn resolve_remote_grant_session<T, P, R>(
    grants: &RemoteAttachGrants,
    preference: P,
    data: &Value,
    now: u64,
    frame_type: &str,
    resolve_terminal: R,
) -> Result<(RemoteBlock, AttachGrant, Option<(String, T)>), Value>
where
    P: FnOnce() -> AcceptRemoteAttach,
    R: FnOnce(Uuid) -> Option<(String, T)>,
{
    let request_id = data.get("request_id").cloned().unwrap_or(Value::Null);
    let block = match parse_remote_block(data) {
        Some(Ok(block)) => block,
        Some(Err(())) => return Err(refusal_frame(AttachRefusal::GrantUnknown, data, None)),
        None => {
            return Err(json!({
                "type": "error",
                "code": "remote_block_required",
                "message": format!(
                    "{frame_type} carries no remote block — a remote {frame_type} is admitted only under a coord-minted grant"
                ),
                "request_id": request_id,
                "remote": remote_echo(data),
            }));
        }
    };

    let grant = match grants.lookup(
        &block.grant_jti,
        block.source_device_id.as_deref(),
        preference(),
        now,
    ) {
        Ok(grant) => grant,
        Err(refusal) => {
            warn!(
                grant_jti = %block.grant_jti,
                code = refusal.code(),
                frame_type,
                "remote attach: {frame_type} refused"
            );
            return Err(refusal_frame(refusal, data, None));
        }
    };

    // The table row came from coord directly; the frame's session_id came
    // from the grant claim via the backend. They should agree — the table
    // wins, and a disagreement is logged.
    if let Some(named) = block.session_id {
        if named != grant.session_id {
            warn!(
                grant_jti = %block.grant_jti,
                table_session = %grant.session_id,
                frame_session = %named,
                frame_type,
                "remote attach: frame names a different session than the grant — using the grant's"
            );
        }
    }

    let resolved = resolve_terminal(grant.session_id);
    Ok((block, grant, resolved))
}

/// The decision half of `terminal_attach` (target role), pure over the grant
/// table and a terminal resolver so it is testable without a
/// `TerminalManager`. Parses the `remote` block, looks the grant up (source
/// device cross-checked), resolves the grant's session to a local terminal
/// through `resolve_terminal`, and binds the grant to it. `Ok` carries the
/// block, the grant, and whatever the resolver returned for the terminal;
/// `Err` is the exact frame to send back.
///
/// The bind goes through `reaper` ([`RemoteCreateReaper::bind_attach`]), which
/// binds and marks the terminal ever-attached under the lock a create grant's
/// close admission takes. A terminal whose create grant was already admitted to
/// close it is refused `attach_terminal_closing` and nothing is bound.
pub fn admit_terminal_attach<T, P, R>(
    grants: &RemoteAttachGrants,
    reaper: &RemoteCreateReaper,
    preference: P,
    data: &Value,
    now: u64,
    resolve_terminal: R,
) -> Result<(RemoteBlock, AttachGrant, String, T), Value>
where
    P: FnOnce() -> AcceptRemoteAttach,
    R: FnOnce(Uuid) -> Option<(String, T)>,
{
    let (block, grant, resolved) = resolve_remote_grant_session(
        grants,
        preference,
        data,
        now,
        "terminal_attach",
        resolve_terminal,
    )?;

    let Some((terminal_id, terminal)) = resolved else {
        warn!(
            grant_jti = %block.grant_jti,
            session = %grant.session_id,
            "remote attach: no local terminal hosts that coord session"
        );
        // `"type": "error"` — the SAME spelling every other refusal here
        // uses, and the reason this goes through `refusal_frame` rather than
        // a hand-built frame. `remote_terminal_error` is the
        // POST-translation type: the relay's `_route_target_error` is what
        // turns a target `"error"` into a namespaced `remote_terminal_error`
        // for the source. A target emitting the translated type directly
        // bypasses that translator, matches no routing arm, and is dropped —
        // which made `SessionNotLocal` a refusal no source could ever
        // receive. The source side's own expectation of the
        // `("remote_terminal_error", "session_not_local")` pair is INBOUND,
        // i.e. after the relay has translated this frame.
        return Err(refusal_frame(AttachRefusal::SessionNotLocal, data, None));
    };

    // The attach streams that terminal out: asked in the tenant of the session
    // on it (every bound tenant when none is known), before anything is bound.
    // The relay asks nothing before this: the request names no terminal.
    if !crate::egress::permit_or_count_session(
        crate::egress::Flow::TerminalStream,
        crate::egress::terminal_session_tenant(&terminal_id),
    ) {
        return Err(refusal_frame(AttachRefusal::EgressOff, data, None));
    }

    // Bind at first use; a re-attach must land on the same terminal. Atomic
    // with the reaper's ever-attached mark and against a create grant's close.
    match reaper.bind_attach(&terminal_id, tokio::time::Instant::now(), || {
        grants.bind(&block.grant_jti, &terminal_id)
    }) {
        Ok(true) => {}
        Ok(false) => {
            return Err(refusal_frame(
                AttachRefusal::TerminalMismatch,
                data,
                Some(&terminal_id),
            ))
        }
        Err(ClosingUnderCreateGrant) => {
            warn!(
                grant_jti = %block.grant_jti,
                terminal_id = %terminal_id,
                "remote attach: refused — the terminal's create grant was already admitted to \
                 close it"
            );
            return Err(refusal_frame(
                AttachRefusal::TerminalClosing,
                data,
                Some(&terminal_id),
            ));
        }
    }
    Ok((block, grant, terminal_id, terminal))
}

// ---------------------------------------------------------------------------
// Target role — remote END (plan
// `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 1)
// ---------------------------------------------------------------------------

/// A `terminal_end` the grant table admitted.
#[derive(Debug)]
pub enum AdmittedEnd<T> {
    /// The grant's session resolves to `terminal_id` on this device.
    Terminal {
        block: RemoteBlock,
        grant: AttachGrant,
        terminal_id: String,
        terminal: T,
    },
    /// The grant is valid but no local terminal hosts its session any more —
    /// answered `not_found` ("already gone"), not refused.
    NotLocal {
        block: RemoteBlock,
        grant: AttachGrant,
    },
}

/// The decision half of `terminal_end` (target role). The authority to END is
/// the attach grant (D3): an attach grant already admits `terminal_input`, so
/// its holder could type `/exit` today.
///
/// What this enforces, and the reviewers' target (plan Risks, "a grant for
/// session A must not end session B"):
///
/// - the terminal is resolved from the grant ROW's `session_id`, never from
///   the wire. A terminal id the frame names — top-level `terminal_id` or
///   `remote.terminal_id` — is only COMPARED against the resolved one, and a
///   disagreement is refused `attach_terminal_mismatch`;
/// - a grant already bound to a terminal (an open tab's grant) must be bound
///   to the resolved one, or it is refused the same way;
/// - a frame with no `remote` block is refused `operator_stamp_required`: the
///   owner's own end carries that stamp and is carried out before this
///   ([`crate::mcp::owner_end`]). Not `remote_block_required`, which the source's
///   operator dialog answers with a hard close of the tab;
/// - it BINDS NOTHING. A grant bound only to end a session and then answered
///   `refused` would keep `is_terminal_attached` forwarding that terminal's
///   output to a relay with no listener until the grant expired. An open
///   tab's existing binding is left as it was, which is what carries the
///   terminal's `terminal_exit` back to that tab when the end closes the PTY.
pub fn admit_terminal_end<T, P, R>(
    grants: &RemoteAttachGrants,
    preference: P,
    data: &Value,
    now: u64,
    resolve_terminal: R,
) -> Result<AdmittedEnd<T>, Value>
where
    P: FnOnce() -> AcceptRemoteAttach,
    R: FnOnce(Uuid) -> Option<(String, T)>,
{
    if parse_remote_block(data).is_none() {
        return Err(json!({
            "type": "error",
            "code": "operator_stamp_required",
            "message": "a terminal_end without a grant is taken only from the session's owner, \
                        as stamped by the web backend",
            "request_id": data.get("request_id"),
            "remote": remote_echo(data),
        }));
    }
    let (block, grant, resolved) = resolve_remote_grant_session(
        grants,
        preference,
        data,
        now,
        "terminal_end",
        resolve_terminal,
    )?;

    let named_top = data
        .get("terminal_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let named_block = block
        .terminal_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some((terminal_id, terminal)) = resolved else {
        info!(
            grant_jti = %block.grant_jti,
            session = %grant.session_id,
            "remote end: no local terminal hosts that coord session — answering not_found"
        );
        return Ok(AdmittedEnd::NotLocal { block, grant });
    };

    for named in [named_top, named_block, grant.terminal_id.as_deref()]
        .into_iter()
        .flatten()
    {
        if named != terminal_id {
            warn!(
                grant_jti = %block.grant_jti,
                session = %grant.session_id,
                resolved = %terminal_id,
                named,
                "remote end: frame or grant names a terminal other than the grant's session — refused"
            );
            return Err(refusal_frame(
                AttachRefusal::TerminalMismatch,
                data,
                Some(&terminal_id),
            ));
        }
    }

    Ok(AdmittedEnd::Terminal {
        block,
        grant,
        terminal_id,
        terminal,
    })
}

/// The decision half of `terminal_end` under a CREATE grant (target role): the
/// source closes the terminal its own grant spawned when the attach stage then
/// failed, without waiting for the attach-deadline reaper.
///
/// **An authorization rule, and deliberately narrow.** Coord cannot mint an
/// attach grant for a session it does not hold, which is the failure this
/// serves, so the authority is the spent grant's tombstone. It closes exactly
/// one terminal, and only until someone has attached to it:
///
/// - the terminal comes from the TOMBSTONE, never the wire. A terminal the frame
///   names is only compared; the top-level `terminal_id` is REQUIRED so a
///   source that lost track of its terminal cannot close one by default;
/// - no live tombstone, a different source device, or a spawn that never bound a
///   terminal all answer `remote_create_grant_unknown`, the same answer as
///   [`RemoteCreateGrants::lookup`], so a wrong-source frame learns nothing about the jti;
/// - a terminal anyone has EVER attached to is refused: it belongs to whoever
///   attached, and a create grant is not an attach grant. The check is
///   [`RemoteCreateReaper::claim_create_close`]: the reaper's fail-closed
///   ever-attached read (no row reads as attached) plus a live attach-table
///   read, and on admission it COUNTS the close in, all under the reaper's
///   lock. `admit_terminal_attach` binds under that same lock and refuses a
///   terminal with any admitted close in flight (or one a close already ended)
///   `attach_terminal_closing`, so an attach can never bind between this
///   admission and the close that follows it — the loser of that race is
///   refused cleanly whichever side it is;
/// - an attach table that cannot be read (a poisoned lock) refuses: neither
///   "not an attach jti" nor "not bound" can then be proven.
///
/// Refusals touch nothing. An admission binds and consumes nothing; its one
/// effect is the returned [`CreateCloseClaim`], which keeps the terminal
/// unattachable until the caller drops it (settled through
/// [`run_create_close`](crate::mcp::remote_create_reaper::run_create_close)),
/// so a retry after an `unknown` reply is admitted again and answered
/// `not_found` if the terminal has gone.
pub fn admit_create_grant_end<'r, P, U>(
    attach_grants: &RemoteAttachGrants,
    create_grants: &RemoteCreateGrants,
    reaper: &'r RemoteCreateReaper,
    preference: P,
    local_user_id: U,
    data: &Value,
    now: u64,
) -> Result<(RemoteBlock, CreateCloseClaim<'r>), Value>
where
    P: FnOnce() -> AcceptRemoteCreate,
    U: FnOnce() -> Option<String>,
{
    let refuse = |refusal: CreateRefusal| {
        warn!(
            grant_jti = data
                .pointer("/remote/grant_jti")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            code = refusal.code(),
            "remote create: close under a create grant refused"
        );
        create_refusal_frame(refusal, data, None)
    };
    let block = match parse_remote_block(data) {
        Some(Ok(block)) if block.kind == RemoteGrantKind::Create => block,
        _ => return Err(refuse(CreateRefusal::GrantRequired)),
    };
    let preference = preference();
    if preference == AcceptRemoteCreate::Off {
        return Err(refuse(CreateRefusal::Disabled));
    }
    match attach_grants.try_contains(&block.grant_jti) {
        Ok(false) => {}
        Ok(true) => return Err(refuse(CreateRefusal::GrantRequired)),
        // Unreadable: whether this jti is an attach grant cannot be proven.
        Err(()) => return Err(refuse(CreateRefusal::GrantUnknown)),
    }
    let tombstone = create_grants
        .spent_for_close(&block.grant_jti, block.source_device_id.as_deref(), now)
        .ok_or_else(|| refuse(CreateRefusal::GrantUnknown))?;
    let terminal_id = tombstone
        .terminal_id
        .clone()
        .ok_or_else(|| refuse(CreateRefusal::GrantUnknown))?;
    if preference == AcceptRemoteCreate::SameUser
        && !source_user_matches(&tombstone.source_user_id, local_user_id().as_deref())
    {
        return Err(refuse(CreateRefusal::SourceUserNotAllowed));
    }
    let named_top = data
        .get("terminal_id")
        .and_then(|v| v.as_str())
        .map(str::trim);
    let named_block = block.terminal_id.as_deref().map(str::trim);
    if named_top != Some(terminal_id.as_str())
        || named_block.is_some_and(|named| named != terminal_id)
    {
        return Err(refuse(CreateRefusal::CloseTerminalMismatch));
    }
    let Some(claim) = reaper.claim_create_close(&terminal_id, || {
        attach_grants.try_any_bound_to(&terminal_id, now)
    }) else {
        return Err(refuse(CreateRefusal::CloseAttached));
    };
    Ok((block, claim))
}

/// The outcome vocabulary of a remote end — the wire spelling on
/// `terminal_ended` / `remote_terminal_ended`, and the source command's typed
/// result. `Unknown` is never rendered as ended: a timeout, a transport
/// failure and a close whose effect was not observed all land there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndOutcome {
    Ended,
    Refused,
    StillRunning,
    Unknown,
    NotFound,
}

impl EndOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            EndOutcome::Ended => "ended",
            EndOutcome::Refused => "refused",
            EndOutcome::StillRunning => "still_running",
            EndOutcome::Unknown => "unknown",
            EndOutcome::NotFound => "not_found",
        }
    }

    /// Parse the wire spelling. Anything unrecognised is `Unknown` — a peer
    /// speaking a newer vocabulary must never be read as `ended`.
    pub fn parse(raw: &str) -> Self {
        match raw.trim() {
            "ended" => EndOutcome::Ended,
            "refused" => EndOutcome::Refused,
            "still_running" => EndOutcome::StillRunning,
            "not_found" => EndOutcome::NotFound,
            _ => EndOutcome::Unknown,
        }
    }
}

/// What a remote end did: the outcome, HOW it ended (`via`: `graceful`,
/// `no_live_claude`, `force`), and why it did not (`reason`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndVerdict {
    pub outcome: EndOutcome,
    pub via: Option<String>,
    pub reason: Option<String>,
}

impl EndVerdict {
    fn new(outcome: EndOutcome, via: Option<&str>, reason: Option<String>) -> Self {
        Self {
            outcome,
            via: via.map(str::to_string),
            reason,
        }
    }
}

/// The next step after `graceful_exit` answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GracefulEndStep {
    /// Final — reply with this.
    Verdict(EndVerdict),
    /// `NoLiveClaude`: a bare shell. Close the PTY and answer from the close
    /// (D5) — the graceful protection guards an in-flight Claude turn or an
    /// unsent draft, and with no Claude there is neither.
    CloseBareShell,
}

fn pids(p: &[u32]) -> String {
    p.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// Map `TerminalManager::graceful_exit`'s answer EXPLICITLY, one arm per
/// variant (plan Phase 1 table). A variant added later does not compile until
/// it is mapped here.
pub fn graceful_end_step(
    result: &Result<crate::terminal::graceful_exit::GracefulExitOutcome, String>,
) -> GracefulEndStep {
    use crate::terminal::graceful_exit::GracefulExitOutcome as G;
    let refused = |reason: String| {
        GracefulEndStep::Verdict(EndVerdict::new(EndOutcome::Refused, None, Some(reason)))
    };
    match result {
        Ok(G::Exited { .. }) => {
            GracefulEndStep::Verdict(EndVerdict::new(EndOutcome::Ended, Some("graceful"), None))
        }
        Ok(G::NoLiveClaude) => GracefulEndStep::CloseBareShell,
        Ok(G::ExitStuck {
            waited_ms,
            claude_pids,
            last_probe_unreadable,
        }) => GracefulEndStep::Verdict(EndVerdict::new(
            EndOutcome::StillRunning,
            None,
            Some(format!(
                "exit_stuck: claude (pids {}) still alive after {waited_ms} ms{} — nothing was \
                 killed",
                pids(claude_pids),
                if *last_probe_unreadable {
                    "; the last probe could not read the process table"
                } else {
                    ""
                }
            )),
        )),
        Ok(G::Refused { reason, .. }) => refused(format!("refused: {reason}")),
        // R0a: a live `claude` is in the pane and a relay end carries no close
        // authority (only the closer and a person's order mint one), so the primitive
        // refused before typing anything. NOT `CloseBareShell`: the pane holds
        // a live session, so the bare-shell close must never follow.
        Ok(G::NoCloseAuthority { claude_pids }) => refused(format!(
            "no_close_authority: a graceful end needs a close authority, which this door \
             does not have; the session was left running (live \
             claude pids {}, nothing typed)",
            pids(claude_pids)
        )),
        Ok(G::CloseRefused { reason, .. }) => refused(format!("close_refused: {reason}")),
        Ok(G::WriteFailed { error, .. }) => refused(format!("write_failed: {error}")),
        Ok(G::ProbeUnavailable { detail }) => refused(format!("probe_unavailable: {detail}")),
        Ok(G::CloseOutcomeUnknown { detail, .. }) => GracefulEndStep::Verdict(EndVerdict::new(
            EndOutcome::Unknown,
            None,
            Some(format!("close_outcome_unknown: {detail}")),
        )),
        Err(e) => GracefulEndStep::Verdict(close_failure_verdict(e)),
    }
}

/// A `TerminalManager` "not found" error is `not_found`; any other failure to
/// act is `unknown` — nothing observed that the terminal is gone.
fn close_failure_verdict(e: &str) -> EndVerdict {
    if e.contains("not found") {
        EndVerdict::new(EndOutcome::NotFound, None, Some(e.to_string()))
    } else {
        EndVerdict::new(EndOutcome::Unknown, None, Some(e.to_string()))
    }
}

/// Map a `tm.close` result: `Ok` is `ended` via `via`.
pub fn close_verdict(result: Result<(), String>, via: &str) -> EndVerdict {
    match result {
        Ok(()) => EndVerdict::new(EndOutcome::Ended, Some(via), None),
        Err(e) => close_failure_verdict(&e),
    }
}

/// Run a remote end against injected effects, so the ordering ("a refused
/// graceful exit never reaches the close"; "force never types `/exit`") is
/// testable without a PTY. `graceful` is `TerminalManager::graceful_exit`,
/// `close` is `tm.close`; each runs at most once.
pub async fn execute_terminal_end<G, GF, C, CF>(force: bool, graceful: G, close: C) -> EndVerdict
where
    G: FnOnce() -> GF,
    GF: std::future::Future<
        Output = Result<crate::terminal::graceful_exit::GracefulExitOutcome, String>,
    >,
    C: FnOnce() -> CF,
    CF: std::future::Future<Output = Result<(), String>>,
{
    if force {
        return close_verdict(close().await, "force");
    }
    match graceful_end_step(&graceful().await) {
        GracefulEndStep::Verdict(v) => v,
        GracefulEndStep::CloseBareShell => close_verdict(close().await, "no_live_claude"),
    }
}

/// The `reason` a second concurrent `terminal_end` on one terminal answers with.
pub const END_ALREADY_RUNNING: &str = "end_already_running";

/// Per-terminal single-flight for `terminal_end` (TARGET role).
///
/// Each `terminal_end` runs in its own task (`runs_off_read_loop`), so two ends
/// for one terminal — a double click, a retry after a source-side timeout, a
/// bulk close overlapping a tab's own end — would otherwise drive two
/// `graceful_exit`s (two `/exit`s typed, two deadlines, two closes racing) at
/// the same PTY. The second is answered `refused` / [`END_ALREADY_RUNNING`]
/// instead, and never starts a driver. The slot is held by an
/// [`EndSlotGuard`], so it is released on every path the first end leaves by
/// — reply, error, and panic unwinding alike.
#[derive(Debug, Default)]
pub struct EndSlots {
    running: Mutex<std::collections::HashSet<String>>,
}

/// Holds one terminal's end slot; dropping it frees the slot.
#[derive(Debug)]
pub struct EndSlotGuard<'a> {
    slots: &'a EndSlots,
    terminal_id: String,
}

impl EndSlots {
    fn running(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        // A panic while the set was held cannot leave it half-written (every
        // mutation is one insert/remove), so a poisoned lock is still sound.
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Take `terminal_id`'s slot, or `None` when an end already holds it.
    pub fn try_acquire(&self, terminal_id: &str) -> Option<EndSlotGuard<'_>> {
        if !self.running().insert(terminal_id.to_string()) {
            return None;
        }
        Some(EndSlotGuard {
            slots: self,
            terminal_id: terminal_id.to_string(),
        })
    }

    /// Whether an end currently holds `terminal_id`'s slot.
    pub fn is_running(&self, terminal_id: &str) -> bool {
        self.running().contains(terminal_id)
    }
}

impl Drop for EndSlotGuard<'_> {
    fn drop(&mut self) {
        self.slots.running().remove(&self.terminal_id);
    }
}

/// The process-wide end slots `handle_terminal_end` single-flights through.
pub fn end_slots() -> &'static EndSlots {
    static SLOTS: OnceLock<EndSlots> = OnceLock::new();
    SLOTS.get_or_init(EndSlots::default)
}

/// Run `drive` (the end's driver — `execute_terminal_end`) only if no other
/// end holds `terminal_id`'s slot; otherwise answer `refused` /
/// [`END_ALREADY_RUNNING`] without calling it. The slot is held across the
/// whole `drive` future and freed by the guard however it finishes.
pub async fn single_flight_end<D, DF>(slots: &EndSlots, terminal_id: &str, drive: D) -> EndVerdict
where
    D: FnOnce() -> DF,
    DF: std::future::Future<Output = EndVerdict>,
{
    let Some(_slot) = slots.try_acquire(terminal_id) else {
        return EndVerdict::new(
            EndOutcome::Refused,
            None,
            Some(format!(
                "{END_ALREADY_RUNNING}: an end for terminal {terminal_id} is already running \
                 on this device"
            )),
        );
    };
    drive().await
}

/// The target's `terminal_ended` reply. Echoes the frame's `request_id` and
/// `remote` block (plus a top-level `grant_jti`) — the keys the relay
/// correlates a target reply by, exactly as `terminal_attached` carries them.
pub fn terminal_ended_frame(
    data: &Value,
    session_id: Option<Uuid>,
    terminal_id: Option<&str>,
    verdict: &EndVerdict,
) -> Value {
    let remote = remote_echo(data);
    let mut frame = json!({
        "type": "terminal_ended",
        "request_id": data.get("request_id").cloned().unwrap_or(Value::Null),
        "session_id": session_id.map(|s| s.to_string()),
        "terminal_id": terminal_id,
        "outcome": verdict.outcome.as_str(),
        "grant_jti": remote["grant_jti"].clone(),
        "remote": remote,
    });
    if let Some(via) = &verdict.via {
        frame["via"] = json!(via);
    }
    if let Some(reason) = &verdict.reason {
        frame["reason"] = json!(reason);
    }
    frame
}

/// The `remote` echo the backend routes a target-side reply by: the frame's
/// own `source_device_id` + `grant_jti` (whatever it carried — a malformed
/// block echoes nulls, which the backend cannot route but can log).
pub fn remote_echo(data: &Value) -> Value {
    let block = data.get("remote").and_then(|r| r.as_object());
    let pick = |k: &str| {
        block
            .and_then(|b| b.get(k))
            .and_then(|v| v.as_str())
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null)
    };
    json!({
        "source_device_id": pick("source_device_id"),
        "grant_jti": pick("grant_jti"),
    })
}

/// The typed refusal frame the target sends back for `data`. Echoes the
/// frame's `request_id`, `terminal_id` (as resolved by the caller), and its
/// `remote {source_device_id, grant_jti}` block plus a top-level `grant_jti`
/// — the keys the web relay routes a remote-only reply by.
pub fn refusal_frame(refusal: AttachRefusal, data: &Value, terminal_id: Option<&str>) -> Value {
    let remote = remote_echo(data);
    json!({
        "type": "error",
        "code": refusal.code(),
        "message": refusal.message(),
        "request_id": data.get("request_id").cloned().unwrap_or(Value::Null),
        "terminal_id": terminal_id,
        "grant_jti": remote["grant_jti"].clone(),
        "remote": remote,
    })
}

// ---------------------------------------------------------------------------
// Target role — remote CREATE (plan
// `2026-09-11-headless-runner-parity-from-a-headed-runner`, D2)
// ---------------------------------------------------------------------------

/// **D2, in one sentence: the TARGET chooses the working directory.**
///
/// A remote `terminal_create` spawns a PTY on THIS machine and can allocate a
/// worktree and take a coord claim, so neither the directory nor the repo may
/// come off the wire. The caller may express a PREFERENCE; this device answers
/// it out of its own configuration ([`CreateTargets`], built from
/// `settings.remote_create`), and a preference that is not a member of that
/// set is REFUSED — never quietly redirected to something else, because a
/// silent redirect teaches a caller that its value was honoured.
///
/// Concretely, the value this device spawns in is ALWAYS a string that came
/// out of [`CreateTargets`]; a caller-supplied string is only ever compared,
/// never used. That is what makes path trickery (`..`, a symlink, a differing
/// spelling of the same directory) uninteresting here: the worst a matching
/// string can achieve is the directory the operator already listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateRoot {
    /// The label a caller may name in `working_dir_key`.
    pub key: String,
    /// The directory this device actually spawns in.
    pub path: String,
}

/// What this device is willing to spawn a remote terminal in, and under which
/// edit intents. Resolved on the target, per create.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateTargets {
    /// In order; the FIRST is what a create naming no directory lands in.
    /// Empty means this device resolved nowhere to spawn — a refusal, not a
    /// fallback to the process cwd.
    pub roots: Vec<CreateRoot>,
    /// The `intent_repo` values a remote create may declare. Empty means NONE.
    pub repos: Vec<String>,
}

impl CreateTargets {
    pub fn keys(&self) -> Vec<String> {
        self.roots.iter().map(|r| r.key.clone()).collect()
    }
}

/// Why a remote `terminal_create` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateRefusal {
    Disabled,
    GrantRequired,
    /// This device holds no live create grant with that jti — including the
    /// case where it holds one minted for a DIFFERENT source device, which
    /// answers the same code deliberately (see [`RemoteCreateGrants::lookup`]).
    /// **The refusal the relay-trust hole became.** Reaching it means the relay
    /// forwarded a `terminal_create` whose grant coord never told this device
    /// about; before Phase 3b that frame spawned a PTY.
    GrantUnknown,
    /// The jti is one coord minted for this device, and it has expired.
    GrantExpired,
    NoTargetDirectory,
    WorkingDirNotAllowed,
    IntentRepoNotAllowed,
    /// A declared edit sibling is not on this device's `allowed_intent_repos`,
    /// the value is not an array of repo names, or a GRANTED create declared
    /// one at all (no grant names an edit sibling). Plan
    /// `2026-10-10-a-session-cannot-declare-the-sibling-it-will-edit-so-the-store-override-hides-its-edits`.
    EditSiblingNotAllowed,
    /// The device's own `accept_remote_create` dial reads `same_user`, and the
    /// grant's source user is not this device's paired user — or is not
    /// knowable at all. The LOCAL half of a three-valued dial coord also
    /// enforces at the mint: without this the target could only tell `off`
    /// from not-`off`, so an operator narrowing `tenant` -> `same_user` while
    /// coord was unreachable changed nothing this device enforced.
    SourceUserNotAllowed,
    /// A close under a create grant, for a terminal someone has attached to.
    /// The create grant's authority over its terminal ends at the first attach.
    CloseAttached,
    /// A close under a create grant whose frame names no terminal, or one other
    /// than the terminal this jti created.
    CloseTerminalMismatch,
}

impl CreateRefusal {
    pub fn code(self) -> &'static str {
        match self {
            CreateRefusal::Disabled => "remote_create_disabled",
            CreateRefusal::GrantRequired => "remote_create_grant_required",
            CreateRefusal::GrantUnknown => "remote_create_grant_unknown",
            CreateRefusal::GrantExpired => "remote_create_grant_expired",
            CreateRefusal::NoTargetDirectory => "remote_create_no_target_directory",
            CreateRefusal::WorkingDirNotAllowed => "remote_create_working_dir_not_allowed",
            CreateRefusal::IntentRepoNotAllowed => "remote_create_intent_repo_not_allowed",
            CreateRefusal::EditSiblingNotAllowed => "remote_create_edit_sibling_not_allowed",
            CreateRefusal::SourceUserNotAllowed => "remote_create_source_user_not_allowed",
            CreateRefusal::CloseAttached => "remote_create_close_attached",
            CreateRefusal::CloseTerminalMismatch => "remote_create_close_terminal_mismatch",
        }
    }

    /// The refusal text. [`CreateRefusal::Disabled`] NAMES the preference and
    /// says how to turn it on: the default is `off`, so without that sentence
    /// the first thing every operator meets reads as a bug rather than as a
    /// decision.
    pub fn message(self) -> &'static str {
        match self {
            CreateRefusal::Disabled => {
                "this device does not accept remote terminal creation — it is off by default; \
                 set `remote_create.accept_remote_create` to `same_user` or `tenant` in the \
                 runner's settings.json to allow it"
            }
            CreateRefusal::GrantRequired => {
                "terminal_create is admitted only under a coord-minted CREATE grant — an attach \
                 grant does not authorise spawning a terminal"
            }
            CreateRefusal::GrantUnknown => {
                "no live create grant with that jti on this device — coord did not tell this \
                 device about it, and this device does not take the relay's word for a grant"
            }
            CreateRefusal::GrantExpired => "the create grant has expired",
            CreateRefusal::NoTargetDirectory => {
                "this device resolved no directory to spawn a remote terminal in — list one in \
                 `remote_create.allowed_working_dirs`, or set `paths.workspace_root`"
            }
            CreateRefusal::WorkingDirNotAllowed => {
                "the requested working directory is not one this device offers for remote \
                 creation — name one of `allowed_working_dir_keys`"
            }
            CreateRefusal::IntentRepoNotAllowed => {
                "the requested intent_repo is not one this device offers for remote creation — \
                 list it in `remote_create.allowed_intent_repos`"
            }
            CreateRefusal::EditSiblingNotAllowed => {
                "edit_siblings must be an array naming only repos this device offers for remote \
                 creation (`remote_create.allowed_intent_repos`), and a create admitted under a \
                 grant may declare none — no grant names an edit sibling"
            }
            CreateRefusal::SourceUserNotAllowed => {
                "this device accepts remote terminal creation only from its OWN user \
                 (`remote_create.accept_remote_create` is `same_user`), and the grant behind \
                 this frame was not minted for that user — or names no user at all"
            }
            CreateRefusal::CloseAttached => {
                "this terminal has been attached, so its create grant can no longer close it — \
                 ending it takes an attach grant"
            }
            CreateRefusal::CloseTerminalMismatch => {
                "a create grant closes only the terminal it created, and this frame names no \
                 terminal or a different one"
            }
        }
    }
}

/// Normalize a directory string for COMPARISON only: trim, `\` → `/`, drop a
/// trailing separator. Never used to build the path that is spawned in.
fn normalize_dir(raw: &str) -> String {
    let unified = raw.trim().replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    if trimmed.is_empty() {
        unified
    } else {
        trimmed.to_string()
    }
}

/// Resolve the directory a remote create spawns in — always one of
/// `targets.roots`, never the caller's string.
///
/// - No preference → the first root (this device's default).
/// - `working_dir_key` → exact key match, else [`CreateRefusal::WorkingDirNotAllowed`].
/// - `working_dir` → admitted only when it normalizes to a root's own path,
///   and even then the ROOT's spelling is returned. A `..` segment is refused
///   outright rather than resolved.
///
/// `working_dir_key` wins when both are present; they cannot disagree
/// usefully, and preferring the label keeps the path form from becoming the
/// interesting one.
pub fn resolve_create_working_dir(
    targets: &CreateTargets,
    requested_key: Option<&str>,
    requested_dir: Option<&str>,
) -> Result<String, CreateRefusal> {
    let Some(default_root) = targets.roots.first() else {
        return Err(CreateRefusal::NoTargetDirectory);
    };
    if let Some(key) = requested_key.map(str::trim).filter(|k| !k.is_empty()) {
        return targets
            .roots
            .iter()
            .find(|r| r.key.trim() == key)
            .map(|r| r.path.clone())
            .ok_or(CreateRefusal::WorkingDirNotAllowed);
    }
    if let Some(dir) = requested_dir.map(str::trim).filter(|d| !d.is_empty()) {
        let wanted = normalize_dir(dir);
        if wanted.split('/').any(|seg| seg == "..") {
            return Err(CreateRefusal::WorkingDirNotAllowed);
        }
        return targets
            .roots
            .iter()
            .find(|r| normalize_dir(&r.path) == wanted)
            .map(|r| r.path.clone())
            .ok_or(CreateRefusal::WorkingDirNotAllowed);
    }
    Ok(default_root.path.clone())
}

/// Resolve the directory a RELAY-delivered create with **no grant** spawns in.
///
/// The operator-web / mobile arm of `terminal_create` reaches the same relay
/// socket as a remote create and used to honour `data["working_dir"]`
/// VERBATIM — so the entire grant gate was opt-in by a marker the untrusted
/// party stamps: omit the `remote` block and a relay frame bought a PTY at any
/// path on the box (review finding 1, scenario A). The target decides here
/// too; what differs from [`resolve_create_working_dir`] is only the
/// no-preference arm:
///
/// * neither `working_dir_key` nor `working_dir` → **`Ok(None)`, always**,
///   meaning "the runner's own default". The caller asked for nothing, so
///   nothing about this device's remote-create configuration is applied to it:
///   the mobile client (`createSession()` takes no working dir) lands exactly
///   where it landed before any of this existed.
/// * a NAMED directory → exactly [`resolve_create_working_dir`]'s rule: it
///   must be one this device offers, and the ROOT's spelling is what is
///   returned. With no roots configured that is
///   [`CreateRefusal::NoTargetDirectory`] — a caller naming a directory on a
///   device that offers none is refused rather than obeyed.
///
/// **The no-preference arm returned the first configured root for one review
/// round, and that was a regression, not a hardening** (review round 2,
/// finding 2). Two things followed from substituting a directory nobody asked
/// for. `backend_relay`'s blockless arm derives `intent_repo` FROM
/// `working_dir`, and `canonical_paths::repo_slug_for_path` matches any path
/// under `<workspace-root>/<repo>` — so an operator whose first
/// `remote_create.allowed_working_dirs` entry is a checkout (the natural
/// config) silently allocated a worktree and took a coord claim for every
/// mobile terminal anyone opened, under `QONTINUI_AGENT_WORKTREE_MODE`. And
/// unconditionally, the mobile terminal's cwd moved off this runner's own
/// default onto remote-create config it has nothing to do with. A blockless
/// frame still cannot CHOOSE a directory — that is the named arm's job, and it
/// is unchanged.
pub fn resolve_relay_working_dir(
    targets: &CreateTargets,
    requested_key: Option<&str>,
    requested_dir: Option<&str>,
) -> Result<Option<String>, CreateRefusal> {
    let named = requested_key.map(str::trim).is_some_and(|k| !k.is_empty())
        || requested_dir.map(str::trim).is_some_and(|d| !d.is_empty());
    if !named {
        return Ok(None);
    }
    resolve_create_working_dir(targets, requested_key, requested_dir).map(Some)
}

/// The spawn parameters a RELAY-delivered `terminal_create` with **no grant**
/// is allowed to choose — which is: none of them, freely.
///
/// The twin of [`AdmittedCreate`] for the ungated arm. Same shape for the same
/// reason: the handler must have no second source for any of these, or the
/// resolution here becomes advisory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RelayCreate {
    /// `None` = the runner's own default (this device offers no roots).
    pub working_dir: Option<String>,
    pub intent_repo: Option<String>,
    /// **Always `None`, and it is a field rather than an omission so a test can
    /// pin it.**
    ///
    /// `agent_session_id` is folded into a coord claim's OWNER TOKEN, so
    /// honouring the frame's copy let a relay take a claim in a named agent
    /// session's name (review finding 1, scenario A). Nothing on the web side
    /// has ever sent the key on a `terminal_create` — neither
    /// `runner_terminal_ws.py` nor the mobile client — so what it bought was
    /// exactly the impersonation. The local Tauri command and the loopback HTTP
    /// route, whose callers ARE the initiator, still read it.
    pub agent_session_id: Option<Uuid>,
    /// The repos the session will EDIT beside `intent_repo` (plan
    /// `2026-10-10-a-session-cannot-declare-the-sibling-it-will-edit-so-the-store-override-hides-its-edits`).
    /// Each one is REQUESTED in the allocate too (another worktree, another
    /// coord claim), so it resolves through the SAME device-owned
    /// `allowed_intent_repos` an `intent_repo` does — empty by default, so a
    /// relay frame declares none unless this device offers it.
    pub edit_siblings: Vec<String>,
}

/// Gate one inbound `terminal_create` that carries **no `remote` block**.
///
/// This is the arm review finding 1 (scenario A) is about. `terminal_create`
/// reaches the runner only over the backend relay, and the gate in
/// [`admit_terminal_create`] engages only when the caller volunteers a block —
/// so the relay could simply omit it and reach a path that honoured
/// `working_dir`, `intent_repo` (worktree + coord claim) and
/// `agent_session_id` (claim owner token) VERBATIM: no grant, no preference
/// check, no allowlist, a PTY at `/`.
///
/// The gate cannot be made unconditional without deleting the mobile terminal
/// feature, which reaches this same socket and cannot present a grant (coord
/// mints create grants for DEVICES, and a mobile client is not one). So what
/// this restores instead is the property the grant gate exists for — **the
/// target decides the spawn parameters, not the caller** — on both arms:
///
/// * `working_dir` / `working_dir_key` resolve through the device's own roots
///   ([`resolve_relay_working_dir`]), so a frame can only ask for a directory
///   this device offers. The mobile client sends none, which is the arm that
///   still gets this device's default.
/// * `intent_repo` resolves through the device's own `allowed_intent_repos`,
///   empty by default — so declaring one, which allocates a worktree AND takes
///   a coord claim, is opt-in per device rather than per frame.
/// * `agent_session_id` is not read at all. See [`RelayCreate`].
pub fn resolve_relay_create(targets: &CreateTargets, data: &Value) -> Result<RelayCreate, Value> {
    let requested_key = data.get("working_dir_key").and_then(|v| v.as_str());
    let requested_dir = data.get("working_dir").and_then(|v| v.as_str());
    let working_dir =
        resolve_relay_working_dir(targets, requested_key, requested_dir).map_err(|refusal| {
            warn!(
                code = refusal.code(),
                requested_key = requested_key.unwrap_or(""),
                requested_dir = requested_dir.unwrap_or(""),
                "relay create: refused the requested working directory — a frame with no grant \
                 may only name a directory this device offers"
            );
            create_refusal_frame(refusal, data, Some(targets))
        })?;

    let requested_repo = data.get("intent_repo").and_then(|v| v.as_str());
    let intent_repo = resolve_create_intent_repo(targets, requested_repo).map_err(|refusal| {
        warn!(
            code = refusal.code(),
            requested_repo = requested_repo.unwrap_or(""),
            "relay create: refused the requested intent_repo — a frame with no grant may only \
             name a repo this device offers"
        );
        create_refusal_frame(refusal, data, Some(targets))
    })?;

    let edit_siblings = resolve_create_edit_siblings(targets, data).map_err(|refusal| {
        warn!(
            code = refusal.code(),
            "relay create: refused the requested edit_siblings — a frame with no grant may only \
             name repos this device offers"
        );
        create_refusal_frame(refusal, data, Some(targets))
    })?;

    Ok(RelayCreate {
        working_dir,
        intent_repo,
        agent_session_id: None,
        edit_siblings,
    })
}

/// The edit siblings a relay frame declares (`edit_siblings`, or
/// `editSiblings`), each resolved against this device's `allowed_intent_repos`
/// exactly as [`resolve_create_intent_repo`] resolves `intent_repo` — an edit
/// sibling is requested in the allocate, so it allocates a worktree and takes a
/// claim just as the intent repo does. Absent, `null` or `[]` declares none. A
/// value that is not an array of strings is refused rather than ignored.
pub fn resolve_create_edit_siblings(
    targets: &CreateTargets,
    data: &Value,
) -> Result<Vec<String>, CreateRefusal> {
    let declared: Vec<&Value> = EDIT_SIBLING_KEYS
        .iter()
        .filter_map(|k| data.get(*k))
        .filter(|v| !v.is_null())
        .collect();
    let items: Vec<&Value> = match declared.as_slice() {
        [] => return Ok(Vec::new()),
        // Both spellings at once is ambiguous; refuse rather than pick one.
        [raw] => raw
            .as_array()
            .ok_or(CreateRefusal::EditSiblingNotAllowed)?
            .iter()
            .collect(),
        _ => return Err(CreateRefusal::EditSiblingNotAllowed),
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let requested = item
            .as_str()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .ok_or(CreateRefusal::EditSiblingNotAllowed)?;
        let offered = targets
            .repos
            .iter()
            .find(|r| r.trim() == requested)
            .ok_or(CreateRefusal::EditSiblingNotAllowed)?;
        out.push(offered.clone());
    }
    Ok(out)
}

/// The two wire spellings of a frame's edit siblings.
const EDIT_SIBLING_KEYS: [&str; 2] = ["edit_siblings", "editSiblings"];

/// Whether a frame declares any edit sibling at all, under either spelling. A
/// REMOTE (granted) create is refused when it does: the grant answers every
/// spawn parameter, and no grant names an edit sibling.
pub fn frame_declares_edit_siblings(data: &Value) -> bool {
    EDIT_SIBLING_KEYS
        .iter()
        .filter_map(|k| data.get(*k))
        .any(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
}

/// The refusal for a frame carrying a `remote` block (a GRANTED create) that
/// also declares edit siblings — decided BEFORE the grant gate, so the refusal
/// spends no create grant. `None` for every other frame.
pub fn granted_create_edit_sibling_refusal(data: &Value) -> Option<Value> {
    let granted = data.get("remote").is_some_and(|b| !b.is_null());
    (granted && frame_declares_edit_siblings(data))
        .then(|| create_refusal_frame(CreateRefusal::EditSiblingNotAllowed, data, None))
}

/// Resolve a remote create's `intent_repo` against this device's allowlist.
/// `Ok(None)` = none declared (and none is DERIVED for a remote create — the
/// local path's `working_dir`-derived intent is deliberately not reachable
/// from the wire, or an allowlisted directory that happens to be a checkout
/// would allocate a worktree nobody asked for).
pub fn resolve_create_intent_repo(
    targets: &CreateTargets,
    requested: Option<&str>,
) -> Result<Option<String>, CreateRefusal> {
    let Some(requested) = requested.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    targets
        .repos
        .iter()
        .find(|r| r.trim() == requested)
        .cloned()
        .map(Some)
        .ok_or(CreateRefusal::IntentRepoNotAllowed)
}

/// A remote create this device admitted: the block it came under, and the
/// TARGET-RESOLVED spawn parameters the handler must use in place of anything
/// the frame carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedCreate {
    pub block: RemoteBlock,
    pub working_dir: String,
    pub intent_repo: Option<String>,
}

/// The typed refusal frame for a remote create. Carries the allowlist the
/// caller missed (keys and repos), so a source can offer the operator a choice
/// instead of guessing paths.
pub fn create_refusal_frame(
    refusal: CreateRefusal,
    data: &Value,
    targets: Option<&CreateTargets>,
) -> Value {
    let remote = remote_echo(data);
    let mut frame = json!({
        "type": "error",
        "code": refusal.code(),
        "message": refusal.message(),
        "request_id": data.get("request_id").cloned().unwrap_or(Value::Null),
        "grant_jti": remote["grant_jti"].clone(),
        "remote": remote,
    });
    if let Some(targets) = targets {
        frame["allowed_working_dir_keys"] = json!(targets.keys());
        frame["allowed_intent_repos"] = json!(targets.repos);
    }
    frame
}

/// The `same_user` arm of `accept_remote_create`. An unknown on either side is a
/// refusal rather than a skip: an unknowable identity is not a matching one.
fn source_user_matches(granted: &str, local: Option<&str>) -> bool {
    let granted = granted.trim();
    let local = local.unwrap_or_default().trim();
    !granted.is_empty() && !local.is_empty() && granted.eq_ignore_ascii_case(local)
}

/// Gate one inbound `terminal_create`.
///
/// `Ok(None)` — the frame carries no `remote` block: the operator-web / mobile
/// path, untouched, caller-chosen `working_dir` and all. `Ok(Some(admitted))`
/// — a remote create this device authorises, whose `working_dir` and
/// `intent_repo` the caller did NOT choose. `Err(frame)` — the typed refusal
/// to send back, having touched no terminal.
///
/// Order: block → kind → preference → attach-table cross-check → **this
/// device's own create-grant table** → directory → repo.
///
/// The kind check is first among the refusals because it closes the hole the
/// gate was first written for: `terminal_create` used to be reachable by
/// anything holding an ATTACH grant. The create-grant lookup is the Phase 3b
/// addition and closes the deeper one: every check above it reads fields the
/// RELAY stamped, so together they only ever established *"the relay says a
/// create grant backs this"*. [`RemoteCreateGrants::consume`] asks a table this
/// device built from COORD's own directive and catch-up poll, so a frame whose
/// jti coord never minted for this device is refused however the relay stamped
/// it — which is the property a relay bug or compromise must not be able to
/// spend.
///
/// It is ALSO where the grant is spent — but at the END, not at that lookup:
/// see the two comments in the body. One grant buys one spawn, and no refusal
/// burns one.
pub fn admit_terminal_create<P, T, U>(
    attach_grants: &RemoteAttachGrants,
    create_grants: &RemoteCreateGrants,
    preference: P,
    local_user_id: U,
    targets: T,
    data: &Value,
    now: u64,
) -> Result<Option<AdmittedCreate>, Value>
where
    P: FnOnce() -> AcceptRemoteCreate,
    U: FnOnce() -> Option<String>,
    T: FnOnce() -> CreateTargets,
{
    let block = match parse_remote_block(data) {
        None => return Ok(None),
        Some(Err(())) => {
            return Err(create_refusal_frame(
                CreateRefusal::GrantRequired,
                data,
                None,
            ))
        }
        Some(Ok(block)) => block,
    };

    if block.kind != RemoteGrantKind::Create {
        warn!(
            grant_jti = %block.grant_jti,
            kind = block.kind.as_str(),
            "remote create: refused — the grant behind this frame is not a create grant"
        );
        return Err(create_refusal_frame(
            CreateRefusal::GrantRequired,
            data,
            None,
        ));
    }

    // Read ONCE: the `same_user` arm below needs the same value, and a dial
    // that could change between the two reads would be enforced as `tenant` by
    // one check and `same_user` by the other.
    let preference = preference();
    if preference == AcceptRemoteCreate::Off {
        warn!(
            grant_jti = %block.grant_jti,
            "remote create: refused — accept_remote_create is off on this device"
        );
        return Err(create_refusal_frame(CreateRefusal::Disabled, data, None));
    }

    // A jti coord minted as an ATTACH grant, presented as a create. The relay
    // verifies `sub_type` itself, so this fires only on a broker defect or a
    // forged block — which is exactly when the PTY owner's own check is the
    // one that matters.
    if attach_grants.contains(&block.grant_jti) {
        warn!(
            grant_jti = %block.grant_jti,
            "remote create: refused — this jti is an ATTACH grant on this device"
        );
        return Err(create_refusal_frame(
            CreateRefusal::GrantRequired,
            data,
            None,
        ));
    }

    // THE INDEPENDENT CHECK. Everything above this line reads fields the RELAY
    // stamped; this reads a table COORD filled — the `create_request` directive
    // and the `GET /sessions/create-requests` catch-up poll. A jti coord never
    // minted for this device is refused here no matter how the frame was
    // labelled, which is the whole of what Phase 3b bought.
    //
    // It is a LOOKUP, not yet a consume, and it sits BEFORE the directory
    // resolution below on purpose: the refusal frames from there echo this
    // device's `allowed_working_dir_keys` and `allowed_intent_repos`, and an
    // unauthorised caller must not be able to enumerate them by guessing.
    let grant = match create_grants.lookup(&block.grant_jti, block.source_device_id.as_deref(), now)
    {
        Ok(grant) => grant,
        Err(refusal) => {
            warn!(
                grant_jti = %block.grant_jti,
                code = refusal.code(),
                known_grants = create_grants.len(),
                "remote create: refused — this device holds no live create grant with that jti \
                 (the relay's word is not evidence of one)"
            );
            // `None` targets: no allowlist in the body. See above.
            return Err(create_refusal_frame(refusal, data, None));
        }
    };

    // THE LOCAL HALF OF THE DIAL. `accept_remote_create` is three-valued and
    // coord enforces it at the MINT — but coord's copy of the column and this
    // device's `settings.json` are two stores, and only one of them is the one
    // the operator just edited. Until this check existed the target could only
    // tell `off` from not-`off`, so narrowing `tenant` -> `same_user` while
    // coord was unreachable changed nothing here and coord kept minting under
    // the old value (review finding 6).
    //
    // Fail CLOSED on every unknown: a grant whose feed row named no user, and a
    // device that cannot say which user it is paired to, are both refusals
    // rather than skips — an unknowable identity is not a matching one.
    if preference == AcceptRemoteCreate::SameUser {
        let local = local_user_id();
        if !source_user_matches(&grant.source_user_id, local.as_deref()) {
            warn!(
                grant_jti = %block.grant_jti,
                granted_user = %grant.source_user_id.trim(),
                local_user = %local.as_deref().unwrap_or("<unknown>"),
                "remote create: refused — this device accepts creates only from its own user"
            );
            return Err(create_refusal_frame(
                CreateRefusal::SourceUserNotAllowed,
                data,
                None,
            ));
        }
    }

    let targets = targets();
    let working_dir = resolve_create_working_dir(
        &targets,
        data.get("working_dir_key").and_then(|v| v.as_str()),
        data.get("working_dir").and_then(|v| v.as_str()),
    )
    .map_err(|refusal| {
        warn!(
            grant_jti = %block.grant_jti,
            code = refusal.code(),
            requested_key = data.get("working_dir_key").and_then(|v| v.as_str()).unwrap_or(""),
            requested_dir = data.get("working_dir").and_then(|v| v.as_str()).unwrap_or(""),
            "remote create: refused the requested working directory"
        );
        create_refusal_frame(refusal, data, Some(&targets))
    })?;

    let intent_repo =
        resolve_create_intent_repo(&targets, data.get("intent_repo").and_then(|v| v.as_str()))
            .map_err(|refusal| {
                warn!(
                    grant_jti = %block.grant_jti,
                    code = refusal.code(),
                    requested_repo = data.get("intent_repo").and_then(|v| v.as_str()).unwrap_or(""),
                    "remote create: refused the requested intent_repo"
                );
                create_refusal_frame(refusal, data, Some(&targets))
            })?;

    // SPEND the grant, and only now: a grant is consumed exactly when a spawn
    // is authorised, so a caller who named a directory this device does not
    // offer has not burned a capability they never got to use. The re-check is
    // not redundant — `lookup` above ran before the two resolutions, and this
    // is what makes the admission single-use.
    if let Err(refusal) =
        create_grants.consume(&block.grant_jti, block.source_device_id.as_deref(), now)
    {
        warn!(
            grant_jti = %block.grant_jti,
            code = refusal.code(),
            "remote create: refused at the spend — the grant went away between the check and \
             the spend (a concurrent use, or it expired)"
        );
        return Err(create_refusal_frame(refusal, data, None));
    }

    info!(
        grant_jti = %block.grant_jti,
        working_dir = %working_dir,
        intent_repo = ?intent_repo,
        "remote create: admitted — spawning in a directory THIS device resolved"
    );
    Ok(Some(AdmittedCreate {
        block,
        working_dir,
        intent_repo,
    }))
}

/// Is this refusal worth ONE coord re-read before it is returned?
///
/// Exactly one code per grant family is: the unknown-jti one —
/// [`CreateRefusal::GrantUnknown`] and [`AttachRefusal::GrantUnknown`]. Those
/// are the only refusals a freshly read coord list can overturn, because they
/// are the only ones that mean "this device has not heard of it yet" rather
/// than "coord and this device agree it is not allowed".
///
/// **Every other refusal is final** and must stay final, in both families —
/// `Disabled`, `GrantRequired`, `GrantExpired`, `NoTargetDirectory`, the two
/// allowlist refusals, `SessionNotLocal` and `TerminalMismatch`. Widening this
/// points a coord-round-trip-per-refused-frame lever at coord; narrowing it to
/// none reinstates the directive/frame race as a permanent failure.
pub fn refusal_warrants_a_coord_reread(family: GrantFamily, code: &str) -> bool {
    // Family-aware, so the argument is load-bearing rather than decorative: a
    // frame coded for one family must never spend the OTHER family's budget or
    // send this device to the wrong coord list. Unreachable today — each
    // handler only ever emits its own family's codes — which is exactly why it
    // is cheap to make structurally impossible now.
    match family {
        GrantFamily::Create => code == CreateRefusal::GrantUnknown.code(),
        GrantFamily::Attach => code == AttachRefusal::GrantUnknown.code(),
    }
}

/// Minimum gap between two on-demand coord re-reads, whatever jti asked.
///
/// The re-read is `await`ed on the backend relay's read loop, which is serial:
/// every one of them stalls terminal input, output and every other relay frame
/// for as long as the coord GET takes — bounded by [`GRANT_REREAD_TIMEOUT`],
/// NOT by the background catch-up's 10 s. Unthrottled, that is a liveness
/// lever a compromised relay can pull at will by forwarding a stream of
/// frames carrying invented jtis.
///
/// ⚠️ **This lever became reachable BY DEFAULT when the attach path gained the
/// re-read, and that is a deliberate, recorded trade.** Create could never
/// reach it on a stock device: `AcceptRemoteCreate` defaults `Off`, so
/// `admit_terminal_create` returns the FINAL `Disabled` before it can emit
/// `remote_create_grant_unknown`. `AcceptRemoteAttach` defaults `SameUser`, so
/// the attach arm is live on every device. A compromised relay streaming
/// invented jtis therefore costs a stock device one bounded stall per cooldown
/// — a ~25% duty cycle at these values — where previously it cost nothing
/// unless an operator had opted into remote create. Accepted because without
/// the re-read remote attach fails PERMANENTLY rather than flakily (every
/// retry mints a fresh jti, so the 60 s poll never catches up), and
/// engineering-priorities ranks capability above robustness. The attacker must
/// already control the relay, which by then forwards every terminal byte.
/// Revisit this constant before widening anything else onto this budget.
///
/// Three seconds is chosen against the thing being raced — the gap between
/// coord publishing the `create_request` directive and the relay's frame
/// arriving, which is milliseconds — not against the 900 s grant life. A
/// legitimate create that loses the race is served by the first re-read; a
/// flood gets at most one coord round-trip per window and is otherwise refused
/// from memory at no cost.
///
/// **SHARED between the create and attach paths on purpose, and that is a real
/// trade.** One read loop is one resource, so two independent cooldowns would
/// bound neither the stall a device actually suffers. The cost, stated rather
/// than left for the next reader to discover: ordinary attach churn can
/// consume the slot a create needed, so a legitimate create that loses the
/// directive race may be denied its re-read and fall back to the 60 s poll —
/// and vice versa. The per-jti brake is NOT shared (see [`GrantFamily`]);
/// only this clock is.
pub const GRANT_REREAD_COOLDOWN_SECS: u64 = 3;

/// Which coord feed a re-read would consult. The per-jti memory is keyed on
/// this as well as the jti, because the two feeds are different lists and an
/// answer from one is NOT evidence about the other: coord's
/// `/sessions/create-requests` not knowing a jti says nothing about whether
/// `/sessions/attach-requests` knows it. Sharing one key let a create-labelled
/// frame — which `admit_terminal_create` can legitimately produce for an
/// attach jti during the race window — record "already asked" and silently
/// disable the attach re-read for that jti for the next hour, defeating
/// exactly the case this mechanism exists to serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrantFamily {
    Create,
    Attach,
}

/// Per-(family, jti) + global throttle for the on-demand re-read.
/// `(last_reread_at, grants already re-read and still unknown)`.
static GRANT_REREAD_STATE: OnceLock<Mutex<(u64, HashMap<(GrantFamily, String), u64>)>> =
    OnceLock::new();

fn grant_reread_state() -> &'static Mutex<(u64, HashMap<(GrantFamily, String), u64>)> {
    GRANT_REREAD_STATE.get_or_init(|| Mutex::new((0, HashMap::new())))
}

/// Should this unknown-jti refusal buy a coord re-read *right now*?
///
/// Two independent brakes, and a caller must clear BOTH:
///
/// * **once per jti** — a jti coord has already been asked about, and did not
///   know, is never asked about again while it could still be live. Retrying it
///   cannot produce a different answer for the same reason the first read
///   didn't.
/// * **once per [`GRANT_REREAD_COOLDOWN_SECS`]** — a flood of DISTINCT jtis
///   would otherwise slip past the per-jti brake, which is exactly the shape an
///   attacker would choose.
///
/// Calling this RECORDS the attempt, so it is not a pure predicate and must be
/// called once per decision. The per-jti memory is kept for
/// `UNKNOWN_JTI_MEMORY_SECS`; a grant lives 15 minutes, so an hour is a
/// generous upper bound for a jti nobody can name an expiry for.
pub fn claim_grant_reread(family: GrantFamily, grant_jti: &str, now: u64) -> bool {
    const UNKNOWN_JTI_MEMORY_SECS: u64 = 3600;
    let Ok(mut state) = grant_reread_state().lock() else {
        // A poisoned throttle must not become an unthrottled door.
        return false;
    };
    let (last, asked) = &mut *state;
    asked.retain(|_, at| now.saturating_sub(*at) < UNKNOWN_JTI_MEMORY_SECS);
    let key = (family, grant_jti.to_string());
    if asked.contains_key(&key) {
        return false;
    }
    if now.saturating_sub(*last) < GRANT_REREAD_COOLDOWN_SECS {
        return false;
    }
    *last = now;
    asked.insert(key, now);
    true
}

/// Forget that `grant_jti` was re-read — called when the re-read FOUND it, so
/// the memory holds only jtis coord genuinely did not know. Without this a
/// legitimate grant that lost the race would occupy a slot for an hour.
pub fn clear_grant_reread(family: GrantFamily, grant_jti: &str) {
    if let Ok(mut state) = grant_reread_state().lock() {
        state.1.remove(&(family, grant_jti.to_string()));
    }
}

/// The whole re-read decision for one refusal frame, in one place so the two
/// relay handlers cannot drift apart.
///
/// Returns the jti to ask coord about, already TRIMMED, or `None` when the
/// refusal is final, carries no usable jti, or the throttle refuses it.
/// Calling this RECORDS the attempt.
///
/// The jti is trimmed because `refusal_frame` echoes the wire value
/// UNTRIMMED while `parse_remote_block` trims: without this a `"   "` jti is
/// non-empty and buys a coord round-trip for a block that names no grant at
/// all, and whitespace-padding one real jti mints unbounded distinct throttle
/// keys that all collapse to the same table lookup — evading the per-jti brake
/// and leaving only the global cooldown.
pub fn reread_decision(frame: &Value, family: GrantFamily, now: u64) -> Option<String> {
    let worth_it = frame
        .get("code")
        .and_then(|c| c.as_str())
        .is_some_and(|c| refusal_warrants_a_coord_reread(family, c));
    if !worth_it {
        return None;
    }
    let jti = frame.get("grant_jti").and_then(|j| j.as_str())?.trim();
    if jti.is_empty() || !claim_grant_reread(family, jti, now) {
        return None;
    }
    Some(jti.to_string())
}

/// Re-stamp the cooldown clock when a re-read FINISHES. Call it once, after
/// the coord round-trip, on every arm.
///
/// [`claim_grant_reread`] stamps the clock at CLAIM time, which bounds how
/// often a re-read starts and not how much of the relay's serial read loop it
/// occupies: a round-trip that takes as long as the cooldown ends with
/// `now - last >= COOLDOWN` already true, so the next unknown jti claims
/// immediately and the stalls run back to back (review finding 5). Stamping
/// again here makes the cooldown a gap BETWEEN stalls, which is what it was
/// described as.
pub fn finish_grant_reread(now: u64) {
    if let Ok(mut state) = grant_reread_state().lock() {
        state.0 = now;
    }
}

/// How long the ON-DEMAND re-read may hold the relay's serial read loop.
///
/// Not the 10 s the catch-up GET otherwise allows. What this re-read races is
/// the gap between coord publishing the directive — `create_request` or its
/// attach twin — and the relay's frame arriving: milliseconds. So a second is
/// already generous for the legitimate case, while the 10 s timeout was a
/// ten-second freeze of every terminal on the socket for each forged jti that
/// won the throttle.
///
/// The bound covers `send()` onward. `coord_get`'s auth attach resolves a
/// token first, which can touch the on-disk store or the OS keychain
/// synchronously and is NOT inside this timeout — pre-existing, but two frame
/// types can now reach it rather than one.
pub const GRANT_REREAD_TIMEOUT: Duration = Duration::from_secs(1);

/// The PTY-write side of `terminal_input`, abstracted so the gate can be
/// tested against a recorder that proves a refused frame never reaches it.
///
/// Both methods are the seam the out-of-process PTY owner (plan 09-12) would
/// re-implement: the ack belongs to whichever component performs the write.
pub trait TerminalInputSink {
    /// Write raw bytes into the named terminal. `Err` for an unknown terminal
    /// or a dead PTY. `provenance` is the frame's relay stamps, recorded beside
    /// the write in the pane's input funnel (plan
    /// `2026-10-28-one-session-lifecycle-authority` Phase 80) — never
    /// consulted for authority.
    fn write_input(
        &self,
        terminal_id: &str,
        bytes: &[u8],
        provenance: RelayInputProvenance,
    ) -> Result<(), String>;

    /// Would [`Self::write_input`] be accepted for `terminal_id` right now?
    /// Answers WITHOUT writing and without recording anything the phantom-turn
    /// detector reads — the write probe of plan
    /// `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`.
    /// Same `Err` vocabulary as `write_input`.
    fn probe_writable(&self, terminal_id: &str) -> Result<(), String>;
}

/// The error prefix the [`crate::terminal::TerminalManager`] sink answers for
/// an id it does not host. A const so [`input_ack_error_code`] classifies the
/// sink's own spelling rather than a copy of it.
pub const TERMINAL_NOT_FOUND_PREFIX: &str = "Terminal not found:";

impl TerminalInputSink for crate::terminal::TerminalManager {
    fn write_input(
        &self,
        terminal_id: &str,
        bytes: &[u8],
        provenance: RelayInputProvenance,
    ) -> Result<(), String> {
        match self.get(terminal_id) {
            Some(session) => session.write(
                bytes,
                crate::terminal::session::PtyWriteCaller::RemoteTerminalInput(provenance),
            ),
            None => Err(format!("{TERMINAL_NOT_FOUND_PREFIX} {terminal_id}")),
        }
    }

    fn probe_writable(&self, terminal_id: &str) -> Result<(), String> {
        match self.get(terminal_id) {
            Some(session) => session.probe_writable(),
            None => Err(format!("{TERMINAL_NOT_FOUND_PREFIX} {terminal_id}")),
        }
    }
}

/// The closed `error` vocabulary of a refused [`input_ack_frame`] (plan
/// Design table, "writableRemotely"). `input_undecodable` is assigned by the
/// caller; this classifies a sink `Err`.
pub const INPUT_ACK_TERMINAL_EXITED: &str = "terminal_exited";
pub const INPUT_ACK_TERMINAL_NOT_FOUND: &str = "terminal_not_found";
pub const INPUT_ACK_INPUT_UNDECODABLE: &str = "input_undecodable";
pub const INPUT_ACK_INPUT_WRITE_FAILED: &str = "input_write_failed";

/// Upper bound, in bytes, of an ack's `error_detail`. The relay caps only
/// `error`; the detail is a free-form sink message (it can embed a terminal id
/// and an OS error string), so the target bounds it before it leaves.
pub const INPUT_ACK_ERROR_DETAIL_MAX_BYTES: usize = 512;

/// Map a [`TerminalInputSink`] error to its closed ack code. The two typed
/// prefixes are the sink's own constants; everything else is
/// `input_write_failed`, with the message carried beside it.
pub fn input_ack_error_code(sink_error: &str) -> &'static str {
    if sink_error.starts_with(crate::terminal::session::TERMINAL_EXITED) {
        INPUT_ACK_TERMINAL_EXITED
    } else if sink_error.starts_with(TERMINAL_NOT_FOUND_PREFIX) {
        INPUT_ACK_TERMINAL_NOT_FOUND
    } else {
        INPUT_ACK_INPUT_WRITE_FAILED
    }
}

/// What happened to one admitted remote `terminal_input` — the payload of
/// its `terminal_input_ack`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputOutcome {
    /// Bytes were written (`via: traffic`) or the probe passed (`via: probe`,
    /// `bytes: 0`).
    Accepted { bytes: usize },
    /// Nothing reached the PTY. `code` is the closed vocabulary above;
    /// `detail` the underlying message.
    Refused { code: &'static str, detail: String },
}

/// The `terminal_input_ack` a TARGET returns for an admitted remote input
/// (wire contract A1). Emitted ONLY for a frame carrying a `remote` block
/// that passed the grant gate — a gate refusal keeps its typed refusal frame
/// and gets no ack; the operator path (no block) gets nothing.
///
/// - `remote` echoes the incoming block VERBATIM, and `grant_jti` is the
///   admitted (trimmed) jti, as `refusal_frame` carries it — the relay routes
///   by these.
/// - `seq` echoes the source's counter, `null` from a source that predates it.
/// - `error` is the bare closed code (so a coord observation can carry it as a
///   `reason` verbatim); `error_detail` carries the message beside it.
pub fn input_ack_frame(
    data: &Value,
    grant_jti: &str,
    terminal_id: &str,
    probe: bool,
    outcome: &InputOutcome,
) -> Value {
    let mut frame = json!({
        "type": "terminal_input_ack",
        "remote": data.get("remote").cloned().unwrap_or(Value::Null),
        "grant_jti": grant_jti,
        "terminal_id": terminal_id,
        "seq": data.get("seq").and_then(|v| v.as_u64()),
        "via": if probe { "probe" } else { "traffic" },
        "accepted_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    match outcome {
        InputOutcome::Accepted { bytes } => {
            frame["accepted"] = json!(true);
            frame["bytes"] = json!(bytes);
        }
        InputOutcome::Refused { code, detail } => {
            frame["accepted"] = json!(false);
            frame["bytes"] = json!(0);
            frame["error"] = json!(code);
            frame["error_detail"] = json!(crate::str_utils::truncate_str_ellipsis(
                detail,
                // The ellipsis adds 3 bytes when it truncates; reserve them so
                // the result is <= the cap.
                INPUT_ACK_ERROR_DETAIL_MAX_BYTES - 3,
            ));
        }
    }
    frame
}

/// `terminal_input`, gated — and, for a REMOTE frame, acknowledged.
///
/// A frame with no `remote` block is the relay's pre-existing operator path:
/// decode, write, warn on failure, no reply.
///
/// A frame WITH a block that passes the grant gate always answers one
/// `terminal_input_ack` ([`input_ack_frame`]): `accepted: true` on a write
/// `Ok`, `accepted: false` on a sink `Err` or an undecodable payload — the two
/// arms that used to be a silent `warn!`, so a source could not tell a
/// dropped keystroke from a delivered one. A `probe: true` frame calls
/// [`TerminalInputSink::probe_writable`] and NEVER `write_input`, so a probe
/// neither types into the session nor lands in `last_input`.
///
/// One ack per frame, not coalesced. The ack answers one inbound frame on the
/// relay's reply lane, whose accounting is exactly that (one reply per
/// inbound request — `RELAY_REPLY_LANE_CAPACITY`'s own argument), and the
/// source writes one frame per `write()` call. Coalescing per 50 ms (the plan's
/// Risks note) would need a deferred send off the serial read loop — a timer
/// task per grant holding reply state across frames — and would fold a
/// refused frame into an accepted one's highest `seq`, losing which keystroke
/// failed. Revisit only if A4's time-to-Ctrl-C measures a regression.
pub fn apply_terminal_input<S: TerminalInputSink, P: FnOnce() -> AcceptRemoteAttach>(
    sink: &S,
    grants: &RemoteAttachGrants,
    preference: P,
    data: &Value,
    now: u64,
) -> Option<Value> {
    let terminal_id = data
        .get("terminal_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let input_data = data.get("data").and_then(|v| v.as_str()).unwrap_or("");

    let admitted = match gate_remote_frame(grants, preference, data, Some(terminal_id), now) {
        Ok(admitted) => admitted,
        Err(refusal) => {
            warn!(
                terminal_id,
                code = refusal.code(),
                "remote attach: refused terminal_input"
            );
            return Some(refusal_frame(refusal, data, Some(terminal_id)));
        }
    };

    // The frame's relay stamps, kept beside the write. `remote_block` is the
    // arm the grant gate just took, so the record says exactly which path the
    // bytes came down.
    let provenance = RelayInputProvenance::from_frame(data, admitted.is_some());

    let Some(grant) = admitted else {
        // The operator path — unchanged, no reply.
        match STANDARD.decode(input_data) {
            Ok(bytes) => {
                if let Err(e) = sink.write_input(terminal_id, &bytes, provenance) {
                    warn!("Relay: failed to write to terminal {}: {}", terminal_id, e);
                }
            }
            Err(e) => {
                warn!("Invalid base64 terminal input: {}", e);
            }
        }
        return None;
    };

    let probe = data.get("probe").and_then(|v| v.as_bool()).unwrap_or(false);
    let outcome = if probe {
        match sink.probe_writable(terminal_id) {
            Ok(()) => InputOutcome::Accepted { bytes: 0 },
            Err(e) => InputOutcome::Refused {
                code: input_ack_error_code(&e),
                detail: e,
            },
        }
    } else {
        match STANDARD.decode(input_data) {
            Ok(bytes) => match sink.write_input(terminal_id, &bytes, provenance) {
                Ok(()) => InputOutcome::Accepted { bytes: bytes.len() },
                Err(e) => InputOutcome::Refused {
                    code: input_ack_error_code(&e),
                    detail: e,
                },
            },
            Err(e) => InputOutcome::Refused {
                code: INPUT_ACK_INPUT_UNDECODABLE,
                detail: format!("invalid base64 terminal input: {e}"),
            },
        }
    };
    if let InputOutcome::Refused { code, detail } = &outcome {
        warn!(
            terminal_id,
            grant_jti = %grant.grant_jti,
            code,
            detail = %detail,
            probe,
            "remote attach: admitted terminal_input not written — acking accepted=false"
        );
    }
    Some(input_ack_frame(
        data,
        &grant.grant_jti,
        terminal_id,
        probe,
        &outcome,
    ))
}

// ---------------------------------------------------------------------------
// Source role — the client
// ---------------------------------------------------------------------------

/// Depth of the outbound queue. It absorbs a BURST while the pump is busy;
/// it does not carry frames across a disconnect — the backend tears the
/// attachment down on every source-socket drop, so anything queued while
/// no connection was up is stale by the time the next one is, and
/// [`RemoteAttachClient::discard_backlog`] drops it before the reattaches
/// are queued. Keystrokes are small; 4096 is a burst bound, not throughput.
const OUTBOUND_QUEUE: usize = 4096;

/// How long `attach` waits for the target's reply before giving up.
pub const ATTACH_TIMEOUT: Duration = Duration::from_secs(20);

/// Per-grant cap on output buffered between `remote_terminal_attached` and
/// `register_pane`. That window is one oneshot hop plus `RemotePaneIo::new` —
/// the relay's inbound thread waking the command thread, not the
/// `create_with_io` spawn, which happens AFTER the pane is registered — so it
/// is sub-millisecond and the cap only matters against a target that is
/// flooding; past it the oldest chunk goes, with a warning.
pub const PENDING_OUTPUT_CAP_BYTES: usize = 1 << 20;

/// Refusal codes that mean the attachment is GONE — the target or backend
/// will never route to this grant again — so the pane closes with the code.
/// Anything else (`attach_terminal_mismatch` during a re-bind window, a
/// stale frame refused after a reconnect, a code this build does not know)
/// is logged and the pane kept: the next reattach re-binds it.
const FATAL_REMOTE_ERROR_CODES: &[&str] = &[
    "attach_grant_unknown",
    "attach_grant_expired",
    "attach_grant_invalid",
    "attach_grant_wrong_source",
    "attach_grant_consumed",
    "session_not_local",
    "remote_attach_disabled",
    "listener_lost",
    // The target's create grant is closing the terminal: it will not come back.
    "attach_terminal_closing",
];

fn is_fatal_remote_error(code: &str) -> bool {
    FATAL_REMOTE_ERROR_CODES.contains(&code)
}

/// Output chunks for a grant whose pane is not registered yet.
#[derive(Default)]
struct PendingOutput {
    chunks: std::collections::VecDeque<Vec<u8>>,
    bytes: usize,
    /// An exit or fatal error that arrived while the slot was open — i.e.
    /// between the target's `remote_terminal_attached` reply and
    /// [`RemoteAttachClient::register_pane`]. Applied to the pane as soon as
    /// it registers.
    ///
    /// The window is the one the output buffer already exists for: from
    /// `open_pending_output`, on the relay's inbound thread as the `attached`
    /// reply is parsed, to `register_pane` on the command thread — one oneshot
    /// hop plus `RemotePaneIo::new`. (It is NOT the `create_with_io` spawn:
    /// `commands::remote_attach` registers the pane BEFORE that call, so an
    /// exit during the spawn finds a live pane and settles normally.)
    ///
    /// Without this, a remote process that exits inside that window is dropped
    /// on the floor:
    /// `mark_exit` never runs, so `PaneIo::wait` never settles and the output
    /// channel is never closed. The tab then stays `isAlive: true` against a
    /// dead remote forever — `detachedRemoteTabs` never lists it, so the UI
    /// never even offers Reattach.
    settled: Option<PendingSettlement>,
}

/// A terminal settlement that arrived before its pane existed.
#[derive(Debug, Clone)]
enum PendingSettlement {
    Exit { code: i32 },
    Error { code: String, message: String },
}

/// A parsed `remote_terminal_attached` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedReply {
    pub grant_jti: String,
    pub terminal_id: String,
    pub ring: AttachedRing,
}

/// A parsed `remote_terminal_created` reply — the relay's answer to a
/// `remote_terminal_create` (plan
/// `2026-09-11-headless-runner-parity-from-a-headed-runner`, Phase 5).
///
/// **`coord_session_id` is the field the whole flow turns on, and it is an
/// `Option` on purpose.** A create grant buys ONE spawn and the relay drops the
/// attachment the instant it forwards this frame, so driving what was spawned
/// needs an ATTACH grant — which coord mints by SESSION id
/// (`POST /coord/sessions/{id}/attach-grants`). The target therefore has to
/// register the new PTY as a coord session and say which one it is. A target
/// whose build predates that, or whose coord registration failed, answers
/// `None`: **UNKNOWN, not "attach later"** — there is no id to address a mint
/// to and inventing one is not available.
///
/// The target still sends it INSIDE its reply's `terminal` object (as
/// `coordSessionId`), the spelling every relay version passes through. The
/// current relay (`remote_terminal_relay.py`, the `terminal_created` arm)
/// lifts it to a declared top-level `coord_session_id`, which `parse_created`
/// reads first, falling back to the inside spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedReply {
    pub grant_jti: String,
    /// The TARGET runner's terminal id for the PTY it just spawned.
    pub terminal_id: String,
    /// The coord session id the TARGET registered for that PTY, if it did.
    pub coord_session_id: Option<String>,
    /// The directory the TARGET chose. Display only — the caller never picked
    /// it and must not be shown a value it supplied.
    pub working_dir: Option<String>,
    /// The title the target gave the terminal, when it reported one.
    pub title: Option<String>,
}

/// Parse a `remote_terminal_created` frame. `None` when the frame does not
/// carry the two fields a create is useless without.
fn parse_created(data: &Value) -> Option<CreatedReply> {
    let grant_jti = data.get("grant_jti")?.as_str()?.to_string();
    let terminal = data.get("terminal");
    let terminal_id = data
        .get("terminal_id")
        .and_then(|v| v.as_str())
        .or_else(|| terminal.and_then(|t| t.get("id")).and_then(|v| v.as_str()))?
        .to_string();
    let field = |name: &str| -> Option<String> {
        terminal
            .and_then(|t| t.get(name))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty())
    };
    // TOP-LEVEL FIRST: `coord_session_id` is a declared field on
    // `remote_terminal_created`, not a key inside `terminal`. It rode inside
    // `terminal` only because the relay forwards that object verbatim, which
    // is an undeclared dependency on a schema-typed object — the day anything
    // validates `terminal`, create-then-attach breaks silently. Both places
    // are read so a relay or target on either side of that change works.
    let top = |name: &str| -> Option<String> {
        data.get(name)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty())
    };
    Some(CreatedReply {
        grant_jti,
        terminal_id,
        coord_session_id: top("coord_session_id")
            .or_else(|| field("coordSessionId"))
            .or_else(|| field("coord_session_id")),
        working_dir: field("workingDir").or_else(|| field("working_dir")),
        title: field("title"),
    })
}

/// How long a remote create waits for `remote_terminal_created`.
///
/// Longer than [`ATTACH_TIMEOUT`] because the target is doing strictly more:
/// resolving a directory, possibly allocating a worktree and taking a coord
/// claim, and opening a PTY — where an attach only binds to one that exists.
pub const CREATE_TIMEOUT: Duration = Duration::from_secs(45);

/// A typed attach failure — the code is what the picker shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "remote_attach:{}: {}", self.code, self.message)
    }
}

/// The refusal for a request made while no relay connection holds the
/// outbound pump — the request was NOT sent.
fn relay_not_connected(what: &str) -> AttachError {
    AttachError {
        code: "relay_unavailable".to_string(),
        message: format!(
            "this runner's relay is not connected — the {what} request was not sent; retry once \
             the relay reconnects"
        ),
    }
}

type PendingAttach = oneshot::Sender<Result<AttachedReply, AttachError>>;
type PendingCreate = oneshot::Sender<Result<CreatedReply, AttachError>>;
type PendingEnd = oneshot::Sender<EndReply>;

/// Drop guard for one `pending_end` entry — see [`RemoteAttachClient::end`].
struct PendingEndGuard<'a> {
    pending: &'a Mutex<HashMap<String, PendingEnd>>,
    request_id: String,
}

impl Drop for PendingEndGuard<'_> {
    fn drop(&mut self) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.remove(&self.request_id);
    }
}

/// How long a remote end waits for `remote_terminal_ended`.
///
/// The top rung of a fixed ladder (plan
/// `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 2): the
/// target's graceful deadline (`graceful_exit::DEFAULT_DEADLINE`, 60 s) < the
/// relay's `pending_end` TTL (75 s) < this (90 s). Each rung outlasts the one
/// below it, so a slow-but-honest `/exit` is answered by the target rather
/// than timed out here — and a timeout here is `unknown`, NEVER `ended`.
pub const END_TIMEOUT: Duration = Duration::from_secs(90);

/// The answer to a remote end, as the source sees it: the target's
/// `terminal_ended` rebuilt by the relay as `remote_terminal_ended`, a
/// correlated refusal (`refused` with the refusal code as `reason`), or a
/// local `unknown` (timeout, transport failure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndReply {
    pub outcome: EndOutcome,
    pub session_id: Option<String>,
    pub terminal_id: Option<String>,
    pub via: Option<String>,
    pub reason: Option<String>,
}

impl EndReply {
    /// An answer this side decided without the target: `unknown` (a timeout
    /// or a transport failure) or `refused` (a correlated refusal frame).
    pub fn local(outcome: EndOutcome, reason: impl Into<String>) -> Self {
        Self {
            outcome,
            session_id: None,
            terminal_id: None,
            via: None,
            reason: Some(reason.into()),
        }
    }
}

/// Which grant a `remote_terminal_end` is sent under — the three relay paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndGrant<'a> {
    /// An open tab's grant, already attached on this relay socket: sent as
    /// `grant_jti`, with the tab's target `terminal_id` when known.
    Attached {
        grant_jti: &'a str,
        terminal_id: Option<&'a str>,
    },
    /// A grant minted for this end: sent as the `grant` JWT.
    Fresh { grant: &'a str },
    /// The CREATE grant whose spawn this end closes: sent as the `create_grant`
    /// JWT with the target terminal it created. See [`admit_create_grant_end`].
    Create {
        grant: &'a str,
        terminal_id: &'a str,
    },
}

/// Parse a `remote_terminal_ended` frame. The outcome is REQUIRED: a frame
/// with none is `unknown`, never `ended`.
pub(crate) fn parse_ended(data: &Value) -> EndReply {
    let text = |k: &str| {
        data.get(k)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty())
    };
    EndReply {
        outcome: text("outcome")
            .map(|o| EndOutcome::parse(&o))
            .unwrap_or(EndOutcome::Unknown),
        session_id: text("session_id"),
        terminal_id: text("terminal_id"),
        via: text("via"),
        reason: text("reason"),
    }
}

/// The source side's routing table and outbound queue.
pub struct RemoteAttachClient {
    /// Bumped each time a relay connection takes the outbound pump, so a
    /// reader can tell "the same connection" from "a different one that
    /// happens to also be attached" across a window (see
    /// [`Self::outbound_pump_state`]).
    pump_generation: std::sync::atomic::AtomicU64,
    out_tx: mpsc::Sender<Value>,
    out_rx: tokio::sync::Mutex<mpsc::Receiver<Value>>,
    panes: Mutex<HashMap<String, Arc<RemotePaneIo>>>,
    pending: Mutex<HashMap<String, PendingAttach>>,
    /// Waiters for `remote_terminal_created`, keyed by the request id this
    /// side minted. A SEPARATE map from `pending` rather than a shared one
    /// holding an enum: the two replies carry different payloads, and a single
    /// map would make "an attach reply resolved a create waiter" a type the
    /// compiler cannot refuse. The error arms consult both, in that order.
    pending_create: Mutex<HashMap<String, PendingCreate>>,
    /// Waiters for `remote_terminal_ended`, keyed by the request id this side
    /// minted — separate for the same reason `pending_create` is.
    pending_end: Mutex<HashMap<String, PendingEnd>>,
    /// Output that arrived between the `remote_terminal_attached` reply and
    /// `register_pane`, keyed by grant jti. Without it those frames were
    /// dropped ("output for no live pane") AND the pane's `remote_offset`
    /// fell behind the target's, so the next reattach splice skipped the
    /// wrong prefix.
    pending_output: Mutex<HashMap<String, PendingOutput>>,
    /// The reattach supervisor's waiter per pane, keyed by the jti the
    /// `reattach:<jti>` frame carried. The splice itself stays on the inbound
    /// thread (wire order); this only REPORTS the outcome to the supervisor.
    reattach_waiters: Mutex<HashMap<String, ReattachWaiter>>,
    /// Panes a sync path decided need a reattach supervisor. Drained and
    /// spawned by the module-level wrappers the relay calls
    /// ([`relay_connected`], [`route_inbound`]), which hold the `'static`
    /// client a spawned task needs.
    reattach_requests: Mutex<Vec<ReattachRequest>>,
    /// Woken on every relay (re)connect, so a supervisor sleeping out a
    /// backoff retries at once.
    reconnected: tokio::sync::Notify,
    /// Mints a fresh grant for a pane's session when its own has expired.
    /// Registered by the commands layer, which owns coord access.
    renewer: Mutex<Option<Arc<dyn GrantRenewer>>>,
    /// Numbers every reattach attempt, so a late reply to an attempt that
    /// already timed out cannot settle the attempt sent after it.
    reattach_seq: AtomicU64,
    /// Bumped on every relay (re)connect. A supervisor whose reply arrives
    /// after a reconnect it did not present on presents again.
    reconnect_gen: AtomicU64,
    /// Test-only callback fired at fixed points of the scheduled-renewal loop,
    /// so a test can land a relay reconnect in a synchronous section no
    /// yield can reach.
    #[cfg(test)]
    renewal_hook: Mutex<Option<Arc<dyn Fn(RenewalPoint) + Send + Sync>>>,
    /// Grants whose `attach_not_registered` refusal has been logged once
    /// already (a closed or renewed pane's grant). Bounded like the grant
    /// table: cleared rather than grown past [`MAX_GRANTS`].
    unregistered_logged: Mutex<HashSet<String>>,
}

/// The points of [`schedule_grant_renewal_with`]'s loop a test can hook.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenewalPoint {
    /// The claim was just won, before the mint starts.
    AfterClaim,
    /// The mint was refused for good this round; the claim is about to be
    /// released without having presented anything.
    BeforeRelease,
}

#[cfg(test)]
impl RemoteAttachClient {
    fn renewal_point(&self, point: RenewalPoint) {
        let hook = self.renewal_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(point);
        }
    }
}

/// A reattach supervisor's wait for one ATTEMPT: the full request id the
/// frame carried (`reattach:<jti>#<n>`) and where to report its outcome.
struct ReattachWaiter {
    rid: String,
    tx: oneshot::Sender<Result<(), AttachError>>,
}

/// A pane that needs a reattach supervisor, with the reply receiver for a
/// reattach frame already sent (`None`: the supervisor sends the first one).
pub struct ReattachRequest {
    pub pane: Arc<RemotePaneIo>,
    pub first: Option<oneshot::Receiver<Result<(), AttachError>>>,
    /// The "remote machine is not connected" notice is already in the pane.
    pub announced_target_down: bool,
    /// The relay generation `first` was sent on (meaningless without one).
    pub sent_generation: u64,
    /// When the pane's grant was renewed just before this supervision began
    /// (the scheduled renewal's handoff), so the target's first
    /// `attach_grant_unknown` is read as "still learning it" and retried
    /// rather than renewed again — and that renewal counts against
    /// [`ReattachPolicy::max_renewals`]. `None` for every other caller.
    pub renewed_at: Option<tokio::time::Instant>,
}

/// A grant minted to replace a pane's expiring or expired one.
#[derive(Debug, Clone)]
pub struct RenewedGrant {
    pub grant: String,
    pub grant_jti: String,
    /// The new grant's expiry, so the pane's renewal schedule follows it.
    /// `None` is UNKNOWN (see `GrantIdent::expires_at`).
    pub expires_at: Option<DateTime<Utc>>,
}

/// Mints a fresh attach grant for a coord session. A trait so the supervisor
/// is testable without coord; production is coord's
/// `POST /coord/sessions/{id}/attach-grants`, the mint the picker uses.
pub trait GrantRenewer: Send + Sync {
    /// `target_device_id` is the device the pane was attached to; a renewal
    /// coord now places on a DIFFERENT device must be refused, exactly as a
    /// fresh attach refuses one.
    fn renew<'a>(
        &'a self,
        session_id: &'a str,
        target_device_id: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<RenewedGrant, String>> + Send + 'a>,
    >;
}

/// The backend's answer when the TARGET device has no relay socket.
pub const TARGET_NOT_CONNECTED: &str = "target_not_connected";

/// The relay's answer to a frame naming a grant it holds no attachment for.
pub const ATTACH_NOT_REGISTERED: &str = "attach_not_registered";

/// How long before its grant expires a live pane renews it — plan
/// `2026-10-03-a-live-remote-tab-dies-when-its-attach-grant-expires` (D1).
/// The relay evicts every attachment whose grant has expired, live or not, so
/// without this coord's 15-minute grant life was a 15-minute tab life.
/// Three minutes leaves room for a refused mint to be retried several times
/// and for the target to learn the new grant before the old one lapses.
pub const RENEW_LEAD: Duration = Duration::from_secs(180);

/// Ceiling on the wait between scheduled-renewal attempts (a refused mint, a
/// pane a reattach supervisor owns); closer to expiry the wait halves.
const RENEW_RETRY_CEILING: Duration = Duration::from_secs(60);

/// Floor on that wait, so the halving cannot spin mints in the last seconds
/// before expiry.
const RENEW_RETRY_FLOOR: Duration = Duration::from_secs(1);

/// The renewal handoff stops waiting for the target to learn the new grant
/// this long before the old one expires, so the old grant is released while
/// it still holds the binding.
const RENEW_EXPIRY_MARGIN: Duration = Duration::from_secs(30);

/// How long the source keeps re-presenting the SAME grant while the target has
/// not recorded it yet.
///
/// **Sized against the TARGET's catch-up poll, which is a property of the
/// target's BUILD and therefore not shortenable from here.** A target learns a
/// grant from a push on `qontinui.sessions.<tenant>.<device>.attach_request`
/// or from its catch-up `GET /sessions/attach-requests`; a target whose runner
/// predates the on-demand re-read has only those two, so a dropped push leaves
/// the poll as the only feed. That poll is 15 s on a runner carrying
/// [`crate::session::attach::POLL_INTERVAL`] as it now stands, and **60 s on
/// every build that predates it** — which is the population this window exists
/// for. 80 s covers one whole 60 s tick plus the catch-up GET's own budget and
/// clock skew, against a grant coord gives 900 s of life, so the wait spends a
/// small fraction of the capability it is waiting on.
///
/// It bounds the RE-PRESENTATION schedule, not the wall clock: each
/// presentation carries its own [`ATTACH_TIMEOUT`] (20 s), so a final attempt
/// that times out can carry the total to ~100 s. Used by the picker's first
/// attach (`commands::remote_attach::present_grant_until_target_records_it`)
/// and by the reattach supervisor after a grant renewal — one constant, so the
/// two cannot drift.
pub const GRANT_LEARN_WINDOW: Duration = Duration::from_secs(80);

/// While THIS runner's relay is down nothing can reach the target, so a
/// supervisor waits for the reconnect instead of spending its window; this is
/// only how often it looks up to notice the tab was closed meanwhile.
const RELAY_DOWN_RECHECK: Duration = Duration::from_secs(30);

/// How long a pane keeps trying to reattach before it closes with a notice.
/// Counted only while THIS runner's relay is connected — a drop of our own
/// relay restarts it when the relay returns, because the target could not be
/// asked in that time. A backend-side drop disconnects BOTH runners and the target is routinely a
/// few seconds behind; ten minutes covers a target runner restart too, and
/// bounds how long a tab can sit on "retrying" against a machine that is gone.
pub const REATTACH_WINDOW: Duration = Duration::from_secs(600);

/// How the reattach supervisor paces itself. See [`supervise_reattach`].
#[derive(Debug, Clone)]
pub struct ReattachPolicy {
    /// Total time a supervisor keeps trying before it closes the pane.
    pub window: Duration,
    /// Bound on one reattach frame's reply.
    pub reply_timeout: Duration,
    /// After a renewal, `attach_grant_unknown` within this long is the target
    /// still learning the new grant (retry the SAME grant), not a lost one.
    pub learn_window: Duration,
    /// Renewals allowed per supervision.
    pub max_renewals: u32,
    /// Delay before retry N (1-based); the last entry repeats.
    pub backoff: Vec<Duration>,
}

impl Default for ReattachPolicy {
    fn default() -> Self {
        Self {
            window: REATTACH_WINDOW,
            reply_timeout: ATTACH_TIMEOUT,
            learn_window: GRANT_LEARN_WINDOW,
            max_renewals: 3,
            backoff: [1, 2, 4, 8, 15, 30]
                .into_iter()
                .map(Duration::from_secs)
                .collect(),
        }
    }
}

impl ReattachPolicy {
    fn delay(&self, attempt: u32) -> Duration {
        let i = (attempt.max(1) as usize - 1).min(self.backoff.len().saturating_sub(1));
        self.backoff
            .get(i)
            .copied()
            .unwrap_or(Duration::from_secs(1))
    }
}

/// One relay connection's hold on the outbound queue, from
/// [`RemoteAttachClient::lock_outbound`]. Derefs to the receiver; dropping it
/// bumps the pump generation so the release is observable to
/// [`RemoteAttachClient::outbound_pump_state`].
pub struct OutboundPump<'a> {
    /// `Some` for the pump's whole life; taken only in `drop`, AFTER the
    /// generation has moved — see the `Drop` impl for why that order is the
    /// one that makes a handover observable.
    guard: Option<tokio::sync::MutexGuard<'a, mpsc::Receiver<Value>>>,
    generation: &'a std::sync::atomic::AtomicU64,
}

impl std::ops::Deref for OutboundPump<'_> {
    type Target = mpsc::Receiver<Value>;
    fn deref(&self) -> &Self::Target {
        self.guard
            .as_ref()
            .expect("outbound pump guard is held until drop")
    }
}

impl std::ops::DerefMut for OutboundPump<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
            .as_mut()
            .expect("outbound pump guard is held until drop")
    }
}

impl Drop for OutboundPump<'_> {
    fn drop(&mut self) {
        // BUMP FIRST, then free the lock. This ordering is what makes
        // `stable_pump` sound, and the argument is a counting one:
        //
        // every handover moves the generation exactly twice — once here, once
        // in `lock_outbound` when the next holder takes it — and this bump
        // happens while we STILL HOLD the lock. So `(attached = true, gen =
        // g)` can only ever be observed while the holder that last left the
        // generation at `g` is the one holding: no other holder can reach the
        // lock without `g` having already moved. Two equal `(true, g)`
        // readings therefore prove no handover occurred between them, which
        // is exactly what `stable_pump` concludes from them.
        //
        // Releasing first (the original order) leaves a window of two
        // instructions in which the lock is free but neither bump has run: a
        // new holder can acquire there and a sample taken in that window
        // reads `(true, g)` — the previous holder's generation with the NEW
        // holder attached — so a real handover reports as a stable pump.
        //
        // That residual is recorded as open in #1562's PLAN, under
        // "Follow-ups identified during implementation": "`relayPumpAttached`
        // can still read `true` instead of `null` if a reconnect lands
        // between two adjacent statements of `OutboundPump::drop` ... Closing
        // it needs a holder id set under the lock — judged not worth it in
        // review round 4." (qontinui-dev-notes `plans/2026-09-16-remote-tab-
        // cannot-be-released-so-the-target-terminal-stays-claimed.md` on
        // origin/main — the note lives in the plan, NOT in a PR review, so
        // `gh pr view 1562` does not show it.) It does not need a holder id;
        // it needs these two statements in the other order.
        //
        // The concern the original order was reaching for — a bump while
        // still held reading as the same connection — does not arise, because
        // the comparison is against the EARLIER sample, and this bump moves
        // the generation away from whatever that sample saw.
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        drop(self.guard.take());
    }
}

static CLIENT: OnceLock<RemoteAttachClient> = OnceLock::new();

/// The process-wide client.
pub fn client() -> &'static RemoteAttachClient {
    CLIENT.get_or_init(RemoteAttachClient::new)
}

impl Default for RemoteAttachClient {
    fn default() -> Self {
        Self::new()
    }
}

/// The SOURCE role opens no attach while the tenant's `egress_terminal_stream`
/// switch is off: an attached pane sends keystrokes and resizes out through
/// the relay and pulls a terminal stream through it (plan
/// 2026-10-10-spec-front-end-phase-9-generic-boundary, Phase 7). Refused
/// before any frame is queued. The terminal being attached lives on another
/// device, so no local session — and no session tenant — exists to ask in:
/// the attach is judged by the strictest verdict across every bound tenant.
fn source_role_egress_check() -> Result<(), AttachError> {
    if crate::egress::permit_or_count_session(
        crate::egress::Flow::TerminalStream,
        crate::egress::SessionScope::Unresolved,
    ) {
        return Ok(());
    }
    Err(AttachError {
        code: AttachRefusal::EgressOff.code().to_string(),
        message: AttachRefusal::EgressOff.message().to_string(),
    })
}

impl RemoteAttachClient {
    pub fn new() -> Self {
        let (out_tx, out_rx) = mpsc::channel(OUTBOUND_QUEUE);
        Self {
            pump_generation: std::sync::atomic::AtomicU64::new(0),
            out_tx,
            out_rx: tokio::sync::Mutex::new(out_rx),
            panes: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            pending_create: Mutex::new(HashMap::new()),
            pending_end: Mutex::new(HashMap::new()),
            pending_output: Mutex::new(HashMap::new()),
            reattach_waiters: Mutex::new(HashMap::new()),
            reattach_requests: Mutex::new(Vec::new()),
            reconnected: tokio::sync::Notify::new(),
            renewer: Mutex::new(None),
            reattach_seq: AtomicU64::new(0),
            reconnect_gen: AtomicU64::new(0),
            #[cfg(test)]
            renewal_hook: Mutex::new(None),
            unregistered_logged: Mutex::new(HashSet::new()),
        }
    }

    /// Register the grant renewer (first registration wins; later calls are
    /// no-ops, so every tab open may call it).
    pub fn set_grant_renewer(&self, renewer: Arc<dyn GrantRenewer>) {
        if let Ok(mut slot) = self.renewer.lock() {
            if slot.is_none() {
                *slot = Some(renewer);
            }
        }
    }

    fn grant_renewer(&self) -> Option<Arc<dyn GrantRenewer>> {
        self.renewer.lock().ok()?.clone()
    }

    /// Queue `remote_terminal_attach` for `pane` under `reattach:<jti>#<n>`
    /// (one `n` per attempt) and return the receiver its outcome is reported
    /// on. Does NOT check the pump — the caller decides whether sending now
    /// is meaningful. Refuses a pane that has already finished: a reattach
    /// queued behind a closed tab's detach would re-bind the target terminal
    /// to a tab that no longer exists.
    pub fn send_reattach(
        &self,
        pane: &RemotePaneIo,
    ) -> Result<oneshot::Receiver<Result<(), AttachError>>, AttachError> {
        let closed = || AttachError {
            code: "pane_closed".to_string(),
            message: "the tab closed before the reattach was sent".to_string(),
        };
        if pane.is_finished() {
            return Err(closed());
        }
        let jti = pane.grant_jti();
        let seq = self.reattach_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let rid = format!("{REATTACH_PREFIX}{jti}#{seq}");
        let (tx, rx) = oneshot::channel();
        if let Ok(mut w) = self.reattach_waiters.lock() {
            w.insert(
                jti.clone(),
                ReattachWaiter {
                    rid: rid.clone(),
                    tx,
                },
            );
        }
        if let Err(e) = pane.send_reattach(&rid) {
            self.take_reattach_waiter(&jti);
            if e == REMOTE_PANE_CLOSED {
                return Err(closed());
            }
            return Err(AttachError {
                code: "relay_unavailable".to_string(),
                message: e,
            });
        }
        Ok(rx)
    }

    /// The pane's pending reattach waiter, whatever attempt it belongs to.
    fn take_reattach_waiter(&self, jti: &str) -> Option<oneshot::Sender<Result<(), AttachError>>> {
        self.reattach_waiters.lock().ok()?.remove(jti).map(|w| w.tx)
    }

    /// The pane's reattach waiter, ONLY when it belongs to the attempt `rid`
    /// names. A reply to an earlier, timed-out attempt resolves nothing.
    fn take_reattach_waiter_for(
        &self,
        jti: &str,
        rid: &str,
    ) -> Option<oneshot::Sender<Result<(), AttachError>>> {
        let mut w = self.reattach_waiters.lock().ok()?;
        if w.get(jti).is_some_and(|waiter| waiter.rid == rid) {
            w.remove(jti).map(|waiter| waiter.tx)
        } else {
            None
        }
    }

    fn queue_reattach(&self, req: ReattachRequest) {
        if let Ok(mut q) = self.reattach_requests.lock() {
            q.push(req);
        }
    }

    /// Panes waiting for a supervisor to be started.
    pub fn take_reattach_requests(&self) -> Vec<ReattachRequest> {
        self.reattach_requests
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    /// Swap a renewed grant into `pane` and re-key the routing table, so
    /// inbound frames for the NEW jti reach it and the old jti routes nowhere.
    /// Returns the jti it replaced.
    pub fn swap_grant(&self, pane: &Arc<RemotePaneIo>, renewed: &RenewedGrant) -> String {
        let old = pane.set_grant(
            renewed.grant_jti.clone(),
            renewed.grant.clone(),
            renewed.expires_at,
        );
        self.take_reattach_waiter(&old);
        if let Ok(mut panes) = self.panes.lock() {
            panes.remove(&old);
            panes.insert(renewed.grant_jti.clone(), pane.clone());
        }
        info!(
            old_grant_jti = %old,
            grant_jti = %renewed.grant_jti,
            terminal_id = %pane.terminal_id(),
            expires_at = ?renewed.expires_at,
            "remote attach: renewed the pane's expired grant"
        );
        old
    }

    /// Wait for a reattach outcome, bounded by `timeout`.
    async fn await_reattach(
        &self,
        pane: &RemotePaneIo,
        rx: oneshot::Receiver<Result<(), AttachError>>,
        timeout: Duration,
    ) -> Result<(), AttachError> {
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_canceled)) => Err(AttachError {
                code: "attach_canceled".to_string(),
                message: "the reattach waiter was dropped before a reply arrived".to_string(),
            }),
            Err(_elapsed) => {
                self.take_reattach_waiter(&pane.grant_jti());
                Err(AttachError {
                    code: "timeout".to_string(),
                    message: format!(
                        "no remote_terminal_attached for the reattach within {}s",
                        timeout.as_secs()
                    ),
                })
            }
        }
    }

    /// The sink a new [`RemotePaneIo`] writes into.
    pub fn sink(&self) -> Arc<dyn RemoteFrameSink> {
        Arc::new(self.out_tx.clone())
    }

    /// Queue one frame for the socket.
    pub fn send(&self, frame: Value) -> Result<(), String> {
        self.out_tx.send_frame(frame)
    }

    /// Exclusive access to the outbound queue for the life of one relay
    /// connection. The relay's pump holds the guard while it drains; when the
    /// connection ends the guard drops and the next connection takes over.
    ///
    /// The generation is bumped when a connection TAKES the pump and again
    /// when it LETS GO (see [`OutboundPump`]), and the release bump happens
    /// BEFORE the lock is freed — so no holder can ever be observed attached
    /// under a generation an earlier holder was last seen at, and a reading
    /// taken in the instant between a new holder acquiring the lock and
    /// bumping the counter still differs from one taken while the previous
    /// holder had it.
    pub async fn lock_outbound(&self) -> OutboundPump<'_> {
        let guard = self.out_rx.lock().await;
        self.pump_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        OutboundPump {
            guard: Some(guard),
            generation: &self.pump_generation,
        }
    }

    /// `(attached, generation)`: whether a relay connection currently holds
    /// the outbound pump — i.e. a frame queued now is drained onto a socket —
    /// plus which connection took it most recently. `false` means no
    /// connection holds it: a queued frame waits and is discarded by
    /// [`Self::discard_backlog`] when the next connection starts. The pump is
    /// the only holder of this lock ([`Self::lock_outbound`]), so a failed
    /// `try_lock` is the pump, never a contender. Two readings that differ in
    /// either half bracket a window in which the connection changed.
    /// `attached` means a connection HOLDS the pump, not that its socket is
    /// alive: a half-open socket still holds it until its write fails.
    pub fn outbound_pump_state(&self) -> (bool, u64) {
        let attached = self.out_rx.try_lock().is_err();
        (
            attached,
            self.pump_generation
                .load(std::sync::atomic::Ordering::Acquire),
        )
    }

    /// Drop every frame queued before this connection existed. The backend
    /// tore every attachment down when the previous socket dropped, so each
    /// queued input / resize / flow / detach would be refused as stale — and
    /// would go out BEFORE the `reattach:<jti>` frames
    /// [`Self::on_relay_connected`] queues. The pump calls this with the
    /// guard it holds for the connection's life, before the `connected` ack
    /// can queue the reattaches. Returns how many frames were discarded.
    pub fn discard_backlog(rx: &mut mpsc::Receiver<Value>) -> usize {
        let mut discarded = 0usize;
        while rx.try_recv().is_ok() {
            discarded += 1;
        }
        if discarded > 0 {
            info!(
                discarded,
                "remote attach: dropped outbound frames queued before this relay connection — the backend tore those attachments down; reattaching instead"
            );
        }
        discarded
    }

    /// Open a pending-output slot for `grant_jti`: from now until
    /// [`Self::register_pane`], `remote_terminal_output` for that jti is
    /// buffered instead of dropped.
    fn open_pending_output(&self, grant_jti: &str) {
        if let Ok(mut slots) = self.pending_output.lock() {
            slots.entry(grant_jti.to_string()).or_default();
        }
    }

    /// Buffer one decoded chunk if a slot is open. `false` when no slot.
    fn buffer_pending_output(&self, grant_jti: &str, bytes: Vec<u8>) -> bool {
        let Ok(mut slots) = self.pending_output.lock() else {
            return false;
        };
        let Some(slot) = slots.get_mut(grant_jti) else {
            return false;
        };
        slot.bytes += bytes.len();
        slot.chunks.push_back(bytes);
        while slot.bytes > PENDING_OUTPUT_CAP_BYTES && slot.chunks.len() > 1 {
            if let Some(oldest) = slot.chunks.pop_front() {
                slot.bytes -= oldest.len();
                warn!(
                    grant_jti,
                    dropped_bytes = oldest.len(),
                    cap = PENDING_OUTPUT_CAP_BYTES,
                    "remote attach: pre-registration output over cap — dropped the oldest chunk"
                );
            }
        }
        true
    }

    /// Record a settlement (exit / fatal error) against an OPEN slot. `false`
    /// when there is no slot, which is the caller's signal that the frame
    /// names no pane and no pending registration, and so is genuinely stray.
    ///
    /// First settlement wins: a target that sends a fatal error and then an
    /// exit for the same grant should surface the error, which is the more
    /// specific of the two.
    fn buffer_pending_settlement(&self, grant_jti: &str, settled: PendingSettlement) -> bool {
        let Ok(mut slots) = self.pending_output.lock() else {
            return false;
        };
        let Some(slot) = slots.get_mut(grant_jti) else {
            return false;
        };
        if slot.settled.is_none() {
            slot.settled = Some(settled);
        }
        true
    }

    /// Close and return the slot's chunks (empty when none).
    fn take_pending_output(&self, grant_jti: &str) -> (Vec<Vec<u8>>, Option<PendingSettlement>) {
        self.pending_output
            .lock()
            .ok()
            .and_then(|mut slots| slots.remove(grant_jti))
            .map(|slot| (slot.chunks.into_iter().collect(), slot.settled))
            .unwrap_or_default()
    }

    /// Forget any pre-registration output for a grant whose pane will never
    /// be registered (the attach was answered but the tab failed to open).
    pub fn discard_pending_output(&self, grant_jti: &str) {
        let _ = self.take_pending_output(grant_jti);
    }

    /// Present `grant` to the target through the relay and wait for the
    /// target's ring. Typed errors: the backend's `error {code}` refusals,
    /// the target's `remote_terminal_error`, and a local `timeout`.
    pub async fn attach(
        &self,
        grant: &str,
        cols: u16,
        rows: u16,
        timeout: Duration,
    ) -> Result<AttachedReply, AttachError> {
        source_role_egress_check()?;
        // No relay connection holds the outbound pump: a frame queued now is
        // discarded by the next connection's `discard_backlog`, so waiting out
        // the timeout would only end in blaming the target for a request that
        // never left this machine.
        //
        // The waiter is registered BEFORE the check: the pump lock is always
        // released before `on_relay_disconnected` drains `pending`, so either
        // that drain settles this waiter or this check sees the pump unheld.
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(request_id.clone(), tx);
        }
        // A caller that DROPS this future (a cancelled probe sweep, a timeout
        // wrapped around the attach) must not leave its waiter behind.
        let _pending = PendingEntryGuard {
            client: self,
            request_id: &request_id,
        };
        if !self.outbound_pump_state().0 {
            self.take_pending(&request_id);
            return Err(relay_not_connected("attach"));
        }
        let frame = json!({
            "type": "remote_terminal_attach",
            "request_id": request_id,
            "grant": grant,
            "cols": cols,
            "rows": rows,
        });
        if let Err(e) = self.send(frame) {
            self.take_pending(&request_id);
            return Err(AttachError {
                code: "relay_unavailable".to_string(),
                message: e,
            });
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_canceled)) => Err(AttachError {
                code: "attach_canceled".to_string(),
                message: "the attach request was dropped before a reply arrived".to_string(),
            }),
            Err(_elapsed) => {
                self.take_pending(&request_id);
                Err(AttachError {
                    code: "timeout".to_string(),
                    message: format!("no remote_terminal_attached within {}s", timeout.as_secs()),
                })
            }
        }
    }

    fn take_pending(&self, request_id: &str) -> Option<PendingAttach> {
        self.pending.lock().ok()?.remove(request_id)
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending.lock().map(|p| p.len()).unwrap_or(0)
    }

    fn take_pending_create(&self, request_id: &str) -> Option<PendingCreate> {
        self.pending_create.lock().ok()?.remove(request_id)
    }

    fn take_pending_end(&self, request_id: &str) -> Option<PendingEnd> {
        self.pending_end.lock().ok()?.remove(request_id)
    }

    /// END a session on another device (plan
    /// `2026-09-30-close-remote-sessions-from-the-local-runner`, Phase 3):
    /// send `remote_terminal_end` under the given grant and wait for the
    /// relay's `remote_terminal_ended`.
    ///
    /// The relay distinguishes its two paths by what the frame carries (the
    /// Phase 2 wire contract): an OPEN tab's grant, already attached on this
    /// socket, is named by `grant_jti` (plus the tab's `terminal_id`); a FRESH
    /// grant is carried as the `grant` JWT itself, exactly as
    /// `remote_terminal_attach` carries it, and is never attached first. The
    /// target resolves the terminal from the grant's session either way and
    /// only compares a named one. A CREATE grant closes the terminal it spawned
    /// ([`EndGrant::Create`]), resolved from the target's tombstone.
    ///
    /// Never fails: every non-answer is an [`EndReply`] with outcome
    /// `unknown` — a timeout is not an end.
    pub async fn end(&self, grant: EndGrant<'_>, force: bool, timeout: Duration) -> EndReply {
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending_end.lock() {
            pending.insert(request_id.clone(), tx);
        }
        // Removes the waiter on EVERY exit, including the one no `return`
        // spells: this future being DROPPED before it settles (the HTTP caller
        // of `/ui-bridge/tauri/invoke` disconnecting). Without it the entry
        // outlived its only reader until the next reconnect drained the map.
        // Removal is by a fresh uuid, so it never touches another end's slot,
        // and after a reply it is a no-op (the inbound arm already took it).
        let _waiter = PendingEndGuard {
            pending: &self.pending_end,
            request_id: request_id.clone(),
        };
        // See `attach`: an unheld pump means the frame would never be sent.
        if !self.outbound_pump_state().0 {
            self.take_pending_end(&request_id);
            let e = relay_not_connected("end");
            return EndReply::local(EndOutcome::Unknown, format!("{}: {}", e.code, e.message));
        }
        let mut frame = json!({
            "type": "remote_terminal_end",
            "request_id": request_id,
            "force": force,
        });
        match grant {
            EndGrant::Attached {
                grant_jti,
                terminal_id,
            } => {
                frame["grant_jti"] = json!(grant_jti);
                if let Some(t) = terminal_id.map(str::trim).filter(|t| !t.is_empty()) {
                    frame["terminal_id"] = json!(t);
                }
            }
            EndGrant::Fresh { grant } => {
                frame["grant"] = json!(grant);
            }
            EndGrant::Create { grant, terminal_id } => {
                frame["create_grant"] = json!(grant);
                frame["terminal_id"] = json!(terminal_id);
            }
        }
        if let Err(e) = self.send(frame) {
            self.take_pending_end(&request_id);
            return EndReply::local(EndOutcome::Unknown, format!("relay_unavailable: {e}"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_canceled)) => EndReply::local(
                EndOutcome::Unknown,
                "end_canceled: the end request was dropped before a reply arrived",
            ),
            Err(_elapsed) => {
                self.take_pending_end(&request_id);
                EndReply::local(
                    EndOutcome::Unknown,
                    format!(
                        "timeout: no remote_terminal_ended within {}s — the session may or may \
                         not have ended on the target",
                        timeout.as_secs()
                    ),
                )
            }
        }
    }

    /// Present a CREATE grant through the relay and wait for the target to
    /// spawn a PTY and answer `remote_terminal_created`.
    ///
    /// The three preference fields are forwarded **only when the caller set
    /// them**, so the target can tell "no preference — use your default" from
    /// "this one, and refuse it if you do not offer it". Nothing here is a
    /// path: `working_dir_key` is a LABEL into the target's own offered set
    /// and `intent_repo` a member of the target's own allowlist. A caller
    /// supplying a directory is the hole D2 closed, and this door does not
    /// accept one.
    pub async fn create(
        &self,
        grant: &str,
        cols: u16,
        rows: u16,
        title: Option<&str>,
        working_dir_key: Option<&str>,
        intent_repo: Option<&str>,
        timeout: Duration,
    ) -> Result<CreatedReply, AttachError> {
        source_role_egress_check()?;
        // See `attach`: an unheld pump means the frame would never be sent.
        // Registered before the check, for the reason `attach` gives.
        let request_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending_create.lock() {
            pending.insert(request_id.clone(), tx);
        }
        if !self.outbound_pump_state().0 {
            self.take_pending_create(&request_id);
            return Err(relay_not_connected("create"));
        }
        let mut frame = json!({
            "type": "remote_terminal_create",
            "request_id": request_id,
            "grant": grant,
            "cols": cols,
            "rows": rows,
        });
        for (key, value) in [
            ("title", title),
            ("working_dir_key", working_dir_key),
            ("intent_repo", intent_repo),
        ] {
            if let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) {
                frame[key] = json!(v);
            }
        }
        if let Err(e) = self.send(frame) {
            self.take_pending_create(&request_id);
            return Err(AttachError {
                code: "relay_unavailable".to_string(),
                message: e,
            });
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_canceled)) => Err(AttachError {
                code: "create_canceled".to_string(),
                message: "the create request was dropped before a reply arrived".to_string(),
            }),
            Err(_elapsed) => {
                self.take_pending_create(&request_id);
                Err(AttachError {
                    code: "timeout".to_string(),
                    message: format!(
                        "no remote_terminal_created within {}s. The grant is single-use; if the \
                         target did spawn a terminal it is running there unattached.",
                        timeout.as_secs()
                    ),
                })
            }
        }
    }

    /// Phase 5 lazy scrollback: ask the target for the ring range
    /// `[from, to)` a pane did not receive at attach and wait for the
    /// `remote_terminal_buffer` that answers it. The bytes are returned to
    /// the caller — NOT spliced into the pane's stream, which is past them.
    pub async fn request_history(
        &self,
        pane: &RemotePaneIo,
        from: u64,
        to: u64,
        timeout: Duration,
    ) -> Result<AttachedReply, AttachError> {
        pane.admit_frame("remote_terminal_buffer")
            .map_err(|message| AttachError {
                code: "pane_closed".to_string(),
                message,
            })?;
        let request_id = format!("{HISTORY_PREFIX}{}", Uuid::new_v4());
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(request_id.clone(), tx);
        }
        let _pending = PendingEntryGuard {
            client: self,
            request_id: &request_id,
        };
        let frame = json!({
            "type": "remote_terminal_buffer",
            "request_id": request_id,
            "grant_jti": pane.grant_jti(),
            "terminal_id": pane.terminal_id(),
            "from_offset": from,
            "to_offset": to,
        });
        if let Err(e) = self.send(frame) {
            self.take_pending(&request_id);
            return Err(AttachError {
                code: "relay_unavailable".to_string(),
                message: e,
            });
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_canceled)) => Err(AttachError {
                code: "history_canceled".to_string(),
                message: "the history request was dropped before a reply arrived".to_string(),
            }),
            Err(_elapsed) => {
                self.take_pending(&request_id);
                Err(AttachError {
                    code: "timeout".to_string(),
                    message: format!("no remote_terminal_buffer within {}s", timeout.as_secs()),
                })
            }
        }
    }

    /// The relay connection carrying every live pane dropped: write the
    /// in-band notice into each pane. Nothing closes — a drop is not an
    /// exit — and [`Self::on_relay_connected`] reattaches when it returns.
    pub fn on_relay_disconnected(&self) {
        // A create in flight has no pane to write a notice into and no
        // reconnect that can rescue it: the grant is single-use and the relay
        // dropped the attachment with the socket. Settle it NOW rather than
        // leaving the operator watching a spinner for the full create timeout
        // and then being told the target might be offline.
        let stranded: Vec<PendingCreate> = self
            .pending_create
            .lock()
            .map(|mut p| p.drain().map(|(_, tx)| tx).collect())
            .unwrap_or_default();
        for tx in stranded {
            let _ = tx.send(Err(AttachError {
                code: "relay_disconnected".to_string(),
                message: "the relay connection dropped while the create was in flight — the \
                          grant is spent whether or not the target spawned a terminal; retry \
                          mints a new one"
                    .to_string(),
            }));
        }
        // An END in flight cannot be answered on a new socket either. Whether
        // the target acted on it is not known — `unknown`, never `ended`.
        let stranded_ends: Vec<PendingEnd> = self
            .pending_end
            .lock()
            .map(|mut p| p.drain().map(|(_, tx)| tx).collect())
            .unwrap_or_default();
        for tx in stranded_ends {
            let _ = tx.send(EndReply::local(
                EndOutcome::Unknown,
                "relay_disconnected: the relay connection dropped while the end was in flight — \
                 the session may or may not have ended on the target",
            ));
        }
        // The same for an ATTACH still waiting for its first reply: the relay
        // released the attachment with the socket and the reply can never
        // arrive on a new one, so a "timeout" 20 s from now would mean nothing.
        // Settling it here is what lets a timeout mean "the target never
        // answered" (plan
        // `2026-09-17-remote-attach-to-a-pre-feature-target-times-out-silently`).
        // History requests share this map (`history:` keys) and are settled
        // too, with their own wording.
        let stranded_attaches: Vec<(String, PendingAttach)> = self
            .pending
            .lock()
            .map(|mut p| p.drain().collect())
            .unwrap_or_default();
        for (rid, tx) in stranded_attaches {
            let message = if rid.starts_with(HISTORY_PREFIX) {
                "the relay connection dropped before the target answered the history request"
            } else {
                "the relay connection dropped before the target answered the attach — retry mints \
                 a new grant"
            };
            let _ = tx.send(Err(AttachError {
                code: "relay_disconnected".to_string(),
                message: message.to_string(),
            }));
        }
        // A reattach in flight cannot be answered on the next connection
        // either; its supervisor retries once the relay returns.
        let stranded_reattaches: Vec<oneshot::Sender<Result<(), AttachError>>> = self
            .reattach_waiters
            .lock()
            .map(|mut w| w.drain().map(|(_, waiter)| waiter.tx).collect())
            .unwrap_or_default();
        for tx in stranded_reattaches {
            let _ = tx.send(Err(AttachError {
                code: "relay_disconnected".to_string(),
                message: "the relay connection dropped before the target answered the reattach"
                    .to_string(),
            }));
        }
        let panes: Vec<Arc<RemotePaneIo>> = self
            .panes
            .lock()
            .map(|p| p.values().filter(|p| !p.is_finished()).cloned().collect())
            .unwrap_or_default();
        if panes.is_empty() {
            return;
        }
        info!(
            live_panes = panes.len(),
            "remote attach: relay disconnected — live remote panes wait for reconnect"
        );
        for pane in panes {
            pane.note_relay_lost();
        }
    }

    /// Register a live pane for inbound routing by `grant_jti`. Finished
    /// panes are swept on every insert. Output buffered since the
    /// `remote_terminal_attached` reply is then delivered — after the seed
    /// ring, which `RemotePaneIo::new` already queued.
    ///
    /// Residual: a chunk the target emitted after it bound the grant but
    /// before it snapshotted the ring, and which the socket delivered AFTER
    /// the `attached` reply, is in both the ring and this buffer and is
    /// shown twice. Output frames carry no offset, so it cannot be spliced
    /// out here; the window is the target's bind→snapshot gap, a few
    /// microseconds inside one handler.
    pub fn register_pane(&self, pane: Arc<RemotePaneIo>) {
        let jti = pane.grant_jti().to_string();
        if let Ok(mut panes) = self.panes.lock() {
            panes.retain(|_, p| !p.is_finished());
            panes.insert(jti.clone(), pane.clone());
        }
        let (buffered, settled) = self.take_pending_output(&jti);
        if !buffered.is_empty() {
            debug!(
                grant_jti = %jti,
                chunks = buffered.len(),
                "remote attach: delivering output buffered before the pane registered"
            );
            for chunk in buffered {
                pane.push_output(&chunk);
            }
        }
        // A settlement that arrived inside the registration window, applied
        // AFTER its output so the operator sees the last bytes before the
        // pane closes. Without this the pane never settles and the tab stays
        // alive against a dead remote — see `PendingOutput::settled`.
        if let Some(settled) = settled {
            match settled {
                PendingSettlement::Exit { code } => {
                    info!(
                        grant_jti = %jti,
                        code,
                        "remote attach: applying the exit that arrived before registration"
                    );
                    pane.mark_exit(code);
                }
                PendingSettlement::Error { code, message } => {
                    warn!(
                        grant_jti = %jti,
                        code = %code,
                        "remote attach: applying the fatal error that arrived before registration"
                    );
                    pane.mark_error(&code, &message);
                }
            }
            self.drop_pane(&jti);
        }
    }

    pub fn pane(&self, grant_jti: &str) -> Option<Arc<RemotePaneIo>> {
        self.panes.lock().ok()?.get(grant_jti).cloned()
    }

    pub fn live_pane_count(&self) -> usize {
        self.panes
            .lock()
            .map(|p| p.values().filter(|p| !p.is_finished()).count())
            .unwrap_or(0)
    }

    fn drop_pane(&self, grant_jti: &str) {
        if let Ok(mut panes) = self.panes.lock() {
            panes.remove(grant_jti);
        }
    }

    /// Stop routing inbound frames to the pane holding `grant_jti` — the
    /// interactivity probe's pane, which has no tab to close and so no other
    /// door out of the routing table (plan
    /// `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`,
    /// A3). Any pre-registration output slot is discarded with it.
    pub fn forget_pane(&self, grant_jti: &str) {
        self.drop_pane(grant_jti);
        self.discard_pending_output(grant_jti);
    }

    /// Route one inbound frame. Returns `true` when this client consumed it.
    /// Handles `remote_terminal_created|attached|ended|output|exit|buffer|error|input_ack`
    /// and a generic `error` whose `request_id` names a pending attach, create
    /// or end.
    ///
    /// `created` was omitted from this list while its arm existed below, and
    /// the relay dispatcher did not route it either — the two omissions agreed
    /// with each other, which is part of why the gap survived.
    pub fn handle_inbound(&self, msg_type: &str, data: &Value) -> bool {
        let request_id = data.get("request_id").and_then(|v| v.as_str());
        let grant_jti = data.get("grant_jti").and_then(|v| v.as_str());
        match msg_type {
            "remote_terminal_attached" => {
                let Some(reply) = parse_attached(data) else {
                    warn!("remote attach: malformed remote_terminal_attached frame: {data}");
                    return true;
                };
                match request_id {
                    Some(rid) if rid.starts_with(REATTACH_PREFIX) => {
                        let waiter = self.take_reattach_waiter_for(&reply.grant_jti, rid);
                        match self.pane(&reply.grant_jti) {
                            // A renewed grant names the session, not the
                            // terminal: if the target bound it to a different
                            // terminal (the session's terminal was replaced),
                            // splicing that ring would interleave two streams.
                            Some(pane) if pane.terminal_id() != reply.terminal_id => {
                                warn!(
                                    grant_jti = %reply.grant_jti,
                                    pane_terminal = %pane.terminal_id(),
                                    reply_terminal = %reply.terminal_id,
                                    "remote attach: reattach bound a different remote terminal — not spliced"
                                );
                                // Closed HERE, before the next inbound frame:
                                // the target now streams the OTHER terminal
                                // under this jti, and none of it may reach
                                // this pane.
                                let message = format!(
                                    "the session's remote terminal is now {}, not {} — the \
                                     terminal this tab showed is gone",
                                    reply.terminal_id,
                                    pane.terminal_id()
                                );
                                pane.mark_error("attach_terminal_mismatch", &message);
                                self.drop_pane(&reply.grant_jti);
                                if let Some(tx) = waiter {
                                    let _ = tx.send(Err(AttachError {
                                        code: "attach_terminal_mismatch".to_string(),
                                        message,
                                    }));
                                }
                            }
                            Some(pane) => {
                                // Spliced HERE, on the inbound loop, so it lands
                                // in wire order ahead of any later output frame.
                                pane.note_reattached(&reply.grant_jti);
                                // Classify BEFORE the splice moves the offset.
                                let record = pane.record_reattach(
                                    rid,
                                    &reply.ring,
                                    REMOTE_ATTACH_TAIL_BYTES as u64,
                                );
                                pane.splice_replay(&reply.ring);
                                if let Err(e) = pane.reassert_flow() {
                                    debug!(
                                        grant_jti = %reply.grant_jti,
                                        error = %e,
                                        "remote attach: the pause in force could not be re-sent after the reattach"
                                    );
                                }
                                if record.arm == ReattachArm::FreshTail {
                                    warn!(
                                        grant_jti = %reply.grant_jti,
                                        have_offset = record.have_offset,
                                        start_offset = record.start_offset,
                                        ring_start_offset = ?record.ring_start_offset,
                                        lost_bytes_marked = record.lost_bytes_marked,
                                        "remote attach: reattach shipped a fresh tail although the \
                                         target's ring still held what this pane presented — a \
                                         FALSE loss was marked"
                                    );
                                }
                                info!(
                                    grant_jti = %reply.grant_jti,
                                    terminal_id = %reply.terminal_id,
                                    arm = ?record.arm,
                                    have_offset = record.have_offset,
                                    start_offset = record.start_offset,
                                    total_bytes_produced = record.total_bytes_produced,
                                    "remote attach: reattached after relay reconnect"
                                );
                                if let Some(tx) = waiter {
                                    let _ = tx.send(Ok(()));
                                }
                            }
                            None => {}
                        }
                    }
                    Some(rid) => match self.take_pending(rid) {
                        Some(tx) => {
                            // Open the buffer BEFORE the waiter is woken:
                            // this arm and the output arm run on the same
                            // inbound loop, so no output frame for this jti
                            // can be routed between here and the pane's
                            // registration without finding the slot. Frames
                            // before the reply were already in the ring.
                            let jti = reply.grant_jti.clone();
                            self.open_pending_output(&jti);
                            if tx.send(Ok(reply)).is_err() {
                                // The waiter timed out first: nobody will
                                // register a pane for this grant.
                                self.discard_pending_output(&jti);
                            }
                        }
                        None => warn!(
                            request_id = rid,
                            "remote attach: remote_terminal_attached with no pending request"
                        ),
                    },
                    None => warn!("remote attach: remote_terminal_attached without request_id"),
                }
                true
            }
            "remote_terminal_created" => {
                let Some(reply) = parse_created(data) else {
                    warn!("remote create: malformed remote_terminal_created frame: {data}");
                    return true;
                };
                match request_id.and_then(|rid| self.take_pending_create(rid)) {
                    Some(tx) => {
                        let _ = tx.send(Ok(reply));
                    }
                    None => warn!(
                        grant_jti = %reply.grant_jti,
                        terminal_id = %reply.terminal_id,
                        "remote create: remote_terminal_created with no pending request — a \
                         terminal was spawned on the target and nothing here is waiting for it"
                    ),
                }
                true
            }
            "remote_terminal_ended" => {
                let reply = parse_ended(data);
                match request_id.and_then(|rid| self.take_pending_end(rid)) {
                    Some(tx) => {
                        let _ = tx.send(reply);
                    }
                    None => warn!(
                        request_id = ?request_id,
                        outcome = reply.outcome.as_str(),
                        "remote end: remote_terminal_ended with no pending request"
                    ),
                }
                true
            }
            "remote_terminal_output" => {
                let Some(jti) = grant_jti else {
                    return true;
                };
                let bytes = match data
                    .get("data")
                    .and_then(|v| v.as_str())
                    .map(|s| STANDARD.decode(s))
                {
                    Some(Ok(bytes)) => bytes,
                    Some(Err(e)) => {
                        warn!("remote attach: undecodable output frame: {e}");
                        return true;
                    }
                    None => return true,
                };
                match self.pane(jti) {
                    Some(pane) => pane.push_output(&bytes),
                    None => {
                        if !self.buffer_pending_output(jti, bytes) {
                            debug!(grant_jti = jti, "remote attach: output for no live pane");
                        }
                    }
                }
                true
            }
            "remote_terminal_input_ack" => {
                // The target's answer to one `remote_terminal_input` (plan
                // `2026-09-20-remote-session-interactivity-…`, A1): routed to
                // the pane by `grant_jti`. An ack for no live pane (closed
                // tab, stale grant) has nothing to update and is dropped.
                // The relay strips the `remote` block and its own keys before
                // the ack reaches us, so the top-level `grant_jti` routes it and
                // `terminal_id`, when present, must agree with the pane's.
                match grant_jti.and_then(|jti| self.pane(jti)) {
                    Some(pane) => {
                        let tid = data.get("terminal_id").and_then(|v| v.as_str());
                        match tid {
                            Some(tid) if tid != pane.terminal_id() => warn!(
                                grant_jti = grant_jti.unwrap_or(""),
                                ack_terminal_id = tid,
                                pane_terminal_id = pane.terminal_id(),
                                "remote attach: input ack names a different terminal than the \
                                 pane its grant routes to — dropped"
                            ),
                            _ => pane.record_input_ack(data),
                        }
                    }
                    None => debug!(
                        grant_jti = grant_jti.unwrap_or(""),
                        "remote attach: input ack for no live pane — ignored"
                    ),
                }
                true
            }
            "remote_terminal_buffer" => {
                let Some(reply) = parse_attached(data) else {
                    warn!("remote attach: malformed remote_terminal_buffer frame: {data}");
                    return true;
                };
                // A history range the operator asked for resolves its waiter
                // (`request_history`) and is NOT spliced — the pane's stream
                // is already past it. Anything else — the target's resync
                // after a flow resume, an unsolicited ring — splices like a
                // reattach, from the last byte seen.
                //
                // A history answer does NOT stamp `last_frame_received`: that
                // receipt is "the live stream reached this pane through offset
                // N", and a history range is older bytes handed to the caller,
                // never spliced — stamping it would move the read receipt
                // without the stream having moved.
                if let Some(tx) = request_id
                    .filter(|rid| rid.starts_with(HISTORY_PREFIX))
                    .and_then(|rid| self.take_pending(rid))
                {
                    let _ = tx.send(Ok(reply));
                    return true;
                }
                if let Some(pane) = self.pane(&reply.grant_jti) {
                    pane.splice_replay(&reply.ring);
                }
                true
            }
            "remote_terminal_exit" => {
                let Some(jti) = grant_jti else {
                    return true;
                };
                let code = data
                    .get("exit_code")
                    .and_then(|v| v.as_i64())
                    .map(|c| c as i32)
                    .unwrap_or(0);
                if let Some(pane) = self.pane(jti) {
                    pane.mark_exit(code);
                    self.drop_pane(jti);
                } else if self.buffer_pending_settlement(jti, PendingSettlement::Exit { code }) {
                    // The pane is mid-registration: hold the exit and let
                    // `register_pane` apply it. Do NOT drop the slot here —
                    // that would discard the settlement we just recorded.
                    debug!(
                        grant_jti = jti,
                        code, "remote attach: exit before the pane registered — buffered"
                    );
                } else {
                    self.drop_pane(jti);
                }
                true
            }
            "remote_terminal_error" => {
                let code = data
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("remote_terminal_error")
                    .to_string();
                let message = data
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(tx) = request_id.and_then(|rid| self.take_pending(rid)) {
                    let _ = tx.send(Err(AttachError { code, message }));
                    return true;
                }
                // A refused remote CREATE arrives here too: the relay routes
                // the target's typed refusal back as `remote_terminal_error`
                // echoing THIS side's request id. Without this arm the waiter
                // sat until its timeout and reported "the target may be
                // offline" about a target that had answered in milliseconds.
                if let Some(tx) = request_id.and_then(|rid| self.take_pending_create(rid)) {
                    let _ = tx.send(Err(AttachError { code, message }));
                    return true;
                }
                // A target's refusal of a `terminal_end` (bad grant, missing
                // block, terminal mismatch), translated by the relay.
                //
                // Or the RELAY's report that it FORWARDED the end and can get
                // no answer (`end_reply_timeout`, `target_not_connected`,
                // `listener_lost`) — `unknown`, see [`end_error_reply`].
                if let Some(tx) = request_id.and_then(|rid| self.take_pending_end(rid)) {
                    let _ = tx.send(end_error_reply(
                        EndErrorFrame::RemoteTerminalError,
                        &code,
                        &message,
                    ));
                    return true;
                }
                // A refused RE-attach names the pane in its request id.
                let reattach_rid = request_id.filter(|r| r.starts_with(REATTACH_PREFIX));
                let jti = grant_jti.or_else(|| reattach_rid.and_then(reattach_jti));
                if let Some(jti) = jti {
                    self.settle_pane_error(jti, &code, &message, reattach_rid);
                }
                true
            }
            "error" => {
                // The backend's own refusal of a remote_terminal_attach
                // (attach_grant_invalid / _expired / _wrong_source) arrives as
                // a bare `error` correlated by request_id. A refused RE-attach
                // (`reattach:<jti>`) has no pending slot: the pane it names is
                // closed with the typed code rather than left hanging with a
                // target that no longer routes to it.
                if let Some(rid) = request_id.filter(|r| r.starts_with(REATTACH_PREFIX)) {
                    if let Some(jti) = reattach_jti(rid) {
                        let code = data.get("code").and_then(|v| v.as_str()).unwrap_or("error");
                        let message = data.get("message").and_then(|v| v.as_str()).unwrap_or("");
                        self.settle_pane_error(jti, code, message, Some(rid));
                    }
                    return true;
                }
                let code = data
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("error")
                    .to_string();
                let message = data
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(tx) = request_id.and_then(|rid| self.take_pending(rid)) {
                    let _ = tx.send(Err(AttachError { code, message }));
                    return true;
                }
                // The RELAY's own refusal of a `remote_terminal_create` —
                // `create_grant_invalid` / `_expired` / `_wrong_source`,
                // `target_not_connected`, `grant_consumed` — arrives as a bare
                // `error` correlated by the request id this side minted.
                if let Some(tx) = request_id.and_then(|rid| self.take_pending_create(rid)) {
                    let _ = tx.send(Err(AttachError { code, message }));
                    return true;
                }
                // The relay's refusal of a `remote_terminal_end` (grant
                // invalid / expired / not registered, target not connected).
                if let Some(tx) = request_id.and_then(|rid| self.take_pending_end(rid)) {
                    let _ = tx.send(end_error_reply(EndErrorFrame::BareError, &code, &message));
                    return true;
                }
                // The relay's per-frame refusal of an expired (or unknown)
                // grant arrives bare — a `grant_jti` and no request id of ours
                // — and by then the relay has already dropped the attachment
                // and detached the target. Settled like the eviction's
                // `remote_terminal_error`, so a live pane is renewed through
                // the reactive backstop; returned unconsumed, the tab silently
                // stopped accepting input.
                if matches!(
                    code.as_str(),
                    "attach_grant_expired" | "attach_grant_unknown"
                ) {
                    if let Some(jti) = grant_jti {
                        match self.pane(jti) {
                            Some(p) if p.is_reattaching() => {
                                // Every frame sent before the owner re-binds is
                                // refused this way; the owner has it in hand.
                                debug!(grant_jti = jti, code = %code, "remote attach: expiry refusal for a pane already being reattached");
                            }
                            // A live pane nothing can renew: the refusal may
                            // be spurious for it, so it stays open as it did
                            // before renewal existed — said once in the pane,
                            // since its input is not being accepted.
                            Some(p) if !p.is_finished() && !self.renewable(&p) => {
                                // Warned once per code per pane (the relay refuses
                                // EVERY frame this way): `note_grant_refused_unrenewable`
                                // says whether this call was the first. The pane is
                                // kept open on purpose — the same refusal reaches the
                                // sessionless interactivity-probe pane, which must
                                // survive — so the in-band notice is the signal.
                                if p.note_grant_refused_unrenewable(&code) {
                                    warn!(
                                        grant_jti = jti,
                                        code = %code,
                                        message = %message,
                                        "remote attach: expiry refusal for a pane that cannot be renewed — kept open, said once in the pane"
                                    );
                                } else {
                                    debug!(grant_jti = jti, code = %code, "remote attach: repeat expiry refusal for an unrenewable pane");
                                }
                            }
                            _ => self.settle_pane_error(jti, &code, &message, None),
                        }
                        return true;
                    }
                }
                // The relay holds no attachment for the grant a frame we sent
                // named. Consumed here: left to the relay's warn arm it was
                // one WARN per refused frame — 1874 of them for one closed tab
                // (coord finding b35c9f82; spaceship `.dev-logs`, grant
                // 01a0fc26-690d).
                if code == ATTACH_NOT_REGISTERED {
                    self.settle_not_registered(grant_jti, &message);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// A live pane whose expired grant a reattach supervisor can renew: a
    /// renewer is registered, the pane is open, and it knows its coord
    /// session. The one predicate the bare expiry arm and
    /// [`Self::settle_pane_error`] share, so they cannot drift.
    fn renewable(&self, pane: &RemotePaneIo) -> bool {
        self.grant_renewer().is_some() && !pane.is_finished() && pane.session_id().is_some()
    }

    /// An error frame for a live pane with no pending request to resolve:
    /// close the pane only for a code that means the attachment is gone
    /// (see [`FATAL_REMOTE_ERROR_CODES`]); otherwise keep it — one refused
    /// stale frame after a reconnect, or an `attach_terminal_mismatch`
    /// during a re-bind window, must not close a live tab with exit 1.
    ///
    /// A reattach supervisor waiting on this pane gets the error instead: it
    /// decides whether to retry, renew the grant, or close. And a
    /// `target_not_connected` for a live pane with no supervisor — the
    /// TARGET's socket dropped while ours stayed up, so no reconnect of ours
    /// will ever reattach it — queues one.
    ///
    /// Only a reply to the CURRENT attempt's `reattach:<jti>#<n>` frame (or,
    /// for a frame carrying no reattach id, a `target_not_connected`, which is
    /// retry-class whatever it answered) resolves the waiter: a refused stale
    /// INPUT frame answered `attach_terminal_mismatch`, or a late reply to an
    /// attempt that already timed out, must not be read as this attempt's
    /// verdict. And while a supervisor owns the
    /// pane, no other refusal closes it — the supervisor's next presentation
    /// gets the target's real answer and can renew an expired grant, which a
    /// close here would pre-empt.
    ///
    /// An `attach_grant_expired` / `attach_grant_unknown` for a LIVE pane with
    /// a session and a registered renewer is not closed either: the relay
    /// evicts an expired grant's attachment whether or not it is in use, and a
    /// pane whose scheduled renewal did not run (a laptop that slept through
    /// it, clock skew, an expiry coord did not report) is renewed through a
    /// supervisor instead. For a pane with no session or no renewer THIS
    /// function still closes it (the target's eviction is final); the relay's
    /// bare per-frame refusal never reaches here for such a pane — it stays
    /// open with one in-band notice (see `handle_inbound`).
    fn settle_pane_error(&self, jti: &str, code: &str, message: &str, reattach_rid: Option<&str>) {
        let waiter = match reattach_rid {
            Some(rid) => self.take_reattach_waiter_for(jti, rid),
            None if code == TARGET_NOT_CONNECTED => self.take_reattach_waiter(jti),
            None => None,
        };
        if let Some(tx) = waiter {
            let _ = tx.send(Err(AttachError {
                code: code.to_string(),
                message: message.to_string(),
            }));
            return;
        }
        if self.pane(jti).is_some_and(|p| p.is_reattaching()) {
            warn!(
                grant_jti = jti,
                code,
                message,
                "remote attach: refusal while a reattach supervisor owns the pane — left to it"
            );
            return;
        }
        if matches!(code, "attach_grant_expired" | "attach_grant_unknown") {
            if let Some(pane) = self.pane(jti).filter(|p| self.renewable(p)) {
                if pane.try_begin_reattach() {
                    warn!(
                        grant_jti = jti,
                        code,
                        message,
                        "remote attach: the live pane's grant was refused — renewing it through a reattach supervisor"
                    );
                    self.queue_reattach(ReattachRequest {
                        pane,
                        first: None,
                        announced_target_down: false,
                        sent_generation: self.reconnect_gen.load(Ordering::Acquire),
                        renewed_at: None,
                    });
                    return;
                }
                // Renewable, but another holder won the claim between the
                // check above and now: it owns the pane. Falling through
                // would close a pane that is being renewed.
                warn!(
                    grant_jti = jti,
                    code,
                    message,
                    "remote attach: refusal while another holder claimed the renewable pane — left to it"
                );
                return;
            }
        }
        if code == TARGET_NOT_CONNECTED {
            if let Some(pane) = self.pane(jti).filter(|p| !p.is_finished()) {
                if pane.try_begin_reattach() {
                    warn!(
                        grant_jti = jti,
                        message,
                        "remote attach: the target is not connected to the relay — reattaching when it returns"
                    );
                    pane.note_target_not_connected();
                    self.queue_reattach(ReattachRequest {
                        pane,
                        first: None,
                        announced_target_down: true,
                        sent_generation: self.reconnect_gen.load(Ordering::Acquire),
                        renewed_at: None,
                    });
                    return;
                }
            }
        }
        if is_fatal_remote_error(code) {
            if let Some(pane) = self.pane(jti) {
                pane.mark_error(code, message);
                self.drop_pane(jti);
            } else if self.buffer_pending_settlement(
                jti,
                PendingSettlement::Error {
                    code: code.to_string(),
                    message: message.to_string(),
                },
            ) {
                debug!(
                    grant_jti = jti,
                    code, "remote attach: fatal error before the pane registered — buffered"
                );
            } else {
                self.drop_pane(jti);
            }
        } else {
            warn!(
                grant_jti = jti,
                code,
                message,
                live_pane = self.pane(jti).is_some(),
                "remote attach: non-fatal remote error — pane kept; the next reattach re-binds it"
            );
        }
    }

    /// The relay's `attach_not_registered` for `jti` (plan
    /// `2026-10-03-a-live-remote-tab-dies-when-its-attach-grant-expires`, D2):
    ///
    /// - no live pane routes `jti` (closed, or the jti a renewal replaced):
    ///   consumed, logged once per jti at DEBUG;
    /// - a live pane a reattach supervisor or the renewal handoff owns:
    ///   consumed silently — frames sent between a grant swap and the new
    ///   bind are refused this way by design, and the owner re-binds;
    /// - a live pane nothing owns: the relay lost the attachment under a tab
    ///   that still works, so it is reattached like `target_not_connected`.
    fn settle_not_registered(&self, jti: Option<&str>, message: &str) {
        let Some(jti) = jti else {
            debug!(
                message,
                "remote attach: attach_not_registered naming no grant — consumed"
            );
            return;
        };
        match self.pane(jti).filter(|p| !p.is_finished()) {
            None => {
                let first = self
                    .unregistered_logged
                    .lock()
                    .map(|mut seen| {
                        if seen.len() >= MAX_GRANTS {
                            seen.clear();
                        }
                        seen.insert(jti.to_string())
                    })
                    .unwrap_or(false);
                if first {
                    debug!(
                        grant_jti = jti,
                        message,
                        "remote attach: attach_not_registered for a closed or renewed grant — \
                         consumed (further refusals for this grant are not logged)"
                    );
                }
            }
            Some(pane) if pane.try_begin_reattach() => {
                warn!(
                    grant_jti = jti,
                    message,
                    "remote attach: the relay no longer holds this live pane's attachment — reattaching"
                );
                self.queue_reattach(ReattachRequest {
                    pane,
                    first: None,
                    announced_target_down: false,
                    sent_generation: self.reconnect_gen.load(Ordering::Acquire),
                    renewed_at: None,
                });
            }
            Some(_) => {}
        }
    }

    /// The relay (re)connected: re-present every live pane's grant so the
    /// target re-binds and returns its ring, which
    /// [`Self::handle_inbound`] splices from the last byte seen.
    pub fn on_relay_connected(&self) {
        let generation = self.begin_reconnect();
        self.represent_panes(generation);
    }

    /// The first half of [`Self::on_relay_connected`]: bump the generation.
    /// Before any frame: a supervisor that sees this generation move after it
    /// sent its attempt knows that attempt went out on the OLD connection and
    /// presents again.
    fn begin_reconnect(&self) -> u64 {
        // SeqCst: the bump is followed by the claim CAS in `represent_panes`,
        // and a releasing holder stores the claim then loads this generation
        // — the store-then-load shape documented on `end_reattach`.
        let g = self.reconnect_gen.fetch_add(1, Ordering::SeqCst) + 1;
        std::sync::atomic::fence(Ordering::SeqCst);
        g
    }

    /// The second half of [`Self::on_relay_connected`]: present every live
    /// pane on the connection numbered `generation`.
    fn represent_panes(&self, generation: u64) {
        let panes: Vec<Arc<RemotePaneIo>> = self
            .panes
            .lock()
            .map(|p| p.values().filter(|p| !p.is_finished()).cloned().collect())
            .unwrap_or_default();
        if panes.is_empty() {
            return;
        }
        info!(
            live_panes = self.live_pane_count(),
            "remote attach: relay connected — re-presenting grants for live remote panes"
        );
        for pane in panes {
            // A pane whose supervisor is already running is woken by the
            // notify below and retries itself; a second frame here would race
            // it for the same waiter slot.
            // Recorded BEFORE the claim attempt: a holder that releases after
            // this point finds the marker and presents again.
            pane.note_reconnect_seen(generation);
            if !pane.try_begin_reattach() {
                continue;
            }
            pane.note_presented(generation);
            let first = match self.send_reattach(&pane) {
                Ok(rx) => Some(rx),
                Err(e) => {
                    warn!(
                        grant_jti = %pane.grant_jti(),
                        terminal_id = %pane.terminal_id(),
                        error = %e,
                        "remote attach: reattach frame not queued"
                    );
                    None
                }
            };
            self.queue_reattach(ReattachRequest {
                pane,
                first,
                announced_target_down: false,
                sent_generation: generation,
                renewed_at: None,
            });
        }
        self.reconnected.notify_waiters();
    }
}

/// What the reattach supervisor does with one refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReattachStep {
    Retry,
    Renew,
    Fatal,
}

/// Pure: classify a reattach refusal. `just_renewed` = a renewal happened
/// within the policy's learn window, so `attach_grant_unknown` is the target
/// still learning the new grant rather than a grant it lost.
fn classify_reattach_error(code: &str, just_renewed: bool) -> ReattachStep {
    match code {
        "attach_grant_expired" => ReattachStep::Renew,
        "attach_grant_unknown" if just_renewed => ReattachStep::Retry,
        "attach_grant_unknown" => ReattachStep::Renew,
        "attach_terminal_mismatch" => ReattachStep::Fatal,
        c if is_fatal_remote_error(c) => ReattachStep::Fatal,
        // target_not_connected, relay_disconnected / relay_unavailable,
        // timeout, attach_canceled, and anything this build does not know.
        _ => ReattachStep::Retry,
    }
}

/// Drive one pane back to attached — plan
/// `2026-10-02-remote-tab-that-loses-its-relay-never-reattaches`.
///
/// Re-presents the pane's grant (with `have_offset`) until the target
/// answers, retrying the transient refusals on `policy.backoff` (woken early
/// by a relay reconnect), renewing an expired grant through the registered
/// [`GrantRenewer`], and closing the pane WITH a notice on a settled refusal
/// or once `policy.window` is spent. Before this, a reattach was one frame
/// per SOURCE reconnect: a target a few seconds behind, or a grant past its
/// 15 minutes, left the tab on "relay connection lost" for good.
///
/// The window counts only time this runner's relay was connected: while it
/// is down the supervisor waits for the reconnect and the window is PAUSED
/// (not restarted — a relay that flaps does not buy a dead target unlimited
/// retries), so an outage on OUR side never closes a tab whose target is
/// fine. An attempt whose reply lands after a reconnect it was not sent on is
/// presented again on the new connection — and so is a pane whose reconnect
/// landed between this supervisor's success and its release (that reconnect
/// found the pane claimed and skipped it), in this same task.
pub async fn supervise_reattach(
    client: &RemoteAttachClient,
    req: ReattachRequest,
    policy: ReattachPolicy,
) {
    let ReattachRequest {
        pane,
        first,
        announced_target_down,
        sent_generation,
        renewed_at,
    } = req;
    let mut first = first.map(|rx| (rx, sent_generation));
    let mut announced = announced_target_down;
    let mut renewed_at = renewed_at;
    loop {
        let (outcome, presented_generation) = supervise_once(
            client,
            &pane,
            first.take(),
            announced,
            renewed_at.take(),
            &policy,
        )
        .await;
        announced = false;
        let succeeded = matches!(outcome, Some(Ok(())));
        // A closed pane that never settled would otherwise stay registered and
        // be re-claimed on every reconnect.
        if outcome.is_none() && pane.is_closed() {
            client.drop_pane(&pane.grant_jti());
        }
        if let Some(Err(e)) = outcome {
            if !pane.is_finished() {
                pane.mark_error(&e.code, &e.message);
            }
            client.drop_pane(&pane.grant_jti());
        }
        pane.end_reattach();
        // A reconnect that landed between the success and the release just
        // now found the pane still claimed and skipped it, so nothing has
        // presented on the new connection. Take the pane back and go again;
        // the next round checks the pump before it sends anything.
        // SeqCst: this load follows `end_reattach()`'s store (see there).
        let missed_a_reconnect =
            client.reconnect_gen.load(Ordering::SeqCst) != presented_generation;
        if !(succeeded && missed_a_reconnect && !pane.is_finished() && pane.try_begin_reattach()) {
            return;
        }
        debug!(
            grant_jti = %pane.grant_jti(),
            "remote attach: a reconnect landed as the reattach finished — presenting again"
        );
    }
}

/// One supervision round of [`supervise_reattach`]: the outcome (`None` when
/// the pane closed under it) and the relay generation a successful attempt
/// was presented on. `first` is a reattach already sent, with the generation
/// it was sent on; `renewed_at` a renewal made just before this round began.
async fn supervise_once(
    client: &RemoteAttachClient,
    pane: &Arc<RemotePaneIo>,
    mut first: Option<(oneshot::Receiver<Result<(), AttachError>>, u64)>,
    announced_target_down: bool,
    mut renewed_at: Option<tokio::time::Instant>,
    policy: &ReattachPolicy,
) -> (Option<Result<(), AttachError>>, u64) {
    let mut started = tokio::time::Instant::now();
    // When our relay went down, if it is down now: that span is added back
    // to `started` when it returns, pausing the window.
    let mut relay_down_since: Option<tokio::time::Instant> = None;
    let mut announced = announced_target_down;
    let mut attempt: u32 = 0;
    let mut renewals: u32 = u32::from(renewed_at.is_some());
    loop {
        if pane.is_finished() {
            return (None, 0);
        }
        // Armed BEFORE the pump check and the attempt, so a reconnect that
        // lands anywhere after this point still wakes this supervisor.
        let reconnected = client.reconnected.notified();
        tokio::pin!(reconnected);
        reconnected.as_mut().enable();
        if first.is_none() && !client.outbound_pump_state().0 {
            // Our own relay is down: nothing reaches the target, so wait for
            // it to return without spending the window (looking up now and
            // then only to notice a closed tab).
            relay_down_since.get_or_insert_with(tokio::time::Instant::now);
            tokio::select! {
                _ = &mut reconnected => {}
                _ = tokio::time::sleep(RELAY_DOWN_RECHECK) => {}
            }
            continue;
        }
        if let Some(down) = relay_down_since.take() {
            started += down.elapsed();
        }
        // The generation this attempt goes out on: for a frame sent before
        // this supervisor ran, the one it was SENT on, not the current one.
        let (sent, generation) = match first.take() {
            Some((rx, generation)) => (Ok(rx), generation),
            None => {
                let generation = client.reconnect_gen.load(Ordering::Acquire);
                pane.note_presented(generation);
                (client.send_reattach(pane), generation)
            }
        };
        let result = match sent {
            Ok(rx) => {
                let outcome = tokio::select! {
                    // A reply that is already in wins over a reconnect that
                    // is also in; the generation check below handles it.
                    biased;
                    r = client.await_reattach(pane, rx, policy.reply_timeout) => Some(r),
                    _ = &mut reconnected => None,
                };
                match outcome {
                    Some(r) => r,
                    // The relay reconnected while this attempt waited: it
                    // went out on the old connection, so present again on the
                    // new one now rather than waiting out the reply timeout.
                    None => {
                        client.take_reattach_waiter(&pane.grant_jti());
                        continue;
                    }
                }
            }
            Err(e) => Err(e),
        };
        let err = match result {
            // A reconnect landed after this attempt was sent: the target may
            // have re-bound on the OLD connection only, so present again.
            Ok(()) if client.reconnect_gen.load(Ordering::Acquire) != generation => continue,
            Ok(()) => {
                info!(
                    grant_jti = %pane.grant_jti(),
                    attempts = attempt + 1,
                    renewals,
                    "remote attach: reattach supervisor done — pane live"
                );
                return (Some(Ok(())), generation);
            }
            Err(e) => e,
        };
        // A pane released (closed by the user) but never settled has nothing
        // left to reattach: stop quietly rather than retry for the whole
        // window, and leave the pane's exit to whoever closed it.
        if pane.is_finished() || pane.is_closed() {
            return (None, 0);
        }
        let just_renewed = renewed_at.is_some_and(|t| t.elapsed() < policy.learn_window);
        match classify_reattach_error(&err.code, just_renewed) {
            ReattachStep::Retry => {}
            ReattachStep::Fatal => return (Some(Err(err)), 0),
            ReattachStep::Renew => {
                if renewals >= policy.max_renewals {
                    return (Some(Err(err)), 0);
                }
                let (Some(renewer), Some(session)) = (
                    client.grant_renewer(),
                    pane.session_id().map(str::to_string),
                ) else {
                    return (Some(Err(err)), 0);
                };
                let target = pane.target_device_id().map(str::to_string);
                match renewer.renew(&session, target.as_deref()).await {
                    Ok(_) if pane.is_finished() || pane.is_closed() => return (None, 0),
                    Ok(renewed) => {
                        client.swap_grant(pane, &renewed);
                        renewals += 1;
                        renewed_at = Some(tokio::time::Instant::now());
                        continue;
                    }
                    Err(e) => {
                        return (
                            Some(Err(AttachError {
                                code: "attach_grant_renew_failed".to_string(),
                                message: format!(
                                    "{} — renewing the grant failed: {e}",
                                    err.message
                                ),
                            })),
                            0,
                        )
                    }
                }
            }
        }
        if err.code == TARGET_NOT_CONNECTED && !announced {
            announced = true;
            pane.note_target_not_connected();
        }
        attempt += 1;
        if started.elapsed() >= policy.window {
            return (
                Some(Err(AttachError {
                    code: "reattach_gave_up".to_string(),
                    message: format!(
                        "no reattach after {}s and {attempt} attempts; last answer {} ({})",
                        policy.window.as_secs(),
                        err.code,
                        err.message
                    ),
                })),
                0,
            );
        }
        debug!(
            grant_jti = %pane.grant_jti(),
            attempt,
            code = %err.code,
            "remote attach: reattach refused — retrying"
        );
        tokio::select! {
            _ = tokio::time::sleep(policy.delay(attempt)) => {}
            _ = &mut reconnected => {}
        }
    }
}

/// Start a supervisor for every queued reattach request on the process-wide
/// client. Needs a tokio runtime; without one the claim is released so a
/// later reconnect can try again.
fn spawn_reattach_tasks(c: &'static RemoteAttachClient) {
    for req in c.take_reattach_requests() {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(supervise_reattach(c, req, ReattachPolicy::default()));
            }
            Err(_) => {
                warn!("remote attach: no tokio runtime — reattach supervisor not started");
                req.pane.end_reattach();
            }
        }
    }
}

/// Removes a request's entry from `pending` when the request future ends —
/// normally a no-op (the reply or the timeout arm already took it), but the
/// only cleanup when the future is DROPPED mid-wait.
struct PendingEntryGuard<'a> {
    client: &'a RemoteAttachClient,
    request_id: &'a str,
}

impl Drop for PendingEntryGuard<'_> {
    fn drop(&mut self) {
        let _ = self.client.take_pending(self.request_id);
    }
}

/// Which frame a correlated end error arrived as — the half of the mapping the
/// code alone cannot supply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndErrorFrame {
    /// `{"type":"remote_terminal_error", code, request_id}` — the end WAS
    /// forwarded to the target. Either the target refused it, or the relay
    /// lost the way to its answer.
    RemoteTerminalError,
    /// `{"type":"error", code, request_id}` — the relay refused the end or
    /// could not forward it: nothing reached the target.
    BareError,
}

/// `remote_terminal_error` codes meaning the end was FORWARDED and no answer
/// can come: the relay's `pending_end` TTL lapsed (`end_reply_timeout`), or
/// the target's connection (`target_not_connected`) or the relay's listener
/// for it (`listener_lost`) went away after the forward. The target may be
/// mid-`/exit`, so these are `unknown`, never `refused`.
const END_FORWARDED_UNANSWERED_CODES: &[&str] = &[
    END_REPLY_TIMEOUT_CODE,
    "target_not_connected",
    "listener_lost",
];

/// Map a correlated error on an end to its reply, on frame TYPE plus code —
/// never on the code alone, because `target_not_connected` means opposite
/// things on the two frames:
///
/// - `remote_terminal_error` + a code in [`END_FORWARDED_UNANSWERED_CODES`] →
///   `unknown` (forwarded, unanswerable); any other code → `refused` (the
///   target's own refusal: bad grant, missing block, terminal mismatch).
/// - bare `error` → always `refused`: nothing was forwarded
///   (`target_not_connected` here means never sent), or the relay refused it
///   (`end_already_pending`, grant invalid / expired / not registered).
///
/// The code leads the reason so the caller can branch on it (e.g. an expired
/// open-tab grant → mint). None of these closes an open tab: a correlated end
/// error resolves the end's waiter and returns before any pane is settled.
fn end_error_reply(frame: EndErrorFrame, code: &str, message: &str) -> EndReply {
    let reason = if message.is_empty() {
        code.to_string()
    } else {
        format!("{code}: {message}")
    };
    let outcome = match frame {
        EndErrorFrame::RemoteTerminalError if END_FORWARDED_UNANSWERED_CODES.contains(&code) => {
            EndOutcome::Unknown
        }
        EndErrorFrame::RemoteTerminalError | EndErrorFrame::BareError => EndOutcome::Refused,
    };
    EndReply::local(outcome, reason)
}

/// The relay's code for an end whose target never answered within its
/// `pending_end` TTL (75 s).
pub const END_REPLY_TIMEOUT_CODE: &str = "end_reply_timeout";

/// The wall clock a renewal schedule reads `expires_at` against. A parameter,
/// not a call to `Utc::now`, so a test can drive it from tokio's paused clock
/// and move it the way a suspend does.
pub(crate) type WallClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Longest single sleep of a renewal schedule. The deadline is recomputed
/// from the wall clock after every wake, so a machine that suspended through
/// it renews within this long of resuming — tokio's clock does not count a
/// suspend on every platform, coord's expiry does.
const RENEW_RECHECK: Duration = Duration::from_secs(60);

/// How long from `now` until `at` on the wall clock; zero once it has passed.
fn wall_until(at: DateTime<Utc>, now: DateTime<Utc>) -> Duration {
    (at - now).to_std().unwrap_or(Duration::ZERO)
}

/// `Some` while the pane is still alive and open.
fn live_pane(pane: &Weak<RemotePaneIo>) -> Option<Arc<RemotePaneIo>> {
    pane.upgrade()
        .filter(|p| !p.is_finished() && !p.is_closed())
}

/// Renew `pane`'s grant [`RENEW_LEAD`] before each expiry, for as long as the
/// pane lives — plan
/// `2026-10-03-a-live-remote-tab-dies-when-its-attach-grant-expires` (D1).
/// Called once when a remote tab's pane is registered; every later grant the
/// pane takes (this schedule's own renewals, and a reattach supervisor's) is
/// scheduled by the same task. Needs a tokio runtime; without one the pane
/// keeps only the reactive renewal in `settle_pane_error`.
pub fn schedule_grant_renewal(client: &'static RemoteAttachClient, pane: &Arc<RemotePaneIo>) {
    schedule_grant_renewal_with(client, pane, Arc::new(Utc::now));
}

/// [`schedule_grant_renewal`] against an explicit wall clock.
fn schedule_grant_renewal_with(
    client: &'static RemoteAttachClient,
    pane: &Arc<RemotePaneIo>,
    clock: WallClock,
) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(renew_grants_before_expiry(
                client,
                Arc::downgrade(pane),
                ReattachPolicy::default(),
                clock,
            ));
        }
        Err(_) => warn!(
            grant_jti = %pane.grant_jti(),
            "remote attach: no tokio runtime — the pane's grant is not renewed ahead of expiry"
        ),
    }
}

/// The per-pane renewal schedule behind [`schedule_grant_renewal`]. Holds the
/// pane weakly, so a closed tab is not kept alive by its timer.
///
/// A grant that is ALREADY inside [`RENEW_LEAD`] when the pane takes it gets
/// no scheduled renewal: renewing it would mint at once, and a local clock
/// running ahead of coord's would do that to every grant, back to back. That
/// is logged once per pane and left to the reactive path (the relay's expiry
/// refusal). A grant that entered the lead while this task slept — a suspend —
/// is renewed as soon as the task wakes.
async fn renew_grants_before_expiry(
    client: &'static RemoteAttachClient,
    pane: Weak<RemotePaneIo>,
    policy: ReattachPolicy,
    clock: WallClock,
) {
    let mut skew_warned = false;
    loop {
        let Some(p) = live_pane(&pane) else {
            return;
        };
        let jti = p.grant_jti();
        let expires_at = p.grant_expires_at();
        drop(p);
        match expires_at {
            None => debug!(
                grant_jti = %jti,
                "remote attach: coord reported no usable expiry for this grant — no scheduled \
                 renewal; an expiry refusal renews it reactively"
            ),
            Some(at) if wall_until(at, clock()) <= RENEW_LEAD => {
                if !skew_warned {
                    skew_warned = true;
                    warn!(
                        grant_jti = %jti,
                        expires_at = %at,
                        now = %clock(),
                        lead_secs = RENEW_LEAD.as_secs(),
                        "remote attach: a newly installed grant already expires within the \
                         renewal lead — this clock may run ahead of coord's; no scheduled \
                         renewal, an expiry refusal renews it reactively"
                    );
                }
            }
            Some(at) => {
                loop {
                    let left = wall_until(at, clock()).saturating_sub(RENEW_LEAD);
                    if left.is_zero() {
                        break;
                    }
                    tokio::time::sleep(left.min(RENEW_RECHECK)).await;
                    match live_pane(&pane) {
                        None => return,
                        Some(p) if p.grant_jti() != jti => break,
                        Some(_) => {}
                    }
                }
                let Some(p) = live_pane(&pane) else {
                    return;
                };
                // A supervisor renewed it while we slept: schedule the new one.
                if p.grant_jti() == jti {
                    renew_ahead_of_expiry(client, &p, &jti, at, &policy, &clock).await;
                }
            }
        }
        // Wait for whatever replaces this grant — the handoff above, or a
        // reattach supervisor's renewal — and schedule that one.
        loop {
            let Some(p) = live_pane(&pane) else {
                return;
            };
            if p.grant_jti() != jti {
                break;
            }
            drop(p);
            tokio::time::sleep(RENEW_RETRY_CEILING).await;
        }
    }
}

/// Renew `pane`'s grant `jti` before it expires at `at`. Mint FIRST, under
/// the pane's reattach claim, so a refused mint leaves the live attachment
/// untouched: it is retried every `min(60 s, time-to-expiry / 2)` (at least
/// 1 s) until expiry, when the pane is handed to a reattach supervisor that
/// renews it on its expiry refusal. A pane a
/// supervisor already owns is retried on the same cadence. Returns once the
/// pane has been handed to a supervisor under the new grant, or the grant can
/// no longer be renewed ahead of time.
///
/// The claim makes `on_relay_connected` skip the pane, so a relay reconnect
/// while the claim is held must be noticed HERE: the reconnect is armed with
/// the claim, a refused mint after one hands the OLD grant to a supervisor
/// (the pane would otherwise sit unattached), and the handoff cuts its learn
/// wait short.
async fn renew_ahead_of_expiry(
    client: &'static RemoteAttachClient,
    pane: &Arc<RemotePaneIo>,
    jti: &str,
    at: DateTime<Utc>,
    policy: &ReattachPolicy,
    clock: &WallClock,
) {
    let (Some(renewer), Some(session)) = (
        client.grant_renewer(),
        pane.session_id().map(str::to_string),
    ) else {
        debug!(
            grant_jti = jti,
            "remote attach: no renewer or no session for the pane — its grant is not renewed \
             ahead of expiry"
        );
        return;
    };
    let target = pane.target_device_id().map(str::to_string);
    loop {
        if pane.is_finished() || pane.is_closed() || pane.grant_jti() != jti {
            return;
        }
        let left = wall_until(at, clock());
        if left.is_zero() {
            if pane.try_begin_reattach() {
                hand_off_to_a_reattach_task(client, pane, jti, policy);
            }
            return;
        }
        let retry_in = RENEW_RETRY_CEILING.min(left / 2).max(RENEW_RETRY_FLOOR);
        // Armed, and the generation read, BEFORE the claim: a reconnect that
        // lands between the two must not be missed.
        let reconnected = client.reconnected.notified();
        tokio::pin!(reconnected);
        reconnected.as_mut().enable();
        let generation = client.reconnect_gen.load(Ordering::Acquire);
        if pane.try_begin_reattach() {
            #[cfg(test)]
            client.renewal_point(RenewalPoint::AfterClaim);
            match renewer.renew(&session, target.as_deref()).await {
                Ok(renewed) => {
                    hand_over_renewed_grant(
                        client,
                        pane,
                        renewed,
                        at,
                        policy,
                        clock,
                        reconnected,
                        generation,
                    )
                    .await;
                    return;
                }
                Err(e) if client.reconnect_gen.load(Ordering::Acquire) != generation => {
                    warn!(
                        grant_jti = jti,
                        error = %e,
                        "remote attach: renewing the grant ahead of expiry was refused across a \
                         relay reconnect — reattaching under the current grant, then retrying"
                    );
                    spawn_reattach_task(client, pane, None, policy);
                }
                Err(e) if wall_until(at, clock()).is_zero() => {
                    warn!(
                        grant_jti = jti,
                        error = %e,
                        "remote attach: renewing the grant ahead of expiry was refused"
                    );
                    hand_off_to_a_reattach_task(client, pane, jti, policy);
                    return;
                }
                Err(e) => {
                    #[cfg(test)]
                    client.renewal_point(RenewalPoint::BeforeRelease);
                    pane.end_reattach();
                    // Released without presenting: a reconnect that skipped
                    // this claimed pane must not be lost.
                    represent_if_reconnect_missed(client, pane, policy);
                    warn!(
                        grant_jti = jti,
                        error = %e,
                        retry_in_secs = retry_in.as_secs(),
                        "remote attach: renewing the grant ahead of expiry was refused — the \
                         attachment is untouched; retrying"
                    );
                }
            }
        } else {
            debug!(
                grant_jti = jti,
                "remote attach: a reattach supervisor owns the pane — the scheduled renewal waits"
            );
        }
        tokio::time::sleep(retry_in).await;
    }
}

/// A claim holder that released WITHOUT presenting calls this right after
/// `end_reattach()`: a relay reconnect that found the pane claimed skipped it
/// (after recording its generation on the pane), so nothing has presented on
/// the new connection. Take the pane back and hand it to a supervisor. A
/// failed re-claim means a new holder owns the pane, which sees the marker
/// itself.
fn represent_if_reconnect_missed(
    client: &'static RemoteAttachClient,
    pane: &Arc<RemotePaneIo>,
    policy: &ReattachPolicy,
) {
    if pane.reconnect_missed()
        && !pane.is_finished()
        && !pane.is_closed()
        && pane.try_begin_reattach()
    {
        debug!(
            grant_jti = %pane.grant_jti(),
            "remote attach: a reconnect landed while the claim was held — presenting again"
        );
        spawn_reattach_task(client, pane, None, policy);
    }
}

/// The scheduled renewal gives up at expiry and hands the pane (whose claim
/// the caller holds) to a reattach supervisor. An expiry refusal that arrived
/// while the mint held the claim was consumed as "left to the owner", so
/// nothing else would ever recover this pane; the supervisor presents the
/// grant, is refused `attach_grant_expired`, and renews on its own path.
fn hand_off_to_a_reattach_task(
    client: &'static RemoteAttachClient,
    pane: &Arc<RemotePaneIo>,
    jti: &str,
    policy: &ReattachPolicy,
) {
    warn!(
        grant_jti = jti,
        "remote attach: the grant expired before it could be renewed ahead of time — a \
         reattach supervisor renews it"
    );
    spawn_reattach_task(client, pane, None, policy);
}

/// Hand `pane` (whose reattach claim the caller holds) to a reattach
/// supervisor, which releases the claim when it is done.
fn spawn_reattach_task(
    client: &'static RemoteAttachClient,
    pane: &Arc<RemotePaneIo>,
    renewed_at: Option<tokio::time::Instant>,
    policy: &ReattachPolicy,
) {
    tokio::spawn(supervise_reattach(
        client,
        ReattachRequest {
            pane: pane.clone(),
            first: None,
            announced_target_down: false,
            sent_generation: client.reconnect_gen.load(Ordering::Acquire),
            renewed_at,
        },
        policy.clone(),
    ));
}

/// The renewal handoff, run under the pane's reattach claim with a freshly
/// minted grant in hand: give the target time to learn it (bounded by the
/// learn window and by the old grant's expiry less a margin), swap it in so
/// every writer stamps the new jti, release the OLD grant's binding with its
/// own `remote_terminal_detach`, then hand the pane to a reattach supervisor
/// that re-presents the new grant with `have_offset`. The detach and the
/// attach leave on the same socket in that order, so the relay releases the
/// old binding before the new grant binds. Writes nothing into the pane.
///
/// The old-jti detach is deliberately NOT `RemotePaneIo`'s own detach: that
/// one latches per pane and names the current jti, so it would release the
/// NEW grant, or swallow the tab's real close-time detach.
///
/// A relay reconnect since the claim (`generation` moved; `reconnected` ends
/// the wait early) skips both the rest of the learn wait and the old-jti
/// detach: the reconnect skipped this claimed pane, so it is unattached until
/// the supervisor presents, and the old binding went with the old socket.
#[allow(clippy::too_many_arguments)]
async fn hand_over_renewed_grant(
    client: &'static RemoteAttachClient,
    pane: &Arc<RemotePaneIo>,
    renewed: RenewedGrant,
    at: DateTime<Utc>,
    policy: &ReattachPolicy,
    clock: &WallClock,
    reconnected: std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>,
    generation: u64,
) {
    let reconnected_since = || client.reconnect_gen.load(Ordering::Acquire) != generation;
    if !reconnected_since() {
        let learn_until = at - chrono::Duration::seconds(RENEW_EXPIRY_MARGIN.as_secs() as i64);
        let wait = policy.learn_window.min(wall_until(learn_until, clock()));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = reconnected => {}
        }
    }
    if pane.is_finished() || pane.is_closed() {
        pane.end_reattach();
        return;
    }
    let old = client.swap_grant(pane, &renewed);
    if reconnected_since() {
        debug!(
            old_grant_jti = %old,
            "remote attach: the relay reconnected during the renewal — the old grant's binding \
             went with the old socket, no detach sent"
        );
    } else if let Err(e) = client.send(json!({
        "type": "remote_terminal_detach",
        "grant_jti": old,
        "terminal_id": pane.terminal_id(),
    })) {
        warn!(
            old_grant_jti = %old,
            error = %e,
            "remote attach: the renewed-away grant's detach could not be queued — the relay \
             holds its binding until it expires, and the reattach retries until then"
        );
    }
    spawn_reattach_task(client, pane, Some(tokio::time::Instant::now()), policy);
}

/// What the relay calls on every `connected`: re-present every live pane and
/// start their supervisors.
pub fn relay_connected() {
    let c = client();
    c.on_relay_connected();
    spawn_reattach_tasks(c);
}

/// What the relay calls for every inbound remote-terminal frame: route it,
/// then start any supervisor routing decided a pane needs.
pub fn route_inbound(msg_type: &str, data: &Value) -> bool {
    let c = client();
    let consumed = c.handle_inbound(msg_type, data);
    spawn_reattach_tasks(c);
    consumed
}

const REATTACH_PREFIX: &str = "reattach:";

/// The jti a `reattach:<jti>#<n>` request id names (`#<n>` optional).
fn reattach_jti(rid: &str) -> Option<&str> {
    let rest = rid.strip_prefix(REATTACH_PREFIX)?;
    let jti = rest.split('#').next().unwrap_or(rest);
    (!jti.is_empty()).then_some(jti)
}
const HISTORY_PREFIX: &str = "history:";

/// Parse the shared shape of `remote_terminal_attached` / `remote_terminal_buffer`.
fn parse_attached(data: &Value) -> Option<AttachedReply> {
    let grant_jti = data.get("grant_jti")?.as_str()?.to_string();
    let terminal_id = data.get("terminal_id")?.as_str()?.to_string();
    let raw = data
        .get("buffer")
        .or_else(|| data.get("data"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let buffer = STANDARD.decode(raw).ok()?;
    Some(AttachedReply {
        grant_jti,
        terminal_id,
        ring: AttachedRing {
            buffer,
            start_offset: data
                .get("start_offset")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            total_bytes_produced: data
                .get("total_bytes_produced")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            history_start: data.get("ring_start_offset").and_then(|v| v.as_u64()),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::pane_io::PaneIo;
    use crate::terminal::remote_pane_io::{
        REATTACHED_MARKER, RELAY_LOST_MARKER, TARGET_NOT_CONNECTED_MARKER,
    };
    use std::io::Write as _;
    use std::sync::Mutex as StdMutex;

    /// Plan 2026-09-16 Phase 1: the pump state reads "attached" exactly while
    /// a connection holds `lock_outbound`, and a new connection bumps the
    /// generation so a close spanning a reconnect is detectable.
    #[tokio::test]
    async fn outbound_pump_state_tracks_the_connection_holding_the_pump() {
        let client = RemoteAttachClient::new();
        let (attached, g0) = client.outbound_pump_state();
        assert!(!attached);
        {
            let _pump = client.lock_outbound().await;
            let (attached, g1) = client.outbound_pump_state();
            assert!(attached);
            assert_eq!(g1, g0 + 1);
        }
        // Letting go bumps it too, so take-then-release is never mistaken
        // for the same connection still holding the pump.
        assert_eq!(client.outbound_pump_state(), (false, g0 + 2));
        let _next = client.lock_outbound().await;
        assert_eq!(client.outbound_pump_state(), (true, g0 + 3));
    }

    /// A CONTENDED handover: a second connection is queued on the pump when
    /// the first lets go. Whatever the new holder observes must never equal
    /// what was observed while the old holder had it, so `stable_pump` reports
    /// the window as unknown rather than as a pump that never moved.
    ///
    /// This pins the two bumps a handover must produce. It does NOT pin the
    /// statement ORDER inside `OutboundPump::drop` — a two-instruction
    /// interleaving is not reachable from a unit test — and that order is
    /// argued by the counting argument written there instead: the release
    /// bump happens while the lock is still held, so no successor can be
    /// observed attached under a generation its predecessor was last seen at.
    #[tokio::test]
    async fn a_queued_connection_taking_over_the_pump_is_never_a_stable_reading() {
        use crate::commands::remote_attach::stable_pump;
        use std::sync::Arc;

        let client = Arc::new(RemoteAttachClient::new());
        let (_, g0) = client.outbound_pump_state();

        let pump = client.lock_outbound().await;
        let held = client.outbound_pump_state();
        assert_eq!(held, (true, g0 + 1));

        let queued = Arc::clone(&client);
        let waiter = tokio::spawn(async move {
            let _taken = queued.lock_outbound().await;
            queued.outbound_pump_state()
        });
        // Give the waiter a chance to block on the lock before we release it.
        tokio::task::yield_now().await;

        drop(pump);
        let observed = waiter.await.expect("the queued connection took the pump");

        assert_ne!(
            observed, held,
            "a handover must move the generation away from the previous holder's reading"
        );
        assert!(
            observed.1 >= g0 + 3,
            "a handover bumps twice (release + take), got {observed:?} from g0={g0}"
        );
        assert_eq!(
            stable_pump(held, observed),
            None,
            "a close spanning this handover must report the pump as unknown"
        );
    }

    const NOW: u64 = 1_700_000_000;

    fn grant(jti: &str, terminal: Option<&str>, expires_at: u64) -> AttachGrant {
        AttachGrant {
            grant_jti: jti.to_string(),
            source_device_id: "src-device".to_string(),
            session_id: Uuid::from_u128(7),
            terminal_id: terminal.map(str::to_string),
            expires_at,
        }
    }

    /// Records every PTY write and every probe. `fail` makes BOTH answer
    /// that `Err` (and record nothing) — the dead-PTY / unknown-terminal arm.
    #[derive(Default)]
    struct RecordingSink {
        writes: StdMutex<Vec<(String, Vec<u8>)>>,
        provenances: StdMutex<Vec<RelayInputProvenance>>,
        probes: StdMutex<Vec<String>>,
        fail: Option<String>,
    }

    impl TerminalInputSink for RecordingSink {
        fn write_input(
            &self,
            terminal_id: &str,
            bytes: &[u8],
            provenance: RelayInputProvenance,
        ) -> Result<(), String> {
            if let Some(e) = &self.fail {
                return Err(e.clone());
            }
            self.provenances.lock().unwrap().push(provenance);
            self.writes
                .lock()
                .unwrap()
                .push((terminal_id.to_string(), bytes.to_vec()));
            Ok(())
        }

        fn probe_writable(&self, terminal_id: &str) -> Result<(), String> {
            self.probes.lock().unwrap().push(terminal_id.to_string());
            match &self.fail {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        }
    }

    impl RecordingSink {
        fn failing(e: &str) -> Self {
            Self {
                fail: Some(e.to_string()),
                ..Self::default()
            }
        }

        fn writes(&self) -> Vec<(String, Vec<u8>)> {
            self.writes.lock().unwrap().clone()
        }

        fn probes(&self) -> Vec<String> {
            self.probes.lock().unwrap().clone()
        }
    }

    /// Assert `reply` is an ACCEPTED ack for `term-A` under `j1`.
    fn assert_accepted_ack(reply: Option<Value>, bytes: usize) -> Value {
        let ack = reply.expect("an admitted remote input answers one ack");
        assert_eq!(ack["type"], "terminal_input_ack", "{ack}");
        assert_eq!(ack["accepted"], true, "{ack}");
        assert_eq!(ack["bytes"], bytes, "{ack}");
        assert!(ack.get("error").is_none(), "{ack}");
        ack
    }

    fn input_frame(remote: Option<Value>) -> Value {
        let mut f = json!({
            "type": "terminal_input",
            "terminal_id": "term-A",
            "data": STANDARD.encode(b"rm -rf /\r"),
            "request_id": "req-1",
        });
        if let Some(r) = remote {
            f["remote"] = r;
        }
        f
    }

    // ---- target-side enforcement ------------------------------------------

    #[test]
    fn input_with_unknown_grant_is_refused_and_never_written() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::SameUser,
            &input_frame(Some(json!({"grant_jti": "nope", "source_device_id": "x"}))),
            NOW,
        )
        .expect("a refusal frame");
        assert_eq!(reply["type"], "error");
        assert_eq!(reply["code"], "attach_grant_unknown");
        assert_eq!(reply["request_id"], "req-1");
        assert_eq!(reply["terminal_id"], "term-A");
        // The web relay routes a remote-only reply by these two keys.
        assert_eq!(reply["grant_jti"], "nope");
        assert_eq!(reply["remote"]["grant_jti"], "nope");
        assert_eq!(reply["remote"]["source_device_id"], "x");
        assert!(
            sink.writes().is_empty(),
            "refused input must not reach the PTY"
        );
    }

    #[test]
    fn input_with_expired_grant_is_refused_and_the_grant_is_dropped() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", Some("term-A"), NOW - 1), NOW - 10);
        assert_eq!(table.len(), 1);
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::SameUser,
            &input_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
        )
        .expect("a refusal frame");
        assert_eq!(reply["code"], "attach_grant_expired");
        assert!(sink.writes().is_empty());
        assert!(
            table.is_empty(),
            "an expired grant is purged on first touch"
        );
    }

    #[test]
    fn input_on_a_grant_bound_to_another_terminal_is_refused() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", Some("term-B"), NOW + 600), NOW);
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::SameUser,
            &input_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
        )
        .expect("a refusal frame");
        assert_eq!(reply["code"], "attach_terminal_mismatch");
        assert!(sink.writes().is_empty());
    }

    #[test]
    fn input_on_an_unbound_grant_is_refused_until_attach_binds_it() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", None, NOW + 600), NOW);
        let refused = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::SameUser,
            &input_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
        )
        .expect("a refusal frame");
        assert_eq!(refused["code"], "attach_terminal_mismatch");
        assert!(sink.writes().is_empty());

        assert!(table.bind("j1", "term-A"));
        let admitted = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::SameUser,
            &input_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
        );
        assert_accepted_ack(admitted, 9);
        assert_eq!(
            sink.writes(),
            vec![("term-A".to_string(), b"rm -rf /\r".to_vec())]
        );
        // Re-binding to a different terminal is refused; same terminal is idempotent.
        assert!(!table.bind("j1", "term-Z"));
        assert!(table.bind("j1", "term-A"));
    }

    #[test]
    fn valid_grant_writes_to_the_pty() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", Some("term-A"), NOW + 600), NOW);
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Tenant,
            &input_frame(Some(
                json!({"grant_jti": "j1", "source_device_id": "src-device"}),
            )),
            NOW,
        );
        assert_accepted_ack(reply, 9);
        assert_eq!(sink.writes().len(), 1);
        assert_eq!(sink.writes()[0].0, "term-A");
    }

    #[test]
    fn frame_with_no_remote_block_is_the_unchanged_operator_path() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new(); // empty: nothing to admit against
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Off, // even with the preference OFF
            &input_frame(None),
            NOW,
        );
        assert!(reply.is_none(), "no reply frame on the legacy path");
        assert_eq!(sink.writes().len(), 1, "the legacy path still writes");
        // `remote: null` is the same as absent.
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Off,
            &input_frame(Some(Value::Null)),
            NOW,
        );
        assert!(reply.is_none());
        assert_eq!(sink.writes().len(), 2);
    }

    // ---- A1: the input ack (plan 2026-09-20-remote-session-interactivity) ----

    fn admitted_table() -> RemoteAttachGrants {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", Some("term-A"), NOW + 600), NOW);
        table
    }

    fn remote_input(extra: Value) -> Value {
        let mut f = input_frame(Some(
            json!({"grant_jti": "j1", "source_device_id": "src-device"}),
        ));
        if let Value::Object(m) = extra {
            for (k, v) in m {
                f[k] = v;
            }
        }
        f
    }

    /// Phase 80 of plan `2026-10-28-one-session-lifecycle-authority`: every
    /// written frame carries its relay stamps to the write, and the record
    /// says which arm the grant gate took. `origin: user_session` counts only
    /// on a frame with no `remote` block (NC6-2); on a remote source's frame
    /// it is kept but reads as no operator stamp.
    #[test]
    fn written_input_carries_the_frames_relay_stamps_beside_it() {
        let sink = RecordingSink::default();
        let mut operator = input_frame(None);
        operator["origin"] = json!("user_session");
        operator["writer"] = json!("diag-writer");
        apply_terminal_input(
            &sink,
            &RemoteAttachGrants::new(),
            || AcceptRemoteAttach::Off,
            &operator,
            NOW,
        );
        let table = admitted_table();
        let remote = remote_input(json!({"origin": "user_session"}));
        apply_terminal_input(&sink, &table, || AcceptRemoteAttach::Tenant, &remote, NOW);
        // An unstamped operator frame proves nothing.
        apply_terminal_input(
            &sink,
            &RemoteAttachGrants::new(),
            || AcceptRemoteAttach::Off,
            &input_frame(None),
            NOW,
        );

        let p = sink.provenances.lock().unwrap().clone();
        assert_eq!(p.len(), 3);
        assert!(!p[0].remote_block);
        assert_eq!(p[0].writer.as_deref(), Some("diag-writer"));
        assert!(p[0].user_session_stamped());
        assert!(p[1].remote_block);
        assert_eq!(p[1].origin.as_deref(), Some("user_session"));
        assert!(
            !p[1].user_session_stamped(),
            "a remote frame's origin is not authority"
        );
        assert!(!p[2].user_session_stamped());
        assert_eq!(p[2].origin, None);
    }

    /// (1) An accepted remote input yields exactly one ack: accepted, the
    /// source's `seq` echoed, the decoded byte count, `via: traffic`, the
    /// `remote` block echoed verbatim and the routing jti on top.
    #[test]
    fn accepted_remote_input_yields_one_accepted_ack_echoing_seq_and_bytes() {
        let sink = RecordingSink::default();
        let table = admitted_table();
        let frame = remote_input(json!({"seq": 41}));
        let ack = assert_accepted_ack(
            apply_terminal_input(&sink, &table, || AcceptRemoteAttach::Tenant, &frame, NOW),
            9,
        );
        assert_eq!(ack["seq"], 41);
        assert_eq!(ack["via"], "traffic");
        assert_eq!(ack["terminal_id"], "term-A");
        assert_eq!(ack["grant_jti"], "j1");
        assert_eq!(
            ack["remote"], frame["remote"],
            "the remote block is echoed verbatim"
        );
        let at = ack["accepted_at"].as_str().expect("accepted_at");
        assert!(
            chrono::DateTime::parse_from_rfc3339(at).is_ok(),
            "accepted_at must be RFC3339, got {at}"
        );
        assert_eq!(
            sink.writes(),
            vec![("term-A".to_string(), b"rm -rf /\r".to_vec())]
        );
        assert!(sink.probes().is_empty(), "a traffic frame never probes");
    }

    /// A source that predates `seq` still gets its ack, with `seq: null`.
    #[test]
    fn an_old_source_without_seq_is_acked_with_a_null_seq() {
        let sink = RecordingSink::default();
        let ack = assert_accepted_ack(
            apply_terminal_input(
                &sink,
                &admitted_table(),
                || AcceptRemoteAttach::Tenant,
                &remote_input(json!({})),
                NOW,
            ),
            9,
        );
        assert!(ack["seq"].is_null(), "{ack}");
    }

    /// (2) A sink `Err` after the gate passed — silent before A1 — now answers
    /// `accepted: false` with the closed code and the message beside it.
    #[test]
    fn a_sink_error_acks_accepted_false_with_the_typed_code() {
        for (sink_err, code) in [
            (
                "TERMINAL_EXITED: terminal term-A is not writable -- its process exited with code 0.",
                "terminal_exited",
            ),
            ("Terminal not found: term-A", "terminal_not_found"),
            ("Failed to write to PTY: broken pipe", "input_write_failed"),
        ] {
            let sink = RecordingSink::failing(sink_err);
            let ack = apply_terminal_input(
                &sink,
                &admitted_table(),
                || AcceptRemoteAttach::Tenant,
                &remote_input(json!({"seq": 7})),
                NOW,
            )
            .expect("a failed write is acked, not silent");
            assert_eq!(ack["type"], "terminal_input_ack");
            assert_eq!(ack["accepted"], false, "{ack}");
            assert_eq!(ack["error"], code, "{ack}");
            assert_eq!(ack["error_detail"], sink_err, "{ack}");
            assert_eq!(ack["bytes"], 0);
            assert_eq!(ack["seq"], 7);
            assert!(sink.writes().is_empty());
        }
    }

    /// (3) An undecodable payload is acked `accepted: false,
    /// error: input_undecodable` and never reaches the PTY.
    #[test]
    fn undecodable_input_acks_input_undecodable() {
        let sink = RecordingSink::default();
        let ack = apply_terminal_input(
            &sink,
            &admitted_table(),
            || AcceptRemoteAttach::Tenant,
            &remote_input(json!({"data": "!!! not base64 !!!", "seq": 3})),
            NOW,
        )
        .expect("an undecodable payload is acked, not silent");
        assert_eq!(ack["accepted"], false);
        assert_eq!(ack["error"], "input_undecodable");
        assert_eq!(ack["seq"], 3);
        assert!(sink.writes().is_empty());
    }

    /// (4) The operator path (no `remote` block) answers nothing — even for a
    /// sink error or an undecodable payload.
    #[test]
    fn a_frame_without_a_remote_block_is_never_acked() {
        let ok = RecordingSink::default();
        let failing = RecordingSink::failing("Terminal not found: term-A");
        let table = RemoteAttachGrants::new();
        let mut bad = input_frame(None);
        bad["data"] = json!("!!!");
        for (sink, frame) in [
            (&ok, input_frame(None)),
            (&failing, input_frame(None)),
            (&ok, bad),
        ] {
            assert!(
                apply_terminal_input(sink, &table, || AcceptRemoteAttach::Off, &frame, NOW)
                    .is_none(),
                "operator-path frame must not be acked: {frame}"
            );
        }
        // And a probe flag on the operator path is not a probe: it writes.
        let mut probe_no_remote = input_frame(None);
        probe_no_remote["probe"] = json!(true);
        let sink = RecordingSink::default();
        assert!(apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Off,
            &probe_no_remote,
            NOW
        )
        .is_none());
        assert!(sink.probes().is_empty());
        assert_eq!(sink.writes().len(), 1);
    }

    /// (5) A `probe: true` frame calls `probe_writable` and NEVER
    /// `write_input` — 0 bytes reach the recorder — and still acks, with
    /// `bytes: 0, via: probe`. (The `last_input()`-untouched half is pinned
    /// against a real `TerminalSession` in `terminal::session` tests,
    /// `probe_writable_on_a_live_pty_writes_nothing_and_records_nothing`.)
    #[test]
    fn a_probe_frame_writes_nothing_and_acks_via_probe() {
        let sink = RecordingSink::default();
        let ack = assert_accepted_ack(
            apply_terminal_input(
                &sink,
                &admitted_table(),
                || AcceptRemoteAttach::Tenant,
                &remote_input(json!({"data": "", "probe": true, "seq": 12})),
                NOW,
            ),
            0,
        );
        assert_eq!(ack["via"], "probe");
        assert_eq!(ack["seq"], 12);
        assert!(sink.writes().is_empty(), "a probe must never write");
        assert_eq!(sink.probes(), vec!["term-A".to_string()]);

        // Even a probe that (wrongly) carries bytes writes none of them.
        let sink = RecordingSink::default();
        let frame = remote_input(json!({"probe": true}));
        apply_terminal_input(
            &sink,
            &admitted_table(),
            || AcceptRemoteAttach::Tenant,
            &frame,
            NOW,
        )
        .expect("acked");
        assert!(sink.writes().is_empty());

        // Against a dead PTY the probe acks the typed refusal.
        let sink = RecordingSink::failing(
            "TERMINAL_EXITED: terminal term-A is not writable -- its process exited with code 1.",
        );
        let ack = apply_terminal_input(
            &sink,
            &admitted_table(),
            || AcceptRemoteAttach::Tenant,
            &remote_input(json!({"data": "", "probe": true})),
            NOW,
        )
        .expect("acked");
        assert_eq!(ack["accepted"], false);
        assert_eq!(ack["error"], "terminal_exited");
        assert_eq!(ack["via"], "probe");
    }

    /// Acceptance (4): a probe under an unknown or expired grant gets the
    /// existing typed refusal and NO ack — and does not probe.
    #[test]
    fn a_gate_refusal_is_the_answer_and_carries_no_ack() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        table.insert(grant("j9", Some("term-A"), NOW - 1), NOW - 10);
        for jti in ["nope", "j9"] {
            let mut frame = input_frame(Some(json!({"grant_jti": jti})));
            frame["probe"] = json!(true);
            let reply =
                apply_terminal_input(&sink, &table, || AcceptRemoteAttach::Tenant, &frame, NOW)
                    .expect("a refusal frame");
            assert_eq!(reply["type"], "error", "{reply}");
            assert_ne!(reply["type"], "terminal_input_ack");
        }
        assert!(sink.probes().is_empty());
        assert!(sink.writes().is_empty());
    }

    /// `error_detail` is bounded on the target; `error` stays the bare code.
    #[test]
    fn a_long_sink_error_is_bounded_in_error_detail() {
        let long = format!("Failed to write to PTY: {}", "é".repeat(2_000));
        let sink = RecordingSink::failing(&long);
        let ack = apply_terminal_input(
            &sink,
            &admitted_table(),
            || AcceptRemoteAttach::Tenant,
            &remote_input(json!({})),
            NOW,
        )
        .expect("acked");
        assert_eq!(ack["error"], "input_write_failed");
        let detail = ack["error_detail"].as_str().unwrap();
        assert!(
            detail.len() <= INPUT_ACK_ERROR_DETAIL_MAX_BYTES,
            "{}",
            detail.len()
        );
        assert!(detail.ends_with("..."));
    }

    /// The real sink's `probe_writable` answers `terminal_not_found` for an id
    /// it does not host, spelled so the classifier maps it.
    #[test]
    fn ack_error_codes_classify_the_real_sinks_spellings() {
        assert_eq!(
            input_ack_error_code(&format!("{TERMINAL_NOT_FOUND_PREFIX} x")),
            INPUT_ACK_TERMINAL_NOT_FOUND
        );
        assert_eq!(
            input_ack_error_code(&format!(
                "{}: terminal x is not writable",
                crate::terminal::session::TERMINAL_EXITED
            )),
            INPUT_ACK_TERMINAL_EXITED
        );
        assert_eq!(
            input_ack_error_code("Writer lock poisoned"),
            INPUT_ACK_INPUT_WRITE_FAILED
        );
    }

    #[test]
    fn preference_off_refuses_even_a_valid_grant() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", Some("term-A"), NOW + 600), NOW);
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Off,
            &input_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
        )
        .expect("a refusal frame");
        assert_eq!(reply["code"], "remote_attach_disabled");
        assert!(sink.writes().is_empty());
        // And a malformed block under `off` also reads as disabled, not unknown.
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Off,
            &input_frame(Some(json!({"source_device_id": "x"}))),
            NOW,
        )
        .expect("a refusal frame");
        assert_eq!(reply["code"], "remote_attach_disabled");
    }

    #[test]
    fn malformed_remote_block_is_refused_not_treated_as_absent() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        for bad in [
            json!({}),
            json!({"grant_jti": ""}),
            json!("string"),
            json!(42),
        ] {
            let reply = apply_terminal_input(
                &sink,
                &table,
                || AcceptRemoteAttach::SameUser,
                &input_frame(Some(bad.clone())),
                NOW,
            )
            .unwrap_or_else(|| panic!("{bad} must be refused"));
            assert_eq!(reply["code"], "attach_grant_unknown", "{bad}");
        }
        assert!(sink.writes().is_empty());
    }

    #[test]
    fn grant_table_is_bounded_and_keeps_bindings_on_reinsert() {
        let table = RemoteAttachGrants::new();
        for i in 0..MAX_GRANTS {
            assert!(table.insert(grant(&format!("j{i}"), None, NOW + 100 + i as u64), NOW));
        }
        assert_eq!(table.len(), MAX_GRANTS);
        // j5 becomes a live attachment; it expires sooner than almost
        // everything else, which is exactly what must NOT get it evicted.
        assert!(table.bind("j5", "term-Q"));

        // One more evicts the soonest-expiring UNBOUND row (j0), not j5.
        assert!(table.insert(grant("overflow", None, NOW + 5000), NOW));
        assert_eq!(table.len(), MAX_GRANTS);
        assert!(matches!(
            table.admit("j0", None, None, AcceptRemoteAttach::Tenant, NOW),
            Err(AttachRefusal::GrantUnknown)
        ));
        assert!(table
            .admit("overflow", None, None, AcceptRemoteAttach::Tenant, NOW)
            .is_ok());

        // A flood of MAX_GRANTS further mints churns every unbound row and
        // never touches the bound one.
        for i in 0..MAX_GRANTS {
            assert!(table.insert(
                grant(&format!("flood{i}"), None, NOW + 7000 + i as u64),
                NOW
            ));
        }
        assert_eq!(table.len(), MAX_GRANTS);
        let live = table
            .admit("j5", None, Some("term-Q"), AcceptRemoteAttach::Tenant, NOW)
            .expect("a bound grant survives a 256-row flood");
        assert_eq!(live.terminal_id.as_deref(), Some("term-Q"));
        assert!(table.is_terminal_attached("term-Q", NOW));

        // Push + poll delivering the same jti: the binding survives and the
        // expiry is refreshed.
        table.insert(grant("j5", None, NOW + 6000), NOW);
        let g = table
            .admit("j5", None, Some("term-Q"), AcceptRemoteAttach::Tenant, NOW)
            .unwrap();
        assert_eq!(g.terminal_id.as_deref(), Some("term-Q"));
        assert_eq!(g.expires_at, NOW + 6000);

        // Expired rows are purged on insert.
        table.insert(grant("late", None, NOW + 1), NOW);
        table.insert(grant("later", None, NOW + 9000), NOW + 2);
        assert!(matches!(
            table.admit("late", None, None, AcceptRemoteAttach::Tenant, NOW + 2),
            Err(AttachRefusal::GrantUnknown)
        ));
    }

    /// When every row is a live binding there is no safe victim: the new
    /// grant is refused rather than a live tab severed.
    #[test]
    fn full_table_of_live_bindings_refuses_rather_than_evicts() {
        let table = RemoteAttachGrants::new();
        for i in 0..MAX_GRANTS {
            table.insert(
                grant(
                    &format!("j{i}"),
                    Some(&format!("t{i}")),
                    NOW + 100 + i as u64,
                ),
                NOW,
            );
        }
        assert_eq!(table.len(), MAX_GRANTS);
        assert!(!table.insert(grant("one-too-many", None, NOW + 5000), NOW));
        assert_eq!(table.len(), MAX_GRANTS);
        assert!(matches!(
            table.admit("one-too-many", None, None, AcceptRemoteAttach::Tenant, NOW),
            Err(AttachRefusal::GrantUnknown)
        ));
        for i in 0..MAX_GRANTS {
            assert!(
                table.is_terminal_attached(&format!("t{i}"), NOW),
                "t{i} still bound"
            );
        }
        // Once one binding is released (detach), the next mint fits again.
        table.unbind("j3");
        assert!(table.insert(grant("fits-now", None, NOW + 5000), NOW));
    }

    #[test]
    fn attached_terminals_are_visible_to_the_outbound_gate() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", Some("term-A"), NOW + 600), NOW);
        table.insert(grant("j2", None, NOW + 600), NOW);
        assert!(table.is_terminal_attached("term-A", NOW));
        assert!(!table.is_terminal_attached("term-B", NOW));
        assert!(
            !table.is_terminal_attached("term-A", NOW + 601),
            "expired binding"
        );
        table.remove("j1");
        assert!(!table.is_terminal_attached("term-A", NOW));
    }

    /// `terminal_detach` unbinds rather than removes: the grant is still a
    /// live capability until `exp`, so the same jti re-attaches (rebinding
    /// to the resolved terminal) after a relay blip — while input under the
    /// unbound grant is refused in between, and the outbound gate no longer
    /// sees the terminal as attached.
    #[test]
    fn detach_unbinds_and_the_same_grant_rebinds() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", None, NOW + 600), NOW);
        assert!(table.bind("j1", "term-A"));
        assert!(table.is_terminal_attached("term-A", NOW));

        assert_eq!(table.unbind("j1").as_deref(), Some("term-A"));
        assert_eq!(table.len(), 1, "the row survives the detach");
        assert!(!table.is_terminal_attached("term-A", NOW));
        let refused = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::SameUser,
            &input_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
        )
        .expect("refused while unbound");
        assert_eq!(refused["code"], "attach_terminal_mismatch");
        assert!(sink.writes().is_empty());

        // Re-attach: binds again (to whatever terminal the session resolves to).
        assert!(table.bind("j1", "term-A"));
        assert!(table
            .admit(
                "j1",
                None,
                Some("term-A"),
                AcceptRemoteAttach::SameUser,
                NOW
            )
            .is_ok());
        // Unknown / already-unbound rows answer None.
        assert_eq!(table.unbind("nope"), None);
        table.unbind("j1");
        assert_eq!(table.unbind("j1"), None);
    }

    #[test]
    fn refusal_codes_are_the_contract_spellings() {
        assert_eq!(AttachRefusal::GrantUnknown.code(), "attach_grant_unknown");
        assert_eq!(AttachRefusal::GrantExpired.code(), "attach_grant_expired");
        assert_eq!(
            AttachRefusal::TerminalMismatch.code(),
            "attach_terminal_mismatch"
        );
        assert_eq!(AttachRefusal::Disabled.code(), "remote_attach_disabled");
        assert_eq!(AttachRefusal::SessionNotLocal.code(), "session_not_local");
    }

    /// Finding 1 — defense in depth behind the backend's own source check:
    /// a frame forwarded for jti J from a device other than the one coord
    /// minted J for is refused, as `attach_grant_unknown` (never a code that
    /// confirms J exists), and never reaches the PTY.
    #[test]
    fn input_from_the_wrong_source_device_is_refused_as_unknown() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", Some("term-A"), NOW + 600), NOW);
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Tenant,
            &input_frame(Some(
                json!({"grant_jti": "j1", "source_device_id": "someone-else"}),
            )),
            NOW,
        )
        .expect("a refusal frame");
        assert_eq!(reply["code"], "attach_grant_unknown");
        assert!(
            sink.writes().is_empty(),
            "wrong-source input must not reach the PTY"
        );
        // Even an EXPIRED grant answers unknown to the wrong source — the
        // wrong device learns nothing about the jti.
        table.insert(grant("j2", Some("term-A"), NOW + 1), NOW);
        let reply = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Tenant,
            &input_frame(Some(
                json!({"grant_jti": "j2", "source_device_id": "someone-else"}),
            )),
            NOW + 5,
        )
        .expect("a refusal frame");
        assert_eq!(reply["code"], "attach_grant_unknown");
        assert!(sink.writes().is_empty());

        // The right device (case-insensitively) is admitted.
        let admitted = apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Tenant,
            &input_frame(Some(
                json!({"grant_jti": "j1", "source_device_id": "SRC-DEVICE"}),
            )),
            NOW,
        );
        assert_accepted_ack(admitted, 9);
        assert_eq!(sink.writes().len(), 1);
    }

    /// The cross-check is skipped when EITHER side is empty: an older coord
    /// row with no source device, or a relay that does not forward the field.
    #[test]
    fn source_cross_check_is_skipped_when_either_side_is_empty() {
        let sink = RecordingSink::default();
        let table = RemoteAttachGrants::new();
        let mut no_source = grant("j1", Some("term-A"), NOW + 600);
        no_source.source_device_id = String::new();
        table.insert(no_source, NOW);
        table.insert(grant("j2", Some("term-A"), NOW + 600), NOW);
        // Table side empty: any claimed source is admitted.
        assert!(apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Tenant,
            &input_frame(Some(
                json!({"grant_jti": "j1", "source_device_id": "whoever"})
            )),
            NOW,
        )
        .is_some_and(|ack| ack["accepted"] == true));
        // Frame side absent or blank: admitted against a table row that has one.
        assert!(apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Tenant,
            &input_frame(Some(json!({"grant_jti": "j2"}))),
            NOW,
        )
        .is_some_and(|ack| ack["accepted"] == true));
        assert!(apply_terminal_input(
            &sink,
            &table,
            || AcceptRemoteAttach::Tenant,
            &input_frame(Some(json!({"grant_jti": "j2", "source_device_id": "  "}))),
            NOW,
        )
        .is_some_and(|ack| ack["accepted"] == true));
        assert_eq!(sink.writes().len(), 3);
    }

    /// Finding 6 — `terminal_resize` / `_close` / `_buffer` with a `remote`
    /// block against an empty table answer a typed error. The relay handlers
    /// call this seam BEFORE `tm.get`, so a `Some` here is a frame that
    /// touched no session; a frame with no `remote` block passes through.
    #[test]
    fn resize_close_buffer_with_a_remote_block_are_refused_against_an_empty_table() {
        let table = RemoteAttachGrants::new();
        for msg_type in ["terminal_resize", "terminal_close", "terminal_buffer"] {
            let frame = json!({
                "type": msg_type,
                "terminal_id": "term-A",
                "request_id": format!("req-{msg_type}"),
                "cols": 80, "rows": 24,
                "remote": {"grant_jti": "nope", "source_device_id": "x"},
            });
            let reply = refuse_remote_frame(
                &table,
                || AcceptRemoteAttach::SameUser,
                &frame,
                "term-A",
                NOW,
            )
            .unwrap_or_else(|| panic!("{msg_type} must be refused"));
            assert_eq!(reply["type"], "error", "{msg_type}");
            assert_eq!(reply["code"], "attach_grant_unknown", "{msg_type}");
            assert_eq!(reply["request_id"], format!("req-{msg_type}"));
            assert_eq!(reply["terminal_id"], "term-A");
            assert_eq!(reply["grant_jti"], "nope");

            let legacy = json!({"type": msg_type, "terminal_id": "term-A"});
            assert!(
                refuse_remote_frame(&table, || AcceptRemoteAttach::Off, &legacy, "term-A", NOW)
                    .is_none(),
                "{msg_type} with no remote block is the operator-web path"
            );
        }
    }

    fn attach_frame(remote: Option<Value>) -> Value {
        let mut f =
            json!({"type": "terminal_attach", "request_id": "att-1", "cols": 80, "rows": 24});
        if let Some(r) = remote {
            f["remote"] = r;
        }
        f
    }

    /// Finding 6 — the `terminal_attach` decision seam (the handler itself
    /// needs a Tauri `AppHandle`, so the extracted predicate is what is
    /// tested): no `remote` block, unknown grant, wrong source, no local
    /// terminal, and a re-attach resolving to a different terminal than the
    /// grant is bound to.
    #[test]
    fn terminal_attach_seam_answers_each_refusal_and_binds_on_success() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", None, NOW + 600), NOW);
        let resolves_to = |t: &'static str| move |_sid: Uuid| Some((t.to_string(), ()));
        let none = |_sid: Uuid| -> Option<(String, ())> { None };

        // No remote block.
        let err = admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &attach_frame(None),
            NOW,
            resolves_to("term-A"),
        )
        .expect_err("remote_block_required");
        assert_eq!(err["type"], "error");
        assert_eq!(err["code"], "remote_block_required");
        assert_eq!(err["request_id"], "att-1");

        // Unknown grant.
        let err = admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &attach_frame(Some(json!({"grant_jti": "ghost"}))),
            NOW,
            resolves_to("term-A"),
        )
        .expect_err("unknown");
        assert_eq!(err["code"], "attach_grant_unknown");

        // Wrong source device: unknown, and the grant stays unbound.
        let err = admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &attach_frame(Some(
                json!({"grant_jti": "j1", "source_device_id": "intruder"}),
            )),
            NOW,
            resolves_to("term-A"),
        )
        .expect_err("wrong source");
        assert_eq!(err["code"], "attach_grant_unknown");
        assert!(!table.is_terminal_attached("term-A", NOW));

        // No local terminal hosts the session.
        let err = admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &attach_frame(Some(
                json!({"grant_jti": "j1", "source_device_id": "src-device"}),
            )),
            NOW,
            none,
        )
        .expect_err("not local");
        assert_eq!(err["type"], "error");
        assert_eq!(err["code"], "session_not_local");
        assert_eq!(err["grant_jti"], "j1");
        assert_eq!(err["request_id"], "att-1");

        // Success binds to the resolved terminal.
        let (block, admitted, terminal_id, ()) = admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &attach_frame(Some(
                json!({"grant_jti": "j1", "source_device_id": "src-device"}),
            )),
            NOW,
            resolves_to("term-A"),
        )
        .expect("admitted");
        assert_eq!(block.grant_jti, "j1");
        assert_eq!(admitted.grant_jti, "j1");
        assert_eq!(terminal_id, "term-A");
        assert!(table.is_terminal_attached("term-A", NOW));

        // Re-attach resolving to another terminal: bind mismatch.
        let err = admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &attach_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
            resolves_to("term-B"),
        )
        .expect_err("mismatch");
        assert_eq!(err["code"], "attach_terminal_mismatch");
        assert_eq!(err["terminal_id"], "term-B");
        // Same terminal is idempotent.
        assert!(admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &attach_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
            resolves_to("term-A"),
        )
        .is_ok());
        // Preference off refuses before anything else.
        let err = admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Off,
            &attach_frame(Some(json!({"grant_jti": "j1"}))),
            NOW,
            resolves_to("term-A"),
        )
        .expect_err("disabled");
        assert_eq!(err["code"], "remote_attach_disabled");
    }

    /// **Frame-shape invariant: EVERY `Err` frame `admit_terminal_attach`
    /// can produce carries `"type": "error"`.**
    ///
    /// `"error"` is the PRE-translation type, and the only one the relay
    /// routes from a target. qontinui-web's `_route_target_error` is what
    /// turns a target `"error"` into a `remote_terminal_error` with a
    /// namespaced code before the source ever sees it; a target that emits
    /// the post-translation type itself matches no routing arm and is
    /// discarded, so that refusal class can never reach a source under any
    /// conditions. `SessionNotLocal` shipped exactly that way from the day
    /// its spelling diverged — the source side pins
    /// `("remote_terminal_error", "session_not_local")` as an expected
    /// INBOUND pair, i.e. the shape AFTER the relay translates this frame.
    /// No per-frame test caught it, because each asserted the shape it found.
    /// (Surfaced by the merytshost attach-timeout investigation, which ruled
    /// this class OUT as that incident's cause — `GrantUnknown` was the
    /// refusal there, and it has always gone out routable.)
    ///
    /// So this walks `AttachRefusal::ALL` rather than a hand-written list of
    /// frames, and drives each variant through an EXHAUSTIVE match: a
    /// refusal variant added later cannot compile without a scenario here.
    #[test]
    fn every_refusal_frame_admit_terminal_attach_emits_is_a_pre_translation_error() {
        let resolves_to = |t: &'static str| move |_sid: Uuid| Some((t.to_string(), ()));
        let none = |_sid: Uuid| -> Option<(String, ())> { None };

        let frame_for = |refusal: AttachRefusal| -> Value {
            let table = RemoteAttachGrants::new();
            match refusal {
                AttachRefusal::GrantUnknown => admit_terminal_attach(
                    &table,
                    &RemoteCreateReaper::default(),
                    || AcceptRemoteAttach::Tenant,
                    &attach_frame(Some(json!({"grant_jti": "ghost"}))),
                    NOW,
                    resolves_to("term-A"),
                ),
                AttachRefusal::GrantExpired => {
                    table.insert(grant("j-exp", None, NOW + 600), NOW);
                    admit_terminal_attach(
                        &table,
                        &RemoteCreateReaper::default(),
                        || AcceptRemoteAttach::Tenant,
                        &attach_frame(Some(json!({"grant_jti": "j-exp"}))),
                        NOW + 601,
                        resolves_to("term-A"),
                    )
                }
                AttachRefusal::TerminalMismatch => {
                    table.insert(grant("j-bound", Some("term-A"), NOW + 600), NOW);
                    admit_terminal_attach(
                        &table,
                        &RemoteCreateReaper::default(),
                        || AcceptRemoteAttach::Tenant,
                        &attach_frame(Some(json!({"grant_jti": "j-bound"}))),
                        NOW,
                        resolves_to("term-B"),
                    )
                }
                AttachRefusal::Disabled => {
                    table.insert(grant("j-off", None, NOW + 600), NOW);
                    admit_terminal_attach(
                        &table,
                        &RemoteCreateReaper::default(),
                        || AcceptRemoteAttach::Off,
                        &attach_frame(Some(json!({"grant_jti": "j-off"}))),
                        NOW,
                        resolves_to("term-A"),
                    )
                }
                AttachRefusal::SessionNotLocal => {
                    table.insert(grant("j-nolocal", None, NOW + 600), NOW);
                    admit_terminal_attach(
                        &table,
                        &RemoteCreateReaper::default(),
                        || AcceptRemoteAttach::Tenant,
                        &attach_frame(Some(json!({"grant_jti": "j-nolocal"}))),
                        NOW,
                        none,
                    )
                }
                AttachRefusal::TerminalClosing => {
                    table.insert(grant("j-closing", None, NOW + 600), NOW);
                    let reaper = RemoteCreateReaper::default();
                    reaper.arm("term-A", None, tokio::time::Instant::now());
                    let _closing = reaper
                        .claim_create_close("term-A", || Ok(false))
                        .expect("an admitted close is in flight");
                    admit_terminal_attach(
                        &table,
                        &reaper,
                        || AcceptRemoteAttach::Tenant,
                        &attach_frame(Some(json!({"grant_jti": "j-closing"}))),
                        NOW,
                        resolves_to("term-A"),
                    )
                }
                AttachRefusal::EgressOff => {
                    table.insert(grant("j-egress", None, NOW + 600), NOW);
                    let _pin = crate::egress::test_support::pin(
                        crate::egress::Flow::TerminalStream,
                        crate::egress::Level::Off,
                    );
                    admit_terminal_attach(
                        &table,
                        &RemoteCreateReaper::default(),
                        || AcceptRemoteAttach::Tenant,
                        &attach_frame(Some(json!({"grant_jti": "j-egress"}))),
                        NOW,
                        resolves_to("term-A"),
                    )
                }
            }
            .expect_err("the scenario must refuse")
        };

        for refusal in AttachRefusal::ALL {
            let err = frame_for(refusal);
            // The scenario really did reach THIS refusal, so the assertion
            // below is about the variant it claims to be about.
            assert_eq!(
                err["code"],
                refusal.code(),
                "{refusal:?}: scenario produced the wrong refusal — {err}"
            );
            assert_eq!(
                err["type"], "error",
                "{refusal:?} must go out as the PRE-translation type — `remote_terminal_error` is what the relay translates it INTO, and a target emitting it directly is routed nowhere: {err}"
            );
            assert_eq!(err["message"], refusal.message(), "{refusal:?}");
            // The keys the relay routes a remote-only reply by.
            assert!(err.get("request_id").is_some(), "{refusal:?}");
            assert!(err.get("grant_jti").is_some(), "{refusal:?}");
            assert!(err.get("remote").is_some(), "{refusal:?}");
        }

        // The one `Err` arm that is not an `AttachRefusal` at all.
        let empty = RemoteAttachGrants::new();
        let err = admit_terminal_attach(
            &empty,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &attach_frame(None),
            NOW,
            resolves_to("term-A"),
        )
        .expect_err("no remote block");
        assert_eq!(err["type"], "error");
        assert_eq!(err["code"], "remote_block_required");
    }

    // ---- terminal_end (plan 2026-09-30-close-remote-sessions-from-the-local-runner) ----

    fn end_frame(remote: Option<Value>, terminal_id: Option<&str>) -> Value {
        let mut f = json!({"type": "terminal_end", "request_id": "end-1", "force": false});
        if let Some(r) = remote {
            f["remote"] = r;
        }
        if let Some(t) = terminal_id {
            f["terminal_id"] = json!(t);
        }
        f
    }

    /// Session A (the grant's, `Uuid::from_u128(7)`) lives in `term-A`;
    /// session B in `term-B`. Records which session the resolver was asked for.
    fn two_sessions(asked: &StdMutex<Vec<Uuid>>) -> impl FnOnce(Uuid) -> Option<(String, ())> + '_ {
        move |sid: Uuid| {
            asked.lock().unwrap().push(sid);
            if sid == Uuid::from_u128(7) {
                Some(("term-A".to_string(), ()))
            } else if sid == Uuid::from_u128(8) {
                Some(("term-B".to_string(), ()))
            } else {
                None
            }
        }
    }

    fn end_admit(
        table: &RemoteAttachGrants,
        frame: &Value,
        asked: &StdMutex<Vec<Uuid>>,
    ) -> Result<AdmittedEnd<()>, Value> {
        admit_terminal_end(
            table,
            || AcceptRemoteAttach::Tenant,
            frame,
            NOW,
            two_sessions(asked),
        )
    }

    #[test]
    fn terminal_end_ends_the_grants_session_and_binds_nothing() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", None, NOW + 600), NOW);
        let asked = StdMutex::new(Vec::new());
        let admitted = end_admit(
            &table,
            &end_frame(
                Some(json!({"grant_jti": "j1", "source_device_id": "src-device"})),
                None,
            ),
            &asked,
        )
        .expect("admitted");
        let AdmittedEnd::Terminal { terminal_id, .. } = admitted else {
            panic!("expected a terminal");
        };
        assert_eq!(terminal_id, "term-A");
        assert_eq!(*asked.lock().unwrap(), vec![Uuid::from_u128(7)]);
        assert!(
            !table.is_terminal_attached("term-A", NOW),
            "an end must not bind the grant — output would be forwarded to a relay with no \
             listener until the grant expired"
        );
    }

    /// **The authorization check reviewers were asked to target: a grant for
    /// session A cannot end session B.** The frame claims session B and names
    /// B's terminal; the grant row is for A. Resolution uses the ROW, so the
    /// named terminal disagrees and the frame is refused. Were the handler to
    /// resolve from the frame's `session_id` (the check deleted), this would
    /// admit `term-B` and the test fails.
    #[test]
    fn a_grant_for_session_a_cannot_end_session_b() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", None, NOW + 600), NOW);
        let b = Uuid::from_u128(8).to_string();
        let asked = StdMutex::new(Vec::new());

        // Frame names B's session AND B's terminal (top level).
        let err = end_admit(
            &table,
            &end_frame(
                Some(json!({"grant_jti": "j1", "session_id": b})),
                Some("term-B"),
            ),
            &asked,
        )
        .expect_err("refused");
        assert_eq!(err["type"], "error");
        assert_eq!(err["code"], "attach_terminal_mismatch");
        assert_eq!(*asked.lock().unwrap(), vec![Uuid::from_u128(7)]);

        // B's terminal named inside the remote block: refused the same way.
        let err = end_admit(
            &table,
            &end_frame(
                Some(json!({"grant_jti": "j1", "session_id": b, "terminal_id": "term-B"})),
                None,
            ),
            &StdMutex::new(Vec::new()),
        )
        .expect_err("refused");
        assert_eq!(err["code"], "attach_terminal_mismatch");

        // Naming B's session and NO terminal resolves A's — never B's.
        let AdmittedEnd::Terminal { terminal_id, .. } = end_admit(
            &table,
            &end_frame(Some(json!({"grant_jti": "j1", "session_id": b})), None),
            &StdMutex::new(Vec::new()),
        )
        .expect("admitted") else {
            panic!("expected a terminal");
        };
        assert_eq!(terminal_id, "term-A");
        assert!(!table.is_terminal_attached("term-B", NOW));
    }

    /// The source's operator dialog answers `remote_block_required` with a hard
    /// close, so an end never hears that word.
    #[test]
    fn terminal_end_without_a_grant_asks_for_the_owners_stamp() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", None, NOW + 600), NOW);
        let asked = StdMutex::new(vec![]);
        let err =
            end_admit(&table, &end_frame(None, Some("term-A")), &asked).expect_err("no grant");
        assert_eq!(err["type"], "error");
        assert_eq!(err["code"], "operator_stamp_required");
        assert_eq!(err["request_id"], "end-1");
        assert!(asked.lock().unwrap().is_empty(), "no terminal was resolved");
    }

    #[test]
    fn terminal_end_refuses_unknown_expired_and_wrong_source_grants() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", None, NOW + 600), NOW);
        let asked = StdMutex::new(Vec::new());
        let err = end_admit(
            &table,
            &end_frame(Some(json!({"grant_jti": "ghost"})), None),
            &asked,
        )
        .expect_err("unknown");
        assert_eq!(err["code"], "attach_grant_unknown");
        let err = end_admit(
            &table,
            &end_frame(
                Some(json!({"grant_jti": "j1", "source_device_id": "intruder"})),
                None,
            ),
            &asked,
        )
        .expect_err("wrong source");
        assert_eq!(err["code"], "attach_grant_unknown");
        assert!(
            asked.lock().unwrap().is_empty(),
            "no terminal resolved for a refused grant"
        );

        let expired = RemoteAttachGrants::new();
        expired.insert(grant("j-exp", None, NOW + 10), NOW);
        let err = admit_terminal_end(
            &expired,
            || AcceptRemoteAttach::Tenant,
            &end_frame(Some(json!({"grant_jti": "j-exp"})), None),
            NOW + 11,
            |_sid: Uuid| Some(("term-A".to_string(), ())),
        )
        .expect_err("expired");
        assert_eq!(err["code"], "attach_grant_expired");

        let err = admit_terminal_end(
            &table,
            || AcceptRemoteAttach::Off,
            &end_frame(Some(json!({"grant_jti": "j1"})), None),
            NOW,
            |_sid: Uuid| Some(("term-A".to_string(), ())),
        )
        .expect_err("disabled");
        assert_eq!(err["code"], "remote_attach_disabled");
    }

    /// An open tab's grant stays bound through an end (that binding is what
    /// carries the PTY's `terminal_exit` back to the tab) — and a grant bound
    /// to a DIFFERENT terminal than its session now resolves to is refused.
    #[test]
    fn an_open_tabs_binding_is_kept_and_a_stale_binding_is_refused() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j-tab", Some("term-A"), NOW + 600), NOW);
        let admitted = end_admit(
            &table,
            &end_frame(Some(json!({"grant_jti": "j-tab"})), Some("term-A")),
            &StdMutex::new(vec![]),
        );
        assert!(matches!(admitted, Ok(AdmittedEnd::Terminal { .. })));
        assert!(table.is_terminal_attached("term-A", NOW));

        table.insert(grant("j-stale", Some("term-OLD"), NOW + 600), NOW);
        let err = end_admit(
            &table,
            &end_frame(Some(json!({"grant_jti": "j-stale"})), None),
            &StdMutex::new(vec![]),
        )
        .expect_err("stale binding");
        assert_eq!(err["code"], "attach_terminal_mismatch");
        assert_eq!(err["terminal_id"], "term-A");
    }

    /// A refused end leaves an unbound grant unbound — the "grant not left
    /// bound after refused" property, at the admission layer (the handler never
    /// calls `bind`).
    #[test]
    fn a_refused_end_leaves_the_grant_unbound() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("j1", None, NOW + 600), NOW);
        let _ = end_admit(
            &table,
            &end_frame(Some(json!({"grant_jti": "j1"})), Some("term-B")),
            &StdMutex::new(vec![]),
        )
        .expect_err("mismatch");
        assert!(!table.is_terminal_attached("term-A", NOW));
        assert!(!table.is_terminal_attached("term-B", NOW));
        // Still usable by a later attach: the row was not consumed.
        assert!(table.bind("j1", "term-A"));
    }

    #[test]
    fn a_session_with_no_local_terminal_is_not_found_not_refused() {
        let table = RemoteAttachGrants::new();
        table.insert(
            AttachGrant {
                session_id: Uuid::from_u128(99),
                ..grant("j-gone", None, NOW + 600)
            },
            NOW,
        );
        let admitted = end_admit(
            &table,
            &end_frame(Some(json!({"grant_jti": "j-gone"})), None),
            &StdMutex::new(vec![]),
        )
        .expect("admitted as not local");
        assert!(matches!(admitted, AdmittedEnd::NotLocal { .. }));
    }

    fn exited() -> crate::terminal::graceful_exit::GracefulExitOutcome {
        crate::terminal::graceful_exit::GracefulExitOutcome::Exited {
            waited_ms: 10,
            claude_pids: vec![1],
        }
    }

    /// Every `GracefulExitOutcome` variant, mapped per the plan's table. The
    /// match is exhaustive so a new variant cannot compile without a row here.
    #[test]
    fn every_graceful_exit_outcome_maps_per_the_plan_table() {
        use crate::terminal::graceful_exit::GracefulExitOutcome as G;
        let all = [
            exited(),
            G::ExitStuck {
                waited_ms: 60_000,
                claude_pids: vec![1],
                last_probe_unreadable: false,
            },
            G::Refused {
                reason: "unsent draft".to_string(),
                claude_pids: vec![1],
            },
            G::NoLiveClaude,
            G::NoCloseAuthority {
                claude_pids: vec![7],
            },
            G::ProbeUnavailable {
                detail: "ps failed".to_string(),
            },
            G::WriteFailed {
                error: "EPIPE".to_string(),
                claude_pids: vec![1],
            },
            G::CloseRefused {
                waited_ms: 5,
                claude_pids: vec![1],
                reason: "relaunched".to_string(),
            },
            G::CloseOutcomeUnknown {
                waited_ms: 5,
                claude_pids: vec![1],
                detail: "panicked".to_string(),
            },
        ];
        for outcome in all {
            let step = graceful_end_step(&Ok(outcome.clone()));
            let expected = match &outcome {
                G::Exited { .. } => Some((EndOutcome::Ended, Some("graceful"), None)),
                G::NoLiveClaude => None,
                G::ExitStuck { .. } => Some((EndOutcome::StillRunning, None, Some("exit_stuck"))),
                G::Refused { .. } => {
                    Some((EndOutcome::Refused, None, Some("refused: unsent draft")))
                }
                G::NoCloseAuthority { .. } => Some((
                    EndOutcome::Refused,
                    None,
                    Some("no_close_authority: a graceful end needs a close authority"),
                )),
                G::CloseRefused { .. } => {
                    Some((EndOutcome::Refused, None, Some("close_refused: relaunched")))
                }
                G::WriteFailed { .. } => {
                    Some((EndOutcome::Refused, None, Some("write_failed: EPIPE")))
                }
                G::ProbeUnavailable { .. } => Some((
                    EndOutcome::Refused,
                    None,
                    Some("probe_unavailable: ps failed"),
                )),
                G::CloseOutcomeUnknown { .. } => {
                    Some((EndOutcome::Unknown, None, Some("close_outcome_unknown")))
                }
            };
            match (expected, step) {
                (None, GracefulEndStep::CloseBareShell) => {}
                (Some((o, via, reason)), GracefulEndStep::Verdict(v)) => {
                    assert_eq!(v.outcome, o, "{outcome:?}");
                    assert_eq!(v.via.as_deref(), via, "{outcome:?}");
                    match reason {
                        Some(prefix) => assert!(
                            v.reason.as_deref().is_some_and(|r| r.starts_with(prefix)),
                            "{outcome:?}: {v:?}"
                        ),
                        None => assert_eq!(v.reason, None, "{outcome:?}"),
                    }
                }
                (e, s) => panic!("{outcome:?}: expected {e:?}, got {s:?}"),
            }
        }
        // The not-found `Err` graceful_exit returns for a vanished terminal.
        let GracefulEndStep::Verdict(v) =
            graceful_end_step(&Err("Terminal session not found: t1".to_string()))
        else {
            panic!("an Err is final");
        };
        assert_eq!(v.outcome, EndOutcome::NotFound);
    }

    /// Records what `execute_terminal_end` did to the terminal.
    #[derive(Default)]
    struct EndEffects {
        graceful_calls: std::sync::atomic::AtomicUsize,
        close_calls: std::sync::atomic::AtomicUsize,
    }

    async fn run_end(
        effects: &EndEffects,
        force: bool,
        graceful: Result<crate::terminal::graceful_exit::GracefulExitOutcome, String>,
        close: Result<(), String>,
    ) -> EndVerdict {
        use std::sync::atomic::Ordering::SeqCst;
        execute_terminal_end(
            force,
            || async {
                effects.graceful_calls.fetch_add(1, SeqCst);
                graceful
            },
            || async {
                effects.close_calls.fetch_add(1, SeqCst);
                close
            },
        )
        .await
    }

    #[tokio::test]
    async fn a_refused_graceful_end_never_reaches_the_close_so_the_pty_survives() {
        use std::sync::atomic::Ordering::SeqCst;
        let fx = EndEffects::default();
        let v = run_end(
            &fx,
            false,
            Ok(
                crate::terminal::graceful_exit::GracefulExitOutcome::Refused {
                    reason: "the prompt holds an unsent draft".to_string(),
                    claude_pids: vec![42],
                },
            ),
            Ok(()),
        )
        .await;
        assert_eq!(v.outcome, EndOutcome::Refused);
        assert!(v.reason.unwrap().contains("unsent draft"));
        assert_eq!(fx.graceful_calls.load(SeqCst), 1);
        assert_eq!(
            fx.close_calls.load(SeqCst),
            0,
            "a refusal must not close the PTY"
        );
    }

    /// R0a: the close-authority refusal is a refusal like any other. It is
    /// answered `refused` with its reason, and above all it never takes the
    /// bare-shell close, because a live `claude` is in that pane.
    #[tokio::test]
    async fn a_no_close_authority_refusal_never_reaches_the_bare_shell_close() {
        use std::sync::atomic::Ordering::SeqCst;
        let fx = EndEffects::default();
        let v = run_end(
            &fx,
            false,
            Ok(
                crate::terminal::graceful_exit::GracefulExitOutcome::NoCloseAuthority {
                    claude_pids: vec![42],
                },
            ),
            Ok(()),
        )
        .await;
        assert_eq!(v.outcome, EndOutcome::Refused);
        assert!(
            v.reason
                .as_deref()
                .is_some_and(|r| r.starts_with("no_close_authority")),
            "{v:?}"
        );
        assert_eq!(
            fx.close_calls.load(SeqCst),
            0,
            "a live claude's pane must not be closed"
        );
    }

    #[tokio::test]
    async fn a_bare_shell_is_closed_and_answered_ended_via_no_live_claude() {
        use std::sync::atomic::Ordering::SeqCst;
        let fx = EndEffects::default();
        let v = run_end(
            &fx,
            false,
            Ok(crate::terminal::graceful_exit::GracefulExitOutcome::NoLiveClaude),
            Ok(()),
        )
        .await;
        assert_eq!(v.outcome, EndOutcome::Ended);
        assert_eq!(v.via.as_deref(), Some("no_live_claude"));
        assert_eq!(fx.close_calls.load(SeqCst), 1);
    }

    #[tokio::test]
    async fn a_graceful_exit_that_closed_the_tab_is_not_closed_again() {
        use std::sync::atomic::Ordering::SeqCst;
        let fx = EndEffects::default();
        let v = run_end(&fx, false, Ok(exited()), Ok(())).await;
        assert_eq!(v.outcome, EndOutcome::Ended);
        assert_eq!(v.via.as_deref(), Some("graceful"));
        assert_eq!(fx.close_calls.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn force_kills_without_typing_exit() {
        use std::sync::atomic::Ordering::SeqCst;
        let fx = EndEffects::default();
        let v = run_end(&fx, true, Ok(exited()), Ok(())).await;
        assert_eq!(v.outcome, EndOutcome::Ended);
        assert_eq!(v.via.as_deref(), Some("force"));
        assert_eq!(fx.graceful_calls.load(SeqCst), 0, "force never types /exit");
        assert_eq!(fx.close_calls.load(SeqCst), 1);

        let fx = EndEffects::default();
        let v = run_end(
            &fx,
            true,
            Ok(exited()),
            Err("Terminal session not found: t1".to_string()),
        )
        .await;
        assert_eq!(v.outcome, EndOutcome::NotFound);
        let v = run_end(
            &EndEffects::default(),
            true,
            Ok(exited()),
            Err("close task failed: cancelled".to_string()),
        )
        .await;
        assert_eq!(
            v.outcome,
            EndOutcome::Unknown,
            "an unobserved close is never ended"
        );
    }

    /// Two concurrent ends on ONE terminal: the second is refused
    /// `end_already_running` and never starts a driver; the first proceeds and
    /// its slot is released when it finishes.
    #[tokio::test]
    async fn a_second_concurrent_end_on_one_terminal_is_refused() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let slots = Arc::new(EndSlots::default());
        let drivers = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (started_tx, started_rx) = oneshot::channel::<()>();

        let first = {
            let slots = slots.clone();
            let drivers = drivers.clone();
            tokio::spawn(async move {
                single_flight_end(&slots, "term-A", || async move {
                    drivers.fetch_add(1, Ordering::SeqCst);
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    EndVerdict::new(EndOutcome::Ended, Some("graceful"), None)
                })
                .await
            })
        };
        started_rx.await.expect("first end started");
        assert!(slots.is_running("term-A"));

        let second = single_flight_end(&slots, "term-A", || {
            let drivers = drivers.clone();
            async move {
                drivers.fetch_add(1, Ordering::SeqCst);
                EndVerdict::new(EndOutcome::Ended, Some("graceful"), None)
            }
        })
        .await;
        assert_eq!(second.outcome, EndOutcome::Refused);
        assert!(second
            .reason
            .as_deref()
            .unwrap()
            .starts_with(END_ALREADY_RUNNING));
        assert_eq!(drivers.load(Ordering::SeqCst), 1, "no second driver");

        // A different terminal is not blocked by term-A's end.
        let other = single_flight_end(&slots, "term-B", || async {
            EndVerdict::new(EndOutcome::Ended, Some("force"), None)
        })
        .await;
        assert_eq!(other.outcome, EndOutcome::Ended);

        release_tx.send(()).unwrap();
        let first = first.await.unwrap();
        assert_eq!(first.outcome, EndOutcome::Ended);
        assert!(!slots.is_running("term-A"), "slot released after the end");

        // And a later end on the same terminal runs again.
        let again = single_flight_end(&slots, "term-A", || async {
            EndVerdict::new(EndOutcome::NotFound, None, None)
        })
        .await;
        assert_eq!(again.outcome, EndOutcome::NotFound);
    }

    /// A driver that panics (or whose task is cancelled) still frees the slot:
    /// the guard is released by unwinding, not by a reply path.
    #[tokio::test]
    async fn a_panicking_end_releases_its_slot() {
        let slots = Arc::new(EndSlots::default());
        let s = slots.clone();
        let panicked = tokio::spawn(async move {
            single_flight_end(&s, "term-P", || async {
                panic!("driver blew up");
            })
            .await
        })
        .await;
        assert!(panicked.unwrap_err().is_panic());
        assert!(!slots.is_running("term-P"));

        let s = slots.clone();
        let parked = tokio::spawn(async move {
            single_flight_end(&s, "term-C", std::future::pending::<EndVerdict>).await
        });
        tokio::task::yield_now().await;
        while !slots.is_running("term-C") {
            tokio::task::yield_now().await;
        }
        parked.abort();
        assert!(parked.await.unwrap_err().is_cancelled());
        assert!(!slots.is_running("term-C"));
    }

    #[test]
    fn terminal_ended_frame_carries_the_contract_fields() {
        let frame = end_frame(
            Some(json!({"grant_jti": "j1", "source_device_id": "src-device"})),
            None,
        );
        let v = terminal_ended_frame(
            &frame,
            Some(Uuid::from_u128(7)),
            Some("term-A"),
            &EndVerdict {
                outcome: EndOutcome::Ended,
                via: Some("graceful".to_string()),
                reason: None,
            },
        );
        assert_eq!(v["type"], "terminal_ended");
        assert_eq!(v["request_id"], "end-1");
        assert_eq!(v["session_id"], Uuid::from_u128(7).to_string());
        assert_eq!(v["terminal_id"], "term-A");
        assert_eq!(v["outcome"], "ended");
        assert_eq!(v["via"], "graceful");
        assert!(v.get("reason").is_none());
        assert_eq!(v["grant_jti"], "j1");
        assert_eq!(v["remote"]["source_device_id"], "src-device");
        assert_eq!(v["remote"]["grant_jti"], "j1");

        let v = terminal_ended_frame(
            &frame,
            Some(Uuid::from_u128(7)),
            None,
            &EndVerdict {
                outcome: EndOutcome::NotFound,
                via: None,
                reason: Some("session_not_local".to_string()),
            },
        );
        assert!(v["terminal_id"].is_null(), "nullable, and present");
        assert_eq!(v["outcome"], "not_found");
        assert_eq!(v["reason"], "session_not_local");
    }

    #[test]
    fn the_outcome_vocabulary_round_trips_and_fails_closed() {
        for o in [
            EndOutcome::Ended,
            EndOutcome::Refused,
            EndOutcome::StillRunning,
            EndOutcome::Unknown,
            EndOutcome::NotFound,
        ] {
            assert_eq!(EndOutcome::parse(o.as_str()), o);
            assert_eq!(serde_json::to_value(o).unwrap(), json!(o.as_str()));
        }
        assert_eq!(EndOutcome::parse("ENDED_ISH"), EndOutcome::Unknown);
        assert_eq!(EndOutcome::parse(""), EndOutcome::Unknown);
    }

    // ---- source-side client -----------------------------------------------

    #[tokio::test]
    async fn end_sends_the_contract_frame_and_the_ended_reply_wakes_it() {
        let client = Arc::new(RemoteAttachClient::new());
        let mut pump = client.lock_outbound().await;
        let c = client.clone();
        let task = tokio::spawn(async move {
            c.end(
                EndGrant::Attached {
                    grant_jti: "jti-1",
                    terminal_id: Some("remote-term"),
                },
                true,
                Duration::from_secs(5),
            )
            .await
        });
        let sent = pump.recv().await.expect("frame sent");
        assert_eq!(sent["type"], "remote_terminal_end");
        // The open-tab path names the attached grant and never re-sends the JWT.
        assert!(sent.get("grant").is_none());
        assert_eq!(sent["grant_jti"], "jti-1");
        assert_eq!(sent["terminal_id"], "remote-term");
        assert_eq!(sent["force"], true);
        let rid = sent["request_id"].as_str().unwrap().to_string();
        // Routed as the relay dispatch arm routes it.
        assert!(client.handle_inbound(
            "remote_terminal_ended",
            &json!({
                "type": "remote_terminal_ended",
                "request_id": rid,
                "session_id": "s-1",
                "terminal_id": "remote-term",
                "outcome": "ended",
                "via": "force",
            }),
        ));
        let reply = task.await.unwrap();
        assert_eq!(reply.outcome, EndOutcome::Ended);
        assert_eq!(reply.via.as_deref(), Some("force"));
        assert_eq!(reply.terminal_id.as_deref(), Some("remote-term"));
        assert!(client.pending_end.lock().unwrap().is_empty());
    }

    /// A caller that goes away (the `/ui-bridge/tauri/invoke` HTTP client
    /// disconnecting) DROPS the `end` future mid-wait. Its waiter must go with
    /// it, not sit in `pending_end` until the next reconnect.
    #[tokio::test]
    async fn a_dropped_end_future_leaves_no_waiter_behind() {
        let client = Arc::new(RemoteAttachClient::new());
        let mut pump = client.lock_outbound().await;
        let c = client.clone();
        let task = tokio::spawn(async move {
            c.end(
                EndGrant::Fresh { grant: "g" },
                false,
                Duration::from_secs(60),
            )
            .await
        });
        // The frame was sent, so the waiter is registered and parked.
        let _sent = pump.recv().await.expect("frame sent");
        assert_eq!(client.pending_end.lock().unwrap().len(), 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            client.pending_end.lock().unwrap().is_empty(),
            "a dropped end must not leak its pending_end entry"
        );
    }

    #[tokio::test]
    async fn a_fresh_grant_end_names_no_terminal() {
        let client = Arc::new(RemoteAttachClient::new());
        let mut pump = client.lock_outbound().await;
        let c = client.clone();
        let task = tokio::spawn(async move {
            c.end(
                EndGrant::Fresh { grant: "g" },
                false,
                Duration::from_millis(50),
            )
            .await
        });
        let sent = pump.recv().await.expect("frame sent");
        // The fresh-grant path carries the JWT, as `remote_terminal_attach` does.
        assert_eq!(sent["grant"], "g");
        assert!(sent.get("grant_jti").is_none());
        assert!(sent.get("terminal_id").is_none());
        assert_eq!(sent["force"], false);
        let reply = task.await.unwrap();
        assert_eq!(
            reply.outcome,
            EndOutcome::Unknown,
            "a timeout is never ended"
        );
    }

    #[tokio::test]
    async fn an_end_timeout_is_unknown_and_clears_the_pending_slot() {
        let client = RemoteAttachClient::new();
        let _pump = client.lock_outbound().await;
        let reply = client
            .end(
                EndGrant::Fresh { grant: "g" },
                false,
                Duration::from_millis(50),
            )
            .await;
        assert_eq!(reply.outcome, EndOutcome::Unknown);
        assert!(reply.reason.unwrap().starts_with("timeout"));
        assert!(client.pending_end.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_end_with_no_relay_is_unknown_and_nothing_waits() {
        let client = RemoteAttachClient::new();
        let reply = client
            .end(
                EndGrant::Fresh { grant: "g" },
                false,
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(reply.outcome, EndOutcome::Unknown);
        assert!(reply.reason.unwrap().starts_with("relay_unavailable"));
        assert!(client.pending_end.lock().unwrap().is_empty());
    }

    /// A correlated refusal — the relay's bare `error` or the target's
    /// translated `remote_terminal_error` — resolves the end as `refused`
    /// with the code leading the reason.
    #[tokio::test]
    async fn correlated_errors_resolve_a_pending_end_as_refused() {
        for msg_type in ["error", "remote_terminal_error"] {
            let client = Arc::new(RemoteAttachClient::new());
            let mut pump = client.lock_outbound().await;
            let c = client.clone();
            let task = tokio::spawn(async move {
                c.end(
                    EndGrant::Fresh { grant: "g" },
                    false,
                    Duration::from_secs(5),
                )
                .await
            });
            let sent = pump.recv().await.expect("frame sent");
            let rid = sent["request_id"].as_str().unwrap().to_string();
            assert!(client.handle_inbound(
                msg_type,
                &json!({
                    "type": msg_type,
                    "request_id": rid,
                    "code": "attach_grant_expired",
                    "message": "the attach grant has expired",
                }),
            ));
            let reply = task.await.unwrap();
            assert_eq!(reply.outcome, EndOutcome::Refused, "{msg_type}");
            assert!(
                reply
                    .reason
                    .as_deref()
                    .unwrap()
                    .starts_with("attach_grant_expired"),
                "{msg_type}"
            );
        }
    }

    /// The relay's own `end_reply_timeout` is `unknown`, not `refused` — and
    /// neither it nor `end_already_pending` may close an open tab.
    #[tokio::test]
    async fn a_relay_end_timeout_is_unknown_and_never_fatal_to_a_tab() {
        let client = Arc::new(RemoteAttachClient::new());
        let mut pump = client.lock_outbound().await;
        let c = client.clone();
        let task = tokio::spawn(async move {
            c.end(
                EndGrant::Attached {
                    grant_jti: "jti-tab",
                    terminal_id: None,
                },
                false,
                Duration::from_secs(5),
            )
            .await
        });
        let sent = pump.recv().await.expect("frame sent");
        let rid = sent["request_id"].as_str().unwrap().to_string();
        assert!(client.handle_inbound(
            "remote_terminal_error",
            &json!({
                "type": "remote_terminal_error",
                "request_id": rid,
                "grant_jti": "jti-tab",
                "code": END_REPLY_TIMEOUT_CODE,
                "message": "the target did not answer",
            }),
        ));
        let reply = task.await.unwrap();
        assert_eq!(reply.outcome, EndOutcome::Unknown);
        assert!(!is_fatal_remote_error(END_REPLY_TIMEOUT_CODE));
        assert!(!is_fatal_remote_error("end_already_pending"));
    }

    /// Send an end, answer it with one correlated error frame, return the reply.
    async fn end_answered_by(
        client: &Arc<RemoteAttachClient>,
        grant: EndGrant<'static>,
        msg_type: &str,
        code: &str,
        grant_jti: Option<&str>,
    ) -> EndReply {
        let mut pump = client.lock_outbound().await;
        let c = client.clone();
        let task = tokio::spawn(async move { c.end(grant, false, Duration::from_secs(5)).await });
        let sent = pump.recv().await.expect("frame sent");
        let rid = sent["request_id"].as_str().unwrap().to_string();
        let mut frame = json!({
            "type": msg_type,
            "request_id": rid,
            "code": code,
            "message": "m",
        });
        if let Some(j) = grant_jti {
            frame["grant_jti"] = json!(j);
        }
        assert!(client.handle_inbound(msg_type, &frame), "{msg_type}/{code}");
        task.await.unwrap()
    }

    /// `target_not_connected` means opposite things on the two frames: on a
    /// `remote_terminal_error` the end was forwarded and the target dropped
    /// before answering (`unknown`); on a bare `error` it was never sent
    /// (`refused`). The mapping is on frame type plus code.
    #[tokio::test]
    async fn target_not_connected_is_unknown_when_forwarded_and_refused_when_never_sent() {
        let client = Arc::new(RemoteAttachClient::new());
        let forwarded = end_answered_by(
            &client,
            EndGrant::Fresh { grant: "g" },
            "remote_terminal_error",
            "target_not_connected",
            None,
        )
        .await;
        assert_eq!(forwarded.outcome, EndOutcome::Unknown);
        assert!(forwarded
            .reason
            .as_deref()
            .unwrap()
            .starts_with("target_not_connected"));

        let never_sent = end_answered_by(
            &client,
            EndGrant::Fresh { grant: "g" },
            "error",
            "target_not_connected",
            None,
        )
        .await;
        assert_eq!(never_sent.outcome, EndOutcome::Refused);
        assert!(never_sent
            .reason
            .as_deref()
            .unwrap()
            .starts_with("target_not_connected"));
    }

    /// `listener_lost` after the forward is `unknown` — and, correlated to an
    /// end, it does not close the open tab whose grant the end rode on, even
    /// though the same code IS fatal to an uncorrelated pane error.
    #[tokio::test]
    async fn listener_lost_on_an_end_is_unknown_and_keeps_the_tab() {
        let client = Arc::new(RemoteAttachClient::new());
        let pane = new_pane(&client, "jti-tab", AttachedRing::default());
        client.register_pane(pane.clone());
        let reply = end_answered_by(
            &client,
            EndGrant::Attached {
                grant_jti: "jti-tab",
                terminal_id: None,
            },
            "remote_terminal_error",
            "listener_lost",
            Some("jti-tab"),
        )
        .await;
        assert_eq!(reply.outcome, EndOutcome::Unknown);
        assert!(client.pane("jti-tab").is_some(), "tab kept");
        assert!(!pane.is_finished(), "tab still live");
    }

    /// Every other `remote_terminal_error` code is the target's own refusal,
    /// and `end_already_pending` (a bare `error`) is the relay's.
    #[tokio::test]
    async fn target_refusals_and_end_already_pending_are_refused() {
        let client = Arc::new(RemoteAttachClient::new());
        for (msg_type, code) in [
            ("remote_terminal_error", "remote_block_required"),
            ("remote_terminal_error", "operator_stamp_required"),
            ("remote_terminal_error", "attach_terminal_mismatch"),
            ("error", "end_already_pending"),
            ("error", "listener_lost"),
            ("error", END_REPLY_TIMEOUT_CODE),
        ] {
            let reply = end_answered_by(
                &client,
                EndGrant::Fresh { grant: "g" },
                msg_type,
                code,
                None,
            )
            .await;
            assert_eq!(reply.outcome, EndOutcome::Refused, "{msg_type}/{code}");
            assert!(reply.reason.as_deref().unwrap().starts_with(code));
        }
        assert!(!is_fatal_remote_error("end_already_pending"));
        assert!(!is_fatal_remote_error("target_not_connected"));
    }

    #[tokio::test]
    async fn a_relay_drop_settles_a_pending_end_as_unknown() {
        let client = Arc::new(RemoteAttachClient::new());
        let mut pump = client.lock_outbound().await;
        let c = client.clone();
        let task = tokio::spawn(async move {
            c.end(
                EndGrant::Fresh { grant: "g" },
                false,
                Duration::from_secs(5),
            )
            .await
        });
        let _ = pump.recv().await.expect("frame sent");
        client.on_relay_disconnected();
        let reply = task.await.unwrap();
        assert_eq!(reply.outcome, EndOutcome::Unknown);
        assert!(reply.reason.unwrap().starts_with("relay_disconnected"));
    }

    #[test]
    fn an_ended_reply_without_an_outcome_is_unknown() {
        let reply = parse_ended(&json!({"type": "remote_terminal_ended", "request_id": "r"}));
        assert_eq!(reply.outcome, EndOutcome::Unknown);
        let reply = parse_ended(&json!({"outcome": "still_running", "reason": "exit_stuck"}));
        assert_eq!(reply.outcome, EndOutcome::StillRunning);
        assert_eq!(reply.reason.as_deref(), Some("exit_stuck"));
    }

    fn attached_frame(request_id: &str, jti: &str, buf: &[u8], start: u64) -> Value {
        json!({
            "type": "remote_terminal_attached",
            "request_id": request_id,
            "grant_jti": jti,
            "terminal_id": "remote-term",
            "buffer": STANDARD.encode(buf),
            "start_offset": start,
            "total_bytes_produced": start + buf.len() as u64,
        })
    }

    /// attach → the outbound queue carries `remote_terminal_attach`; the
    /// matching `remote_terminal_attached` resolves it with the decoded ring.
    #[tokio::test]
    async fn attach_round_trips_through_the_outbound_queue() {
        let client = RemoteAttachClient::new();
        // A relay connection holds the pump, as it does in production.
        let mut pump = client.lock_outbound().await;
        let fut = client.attach("grant.jwt", 120, 40, Duration::from_secs(5));
        tokio::pin!(fut);
        // Poll once so the frame is queued and the pending entry registered.
        assert!(
            futures_util::poll!(fut.as_mut()).is_pending(),
            "attach must wait for the reply"
        );
        let frame = pump.try_recv().expect("the attach frame was queued");
        assert_eq!(frame["type"], "remote_terminal_attach");
        assert_eq!(frame["grant"], "grant.jwt");
        assert_eq!(frame["cols"], 120);
        assert_eq!(frame["rows"], 40);
        let rid = frame["request_id"].as_str().unwrap().to_string();

        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(&rid, "jti-9", b"ring bytes", 42)
        ));
        let reply = fut.await.expect("attached");
        assert_eq!(reply.grant_jti, "jti-9");
        assert_eq!(reply.terminal_id, "remote-term");
        assert_eq!(reply.ring.buffer, b"ring bytes");
        assert_eq!(reply.ring.start_offset, 42);
        assert_eq!(reply.ring.total_bytes_produced, 52);
    }

    /// A backend `error {request_id, code}` and a target
    /// `remote_terminal_error {request_id, code}` both resolve a pending
    /// attach with the typed code; an unrelated `error` is not consumed.
    #[tokio::test]
    async fn attach_refusals_resolve_with_typed_codes() {
        let client = RemoteAttachClient::new();
        // A relay connection holds the pump, as it does in production.
        let mut pump = client.lock_outbound().await;
        for (msg_type, code) in [
            ("error", "attach_grant_wrong_source"),
            ("remote_terminal_error", "session_not_local"),
        ] {
            let fut = client.attach("g", 80, 24, Duration::from_secs(5));
            tokio::pin!(fut);
            assert!(futures_util::poll!(fut.as_mut()).is_pending());
            let frame = pump.try_recv().unwrap();
            let rid = frame["request_id"].as_str().unwrap().to_string();
            assert!(client.handle_inbound(
                msg_type,
                &json!({"type": msg_type, "request_id": rid, "code": code, "message": "no"})
            ));
            let err = fut.await.expect_err("refused");
            assert_eq!(err.code, code);
        }
        assert!(
            !client.handle_inbound("error", &json!({"type": "error", "request_id": "ghost"})),
            "an error for no pending request is left to the relay's warn arm"
        );
    }

    /// With no relay connection holding the pump, attach and create refuse at
    /// once as `relay_unavailable` — nothing was sent, nothing is left pending.
    #[tokio::test]
    async fn attach_and_create_refuse_immediately_when_no_relay_holds_the_pump() {
        let client = RemoteAttachClient::new();
        let err = client
            .attach("g", 80, 24, Duration::from_secs(60))
            .await
            .expect_err("no relay");
        assert_eq!(err.code, "relay_unavailable");
        assert!(client.pending.lock().unwrap().is_empty());
        let err = client
            .create("g", 80, 24, None, None, None, Duration::from_secs(60))
            .await
            .expect_err("no relay");
        assert_eq!(err.code, "relay_unavailable");
        assert!(client.pending_create.lock().unwrap().is_empty());
    }

    /// A relay drop settles an attach still waiting for its reply, so the
    /// attach timeout is left meaning only "the target never answered".
    #[tokio::test]
    async fn a_relay_drop_settles_a_pending_attach_as_relay_disconnected() {
        let client = RemoteAttachClient::new();
        // A relay connection holds the pump, as it does in production.
        let _pump = client.lock_outbound().await;
        let fut = client.attach("g", 80, 24, Duration::from_secs(60));
        tokio::pin!(fut);
        assert!(futures_util::poll!(fut.as_mut()).is_pending());
        client.on_relay_disconnected();
        let err = fut.await.expect_err("settled by the drop");
        assert_eq!(err.code, "relay_disconnected");
        assert!(client.pending.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn attach_times_out_with_a_typed_error_and_clears_the_pending_slot() {
        let client = RemoteAttachClient::new();
        // A relay connection holds the pump, as it does in production.
        let _pump = client.lock_outbound().await;
        let err = client
            .attach("g", 80, 24, Duration::from_millis(50))
            .await
            .expect_err("timeout");
        assert_eq!(err.code, "timeout");
        assert!(client.pending.lock().unwrap().is_empty());
    }

    /// Inbound output / exit / error frames reach the pane registered under
    /// their jti; exit and error unregister it.
    #[tokio::test]
    async fn inbound_frames_route_to_the_registered_pane() {
        let client = RemoteAttachClient::new();
        let pane = Arc::new(RemotePaneIo::new(
            "jti-1",
            "remote-term",
            "grant.jwt",
            client.sink(),
            80,
            24,
            AttachedRing::default(),
        ));
        client.register_pane(pane.clone());
        assert_eq!(client.live_pane_count(), 1);
        let reader = pane.reader().unwrap();

        assert!(client.handle_inbound(
            "remote_terminal_output",
            &json!({"grant_jti": "jti-1", "terminal_id": "remote-term", "data": STANDARD.encode(b"abc")})
        ));
        assert!(client.handle_inbound(
            "remote_terminal_output",
            &json!({"grant_jti": "other", "terminal_id": "x", "data": STANDARD.encode(b"ZZZ")})
        ));
        assert!(client.handle_inbound(
            "remote_terminal_exit",
            &json!({"grant_jti": "jti-1", "terminal_id": "remote-term", "exit_code": 3})
        ));
        let bytes = tokio::task::spawn_blocking(move || {
            let mut r = reader;
            let mut out = Vec::new();
            r.read_to_end(&mut out).unwrap();
            out
        })
        .await
        .unwrap();
        assert_eq!(bytes, b"abc", "another jti's output must not leak in");
        assert_eq!(pane.wait(), Ok(3));
        assert!(client.pane("jti-1").is_none(), "exit unregisters the pane");

        // Error path.
        let pane2 = Arc::new(RemotePaneIo::new(
            "jti-2",
            "remote-term",
            "grant.jwt",
            client.sink(),
            80,
            24,
            AttachedRing::default(),
        ));
        client.register_pane(pane2.clone());
        assert!(client.handle_inbound(
            "remote_terminal_error",
            &json!({"grant_jti": "jti-2", "terminal_id": "remote-term", "code": "attach_grant_expired", "message": "gone"})
        ));
        assert_eq!(
            pane2.wait(),
            Ok(crate::terminal::remote_pane_io::ERROR_EXIT_CODE)
        );
        assert!(client.pane("jti-2").is_none());
        assert!(!client.handle_inbound("something_else", &json!({})));
    }

    /// A relay reconnect re-presents every live pane's grant, and the reply
    /// (correlated by the `reattach:` prefix) is spliced from the last byte
    /// seen rather than replayed whole.
    #[tokio::test]
    async fn reconnect_represents_grants_and_splices_the_ring() {
        let client = RemoteAttachClient::new();
        let pane = Arc::new(RemotePaneIo::new(
            "jti-1",
            "remote-term",
            "grant.jwt",
            client.sink(),
            80,
            24,
            AttachedRing {
                buffer: b"0123456789".to_vec(),
                start_offset: 0,
                total_bytes_produced: 10,
                history_start: None,
            },
        ));
        client.register_pane(pane.clone());
        let reader = pane.reader().unwrap();

        client.on_relay_connected();
        let frame = client.lock_outbound().await.try_recv().unwrap();
        assert_eq!(frame["type"], "remote_terminal_attach");
        assert!(rid_of(&frame).starts_with("reattach:jti-1#"), "{frame}");
        assert_eq!(frame["grant"], "grant.jwt");

        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&frame), "jti-1", b"56789ABCDE", 5)
        ));
        pane.mark_exit(0);
        let bytes = tokio::task::spawn_blocking(move || {
            let mut r = reader;
            let mut out = Vec::new();
            r.read_to_end(&mut out).unwrap();
            out
        })
        .await
        .unwrap();
        assert_eq!(bytes, b"0123456789ABCDE");
    }

    /// A5 (plan
    /// `2026-09-26-a5-reattach-acceptance-has-no-drivable-trigger-so-have-offset-ships-unexercised`,
    /// Phase 3): the reattach reply is classified on the SOURCE against the
    /// `have_offset` it presented, and the pane keeps the latest record — a
    /// true reattach first, then a fresh tail that marks a FALSE loss.
    #[tokio::test]
    async fn reattach_reply_is_classified_against_the_have_offset_sent() {
        let client = RemoteAttachClient::new();
        let pane = Arc::new(RemotePaneIo::new(
            "jti-a5",
            "remote-term",
            "grant.jwt",
            client.sink(),
            80,
            24,
            AttachedRing {
                buffer: b"x".to_vec(),
                start_offset: 199_999,
                total_bytes_produced: 200_000,
                history_start: Some(0),
            },
        ));
        client.register_pane(pane.clone());
        assert!(pane.last_reattach().is_none());

        // Echo the outbound frame's per-attempt request id, as the target does.
        let reply = |rid: &Value, start: u64, total: u64, buf: &[u8]| {
            let mut f = attached_frame(rid.as_str().unwrap(), "jti-a5", buf, start);
            f["total_bytes_produced"] = json!(total);
            f["ring_start_offset"] = json!(0);
            f
        };

        // 1. The target shipped from `have`: the arm A5 passes on.
        client.on_relay_connected();
        let frame = client.lock_outbound().await.try_recv().unwrap();
        assert_eq!(frame["have_offset"], 200_000);
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &reply(&frame["request_id"], 200_000, 300_000, b"new")
        ));
        let rec = pane.last_reattach().expect("recorded");
        assert_eq!(rec.arm, ReattachArm::ReattachFromHave);
        assert_eq!(
            (rec.have_offset, rec.start_offset, rec.ring_start_offset),
            (200_000, 200_000, Some(0))
        );
        assert_eq!(rec.total_bytes_produced, 300_000);
        assert_eq!(rec.lost_bytes_marked, 0);

        // Release the reattach claim, as the supervisor would on success, so
        // the next reconnect re-presents the pane.
        for req in client.take_reattach_requests() {
            req.pane.end_reattach();
        }

        // 2. A later reconnect answered with a bounded tail although the ring
        // still held [have, start): a FALSE loss, and the record is the latest.
        client.on_relay_connected();
        let frame = client.lock_outbound().await.try_recv().unwrap();
        assert_eq!(frame["have_offset"], 200_003);
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &reply(&frame["request_id"], 250_000, 400_000, b"tail")
        ));
        let rec = pane.last_reattach().expect("recorded");
        assert_eq!(rec.arm, ReattachArm::FreshTail);
        assert_eq!(rec.have_offset, 200_003);
        assert_eq!(rec.lost_bytes_marked, 250_000 - 200_003);
    }

    // ---- Phase 5: flow gates, ring slicing, lazy history -----------------

    /// Pause → withheld frames mark `skipped` → resume reports it; a resume
    /// with nothing withheld, a second pause, and a resume of an unknown
    /// grant are all what they say.
    #[test]
    fn flow_gate_transitions_report_what_was_withheld() {
        let gates = RemoteFlowGates::new();
        assert_eq!(gates.set_paused("a", false), FlowTransition::Unchanged);
        assert_eq!(gates.set_paused("a", true), FlowTransition::Paused);
        assert_eq!(gates.set_paused("a", true), FlowTransition::Unchanged);
        assert!(gates.is_paused("a"));
        assert!(!gates.is_paused("b"));
        assert_eq!(
            gates.set_paused("a", false),
            FlowTransition::Resumed { skipped: false }
        );
        assert!(!gates.is_paused("a"));

        assert_eq!(gates.set_paused("a", true), FlowTransition::Paused);
        gates.note_skipped("a");
        gates.note_skipped("zzz"); // unknown: no entry is created
        assert!(!gates.is_paused("zzz"));
        assert_eq!(
            gates.set_paused("a", false),
            FlowTransition::Resumed { skipped: true }
        );
        // `remove` forgets a paused gate outright — a later resume is a no-op.
        assert_eq!(gates.set_paused("c", true), FlowTransition::Paused);
        gates.remove("c");
        assert_eq!(gates.set_paused("c", false), FlowTransition::Unchanged);
    }

    /// The outbound decision: forwarded while ANY bound subscriber is open,
    /// withheld (and remembered) once every one of them is paused, and never
    /// forwarded on remote grounds with no subscriber at all.
    #[test]
    fn remote_output_is_withheld_only_when_every_subscriber_is_paused() {
        let gates = RemoteFlowGates::new();
        let both = vec!["p".to_string(), "q".to_string()];
        assert!(!gates.admit_remote_output(&[]));
        assert!(gates.admit_remote_output(&both));
        gates.set_paused("p", true);
        assert!(gates.admit_remote_output(&both), "q is still open");
        gates.set_paused("q", true);
        assert!(!gates.admit_remote_output(&both));
        assert_eq!(
            gates.set_paused("p", false),
            FlowTransition::Resumed { skipped: true }
        );
        assert_eq!(
            gates.set_paused("q", false),
            FlowTransition::Resumed { skipped: true }
        );
    }

    /// `grants_bound_to` lists exactly the unexpired grants bound to the
    /// terminal, by jti.
    /// `has_bound_try` answers the bound/unbound question without blocking,
    /// ignores expired and unbound rows, and reports a held lock as UNKNOWN.
    #[test]
    fn has_bound_try_answers_without_blocking_and_is_unknown_while_locked() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("live", Some("t1"), NOW + 100), NOW);
        table.insert(grant("stale", Some("t2"), NOW - 1), NOW - 10);
        table.insert(grant("unbound", None, NOW + 100), NOW);
        assert_eq!(table.has_bound_try("t1", NOW), Some(true));
        assert_eq!(table.has_bound_try("t2", NOW), Some(false), "expired row");
        assert_eq!(table.has_bound_try("t3", NOW), Some(false), "no row");
        let held = table.inner.lock().unwrap();
        assert_eq!(table.has_bound_try("t1", NOW), None, "held lock is UNKNOWN");
        drop(held);
        assert_eq!(table.has_bound_try("t1", NOW), Some(true));
    }

    #[test]
    fn grants_bound_to_lists_live_subscribers_of_a_terminal() {
        let table = RemoteAttachGrants::new();
        table.insert(grant("live", Some("t1"), NOW + 100), NOW);
        table.insert(grant("other", Some("t2"), NOW + 100), NOW);
        table.insert(grant("unbound", None, NOW + 100), NOW);
        table.insert(grant("stale", Some("t1"), NOW - 1), NOW - 10);
        let mut jtis = table.grants_bound_to("t1", NOW);
        jtis.sort();
        assert_eq!(jtis, vec!["live".to_string()]);
        assert!(table.grants_bound_to("t9", NOW).is_empty());
    }

    /// Ring helpers: the attach tail keeps the LAST `cap` bytes with a
    /// corrected start offset; the range slice clamps to what the ring holds.
    #[test]
    fn attach_tail_and_slice_ring_keep_offsets_honest() {
        let data = b"0123456789";
        assert_eq!(attach_tail(data, 100, 4), (&b"6789"[..], 106));
        assert_eq!(attach_tail(data, 100, 10), (&data[..], 100));
        assert_eq!(attach_tail(data, 100, 64), (&data[..], 100));
        assert_eq!(
            slice_ring(data, 100, Some(102), Some(105)),
            (&b"234"[..], 102)
        );
        assert_eq!(slice_ring(data, 100, None, None), (&data[..], 100));
        // Below the ring: clamped up to the ring start.
        assert_eq!(
            slice_ring(data, 100, Some(5), Some(103)),
            (&b"012"[..], 100)
        );
        // Past the ring: empty, anchored at the ring end.
        assert_eq!(slice_ring(data, 100, Some(500), None), (&b""[..], 110));
        // Inverted range: empty at `from`.
        assert_eq!(slice_ring(data, 100, Some(107), Some(103)), (&b""[..], 107));
    }

    /// The attach reply's `ring_start_offset` lands on the ring as
    /// `history_start`; a reply without it reads as `None`.
    #[test]
    fn attached_frame_carries_the_ring_start_when_present() {
        let mut f = attached_frame("r", "j", b"tail", 900);
        assert_eq!(parse_attached(&f).unwrap().ring.history_start, None);
        f["ring_start_offset"] = json!(100);
        assert_eq!(parse_attached(&f).unwrap().ring.history_start, Some(100));
    }

    /// Lazy history: the request goes out as `remote_terminal_buffer` with the
    /// range, the correlated reply resolves the waiter WITHOUT touching the
    /// pane's stream, and an uncorrelated buffer still splices.
    #[tokio::test]
    async fn history_request_resolves_without_splicing_the_pane() {
        let client = RemoteAttachClient::new();
        let pane = Arc::new(RemotePaneIo::new(
            "jti-h",
            "remote-term",
            "grant.jwt",
            client.sink(),
            80,
            24,
            AttachedRing {
                buffer: b"tail".to_vec(),
                start_offset: 1_000,
                total_bytes_produced: 1_004,
                history_start: Some(200),
            },
        ));
        client.register_pane(pane.clone());
        assert_eq!(pane.history_range(), Some((200, 1_000)));

        let fut = client.request_history(&pane, 200, 1_000, Duration::from_secs(5));
        tokio::pin!(fut);
        assert!(futures_util::poll!(fut.as_mut()).is_pending());
        let frame = client.lock_outbound().await.try_recv().unwrap();
        assert_eq!(frame["type"], "remote_terminal_buffer");
        assert_eq!(frame["grant_jti"], "jti-h");
        assert_eq!(frame["terminal_id"], "remote-term");
        assert_eq!(frame["from_offset"], 200);
        assert_eq!(frame["to_offset"], 1_000);
        let rid = frame["request_id"].as_str().unwrap().to_string();
        assert!(rid.starts_with(HISTORY_PREFIX));

        let mut reply = attached_frame(&rid, "jti-h", b"older", 200);
        reply["type"] = json!("remote_terminal_buffer");
        assert!(client.handle_inbound("remote_terminal_buffer", &reply));
        let got = fut.await.expect("history");
        assert_eq!(got.ring.buffer, b"older");
        assert_eq!(got.ring.start_offset, 200);
        // The pane's stream did not move: history is returned, not spliced.
        assert_eq!(pane.remote_offset(), 1_004);

        // An UNSOLICITED buffer (the target's flow-resume resync) splices.
        let mut resync = attached_frame("resync", "jti-h", b"tailMORE", 1_000);
        resync["type"] = json!("remote_terminal_buffer");
        assert!(client.handle_inbound("remote_terminal_buffer", &resync));
        assert_eq!(pane.remote_offset(), 1_008);
    }

    /// A cancelled attach or history request (the future dropped mid-wait)
    /// leaves no waiter behind in `pending`.
    #[tokio::test]
    async fn a_dropped_request_future_removes_its_pending_entry() {
        let client = RemoteAttachClient::new();
        let _pump = client.lock_outbound().await;
        let r = tokio::time::timeout(
            Duration::from_millis(20),
            client.attach("grant.jwt", 80, 24, Duration::from_secs(60)),
        )
        .await;
        assert!(r.is_err(), "cancelled mid-wait");
        assert_eq!(client.pending_len(), 0, "attach waiter removed on drop");

        let pane = RemotePaneIo::new(
            "jti-h",
            "t",
            "g",
            client.sink(),
            80,
            24,
            AttachedRing::default(),
        );
        let r = tokio::time::timeout(
            Duration::from_millis(20),
            client.request_history(&pane, 5, 5, Duration::from_secs(60)),
        )
        .await;
        assert!(r.is_err());
        assert_eq!(client.pending_len(), 0, "history waiter removed on drop");
    }

    /// A1 source side: a `remote_terminal_input_ack` is routed to the pane by
    /// `grant_jti` and updates its `last_input_acked`; an ack naming a jti no
    /// live pane holds is consumed and changes nothing.
    #[tokio::test]
    async fn input_ack_routes_to_the_pane_by_grant_jti_and_unknown_is_ignored() {
        let client = RemoteAttachClient::new();
        let pane = Arc::new(RemotePaneIo::new(
            "jti-ack",
            "remote-term",
            "grant.jwt",
            client.sink(),
            80,
            24,
            AttachedRing::default(),
        ));
        client.register_pane(pane.clone());

        let ack = json!({
            "type": "remote_terminal_input_ack",
            "grant_jti": "jti-ack",
            "terminal_id": "remote-term",
            "seq": 9,
            "bytes": 2,
            "accepted": true,
            "via": "traffic",
            "accepted_at": "2026-09-27T12:00:00.000Z",
            "some_future_field": "kept by the relay, ignored here",
        });
        assert!(client.handle_inbound("remote_terminal_input_ack", &ack));
        let i = pane.interactivity();
        assert_eq!(i.acks_received, 1);
        let acked = i.last_input_acked.expect("recorded");
        assert_eq!(acked.seq, Some(9));
        assert!(acked.accepted);

        let mut stranger = ack.clone();
        stranger["grant_jti"] = json!("jti-nobody");
        stranger["seq"] = json!(10);
        assert!(client.handle_inbound("remote_terminal_input_ack", &stranger));
        let i = pane.interactivity();
        assert_eq!(
            i.acks_received, 1,
            "an ack for another jti must not land here"
        );
        assert_eq!(i.last_input_acked.clone().unwrap().seq, Some(9));

        // Right jti, WRONG terminal: dropped. Absent terminal_id: accepted.
        let mut crossed = ack.clone();
        crossed["terminal_id"] = json!("some-other-term");
        crossed["seq"] = json!(11);
        assert!(client.handle_inbound("remote_terminal_input_ack", &crossed));
        assert_eq!(pane.interactivity().acks_received, 1);
        let mut bare = ack.clone();
        bare.as_object_mut().unwrap().remove("terminal_id");
        bare["seq"] = json!(12);
        assert!(client.handle_inbound("remote_terminal_input_ack", &bare));
        assert_eq!(pane.interactivity().last_input_acked.unwrap().seq, Some(12));
    }

    /// A refused RE-attach — the backend's bare `error` or the target's
    /// `remote_terminal_error`, correlated only by the `reattach:<jti>`
    /// request id — closes the pane it names with the typed code instead of
    /// leaving a tab open that nothing routes to any more.
    #[tokio::test]
    async fn refused_reattach_closes_the_pane() {
        for (msg_type, code) in [
            ("error", "attach_grant_expired"),
            ("remote_terminal_error", "session_not_local"),
        ] {
            let client = RemoteAttachClient::new();
            let pane = Arc::new(RemotePaneIo::new(
                "jti-1",
                "remote-term",
                "grant.jwt",
                client.sink(),
                80,
                24,
                AttachedRing::default(),
            ));
            client.register_pane(pane.clone());
            client.on_relay_connected();
            let frame = client.lock_outbound().await.try_recv().unwrap();
            assert!(rid_of(&frame).starts_with("reattach:jti-1#"), "{frame}");

            assert!(
                client.handle_inbound(
                    msg_type,
                    &json!({"type": msg_type, "request_id": rid_of(&frame), "code": code, "message": "gone"})
                ),
                "{msg_type} for a reattach id is consumed"
            );
            // The refusal went to the reattach supervisor's waiter; the
            // supervisor settles it (no renewer here, so expiry is final too).
            let reqs = client.take_reattach_requests();
            assert_eq!(reqs.len(), 1, "{msg_type}: one supervisor queued");
            for req in reqs {
                supervise_reattach(&client, req, ReattachPolicy::default()).await;
            }
            assert!(pane.is_finished(), "{msg_type}: pane closed");
            assert_eq!(
                pane.wait(),
                Ok(crate::terminal::remote_pane_io::ERROR_EXIT_CODE)
            );
            assert!(client.pane("jti-1").is_none(), "{msg_type}: pane dropped");
        }
    }

    // ---- reattach supervisor (plan 2026-10-02) ------------------------------

    struct FixedRenewer {
        calls: StdMutex<Vec<(String, Option<String>)>>,
        next: StdMutex<Vec<RenewedGrant>>,
    }

    impl FixedRenewer {
        fn new(grants: &[(&str, &str)]) -> Arc<Self> {
            Arc::new(Self {
                calls: StdMutex::new(Vec::new()),
                next: StdMutex::new(
                    grants
                        .iter()
                        .rev()
                        .map(|(jti, grant)| RenewedGrant {
                            grant_jti: jti.to_string(),
                            grant: grant.to_string(),
                            expires_at: None,
                        })
                        .collect(),
                ),
            })
        }
    }

    impl GrantRenewer for FixedRenewer {
        fn renew<'a>(
            &'a self,
            session_id: &'a str,
            target_device_id: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<RenewedGrant, String>> + Send + 'a>,
        > {
            self.calls
                .lock()
                .unwrap()
                .push((session_id.to_string(), target_device_id.map(str::to_string)));
            let next = self.next.lock().unwrap().pop();
            Box::pin(async move { next.ok_or_else(|| "coord refused".to_string()) })
        }
    }

    /// A process-lifetime client, so a supervisor can be SPAWNED against it
    /// the way production spawns one against `client()`.
    fn leaked_client() -> &'static RemoteAttachClient {
        Box::leak(Box::new(RemoteAttachClient::new()))
    }

    /// The request id a reattach frame went out with — what the target echoes.
    fn rid_of(frame: &Value) -> &str {
        frame["request_id"]
            .as_str()
            .expect("a reattach frame carries a request id")
    }

    /// The relay's refusal of the reattach attempt `frame` carried.
    fn reattach_refusal(frame: &Value, code: &str) -> Value {
        json!({"type": "error", "request_id": rid_of(frame), "code": code, "message": "m"})
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn reattach_refusals_are_classified() {
        use ReattachStep::*;
        for (code, just_renewed, want) in [
            ("target_not_connected", false, Retry),
            ("relay_disconnected", false, Retry),
            ("relay_unavailable", false, Retry),
            ("timeout", false, Retry),
            ("something_new", false, Retry),
            ("attach_grant_expired", false, Renew),
            ("attach_grant_expired", true, Renew),
            ("attach_grant_unknown", false, Renew),
            ("attach_grant_unknown", true, Retry),
            ("attach_terminal_mismatch", false, Fatal),
            ("session_not_local", false, Fatal),
            ("attach_grant_wrong_source", false, Fatal),
        ] {
            assert_eq!(
                classify_reattach_error(code, just_renewed),
                want,
                "{code} just_renewed={just_renewed}"
            );
        }
    }

    /// D1, the 2026-10-02 incident: both runners dropped in one backend
    /// event; ours reconnected first and the reattach was refused
    /// `target_not_connected`. The supervisor keeps re-presenting until the
    /// target answers, and the pane says what happened at each step.
    #[tokio::test(start_paused = true)]
    async fn target_not_connected_is_retried_until_the_target_answers() {
        let client = leaked_client();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        client.on_relay_disconnected();
        client.on_relay_connected();
        let mut reqs = client.take_reattach_requests();
        assert_eq!(reqs.len(), 1);
        let sup = tokio::spawn(supervise_reattach(
            client,
            reqs.pop().unwrap(),
            ReattachPolicy::default(),
        ));

        for _ in 0..3 {
            let f = pump.recv().await.unwrap();
            assert!(rid_of(&f).starts_with("reattach:jti-1#"), "{f}");
            assert!(client.handle_inbound("error", &reattach_refusal(&f, "target_not_connected")));
        }
        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-1#"), "{f}");
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-1", b"back", 0)
        ));
        sup.await.unwrap();

        assert!(!pane.is_finished(), "the tab is live again");
        assert!(!pane.is_reattaching(), "the supervisor released its claim");
        assert!(client.pane("jti-1").is_some());
        pane.mark_exit(0);
        let out = read_all(&pane);
        let mut want = RELAY_LOST_MARKER.to_vec();
        want.extend_from_slice(TARGET_NOT_CONNECTED_MARKER);
        want.extend_from_slice(REATTACHED_MARKER);
        want.extend_from_slice(b"back");
        assert_eq!(out, want, "{}", String::from_utf8_lossy(&out));
    }

    /// D2: a reattach past the grant's 15 minutes renews it for the pane's
    /// session, re-keys the routing table, and re-presents the NEW grant;
    /// keystrokes afterwards carry the new jti.
    #[tokio::test(start_paused = true)]
    async fn an_expired_grant_is_renewed_and_the_pane_rekeyed() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[("jti-2", "grant-2.jwt")]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let pane = Arc::new(
            RemotePaneIo::new(
                "jti-1",
                "remote-term",
                "grant.jwt",
                client.sink(),
                80,
                24,
                AttachedRing::default(),
            )
            .with_session_id("session-uuid")
            .with_target_device_id("target-device"),
        );
        client.register_pane(pane.clone());
        client.on_relay_connected();
        let sup = tokio::spawn(supervise_reattach(
            client,
            client.take_reattach_requests().pop().unwrap(),
            ReattachPolicy::default(),
        ));

        let f = pump.recv().await.unwrap();
        assert_eq!(f["grant"], "grant.jwt");
        assert!(client.handle_inbound("error", &reattach_refusal(&f, "attach_grant_expired")));
        // Renewed, then re-presented at once (no backoff after a renewal).
        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-2#"), "{f}");
        assert_eq!(f["grant"], "grant-2.jwt");
        // The target has not learned the new grant yet: the SAME new grant
        // is presented again, not a third one minted.
        assert!(client.handle_inbound("error", &reattach_refusal(&f, "attach_grant_unknown")));
        let f = pump.recv().await.unwrap();
        assert_eq!(f["grant"], "grant-2.jwt");
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-2", b"", 0)
        ));
        sup.await.unwrap();

        assert_eq!(
            renewer.calls.lock().unwrap().as_slice(),
            [(
                "session-uuid".to_string(),
                Some("target-device".to_string())
            )]
        );
        assert!(!pane.is_finished());
        assert_eq!(pane.grant_jti(), "jti-2");
        assert!(client.pane("jti-1").is_none(), "the old jti routes nowhere");
        assert!(client.pane("jti-2").is_some());
        let mut w = pane.writer().unwrap();
        w.write_all(b"ls\r").unwrap();
        assert_eq!(pump.recv().await.unwrap()["grant_jti"], "jti-2");
    }

    /// D1 bound + D3: a target that never returns does not leave the tab on
    /// "retrying" forever — the window closes it, and the pane says so.
    #[tokio::test(start_paused = true)]
    async fn the_reattach_window_closes_the_pane_with_a_notice() {
        let client = leaked_client();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        client.on_relay_connected();
        let policy = ReattachPolicy {
            window: Duration::from_secs(20),
            ..ReattachPolicy::default()
        };
        let sup = tokio::spawn(supervise_reattach(
            client,
            client.take_reattach_requests().pop().unwrap(),
            policy,
        ));
        while !sup.is_finished() {
            tokio::select! {
                f = pump.recv() => {
                    let f = f.unwrap();
                    assert!(client.handle_inbound("error", &reattach_refusal(&f, "target_not_connected")), "{f}");
                }
                _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            }
        }
        sup.await.unwrap();
        assert!(pane.is_finished());
        assert_eq!(
            pane.wait(),
            Ok(crate::terminal::remote_pane_io::ERROR_EXIT_CODE)
        );
        assert!(client.pane("jti-1").is_none());
        let out = read_all(&pane);
        assert!(
            contains(&out, b"remote tab closed (reattach_gave_up)"),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }

    /// A reattach answered for a DIFFERENT remote terminal (the session's
    /// terminal was replaced) is never spliced into this pane.
    #[tokio::test(start_paused = true)]
    async fn a_reattach_bound_to_another_terminal_closes_the_pane_unspliced() {
        let client = leaked_client();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        client.on_relay_connected();
        let sup = tokio::spawn(supervise_reattach(
            client,
            client.take_reattach_requests().pop().unwrap(),
            ReattachPolicy::default(),
        ));
        let f = pump.recv().await.unwrap();
        let mut reply = attached_frame(rid_of(&f), "jti-1", b"OTHER", 0);
        reply["terminal_id"] = json!("a-new-terminal");
        assert!(client.handle_inbound("remote_terminal_attached", &reply));
        sup.await.unwrap();
        assert!(pane.is_finished());
        let out = read_all(&pane);
        assert!(
            !contains(&out, b"OTHER"),
            "{}",
            String::from_utf8_lossy(&out)
        );
        assert!(contains(&out, b"attach_terminal_mismatch"));
    }

    /// Review round 1: while a supervisor owns the pane, a refusal that is
    /// NOT the reattach's reply — a stale input frame refused
    /// `attach_terminal_mismatch`, or a late `attach_grant_expired` arriving
    /// between attempts — neither resolves the reattach waiter nor closes the
    /// pane; the reattach's own reply still settles it.
    #[tokio::test]
    async fn refusals_of_other_frames_during_a_reattach_are_left_to_the_supervisor() {
        let client = RemoteAttachClient::new();
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        client.on_relay_connected();
        for code in ["attach_terminal_mismatch", "attach_grant_expired"] {
            assert!(client.handle_inbound(
                "remote_terminal_error",
                &json!({"type": "remote_terminal_error", "grant_jti": "jti-1", "code": code, "message": "m"})
            ));
            assert!(
                !pane.is_finished(),
                "{code} closed a pane a supervisor owns"
            );
        }
        let rid = client.reattach_waiters.lock().unwrap()["jti-1"].rid.clone();
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(&rid, "jti-1", b"", 0)
        ));
        let req = client.take_reattach_requests().pop().unwrap();
        supervise_reattach(&client, req, ReattachPolicy::default()).await;
        assert!(!pane.is_finished());
        assert!(!pane.is_reattaching());
    }

    /// Review round 2, finding 1: an outage of OUR OWN relay does not spend
    /// the reattach window. A supervisor whose relay is down for far longer
    /// than the window keeps the tab, and presents as soon as the relay
    /// returns.
    #[tokio::test(start_paused = true)]
    async fn our_own_relay_outage_does_not_spend_the_reattach_window() {
        let client = leaked_client();
        let pane = new_pane(client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        // The target dropped while our relay was up: a supervisor is queued…
        assert!(client.handle_inbound(
            "remote_terminal_error",
            &json!({"type": "remote_terminal_error", "grant_jti": "jti-1",
                    "code": "target_not_connected", "message": "m"})
        ));
        let policy = ReattachPolicy {
            window: Duration::from_secs(20),
            ..ReattachPolicy::default()
        };
        // …and our own relay is down (nobody holds the pump) for 10 minutes.
        let sup = tokio::spawn(supervise_reattach(
            client,
            client.take_reattach_requests().pop().unwrap(),
            policy,
        ));
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(
            !pane.is_finished(),
            "our outage closed a tab whose target is fine"
        );
        assert!(!sup.is_finished());

        // The relay returns: the supervisor presents on the new connection.
        let mut pump = client.lock_outbound().await;
        client.on_relay_connected();
        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-1#"), "{f}");
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-1", b"", 0)
        ));
        sup.await.unwrap();
        assert!(!pane.is_finished());
        assert!(!pane.is_reattaching());
    }

    /// Review round 2, finding 2: a reconnect that lands while an attempt is
    /// in flight (or right after its reply) is presented on again — the
    /// attempt went out on the old connection, and leaving it would keep the
    /// tab on the relay-lost notice.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_during_an_attempt_presents_again() {
        let client = leaked_client();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        client.on_relay_connected();
        let sup = tokio::spawn(supervise_reattach(
            client,
            client.take_reattach_requests().pop().unwrap(),
            ReattachPolicy::default(),
        ));
        let f1 = pump.recv().await.unwrap();
        // Let the supervisor reach its wait on the reply.
        tokio::time::sleep(Duration::from_millis(1)).await;
        // The reply and a second reconnect both land before the supervisor
        // runs again.
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f1), "jti-1", b"", 0)
        ));
        client.on_relay_connected();
        assert!(
            client.take_reattach_requests().is_empty(),
            "the owned pane is not given a second supervisor"
        );
        let f2 = pump.recv().await.unwrap();
        assert_ne!(
            rid_of(&f1),
            rid_of(&f2),
            "presented again on the new connection"
        );
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f2), "jti-1", b"", 0)
        ));
        sup.await.unwrap();
        assert!(!pane.is_finished());
        assert!(!pane.is_reattaching());
    }

    /// Review round 2, finding 3: a late reply to an EARLIER attempt does not
    /// settle the attempt in flight; only the current attempt's reply does.
    #[tokio::test]
    async fn a_late_reply_to_an_earlier_attempt_settles_nothing() {
        let client = RemoteAttachClient::new();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        assert!(pane.try_begin_reattach());
        let first = client.send_reattach(&pane).unwrap();
        let f1 = pump.recv().await.unwrap();
        // The first attempt timed out; a second goes out.
        client.take_reattach_waiter("jti-1");
        drop(first);
        let mut second = client.send_reattach(&pane).unwrap();
        let f2 = pump.recv().await.unwrap();
        assert_ne!(rid_of(&f1), rid_of(&f2));
        // The first attempt's late refusal arrives: nothing is settled and the
        // pane, owned by a supervisor, stays open.
        assert!(client.handle_inbound("error", &reattach_refusal(&f1, "attach_grant_expired")));
        assert!(
            second.try_recv().is_err(),
            "a stale reply settled the current attempt"
        );
        assert!(!pane.is_finished());
        // The current attempt's own reply settles it.
        assert!(client.handle_inbound("error", &reattach_refusal(&f2, "target_not_connected")));
        assert_eq!(
            second.try_recv().unwrap().unwrap_err().code,
            "target_not_connected"
        );
    }

    /// Review round 2, finding 5: a tab closed before the reattach goes out
    /// sends no reattach — it would re-bind the target terminal to a tab that
    /// no longer exists.
    #[tokio::test]
    async fn a_closed_pane_sends_no_reattach() {
        let client = RemoteAttachClient::new();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        pane.mark_exit(0);
        assert_eq!(client.send_reattach(&pane).unwrap_err().code, "pane_closed");
        assert!(pump.try_recv().is_err());
    }

    /// The 2026-10-01 arm: the TARGET's socket dropped while ours stayed up,
    /// so no reconnect of ours will ever reattach. A `target_not_connected`
    /// for a live pane queues a supervisor (once) and tells the pane.
    #[test]
    fn a_target_drop_with_our_relay_up_queues_one_supervisor() {
        let client = RemoteAttachClient::new();
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        let frame = json!({
            "type": "remote_terminal_error",
            "grant_jti": "jti-1",
            "code": "target_not_connected",
            "message": "target device's relay socket disconnected",
        });
        assert!(client.handle_inbound("remote_terminal_error", &frame));
        assert!(client.handle_inbound("remote_terminal_error", &frame));
        let reqs = client.take_reattach_requests();
        assert_eq!(
            reqs.len(),
            1,
            "a second refusal does not start a second supervisor"
        );
        assert!(reqs[0].announced_target_down);
        assert!(reqs[0].first.is_none());
        assert!(!pane.is_finished());
        pane.mark_exit(0);
        assert_eq!(read_all(&pane), TARGET_NOT_CONNECTED_MARKER);
    }

    fn new_pane(client: &RemoteAttachClient, jti: &str, seed: AttachedRing) -> Arc<RemotePaneIo> {
        Arc::new(RemotePaneIo::new(
            jti,
            "remote-term",
            "grant.jwt",
            client.sink(),
            80,
            24,
            seed,
        ))
    }

    fn read_all(pane: &Arc<RemotePaneIo>) -> Vec<u8> {
        let mut r = pane.reader().unwrap();
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        out
    }

    /// Finding 2 — output that arrives between the `remote_terminal_attached`
    /// reply and `register_pane` is buffered, delivered after the seed ring,
    /// and counted in `remote_offset` so the next reattach splice is right.
    #[tokio::test]
    async fn output_delivered_before_register_pane_is_readable_after_it() {
        let client = RemoteAttachClient::new();
        // A relay connection holds the pump, as it does in production.
        let mut pump = client.lock_outbound().await;
        let fut = client.attach("grant.jwt", 80, 24, Duration::from_secs(5));
        tokio::pin!(fut);
        assert!(futures_util::poll!(fut.as_mut()).is_pending());
        let frame = pump.try_recv().unwrap();
        let rid = frame["request_id"].as_str().unwrap().to_string();

        // Before the reply: no slot, the frame is dropped as before (it is
        // in the ring the reply carries).
        assert!(client.handle_inbound(
            "remote_terminal_output",
            &json!({"grant_jti": "jti-7", "data": STANDARD.encode(b"IGNORED")})
        ));
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(&rid, "jti-7", b"seed", 100)
        ));
        let reply = fut.await.expect("attached");

        // Between the reply and registration: buffered, not dropped.
        for chunk in [&b"abc"[..], &b"def"[..]] {
            assert!(client.handle_inbound(
                "remote_terminal_output",
                &json!({"grant_jti": "jti-7", "data": STANDARD.encode(chunk)})
            ));
        }
        let pane = new_pane(&client, "jti-7", reply.ring);
        assert_eq!(pane.remote_offset(), 104, "seed only, before registration");
        client.register_pane(pane.clone());
        assert_eq!(
            pane.remote_offset(),
            110,
            "buffered bytes advance the splice point"
        );
        assert!(
            client.pending_output.lock().unwrap().is_empty(),
            "the slot is consumed"
        );

        // A later frame routes straight to the pane.
        assert!(client.handle_inbound(
            "remote_terminal_output",
            &json!({"grant_jti": "jti-7", "data": STANDARD.encode(b"g")})
        ));
        pane.mark_exit(0);
        let pane2 = pane.clone();
        let bytes = tokio::task::spawn_blocking(move || read_all(&pane2))
            .await
            .unwrap();
        assert_eq!(bytes, b"seedabcdefg");
    }

    /// The pre-registration buffer is bounded: past the cap the oldest chunk
    /// goes, and a slot whose tab never opens is discarded.
    #[test]
    fn pending_output_is_capped_and_discardable() {
        let client = RemoteAttachClient::new();
        client.open_pending_output("jti-1");
        let big = vec![b'x'; PENDING_OUTPUT_CAP_BYTES / 2 + 1];
        assert!(client.buffer_pending_output("jti-1", b"first".to_vec()));
        assert!(client.buffer_pending_output("jti-1", big.clone()));
        assert!(client.buffer_pending_output("jti-1", big.clone()));
        let (chunks, settled) = client.take_pending_output("jti-1");
        assert!(settled.is_none());
        assert_eq!(chunks.len(), 1, "over cap: the two oldest were dropped");
        assert_eq!(chunks[0].len(), big.len());
        // No slot: not buffered.
        assert!(!client.buffer_pending_output("jti-1", b"late".to_vec()));
        client.open_pending_output("jti-2");
        client.discard_pending_output("jti-2");
        assert!(!client.buffer_pending_output("jti-2", b"late".to_vec()));
    }

    /// A settlement that lands inside the registration window must survive to
    /// the pane, or the tab never settles: `mark_exit` never runs, `PaneIo::wait`
    /// never returns, the output channel is never closed, and the UI holds a
    /// live tab against a dead remote that it will not even offer to reattach.
    #[test]
    fn an_exit_before_registration_is_buffered_and_applied() {
        let client = RemoteAttachClient::new();
        client.open_pending_output("jti-1");
        assert!(client.buffer_pending_output("jti-1", b"bye\n".to_vec()));
        assert!(client.buffer_pending_settlement("jti-1", PendingSettlement::Exit { code: 3 }));

        let (chunks, settled) = client.take_pending_output("jti-1");
        assert_eq!(
            chunks,
            vec![b"bye\n".to_vec()],
            "output still delivered first"
        );
        match settled {
            Some(PendingSettlement::Exit { code }) => assert_eq!(code, 3),
            other => panic!("expected a buffered exit, got {other:?}"),
        }
    }

    /// A fatal error in the same window settles the pane too, and it wins over
    /// a later exit for the same grant: it is the more specific of the two.
    #[test]
    fn a_fatal_error_before_registration_wins_over_a_later_exit() {
        let client = RemoteAttachClient::new();
        client.open_pending_output("jti-1");
        assert!(client.buffer_pending_settlement(
            "jti-1",
            PendingSettlement::Error {
                code: "attach_grant_expired".to_string(),
                message: "grant expired".to_string(),
            },
        ));
        assert!(client.buffer_pending_settlement("jti-1", PendingSettlement::Exit { code: 0 }));
        match client.take_pending_output("jti-1").1 {
            Some(PendingSettlement::Error { code, .. }) => assert_eq!(code, "attach_grant_expired"),
            other => panic!("first settlement should win, got {other:?}"),
        }
    }

    /// With no open slot there is nothing mid-registration, so the frame is
    /// genuinely stray and the caller must be told rather than silently
    /// buffering into nowhere.
    #[test]
    fn a_settlement_with_no_open_slot_is_refused() {
        let client = RemoteAttachClient::new();
        assert!(!client.buffer_pending_settlement("nobody", PendingSettlement::Exit { code: 0 }));
    }

    /// L1, end to end through `register_pane`: a settlement recorded while the
    /// pane was mid-registration must actually reach the pane, and the pane
    /// must then be finished. The three tests above pin the buffer; this pins
    /// the delivery, which is the half the tab's liveness depends on.
    #[test]
    fn register_pane_applies_a_settlement_that_arrived_before_it() {
        use crate::terminal::remote_pane_io::{AttachedRing, RemoteFrameSink};

        #[derive(Default)]
        struct NullSink;
        impl RemoteFrameSink for NullSink {
            fn send_frame(&self, _f: serde_json::Value) -> Result<(), String> {
                Ok(())
            }
        }

        let client = RemoteAttachClient::new();
        let sink: Arc<dyn RemoteFrameSink> = Arc::new(NullSink);
        let pane = Arc::new(RemotePaneIo::new(
            "jti-1",
            "term-9",
            "grant.jwt",
            sink,
            80,
            24,
            AttachedRing::default(),
        ));

        // The relay thread opened the slot, then the exit landed — both before
        // the command thread got as far as registering the pane.
        client.open_pending_output("jti-1");
        assert!(client.buffer_pending_output("jti-1", b"last words\n".to_vec()));
        assert!(client.buffer_pending_settlement("jti-1", PendingSettlement::Exit { code: 7 }));
        assert!(!pane.is_finished(), "not settled before registration");

        client.register_pane(pane.clone());

        assert!(
            pane.is_finished(),
            "the buffered exit never reached the pane — `wait` would block \
             forever and the tab would stay alive against a dead remote"
        );
        // The output buffered before the settlement still got there first.
        let out = read_pane_to_end(&pane);
        assert!(
            out.windows(10).any(|w| w == b"last words"),
            "buffered output must be delivered before the settlement closes the channel"
        );
    }

    /// Drain a settled pane's reader to EOF.
    fn read_pane_to_end(pane: &Arc<RemotePaneIo>) -> Vec<u8> {
        use std::io::Read;
        let mut r = pane.reader().expect("reader");
        let mut out = Vec::new();
        let _ = r.read_to_end(&mut out);
        out
    }

    /// R1: a reattach must ship from where the source actually stopped, not a
    /// blind tail. `slice_ring` from `have` is what makes `splice_replay`'s
    /// loss test truthful — with the bounded tail a reconnect after more than
    /// the tail had been produced looked exactly like a rolled ring.
    #[test]
    fn reattach_ships_from_have_offset_so_no_false_loss_is_reported() {
        // Ring holds [100, 110); the source already has through 105.
        let data = b"0123456789";
        let (bytes, start) = slice_ring(data, 100, Some(105), None);
        assert_eq!(start, 105, "start must be what the source has, not a tail");
        assert_eq!(bytes, b"56789");
        // `splice_replay`'s loss test is `have < start`. Equal means no marker.
        assert_eq!(
            start, 105,
            "have == start, so splice_replay reports no loss"
        );
        // The bounded tail an unfixed target would have shipped for the SAME
        // reconnect: it starts at 106, above the source's 105, so splice_replay
        // would report a byte lost that the ring plainly still holds.
        let (_, tail_start) = attach_tail(data, 100, 4);
        assert!(
            tail_start > 105,
            "the tail arm is exactly the false-loss shape this fix removes"
        );

        // A genuinely rolled ring still reports the TRUE loss, not a padded one.
        let (bytes, start) = slice_ring(data, 100, Some(80), None);
        assert_eq!(start, 100, "clamped up to the ring, so loss = 100 - 80");
        assert_eq!(bytes, &data[..]);

        // A fresh attach (no have_offset) keeps the bounded tail.
        let (tail, tstart) = attach_tail(data, 100, 4);
        assert_eq!(tail, b"6789");
        assert_eq!(tstart, 106);
    }

    /// Finding 3 — frames queued while no connection was up are stale (the
    /// backend tore the attachment down); a new connection discards them so
    /// the first frame out is the `remote_terminal_attach` reattach.
    #[tokio::test]
    async fn reconnect_discards_the_stale_backlog_before_reattaching() {
        let client = RemoteAttachClient::new();
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        // Queued while disconnected: input, resize, flow.
        for t in [
            "remote_terminal_input",
            "remote_terminal_resize",
            "remote_terminal_flow",
        ] {
            client
                .send(json!({"type": t, "grant_jti": "jti-1"}))
                .unwrap();
        }
        // The pump for the new connection: take the guard, drop the backlog,
        // hold the guard while the `connected` ack queues the reattaches.
        let mut rx = client.lock_outbound().await;
        assert_eq!(RemoteAttachClient::discard_backlog(&mut rx), 3);
        client.on_relay_connected();
        let first = rx.try_recv().expect("the reattach frame");
        assert_eq!(first["type"], "remote_terminal_attach");
        assert!(first["request_id"]
            .as_str()
            .unwrap()
            .starts_with("reattach:jti-1#"));
        assert!(rx.try_recv().is_err(), "nothing stale follows");
        // Frames queued on the live connection flow as normal.
        client
            .send(json!({"type": "remote_terminal_input", "grant_jti": "jti-1"}))
            .unwrap();
        assert_eq!(rx.try_recv().unwrap()["type"], "remote_terminal_input");
    }

    /// Finding 4 — a `remote_terminal_error` for a live pane closes it only
    /// for a code that means the attachment is gone; `attach_terminal_mismatch`
    /// (a re-bind window) or an unknown code is logged and the pane kept.
    #[test]
    fn non_fatal_remote_errors_keep_the_pane() {
        let client = RemoteAttachClient::new();
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        for (msg_type, rid, code) in [
            (
                "remote_terminal_error",
                Value::Null,
                "attach_terminal_mismatch",
            ),
            (
                "remote_terminal_error",
                Value::Null,
                "some_code_this_build_does_not_know",
            ),
            (
                "remote_terminal_error",
                json!("reattach:jti-1"),
                "attach_terminal_mismatch",
            ),
            ("error", json!("reattach:jti-1"), "attach_terminal_mismatch"),
        ] {
            let mut frame =
                json!({"type": msg_type, "grant_jti": "jti-1", "code": code, "message": "m"});
            if !rid.is_null() {
                frame["request_id"] = rid;
            }
            if msg_type == "error" {
                frame.as_object_mut().unwrap().remove("grant_jti");
            }
            assert!(
                client.handle_inbound(msg_type, &frame),
                "{msg_type}/{code} consumed"
            );
            assert!(
                client.pane("jti-1").is_some(),
                "{msg_type}/{code}: pane still registered"
            );
            assert!(!pane.is_finished(), "{msg_type}/{code}: pane still live");
        }
        assert!(is_fatal_remote_error("attach_grant_unknown"));
        assert!(is_fatal_remote_error("listener_lost"));
        assert!(!is_fatal_remote_error("attach_terminal_mismatch"));
        // A fatal code still closes it.
        assert!(client.handle_inbound(
            "remote_terminal_error",
            &json!({"grant_jti": "jti-1", "code": "attach_grant_consumed", "message": "gone"})
        ));
        assert!(pane.is_finished());
        assert!(client.pane("jti-1").is_none());
    }

    // ---- renewal ahead of expiry (plan 2026-10-03) --------------------------

    /// A wall clock driven by tokio's (paused) clock — deterministic against
    /// the grant expiries a test writes — plus a jump, which is what a
    /// suspend looks like to it.
    struct TestClock {
        base: DateTime<Utc>,
        start: tokio::time::Instant,
        jump_secs: std::sync::atomic::AtomicI64,
    }

    impl TestClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                base: DateTime::parse_from_rfc3339("2026-10-03T10:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
                start: tokio::time::Instant::now(),
                jump_secs: std::sync::atomic::AtomicI64::new(0),
            })
        }

        fn now(&self) -> DateTime<Utc> {
            self.base
                + chrono::Duration::from_std(self.start.elapsed()).unwrap()
                + chrono::Duration::seconds(self.jump_secs.load(Ordering::Acquire))
        }

        /// `secs` after the clock's start.
        fn at(&self, secs: i64) -> DateTime<Utc> {
            self.base + chrono::Duration::seconds(secs)
        }

        fn jump(&self, secs: i64) {
            self.jump_secs.fetch_add(secs, Ordering::AcqRel);
        }

        fn wall(self: &Arc<Self>) -> WallClock {
            let c = self.clone();
            Arc::new(move || c.now())
        }
    }

    /// A pane that can renew (it knows its session and device) whose grant
    /// expires at `expires_at`.
    fn expiring_pane(
        client: &RemoteAttachClient,
        jti: &str,
        expires_at: DateTime<Utc>,
    ) -> Arc<RemotePaneIo> {
        Arc::new(
            RemotePaneIo::new(
                jti,
                "remote-term",
                "grant.jwt",
                client.sink(),
                80,
                24,
                AttachedRing::default(),
            )
            .with_session_id("session-uuid")
            .with_target_device_id("target-device")
            .with_grant_expires_at(Some(expires_at)),
        )
    }

    /// Wait (on the paused clock) for the supervisor the handoff started to
    /// release its claim.
    async fn until_released(pane: &RemotePaneIo) {
        while pane.is_reattaching() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn assert_near(at: Duration, want: Duration) {
        let slack = Duration::from_millis(100);
        assert!(
            at + slack >= want && at <= want + slack,
            "at {at:?}, want {want:?}"
        );
    }

    /// D1: a grant expiring in 10 minutes is minted again at 7, the target is
    /// given the learn window, and then the OLD grant is detached before the
    /// NEW one is presented with `have_offset`. Keystrokes afterwards carry the
    /// new jti, and nothing is written into the pane.
    #[tokio::test(start_paused = true)]
    async fn a_live_panes_grant_is_renewed_before_it_expires() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[("jti-2", "grant-2.jwt")]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        pane.push_output(b"0123456789");
        schedule_grant_renewal_with(client, &pane, clock.wall());

        let detach = pump.recv().await.unwrap();
        assert_near(
            clock.start.elapsed(),
            Duration::from_secs(600) - RENEW_LEAD + GRANT_LEARN_WINDOW,
        );
        assert_eq!(renewer.calls.lock().unwrap().len(), 1);
        assert_eq!(detach["type"], "remote_terminal_detach");
        assert_eq!(detach["grant_jti"], "jti-1");
        assert_eq!(detach["terminal_id"], "remote-term");
        let attach = pump.recv().await.unwrap();
        assert_eq!(attach["type"], "remote_terminal_attach");
        assert!(rid_of(&attach).starts_with("reattach:jti-2#"), "{attach}");
        assert_eq!(attach["grant"], "grant-2.jwt");
        assert_eq!(attach["have_offset"], 10);
        assert!(
            pane.is_reattaching(),
            "the handoff's claim passed to the supervisor"
        );
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&attach), "jti-2", b"", 10)
        ));
        until_released(&pane).await;

        assert!(!pane.is_finished());
        assert!(client.pane("jti-1").is_none(), "the old jti routes nowhere");
        assert!(client.pane("jti-2").is_some());
        let mut w = pane.writer().unwrap();
        w.write_all(b"ls\r").unwrap();
        let input = pump.recv().await.unwrap();
        assert_eq!(input["type"], "remote_terminal_input");
        assert_eq!(input["grant_jti"], "jti-2");
        pane.mark_exit(0);
        assert_eq!(read_all(&pane), b"0123456789", "maintenance writes nothing");
    }

    /// V2 + V3: after a scheduled renewal the target's first
    /// `attach_grant_unknown` is the target still learning the new grant —
    /// retried with the SAME grant, not renewed again — and the tab's own
    /// close detaches the NEW jti (the old-jti release did not latch it).
    #[tokio::test(start_paused = true)]
    async fn after_a_scheduled_renewal_unknown_is_retried_and_close_detaches_the_new_grant() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[("jti-2", "grant-2.jwt")]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        assert_eq!(pump.recv().await.unwrap()["grant_jti"], "jti-1");
        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-2#"), "{f}");
        assert!(client.handle_inbound("error", &reattach_refusal(&f, "attach_grant_unknown")));
        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-2#"), "{f}");
        assert_eq!(f["grant"], "grant-2.jwt");
        assert_eq!(
            renewer.calls.lock().unwrap().len(),
            1,
            "retried, not renewed again"
        );
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-2", b"", 0)
        ));
        until_released(&pane).await;

        pane.kill(Duration::from_millis(10)).unwrap();
        let close = pump.recv().await.unwrap();
        assert_eq!(close["type"], "remote_terminal_detach");
        assert_eq!(close["grant_jti"], "jti-2");
        assert_eq!(
            pane.detach_outcome(),
            crate::terminal::remote_pane_io::DetachOutcome::Queued
        );
    }

    /// Step 2.1's order: a mint refused at renewal time sends nothing (no
    /// detach), leaves the pane live and unclaimed, and is retried 60 s later.
    #[tokio::test(start_paused = true)]
    async fn a_refused_renewal_leaves_the_pane_live_and_retries() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        tokio::time::sleep(Duration::from_secs(421)).await;
        assert_eq!(renewer.calls.lock().unwrap().len(), 1);
        assert!(pump.try_recv().is_err(), "a refused mint sends nothing");
        assert!(!pane.is_finished());
        assert!(
            !pane.is_reattaching(),
            "the claim is released while it waits"
        );
        assert_eq!(pane.grant_jti(), "jti-1");

        renewer.next.lock().unwrap().push(RenewedGrant {
            grant_jti: "jti-2".to_string(),
            grant: "grant-2.jwt".to_string(),
            expires_at: None,
        });
        let detach = pump.recv().await.unwrap();
        // Retried at 8 min, then the learn window.
        assert_near(
            clock.start.elapsed(),
            Duration::from_secs(480) + GRANT_LEARN_WINDOW,
        );
        assert_eq!(renewer.calls.lock().unwrap().len(), 2);
        assert_eq!(detach["type"], "remote_terminal_detach");
        assert_eq!(detach["grant_jti"], "jti-1");
        let attach = pump.recv().await.unwrap();
        assert!(rid_of(&attach).starts_with("reattach:jti-2#"), "{attach}");
        pane.mark_exit(0);
        assert!(read_all(&pane).is_empty(), "nothing written into the pane");
    }

    /// A mint refused all the way to expiry stops minting there (a bounded
    /// number of attempts, never a spin) and hands the pane to a reattach
    /// supervisor (review round 2, M2): an expiry refusal that arrived while
    /// the mint held the claim was consumed, so nothing else would recover
    /// it. The supervisor presents the old grant, is refused expired, and
    /// renews on its own path.
    #[tokio::test(start_paused = true)]
    async fn a_mint_refused_until_expiry_hands_the_pane_to_a_supervisor() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        tokio::time::sleep(Duration::from_secs(601)).await;
        let attempts = renewer.calls.lock().unwrap().len();
        // 420, 480, 540, 570, 585, then halving to the 1 s floor.
        assert!((5..=12).contains(&attempts), "{attempts} attempts");
        let f = pump.try_recv().expect("a supervisor presented the grant");
        assert!(rid_of(&f).starts_with("reattach:jti-1#"), "{f}");
        assert!(pane.is_reattaching());

        renewer.next.lock().unwrap().push(RenewedGrant {
            grant_jti: "jti-2".to_string(),
            grant: "grant-2.jwt".to_string(),
            expires_at: None,
        });
        assert!(client.handle_inbound("error", &reattach_refusal(&f, "attach_grant_expired")));
        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-2#"), "{f}");
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-2", b"", 0)
        ));
        until_released(&pane).await;
        assert!(!pane.is_finished());

        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(
            renewer.calls.lock().unwrap().len(),
            attempts + 1,
            "the supervisor's one renewal, and no scheduled mint after expiry"
        );
        assert!(pump.try_recv().is_err());
    }

    /// A [`FixedRenewer`] whose mints wait for a permit, so a test can land a
    /// relay reconnect while a mint is in flight.
    struct GatedRenewer {
        gate: tokio::sync::Semaphore,
        inner: Arc<FixedRenewer>,
    }

    impl GrantRenewer for GatedRenewer {
        fn renew<'a>(
            &'a self,
            session_id: &'a str,
            target_device_id: Option<&'a str>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<RenewedGrant, String>> + Send + 'a>,
        > {
            Box::pin(async move {
                self.gate.acquire().await.unwrap().forget();
                self.inner.renew(session_id, target_device_id).await
            })
        }
    }

    /// Review round 2, T1: a mint refused ACROSS a relay reconnect (which
    /// skipped the claimed pane) hands the OLD grant to a supervisor, so the
    /// pane is attached again; its claim is released once the target answers,
    /// and the next scheduled mint succeeds and hands over normally.
    #[tokio::test(start_paused = true)]
    async fn a_mint_refused_across_a_reconnect_reattaches_the_old_grant() {
        let client = leaked_client();
        let inner = FixedRenewer::new(&[]);
        let renewer = Arc::new(GatedRenewer {
            gate: tokio::sync::Semaphore::new(0),
            inner: inner.clone(),
        });
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        tokio::time::sleep(Duration::from_secs(421)).await;
        assert!(pane.is_reattaching(), "the mint holds the claim");
        client.on_relay_disconnected();
        client.on_relay_connected();
        assert!(client.take_reattach_requests().is_empty());
        renewer.gate.add_permits(1);

        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-1#"), "{f}");
        assert_eq!(f["grant"], "grant.jwt");
        assert_eq!(inner.calls.lock().unwrap().len(), 1);
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-1", b"", 0)
        ));
        until_released(&pane).await;
        assert_eq!(pane.grant_jti(), "jti-1");

        inner.next.lock().unwrap().push(RenewedGrant {
            grant_jti: "jti-2".to_string(),
            grant: "grant-2.jwt".to_string(),
            expires_at: None,
        });
        renewer.gate.add_permits(1);
        let detach = pump.recv().await.unwrap();
        assert_eq!(detach["type"], "remote_terminal_detach");
        assert_eq!(detach["grant_jti"], "jti-1");
        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-2#"), "{f}");
        assert_eq!(inner.calls.lock().unwrap().len(), 2);
    }

    /// A tab closed while the handoff waits for the target to learn the new
    /// grant: the claim is released and nothing is swapped or sent.
    #[tokio::test(start_paused = true)]
    async fn a_pane_closed_during_the_learn_wait_releases_its_claim() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[("jti-2", "grant-2.jwt")]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        tokio::time::sleep(Duration::from_secs(430)).await;
        assert_eq!(renewer.calls.lock().unwrap().len(), 1);
        assert!(pane.is_reattaching(), "mid-handoff");
        pane.mark_exit(0);
        tokio::time::sleep(GRANT_LEARN_WINDOW).await;
        assert!(!pane.is_reattaching(), "the claim was released");
        assert_eq!(pane.grant_jti(), "jti-1", "nothing was swapped");
        assert!(pump.try_recv().is_err(), "nothing was sent");
    }

    /// A relay reconnect during the handoff skipped the claimed pane, so the
    /// handoff must present at once rather than sit out the learn window —
    /// and must NOT detach the old grant, whose binding died with the old
    /// socket.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_during_the_handoff_presents_at_once_without_a_detach() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[("jti-2", "grant-2.jwt")]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        tokio::time::sleep(Duration::from_secs(430)).await;
        assert!(pane.is_reattaching(), "mid-handoff");
        client.on_relay_disconnected();
        client.on_relay_connected();
        assert!(
            client.take_reattach_requests().is_empty(),
            "the reconnect skipped the claimed pane"
        );
        let f = pump.recv().await.unwrap();
        assert_near(clock.start.elapsed(), Duration::from_secs(430));
        assert_eq!(f["type"], "remote_terminal_attach", "no detach first: {f}");
        assert!(rid_of(&f).starts_with("reattach:jti-2#"), "{f}");
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-2", b"", 0)
        ));
        until_released(&pane).await;
        assert!(!pane.is_finished());
        assert!(pump.try_recv().is_err(), "no old-jti detach afterwards");
    }

    /// The deadline is re-read from the wall clock after every wake: a
    /// machine that slept through the renewal time (the wall clock jumped)
    /// renews within one recheck of waking, not when tokio's clock says.
    #[tokio::test(start_paused = true)]
    async fn a_suspend_through_the_renewal_time_renews_on_wake() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[("jti-2", "grant-2.jwt")]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        tokio::time::sleep(Duration::from_secs(61)).await;
        clock.jump(360);
        let detach = pump.recv().await.unwrap();
        // Woken at 120 s (wall 480 s, inside the lead), learn wait 80 s.
        assert_near(
            clock.start.elapsed(),
            Duration::from_secs(120) + GRANT_LEARN_WINDOW,
        );
        assert_eq!(detach["grant_jti"], "jti-1");
    }

    /// A grant that arrives already inside the renewal lead (a clock running
    /// ahead of coord's) gets no scheduled renewal — no back-to-back mints.
    #[tokio::test(start_paused = true)]
    async fn a_grant_already_inside_the_lead_is_left_to_the_reactive_path() {
        let client = leaked_client();
        let renewer = FixedRenewer::new(&[("jti-2", "grant-2.jwt")]);
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(120));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(renewer.calls.lock().unwrap().is_empty());
        assert!(pump.try_recv().is_err());
        assert_eq!(pane.grant_jti(), "jti-1");
    }

    /// The schedule follows every grant the pane takes: the renewed grant's
    /// own expiry is renewed ahead of time too.
    #[tokio::test(start_paused = true)]
    async fn every_renewed_grant_is_renewed_again_before_it_expires() {
        let client = leaked_client();
        let clock = TestClock::new();
        let renewer = FixedRenewer::new(&[("jti-2", "grant-2.jwt"), ("jti-3", "grant-3.jwt")]);
        for g in renewer.next.lock().unwrap().iter_mut() {
            if g.grant_jti == "jti-2" {
                g.expires_at = Some(clock.at(1400));
            }
        }
        client.set_grant_renewer(renewer.clone());
        let mut pump = client.lock_outbound().await;
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        schedule_grant_renewal_with(client, &pane, clock.wall());

        assert_eq!(pump.recv().await.unwrap()["grant_jti"], "jti-1");
        let f = pump.recv().await.unwrap();
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-2", b"", 0)
        ));
        until_released(&pane).await;

        let detach = pump.recv().await.unwrap();
        assert_eq!(detach["type"], "remote_terminal_detach");
        assert_eq!(detach["grant_jti"], "jti-2");
        assert_near(
            clock.start.elapsed(),
            Duration::from_secs(1400) - RENEW_LEAD + GRANT_LEARN_WINDOW,
        );
        let f = pump.recv().await.unwrap();
        assert!(rid_of(&f).starts_with("reattach:jti-3#"), "{f}");
        assert_eq!(renewer.calls.lock().unwrap().len(), 2);
    }

    /// Review item 6: the target keys its flow gate by grant and drops it on
    /// detach, so a pane paused when it reattaches re-asserts the pause under
    /// the (new) jti once the reattach lands; an unpaused one sends nothing.
    #[tokio::test]
    async fn a_paused_pane_reasserts_its_pause_after_a_reattach() {
        let client = RemoteAttachClient::new();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        pane.set_paused(true).unwrap();
        assert_eq!(pump.try_recv().unwrap()["paused"], true);
        client.swap_grant(
            &pane,
            &RenewedGrant {
                grant_jti: "jti-2".to_string(),
                grant: "grant-2.jwt".to_string(),
                expires_at: None,
            },
        );
        let rx = client.send_reattach(&pane).unwrap();
        let f = pump.try_recv().unwrap();
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-2", b"", 0)
        ));
        assert!(rx.await.unwrap().is_ok());
        let flow = pump.try_recv().expect("the pause is re-sent");
        assert_eq!(flow["type"], "remote_terminal_flow");
        assert_eq!(flow["grant_jti"], "jti-2");
        assert_eq!(flow["paused"], true);

        pane.set_paused(false).unwrap();
        pump.try_recv().unwrap();
        let rx = client.send_reattach(&pane).unwrap();
        let f = pump.try_recv().unwrap();
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-2", b"", 0)
        ));
        assert!(rx.await.unwrap().is_ok());
        assert!(pump.try_recv().is_err(), "an unpaused pane sends no flow");
    }

    /// Review item 4: a reattach cannot be queued behind the tab's detach.
    #[tokio::test]
    async fn no_reattach_is_queued_after_the_detach() {
        let client = RemoteAttachClient::new();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        pane.release(Duration::from_millis(10)).unwrap();
        assert!(!pane.is_finished(), "release alone settles no exit");
        assert_eq!(client.send_reattach(&pane).unwrap_err().code, "pane_closed");
        assert_eq!(pump.try_recv().unwrap()["type"], "remote_terminal_detach");
        assert!(pump.try_recv().is_err());
    }

    /// Review item 5: a finished pane sends no history request.
    #[tokio::test]
    async fn a_finished_pane_requests_no_history() {
        let client = RemoteAttachClient::new();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        pane.mark_exit(0);
        let err = client
            .request_history(&pane, 0, 10, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err.code, "pane_closed");
        assert!(pump.try_recv().is_err());
    }

    /// Review item 1: the relay's PER-FRAME expiry refusal is a bare `error`
    /// with a `grant_jti` and no request id. It reaches the reactive backstop
    /// (one supervisor for a live pane with a session), later ones are
    /// consumed while that supervisor owns the pane, and for a pane with no
    /// session it closes the tab with the notice.
    #[test]
    fn the_relays_bare_expiry_refusal_reaches_the_backstop() {
        let client = RemoteAttachClient::new();
        client.set_grant_renewer(FixedRenewer::new(&[]));
        let bare = |jti: &str| {
            json!({
                "type": "error",
                "code": "attach_grant_expired",
                "grant_jti": jti,
                "message": "the attach grant has expired",
            })
        };
        let pane = expiring_pane(
            &client,
            "jti-1",
            Utc::now() + chrono::Duration::seconds(600),
        );
        client.register_pane(pane.clone());
        for _ in 0..3 {
            assert!(client.handle_inbound("error", &bare("jti-1")));
        }
        assert!(client.handle_inbound(
            "error",
            &json!({"type": "error", "code": ATTACH_NOT_REGISTERED, "grant_jti": "jti-1"})
        ));
        assert_eq!(client.take_reattach_requests().len(), 1, "one supervisor");
        assert!(!pane.is_finished());

        let sessionless = new_pane(&client, "jti-b", AttachedRing::default());
        client.register_pane(sessionless.clone());
        assert!(client.handle_inbound("error", &bare("jti-b")));
        assert!(
            !sessionless.is_finished(),
            "a bare refusal never closes a pane that cannot be renewed"
        );
        assert!(client.take_reattach_requests().is_empty());
        assert!(
            client.handle_inbound("error", &bare("jti-gone")),
            "a grant no pane routes is consumed"
        );
    }

    /// Phase 1.4, the reactive backstop: the relay's eviction of an expired
    /// grant (`attach_grant_expired` as a `remote_terminal_error`) — or an
    /// `attach_grant_unknown` — for a LIVE pane with a session queues exactly
    /// one renewing supervisor instead of closing the tab. A pane with no
    /// session still closes, and says why.
    #[test]
    fn an_expiry_refusal_for_a_live_pane_renews_through_one_supervisor() {
        let client = RemoteAttachClient::new();
        client.set_grant_renewer(FixedRenewer::new(&[]));
        let refusal = |jti: &str, code: &str| {
            json!({
                "type": "remote_terminal_error",
                "grant_jti": jti,
                "code": code,
                "terminal_id": "remote-term",
                "message": "the attach grant has expired",
            })
        };
        for (jti, code) in [
            ("jti-1", "attach_grant_expired"),
            ("jti-2", "attach_grant_unknown"),
        ] {
            let pane = expiring_pane(&client, jti, Utc::now() + chrono::Duration::seconds(600));
            client.register_pane(pane.clone());
            assert!(client.handle_inbound("remote_terminal_error", &refusal(jti, code)));
            assert!(client.handle_inbound("remote_terminal_error", &refusal(jti, code)));
            let reqs = client.take_reattach_requests();
            assert_eq!(reqs.len(), 1, "{code}: one supervisor, not two");
            assert!(reqs[0].first.is_none() && reqs[0].renewed_at.is_none());
            assert!(!reqs[0].announced_target_down);
            assert!(!pane.is_finished(), "{code}: the tab is not closed");
        }

        let bare = new_pane(&client, "jti-b", AttachedRing::default());
        client.register_pane(bare.clone());
        assert!(client.handle_inbound(
            "remote_terminal_error",
            &refusal("jti-b", "attach_grant_expired")
        ));
        assert!(client.take_reattach_requests().is_empty());
        assert!(bare.is_finished(), "no session to renew for: closed");
        assert_eq!(
            read_all(&bare),
            crate::terminal::remote_pane_io::closed_marker(
                "attach_grant_expired",
                "the attach grant has expired"
            )
        );
    }

    /// Phase 2.3: the relay's `attach_not_registered` is consumed (never left
    /// to the relay's per-frame WARN). For a live pane nothing owns it means
    /// the relay lost the attachment, so a supervisor is started — once; for
    /// a finished pane or an unknown jti it is consumed silently.
    #[test]
    fn attach_not_registered_reattaches_a_live_pane_and_is_consumed_for_a_closed_one() {
        let client = RemoteAttachClient::new();
        let refusal = |jti: &str| {
            json!({
                "type": "error",
                "code": ATTACH_NOT_REGISTERED,
                "grant_jti": jti,
                "terminal_id": "remote-term",
                "message": "no attachment for this grant",
            })
        };
        let live = new_pane(&client, "jti-1", AttachedRing::default());
        client.register_pane(live.clone());
        assert!(client.handle_inbound("error", &refusal("jti-1")));
        assert!(
            client.handle_inbound("error", &refusal("jti-1")),
            "an owned pane's refusal is consumed too"
        );
        let reqs = client.take_reattach_requests();
        assert_eq!(reqs.len(), 1, "one supervisor");
        assert!(!reqs[0].announced_target_down);
        assert!(!live.is_finished());

        let closed = new_pane(&client, "jti-2", AttachedRing::default());
        client.register_pane(closed.clone());
        closed.mark_exit(0);
        for jti in ["jti-2", "jti-2", "jti-gone"] {
            assert!(client.handle_inbound("error", &refusal(jti)), "{jti}");
        }
        assert!(client.take_reattach_requests().is_empty());
        assert!(read_all(&closed).is_empty(), "nothing written into it");
    }

    // ---- review follow-ups A1 / A4 / A5 (plan 2026-11-30) -------------------

    /// A refused mint's claim release, with a relay reconnect landing in the
    /// synchronous gap between the refusal and `end_reattach()`: the
    /// reconnect found the pane claimed and skipped it, so nothing presents
    /// on the new connection unless the releasing holder notices.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_landing_before_a_refused_mints_release_is_presented() {
        let client = leaked_client();
        client.set_grant_renewer(FixedRenewer::new(&[]));
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_fired = fired.clone();
        *client.renewal_hook.lock().unwrap() = Some(Arc::new(move |point| {
            if point == RenewalPoint::BeforeRelease && !hook_fired.swap(true, Ordering::AcqRel) {
                client.on_relay_connected();
            }
        }));
        schedule_grant_renewal_with(client, &pane, clock.wall());

        // The grant expires at 600s; a frame earlier than that can only come
        // from the release noticing the reconnect.
        let f = tokio::time::timeout(Duration::from_secs(430), pump.recv())
            .await
            .expect("the skipped reconnect is presented when the claim is released")
            .unwrap();
        assert!(fired.load(Ordering::Acquire));
        assert!(rid_of(&f).starts_with("reattach:jti-1#"), "{f}");
    }

    /// A reconnect whose generation bump landed BEFORE the loop read its
    /// baseline, but whose claim attempt lands after the loop's claim: a
    /// baseline read cannot see it (it equals the current generation), only
    /// the per-pane marker can.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_bumped_before_the_baseline_but_skipped_is_presented() {
        let client = leaked_client();
        client.set_grant_renewer(FixedRenewer::new(&[]));
        let mut pump = client.lock_outbound().await;
        let clock = TestClock::new();
        let pane = expiring_pane(client, "jti-1", clock.at(600));
        client.register_pane(pane.clone());
        let generation = client.begin_reconnect();
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_fired = fired.clone();
        *client.renewal_hook.lock().unwrap() = Some(Arc::new(move |point| {
            if point == RenewalPoint::AfterClaim && !hook_fired.swap(true, Ordering::AcqRel) {
                client.represent_panes(generation);
            }
        }));
        schedule_grant_renewal_with(client, &pane, clock.wall());

        let f = tokio::time::timeout(Duration::from_secs(430), pump.recv())
            .await
            .expect("the skipped reconnect is presented when the claim is released")
            .unwrap();
        assert!(fired.load(Ordering::Acquire));
        assert!(rid_of(&f).starts_with("reattach:jti-1#"), "{f}");
    }

    /// A1: input typed between the grant swap and the bind is parked, not
    /// sent under the unbound jti, and arrives under the new jti, in order,
    /// once the reattach lands.
    #[tokio::test]
    async fn input_typed_between_a_swap_and_the_bind_arrives_after_it() {
        let client = RemoteAttachClient::new();
        let mut pump = client.lock_outbound().await;
        let pane = new_pane(&client, "jti-1", AttachedRing::default());
        client.register_pane(pane.clone());
        let mut w = pane.writer().unwrap();
        client.swap_grant(
            &pane,
            &RenewedGrant {
                grant_jti: "jti-2".to_string(),
                grant: "grant-2.jwt".to_string(),
                expires_at: None,
            },
        );
        w.write_all(b"ab").unwrap();
        w.write_all(b"cd").unwrap();
        assert!(
            pump.try_recv().is_err(),
            "nothing leaves under an unbound jti"
        );

        let rx = client.send_reattach(&pane).unwrap();
        let f = pump.try_recv().unwrap();
        assert!(client.handle_inbound(
            "remote_terminal_attached",
            &attached_frame(rid_of(&f), "jti-2", b"", 0)
        ));
        assert!(rx.await.unwrap().is_ok());
        let mut seqs = Vec::new();
        let mut data = Vec::new();
        while let Ok(frame) = pump.try_recv() {
            assert_eq!(frame["type"], "remote_terminal_input");
            assert_eq!(frame["grant_jti"], "jti-2");
            seqs.push(frame["seq"].as_u64().unwrap());
            data.extend(STANDARD.decode(frame["data"].as_str().unwrap()).unwrap());
        }
        assert_eq!(data, b"abcd");
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
        assert_eq!(seqs.len(), 2);
        w.write_all(b"e").unwrap();
        assert_eq!(
            pump.try_recv().unwrap()["grant_jti"],
            "jti-2",
            "bound: sent at once"
        );
    }

    /// A5: a bare expiry refusal for a live pane that cannot be renewed (no
    /// session, or no renewer registered) is warned and NOTICED, not closed.
    #[test]
    fn a_bare_expiry_refusal_does_not_close_a_pane_that_cannot_renew() {
        let bare = |jti: &str| {
            json!({
                "type": "error",
                "code": "attach_grant_expired",
                "grant_jti": jti,
                "message": "the attach grant has expired",
            })
        };
        // No session id (the interactivity-probe shape), renewer registered.
        let client = RemoteAttachClient::new();
        client.set_grant_renewer(FixedRenewer::new(&[]));
        let sessionless = new_pane(&client, "jti-b", AttachedRing::default());
        client.register_pane(sessionless.clone());
        assert!(client.handle_inbound("error", &bare("jti-b")));
        assert!(!sessionless.is_finished(), "no session: not closed");
        assert!(
            client.pane("jti-b").is_some(),
            "no session: still registered"
        );
        assert!(client.take_reattach_requests().is_empty());

        // A session but no renewer registered.
        let client = RemoteAttachClient::new();
        let pane = expiring_pane(
            &client,
            "jti-c",
            Utc::now() + chrono::Duration::seconds(600),
        );
        client.register_pane(pane.clone());
        assert!(client.handle_inbound("error", &bare("jti-c")));
        assert!(!pane.is_finished(), "no renewer: not closed");
        assert!(
            client.pane("jti-c").is_some(),
            "no renewer: still registered"
        );
        assert!(client.take_reattach_requests().is_empty());

        pane.mark_exit(0);
        let out = read_all(&pane);
        assert!(
            contains(&out, b"attach_grant_expired"),
            "a notice was written: {out:?}"
        );
        sessionless.mark_exit(0);
        assert!(contains(&read_all(&sessionless), b"attach_grant_expired"));

        // `attach_grant_unknown`: the target dropped the attachment for good,
        // so the notice says the tab is disconnected rather than hinting.
        let unknown = new_pane(&client, "jti-d", AttachedRing::default());
        client.register_pane(unknown.clone());
        let mut frame = bare("jti-d");
        frame["code"] = json!("attach_grant_unknown");
        assert!(client.handle_inbound("error", &frame));
        assert!(client.pane("jti-d").is_some(), "still registered");
        unknown.mark_exit(0);
        let out = read_all(&unknown);
        assert!(
            contains(&out, b"no longer has this attachment")
                && contains(&out, b"input is not delivered"),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }
}

#[cfg(test)]
mod grant_gate_tests {
    //! D2 — **the TARGET chooses the working directory.**
    //!
    //! These are the pin on the hole review round 1 found and closed:
    //! `terminal_create` spawns a PTY, and it used to be reachable under an
    //! attach grant with a caller-chosen `working_dir`. Every test here is
    //! written so that it FAILS against an implementation that trusts the
    //! caller — if `admit_terminal_create` ever returns the frame's own
    //! `working_dir` or `intent_repo`, these go red rather than silently
    //! admitting the frame.

    use super::*;
    use serde_json::json;

    const TARGET_ROOT: &str = "/home/agent/qontinui-root";
    const OTHER_ROOT: &str = "/home/agent/scratch";

    fn targets() -> CreateTargets {
        CreateTargets {
            roots: vec![
                CreateRoot {
                    key: "workspace_root".to_string(),
                    path: TARGET_ROOT.to_string(),
                },
                CreateRoot {
                    key: "scratch".to_string(),
                    path: OTHER_ROOT.to_string(),
                },
            ],
            repos: vec!["qontinui-runner".to_string()],
        }
    }

    /// A frame under a CREATE grant. `extra` carries whatever the caller is
    /// trying to choose.
    fn create_frame(extra: Value) -> Value {
        let mut frame = json!({
            "type": "terminal_create",
            "request_id": "req-1",
            "remote": {
                "grant_jti": "jti-create-1",
                "source_device_id": "dev-source",
                "kind": "create",
            },
        });
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                frame[k] = v.clone();
            }
        }
        frame
    }

    fn empty_grants() -> RemoteAttachGrants {
        RemoteAttachGrants::new()
    }

    /// `NOW` is any fixed instant; the fixture grant below outlives it.
    const NOW: u64 = 1_700_000_000;

    /// A create-grant table holding exactly the grant [`create_frame`]
    /// presents — i.e. coord told this device about it. Every test that
    /// expects an ADMISSION uses this; the ones that must be refused for
    /// some OTHER reason use it too, so the refusal they assert is the one
    /// they name and not an incidental unknown-grant.
    fn known_create_grants() -> RemoteCreateGrants {
        let table = RemoteCreateGrants::new();
        assert!(table.insert(
            CreateGrant {
                grant_jti: "jti-create-1".to_string(),
                source_device_id: "dev-source".to_string(),
                source_user_id: PAIRED_USER.to_string(),
                expires_at: NOW + 900,
            },
            NOW,
        ));
        table
    }

    /// The user this device is paired to, and (in the fixture grant above) the
    /// user coord minted the grant for — so the `same_user` dial admits.
    const PAIRED_USER: &str = "11111111-1111-4111-8111-111111111111";

    fn admit(data: &Value) -> Result<Option<AdmittedCreate>, Value> {
        admit_terminal_create(
            &empty_grants(),
            &known_create_grants(),
            || AcceptRemoteCreate::SameUser,
            || Some(PAIRED_USER.to_string()),
            targets,
            data,
            NOW,
        )
    }

    // ------------------------------------------------------------------
    // THE discriminating test.
    // ------------------------------------------------------------------

    /// A create naming a directory outside the target-resolved set is
    /// REFUSED — not silently redirected to the default, and above all not
    /// honoured.
    ///
    /// This is the test that fails against a caller-chosen-cwd
    /// implementation: such an implementation returns
    /// `Ok(Some(AdmittedCreate { working_dir: "/etc", .. }))`, and both
    /// assertions below reject that — the first because it is not an `Err`,
    /// and (were the refusal ever weakened into a redirect) the second
    /// because `/etc` is not in `CreateTargets`.
    #[test]
    fn a_working_dir_outside_the_targets_set_is_refused() {
        for requested in [
            "/etc",
            "/",
            "/home/agent",                      // a PARENT of a member
            "/home/agent/qontinui-root/secret", // a CHILD of a member
            "/home/agent/qontinui-root/../../../etc",
            "../../etc",
            "C:/Windows/System32",
        ] {
            let frame = create_frame(json!({ "working_dir": requested }));
            let err = admit(&frame).expect_err(&format!(
                "a remote create naming {requested:?} must be REFUSED — the target chooses the \
                 working directory, a caller only ever indexes into the set it offers"
            ));
            assert_eq!(
                err["code"], "remote_create_working_dir_not_allowed",
                "refusal must name WHY, for {requested:?}"
            );
            // The refusal carries the choice the caller actually has.
            assert_eq!(
                err["allowed_working_dir_keys"],
                json!(["workspace_root", "scratch"])
            );
        }
    }

    /// The same property stated positively: whatever is admitted, the
    /// directory spawned in is a string that came out of `CreateTargets` —
    /// never one off the wire.
    #[test]
    fn the_admitted_working_dir_is_always_a_member_of_the_targets_set() {
        let admitted_defaults = admit(&create_frame(json!({})))
            .expect("no preference is admitted")
            .expect("a remote block means a remote create");
        assert_eq!(admitted_defaults.working_dir, TARGET_ROOT);

        let admitted_key = admit(&create_frame(json!({ "working_dir_key": "scratch" })))
            .expect("a member key is admitted")
            .expect("a remote block means a remote create");
        assert_eq!(admitted_key.working_dir, OTHER_ROOT);

        // An exact-path preference is admitted, and what comes back is the
        // TARGET's spelling of that root.
        let admitted_path = admit(&create_frame(json!({ "working_dir": OTHER_ROOT })))
            .expect("an exact member path is admitted")
            .expect("a remote block means a remote create");
        assert_eq!(admitted_path.working_dir, OTHER_ROOT);

        for admitted in [admitted_defaults, admitted_key, admitted_path] {
            assert!(
                targets()
                    .roots
                    .iter()
                    .any(|root| root.path == admitted.working_dir),
                "the spawn directory must be one the TARGET offered"
            );
        }
    }

    /// A key the target does not offer is refused rather than falling back to
    /// the default — a silent fallback would teach a caller its key worked.
    #[test]
    fn an_unknown_working_dir_key_is_refused_not_defaulted() {
        let err = admit(&create_frame(json!({ "working_dir_key": "wherever" })))
            .expect_err("an unknown key must be refused");
        assert_eq!(err["code"], "remote_create_working_dir_not_allowed");
    }

    /// With no root at all this device refuses rather than spawning in the
    /// runner process's cwd.
    #[test]
    fn no_resolved_root_refuses_rather_than_guessing() {
        let err = admit_terminal_create(
            &empty_grants(),
            &known_create_grants(),
            || AcceptRemoteCreate::SameUser,
            || Some(PAIRED_USER.to_string()),
            CreateTargets::default,
            &create_frame(json!({})),
            NOW,
        )
        .expect_err("nowhere to spawn must refuse");
        assert_eq!(err["code"], "remote_create_no_target_directory");
    }

    // ------------------------------------------------------------------
    // `intent_repo` — the same shape, and the reason it matters: it
    // ALLOCATES A WORKTREE and TAKES A COORD CLAIM.
    // ------------------------------------------------------------------

    /// The discriminating test for the second caller-chosen value. A trusting
    /// implementation returns `intent_repo: Some("qontinui-web")` and fails
    /// here.
    #[test]
    fn an_intent_repo_outside_the_targets_set_is_refused() {
        for requested in ["qontinui-web", "qontinui/qontinui-runner", "../escape"] {
            let err =
                admit(&create_frame(json!({ "intent_repo": requested }))).expect_err(&format!(
                    "a remote create declaring intent_repo {requested:?} must be REFUSED — it \
                     allocates a worktree and takes a coord claim"
                ));
            assert_eq!(err["code"], "remote_create_intent_repo_not_allowed");
            assert_eq!(err["allowed_intent_repos"], json!(["qontinui-runner"]));
        }
    }

    #[test]
    fn an_allowlisted_intent_repo_is_admitted_in_the_targets_own_spelling() {
        let admitted = admit(&create_frame(json!({ "intent_repo": "qontinui-runner" })))
            .expect("an allowlisted repo is admitted")
            .expect("a remote block means a remote create");
        assert_eq!(admitted.intent_repo.as_deref(), Some("qontinui-runner"));
    }

    /// The default configuration lists NO repo, so a remote create allocates
    /// no worktree and takes no claim until an operator says otherwise.
    #[test]
    fn the_default_allowlist_admits_no_intent_repo_at_all() {
        let no_repos = || CreateTargets {
            roots: targets().roots,
            repos: Vec::new(),
        };
        let err = admit_terminal_create(
            &empty_grants(),
            &known_create_grants(),
            || AcceptRemoteCreate::SameUser,
            || Some(PAIRED_USER.to_string()),
            no_repos,
            &create_frame(json!({ "intent_repo": "qontinui-runner" })),
            NOW,
        )
        .expect_err("an empty allowlist admits nothing");
        assert_eq!(err["code"], "remote_create_intent_repo_not_allowed");

        // …and a create declaring none still works, with no intent.
        let admitted = admit_terminal_create(
            &empty_grants(),
            &known_create_grants(),
            || AcceptRemoteCreate::SameUser,
            || Some(PAIRED_USER.to_string()),
            no_repos,
            &create_frame(json!({})),
            NOW,
        )
        .expect("no declared intent is fine")
        .expect("a remote block means a remote create");
        assert_eq!(admitted.intent_repo, None);
    }

    // ------------------------------------------------------------------
    // Who may create at all.
    // ------------------------------------------------------------------

    /// The preference is OFF by default, and the refusal says so and says how
    /// to change it — an OFF default that does not explain itself reads as a
    /// bug.
    #[test]
    fn the_default_preference_refuses_and_names_itself() {
        let err = admit_terminal_create(
            &empty_grants(),
            &known_create_grants(),
            AcceptRemoteCreate::default,
            || Some(PAIRED_USER.to_string()),
            targets,
            &create_frame(json!({})),
            NOW,
        )
        .expect_err("accept_remote_create defaults to off");
        assert_eq!(err["code"], "remote_create_disabled");
        let message = err["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("accept_remote_create"),
            "the refusal must NAME the preference: {message}"
        );
        assert!(
            message.contains("same_user") && message.contains("tenant"),
            "the refusal must say how to enable it: {message}"
        );
    }

    /// An ATTACH grant does not buy a spawn — at the PTY owner, not only at
    /// the relay.
    #[test]
    fn an_attach_grant_cannot_create() {
        let mut frame = create_frame(json!({}));
        frame["remote"]["kind"] = json!("attach");
        let err = admit(&frame).expect_err("an attach grant must not create");
        assert_eq!(err["code"], "remote_create_grant_required");

        // …and so does a block that names no kind at all (an older relay, or
        // one that forgot to stamp it): absent reads as `attach`.
        let mut unstamped = create_frame(json!({}));
        unstamped["remote"]
            .as_object_mut()
            .unwrap()
            .remove("kind")
            .expect("the fixture stamps a kind");
        let err = admit(&unstamped).expect_err("an unstamped block must not create");
        assert_eq!(err["code"], "remote_create_grant_required");
    }

    /// A jti this device holds as an ATTACH grant is refused even when the
    /// block claims `create` — the broker is not the last word here.
    #[test]
    fn a_jti_known_as_an_attach_grant_cannot_create() {
        let grants = RemoteAttachGrants::new();
        assert!(grants.insert(
            AttachGrant {
                grant_jti: "jti-create-1".to_string(),
                source_device_id: "dev-source".to_string(),
                session_id: Uuid::from_u128(3),
                terminal_id: None,
                expires_at: u64::MAX,
            },
            0,
        ));
        let err = admit_terminal_create(
            &grants,
            &known_create_grants(),
            || AcceptRemoteCreate::SameUser,
            || Some(PAIRED_USER.to_string()),
            targets,
            &create_frame(json!({})),
            NOW,
        )
        .expect_err("an attach jti stamped `create` must still be refused");
        assert_eq!(err["code"], "remote_create_grant_required");
    }

    // ------------------------------------------------------------------
    // THE Phase 3b discriminating pair — the target verifies for itself.
    // ------------------------------------------------------------------

    /// **The test this phase exists for.** The frame here is a
    /// PERFECTLY WELL-FORMED relay-forwarded create: `kind: "create"`, a
    /// source device, the preference ON, a directory this device offers, an
    /// allowlisted repo, and no jti in the attach table. Every check the
    /// pre-Phase-3b gate performed PASSES. It is refused anyway, because
    /// coord never told this device about that jti.
    ///
    /// **How this discriminates.** A trust-the-relay implementation — the one
    /// that shipped — returns `Ok(Some(AdmittedCreate { .. }))` here and
    /// spawns a PTY, so `expect_err` fails. The positive control below runs
    /// the SAME frame against a table that holds the grant and asserts an
    /// admission, so the refusal cannot be bought by breaking the gate
    /// outright: an implementation that refuses everything fails that one.
    /// The pair together is the property — *the target's own grant table, and
    /// nothing the relay stamped, decides.*
    #[test]
    fn a_create_whose_jti_this_device_never_learned_is_refused() {
        let unknown = RemoteCreateGrants::new();
        assert!(unknown.is_empty());
        let frame = create_frame(json!({
            "working_dir_key": "workspace_root",
            "intent_repo": "qontinui-runner",
        }));
        let err = admit_terminal_create(
            &empty_grants(),
            &unknown,
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &frame,
            NOW,
        )
        .expect_err(
            "the relay forwarded a well-formed create, but coord never told this device about \
             that jti — the PTY owner must refuse it",
        );
        assert_eq!(err["code"], "remote_create_grant_unknown");
        let message = err["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("no live create grant"),
            "the refusal must say what is missing: {message}"
        );
    }

    /// The positive control for the test above: the identical frame, against a
    /// table that HOLDS the grant, is admitted. Without this, "refused" would
    /// be satisfiable by a gate that refuses everything.
    #[test]
    fn the_same_frame_is_admitted_once_coord_has_told_this_device() {
        let frame = create_frame(json!({
            "working_dir_key": "workspace_root",
            "intent_repo": "qontinui-runner",
        }));
        let admitted = admit_terminal_create(
            &empty_grants(),
            &known_create_grants(),
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &frame,
            NOW,
        )
        .expect("a jti coord told this device about is admitted")
        .expect("a remote block means a remote create");
        assert_eq!(admitted.working_dir, TARGET_ROOT);
        assert_eq!(admitted.intent_repo.as_deref(), Some("qontinui-runner"));
    }

    /// A grant minted for a DIFFERENT source device is refused, and with the
    /// SAME code an unknown jti gets — so a broker replaying jti J from the
    /// wrong device learns nothing about whether J exists here.
    ///
    /// **And the binding is REQUIRED, not merely checked when offered.** The
    /// relay is the party this check defends against and the party that stamps
    /// the field, so a check-if-present rule is opt-out by the adversary:
    /// omitting the key would evaporate the binding. Both the wrong value and
    /// the absent one are asserted, and the absent one is the case an attacker
    /// would actually choose.
    #[test]
    fn a_grant_minted_for_another_source_device_is_refused_as_unknown() {
        for mutate in [
            (|f: &mut Value| f["remote"]["source_device_id"] = json!("dev-somebody-else"))
                as fn(&mut Value),
            |f: &mut Value| {
                f["remote"]
                    .as_object_mut()
                    .unwrap()
                    .remove("source_device_id")
                    .expect("the fixture stamps a source device");
            },
            |f: &mut Value| f["remote"]["source_device_id"] = json!("   "),
            |f: &mut Value| f["remote"]["source_device_id"] = json!(null),
        ] {
            let table = known_create_grants();
            let mut frame = create_frame(json!({}));
            mutate(&mut frame);
            let err = admit_terminal_create(
                &empty_grants(),
                &table,
                || AcceptRemoteCreate::Tenant,
                || Some(PAIRED_USER.to_string()),
                targets,
                &frame,
                NOW,
            )
            .expect_err("the grant was not minted for the source this frame names (or names none)");
            assert_eq!(err["code"], "remote_create_grant_unknown", "{frame}");
            // …and the row survives, so the rightful source can still use it: a
            // wrong-source probe must not be a way to burn someone's grant.
            assert!(table.contains("jti-create-1"), "{frame}");
        }

        // Case-insensitive on the UUID's hex, which is the only tolerance.
        let table = known_create_grants();
        let mut frame = create_frame(json!({}));
        frame["remote"]["source_device_id"] = json!("DEV-SOURCE");
        assert!(admit_terminal_create(
            &empty_grants(),
            &table,
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &frame,
            NOW,
        )
        .is_ok());
    }

    /// **A spent jti is never resurrected by the feed.** Coord keeps serving a
    /// grant in its pending list until `consumed_at` is set, and the catch-up
    /// poll runs every 60 s — so without a tombstone the "single use" would be
    /// an allowance of one per poll interval, which is not single use at all.
    ///
    /// This fails against an implementation that only removes the row on
    /// consume: `insert` would take the re-delivered grant and the second
    /// admission would succeed.
    #[test]
    fn a_spent_jti_cannot_be_re_recorded_by_the_catch_up_feed() {
        let table = known_create_grants();
        assert!(admit_terminal_create(
            &empty_grants(),
            &table,
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &create_frame(json!({})),
            NOW,
        )
        .expect("the first use is admitted")
        .is_some());
        assert!(table.is_empty());
        assert_eq!(table.spent_len(NOW), 1);

        // Coord's poll re-delivers the row — it has not marked it consumed yet.
        assert!(
            !table.insert(
                CreateGrant {
                    grant_jti: "jti-create-1".to_string(),
                    source_device_id: "dev-source".to_string(),
                    source_user_id: PAIRED_USER.to_string(),
                    expires_at: NOW + 900,
                },
                NOW,
            ),
            "a spent jti must not be re-recorded"
        );
        assert!(table.is_empty(), "and it must not be in the table");

        let err = admit_terminal_create(
            &empty_grants(),
            &table,
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &create_frame(json!({})),
            NOW,
        )
        .expect_err("a re-delivered spent grant must not spawn a second PTY");
        assert_eq!(err["code"], "remote_create_grant_unknown");

        // The tombstone expires with the grant — past that coord stops serving
        // it too, so there is nothing left to guard.
        assert_eq!(table.spent_len(NOW + 901), 0);
    }

    /// **An unreadable clock fails CLOSED.** `now_epoch_secs()` answers `0`
    /// when the system time cannot be read, and every `expires_at <= 0` is
    /// false — i.e. every grant would read as unexpired. Refuse instead.
    #[test]
    fn a_zero_clock_refuses_rather_than_reading_every_grant_as_live() {
        let table = known_create_grants();
        let err = admit_terminal_create(
            &empty_grants(),
            &table,
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &create_frame(json!({})),
            0,
        )
        .expect_err("a device that cannot read its clock cannot evaluate an expiry");
        assert_eq!(err["code"], "remote_create_grant_unknown");
        assert!(table.contains("jti-create-1"), "and nothing was burned");
    }

    /// An expired grant is refused with its OWN code — the source learns to
    /// mint a fresh one rather than chasing a phantom unknown-jti.
    #[test]
    fn an_expired_create_grant_is_refused_as_expired() {
        let err = admit_terminal_create(
            &empty_grants(),
            &known_create_grants(),
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &create_frame(json!({})),
            NOW + 901,
        )
        .expect_err("a grant past its exp must not spawn");
        assert_eq!(err["code"], "remote_create_grant_expired");
    }

    /// **A create grant buys ONE spawn.** The row is consumed on admission, so
    /// a replayed frame — the relay's Redis claim bypassed, or the same frame
    /// delivered twice — is refused the second time.
    #[test]
    fn a_create_grant_is_single_use_at_the_target() {
        // Concurrency half: the consume is ONE critical section, so two frames
        // carrying the same jti at once cannot both see `Ok`.
        {
            let table = std::sync::Arc::new(known_create_grants());
            let wins: std::sync::Arc<std::sync::atomic::AtomicUsize> = Default::default();
            std::thread::scope(|s| {
                for _ in 0..8 {
                    let table = table.clone();
                    let wins = wins.clone();
                    s.spawn(move || {
                        if table
                            .consume("jti-create-1", Some("dev-source"), NOW)
                            .is_ok()
                        {
                            wins.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    });
                }
            });
            assert_eq!(
                wins.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "exactly one concurrent consumer may win a create grant"
            );
        }

        let table = known_create_grants();
        let frame = create_frame(json!({}));
        let first = admit_terminal_create(
            &empty_grants(),
            &table,
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &frame,
            NOW,
        )
        .expect("the first use is admitted");
        assert!(first.is_some());
        assert!(table.is_empty(), "admission must consume the grant");

        let err = admit_terminal_create(
            &empty_grants(),
            &table,
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &frame,
            NOW,
        )
        .expect_err("a replay of an admitted create must not spawn a second PTY");
        assert_eq!(err["code"], "remote_create_grant_unknown");
    }

    /// **A grant is consumed exactly when a spawn is authorised.** No refusal
    /// burns one — not the switched-off device, not a directory this device
    /// does not offer, not a repo outside the allowlist. Otherwise a typo in
    /// `working_dir_key` would cost the source a capability it never spent.
    #[test]
    fn no_refusal_consumes_the_grant() {
        for (label, pref, frame) in [
            (
                "preference off",
                AcceptRemoteCreate::Off,
                create_frame(json!({})),
            ),
            (
                "unoffered directory",
                AcceptRemoteCreate::Tenant,
                create_frame(json!({ "working_dir_key": "wherever" })),
            ),
            (
                "unallowlisted repo",
                AcceptRemoteCreate::Tenant,
                create_frame(json!({ "intent_repo": "qontinui-web" })),
            ),
        ] {
            let table = known_create_grants();
            assert!(
                admit_terminal_create(
                    &empty_grants(),
                    &table,
                    move || pref,
                    || Some(PAIRED_USER.to_string()),
                    targets,
                    &frame,
                    NOW,
                )
                .is_err(),
                "{label} must refuse"
            );
            assert!(
                table.contains("jti-create-1"),
                "{label} must not burn the grant"
            );
        }
    }

    /// EXACTLY ONE refusal PER GRANT FAMILY buys a coord re-read — the
    /// unknown-jti one, and only it. Widening this would point a coord
    /// round-trip-per-refused-frame lever at coord; narrowing it to none would
    /// reinstate the directive/frame race as a 60 s flake.
    ///
    /// **The attach arm is asserted here deliberately.** It was missing for
    /// the whole of the feature's first life: `handle_terminal_create` carried
    /// the re-read and `handle_terminal_attach` did not, so a legitimate
    /// attach that lost the race was refused `attach_grant_unknown` and had to
    /// wait for the 60 s catch-up poll. That made it PERMANENT rather than
    /// flaky, because every retry mints a fresh jti and the grant the poll
    /// records is never the one the next frame presents (measured on
    /// merytshost 2026-09-18; coord finding a5f08a4d). Deleting either
    /// assertion below reinstates that.
    #[test]
    fn only_an_unknown_grant_warrants_a_coord_reread() {
        assert!(refusal_warrants_a_coord_reread(
            GrantFamily::Create,
            CreateRefusal::GrantUnknown.code()
        ));
        assert!(
            refusal_warrants_a_coord_reread(
                GrantFamily::Attach,
                AttachRefusal::GrantUnknown.code()
            ),
            "the attach path races the directive exactly as create does"
        );
        // The family is load-bearing: one family's code must not satisfy the
        // other's predicate, or a frame could spend the wrong feed's budget.
        assert!(!refusal_warrants_a_coord_reread(
            GrantFamily::Create,
            AttachRefusal::GrantUnknown.code()
        ));
        assert!(!refusal_warrants_a_coord_reread(
            GrantFamily::Attach,
            CreateRefusal::GrantUnknown.code()
        ));
        for final_attach_refusal in [
            AttachRefusal::GrantExpired,
            AttachRefusal::TerminalMismatch,
            AttachRefusal::Disabled,
            AttachRefusal::SessionNotLocal,
        ] {
            assert!(
                !refusal_warrants_a_coord_reread(GrantFamily::Attach, final_attach_refusal.code()),
                "{final_attach_refusal:?} is final — coord has nothing to add"
            );
        }
        for final_refusal in [
            CreateRefusal::Disabled,
            CreateRefusal::GrantRequired,
            CreateRefusal::GrantExpired,
            CreateRefusal::NoTargetDirectory,
            CreateRefusal::WorkingDirNotAllowed,
            CreateRefusal::IntentRepoNotAllowed,
            CreateRefusal::EditSiblingNotAllowed,
            CreateRefusal::CloseAttached,
            CreateRefusal::CloseTerminalMismatch,
        ] {
            assert!(
                !refusal_warrants_a_coord_reread(GrantFamily::Create, final_refusal.code()),
                "{final_refusal:?} is final — coord has nothing to add"
            );
        }
        // An unrecognised code is final too: an unknown refusal must not be a
        // way to make this device call coord.
        assert!(!refusal_warrants_a_coord_reread(
            GrantFamily::Create,
            "something_else"
        ));
        assert!(!refusal_warrants_a_coord_reread(GrantFamily::Create, ""));
    }

    /// The decision seam is unit-tested; its WIRING is not observable from any
    /// behavioural test in this process, and the wiring is exactly where a
    /// copy-paste lands. The attach block was produced by copying the create
    /// block, so the likeliest defect in the whole change is the attach site
    /// asking coord's CREATE feed, or passing `GrantFamily::Create` — either of
    /// which makes the fix a silent no-op that still costs a coord round-trip
    /// per race, with every unit test green. Pinned at the source level, the
    /// same shape as the frontend's `FleetSessionPicker.wiring.test.ts`.
    #[test]
    fn each_relay_handler_rereads_its_own_feed_with_its_own_family() {
        const RELAY: &str = include_str!("backend_relay.rs");

        #[expect(
            clippy::string_slice,
            reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
        )]
        fn handler_body<'a>(src: &'a str, sig: &str) -> &'a str {
            let start = src
                .find(sig)
                .unwrap_or_else(|| panic!("handler `{sig}` not found — did it get renamed?"));
            let rest = &src[start + sig.len()..];
            let end = rest.find("\nasync fn ").unwrap_or(rest.len());
            &rest[..end]
        }

        let create = handler_body(RELAY, "async fn handle_terminal_create(");
        assert!(
            create.contains("GrantFamily::Create"),
            "create handler lost its family"
        );
        assert!(
            create.contains("crate::session::create::catch_up_now_within("),
            "create handler must re-read the CREATE feed"
        );
        assert!(
            !create.contains("crate::session::attach::catch_up_now_within("),
            "create handler must not consult the attach feed"
        );

        let attach = handler_body(RELAY, "async fn handle_terminal_attach(");
        assert!(
            attach.contains("GrantFamily::Attach"),
            "attach handler must claim against the ATTACH family, or a create \
             refusal silently suppresses its re-read"
        );
        assert!(
            attach.contains("crate::session::attach::catch_up_now_within("),
            "attach handler must re-read the ATTACH feed"
        );
        assert!(
            !attach.contains("crate::session::create::catch_up_now_within("),
            "attach handler must not consult the create feed — that is the \
             copy-paste this test exists to catch"
        );
        assert!(
            !attach.contains("GrantFamily::Create"),
            "attach handler must not spend the create family's budget"
        );

        // `terminal_end` presents a FRESH attach grant immediately after the
        // mint — the same directive/frame race the attach re-read closes.
        let end = handler_body(RELAY, "async fn handle_terminal_end(");
        assert!(
            end.contains("GrantFamily::Attach"),
            "end handler lost its family"
        );
        assert!(
            end.contains("crate::session::attach::catch_up_now_within("),
            "end handler must re-read the ATTACH feed"
        );
        assert!(
            !end.contains("crate::session::create::catch_up_now_within("),
            "end handler must not consult the create feed"
        );
    }

    /// **The re-read is throttled on two independent axes**, because it is
    /// `await`ed on the relay's SERIAL read loop: every one stalls terminal
    /// input, output and every other frame for up to the coord timeout. A
    /// compromised relay forwarding invented jtis must not be able to hold the
    /// runner's whole relay hostage.
    ///
    /// The global `OnceLock` state is process-wide, so this test uses jtis
    /// nothing else touches and asserts relative behaviour rather than an
    /// absolute first call.
    #[test]
    fn the_coord_reread_is_throttled_per_jti_and_per_window() {
        let base = 9_000_000u64;
        let tag = "throttle-test";

        // One per window: the first distinct jti in a window wins, the next
        // does not, and the window reopens after the cooldown.
        assert!(claim_grant_reread(
            GrantFamily::Create,
            &format!("{tag}-a"),
            base
        ));
        assert!(
            !claim_grant_reread(GrantFamily::Create, &format!("{tag}-b"), base),
            "a DIFFERENT jti inside the cooldown must not slip past — a flood of distinct jtis \
             is the shape an attacker would choose"
        );
        assert!(claim_grant_reread(
            GrantFamily::Create,
            &format!("{tag}-b"),
            base + GRANT_REREAD_COOLDOWN_SECS
        ));

        // Once per jti: `-a` is remembered as asked-and-unknown, so it buys no
        // second round-trip for as long as the grant it names could still be
        // live. A create grant lives 900 s; the memory is an hour, so this is
        // well inside it. (The memory is deliberately BOUNDED rather than
        // forever — an unbounded set is a leak — and past the bound the jti it
        // names is long expired, so re-asking about it is harmless and the
        // global cooldown still caps the rate.)
        assert!(
            !claim_grant_reread(GrantFamily::Create, &format!("{tag}-a"), base + 900),
            "a jti coord already said it did not know must not be asked again while the grant \
             it names could still be live"
        );

        // …unless the re-read FOUND it, which clears the memory: a legitimate
        // grant that lost the directive race must not hold a slot for an hour.
        clear_grant_reread(GrantFamily::Create, &format!("{tag}-a"));
        assert!(claim_grant_reread(
            GrantFamily::Create,
            &format!("{tag}-a"),
            base + 900
        ));

        // The cooldown is sized against the directive race (milliseconds), not
        // against the grant's 900 s life.
        const { assert!(GRANT_REREAD_COOLDOWN_SECS > 0 && GRANT_REREAD_COOLDOWN_SECS < 60) };

        // --- and the cooldown must bound the STALL, not merely how often one
        // --- STARTS (review finding 5). In the SAME test, not a second one:
        // --- the throttle is one process-global and cargo runs `#[test]`s on
        // --- parallel threads, so a separate test asserting on it races this
        // --- one — which is exactly how this pair first went red.
        //
        // `claim_grant_reread` stamps the clock at CLAIM time, and the re-read
        // is awaited inline on the relay's serial read loop. A round-trip that
        // takes as long as the cooldown therefore ends with
        // `now - last >= COOLDOWN` already true, and the next unknown jti
        // claims immediately: the stalls run BACK TO BACK and every terminal on
        // the socket freezes for the duration. `finish_grant_reread` re-stamps
        // on COMPLETION, which is what makes the cooldown a gap BETWEEN stalls.
        //
        // Fails against a build without that call: the second claim succeeds
        // there, because `finished - stall` is exactly one cooldown.
        let stall = base + 100_000;
        assert!(claim_grant_reread(
            GrantFamily::Create,
            &format!("{tag}-stall-a"),
            stall
        ));
        let finished = stall + GRANT_REREAD_COOLDOWN_SECS;
        finish_grant_reread(finished);
        assert!(
            !claim_grant_reread(GrantFamily::Create, &format!("{tag}-stall-b"), finished),
            "a second stall must not begin the instant the first one ends"
        );
        assert!(
            claim_grant_reread(
                GrantFamily::Create,
                &format!("{tag}-stall-b"),
                finished + GRANT_REREAD_COOLDOWN_SECS
            ),
            "…and the window reopens a cooldown AFTER the previous one finished"
        );

        // ---- folded in deliberately: everything below mutates the SAME
        // process-global throttle, and cargo test runs test fns in parallel.
        // As separate #[test] fns these stamped the global cooldown clock at
        // timestamps far ahead of this function's `base`, so whichever ran
        // first made the other's opening claim fail. Timestamps below are
        // strictly increasing from here on, and derived from `stall` -- the
        // LAST timestamp the section above stamps -- rather than from `base`,
        // because the global cooldown compares against whatever was stamped
        // last and `saturating_sub` floors a backwards step to 0, which reads
        // as "still inside the cooldown" and refuses the claim.

        // The per-jti memory is keyed on the FEED as well as the jti. Coord's
        // create list not knowing a jti is no evidence about its attach list,
        // and `admit_terminal_create` can legitimately produce
        // `remote_create_grant_unknown` for an ATTACH jti during the race
        // window. Sharing one key let a create refusal record "already asked"
        // and disable the attach re-read for that jti for an hour.
        let fam = stall + 100_000;
        let shared_jti = "family-key-probe-jti";
        assert!(claim_grant_reread(GrantFamily::Create, shared_jti, fam));
        assert!(
            claim_grant_reread(
                GrantFamily::Attach,
                shared_jti,
                fam + GRANT_REREAD_COOLDOWN_SECS
            ),
            "an answer from the create feed says nothing about the attach feed"
        );
        assert!(
            !claim_grant_reread(
                GrantFamily::Attach,
                shared_jti,
                fam + GRANT_REREAD_COOLDOWN_SECS * 4
            ),
            "the per-jti brake still holds WITHIN a family"
        );

        // `refusal_frame` echoes the jti UNTRIMMED while `parse_remote_block`
        // trims, so the decision seam trims before deciding: otherwise a block
        // naming no grant buys a coord round-trip and a 1 s stall of the
        // serial read loop, and padding one real jti mints unbounded distinct
        // throttle keys that all collapse to the same table lookup.
        let trim = fam + 20_000;
        let blank = serde_json::json!({
            "code": AttachRefusal::GrantUnknown.code(),
            "grant_jti": "   ",
        });
        assert_eq!(
            reread_decision(&blank, GrantFamily::Attach, trim),
            None,
            "a block with no usable jti must not reach coord"
        );

        let pad_jti = "pad-probe-jti";
        let padded = serde_json::json!({
            "code": AttachRefusal::GrantUnknown.code(),
            "grant_jti": format!("  {pad_jti}  "),
        });
        assert_eq!(
            reread_decision(
                &padded,
                GrantFamily::Attach,
                trim + GRANT_REREAD_COOLDOWN_SECS
            ),
            Some(pad_jti.to_string()),
            "the TRIMMED jti is what coord is asked about"
        );
        let repadded = serde_json::json!({
            "code": AttachRefusal::GrantUnknown.code(),
            "grant_jti": format!(" {pad_jti}"),
        });
        assert_eq!(
            reread_decision(
                &repadded,
                GrantFamily::Attach,
                trim + GRANT_REREAD_COOLDOWN_SECS * 4
            ),
            None,
            "re-padding the same jti must not mint a fresh throttle key"
        );

        // A final refusal must never reach the throttle AT ALL -- the cheap
        // refusals an attacker can provoke must cost nothing. Asserting only
        // that `reread_decision` returns None does NOT test that: reorder it to
        // claim before checking the code and every such assertion still passes
        // while each final refusal burns the global cooldown. So prove the
        // throttle was UNTOUCHED, by claiming at the same `now` afterwards.
        let final_at = trim + GRANT_REREAD_COOLDOWN_SECS * 8;
        for final_code in [
            AttachRefusal::Disabled.code(),
            AttachRefusal::SessionNotLocal.code(),
            AttachRefusal::TerminalMismatch.code(),
            AttachRefusal::GrantExpired.code(),
        ] {
            let frame = serde_json::json!({ "code": final_code, "grant_jti": "final-probe" });
            assert_eq!(reread_decision(&frame, GrantFamily::Attach, final_at), None);
        }
        assert!(
            claim_grant_reread(GrantFamily::Attach, "post-final-probe", final_at),
            "a final refusal must not have spent the cooldown -- a claim at the \
             SAME instant must still succeed"
        );
    }

    /// An unauthorised caller must not learn this device's directory and repo
    /// allowlists. The grant lookup therefore runs BEFORE the two resolutions,
    /// whose refusal bodies echo them — so an unknown jti gets a bare refusal.
    #[test]
    fn an_unknown_grant_refusal_does_not_leak_the_allowlists() {
        let err = admit_terminal_create(
            &empty_grants(),
            &RemoteCreateGrants::new(),
            || AcceptRemoteCreate::Tenant,
            || Some(PAIRED_USER.to_string()),
            targets,
            &create_frame(json!({ "working_dir_key": "wherever" })),
            NOW,
        )
        .expect_err("an unknown jti must be refused");
        assert_eq!(err["code"], "remote_create_grant_unknown");
        assert!(
            err.get("allowed_working_dir_keys").is_none(),
            "a caller with no grant must not enumerate this device's directories: {err}"
        );
        assert!(err.get("allowed_intent_repos").is_none(), "{err}");
    }

    /// A frame with NO `remote` block is the operator-web / mobile path: the
    /// gate returns `None` and the handler keeps its caller-chosen
    /// `working_dir`. This is the arm that must NOT be tightened — doing so
    /// would break every local terminal.
    #[test]
    fn a_local_create_is_untouched() {
        let local = json!({
            "type": "terminal_create",
            "working_dir": "/anywhere/at/all",
            "intent_repo": "qontinui-web",
        });
        let admitted = admit(&local).expect("a local create is never refused here");
        assert!(admitted.is_none(), "a local create resolves nothing");
    }

    /// A malformed block is a block: refused, never read as absent.
    #[test]
    fn a_malformed_remote_block_is_refused() {
        for block in [json!({}), json!({ "grant_jti": "" }), json!(7)] {
            let mut frame = create_frame(json!({}));
            frame["remote"] = block.clone();
            let err = admit(&frame).expect_err("a malformed block must not create");
            assert_eq!(err["code"], "remote_create_grant_required", "{block}");
        }
    }

    // ------------------------------------------------------------------
    // The resolver itself.
    // ------------------------------------------------------------------

    #[test]
    fn resolve_working_dir_tolerates_spelling_but_not_substitution() {
        let targets = targets();
        // A trailing separator and a backslash spelling of a member still
        // resolve — to the TARGET's own string.
        for spelling in [
            "/home/agent/scratch/",
            "  /home/agent/scratch  ",
            "\\home\\agent\\scratch",
        ] {
            assert_eq!(
                resolve_create_working_dir(&targets, None, Some(spelling)),
                Ok(OTHER_ROOT.to_string()),
                "{spelling}"
            );
        }
        // Case is NOT normalized: a differing case is a refusal, because a
        // refusal is the safe answer and a redirect is not.
        assert_eq!(
            resolve_create_working_dir(&targets, None, Some("/home/agent/SCRATCH")),
            Err(CreateRefusal::WorkingDirNotAllowed)
        );
    }

    #[test]
    fn the_key_wins_over_the_path_when_both_are_named() {
        let targets = targets();
        assert_eq!(
            resolve_create_working_dir(&targets, Some("scratch"), Some(TARGET_ROOT)),
            Ok(OTHER_ROOT.to_string())
        );
        assert_eq!(
            resolve_create_working_dir(&targets, Some("nope"), Some(TARGET_ROOT)),
            Err(CreateRefusal::WorkingDirNotAllowed),
            "a bad key is refused rather than falling through to the path"
        );
    }

    #[test]
    fn parse_remote_block_reads_the_kind_and_fails_closed() {
        let kind_of = |v: Value| match parse_remote_block(&v) {
            Some(Ok(block)) => block.kind,
            other => panic!("expected a parsed block, got {other:?}"),
        };
        assert_eq!(
            kind_of(json!({ "remote": { "grant_jti": "j", "kind": "create" } })),
            RemoteGrantKind::Create
        );
        for spelling in [
            json!("attach"),
            json!("CREATE"),
            json!("nonsense"),
            json!(3),
        ] {
            assert_eq!(
                kind_of(json!({ "remote": { "grant_jti": "j", "kind": spelling } })),
                RemoteGrantKind::Attach,
                "{spelling} must read as the NARROWER kind"
            );
        }
        assert_eq!(
            kind_of(json!({ "remote": { "grant_jti": "j" } })),
            RemoteGrantKind::Attach
        );
    }
}

#[cfg(test)]
mod created_reply_tests {
    use super::*;
    use serde_json::json;

    /// `coord_session_id` is a DECLARED top-level field on
    /// `remote_terminal_created`. It is what the source mints the
    /// session-addressed attach grant against, so a create that cannot read it
    /// produces a terminal nobody can drive.
    #[test]
    fn the_declared_top_level_field_is_read() {
        let reply = parse_created(&json!({
            "grant_jti": "g1",
            "terminal_id": "t1",
            "coord_session_id": "sess-top",
            "terminal": {"id": "t1"},
        }))
        .expect("a well-formed created reply parses");
        assert_eq!(reply.coord_session_id.as_deref(), Some("sess-top"));
    }

    /// The id used to ride INSIDE `terminal`, working only because the relay
    /// forwards that object verbatim. A target or relay still on that spelling
    /// must keep working, so both places are read.
    #[test]
    fn the_legacy_spelling_inside_terminal_still_works() {
        for key in ["coordSessionId", "coord_session_id"] {
            let reply = parse_created(&json!({
                "grant_jti": "g1",
                "terminal_id": "t1",
                "terminal": {"id": "t1", key: "sess-legacy"},
            }))
            .expect("parses");
            assert_eq!(
                reply.coord_session_id.as_deref(),
                Some("sess-legacy"),
                "the {key} spelling inside `terminal` must still resolve"
            );
        }
    }

    /// The declared field WINS. Otherwise a stale value left inside `terminal`
    /// by an older target would silently shadow the authoritative one and the
    /// attach would be minted against the wrong session.
    #[test]
    fn the_declared_field_wins_over_a_stale_one_inside_terminal() {
        let reply = parse_created(&json!({
            "grant_jti": "g1",
            "terminal_id": "t1",
            "coord_session_id": "sess-authoritative",
            "terminal": {"id": "t1", "coordSessionId": "sess-stale"},
        }))
        .expect("parses");
        assert_eq!(
            reply.coord_session_id.as_deref(),
            Some("sess-authoritative")
        );
    }

    /// Absent stays ABSENT. "Created but not addressable" is the honest
    /// report; inventing an id sends the source off to attach to a session
    /// that does not exist. Blank and whitespace are absent too — a present
    /// but empty id is not an id.
    #[test]
    fn an_absent_or_blank_coord_session_is_none_never_guessed() {
        for body in [
            json!({"grant_jti": "g1", "terminal_id": "t1", "terminal": {"id": "t1"}}),
            json!({"grant_jti": "g1", "terminal_id": "t1", "coord_session_id": "",
                   "terminal": {"id": "t1"}}),
            json!({"grant_jti": "g1", "terminal_id": "t1", "coord_session_id": "   ",
                   "terminal": {"id": "t1"}}),
        ] {
            let reply = parse_created(&body).expect("parses");
            assert_eq!(
                reply.coord_session_id, None,
                "a missing or blank coord session must not be guessed: {body}"
            );
        }
    }

    /// The `handle_inbound` half of the SOURCE side of a remote create:
    /// `create` sends `remote_terminal_create` and parks a waiter, and the
    /// relay's `remote_terminal_created` — the exact shape qontinui-web's relay
    /// rebuilds, keyed by the request id `create` minted, no `remote` block —
    /// wakes it and clears the slot. The `parse_created` tests above call the
    /// parser directly and never touch the waiter. This does NOT cover the
    /// 2026-09-20 break, which was upstream of here in `handle_relay_command`'s
    /// dispatch match: that arm is pinned by `backend_relay`'s
    /// `every_reply_handle_inbound_knows_passes_both_inbound_gates`.
    #[tokio::test]
    async fn a_relay_created_reply_wakes_the_pending_create() {
        let client = RemoteAttachClient::new();
        // A relay connection holds the pump, as it does in production.
        let mut pump = client.lock_outbound().await;
        let fut = client.create(
            "grant.jwt",
            120,
            40,
            Some("t"),
            None,
            None,
            std::time::Duration::from_secs(5),
        );
        tokio::pin!(fut);
        assert!(futures_util::poll!(fut.as_mut()).is_pending());
        let sent = pump.try_recv().expect("create sent a frame");
        assert_eq!(sent["type"], "remote_terminal_create");
        let rid = sent["request_id"].as_str().unwrap().to_string();

        assert!(client.handle_inbound(
            "remote_terminal_created",
            &json!({
                "type": "remote_terminal_created",
                "request_id": rid,
                "grant_jti": "jti-c1",
                "terminal_id": "t1",
                "terminal": {"id": "t1"},
                "coord_session_id": "5b0e3c8e-6d7a-4b7e-9c11-0f0e7a1d2b3c",
            }),
        ));
        let reply = fut.await.expect("the waiter is woken with the reply");
        assert_eq!(reply.grant_jti, "jti-c1");
        assert_eq!(reply.terminal_id, "t1");
        assert_eq!(
            reply.coord_session_id.as_deref(),
            Some("5b0e3c8e-6d7a-4b7e-9c11-0f0e7a1d2b3c")
        );
        assert!(client.pending_create.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod relay_create_tests {
    //! The UNGATED arm of `terminal_create` — review finding 1, scenario A.
    //!
    //! `terminal_create` reaches this runner only over the backend relay, and
    //! `admit_terminal_create` answers `Ok(None)` for any frame with no
    //! `remote` block, routing it to a path that honoured `working_dir`,
    //! `intent_repo` and `agent_session_id` VERBATIM. So the entire grant gate
    //! was opt-in by a marker the untrusted party stamps: the relay could send
    //! `{"type":"terminal_create","working_dir":"/","intent_repo":"…",
    //! "agent_session_id":"…"}` and get a PTY at `/`, a worktree, and a coord
    //! claim under a named session's owner token.
    //!
    //! [`resolve_relay_create`] is the whole of what that arm may now choose,
    //! and `handle_terminal_create` has no second source for any of the three —
    //! so these tests pin the dispatch's behaviour, not an advisory helper.

    use super::*;
    use serde_json::json;

    const ROOT: &str = "/home/agent/qontinui-root";
    const SCRATCH: &str = "/home/agent/scratch";

    fn targets() -> CreateTargets {
        CreateTargets {
            roots: vec![
                CreateRoot {
                    key: "workspace_root".to_string(),
                    path: ROOT.to_string(),
                },
                CreateRoot {
                    key: "scratch".to_string(),
                    path: SCRATCH.to_string(),
                },
            ],
            repos: vec!["qontinui-runner".to_string()],
        }
    }

    /// **THE discriminating test.** The literal scenario-A frame, with no
    /// `remote` block at all. Against the unfixed code this returned a
    /// `RelayCreate` naming `/`.
    #[test]
    fn a_blockless_relay_frame_may_not_choose_the_directory() {
        for requested in [
            "/",
            "/etc",
            "/home/agent",
            "/home/agent/qontinui-root/secret",
        ] {
            let frame = json!({ "type": "terminal_create", "working_dir": requested });
            let err = resolve_relay_create(&targets(), &frame)
                .expect_err("a frame with no grant may not name any directory it likes");
            assert_eq!(
                err["code"], "remote_create_working_dir_not_allowed",
                "{requested}"
            );
        }
    }

    /// …and it may not take a worktree + coord claim either.
    #[test]
    fn a_blockless_relay_frame_may_not_declare_an_unlisted_intent_repo() {
        let frame = json!({ "type": "terminal_create", "intent_repo": "qontinui-coord" });
        let err = resolve_relay_create(&targets(), &frame).expect_err("not on this device's list");
        assert_eq!(err["code"], "remote_create_intent_repo_not_allowed");

        // With an EMPTY allowlist — the default — nothing is declarable.
        let none = CreateTargets {
            roots: targets().roots,
            repos: vec![],
        };
        assert!(resolve_relay_create(
            &none,
            &json!({ "type": "terminal_create", "intent_repo": "qontinui-runner" })
        )
        .is_err());
    }

    /// Plan 2026-10-10: an edit sibling is requested in the allocate (a
    /// worktree AND a claim), so a blockless frame may declare only repos this
    /// device offers — the same allowlist as `intent_repo`.
    #[test]
    fn a_blockless_relay_frame_may_declare_only_offered_edit_siblings() {
        let ok = resolve_relay_create(
            &targets(),
            &json!({ "type": "terminal_create", "edit_siblings": ["qontinui-runner"] }),
        )
        .expect("an offered repo");
        assert_eq!(ok.edit_siblings, vec!["qontinui-runner".to_string()]);
        let camel = resolve_relay_create(
            &targets(),
            &json!({ "type": "terminal_create", "editSiblings": ["qontinui-runner"] }),
        )
        .expect("camelCase spelling");
        assert_eq!(camel.edit_siblings, vec!["qontinui-runner".to_string()]);

        for bad in [
            json!(["qontinui-schemas"]),
            json!(["../x"]),
            json!([""]),
            json!([3]),
            json!("qontinui-runner"),
        ] {
            let err = resolve_relay_create(
                &targets(),
                &json!({ "type": "terminal_create", "edit_siblings": bad }),
            )
            .expect_err("refused");
            assert_eq!(
                err["code"], "remote_create_edit_sibling_not_allowed",
                "{bad}"
            );
        }

        let none = resolve_relay_create(
            &targets(),
            &json!({ "type": "terminal_create", "edit_siblings": null }),
        )
        .expect("null declares none");
        assert!(none.edit_siblings.is_empty());
        assert!(!frame_declares_edit_siblings(
            &json!({ "edit_siblings": [] })
        ));
        assert!(!frame_declares_edit_siblings(
            &json!({ "edit_siblings": null })
        ));
        assert!(!frame_declares_edit_siblings(&json!({})));
        assert!(frame_declares_edit_siblings(
            &json!({ "editSiblings": ["x"] })
        ));
        assert!(frame_declares_edit_siblings(
            &json!({ "edit_siblings": "x" })
        ));

        // A null snake_case key does not hide a camelCase declaration, and
        // both spellings at once is refused as ambiguous.
        let fallback = resolve_relay_create(
            &targets(),
            &json!({ "edit_siblings": null, "editSiblings": ["qontinui-runner"] }),
        )
        .expect("the non-null spelling is read");
        assert_eq!(fallback.edit_siblings, vec!["qontinui-runner".to_string()]);
        assert!(resolve_relay_create(
            &targets(),
            &json!({ "edit_siblings": [], "editSiblings": ["qontinui-runner"] }),
        )
        .is_err());
        assert!(frame_declares_edit_siblings(
            &json!({ "edit_siblings": null, "editSiblings": ["x"] })
        ));

        // A GRANTED frame (one carrying a `remote` block) that declares edit
        // siblings is refused before the grant gate; anything else passes.
        let granted = json!({
            "remote": { "grant_jti": "j1", "kind": "create" },
            "editSiblings": ["qontinui-runner"],
        });
        let refusal = granted_create_edit_sibling_refusal(&granted).expect("refused");
        assert_eq!(refusal["code"], "remote_create_edit_sibling_not_allowed");
        assert_eq!(refusal["grant_jti"], "j1");
        assert!(granted_create_edit_sibling_refusal(
            &json!({ "remote": { "grant_jti": "j1" }, "edit_siblings": [] })
        )
        .is_none());
        assert!(granted_create_edit_sibling_refusal(
            &json!({ "edit_siblings": ["qontinui-runner"] })
        )
        .is_none());
    }

    /// …and above all it may not name whose claim it takes. This is the field
    /// that made the escalation an IMPERSONATION rather than merely an
    /// over-broad spawn.
    #[test]
    fn a_blockless_relay_frame_never_names_the_claim_owner() {
        let frame = json!({
            "type": "terminal_create",
            "agent_session_id": "0192a1b2-0000-7000-8000-0000000000ff",
        });
        let relay = resolve_relay_create(&targets(), &frame).expect("no dir, no repo — admitted");
        assert_eq!(
            relay.agent_session_id, None,
            "the claim owner token is never chosen by a relay frame"
        );
    }

    /// The mobile arm, which is what this must not break: it sends title, cols
    /// and rows and NO working dir, and gets **the runner's own default** —
    /// `None`, not a directory read out of `remote_create.allowed_working_dirs`.
    ///
    /// Review round 2, finding 2. Round 1 made this arm return
    /// `targets.roots.first()`, which silently relocated every mobile terminal
    /// onto remote-create config it never asked about. A test asserting
    /// `Some(ROOT)` pinned that change without surfacing it as one.
    #[test]
    fn the_mobile_arm_still_works_and_gets_this_runners_own_default() {
        let frame = json!({ "type": "terminal_create", "title": "headless", "cols": 80 });
        let relay = resolve_relay_create(&targets(), &frame).expect("admitted");
        assert_eq!(
            relay.working_dir, None,
            "a frame that names no directory gets the runner's own default, not a configured root"
        );
        assert_eq!(relay.intent_repo, None);
    }

    /// Review round 2, finding 2 — the regression this closes, stated as the
    /// mechanism rather than as the symptom.
    ///
    /// `backend_relay`'s blockless arm derives `intent_repo` from
    /// `working_dir` via `canonical_paths::repo_slug_for_path`, which matches
    /// **any path under** `<workspace-root>/<repo>`. So substituting the first
    /// configured root — which an operator will naturally point at a checkout —
    /// handed every blockless mobile create a worktree allocation and a coord
    /// claim it never asked for, under `QONTINUI_AGENT_WORKTREE_MODE`.
    ///
    /// The predicate: a blockless frame naming nothing must yield a
    /// `working_dir` from which NO repo slug can be derived. `None` is the
    /// only such value, so this fails the moment any root is substituted —
    /// including a root this test never named.
    #[test]
    fn a_blockless_frame_acquires_no_worktree_from_a_directory_it_did_not_name() {
        // A root that IS a checkout under a workspace root, i.e. the
        // configuration the derivation fires on.
        let checkout_targets = CreateTargets {
            roots: vec![CreateRoot {
                key: "runner".to_string(),
                path: format!("{ROOT}/qontinui-runner"),
            }],
            repos: vec![],
        };
        let relay = resolve_relay_create(
            &checkout_targets,
            &json!({ "type": "terminal_create", "title": "t", "cols": 80 }),
        )
        .expect("admitted");

        assert_eq!(relay.intent_repo, None, "the frame declared no repo");
        let derived = relay.working_dir.as_deref().and_then(|wd| {
            crate::agent_worktree::canonical_paths::repo_slug_for_path(std::path::Path::new(wd))
        });
        assert_eq!(
            derived, None,
            "a blockless create that named no directory must not have an intent_repo derived for \
             it — that allocates a worktree and takes a coord claim nobody asked for"
        );
    }

    /// …while a frame that DOES name a directory is still confined to this
    /// device's own roots. The fix above must not have reopened the choice.
    #[test]
    fn a_blockless_frame_still_cannot_choose_a_directory() {
        for dir in [
            "/",
            "/etc",
            "/home/agent",
            "../../",
            "/home/agent/qontinui-root/sub",
        ] {
            let err = resolve_relay_create(
                &targets(),
                &json!({ "type": "terminal_create", "working_dir": dir }),
            )
            .expect_err("a directory this device does not offer");
            assert_eq!(
                err["code"], "remote_create_working_dir_not_allowed",
                "{dir}"
            );
        }
        // An offered one still resolves — to the DEVICE's spelling.
        let relay = resolve_relay_create(
            &targets(),
            &json!({ "type": "terminal_create", "working_dir": ROOT }),
        )
        .expect("an offered root");
        assert_eq!(relay.working_dir.as_deref(), Some(ROOT));
    }

    /// A device offering NO roots keeps the runner's own default for a frame
    /// that names none — the pre-existing behaviour — and refuses one that
    /// names a directory. Without the first half, a box with no resolvable
    /// workspace root would refuse every mobile terminal.
    #[test]
    fn a_device_with_no_roots_defaults_rather_than_refusing_an_unasked_frame() {
        let none = CreateTargets {
            roots: vec![],
            repos: vec![],
        };
        let relay = resolve_relay_create(&none, &json!({ "type": "terminal_create" }))
            .expect("naming nothing is always allowed");
        assert_eq!(relay.working_dir, None, "the runner's own default");

        let err = resolve_relay_create(
            &none,
            &json!({ "type": "terminal_create", "working_dir": "/tmp" }),
        )
        .expect_err("naming one on a device that offers none is refused");
        assert_eq!(err["code"], "remote_create_no_target_directory");
    }

    /// A named KEY resolves to that root's own spelling, same as a remote
    /// create's — so the relay arm is not a second, looser vocabulary.
    #[test]
    fn a_named_key_resolves_to_the_devices_own_spelling() {
        let relay = resolve_relay_create(
            &targets(),
            &json!({ "type": "terminal_create", "working_dir_key": "scratch" }),
        )
        .expect("an offered key");
        assert_eq!(relay.working_dir.as_deref(), Some(SCRATCH));

        assert!(resolve_relay_create(
            &targets(),
            &json!({ "type": "terminal_create", "working_dir_key": "nope" })
        )
        .is_err());
    }

    /// The refusal carries the remedy, so a caller can be told what it MAY ask
    /// for instead of guessing.
    #[test]
    fn a_relay_refusal_names_what_this_device_offers() {
        let err = resolve_relay_create(
            &targets(),
            &json!({ "type": "terminal_create", "working_dir": "/" }),
        )
        .expect_err("refused");
        assert_eq!(
            err["allowed_working_dir_keys"],
            json!(["workspace_root", "scratch"])
        );
        assert_eq!(err["allowed_intent_repos"], json!(["qontinui-runner"]));
    }
}

#[cfg(test)]
mod same_user_dial_tests {
    //! Review finding 6 — the LOCAL half of `accept_remote_create`.
    //!
    //! The dial is three-valued and the target enforced only `off` vs
    //! not-`off`, because `CreateGrant` dropped `source_user_id` entirely. So
    //! an operator narrowing `tenant` -> `same_user` while coord was
    //! unreachable changed nothing this device enforced: coord's column still
    //! said `tenant` and it kept minting, and the target admitted every one.

    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_700_000_000;
    const MINE: &str = "11111111-1111-4111-8111-111111111111";
    const THEIRS: &str = "22222222-2222-4222-8222-222222222222";

    fn targets() -> CreateTargets {
        CreateTargets {
            roots: vec![CreateRoot {
                key: "workspace_root".to_string(),
                path: "/home/agent/qontinui-root".to_string(),
            }],
            repos: vec![],
        }
    }

    fn table(source_user_id: &str) -> RemoteCreateGrants {
        let t = RemoteCreateGrants::new();
        assert!(t.insert(
            CreateGrant {
                grant_jti: "jti-c".to_string(),
                source_device_id: "dev-source".to_string(),
                source_user_id: source_user_id.to_string(),
                expires_at: NOW + 900,
            },
            NOW,
        ));
        t
    }

    fn frame() -> Value {
        json!({
            "type": "terminal_create",
            "remote": {
                "grant_jti": "jti-c",
                "source_device_id": "dev-source",
                "kind": "create",
            },
        })
    }

    fn admit(
        grants: &RemoteCreateGrants,
        pref: AcceptRemoteCreate,
        local: Option<&str>,
    ) -> Result<Option<AdmittedCreate>, Value> {
        let local = local.map(str::to_string);
        admit_terminal_create(
            &RemoteAttachGrants::new(),
            grants,
            move || pref,
            move || local,
            targets,
            &frame(),
            NOW,
        )
    }

    /// **THE discriminating test.** Under `same_user`, a grant minted for
    /// ANOTHER user is refused — and the grant is not burned by the refusal.
    /// Against the unfixed code this was admitted, because the only test the
    /// target ran was `!= Off`.
    #[test]
    fn same_user_refuses_a_grant_minted_for_another_user() {
        let grants = table(THEIRS);
        let err = admit(&grants, AcceptRemoteCreate::SameUser, Some(MINE))
            .expect_err("another user's grant must not spawn here");
        assert_eq!(err["code"], "remote_create_source_user_not_allowed");
        assert!(
            grants.contains("jti-c"),
            "a refusal must not burn someone else's grant"
        );
    }

    /// The same grant IS admitted under `tenant` — which is what makes the
    /// test above about the dial rather than about the grant.
    #[test]
    fn tenant_admits_what_same_user_refuses() {
        assert!(
            admit(&table(THEIRS), AcceptRemoteCreate::Tenant, Some(MINE))
                .expect("tenant admits any user in the tenant")
                .is_some()
        );
    }

    /// The matching case, case-insensitively on the uuid's hex.
    #[test]
    fn same_user_admits_this_devices_own_user() {
        assert!(
            admit(&table(MINE), AcceptRemoteCreate::SameUser, Some(MINE))
                .expect("my own grant")
                .is_some()
        );
        assert!(admit(
            &table(&MINE.to_uppercase()),
            AcceptRemoteCreate::SameUser,
            Some(MINE)
        )
        .expect("hex case is not identity")
        .is_some());
    }

    /// Both unknowns fail CLOSED: a grant whose feed row named no user, and a
    /// device that cannot say which user it is paired to. An unknowable
    /// identity is not a matching one — and `same_user` is precisely the arm an
    /// operator picks when they do not trust the rest of the tenant.
    #[test]
    fn an_unknowable_identity_is_refused_not_skipped() {
        for (label, granted, local) in [
            ("the feed named no user", "", Some(MINE)),
            ("this device is not paired", MINE, None),
            ("neither", "", None),
            ("a blank local id", MINE, Some("   ")),
        ] {
            let err = admit(&table(granted), AcceptRemoteCreate::SameUser, local).expect_err(label);
            assert_eq!(
                err["code"], "remote_create_source_user_not_allowed",
                "{label}"
            );
        }
    }
}

/// The remote-terminal half of the egress switches.
#[cfg(test)]
mod egress_tests {
    use super::*;
    use crate::egress::test_support::pin;
    use crate::egress::{Flow, Level};

    #[test]
    fn a_remote_frame_is_refused_while_the_switch_is_off() {
        let table = RemoteAttachGrants::new();
        let data = json!({"remote": {"grant_jti": "j-1"}, "terminal_id": "t"});
        let _pin = pin(Flow::TerminalStream, Level::Off);
        assert_eq!(
            gate_remote_frame(&table, || AcceptRemoteAttach::Tenant, &data, Some("t"), 0)
                .unwrap_err(),
            AttachRefusal::EgressOff
        );
        // The operator-web path (no `remote` block) is not this gate's: the
        // relay refuses those frames itself.
        assert!(gate_remote_frame(
            &table,
            || AcceptRemoteAttach::Tenant,
            &json!({"terminal_id": "t"}),
            Some("t"),
            0
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn with_the_switch_on_the_grant_decides() {
        let table = RemoteAttachGrants::new();
        let data = json!({"remote": {"grant_jti": "j-1"}, "terminal_id": "t"});
        let _pin = pin(Flow::TerminalStream, Level::On);
        assert_eq!(
            gate_remote_frame(&table, || AcceptRemoteAttach::Tenant, &data, Some("t"), 0)
                .unwrap_err(),
            AttachRefusal::GrantUnknown
        );
    }

    /// Item 9: the target-side gate asks in the tenant of the session on the
    /// terminal the frame names (default scope pinned ON, that tenant OFF).
    #[test]
    fn a_remote_frame_asks_in_the_terminal_sessions_tenant() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        let tenant = Uuid::from_u128(0x7e7a_0003);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _t = fake_session_tenant("t-tenant", crate::egress::SessionScope::Tenant(tenant));
        let table = RemoteAttachGrants::new();
        let data = json!({"remote": {"grant_jti": "j-1"}, "terminal_id": "t-tenant"});
        assert_eq!(
            gate_remote_frame(
                &table,
                || AcceptRemoteAttach::Tenant,
                &data,
                Some("t-tenant"),
                0
            )
            .unwrap_err(),
            AttachRefusal::EgressOff
        );
        // Another terminal: no bound tenant is off, so the grant decides.
        assert_eq!(
            gate_remote_frame(
                &table,
                || AcceptRemoteAttach::Tenant,
                &data,
                Some("t-other"),
                0
            )
            .unwrap_err(),
            AttachRefusal::GrantUnknown
        );
    }

    /// Item 9: `terminal_attach` asks in the tenant of the session on the
    /// terminal the grant resolves to.
    #[test]
    fn an_attach_asks_in_the_resolved_terminals_tenant() {
        use crate::egress::test_support::{fake_session_tenant, pin_for};
        let tenant = Uuid::from_u128(0x7e7a_0004);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _t = fake_session_tenant("t-tenant", crate::egress::SessionScope::Tenant(tenant));
        let table = RemoteAttachGrants::new();
        let session = Uuid::from_u128(0x5e55);
        table.insert(
            AttachGrant {
                grant_jti: "j-t".into(),
                source_device_id: "src-device".into(),
                session_id: session,
                terminal_id: None,
                expires_at: 10_000,
            },
            0,
        );
        let frame = json!({
            "type": "terminal_attach",
            "request_id": "rq",
            "remote": {"grant_jti": "j-t"},
        });
        let err = admit_terminal_attach(
            &table,
            &RemoteCreateReaper::default(),
            || AcceptRemoteAttach::Tenant,
            &frame,
            1,
            |_| Some(("t-tenant".to_string(), ())),
        )
        .unwrap_err();
        assert_eq!(err["code"], AttachRefusal::EgressOff.code(), "{err}");
    }

    /// Plan 2027-01-02-text-from-a-terminal-leaves-only-while-its-output-may,
    /// Phase 3: the attach request as the web backend sends it (no terminal id
    /// at its top level) is judged by the tenant the pane is registered under,
    /// on and off, while the device default and the other tenant say the
    /// opposite and the pane's stored record names no tenant.
    #[test]
    fn an_attach_follows_the_tenant_its_pane_is_registered_under() {
        use crate::egress::test_support::{pin_for, Panes};
        let panes = Panes::new();
        let row = panes.open("t-b", Some(Panes::B), None);
        let attached = || {
            let grants = RemoteAttachGrants::new();
            grants.insert(
                AttachGrant {
                    grant_jti: "j".into(),
                    source_device_id: "src".into(),
                    session_id: row,
                    terminal_id: None,
                    expires_at: 10_000,
                },
                0,
            );
            admit_terminal_attach(
                &grants,
                &RemoteCreateReaper::default(),
                || AcceptRemoteAttach::Tenant,
                &json!({
                    "type": "terminal_attach",
                    "request_id": "rq",
                    "remote": {"grant_jti": "j"},
                }),
                1,
                |id| (id == row).then(|| ("t-b".to_string(), ())),
            )
            .map(|_| ())
            .map_err(|frame| frame["code"].clone())
        };
        for (a, b) in [(Level::On, Level::Off), (Level::Off, Level::On)] {
            let _default = pin(Flow::TerminalStream, a);
            let _a = pin_for(Flow::TerminalStream, Panes::A, a);
            let _b = pin_for(Flow::TerminalStream, Panes::B, b);
            let expected = if b == Level::On {
                Ok(())
            } else {
                Err(AttachRefusal::EgressOff.code().into())
            };
            assert_eq!(attached(), expected, "the pane's tenant says {b:?}");
        }
    }

    /// M3: the source side of an attach (no local session) and a remote frame
    /// naming no terminal are judged by the strictest bound tenant.
    #[tokio::test]
    async fn unattributable_remote_attach_takes_the_strictest_bound_tenant() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        let tenant = Uuid::from_u128(0x7e7a_000a);
        let _on = pin(Flow::TerminalStream, Level::On);
        let _off = pin_for(Flow::TerminalStream, tenant, Level::Off);
        let _bound = fake_bound_tenants(vec![tenant]);
        let err = RemoteAttachClient::new()
            .attach("grant", 80, 24, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err.code, "egress_off");
        let table = RemoteAttachGrants::new();
        let data = json!({"remote": {"grant_jti": "j-1"}});
        assert_eq!(
            gate_remote_frame(&table, || AcceptRemoteAttach::Tenant, &data, None, 0).unwrap_err(),
            AttachRefusal::EgressOff
        );
    }

    #[tokio::test]
    async fn the_source_role_opens_no_attach_while_the_switch_is_off() {
        let client = RemoteAttachClient::new();
        let _pin = pin(Flow::TerminalStream, Level::Off);
        let err = client
            .attach("grant", 80, 24, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err.code, "egress_off");
        let err = client
            .create("grant", 80, 24, None, None, None, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err.code, "egress_off");
    }
}

#[cfg(test)]
mod create_grant_end_tests {
    //! Plan `2026-09-23-remote-create-residuals-after-coord-registration-confirm`,
    //! Phase 2: a create grant closes the one terminal it created, before anyone
    //! attaches, and nothing else. Every refusal asserts the code AND that the
    //! grant still admits the rightful frame, because "refused and untouched" is
    //! the property: the verdict decides whether the driver ever runs.

    use super::*;
    use crate::mcp::remote_create_reaper::RemoteCreateReaper;
    use serde_json::json;

    const NOW: u64 = 1_700_000_000;
    const JTI: &str = "jti-create-1";
    const SOURCE: &str = "dev-source";
    const TERMINAL: &str = "term-created";
    const USER: &str = "11111111-1111-4111-8111-111111111111";
    const OTHER_USER: &str = "22222222-2222-4222-8222-222222222222";

    fn spent_table_for_user(user: &str, bound: Option<&str>) -> RemoteCreateGrants {
        let table = RemoteCreateGrants::new();
        assert!(table.insert(
            CreateGrant {
                grant_jti: JTI.to_string(),
                source_device_id: SOURCE.to_string(),
                source_user_id: user.to_string(),
                expires_at: NOW + 900,
            },
            NOW,
        ));
        table.consume(JTI, Some(SOURCE), NOW).expect("spend");
        if let Some(terminal) = bound {
            assert!(table.bind_spent_terminal(JTI, terminal));
        }
        table
    }

    fn spent_table() -> RemoteCreateGrants {
        spent_table_for_user(USER, Some(TERMINAL))
    }

    /// A reaper holding `TERMINAL` armed and never attached — the state a remote
    /// create leaves behind until a source attaches.
    fn armed() -> RemoteCreateReaper {
        let reaper = RemoteCreateReaper::new(Duration::from_secs(1200));
        reaper.arm(TERMINAL, None, tokio::time::Instant::now());
        reaper
    }

    fn frame() -> Value {
        json!({
            "type": "terminal_end",
            "request_id": "req-1",
            "force": true,
            "terminal_id": TERMINAL,
            "remote": { "source_device_id": SOURCE, "grant_jti": JTI, "kind": "create" },
        })
    }

    /// [`admit_create_grant_end`] with the claim dropped on the spot, answering
    /// the admitted terminal: for the tests about WHETHER a close is admitted.
    /// The tests about what an admitted close holds use [`end`] below.
    #[allow(clippy::too_many_arguments)]
    fn admit_with<P, U>(
        attach_grants: &RemoteAttachGrants,
        create_grants: &RemoteCreateGrants,
        reaper: &RemoteCreateReaper,
        preference: P,
        local_user_id: U,
        data: &Value,
        now: u64,
    ) -> Result<(RemoteBlock, String), Value>
    where
        P: FnOnce() -> AcceptRemoteCreate,
        U: FnOnce() -> Option<String>,
    {
        admit_create_grant_end(
            attach_grants,
            create_grants,
            reaper,
            preference,
            local_user_id,
            data,
            now,
        )
        .map(|(block, claim)| (block, claim.terminal_id().to_string()))
    }

    fn admit(table: &RemoteCreateGrants, data: &Value) -> Result<(RemoteBlock, String), Value> {
        admit_with(
            &RemoteAttachGrants::new(),
            table,
            &armed(),
            || AcceptRemoteCreate::Tenant,
            || Some(USER.to_string()),
            data,
            NOW,
        )
    }

    fn assert_refused<T: std::fmt::Debug>(result: Result<T, Value>, code: &str, why: &str) {
        let frame = result.expect_err(why);
        assert_eq!(frame["type"], "error", "{why}");
        assert_eq!(frame["code"], code, "{why}");
        assert_eq!(
            frame["request_id"], "req-1",
            "{why}: the source correlates on this"
        );
        assert!(frame.get("terminal_id").is_none(), "{why}");
    }

    #[test]
    fn a_close_under_the_matching_jti_is_admitted_with_the_tombstones_terminal() {
        let table = spent_table();
        let (block, terminal) = admit(&table, &frame()).expect("admitted");
        assert_eq!(terminal, TERMINAL);
        assert_eq!(block.grant_jti, JTI);
        assert_eq!(block.kind, RemoteGrantKind::Create);
        // It consumes nothing: a retry after an `unknown` reply is admitted too.
        assert!(admit(&table, &frame()).is_ok());
    }

    #[test]
    fn a_different_create_jti_is_refused() {
        let mut other = frame();
        other["remote"]["grant_jti"] = json!("jti-create-2");
        let table = spent_table();
        assert_refused(
            admit(&table, &other),
            "remote_create_grant_unknown",
            "other jti",
        );
        assert!(admit(&table, &frame()).is_ok());
    }

    #[test]
    fn an_expired_tombstone_is_refused() {
        let table = spent_table();
        let result = admit_with(
            &RemoteAttachGrants::new(),
            &table,
            &armed(),
            || AcceptRemoteCreate::Tenant,
            || None,
            &frame(),
            NOW + 900,
        );
        assert_refused(result, "remote_create_grant_unknown", "expired");
    }

    #[test]
    fn a_different_source_device_is_refused_as_unknown() {
        let mut other = frame();
        other["remote"]["source_device_id"] = json!("dev-elsewhere");
        let table = spent_table();
        assert_refused(
            admit(&table, &other),
            "remote_create_grant_unknown",
            "wrong source",
        );
        assert!(admit(&table, &frame()).is_ok());
    }

    /// REQUIRED, not "checked when offered": the relay stamps this field, so an
    /// opt-out rule would be opt-out by the party this check defends against.
    #[test]
    fn an_absent_or_blank_source_device_is_refused() {
        let table = spent_table();
        for strip in [json!(null), json!(""), json!("   ")] {
            let mut other = frame();
            other["remote"]["source_device_id"] = strip.clone();
            assert_refused(
                admit(&table, &other),
                "remote_create_grant_unknown",
                "no source",
            );
        }
        let mut absent = frame();
        absent["remote"]
            .as_object_mut()
            .unwrap()
            .remove("source_device_id");
        assert_refused(
            admit(&table, &absent),
            "remote_create_grant_unknown",
            "absent source",
        );
        assert!(admit(&table, &frame()).is_ok());
    }

    #[test]
    fn a_tombstone_naming_no_source_refuses_rather_than_skips() {
        let table = RemoteCreateGrants::new();
        table.mark_spent(
            &CreateGrant {
                grant_jti: JTI.to_string(),
                source_device_id: "  ".to_string(),
                source_user_id: USER.to_string(),
                expires_at: NOW + 900,
            },
            NOW,
        );
        assert!(table.bind_spent_terminal(JTI, TERMINAL));
        assert_refused(
            admit(&table, &frame()),
            "remote_create_grant_unknown",
            "no row source",
        );
    }

    #[test]
    fn a_terminal_other_than_the_one_this_jti_created_is_refused() {
        let table = spent_table();
        let mut top = frame();
        top["terminal_id"] = json!("term-someone-elses");
        assert_refused(
            admit(&table, &top),
            "remote_create_close_terminal_mismatch",
            "top",
        );
        let mut block = frame();
        block["remote"]["terminal_id"] = json!("term-someone-elses");
        assert_refused(
            admit(&table, &block),
            "remote_create_close_terminal_mismatch",
            "block",
        );
        let mut agreeing = frame();
        agreeing["remote"]["terminal_id"] = json!(TERMINAL);
        assert!(admit(&table, &agreeing).is_ok());
    }

    #[test]
    fn a_missing_terminal_id_is_refused() {
        let table = spent_table();
        let mut other = frame();
        other.as_object_mut().unwrap().remove("terminal_id");
        assert_refused(
            admit(&table, &other),
            "remote_create_close_terminal_mismatch",
            "missing",
        );
        // The block's own copy does not stand in for the required one.
        other["remote"]["terminal_id"] = json!(TERMINAL);
        assert_refused(
            admit(&table, &other),
            "remote_create_close_terminal_mismatch",
            "block only",
        );
    }

    fn attach_table() -> RemoteAttachGrants {
        let attach = RemoteAttachGrants::new();
        assert!(attach.insert(
            AttachGrant {
                grant_jti: "jti-attach".to_string(),
                session_id: Uuid::nil(),
                source_device_id: SOURCE.to_string(),
                terminal_id: None,
                expires_at: NOW + 900,
            },
            NOW,
        ));
        attach
    }

    /// An attach grant, whether labelled as one or forged into a create block,
    /// buys no close here: this path only ever honours a spent create grant.
    #[test]
    fn an_attach_grant_for_another_session_is_refused() {
        let attach = attach_table();
        let table = spent_table();
        let run = |data: &Value| {
            admit_with(
                &attach,
                &table,
                &armed(),
                || AcceptRemoteCreate::Tenant,
                || None,
                data,
                NOW,
            )
        };
        let mut labelled = frame();
        labelled["remote"] = json!({ "source_device_id": SOURCE, "grant_jti": "jti-attach" });
        assert_refused(
            run(&labelled),
            "remote_create_grant_required",
            "attach kind",
        );
        let mut forged = frame();
        forged["remote"]["grant_jti"] = json!("jti-attach");
        assert_refused(run(&forged), "remote_create_grant_required", "forged kind");
    }

    #[test]
    fn an_absent_or_malformed_block_is_refused() {
        let table = spent_table();
        let mut none = frame();
        none.as_object_mut().unwrap().remove("remote");
        assert_refused(
            admit(&table, &none),
            "remote_create_grant_required",
            "no block",
        );
        let mut malformed = frame();
        malformed["remote"] = json!({ "grant_jti": "", "kind": "create" });
        assert_refused(
            admit(&table, &malformed),
            "remote_create_grant_required",
            "malformed",
        );
    }

    #[test]
    fn a_spent_grant_whose_terminal_never_bound_is_refused() {
        let table = spent_table_for_user(USER, None);
        assert_refused(
            admit(&table, &frame()),
            "remote_create_grant_unknown",
            "unbound",
        );
    }

    /// Retention guard: deleting the ever-attached refusal fails this.
    #[test]
    fn an_ever_attached_terminal_is_refused() {
        let table = spent_table();
        let reaper = armed();
        reaper.mark_attached(TERMINAL, tokio::time::Instant::now());
        let result = admit_with(
            &RemoteAttachGrants::new(),
            &table,
            &reaper,
            || AcceptRemoteCreate::Tenant,
            || None,
            &frame(),
            NOW,
        );
        assert_refused(result, "remote_create_close_attached", "ever attached");
        assert!(
            !reaper.is_closing_under_create(TERMINAL),
            "refusal marks nothing"
        );
    }

    /// The real reaper as the read: an armed never-attached terminal may close;
    /// the same terminal once attached, or disarmed, or never armed may not.
    #[test]
    fn the_reapers_read_decides_the_ever_attached_refusal() {
        let reaper = RemoteCreateReaper::new(Duration::from_secs(1200));
        let t0 = tokio::time::Instant::now();
        let table = spent_table();
        let run = |reaper: &RemoteCreateReaper| {
            admit_with(
                &RemoteAttachGrants::new(),
                &table,
                reaper,
                || AcceptRemoteCreate::Tenant,
                || None,
                &frame(),
                NOW,
            )
        };
        assert_refused(run(&reaper), "remote_create_close_attached", "no row");
        reaper.arm(TERMINAL, None, t0);
        assert!(run(&reaper).is_ok(), "armed and never attached");
        // That claim was dropped with the result, so an attach may now bind.
        assert!(!reaper.is_closing_under_create(TERMINAL));
        reaper.mark_attached(TERMINAL, t0);
        assert_refused(run(&reaper), "remote_create_close_attached", "attached");
        assert!(reaper.take_due(t0 + Duration::from_secs(1300)).is_empty());
        assert_refused(run(&reaper), "remote_create_close_attached", "disarmed");
    }

    /// Belt to the reaper's flag: a live binding that did not go through the
    /// reaper (an armed, never-marked row) still refuses.
    #[test]
    fn a_grant_currently_bound_to_the_terminal_is_refused() {
        let attach = attach_table();
        assert!(attach.bind("jti-attach", TERMINAL));
        let table = spent_table();
        let reaper = armed();
        let result = admit_with(
            &attach,
            &table,
            &reaper,
            || AcceptRemoteCreate::Tenant,
            || None,
            &frame(),
            NOW,
        );
        assert_refused(result, "remote_create_close_attached", "bound now");
        assert!(!reaper.is_closing_under_create(TERMINAL));
    }

    // ---- review finding 1: admission and the close are atomic against an attach ----

    fn attach_frame_for_session() -> Value {
        json!({
            "type": "terminal_attach",
            "request_id": "att-1",
            "remote": { "source_device_id": SOURCE, "grant_jti": "jti-attach" },
        })
    }

    fn attach(
        grants: &RemoteAttachGrants,
        reaper: &RemoteCreateReaper,
    ) -> Result<(RemoteBlock, AttachGrant, String, ()), Value> {
        admit_terminal_attach(
            grants,
            reaper,
            || AcceptRemoteAttach::Tenant,
            &attach_frame_for_session(),
            NOW,
            |_session| Some((TERMINAL.to_string(), ())),
        )
    }

    fn end<'r>(
        grants: &RemoteAttachGrants,
        table: &RemoteCreateGrants,
        reaper: &'r RemoteCreateReaper,
    ) -> Result<(RemoteBlock, CreateCloseClaim<'r>), Value> {
        admit_create_grant_end(
            grants,
            table,
            reaper,
            || AcceptRemoteCreate::Tenant,
            || None,
            &frame(),
            NOW,
        )
    }

    /// End first: once the create grant's close is ADMITTED, the attach that
    /// arrives before the close runs is refused `attach_terminal_closing`, binds
    /// nothing, and marks nothing — so the close that follows kills no attached
    /// terminal. The same real tables both handlers use.
    #[test]
    fn an_attach_after_the_close_is_admitted_is_refused_and_binds_nothing() {
        let grants = attach_table();
        let table = spent_table();
        let reaper = armed();

        let (_, claim) = end(&grants, &table, &reaper).expect("close admitted");
        assert_eq!(claim.terminal_id(), TERMINAL);
        assert!(reaper.is_closing_under_create(TERMINAL));

        let refused = attach(&grants, &reaper).expect_err("the attach loses");
        assert_eq!(refused["type"], "error");
        assert_eq!(refused["code"], "attach_terminal_closing");
        assert_eq!(
            grants.get("jti-attach").and_then(|g| g.terminal_id),
            None,
            "the losing attach bound nothing"
        );
        assert!(
            !reaper.was_ever_attached(TERMINAL),
            "the losing attach marked nothing"
        );
        // A retry of the admitted close is still admitted, and counted apart.
        let retry = end(&grants, &table, &reaper).expect("retry admitted");
        assert_eq!(reaper.create_closes_in_flight(TERMINAL), 2);
        drop(retry);
        assert!(
            reaper.is_closing_under_create(TERMINAL),
            "the first is still in flight"
        );

        // The close ending without closing it (dropped unsettled) ends the
        // claim: the terminal is attachable again, and from then on the create
        // grant cannot close it.
        drop(claim);
        assert_eq!(reaper.create_closes_in_flight(TERMINAL), 0);
        attach(&grants, &reaper).expect("attachable once no close is in flight");
        assert_refused(
            end(&grants, &table, &reaper),
            "remote_create_close_attached",
            "attached after release",
        );
    }

    /// Attach first: the bind and the ever-attached mark land together, so the
    /// create grant's close that follows is refused `remote_create_close_attached`
    /// and leaves no closing mark behind.
    #[test]
    fn a_close_after_an_attach_bound_is_refused() {
        let grants = attach_table();
        let table = spent_table();
        let reaper = armed();

        let (_, _, bound, ()) = attach(&grants, &reaper).expect("attach admitted");
        assert_eq!(bound, TERMINAL);
        assert!(reaper.was_ever_attached(TERMINAL), "marked with the bind");
        assert_eq!(
            grants
                .get("jti-attach")
                .and_then(|g| g.terminal_id)
                .as_deref(),
            Some(TERMINAL)
        );

        assert_refused(
            end(&grants, &table, &reaper),
            "remote_create_close_attached",
            "the end loses",
        );
        assert!(!reaper.is_closing_under_create(TERMINAL));
        // And a re-attach of the owned terminal is unaffected.
        assert!(attach(&grants, &reaper).is_ok());
    }

    /// The two sides really are serialised by ONE lock: the claim runs its
    /// attach-table read while holding the reaper's lock, so a bind racing it
    /// from another thread is decided strictly before or strictly after. Run
    /// many rounds; every round must end in exactly one winner, never both.
    #[test]
    fn concurrent_close_and_attach_never_both_win() {
        for round in 0..200 {
            let grants = std::sync::Arc::new(attach_table());
            let table = std::sync::Arc::new(spent_table());
            let reaper = std::sync::Arc::new(armed());
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let closer = {
                let (grants, table, reaper, barrier) = (
                    grants.clone(),
                    table.clone(),
                    reaper.clone(),
                    barrier.clone(),
                );
                std::thread::spawn(move || {
                    barrier.wait();
                    match end(&grants, &table, &reaper) {
                        // As if the close then ended the terminal: sticky.
                        Ok((_, claim)) => {
                            claim.settle(true);
                            true
                        }
                        Err(_) => false,
                    }
                })
            };
            let attacher = {
                let (grants, reaper, barrier) = (grants.clone(), reaper.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    attach(&grants, &reaper).is_ok()
                })
            };
            let closed = closer.join().unwrap();
            let attached = attacher.join().unwrap();
            assert!(
                closed ^ attached,
                "round {round}: closed={closed} attached={attached}"
            );
            assert_eq!(reaper.is_closing_under_create(TERMINAL), closed);
            assert_eq!(reaper.was_ever_attached(TERMINAL), attached);
        }
    }

    // ---- review finding 3: an unreadable attach table refuses the close ----

    #[test]
    fn a_poisoned_attach_table_refuses_the_close_and_marks_nothing() {
        let grants = attach_table();
        grants.poison_for_test();
        assert!(grants.try_contains("jti-attach").is_err());
        assert!(grants.try_any_bound_to(TERMINAL, NOW).is_err());
        // The infallible reads still answer as before for their other callers.
        assert!(!grants.contains("jti-attach"));
        assert!(grants.grants_bound_to(TERMINAL, NOW).is_empty());

        let table = spent_table();
        let reaper = armed();
        assert_refused(
            end(&grants, &table, &reaper),
            "remote_create_grant_unknown",
            "poisoned attach table",
        );
        assert!(!reaper.is_closing_under_create(TERMINAL));
    }

    /// The bound-read half alone: an unreadable live-binding read refuses
    /// `remote_create_close_attached` even with an armed, never-attached row.
    #[test]
    fn an_unreadable_binding_read_refuses_the_claim() {
        let reaper = armed();
        assert!(reaper.claim_create_close(TERMINAL, || Err(())).is_none());
        assert!(reaper.claim_create_close(TERMINAL, || Ok(true)).is_none());
        assert!(!reaper.is_closing_under_create(TERMINAL));
        let claim = reaper.claim_create_close(TERMINAL, || Ok(false));
        assert!(claim.is_some());
        assert!(reaper.is_closing_under_create(TERMINAL));
    }

    // ---- re-review findings 1a/1b/1c: the in-flight count ----

    fn verdict(outcome: EndOutcome, reason: &str) -> EndVerdict {
        EndVerdict::new(outcome, None, Some(reason.to_string()))
    }

    /// 1a. An attach-grant end E holds the terminal's single-flight slot. A
    /// create close C is admitted, is refused `end_already_running` by the REAL
    /// single-flight, and E then fails. Nothing is left to clear a mark, so the
    /// count must already be back to zero: a later attach is admitted.
    #[tokio::test]
    async fn a_create_close_refused_already_running_strands_nothing() {
        let grants = attach_table();
        let table = spent_table();
        let reaper = armed();
        let slots = EndSlots::default();

        let e_slot = slots.try_acquire(TERMINAL).expect("E holds the slot");
        let (_, claim) = end(&grants, &table, &reaper).expect("C admitted");
        assert!(reaper.is_closing_under_create(TERMINAL));
        let c = crate::mcp::remote_create_reaper::run_create_close(claim, || {
            // Were C's driver to run, it would answer `ended`: the `refused`
            // below is the proof it did not.
            single_flight_end(&slots, TERMINAL, || async {
                verdict(EndOutcome::Ended, "C drove while E held the slot")
            })
        })
        .await;
        assert_eq!(c.outcome, EndOutcome::Refused);
        assert!(c
            .reason
            .as_deref()
            .unwrap()
            .starts_with(END_ALREADY_RUNNING));
        assert_eq!(reaper.create_closes_in_flight(TERMINAL), 0);

        // E fails (e.g. no_close_authority) and frees its slot without ever
        // touching the reaper.
        drop(e_slot);
        assert!(!reaper.is_closing_under_create(TERMINAL));
        attach(&grants, &reaper).expect("a later attach is admitted");
    }

    /// 1b. Two admitted create closes: A answers `still_running` while B has
    /// not run yet. A's outcome must not reopen the terminal under B: an attach
    /// is still refused until B finishes, and B's `ended` makes it permanent.
    #[tokio::test]
    async fn one_closes_outcome_does_not_reopen_the_terminal_under_another() {
        use crate::mcp::remote_create_reaper::run_create_close;
        let grants = attach_table();
        let table = spent_table();
        let reaper = armed();

        let (_, a) = end(&grants, &table, &reaper).expect("A admitted");
        let (_, b) = end(&grants, &table, &reaper).expect("B admitted");
        assert_eq!(reaper.create_closes_in_flight(TERMINAL), 2);

        let a = run_create_close(a, || async {
            verdict(EndOutcome::StillRunning, "exit_stuck")
        })
        .await;
        assert_eq!(a.outcome, EndOutcome::StillRunning);
        assert_eq!(reaper.create_closes_in_flight(TERMINAL), 1);
        let refused = attach(&grants, &reaper).expect_err("B is still in flight");
        assert_eq!(refused["code"], "attach_terminal_closing");
        assert_eq!(grants.get("jti-attach").and_then(|g| g.terminal_id), None);

        let b = run_create_close(b, || async { verdict(EndOutcome::Ended, "force") }).await;
        assert_eq!(b.outcome, EndOutcome::Ended);
        assert_eq!(reaper.create_closes_in_flight(TERMINAL), 0);
        assert!(reaper.is_closing_under_create(TERMINAL), "closed is sticky");
        let refused = attach(&grants, &reaper).expect_err("closed for good");
        assert_eq!(refused["code"], "attach_terminal_closing");
    }

    /// Only `ended` and `not_found` are sticky; every other outcome just ends
    /// the claim, `unknown` and a non-already-running refusal included.
    #[tokio::test]
    async fn only_ended_and_not_found_close_the_terminal_for_good() {
        use crate::mcp::remote_create_reaper::run_create_close;
        for (outcome, sticky) in [
            (EndOutcome::Ended, true),
            (EndOutcome::NotFound, true),
            (EndOutcome::Unknown, false),
            (EndOutcome::Refused, false),
            (EndOutcome::StillRunning, false),
        ] {
            let grants = attach_table();
            let table = spent_table();
            let reaper = armed();
            let (_, claim) = end(&grants, &table, &reaper).expect("admitted");
            run_create_close(claim, || async { verdict(outcome, "x") }).await;
            assert_eq!(reaper.create_closes_in_flight(TERMINAL), 0, "{outcome:?}");
            assert_eq!(
                reaper.is_closing_under_create(TERMINAL),
                sticky,
                "{outcome:?}"
            );
            assert_eq!(attach(&grants, &reaper).is_ok(), !sticky, "{outcome:?}");
        }
    }

    /// 1c. A close whose task is cancelled mid-drive (its future dropped while
    /// the driver is still pending) still decrements the count.
    #[tokio::test]
    async fn a_cancelled_close_decrements_the_count() {
        use crate::mcp::remote_create_reaper::run_create_close;
        let grants = attach_table();
        let table = spent_table();
        let reaper = armed();

        let (_, claim) = end(&grants, &table, &reaper).expect("admitted");
        let drive = run_create_close(claim, std::future::pending::<EndVerdict>);
        let cancelled = tokio::time::timeout(Duration::from_millis(20), drive).await;
        assert!(cancelled.is_err(), "the driver never answered");
        assert_eq!(reaper.create_closes_in_flight(TERMINAL), 0);
        assert!(!reaper.is_closing_under_create(TERMINAL));
        attach(&grants, &reaper).expect("attachable after the cancelled close");

        // And a claim dropped with no close at all (a panic before the driver).
        let grants = attach_table();
        let reaper = armed();
        let (_, claim) = end(&grants, &table, &reaper).expect("admitted");
        drop(claim);
        assert_eq!(reaper.create_closes_in_flight(TERMINAL), 0);
    }

    #[test]
    fn the_dial_off_refuses_before_any_table_is_read() {
        let table = spent_table();
        let reaper = armed();
        let result = admit_with(
            &RemoteAttachGrants::new(),
            &table,
            &reaper,
            || AcceptRemoteCreate::Off,
            || panic!("the user is not read when the dial is off"),
            &frame(),
            NOW,
        );
        assert_refused(result, "remote_create_disabled", "dial off");
        assert!(
            !reaper.is_closing_under_create(TERMINAL),
            "a refusal before the claim marks nothing"
        );
    }

    #[test]
    fn same_user_fails_closed_on_every_mismatch_and_unknown() {
        let run = |granted: &str, local: Option<&str>| {
            let table = spent_table_for_user(granted, Some(TERMINAL));
            let local = local.map(str::to_string);
            admit_with(
                &RemoteAttachGrants::new(),
                &table,
                &armed(),
                || AcceptRemoteCreate::SameUser,
                move || local,
                &frame(),
                NOW,
            )
        };
        for (granted, local) in [
            (OTHER_USER, Some(USER)),
            ("", Some(USER)),
            (USER, None),
            (USER, Some("  ")),
        ] {
            assert_refused(
                run(granted, local),
                "remote_create_source_user_not_allowed",
                "same_user",
            );
        }
        assert!(run(USER, Some(USER)).is_ok());
    }

    #[test]
    fn a_zero_clock_is_refused() {
        let table = spent_table();
        let result = admit_with(
            &RemoteAttachGrants::new(),
            &table,
            &armed(),
            || AcceptRemoteCreate::Tenant,
            || None,
            &frame(),
            0,
        );
        assert_refused(result, "remote_create_grant_unknown", "zero clock");
        assert!(table.spent_for_close(JTI, Some(SOURCE), 0).is_none());
    }

    /// Retention guard: the bind is what makes a close admissible, and the first
    /// terminal bound is the only one that ever can be.
    #[test]
    fn the_tombstone_keeps_the_first_terminal_bound() {
        let table = spent_table_for_user(USER, None);
        assert!(table.bind_spent_terminal(JTI, TERMINAL));
        assert!(table.bind_spent_terminal(JTI, TERMINAL), "idempotent");
        assert!(!table.bind_spent_terminal(JTI, "term-second"));
        let tombstone = table.spent_for_close(JTI, Some(SOURCE), NOW).unwrap();
        assert_eq!(tombstone.terminal_id.as_deref(), Some(TERMINAL));
        assert_eq!(tombstone.source_user_id, USER);
        assert!(!table.bind_spent_terminal("jti-never-spent", TERMINAL));
    }

    /// Widening the tombstone left its first job alone: a spent jti still cannot
    /// be re-recorded by the feed, bound or not, until it expires.
    #[test]
    fn a_bound_tombstone_still_refuses_resurrection_and_purges_at_expiry() {
        let table = spent_table();
        let again = CreateGrant {
            grant_jti: JTI.to_string(),
            source_device_id: SOURCE.to_string(),
            source_user_id: USER.to_string(),
            expires_at: NOW + 900,
        };
        assert!(!table.insert(again, NOW));
        assert_eq!(table.spent_len(NOW), 1);
        table.purge_expired(NOW + 900);
        assert_eq!(table.spent_len(NOW), 0);
    }

    #[tokio::test]
    async fn the_create_grant_end_frame_carries_the_contract_fields() {
        let client = Arc::new(RemoteAttachClient::new());
        let mut pump = client.lock_outbound().await;
        let c = client.clone();
        let task = tokio::spawn(async move {
            c.end(
                EndGrant::Create {
                    grant: "create-jwt",
                    terminal_id: TERMINAL,
                },
                true,
                Duration::from_secs(5),
            )
            .await
        });
        let sent = pump.recv().await.expect("frame sent");
        let keys: std::collections::BTreeSet<_> = sent
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from([
                "create_grant",
                "force",
                "request_id",
                "terminal_id",
                "type"
            ])
        );
        assert_eq!(sent["type"], "remote_terminal_end");
        assert_eq!(sent["create_grant"], "create-jwt");
        assert_eq!(sent["terminal_id"], TERMINAL);
        assert_eq!(sent["force"], true);
        assert!(client.handle_inbound(
            "remote_terminal_ended",
            &json!({
                "type": "remote_terminal_ended",
                "request_id": sent["request_id"],
                "session_id": null,
                "terminal_id": TERMINAL,
                "outcome": "ended",
                "via": "force",
            }),
        ));
        let reply = task.await.unwrap();
        assert_eq!(reply.outcome, EndOutcome::Ended);
        assert_eq!(reply.session_id, None);
    }

    /// The two new codes reach the source's waiter as `refused`, code first, on
    /// the frame the relay translates a target refusal to. They do not join
    /// [`END_FORWARDED_UNANSWERED_CODES`], which would read them as `unknown`.
    #[tokio::test]
    async fn the_new_refusal_codes_land_as_refused_with_the_code_as_reason() {
        for refusal in [
            CreateRefusal::CloseAttached,
            CreateRefusal::CloseTerminalMismatch,
        ] {
            let client = Arc::new(RemoteAttachClient::new());
            let mut pump = client.lock_outbound().await;
            let c = client.clone();
            let task = tokio::spawn(async move {
                c.end(
                    EndGrant::Create {
                        grant: "g",
                        terminal_id: TERMINAL,
                    },
                    true,
                    Duration::from_secs(5),
                )
                .await
            });
            let sent = pump.recv().await.expect("frame sent");
            assert!(client.handle_inbound(
                "remote_terminal_error",
                &json!({
                    "type": "remote_terminal_error",
                    "request_id": sent["request_id"],
                    "code": refusal.code(),
                    "message": refusal.message(),
                }),
            ));
            let reply = task.await.unwrap();
            assert_eq!(reply.outcome, EndOutcome::Refused);
            assert!(reply.reason.unwrap().starts_with(refusal.code()));
        }
    }

    #[test]
    fn a_not_found_end_frame_may_carry_no_session() {
        let verdict = EndVerdict::new(EndOutcome::NotFound, None, Some("gone".to_string()));
        let reply = terminal_ended_frame(&frame(), None, Some(TERMINAL), &verdict);
        assert_eq!(reply["type"], "terminal_ended");
        assert_eq!(reply["session_id"], Value::Null);
        assert_eq!(reply["terminal_id"], TERMINAL);
        assert_eq!(reply["outcome"], "not_found");
        assert_eq!(reply["grant_jti"], JTI);
    }
}
