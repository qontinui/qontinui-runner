//! The transcript watcher binds EVERY transcript it sees to a coord session.
//! Plan `2026-10-06-closed-sessions-whose-work-is-unfinished-are-found-fleet-wide-and-resumed`
//! Phase 1.
//!
//! ## Why
//!
//! The tailer only emits for sessions the registrar's in-memory R4 index maps.
//! Only the `claude --resume` sniffer and `POST /sessions/transcript-bind`
//! wrote to that index, so on merytshost 1 of 30 transcripts was tailed
//! (`sessions_tailed=1 sessions_unbound=29`). A session that never reaches R4
//! also has no coord row that carries its transcript, account or finished mark
//! — which is what makes a closed-but-unfinished session unfindable.
//!
//! ## What
//!
//! For each transcript the watcher tails, identified by its file-named id
//! (`<config>/projects/<cwd>/<id>.jsonl`):
//!
//! 0. when a LIVE pane hosts the id with a coord row of its own
//!    ([`local_decision`] — the registrar's pane-row owner rule), adopt THAT
//!    row without asking coord ([`Decision::AdoptLivePane`]). At boot coord
//!    still names the previous boot's row for the id (it is still active, and
//!    coord's uniqueness guard refuses the pane row's re-key while it is), so
//!    its pick would send the session's finish, liveness and transcript to a
//!    stale row. The local evidence is consulted again after coord answers,
//!    in case the pane was bound during the round trip (plan
//!    `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced`
//!    D1);
//! 1. otherwise ask coord which `coord.sessions` row answers for that harness id
//!    ([`crate::mcp::session_work_status::resolve_coord_row`] — the row
//!    coord's pick order names, active first and then newest, since the id is
//!    not unique);
//! 2. [`decide`]: adopt that row, MINT one only when coord answered `unknown`,
//!    and DEFER (never mint) on anything that does not settle the question —
//!    a second row beside an existing one is the duplicate-row defect;
//! 3. bind through the one binder, `SessionTranscriptTailer::bind_and_replay`
//!    (-> `AiCoordRegistrar::bind_transcript_session`), which also replays the
//!    unsent prefix on first bind and stamps `account_label` / `config_dir` on
//!    a minted row.
//!
//! Consent: ONE gate, transcript sync's — the user's own toggle AND the
//! tenant's `egress_transcript_sync` fleet-policy switch
//! ([`crate::egress::transcript_sync_gate_session`]). Plan
//! `2026-10-10-spec-front-end-phase-9-generic-boundary` Phase 6 retired coord's
//! per-tenant `transcript_sync_enabled` column into that domain, so there is no
//! second, tenant-policy licence to ask. The gate is read in the device default
//! scope, inline, before any coord traffic ([`spawn_ensure_bound`]); then, once
//! a decision is settled, in that decision's scope ([`bind_scope`]): a mint, or
//! a live pane with a stated tenant, in that tenant's scope; any other adoption
//! — whose tenant is not known here — under the strictest verdict across the
//! default scope and every bound tenant
//! ([`crate::egress::SessionScope::Unresolved`]). `bind_and_replay` refuses on
//! that verdict before it writes anything (no binding, no replay, no
//! `config_dir` on a row), and the refusal is logged at INFO naming the scope
//! and the verdict's source ([`BindGate`]) when it is new for that session,
//! at DEBUG while it stands ([`note_refusal`]). Attempts are throttled per session
//! ([`AttemptLedger`]) so a coord outage costs one bounded probe per window,
//! not one per append.
//!
//! One write survives a closed gate: the ACCOUNT LABEL on a live pane's own
//! row ([`account_stamp_due`]). It is identity, not transcript content, and
//! without it a machine with transcript sync off has no labelled session at
//! all, so coord's launch budget cannot attribute its live work to an account.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::claude_session::coord_register::ResumeParams;
use crate::mcp::session_work_status::RowResolution;
use crate::session::session_transcript_tailer::{
    AutoBindKind, BindRefusal, BindRequest, SessionTranscriptTailer,
};
use crate::session::NewSessionTenant;

/// Minimum spacing between two attempts for one session.
pub const ATTEMPT_WINDOW: Duration = Duration::from_secs(60);

/// Who a transcript file belongs to, read from its path alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptIdentity {
    /// The file stem — the Claude Code session id.
    pub claude_session_id: String,
    /// The account home holding `projects/`.
    pub config_dir: String,
    /// The config dir's BASENAME (`.claude-gmail`, `.claude`) — the wire
    /// `account_label`, matching coord's respawn contract
    /// (`agents_spawn::invalid_account_label` accepts a basename and refuses
    /// a path). NOT the fleet's short label (`gmail`/`unknown`).
    pub account_label: String,
}

/// Read `<config>/projects/<cwd>/<id>.jsonl`. `None` unless the stem is a
/// UUID and the file sits exactly two directories under a `projects` dir.
pub fn identity_from_path(path: &Path) -> Option<TranscriptIdentity> {
    let stem = path.file_stem()?.to_str()?;
    Uuid::parse_str(stem).ok()?;
    if path.extension()?.to_str()? != "jsonl" {
        return None;
    }
    let projects = path.parent()?.parent()?;
    if projects.file_name()?.to_str()? != "projects" {
        return None;
    }
    let config_home = projects.parent()?;
    let account_label = config_home.file_name()?.to_str()?.to_string();
    let config_dir = config_home.to_str()?.to_string();
    Some(TranscriptIdentity {
        claude_session_id: stem.to_string(),
        config_dir,
        account_label,
    })
}

/// The parent session of a SUBAGENT SIDECHAIN: its key and its own
/// transcript. See [`sidechain_owner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidechainOwner {
    /// The parent's session key — its Claude Code session id.
    pub key: String,
    /// The parent's own transcript, `<config>/projects/<cwd>/<sid>.jsonl`:
    /// the path a bind of the parent is attempted for
    /// ([`spawn_ensure_bound`]), since the sidechain's own path names no
    /// session.
    pub path: PathBuf,
}

/// The session a SUBAGENT SIDECHAIN belongs to, read from its path alone.
///
/// Claude Code writes a subagent's transcript to
/// `<config>/projects/<cwd>/<sid>/subagents/<name>.jsonl`, beside the parent's
/// `<config>/projects/<cwd>/<sid>.jsonl`. The watcher keys every append by the
/// file stem, so a sidechain arrives under `<name>` — a key no binding ever
/// names — and its appends would heartbeat nothing while the parent session is
/// working through that subagent (plan
/// `2026-11-23-coord-closes-a-session-parked-on-background-subagents-and-the-heartbeat-d2-veto-fires-its-net`
/// Phase 2).
///
/// Returns the parent only when the path has exactly that shape AND the
/// sibling parent path `<config>/projects/<cwd>/<sid>.jsonl` passes
/// [`identity_from_path`] — the UUID and `projects`-depth checks are that
/// parser's, not a second one. `None` otherwise, including for a top-level
/// transcript. The parent file need not exist.
pub fn sidechain_owner(path: &Path) -> Option<SidechainOwner> {
    if path.extension()?.to_str()? != "jsonl" {
        return None;
    }
    let subagents = path.parent()?;
    if subagents.file_name()?.to_str()? != "subagents" {
        return None;
    }
    let session_dir = subagents.parent()?;
    let sid = session_dir.file_name()?.to_str()?;
    let parent = session_dir.with_file_name(format!("{sid}.jsonl"));
    let key = identity_from_path(&parent)?.claude_session_id;
    Some(SidechainOwner { key, path: parent })
}

/// What to do with a transcript given what coord said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Bind to the row coord already has.
    Adopt(Uuid),
    /// Bind to the row of the LIVE pane that hosts this session, without
    /// asking coord, stamped with that row's tenant (plan D3) and taking the
    /// row from the pane's pin.
    AdoptLivePane { row: Uuid, tenant: NewSessionTenant },
    /// coord has no session for this id: register a fresh row owned by this
    /// tenant (already proven resolvable — see [`mint_gate`]; whether it may
    /// sync is the bind gate's question, asked in its scope — [`bind_scope`]).
    Mint(Uuid),
    /// coord's answer does not settle it; try again next window.
    Defer(String),
}

/// Pure: the only place a row may be minted is an explicit `unknown`, and then
/// only with a tenant to own it. `mint_tenant` is the gate's verdict
/// ([`mint_gate`]); `None` means minting is not licensed and the answer is a
/// defer, never a tenant-less row.
pub fn decide(resolution: &RowResolution, mint_tenant: Option<Uuid>) -> Decision {
    match resolution {
        RowResolution::Existing(id) => Decision::Adopt(*id),
        RowResolution::Unknown => match mint_tenant {
            Some(t) => Decision::Mint(t),
            None => Decision::Defer("minting not licensed for this transcript".to_string()),
        },
        RowResolution::Unresolved(why) => Decision::Defer(why.clone()),
    }
}

/// Pure: the tenant a minted row may be owned by, from the machine's tenant
/// pin, the device's binding count and its default binding.
///
/// A pinned machine names its tenant. An unpinned machine bound to ONE tenant
/// has an unambiguous default. An unpinned machine bound to SEVERAL does not:
/// coord's `unknown` was answered under the default credential only, which
/// says nothing about the tenants the transcript might belong to, so minting
/// there could file the session under the wrong tenant — refuse.
pub fn mint_tenant(
    pin: crate::session::tenant_pin::TenantPin,
    binding_count: usize,
    default_binding: Option<Uuid>,
) -> Option<Uuid> {
    use crate::session::tenant_pin::TenantPin;
    match pin {
        TenantPin::Pinned(t) => Some(t),
        TenantPin::Unpinned if binding_count <= 1 => default_binding,
        TenantPin::Unpinned | TenantPin::Unresolvable => None,
    }
}

/// The tenant a mint files its row under ([`mint_tenant`] over this machine's
/// tenant pin and bindings), or why there is none. It answers WHO would own
/// the row, never WHETHER it may sync: that is the tenant's
/// `egress_transcript_sync` switch, read once by [`bind_one_with`] in the
/// mint's own scope ([`bind_scope`]) before anything is written — so a tenant
/// with transcript sync off gets no row, no replay and no `config_dir`.
fn mint_gate() -> Result<Uuid, String> {
    mint_tenant(
        crate::session::tenant_pin::resolve_tenant_pin(),
        crate::auth::device_binding_count(),
        crate::auth::default_binding_tenant_for_stamping(),
    )
    .ok_or_else(|| {
        "tenant not resolved (unpinned multi-tenant device, or no binding): not minting".to_string()
    })
}

/// Transcript sync's gate as read for ONE bind, in the settled decision's
/// [`bind_scope`]: whether the binder may write, and what a refusal names —
/// the scope, which half closed it, and the source of the tenant switch's
/// verdict — so a refused bind reads as a refusal in the log, not as a bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BindGate {
    gate: crate::egress::TranscriptGate,
    scope: crate::egress::SessionScope,
    source: crate::egress::LevelSource,
}

impl BindGate {
    /// The gate in `scope`, read once
    /// ([`crate::egress::transcript_sync_gate_session_verdict`]).
    fn read(scope: crate::egress::SessionScope) -> Self {
        let (gate, verdict) = crate::egress::transcript_sync_gate_session_verdict(scope);
        Self {
            gate,
            scope,
            source: verdict.source,
        }
    }

    const fn is_open(self) -> bool {
        self.gate.is_open()
    }
}

/// The transcript-sync refusal last REPORTED for each session. A closed gate
/// is read again every [`ATTEMPT_WINDOW`], so without this a standing refusal
/// would log the same INFO line for as long as the switch stays off. An
/// attempt that reads the gate OPEN forgets the session, whatever it then
/// does, so a refusal after that is reported afresh. (A key bound through
/// another door and later unbound keeps its entry until an attempt here reads
/// the gate open; its next refusal is then logged at DEBUG.)
static REFUSALS: Mutex<Option<HashMap<String, BindGate>>> = Mutex::new(None);

/// Record `gate` as `key`'s standing refusal. `true` when it is NEW for `key`
/// (its first refusal, or a different scope, gate half or source): the caller
/// logs that at INFO, and a repeat at DEBUG.
fn note_refusal(key: &str, gate: BindGate) -> bool {
    REFUSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(key.to_string(), gate)
        != Some(gate)
}

/// `key`'s gate read open (whether or not it then bound): forget its
/// standing refusal.
fn forget_refusal(key: &str) {
    if let Some(m) = REFUSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        m.remove(key);
    }
}

/// The refusal standing for `key`, if any — a test's proof that the gate,
/// and not some other refusal, is what kept a transcript unbound.
#[cfg(test)]
fn standing_refusal(key: &str) -> Option<BindGate> {
    REFUSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|m| m.get(key).copied())
}

/// The account label each session's hosting pane row was last stamped with
/// while transcript sync was closed: the row and its tenant at that stamp.
static ACCOUNT_STAMPS: Mutex<Option<HashMap<String, (Uuid, NewSessionTenant)>>> = Mutex::new(None);

/// While transcript sync is CLOSED, the pane row to stamp with `identity`'s
/// account label, or `None` when there is nothing to stamp.
///
/// Why: a closed gate refuses the bind and everything it writes, and the bind
/// was the only path that put an `account_label` on a terminal-hosted
/// session's coord row. A machine whose user keeps `cloud_sync_enabled` off
/// therefore never labelled a session, and coord's launch budget counted its
/// live work only as `in_flight_unattributed` (spaceship, coord finding
/// fa18d14c-7fdf-440c-be65-cfa2a4b773fa: no labelled row in 24 h, while the
/// coverage report read `transcript_sync_permitted=Some(false)`). The label is
/// identity, not transcript content (see
/// [`AiCoordRegistrar::stamp_live_pane_account`]), so it is written without
/// the consent the transcript needs — and only onto a LIVE pane's own row
/// ([`local_decision`]), which needs no coord lookup: a transcript no live
/// pane hosts is left alone, as before.
///
/// The lookup reads the terminal plane, so it runs at most once per
/// [`ATTEMPT_WINDOW`] per session ([`STAMP_LEDGER`]): with the gate closed no
/// session ever binds, and every append would otherwise pay for it.
///
/// [`AiCoordRegistrar::stamp_live_pane_account`]: crate::claude_session::coord_register::AiCoordRegistrar::stamp_live_pane_account
pub(crate) fn account_stamp_due(
    tailer: &SessionTranscriptTailer,
    identity: &TranscriptIdentity,
) -> Option<(Uuid, NewSessionTenant)> {
    if identity.account_label.trim().is_empty()
        || !STAMP_LEDGER.try_begin(&identity.claude_session_id, Instant::now())
    {
        return None;
    }
    let Some(Decision::AdoptLivePane { row, tenant }) =
        local_decision(tailer, &identity.claude_session_id)
    else {
        return None;
    };
    note_account_stamp(&identity.claude_session_id, row, tenant).then_some((row, tenant))
}

/// Record that `key`'s pane row `row` (tenant `tenant`) is being stamped.
/// `false` when that exact stamp is already recorded, or the row is `Refused`
/// (no slot to write under) — nothing to write. Once per session per (row,
/// tenant): a pane whose row or tenant changes (a re-decided tenant, a
/// `/clear` onto another row) is stamped again. "Recorded" means queued in
/// the outbox: a PATCH coord later drops is not retried until the pair
/// changes (best-effort, as every resume-parameter write is).
fn note_account_stamp(key: &str, row: Uuid, tenant: NewSessionTenant) -> bool {
    if matches!(tenant, NewSessionTenant::Refused) {
        return false;
    }
    let mut g = ACCOUNT_STAMPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stamps = g.get_or_insert_with(HashMap::new);
    if stamps.get(key) == Some(&(row, tenant)) {
        return false;
    }
    stamps.insert(key.to_string(), (row, tenant));
    true
}

/// Undo [`note_account_stamp`]'s record of `(row, tenant)` for `key` (its
/// write did not land), so the next lookup past the throttle writes again. A
/// newer record for `key` is left alone. The throttle slot is kept: a write
/// that fails every time (registration disabled, a failing outbox) must not
/// bring back a lookup per append.
fn forget_account_stamp(key: &str, row: Uuid, tenant: NewSessionTenant) {
    if let Some(m) = ACCOUNT_STAMPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        if m.get(key) == Some(&(row, tenant)) {
            m.remove(key);
        }
    }
}

/// Stamp `row` with `identity`'s account label unless that stamp is already
/// recorded ([`note_account_stamp`]). Blocking (outbox write). The bind path's
/// twin of [`account_stamp_due`], for a live pane whose bind the transcript
/// gate refused in the pane's OWN tenant's scope while the default scope was
/// open (a multi-bound device).
fn stamp_refused_live_pane(
    tailer: &SessionTranscriptTailer,
    identity: &TranscriptIdentity,
    row: Uuid,
    tenant: NewSessionTenant,
) {
    let key = &identity.claude_session_id;
    if identity.account_label.trim().is_empty() || !note_account_stamp(key, row, tenant) {
        return;
    }
    if !tailer.stamp_live_pane_account(row, tenant, &identity.account_label) {
        forget_account_stamp(key, row, tenant);
    }
}

/// Per-session attempt throttle.
#[derive(Default)]
pub struct AttemptLedger {
    last: Mutex<HashMap<String, Instant>>,
}

impl AttemptLedger {
    /// `true` (and records `now`) when no attempt for `key` started within
    /// [`ATTEMPT_WINDOW`] of `now`.
    pub fn try_begin(&self, key: &str, now: Instant) -> bool {
        let mut g = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match g.get(key) {
            Some(prev) if now.saturating_duration_since(*prev) < ATTEMPT_WINDOW => false,
            _ => {
                g.insert(key.to_string(), now);
                true
            }
        }
    }

    /// Drop `key`'s last attempt, so its next [`Self::try_begin`] passes.
    pub fn forget(&self, key: &str) {
        self.last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
    }
}

static LEDGER: std::sync::LazyLock<AttemptLedger> =
    std::sync::LazyLock::new(AttemptLedger::default);

/// [`account_stamp_due`]'s own throttle, apart from [`LEDGER`] so a stamp
/// attempt never delays a bind once the gate opens.
static STAMP_LEDGER: std::sync::LazyLock<AttemptLedger> =
    std::sync::LazyLock::new(AttemptLedger::default);

/// Apply a [`Decision`] through the tailer's binder, which writes nothing
/// unless `gate` is open. Blocking (file I/O in the replay). Returns what to
/// count, or `None` when the key was already bound.
pub(crate) fn apply_decision(
    tailer: &SessionTranscriptTailer,
    identity: &TranscriptIdentity,
    path: &Path,
    decision: &Decision,
    gate: BindGate,
) -> Option<AutoBindKind> {
    if gate.is_open() {
        forget_refusal(&identity.claude_session_id);
    }
    let adopt = match decision {
        Decision::Adopt(id) | Decision::AdoptLivePane { row: id, .. } => Some(*id),
        Decision::Mint(_) => None,
        Decision::Defer(why) => {
            debug!(
                "transcript_autobind: {} deferred: {why}",
                identity.claude_session_id
            );
            return Some(AutoBindKind::Deferred);
        }
    };
    let req = BindRequest {
        adopt,
        tenant: match decision {
            Decision::Mint(t) => Some(*t),
            _ => None,
        },
        resume: ResumeParams {
            account_label: Some(identity.account_label.clone()),
            config_dir: Some(identity.config_dir.clone()),
        },
        live_pane_tenant: match decision {
            Decision::AdoptLivePane { tenant, .. } => Some(*tenant),
            _ => None,
        },
    };
    let adopted_kind = if matches!(decision, Decision::AdoptLivePane { .. }) {
        AutoBindKind::AdoptedLivePane
    } else {
        AutoBindKind::Adopted
    };
    match tailer.bind_and_replay(&identity.claude_session_id, path, req, gate.is_open()) {
        Ok(o) if o.already_bound => None,
        Ok(o) => {
            info!(
                "transcript_autobind: bound {} to coord session {} ({}; replayed {} bytes)",
                identity.claude_session_id,
                o.coord_session_id,
                match (o.adopted, adopted_kind) {
                    (true, AutoBindKind::AdoptedLivePane) => "adopted the live pane's row",
                    (true, _) => "adopted",
                    (false, _) => "minted",
                },
                o.replayed_bytes
            );
            Some(if o.adopted {
                adopted_kind
            } else {
                AutoBindKind::Minted
            })
        }
        Err(BindRefusal::Unreadable(d)) => {
            warn!(
                "transcript_autobind: {} IS bound but its prefix replay failed: {d}",
                identity.claude_session_id
            );
            Some(if adopt.is_some() {
                adopted_kind
            } else {
                AutoBindKind::Minted
            })
        }
        Err(BindRefusal::SyncDisabled) => {
            // Refused in the pane's own tenant's scope: its row still gets
            // the account label (see `account_stamp_due`).
            if let Decision::AdoptLivePane { row, tenant } = decision {
                stamp_refused_live_pane(tailer, identity, *row, *tenant);
            }
            if note_refusal(&identity.claude_session_id, gate) {
                info!(
                    "transcript_autobind: {} not bound: transcript sync is closed in scope {:?} \
                     ({:?}; egress_transcript_sync source {:?}); nothing was written",
                    identity.claude_session_id, gate.scope, gate.gate, gate.source
                );
            } else {
                debug!(
                    "transcript_autobind: {} still not bound: transcript sync still closed \
                     in scope {:?} ({:?})",
                    identity.claude_session_id, gate.scope, gate.gate
                );
            }
            Some(AutoBindKind::Deferred)
        }
        Err(e) => {
            debug!(
                "transcript_autobind: {} not bound: {e:?}",
                identity.claude_session_id
            );
            Some(AutoBindKind::Deferred)
        }
    }
}

/// Settle what to do for an unbound transcript once coord has answered.
///
/// Only an `unknown` answer reaches the mint arm, and it is licensed in two
/// steps before any row is written: an undelivered `Started` already in the
/// outbox for this session is ADOPTED (a just-spawned pane whose row coord has
/// not received yet — minting would create a second row beside it), and
/// otherwise [`mint_gate`] must name the tenant that will own the row.
async fn settle(
    tailer: &Arc<SessionTranscriptTailer>,
    identity: &TranscriptIdentity,
    resolution: &RowResolution,
) -> Decision {
    if !matches!(resolution, RowResolution::Unknown) {
        return decide(resolution, None);
    }
    let (t, csid) = (tailer.clone(), identity.claude_session_id.clone());
    let pending = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        t.pending_started_row(&csid)
    })
    .await
    .ok()
    .flatten();
    if let Some(row) = pending {
        return Decision::Adopt(row);
    }
    match mint_gate() {
        Ok(tenant) => decide(resolution, Some(tenant)),
        Err(why) => Decision::Defer(why),
    }
}

/// Bind `path`'s session if it is not bound yet. Called by the watcher when it
/// starts tailing a transcript and again when an append finds it unbound.
/// Never fails — and never blocks — the tail: the cheap local checks run
/// inline and the coord round trip runs in a DETACHED task, so a slow or dark
/// coord cannot stall the tail loop (and with it the transcript's emission).
pub fn spawn_ensure_bound(tailer: &Arc<SessionTranscriptTailer>, path: &Path) {
    let Some(identity) = identity_from_path(path) else {
        return;
    };
    if tailer.is_bound(&identity.claude_session_id) {
        return;
    }
    tailer.note_seen_unbound(&identity.claude_session_id);
    if !crate::egress::transcript_sync_permitted() {
        // Consent withheld (the user's toggle or the tenant switch): no coord
        // lookup, no binding, no replay. The one write left is the account
        // label on the hosting pane's OWN row ([`account_stamp_due`]).
        if let Some((row, tenant)) = account_stamp_due(tailer, &identity) {
            let (t, key, label) = (
                tailer.clone(),
                identity.claude_session_id.clone(),
                identity.account_label.clone(),
            );
            tokio::spawn(async move {
                let joined =
                    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
                        t.stamp_live_pane_account(row, tenant, &label)
                    })
                    .await;
                if !matches!(joined, Ok(true)) {
                    // Not written: let the next append try again.
                    forget_account_stamp(&key, row, tenant);
                }
            });
        }
        return;
    }
    if !LEDGER.try_begin(&identity.claude_session_id, Instant::now()) {
        return;
    }
    let (tailer, path) = (tailer.clone(), path.to_path_buf());
    tokio::spawn(async move {
        bind_one(&tailer, identity, &path).await;
    });
}

/// The scope a settled [`Decision`] is judged in before binding — the one
/// transcript gate's scope. A mint names the tenant that will own the row, and
/// a live pane with a stated tenant names that tenant. Any other adoption's row
/// belongs to a tenant this code does not know, so it is UNRESOLVED and takes
/// the strictest bound tenant's verdict — the default scope would let tenant
/// A's open switch replay a transcript into tenant B's row while B has sync
/// off. PURE.
fn bind_scope(decision: &Decision) -> crate::egress::SessionScope {
    match decision {
        Decision::Mint(t)
        | Decision::AdoptLivePane {
            tenant: NewSessionTenant::Stated(t),
            ..
        } => crate::egress::SessionScope::Tenant(*t),
        _ => crate::egress::SessionScope::Unresolved,
    }
}

/// The runner's LOCAL evidence for an unbound transcript, consulted before
/// coord is asked and again after it has answered: when a live pane hosts
/// `claude_session_id` with a coord row of its own (the registrar's pane-row
/// owner rule — an owner entry the re-key seam advanced, else the
/// newest-bound pane pinned to the id), adopt that row. `None` defers to
/// coord's pick.
pub(crate) fn local_decision(
    tailer: &SessionTranscriptTailer,
    claude_session_id: &str,
) -> Option<Decision> {
    tailer
        .live_pane_row(claude_session_id)
        .map(|l| Decision::AdoptLivePane {
            row: l.row,
            tenant: l.tenant,
        })
}

async fn bind_one(
    tailer: &Arc<SessionTranscriptTailer>,
    identity: TranscriptIdentity,
    path: &Path,
) {
    bind_one_with(tailer, identity, path, |csid| async move {
        crate::mcp::session_work_status::resolve_coord_row(&csid).await
    })
    .await;
}

/// [`bind_one`] with the coord resolver injected (`resolve_coord_row` is a
/// free async function with no seam of its own). Local evidence first — a
/// live pane's row is adopted without the round trip — then coord, then the
/// local evidence AGAIN immediately before binding: at boot panes bind while
/// the watcher starts tailing, and a pane bound during the round trip must
/// not lose to coord's stale pick. The settled decision is then applied under
/// transcript sync's gate in its own scope ([`bind_scope`]) — the only consent
/// check between it and the binder. Returns the decision applied.
async fn bind_one_with<F, Fut>(
    tailer: &Arc<SessionTranscriptTailer>,
    identity: TranscriptIdentity,
    path: &Path,
    resolve: F,
) -> Decision
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = RowResolution>,
{
    let decision = match local_decision(tailer, &identity.claude_session_id) {
        Some(local) => local,
        None => {
            let resolution = resolve(identity.claude_session_id.clone()).await;
            let settled = settle(tailer, &identity, &resolution).await;
            match local_decision(tailer, &identity.claude_session_id) {
                Some(local) => {
                    info!(
                        "transcript_autobind: {} — a live pane was bound while coord answered; \
                         adopting the pane's row instead of {:?}",
                        identity.claude_session_id, settled
                    );
                    local
                }
                None => settled,
            }
        }
    };
    // The one transcript gate, in the settled decision's scope. Read before the
    // blocking hop: egress's test pins are per thread.
    let gate = BindGate::read(bind_scope(&decision));
    let (t, p, d) = (tailer.clone(), path.to_path_buf(), decision.clone());
    let joined = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        apply_decision(&t, &identity, &p, &d, gate).inspect(|k| t.note_autobind(*k))
    })
    .await;
    if let Err(e) = joined {
        warn!("transcript_autobind: bind task failed to run: {e}");
    }
    decision
}

/// Transcript targets for a set of lifecycle-store records: one
/// `(claude_session_id, transcript path)` per Claude-provider record whose
/// transcript is on disk. `resolve` is injected so the selection is testable
/// without a real config dir.
pub fn lifecycle_transcript_targets(
    records: &[crate::session::session_lifecycle_store::TerminalSessionRecord],
    resolve: impl Fn(Option<&str>, Option<&str>, &str) -> Option<std::path::PathBuf>,
) -> Vec<(String, std::path::PathBuf)> {
    records
        .iter()
        .filter(|r| r.provider == crate::session::session_lifecycle_store::DEFAULT_PROVIDER)
        .filter_map(|r| {
            resolve(
                r.config_dir.as_deref(),
                r.working_dir.as_deref(),
                &r.claude_session_id,
            )
            .map(|p| (r.claude_session_id.clone(), p))
        })
        .collect()
}

/// Delays before each attempt of an owed-finish bind ([`spawn_owed_finish_bind`]).
/// The first is immediate; the rest back off so a dark coord is probed ~5 times
/// over ~12 minutes rather than hammered, and the whole schedule is owned by a
/// detached task, so it outlives the transcript tail that may have ended.
pub const OWED_BIND_BACKOFF: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
];

/// Sessions with an owed-finish bind schedule running now. The finish observer
/// fires on every reason-less re-finish of an unsynced mark (the read-back and
/// retry doors), and the boot pass adds one more; without this set each would
/// start its own ~12-minute schedule for the same session.
static OWED_IN_FLIGHT: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

/// Claim `csid`'s owed-finish schedule. `None` when one is already running; the
/// guard releases the claim when the schedule ends, however it ends.
fn claim_owed_bind(csid: &str) -> Option<OwedBindClaim> {
    let mut set = OWED_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    set.insert(csid.to_string())
        .then(|| OwedBindClaim(csid.to_string()))
}

struct OwedBindClaim(String);

impl Drop for OwedBindClaim {
    fn drop(&mut self) {
        OWED_IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// Bind ONE lifecycle-store record whose finished mark coord is OWED, so
/// `register_inner` can deliver it. Unlike [`spawn_ensure_bound`] this does NOT
/// go through the 60 s attempt throttle (that throttle exists to space tail
/// retries; here a finish is waiting and a throttled-away attempt would leave
/// the mark local-only until some unrelated append) and it retries on
/// [`OWED_BIND_BACKOFF`] until the session is bound. A record whose transcript
/// is not on disk has nothing to tail and is left alone; consent withheld
/// (the egress transcript gate closed) binds nothing. Detached; never blocks the caller.
pub fn spawn_owed_finish_bind(
    tailer: &Arc<SessionTranscriptTailer>,
    rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
) {
    let targets = lifecycle_transcript_targets(std::slice::from_ref(rec), |c, w, id| {
        crate::session::past_sessions::resolve_transcript_path(c, w, id)
    });
    for (_, path) in targets {
        let Some(identity) = identity_from_path(&path) else {
            continue;
        };
        if !crate::egress::transcript_sync_permitted() {
            // Consent withheld (the user's toggle or the tenant switch): no
            // coord traffic, no binding — the same gate spawn_ensure_bound uses.
            return;
        }
        let Some(claim) = claim_owed_bind(&identity.claude_session_id) else {
            debug!(
                "transcript_autobind: owed-finish bind for {} already running",
                identity.claude_session_id
            );
            continue;
        };
        let tailer = tailer.clone();
        tokio::spawn(async move {
            let _claim = claim;
            for delay in OWED_BIND_BACKOFF {
                tokio::time::sleep(delay).await;
                if tailer.is_bound(&identity.claude_session_id) {
                    return;
                }
                bind_one(&tailer, identity.clone(), &path).await;
                if tailer.is_bound(&identity.claude_session_id) {
                    return;
                }
            }
            warn!(
                "transcript_autobind: {} still unbound after {} attempts; its finished mark \
                 stays local-only until the session next registers",
                identity.claude_session_id,
                OWED_BIND_BACKOFF.len()
            );
        });
    }
}

/// Boot pass: bind every lifecycle-store session. The transcript watcher covers
/// transcripts it sees under the config dirs; this covers the registry's own
/// view, so a session the registry knows is never left without a coord row to
/// carry its finished mark. A record owed a finish takes the un-throttled,
/// retrying path ([`spawn_owed_finish_bind`]); the rest go through the ordinary
/// throttled binder. Both detach, so this returns without waiting on coord.
pub async fn bind_lifecycle_sessions(
    tailer: &Arc<SessionTranscriptTailer>,
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
) {
    let records = store.all_records();
    let mut with_transcript = 0usize;
    for rec in &records {
        let targets = lifecycle_transcript_targets(std::slice::from_ref(rec), |c, w, id| {
            crate::session::past_sessions::resolve_transcript_path(c, w, id)
        });
        with_transcript += targets.len();
        if rec.finished_at.is_some() && !rec.finish_synced {
            spawn_owed_finish_bind(tailer, rec);
        } else {
            for (_, path) in targets {
                spawn_ensure_bound(tailer, &path);
            }
        }
    }
    info!(
        "transcript_autobind: boot bind of {} lifecycle session(s) ({with_transcript} with a transcript on disk)",
        records.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review fix: an adoption is judged under the strictest bound tenant, a
    /// mint in its own tenant's scope.
    #[test]
    fn bind_scope_is_unresolved_for_an_adoption_and_the_tenant_for_a_mint() {
        use crate::egress::SessionScope;
        let t = Uuid::from_u128(0x7e7a_00a1);
        assert_eq!(bind_scope(&Decision::Adopt(t)), SessionScope::Unresolved);
        assert_eq!(bind_scope(&Decision::Mint(t)), SessionScope::Tenant(t));
    }

    /// Device bound to A (the default, sync on) and B (sync off): adopting a
    /// row must not pass on A's switch, while a mint in A still does.
    #[test]
    fn an_adoption_is_refused_when_any_bound_tenant_has_transcript_sync_off() {
        use crate::egress::test_support::{fake_bound_tenants, pin, pin_for};
        use crate::egress::{permit_session, Flow, Level};
        let a = Uuid::from_u128(0x7e7a_00a2);
        let b = Uuid::from_u128(0x7e7a_00a3);
        let _on = pin(Flow::TranscriptSync, Level::On);
        let _b_off = pin_for(Flow::TranscriptSync, b, Level::Off);
        let _bound = fake_bound_tenants(vec![a, b]);
        let adopt = bind_scope(&Decision::Adopt(Uuid::from_u128(0x7e7a_00a4)));
        assert!(!permit_session(Flow::TranscriptSync, adopt).allowed);
        assert!(permit_session(Flow::TranscriptSync, bind_scope(&Decision::Mint(a))).allowed);
        assert!(!permit_session(Flow::TranscriptSync, bind_scope(&Decision::Mint(b))).allowed);
    }
    use crate::claude_session::coord_register::AiCoordRegistrar;
    use crate::session::local_store::OutboxWriter;
    use crate::session::transcript_emitter::TranscriptEmitter;
    use crate::session::SessionEventKind;

    const CSID: &str = "7e0b5d6a-9b8e-4f2c-a3d1-c1d9f0e7a2b4";

    /// The gate a test hands `apply_decision` directly: open, or closed on the
    /// tenant switch.
    const OPEN: BindGate = BindGate {
        gate: crate::egress::TranscriptGate::Open,
        scope: crate::egress::SessionScope::DeviceDefault,
        source: crate::egress::LevelSource::ProductDefault,
    };
    const CLOSED: BindGate = BindGate {
        gate: crate::egress::TranscriptGate::TenantSwitchOff,
        scope: crate::egress::SessionScope::DeviceDefault,
        source: crate::egress::LevelSource::Unknown,
    };

    /// Plan `2026-11-26-the-transcript-adoption-licence-reads-a-tenant-policy-field-coord-retired-so-no-transcript-binds`:
    /// a live pane's adoption BINDS when its tenant's `egress_transcript_sync`
    /// switch is on, with nothing else asked. Asserted on the APPLIED bind —
    /// the returned decision read `AdoptLivePane` before the fix too, while the
    /// retired tenant-policy licence deferred the bind on every attempt.
    #[tokio::test]
    async fn a_live_pane_adoption_binds_when_the_tenant_switch_is_on() {
        use crate::egress::test_support::pin_for;
        use crate::egress::{Flow, Level};
        let dir = tempfile::tempdir().unwrap();
        let (t, r, _outbox) = tailer(dir.path());
        let path = transcript(dir.path(), CSID, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        let (pane_row, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        host_on_live_pane(
            &r,
            Arc::new(Mutex::new(Some(pane_row))),
            NewSessionTenant::Stated(tenant),
        );
        let _on = pin_for(Flow::TranscriptSync, tenant, Level::On);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // `register_inner` is gated on an env var other suites toggle under
        // their own lock: retry the whole bind, as `apply_retrying` does.
        for _ in 0..100 {
            bind_one_with(
                &t,
                id.clone(),
                &path,
                counting_resolver(
                    calls.clone(),
                    RowResolution::Existing(Uuid::new_v4()),
                    || {},
                ),
            )
            .await;
            if r.session_id_for(CSID).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            r.session_id_for(CSID),
            Some(pane_row),
            "the pane's row is bound"
        );
        assert_eq!(t.coverage().autobind_adopted_live_pane, 1);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "coord was never asked"
        );
    }

    /// The same live pane with its tenant's switch OFF — and with the tenant
    /// unpinned, i.e. UNKNOWN (no flow-wide pin for `pinned_for` to fall back
    /// to) — binds nothing and writes nothing: the closed gate is the refusal.
    #[tokio::test]
    async fn a_live_pane_adoption_defers_when_the_tenant_switch_is_off() {
        use crate::egress::test_support::pin_for;
        use crate::egress::{permit_session, Flow, Level, LevelSource, SessionScope};
        for level in [Some(Level::Off), None] {
            let dir = tempfile::tempdir().unwrap();
            let (t, r, outbox) = tailer(dir.path());
            let csid = Uuid::new_v4().to_string();
            let path = transcript(dir.path(), &csid, "{\"type\":\"user\"}\n");
            let id = identity_from_path(&path).unwrap();
            let (pane_row, tenant) = (Uuid::new_v4(), Uuid::new_v4());
            host_on_live_pane_for(
                &r,
                &csid,
                Arc::new(Mutex::new(Some(pane_row))),
                NewSessionTenant::Stated(tenant),
            );
            let _pin = level.map(|l| pin_for(Flow::TranscriptSync, tenant, l));
            let verdict = permit_session(Flow::TranscriptSync, SessionScope::Tenant(tenant));
            assert!(!verdict.allowed, "{level:?}");
            if level.is_none() {
                assert_eq!(verdict.source, LevelSource::Unknown, "unpinned is UNKNOWN");
            }
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            bind_one_with(
                &t,
                id,
                &path,
                counting_resolver(
                    calls.clone(),
                    RowResolution::Existing(Uuid::new_v4()),
                    || {},
                ),
            )
            .await;
            assert_eq!(
                r.session_id_for(&csid),
                None,
                "{level:?}: nothing was bound"
            );
            let refusal = standing_refusal(&csid).expect("the transcript gate refused it");
            assert_eq!(refusal.gate, crate::egress::TranscriptGate::TenantSwitchOff);
            assert_eq!(refusal.scope, SessionScope::Tenant(tenant), "{level:?}");
            assert_eq!(refusal.source, verdict.source, "{level:?}");
            let c = t.coverage();
            assert_eq!(c.autobind_adopted_live_pane, 0, "{level:?}");
            assert_eq!(
                c.autobind_deferred, 1,
                "{level:?}: the refusal is a deferral"
            );
            // Nothing but the pane row's account label: the bind, the replay
            // and the `config_dir` stay behind the gate (multi-bound device,
            // the pane's own tenant closed).
            // The stamp's write is gated on a process-global env var other
            // suites toggle: retry the refused bind until it lands.
            let mut written = outbox.pending().unwrap();
            for _ in 0..100 {
                if !written.is_empty() {
                    break;
                }
                bind_one_with(
                    &t,
                    identity_from_path(&path).unwrap(),
                    &path,
                    counting_resolver(
                        calls.clone(),
                        RowResolution::Existing(Uuid::new_v4()),
                        || {},
                    ),
                )
                .await;
                written = outbox.pending().unwrap();
            }
            assert_eq!(
                written.len(),
                1,
                "{level:?}: the label row is written once: {written:?}"
            );
            assert!(
                written
                    .iter()
                    .all(|r| r.session_id == pane_row && r.event_kind == "state_change"),
                "{level:?}: {written:?}"
            );
            for r in &written {
                assert_eq!(r.payload["account_label"], ".claude-paktis", "{level:?}");
                assert!(r.payload.get("config_dir").is_none(), "{level:?}");
            }
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
    }

    /// End to end through `bind_one_with`: an adoption of coord's row is judged
    /// under the strictest bound tenant, so one bound tenant with the switch
    /// off binds nothing and writes nothing while another's is on.
    #[tokio::test]
    async fn an_adoption_binds_nothing_while_a_bound_tenant_has_the_switch_off() {
        use crate::egress::test_support::{fake_bound_tenants, pin_for};
        use crate::egress::{Flow, Level};
        let dir = tempfile::tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let path = transcript(dir.path(), &csid, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        let (on, off) = (Uuid::new_v4(), Uuid::new_v4());
        let _on = pin_for(Flow::TranscriptSync, on, Level::On);
        let _off = pin_for(Flow::TranscriptSync, off, Level::Off);
        let _bound = fake_bound_tenants(vec![on, off]);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let coords = Uuid::new_v4();
        let decision = bind_one_with(
            &t,
            id,
            &path,
            counting_resolver(calls, RowResolution::Existing(coords), || {}),
        )
        .await;
        assert_eq!(decision, Decision::Adopt(coords));
        assert_eq!(registrar.session_id_for(&csid), None, "nothing was bound");
        assert!(outbox.pending().unwrap().is_empty(), "nothing was written");
        let refusal = standing_refusal(&csid).expect("the transcript gate refused it");
        assert_eq!(refusal.gate, crate::egress::TranscriptGate::TenantSwitchOff);
        assert_eq!(refusal.scope, crate::egress::SessionScope::Unresolved);
    }

    /// A MINT is judged in the minting tenant's own scope by the one gate:
    /// with that tenant's switch off, or unpinned (UNKNOWN), no row is
    /// registered — no `Started`, so no `config_dir` leaves — and the refusal
    /// is the gate's; with it on, the row is minted under that tenant.
    #[tokio::test]
    async fn a_mint_registers_no_row_unless_the_minting_tenants_switch_is_on() {
        use crate::egress::test_support::pin_for;
        use crate::egress::{
            permit_session, Flow, Level, LevelSource, SessionScope, TranscriptGate,
        };
        let started = |outbox: &OutboxWriter| {
            outbox
                .pending()
                .unwrap()
                .into_iter()
                .filter(|r| r.event_kind == SessionEventKind::Started.as_str())
                .collect::<Vec<_>>()
        };
        for level in [Some(Level::Off), None, Some(Level::On)] {
            let amb = crate::test_env::IsolatedAmbient::new();
            let tenant = Uuid::new_v4();
            amb.write_active_tenant_id(tenant);
            let _pin = level.map(|l| pin_for(Flow::TranscriptSync, tenant, l));
            let dir = tempfile::tempdir().unwrap();
            let (t, registrar, outbox) = tailer(dir.path());
            let csid = Uuid::new_v4().to_string();
            let path = transcript(dir.path(), &csid, "{\"type\":\"user\"}\n");
            let id = identity_from_path(&path).unwrap();
            // `register_inner` reads this variable, and every suite that sets it
            // does so under the env lock `amb` now holds, so clearing it once
            // (the fixture restores it) makes registration deterministic here.
            std::env::remove_var("QONTINUI_SESSION_AUTOMATION_REGISTER");
            let expected_source =
                permit_session(Flow::TranscriptSync, SessionScope::Tenant(tenant)).source;
            match level {
                None => assert_eq!(expected_source, LevelSource::Unknown, "unpinned is UNKNOWN"),
                Some(_) => assert_ne!(expected_source, LevelSource::Unknown, "{level:?} is pinned"),
            }
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let decision = bind_one_with(
                &t,
                id,
                &path,
                counting_resolver(calls, RowResolution::Unknown, || {}),
            )
            .await;
            assert_eq!(decision, Decision::Mint(tenant), "{level:?}");
            if level == Some(Level::On) {
                assert!(registrar.session_id_for(&csid).is_some(), "minted");
                let rows = started(outbox.as_ref());
                assert_eq!(rows.len(), 1, "exactly one Started row");
                assert_eq!(rows[0].payload["tenant_id"], tenant.to_string());
                assert_eq!(standing_refusal(&csid), None, "nothing refused it");
            } else {
                assert_eq!(registrar.session_id_for(&csid), None, "{level:?}");
                assert!(
                    started(outbox.as_ref()).is_empty(),
                    "{level:?}: no row, no config_dir"
                );
                assert!(
                    outbox.pending().unwrap().is_empty(),
                    "{level:?}: nothing written"
                );
                assert_eq!(t.coverage().autobind_deferred, 1, "{level:?}");
                let refusal = standing_refusal(&csid).expect("the transcript gate refused it");
                assert_eq!(refusal.gate, TranscriptGate::TenantSwitchOff, "{level:?}");
                assert_eq!(refusal.scope, SessionScope::Tenant(tenant), "{level:?}");
                assert_eq!(refusal.source, expected_source, "{level:?}");
            }
        }
    }

    /// A standing refusal is reported once: the same gate again is not new,
    /// a different one is, and an attempt that reads the gate OPEN forgets
    /// the session even when it binds nothing (here a coord-dark `Defer`), so
    /// an on-then-off flip is reported afresh.
    #[test]
    fn a_standing_refusal_is_new_only_when_it_changes() {
        use crate::egress::{LevelSource, SessionScope, TranscriptGate};
        let dir = tempfile::tempdir().unwrap();
        let (t, _registrar, _outbox) = tailer(dir.path());
        let key = Uuid::new_v4().to_string();
        let path = transcript(dir.path(), &key, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        let off = BindGate {
            gate: TranscriptGate::TenantSwitchOff,
            scope: SessionScope::Unresolved,
            source: LevelSource::Unknown,
        };
        assert!(note_refusal(&key, off), "first refusal");
        assert!(!note_refusal(&key, off), "the same refusal, standing");
        let other = BindGate {
            scope: SessionScope::DeviceDefault,
            ..off
        };
        assert!(note_refusal(&key, other), "a different scope is new");
        assert_eq!(
            apply_decision(
                &t,
                &id,
                &path,
                &Decision::Defer("coord dark".into()),
                CLOSED
            ),
            Some(AutoBindKind::Deferred)
        );
        assert_eq!(
            standing_refusal(&key),
            Some(other),
            "a closed gate keeps it"
        );
        assert_eq!(
            apply_decision(&t, &id, &path, &Decision::Defer("coord dark".into()), OPEN),
            Some(AutoBindKind::Deferred)
        );
        assert_eq!(standing_refusal(&key), None, "the open gate forgot it");
        assert!(
            note_refusal(&key, other),
            "reported afresh after the gate opened"
        );
        forget_refusal(&key);
    }

    /// `mint_gate` answers WHO owns a minted row, never whether it may sync:
    /// with no egress pin at all the tenant's switch reads UNKNOWN (closed),
    /// and the pinned tenant still resolves.
    #[test]
    fn mint_gate_resolves_the_tenant_without_reading_the_switch() {
        let amb = crate::test_env::IsolatedAmbient::new();
        let tenant = Uuid::new_v4();
        amb.write_active_tenant_id(tenant);
        assert!(
            !crate::egress::permit_for(crate::egress::Flow::TranscriptSync, Some(tenant)).allowed,
            "the switch would refuse, so an answer here did not read it"
        );
        assert_eq!(mint_gate(), Ok(tenant));
    }

    /// The licence coord retired stays retired: no non-test code here builds a
    /// `/tenant-policy` read or looks up its dropped transcript field. The
    /// needles are assembled with `concat!` so this test cannot match itself.
    #[test]
    fn the_licence_never_reads_the_retired_tenant_policy_field() {
        let src = include_str!("transcript_autobind.rs").replace("\r\n", "\n");
        let (code, _tests) = src
            .split_once(concat!("#[cfg(test)]\n", "mod tests"))
            .expect("the test module marker");
        assert!(
            code.contains("fn bind_one_with"),
            "the split kept the module's code"
        );
        for needle in [
            concat!("tenant-policy", "?"),
            concat!("\"transcript_sync", "_enabled\""),
        ] {
            assert!(
                !code.contains(needle),
                "transcript_autobind.rs reads the retired tenant-policy field: {needle}"
            );
        }
    }

    #[test]
    fn identity_reads_config_dir_and_account_from_the_path() {
        let p =
            Path::new("/home/u/.claude-gmail/projects/-home-u-proj").join(format!("{CSID}.jsonl"));
        let id = identity_from_path(&p).expect("identity");
        assert_eq!(id.claude_session_id, CSID);
        assert_eq!(id.config_dir, "/home/u/.claude-gmail");
        assert_eq!(id.account_label, ".claude-gmail");
    }

    #[test]
    fn identity_refuses_paths_that_are_not_a_session_transcript() {
        // Not a UUID stem.
        assert!(identity_from_path(Path::new("/c/.claude/projects/p/notes.jsonl")).is_none());
        // Wrong depth: not directly under projects/<cwd>/.
        assert!(
            identity_from_path(Path::new(&format!("/c/.claude/other/p/{CSID}.jsonl"))).is_none()
        );
        // Wrong extension.
        assert!(
            identity_from_path(Path::new(&format!("/c/.claude/projects/p/{CSID}.txt"))).is_none()
        );
        // The default home's label is its basename too, not a failure.
        let id = identity_from_path(Path::new(&format!(
            "/home/u/.claude/projects/p/{CSID}.jsonl"
        )))
        .unwrap();
        assert_eq!(id.account_label, ".claude");
    }

    #[test]
    fn sidechain_owner_names_the_parent_of_a_subagent_sidechain() {
        let p = Path::new("/home/u/.claude-gmail/projects/-home-u-proj")
            .join(CSID)
            .join("subagents/agent-a1b2c3.jsonl");
        assert_eq!(sidechain_owner(&p).map(|o| o.key).as_deref(), Some(CSID));
        // The owner's own transcript is the path a bind of the parent is
        // attempted for.
        let owner = sidechain_owner(&p).expect("a sidechain has an owner");
        assert_eq!(
            owner.path,
            Path::new("/home/u/.claude-gmail/projects/-home-u-proj").join(format!("{CSID}.jsonl"))
        );
        assert_eq!(
            identity_from_path(&owner.path).unwrap().claude_session_id,
            CSID
        );
    }

    #[test]
    fn sidechain_owner_refuses_everything_that_is_not_a_sidechain() {
        // A non-UUID grandparent.
        assert!(sidechain_owner(Path::new(
            "/c/.claude/projects/p/not-a-uuid/subagents/agent-x.jsonl"
        ))
        .is_none());
        // A top-level transcript is its own session, not a sidechain.
        assert!(
            sidechain_owner(Path::new(&format!("/c/.claude/projects/p/{CSID}.jsonl"))).is_none()
        );
        // A `subagents` dir at the wrong depth (directly under projects/).
        assert!(sidechain_owner(Path::new(&format!(
            "/c/.claude/projects/{CSID}/subagents/agent-x.jsonl"
        )))
        .is_none());
        // ...or one level too deep.
        assert!(sidechain_owner(Path::new(&format!(
            "/c/.claude/projects/p/q/{CSID}/subagents/agent-x.jsonl"
        )))
        .is_none());
        // A `<uuid>/subagents/x.jsonl` outside `projects/<cwd>/`.
        assert!(sidechain_owner(Path::new(&format!(
            "/c/.claude/other/p/{CSID}/subagents/agent-x.jsonl"
        )))
        .is_none());
        // The directory is not named `subagents`.
        assert!(sidechain_owner(Path::new(&format!(
            "/c/.claude/projects/p/{CSID}/tools/agent-x.jsonl"
        )))
        .is_none());
        // Not a JSONL.
        assert!(sidechain_owner(Path::new(&format!(
            "/c/.claude/projects/p/{CSID}/subagents/agent-x.txt"
        )))
        .is_none());
    }

    #[test]
    fn only_an_explicit_unknown_mints() {
        let row = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        assert_eq!(
            decide(&RowResolution::Existing(row), None),
            Decision::Adopt(row)
        );
        assert_eq!(
            decide(&RowResolution::Unknown, Some(tenant)),
            Decision::Mint(tenant)
        );
        // An unknown with no licensed tenant is a defer, never a tenant-less mint.
        assert!(matches!(
            decide(&RowResolution::Unknown, None),
            Decision::Defer(_)
        ));
        assert!(matches!(
            decide(
                &RowResolution::Unresolved("coord down".into()),
                Some(tenant)
            ),
            Decision::Defer(_)
        ));
    }

    #[test]
    fn mint_tenant_refuses_an_ambiguous_multi_tenant_device() {
        use crate::session::tenant_pin::TenantPin;
        let (pinned, default) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(
            mint_tenant(TenantPin::Pinned(pinned), 3, Some(default)),
            Some(pinned)
        );
        assert_eq!(
            mint_tenant(TenantPin::Unpinned, 1, Some(default)),
            Some(default)
        );
        assert_eq!(mint_tenant(TenantPin::Unpinned, 2, Some(default)), None);
        assert_eq!(mint_tenant(TenantPin::Unpinned, 1, None), None);
        assert_eq!(mint_tenant(TenantPin::Unresolvable, 1, Some(default)), None);
    }

    #[test]
    fn the_ledger_spaces_attempts_per_session() {
        let l = AttemptLedger::default();
        let t0 = Instant::now();
        assert!(l.try_begin("a", t0));
        assert!(
            !l.try_begin("a", t0 + Duration::from_secs(5)),
            "inside window"
        );
        assert!(l.try_begin("b", t0), "another session is independent");
        assert!(l.try_begin("a", t0 + ATTEMPT_WINDOW), "window elapsed");
    }

    fn tailer(
        dir: &Path,
    ) -> (
        Arc<SessionTranscriptTailer>,
        Arc<AiCoordRegistrar>,
        Arc<OutboxWriter>,
    ) {
        let outbox = Arc::new(OutboxWriter::open(dir.join("outbox.jsonl")).unwrap());
        let machine_id = Uuid::new_v4();
        let registrar = Arc::new(AiCoordRegistrar::with_tenant_resolver(
            outbox.clone(),
            machine_id,
            || None,
        ));
        let emitter = Arc::new(TranscriptEmitter::new(
            outbox.clone(),
            machine_id,
            registrar.clone(),
        ));
        (
            Arc::new(SessionTranscriptTailer::new(emitter, registrar.clone())),
            registrar,
            outbox,
        )
    }

    fn transcript(dir: &Path, csid: &str, body: &str) -> std::path::PathBuf {
        let d = dir.join(".claude-paktis").join("projects").join("proj");
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join(format!("{csid}.jsonl"));
        std::fs::write(&f, body).unwrap();
        f
    }

    /// `register_inner` is gated on a process-global env var other suites
    /// toggle under their own lock, so retry briefly rather than flake.
    fn apply_retrying(
        t: &SessionTranscriptTailer,
        id: &TranscriptIdentity,
        p: &Path,
        d: &Decision,
    ) -> Option<AutoBindKind> {
        for _ in 0..100 {
            let r = apply_decision(t, id, p, d, OPEN);
            if r != Some(AutoBindKind::Deferred) {
                return r;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Some(AutoBindKind::Deferred)
    }

    #[test]
    fn mint_binds_stamps_the_account_and_replays_the_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let path = transcript(
            dir.path(),
            CSID,
            "{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n",
        );
        let id = identity_from_path(&path).unwrap();
        let tenant = Uuid::new_v4();
        t.note_seen_unbound(CSID);
        assert_eq!(
            t.coverage().sessions_unbound,
            1,
            "a seen-but-unbound transcript is a hole"
        );

        let kind = apply_retrying(&t, &id, &path, &Decision::Mint(tenant));
        assert_eq!(kind, Some(AutoBindKind::Minted));
        assert!(registrar.session_id_for(CSID).is_some(), "R4 now maps it");
        assert_eq!(t.coverage().sessions_unbound, 0, "binding clears the hole");

        let started: Vec<_> = outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Started.as_str())
            .collect();
        assert_eq!(started.len(), 1, "exactly one Started row");
        assert_eq!(started[0].payload["account_label"], ".claude-paktis");
        assert_eq!(started[0].payload["tenant_id"], tenant.to_string());
        assert_eq!(
            started[0].payload["config_dir"],
            dir.path().join(".claude-paktis").to_str().unwrap()
        );
        assert_eq!(started[0].payload["claude_code_session_id"], CSID);
        assert!(
            outbox
                .pending()
                .unwrap()
                .iter()
                .any(|r| r.event_kind == SessionEventKind::OutputChunk.as_str()),
            "the unsent prefix was backfilled"
        );
    }

    #[test]
    fn adopt_binds_to_coords_row_and_writes_no_started() {
        let dir = tempfile::tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let path = transcript(dir.path(), CSID, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        let row = Uuid::new_v4();

        let kind = apply_retrying(&t, &id, &path, &Decision::Adopt(row));
        assert_eq!(kind, Some(AutoBindKind::Adopted));
        assert_eq!(registrar.session_id_for(CSID), Some(row));
        assert!(
            !outbox
                .pending()
                .unwrap()
                .iter()
                .any(|r| r.event_kind == SessionEventKind::Started.as_str()),
            "an adopted row already exists coord-side"
        );
        // ...but its account / config dir (stamped only by coord's create) ride a
        // heartbeat-free PATCH, addressed to the adopted row.
        let patch: Vec<_> = outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::StateChange.as_str())
            .collect();
        assert_eq!(patch.len(), 1, "{patch:?}");
        assert_eq!(patch[0].session_id, row);
        assert_eq!(patch[0].payload["account_label"], id.account_label.as_str());
        assert_eq!(patch[0].payload["config_dir"], id.config_dir.as_str());
        assert_eq!(patch[0].payload["no_heartbeat"], true);
        // A second pass never re-registers or double-counts.
        assert_eq!(
            apply_decision(&t, &id, &path, &Decision::Mint(Uuid::new_v4()), OPEN),
            None
        );
        assert_eq!(registrar.session_id_for(CSID), Some(row));
    }

    #[test]
    fn defer_and_consent_off_bind_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (t, registrar, _outbox) = tailer(dir.path());
        let path = transcript(dir.path(), CSID, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();

        assert_eq!(
            apply_decision(&t, &id, &path, &Decision::Defer("coord down".into()), OPEN),
            Some(AutoBindKind::Deferred)
        );
        // The transcript gate closed: bind_and_replay refuses before
        // registering anything.
        assert_eq!(
            apply_decision(&t, &id, &path, &Decision::Mint(Uuid::new_v4()), CLOSED),
            Some(AutoBindKind::Deferred)
        );
        assert!(registrar.session_id_for(CSID).is_none());
    }

    #[test]
    fn an_undelivered_started_row_is_found_so_a_mint_adopts_it() {
        let dir = tempfile::tempdir().unwrap();
        let (t, _registrar, outbox) = tailer(dir.path());
        assert_eq!(t.pending_started_row(CSID), None);
        let row = Uuid::new_v4();
        outbox
            .record(
                Uuid::new_v4(),
                row,
                SessionEventKind::Started,
                serde_json::json!({ "id": row, "claude_code_session_id": CSID }),
            )
            .unwrap();
        assert_eq!(t.pending_started_row(CSID), Some(row));
        assert_eq!(
            t.pending_started_row("00000000-0000-4000-8000-000000000000"),
            None,
            "another session's pending Started is not this one's"
        );
    }

    /// Plan `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced`
    /// D1: a live pane pinned to `CSID` bound to `row`, its scope `tenant`.
    fn host_on_live_pane(
        r: &AiCoordRegistrar,
        row: Arc<Mutex<Option<Uuid>>>,
        tenant: NewSessionTenant,
    ) {
        host_on_live_pane_for(r, CSID, row, tenant);
    }

    /// [`host_on_live_pane`] for the session `csid`.
    fn host_on_live_pane_for(
        r: &AiCoordRegistrar,
        csid: &str,
        row: Arc<Mutex<Option<Uuid>>>,
        tenant: NewSessionTenant,
    ) {
        let pin = row.clone();
        let csid = csid.to_string();
        r.attach_terminal_coord_lookup(move |c| {
            (c == csid).then(|| *pin.lock().unwrap()).flatten()
        });
        r.attach_pane_row_tenant(move |q| {
            (*row.lock().unwrap() == Some(q)).then_some(
                crate::claude_session::pane_row_owner::PaneRowFacts {
                    tenant,
                    bound_at_ms: Some(1),
                    bind_seq: Some(1),
                },
            )
        });
    }

    /// The `state_change` rows queued for `row`.
    fn state_changes_for(outbox: &OutboxWriter, row: Uuid) -> Vec<serde_json::Value> {
        outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.session_id == row && r.event_kind == "state_change")
            .map(|r| r.payload)
            .collect()
    }

    /// Spaceship 2026-12-20: with transcript sync closed nothing is bound, yet
    /// the hosting pane's OWN row still gets its account label — the label
    /// alone (no `config_dir`, no heartbeat), under the row's tenant, and only
    /// once per (row, tenant).
    #[test]
    fn a_closed_gate_still_stamps_the_live_panes_row_with_its_account() {
        let dir = tempfile::tempdir().unwrap();
        let (t, r, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let path = transcript(dir.path(), &csid, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        assert_eq!(id.account_label, ".claude-paktis");
        let (pane_row, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        let row = Arc::new(Mutex::new(Some(pane_row)));
        let pane_tenant = Arc::new(Mutex::new(NewSessionTenant::Stated(tenant)));
        {
            let (pin, csid) = (row.clone(), csid.clone());
            r.attach_terminal_coord_lookup(move |c| {
                (c == csid).then(|| *pin.lock().unwrap()).flatten()
            });
            let (row, pane_tenant) = (row.clone(), pane_tenant.clone());
            r.attach_pane_row_tenant(move |q| {
                (*row.lock().unwrap() == Some(q)).then(|| {
                    crate::claude_session::pane_row_owner::PaneRowFacts {
                        tenant: *pane_tenant.lock().unwrap(),
                        bound_at_ms: Some(1),
                        bind_seq: Some(1),
                    }
                })
            });
        }

        let due = account_stamp_due(&t, &id);
        assert_eq!(due, Some((pane_row, NewSessionTenant::Stated(tenant))));
        // `registration_enabled` is a process-global env var other suites
        // toggle under their own lock: retry briefly rather than flake.
        let mut wrote = false;
        for _ in 0..100 {
            if t.stamp_live_pane_account(
                pane_row,
                NewSessionTenant::Stated(tenant),
                &id.account_label,
            ) {
                wrote = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(wrote, "the stamp was queued");
        let rows = state_changes_for(&outbox, pane_row);
        assert_eq!(rows.len(), 1, "{rows:?}");
        let p = &rows[0];
        assert_eq!(p["account_label"], ".claude-paktis");
        assert_eq!(p["tenant_id"], serde_json::json!(tenant));
        assert_eq!(p["no_heartbeat"], true);
        assert!(
            p.get("config_dir").is_none(),
            "the local path stays gated: {p}"
        );
        assert!(r.session_id_for(&csid).is_none(), "nothing was bound");

        // The lookup is throttled per session: inside the window nothing is
        // looked up, whatever changed.
        *pane_tenant.lock().unwrap() = NewSessionTenant::Stated(Uuid::new_v4());
        assert_eq!(account_stamp_due(&t, &id), None, "throttled");
        *pane_tenant.lock().unwrap() = NewSessionTenant::Stated(tenant);
        // Once per (row, tenant), each check past the throttle.
        STAMP_LEDGER.forget(&csid);
        assert_eq!(account_stamp_due(&t, &id), None, "already stamped");
        // A re-decided tenant (runner#3751's late row) is stamped again.
        let other = Uuid::new_v4();
        *pane_tenant.lock().unwrap() = NewSessionTenant::Stated(other);
        STAMP_LEDGER.forget(&csid);
        assert_eq!(
            account_stamp_due(&t, &id),
            Some((pane_row, NewSessionTenant::Stated(other)))
        );
        // A failed write forgets only its own record: an older failure does
        // not erase the newer stamp.
        forget_account_stamp(&csid, pane_row, NewSessionTenant::Stated(tenant));
        STAMP_LEDGER.forget(&csid);
        assert_eq!(account_stamp_due(&t, &id), None, "the newer stamp stands");
        // A refused row has no slot: nothing is due, and nothing is written.
        *pane_tenant.lock().unwrap() = NewSessionTenant::Refused;
        STAMP_LEDGER.forget(&csid);
        assert_eq!(account_stamp_due(&t, &id), None);
        assert!(!t.stamp_live_pane_account(pane_row, NewSessionTenant::Refused, ".claude-x"));
        // No live pane hosts it: nothing is due (coord is never asked).
        *row.lock().unwrap() = None;
        STAMP_LEDGER.forget(&csid);
        assert_eq!(account_stamp_due(&t, &id), None);
    }

    /// End to end through the watcher's entry point: transcript sync pinned
    /// OFF, a live pane hosting the transcript — no binding, and one
    /// account-label row queued for the pane's row.
    #[tokio::test]
    async fn spawn_ensure_bound_with_sync_off_queues_only_the_account_label() {
        use crate::egress::test_support::pin;
        use crate::egress::{Flow, Level};
        let _off = pin(Flow::TranscriptSync, Level::Off);
        assert!(!crate::egress::transcript_sync_permitted());
        let dir = tempfile::tempdir().unwrap();
        let (t, r, outbox) = tailer(dir.path());
        let csid = Uuid::new_v4().to_string();
        let path = transcript(dir.path(), &csid, "{\"type\":\"user\"}\n");
        let pane_row = Uuid::new_v4();
        host_on_live_pane_for(
            &r,
            &csid,
            Arc::new(Mutex::new(Some(pane_row))),
            NewSessionTenant::Undetermined,
        );
        let mut rows = Vec::new();
        for _ in 0..200 {
            // Past the throttle each time: a write `registration_enabled`
            // refused (another suite's toggle) is retried here, not 60 s on.
            STAMP_LEDGER.forget(&csid);
            spawn_ensure_bound(&t, &path);
            tokio::time::sleep(Duration::from_millis(10)).await;
            rows = state_changes_for(&outbox, pane_row);
            if !rows.is_empty() {
                break;
            }
        }
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["account_label"], ".claude-paktis");
        // An Undetermined row is sent under the device default, unstamped.
        assert!(rows[0].get("tenant_id").is_none(), "{}", rows[0]);
        assert!(r.session_id_for(&csid).is_none(), "nothing was bound");
        // Later appends queue nothing more, throttled or not.
        spawn_ensure_bound(&t, &path);
        STAMP_LEDGER.forget(&csid);
        spawn_ensure_bound(&t, &path);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(state_changes_for(&outbox, pane_row).len(), 1);
    }

    /// A resolver that counts its calls and answers `answer`, running
    /// `during` while "in flight".
    fn counting_resolver(
        calls: Arc<std::sync::atomic::AtomicUsize>,
        answer: RowResolution,
        during: impl FnOnce() + Send + 'static,
    ) -> impl FnOnce(String) -> std::future::Ready<RowResolution> {
        move |_csid| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            during();
            std::future::ready(answer)
        }
    }

    /// D1: a transcript whose id a live pane pins adopts that pane's own row,
    /// stamped with the pane row's tenant — and coord is never asked.
    #[tokio::test]
    async fn a_live_panes_transcript_adopts_the_panes_row_without_asking_coord() {
        let dir = tempfile::tempdir().unwrap();
        let (t, r, outbox) = tailer(dir.path());
        let path = transcript(dir.path(), CSID, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        let (pane_row, tenant) = (Uuid::new_v4(), Uuid::new_v4());
        host_on_live_pane(
            &r,
            Arc::new(Mutex::new(Some(pane_row))),
            NewSessionTenant::Stated(tenant),
        );
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stale = Uuid::new_v4();
        let decision = bind_one_with(
            &t,
            id.clone(),
            &path,
            counting_resolver(calls.clone(), RowResolution::Existing(stale), || {}),
        )
        .await;
        let expected = Decision::AdoptLivePane {
            row: pane_row,
            tenant: NewSessionTenant::Stated(tenant),
        };
        assert_eq!(decision, expected);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "coord was never asked"
        );
        assert_eq!(
            bind_scope(&decision),
            crate::egress::SessionScope::Tenant(tenant)
        );

        // The bind itself (bind_one_with's own apply was refused: nothing pins
        // this tenant's switch, so it reads UNKNOWN — apply again with the
        // gate open; a bound key answers None).
        let kind = apply_retrying(&t, &id, &path, &decision);
        assert!(
            matches!(kind, Some(AutoBindKind::AdoptedLivePane) | None),
            "{kind:?}"
        );
        assert_eq!(r.session_id_for(CSID), Some(pane_row));
        assert_eq!(r.recorded_tenant(CSID), Some(tenant));
        assert!(
            !outbox
                .pending()
                .unwrap()
                .iter()
                .any(|row| row.session_id == stale),
            "nothing addressed coord's stale pick"
        );
    }

    /// Regression: a transcript no live pane hosts still asks coord, and
    /// adopts coord's row as before.
    #[tokio::test]
    async fn a_transcript_no_pane_hosts_still_asks_coord() {
        let dir = tempfile::tempdir().unwrap();
        let (t, r, _outbox) = tailer(dir.path());
        let path = transcript(dir.path(), CSID, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        host_on_live_pane(
            &r,
            Arc::new(Mutex::new(None)),
            NewSessionTenant::Undetermined,
        );
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let coords = Uuid::new_v4();
        let decision = bind_one_with(
            &t,
            id,
            &path,
            counting_resolver(calls.clone(), RowResolution::Existing(coords), || {}),
        )
        .await;
        assert_eq!(decision, Decision::Adopt(coords));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// D1's re-check: a pane bound WHILE coord's answer is in flight is
    /// adopted instead of coord's (stale) pick.
    #[tokio::test]
    async fn a_pane_bound_while_coord_answers_is_adopted_instead_of_coords_pick() {
        let dir = tempfile::tempdir().unwrap();
        let (t, r, _outbox) = tailer(dir.path());
        let path = transcript(dir.path(), CSID, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        let bound: Arc<Mutex<Option<Uuid>>> = Arc::new(Mutex::new(None));
        host_on_live_pane(&r, bound.clone(), NewSessionTenant::Undetermined);
        let pane_row = Uuid::new_v4();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let decision = bind_one_with(
            &t,
            id,
            &path,
            counting_resolver(
                calls.clone(),
                RowResolution::Existing(Uuid::new_v4()),
                move || *bound.lock().unwrap() = Some(pane_row),
            ),
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            decision,
            Decision::AdoptLivePane {
                row: pane_row,
                tenant: NewSessionTenant::Undetermined,
            }
        );
        assert_eq!(
            bind_scope(&decision),
            crate::egress::SessionScope::Unresolved,
            "an unresolved pane scope is judged under the strictest tenant"
        );
    }

    #[test]
    fn autobind_outcomes_reach_the_coverage_report() {
        let dir = tempfile::tempdir().unwrap();
        let (t, _r, _o) = tailer(dir.path());
        t.note_autobind(AutoBindKind::Adopted);
        t.note_autobind(AutoBindKind::Minted);
        t.note_autobind(AutoBindKind::Minted);
        t.note_autobind(AutoBindKind::Deferred);
        t.note_autobind(AutoBindKind::AdoptedLivePane);
        let c = t.coverage();
        assert_eq!(
            (
                c.autobind_adopted,
                c.autobind_minted,
                c.autobind_deferred,
                c.autobind_adopted_live_pane
            ),
            (1, 2, 1, 1),
            "a live-pane adoption is counted apart from coord's pick"
        );
        let served = serde_json::to_value(&c).unwrap();
        assert_eq!(served["autobind_adopted_live_pane"], 1, "{served}");
    }

    fn lifecycle_rec(
        csid: &str,
        provider: &str,
    ) -> crate::session::session_lifecycle_store::TerminalSessionRecord {
        let mut rec = crate::session::session_lifecycle_store::TerminalSessionRecord {
            claude_session_id: csid.to_string(),
            config_dir: None,
            working_dir: None,
            page_id: "default".to_string(),
            zone_index: 0,
            title: None,
            terminal_id: "t".to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "closed".to_string(),
            closed_at: None,
            close_reason: None,
            provider: provider.to_string(),
            origin: None,
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: None,
            handle: None,
            account_label: None,
            account_wrapper: None,
            session_name: None,
            name_source: None,
            tenant_id: None,
            task_run_id: None,
            bypass_permissions: None,
            restored_from_boot_at: None,
            restore_tier: None,
            finished_at: None,
            wind_down_outcome: None,
            wind_down_at: None,
            wind_down_arm: None,
            finish_reason: None,
            finish_synced: false,
            finish_coord_session_id: None,
            finish_coord_readdressed: false,
            spawn_device_default: None,
            adopted_from: None,
            last_session_start_at: None,
            gate_id: None,
            gate_consuming_device_id: None,
            gate_bound_boot_ms: None,
            gate_dispatched_at: None,
        };
        rec.working_dir = Some("/w".into());
        rec
    }

    #[test]
    fn one_owed_bind_schedule_runs_per_session_at_a_time() {
        let csid = "owed-claim-test-session";
        let first = claim_owed_bind(csid).expect("the first claim wins");
        assert!(
            claim_owed_bind(csid).is_none(),
            "a second schedule for the same session is refused while one runs"
        );
        assert!(
            claim_owed_bind("owed-claim-test-other").is_some(),
            "another session is independent"
        );
        drop(first);
        assert!(
            claim_owed_bind(csid).is_some(),
            "the claim is released when the schedule ends"
        );
    }

    #[test]
    fn the_owed_finish_bind_starts_immediately_and_backs_off() {
        assert_eq!(
            OWED_BIND_BACKOFF[0],
            Duration::ZERO,
            "no throttle on attempt 1"
        );
        assert!(
            OWED_BIND_BACKOFF.windows(2).all(|w| w[0] < w[1]),
            "strictly increasing backoff"
        );
    }

    #[test]
    fn lifecycle_targets_cover_every_claude_record_with_a_transcript() {
        let other = "11111111-1111-4111-8111-111111111111";
        let missing = "22222222-2222-4222-8222-222222222222";
        let recs = vec![
            lifecycle_rec(CSID, "claude"),
            lifecycle_rec(other, "gemini"),
            lifecycle_rec(missing, "claude"),
        ];
        let t = lifecycle_transcript_targets(&recs, |_, _, id| {
            (id != missing).then(|| std::path::PathBuf::from(format!("/x/{id}.jsonl")))
        });
        assert_eq!(t.len(), 1, "gemini and transcript-less records are skipped");
        assert_eq!(t[0].0, CSID);
    }

    #[test]
    fn a_bound_lifecycle_session_delivers_its_owed_finish_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let (t, registrar, outbox) = tailer(dir.path());
        let store = Arc::new(
            crate::session::session_lifecycle_store::SessionLifecycleStore::open(
                dir.path().join("terminal-sessions.json"),
            )
            .unwrap(),
        );
        registrar.attach_lifecycle_store(store.clone());
        store.record_open(lifecycle_rec(CSID, "claude"));
        // Finish BEFORE any coord row exists: stays local-only.
        let fin = store
            .set_finished(CSID, true, Some("dismissed".into()))
            .unwrap();
        assert_eq!(
            registrar.finish_session(CSID, fin.record.finished_at),
            crate::session::session_lifecycle_store::FinishSync::LocalOnly(
                crate::session::session_lifecycle_store::LocalOnlyReason::NoCoordSession
            )
        );

        let path = transcript(dir.path(), CSID, "{\"type\":\"user\"}\n");
        let id = identity_from_path(&path).unwrap();
        assert_eq!(
            apply_retrying(&t, &id, &path, &Decision::Mint(Uuid::new_v4())),
            Some(AutoBindKind::Minted)
        );
        let finished: Vec<_> = outbox
            .pending()
            .unwrap()
            .into_iter()
            .filter(|r| r.event_kind == SessionEventKind::Finished.as_str())
            .collect();
        assert_eq!(finished.len(), 1, "binding delivers the owed mark");
        assert_eq!(finished[0].payload["finish_reason"], "dismissed");
    }
}
