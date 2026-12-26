//! Report a session found LIVE IN TWO PROCESSES (plan
//! `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`,
//! Phase 5) — report-only.
//!
//! On 2026-10-21 session `0c4e3025` ran as pid 46416 (tiohorst) AND pid 51860
//! (lukas, the migration's resume) for hours, both appending to diverging
//! transcripts, and nothing said so. Claude Code's own registry
//! (`<config>/sessions/<pid>.json`) shows it directly: two VALID interactive
//! rows naming one `sessionId`.
//!
//! Only rows that pass the ONE validity rule
//! ([`registry_row_validity`](crate::session::claude_session_registry::registry_row_validity))
//! and are `kind == interactive` count: raw rows include stale files whose
//! pid has since been reused, which would read as duplicates that are not
//! forks. A row of UNKNOWN validity is never a holder, but it can stop
//! the detector from saying "no duplicates" (2026-10-23 review fixes 2 and 3):
//! an unreadable process table, a `sessions/` dir that could not be listed, a
//! live claude's registry file too torn to read its id, a row of unknown
//! validity naming an id another row also names, or a registry in which NO
//! interactive row validated at all (the off-Windows `procStart` clock, see
//! `claude_session_registry`) each make the verdict UNKNOWN when nothing was
//! found. A pair of VALID holders is reported whatever else is unknown.
//!
//! The migration's own hand-off (old pane still alive while the resumed pane
//! is proven — up to `respawn_liveness::RESUME_LIVENESS_DEADLINE` per attempt
//! over `MAX_RESPAWN_ATTEMPTS` attempts, minutes rather than seconds) is
//! excluded: a group with a holder on a terminal the store has marked
//! superseded, or on a terminal / session whose migration hand-off is still
//! held open or ended within `HANDOFF_WINDOW_MS`
//! ([`crate::terminal::migration_handoff`]).
//!
//! It NEVER closes, signals or modifies either process
//! [policy: exercising-a-live-surface-is-state-neutral case 2]: one `warn!`
//! per new occurrence and one best-effort coord finding.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::json;

use crate::session::claude_session_registry::{RawRegistry, RegistryRow, RowValidity, UnknownRow};
use crate::session::reconcile::LivePty;
use crate::session::session_lifecycle_store::SessionLifecycleStore;
use crate::terminal::graceful_exit::PaneLook;

/// One process holding a duplicated session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    /// The runner pane whose subtree hosts the pid; `None` for a claude the
    /// runner does not host (a plain terminal window).
    pub terminal_id: Option<String>,
    pub config_dir: PathBuf,
}

/// One session id held by ≥ 2 valid interactive processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateHost {
    pub session_id: String,
    /// Sorted by pid.
    pub holders: Vec<Holder>,
}

impl DuplicateHost {
    fn dedupe_key(&self) -> (String, Vec<u32>) {
        (
            self.session_id.clone(),
            self.holders.iter().map(|h| h.pid).collect(),
        )
    }
}

/// The detector's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplicateVerdict {
    /// The registry could not be validated — say nothing about duplicates.
    Unknown(String),
    /// Observed; empty means "no duplicates seen", which is only sayable
    /// because the table was read.
    Observed(Vec<DuplicateHost>),
}

/// What to exclude as the migration's own hand-off. Shared by this detector
/// and the session binder's provider rung / confirmed re-bind
/// (`session::reconcile::provider_rung`), which must not bind either side of a
/// hand-off (2026-10-23 review fix 1).
#[derive(Debug, Clone, Default)]
pub struct HandoffExclusions {
    /// Terminals marked by `store.mark_terminal_superseded`, or respawned by
    /// a migration whose hand-off is held or within its tail window.
    pub terminals: HashSet<String>,
    /// Sessions whose migration hand-off is held or within its tail window.
    pub sessions: HashSet<String>,
}

impl HandoffExclusions {
    /// The exclusions as of `now_ms`: the store's superseded terminals plus the
    /// migration ledger's recent respawns
    /// ([`crate::terminal::migration_handoff::recent_migration_handoffs`]).
    /// Read it AFTER any await in the caller, so a migration that completed
    /// during that await is seen.
    pub fn current(store: &SessionLifecycleStore, now_ms: i64) -> Self {
        let (mut terminals, sessions) =
            crate::terminal::migration_handoff::recent_migration_handoffs(now_ms);
        terminals.extend(store.superseded_terminal_ids());
        Self {
            terminals,
            sessions,
        }
    }

    /// Whether a pane / session pair is part of a hand-off.
    pub fn excludes(&self, terminal_id: Option<&str>, session_id: &str) -> bool {
        terminal_id.is_some_and(|t| self.terminals.contains(t))
            || self.sessions.contains(session_id)
    }
}

/// Pure detector.
///
/// `table_readable` is the snapshot read's verdict (`false` ⇒ `Unknown`).
/// `pid_terminals` maps each claude pid hosted in a live pane to its terminal.
///
/// Rows of UNKNOWN validity are first thinned exactly as
/// `terminal::migration_identity::decide_migration_identity` thins them: one
/// process writes one file, so an unknown row for a pid that also has a VALID
/// row is a dead predecessor's and is disregarded. What remains decides
/// whether an empty result may be said (see the module doc).
pub fn detect_duplicate_hosts(
    table_readable: bool,
    rows: &[RegistryRow],
    pid_terminals: &HashMap<u32, String>,
    exclusions: &HandoffExclusions,
) -> DuplicateVerdict {
    if !table_readable
        || rows
            .iter()
            .any(|r| r.validity == RowValidity::Unknown(UnknownRow::ProcessTableUnreadable))
    {
        return DuplicateVerdict::Unknown("process table unreadable".into());
    }
    if let Some(r) = rows
        .iter()
        .find(|r| r.validity == RowValidity::Unknown(UnknownRow::RegistryDirUnreadable))
    {
        return DuplicateVerdict::Unknown(format!(
            "the registry could not be listed under {:?}",
            r.config_dir
        ));
    }
    let valid_pids: HashSet<u32> = rows
        .iter()
        .filter(|r| r.validity.is_valid())
        .map(|r| r.pid)
        .collect();
    let rows: Vec<&RegistryRow> = rows
        .iter()
        .filter(|r| !(r.validity.is_unknown() && valid_pids.contains(&r.pid)))
        .collect();
    let excluded = |r: &RegistryRow| {
        exclusions.excludes(pid_terminals.get(&r.pid).map(String::as_str), &r.session_id)
    };

    let mut by_sid: BTreeMap<&str, Vec<&RegistryRow>> = BTreeMap::new();
    for r in rows
        .iter()
        .copied()
        .filter(|r| r.validity.is_valid() && r.is_interactive())
    {
        by_sid.entry(r.session_id.as_str()).or_default().push(r);
    }
    let mut out = Vec::new();
    for (sid, mut group) in by_sid {
        group.sort_by_key(|r| r.pid);
        group.dedup_by_key(|r| r.pid);
        if group.len() < 2 || group.iter().any(|r| excluded(r)) {
            continue;
        }
        let holders: Vec<Holder> = group
            .iter()
            .map(|r| Holder {
                pid: r.pid,
                terminal_id: pid_terminals.get(&r.pid).cloned(),
                config_dir: r.config_dir.clone(),
            })
            .collect();
        out.push(DuplicateHost {
            session_id: sid.to_string(),
            holders,
        });
    }
    if !out.is_empty() {
        return DuplicateVerdict::Observed(out);
    }

    // Nothing found. May "no duplicates" be said?
    let unknown: Vec<&RegistryRow> = rows
        .iter()
        .copied()
        .filter(|r| r.validity.is_unknown() && r.is_interactive() && !excluded(r))
        .collect();
    let Some(first) = unknown.first() else {
        return DuplicateVerdict::Observed(out);
    };
    // Fix 3: no interactive row validated at all (the unverified clock) —
    // nothing could have been found, so finding nothing proves nothing.
    if !rows
        .iter()
        .any(|r| r.validity.is_valid() && r.is_interactive())
    {
        return DuplicateVerdict::Unknown(format!(
            "no interactive registry row validated ({} of unknown validity, e.g. pid {}: {})",
            unknown.len(),
            first.pid,
            unknown_reason(first)
        ));
    }
    // Fix 2: a torn file may hold any id; an unknown row naming an id another
    // non-stale row names may be its second holder.
    for u in &unknown {
        if u.session_id.is_empty() {
            return DuplicateVerdict::Unknown(format!(
                "pid {}'s registry file could not be read — it may hold any session",
                u.pid
            ));
        }
        let paired = rows.iter().any(|r| {
            r.pid != u.pid
                && r.session_id == u.session_id
                && r.is_interactive()
                && !matches!(r.validity, RowValidity::Stale(_))
        });
        if paired {
            return DuplicateVerdict::Unknown(format!(
                "pid {} may also hold session {} (row validity unknown: {})",
                u.pid,
                u.session_id,
                unknown_reason(u)
            ));
        }
    }
    DuplicateVerdict::Observed(out)
}

fn unknown_reason(r: &RegistryRow) -> &'static str {
    match r.validity {
        RowValidity::Unknown(why) => why.as_str(),
        _ => "not unknown",
    }
}

/// How many consecutive OBSERVED ticks a reported occurrence must be absent
/// before it is forgotten (and so reported again if it recurs). A holder
/// whose row flickers out for a tick or two — a torn file, a CIM row missing
/// once — no longer re-posts the same finding (2026-10-23 review fix 5).
pub const FORGET_AFTER_ABSENT_TICKS: u32 = 3;

/// Dedupe across ticks: one report per `(sid, pid set)` while it persists. A
/// group absent for [`FORGET_AFTER_ABSENT_TICKS`] observed ticks in a row is
/// forgotten; one that then recurs is reported again. An `Unknown` tick never
/// reaches the reporter, so it leaves the memory untouched.
#[derive(Debug, Default)]
pub struct DuplicateReporter {
    /// Reported occurrence → consecutive observed ticks it has been absent.
    reported: HashMap<(String, Vec<u32>), u32>,
}

impl DuplicateReporter {
    /// The occurrences in `found` not reported before (or forgotten since).
    pub fn new_occurrences(&mut self, found: &[DuplicateHost]) -> Vec<DuplicateHost> {
        let current: HashSet<(String, Vec<u32>)> = found.iter().map(|d| d.dedupe_key()).collect();
        let fresh = found
            .iter()
            .filter(|d| !self.reported.contains_key(&d.dedupe_key()))
            .cloned()
            .collect();
        for (key, absent) in self.reported.iter_mut() {
            *absent = if current.contains(key) {
                0
            } else {
                *absent + 1
            };
        }
        self.reported
            .retain(|_, absent| *absent < FORGET_AFTER_ABSENT_TICKS);
        for key in current {
            self.reported.insert(key, 0);
        }
        fresh
    }
}

fn reporter() -> &'static Mutex<DuplicateReporter> {
    static CELL: std::sync::OnceLock<Mutex<DuplicateReporter>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| Mutex::new(DuplicateReporter::default()))
}

/// `pid → terminal_id` for every claude pid in a live pane's subtree, read
/// through [`PaneLook::claude_pids`] (an image-proven `claude` or one Claude
/// Code's registry names, so an npm-installed claude counts — the image-only
/// subtree read this used is gone from `process_tree`). A pane whose reading
/// is UNDECIDED contributes no pid: its holders are then reported without a
/// terminal, and a hand-off exclusion keyed on that terminal cannot match —
/// report-only, so the cost is a possible extra warning, never an action.
pub fn pane_claude_pids(live: &[LivePty], look: &PaneLook) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    for pty in live {
        let Some(root) = pty.pid else { continue };
        let Ok(pids) = look.claude_pids(root) else {
            continue;
        };
        for pid in pids {
            out.insert(pid, pty.terminal_id.clone());
        }
    }
    out
}

fn describe(d: &DuplicateHost) -> String {
    d.holders
        .iter()
        .map(|h| {
            format!(
                "pid {} (pane {}, config {})",
                h.pid,
                h.terminal_id
                    .as_deref()
                    .unwrap_or("none — not a runner pane"),
                h.config_dir.display()
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Called once per (unguarded) session-lifecycle poll tick with that tick's
/// snapshot and its ONE registry read — read on the blocking pool by the tick
/// and shared with the binder's passes (2026-10-23 review fix 8), so the
/// detection itself does no disk I/O. Validates, detects, warns once per new
/// occurrence, and posts each new occurrence to coord in a detached task —
/// whose owner read and credential resolution (which DO read
/// `paired_user.json` and the token store) run on the blocking pool inside
/// [`post_session_finding`], never on this tick. Returns the verdict (for
/// tests/logging).
pub fn run_duplicate_hosts_pass(
    store: &SessionLifecycleStore,
    live: &[LivePty],
    look: &PaneLook,
    registry: &RawRegistry,
) -> DuplicateVerdict {
    let snapshot = look.snapshot();
    // A stale memo is as unknown as a failed read (`ProcessSnapshot::stale`).
    let table_readable = !snapshot.stale && !snapshot.names.is_empty();
    let rows = if table_readable {
        crate::session::claude_session_registry::rows_from_raw(registry, snapshot)
    } else {
        Vec::new()
    };
    let exclusions = HandoffExclusions::current(store, chrono::Utc::now().timestamp_millis());
    let verdict = detect_duplicate_hosts(
        table_readable,
        &rows,
        &pane_claude_pids(live, look),
        &exclusions,
    );
    let DuplicateVerdict::Observed(found) = &verdict else {
        tracing::debug!(
            ?verdict,
            "duplicate hosts: registry not readable this tick — UNKNOWN"
        );
        return verdict;
    };
    let fresh = reporter()
        .lock()
        .map(|mut r| r.new_occurrences(found))
        .unwrap_or_default();
    for d in fresh {
        let holders = describe(&d);
        // The finding is the SESSION's, so it files under the session's
        // expected tenant ([`read_session_owner`], resolved off this tick) —
        // never the pin read now.
        let owner_record = store.get(&d.session_id);
        tracing::warn!(
            claude_session = %d.session_id,
            holders = %holders,
            "duplicate hosts: one session is live in more than one process — the conversation has forked; nothing was closed (close the unwanted pane by hand)"
        );
        tauri::async_runtime::spawn(post_duplicate_finding(d, holders, owner_record));
    }
    verdict
}

/// One best-effort coord finding through the device-authed findings door —
/// the same route and body shape (`title`, `body`, `kind`, `topic`,
/// `resource_keys`; coord's `PostFindingBody` is `deny_unknown_fields`) as
/// `mcp_api::post_coord_mcp_drift_finding` / `coord_outside_observer::post_finding`.
/// One attempt, 10 s, warn-and-continue.
async fn post_duplicate_finding(
    d: DuplicateHost,
    holders: String,
    owner_record: Option<crate::session::session_lifecycle_store::TerminalSessionRecord>,
) {
    post_session_finding(
        finding_body(&d, &holders),
        d.session_id.clone(),
        owner_record,
        "duplicate hosts",
    )
    .await;
}

/// A session's owning tenant as [`session_owner`] resolved it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionOwner {
    /// The session's expected tenant.
    Known(uuid::Uuid),
    /// No leg of the expected-tenant order names a tenant: no stamp on the
    /// row, no data-plane tenant, and no recorded, resolvable spawn default.
    NotRecorded,
    /// The winning leg names something that is not a uuid. Only the row's
    /// stamp can (the other two legs are uuids by type); it is NOT a
    /// fall-through to the next leg, because the spawn did name an owner.
    NotAUuid,
}

impl SessionOwner {
    fn tenant(self) -> Option<uuid::Uuid> {
        match self {
            SessionOwner::Known(t) => Some(t),
            SessionOwner::NotRecorded | SessionOwner::NotAUuid => None,
        }
    }
}

/// The session's owning tenant: EXACTLY the tenant the session-info tenancy
/// report expects for it ([`crate::commands::session_info::expected_tenant`],
/// over the same three leg readers): the row's stamp, else the hosting
/// terminal's live data-plane tenant, else the machine's default as RECORDED
/// AT THE SPAWN and resolvable then
/// ([`SpawnDefaultRead::compared_tenant`](crate::commands::session_info::SpawnDefaultRead::compared_tenant)).
///
/// What the value is: the tenant this session's coord rows are expected to
/// carry — the one the report calls "agree" when the credential matches it.
/// It is never the pin read now: a default switched after the spawn is not
/// one of the legs, and `default_binding` is consulted only where the report
/// consults it (a `Device` data plane, which presents that binding).
///
/// Pure: the two live reads are parameters, made by [`read_session_owner`]
/// exactly as `read_session_tenancy` makes them.
pub(crate) fn session_owner(
    rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
    data_plane: Option<crate::auth::TenantScope>,
    default_binding: crate::auth::BindingTenantRead,
) -> SessionOwner {
    use crate::commands::session_info::{
        data_plane_leg, expected_tenant, row_tenant_leg, SpawnDefaultRead,
    };
    let data_plane = data_plane_leg(data_plane, default_binding);
    let spawn_default = SpawnDefaultRead::from_record(rec)
        .compared_tenant()
        .map(|t| t.to_string());
    match expected_tenant(
        row_tenant_leg(rec.tenant_id.as_deref()),
        data_plane.tenant_id.as_deref(),
        spawn_default.as_deref(),
    ) {
        None => SessionOwner::NotRecorded,
        Some(t) => uuid::Uuid::parse_str(t).map_or(SessionOwner::NotAUuid, SessionOwner::Known),
    }
}

/// [`session_owner`] over the live reads `read_session_tenancy` makes: the
/// hosting terminal's data-plane scope and the default-binding probe.
pub(crate) fn read_session_owner(
    rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
) -> SessionOwner {
    use tauri::Manager;
    let terminal_row = crate::tauri_app_handle::current()
        .and_then(|app| {
            app.try_state::<std::sync::Arc<crate::terminal::TerminalManager>>()
                .and_then(|tm| tm.get(&rec.terminal_id))
        })
        .and_then(|t| t.coord_session_id());
    session_owner(
        rec,
        crate::commands::session_info::data_plane_scope_of_row(terminal_row),
        crate::auth::default_binding_tenant_probe(),
    )
}

/// Why a session-keyed finding was NOT posted — logged as the LOCAL cause, so
/// a finding withheld here never reads as coord refusing it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FindingWithheld {
    /// The owner could not be resolved and `paired_user.json` could not be
    /// read, so whether this device is bound to one tenant or several is
    /// unknown (an unpaired runner, a torn file).
    BindingsUnreadable,
    /// The owner is known and this device holds no credential for it.
    OwnerUnpresentable(uuid::Uuid),
    /// The owner could not be resolved ([`SessionOwner::NotRecorded`] or
    /// [`SessionOwner::NotAUuid`]) and the device is bound to more than one
    /// tenant, so no credential is the session's.
    OwnerUnknownOnMultiBound {
        owner: SessionOwner,
        bindings: usize,
    },
    /// The scope was decided and the bearer layer's own selection resolved no
    /// credential for it (an expired single slot, an absent one).
    NoCredential(crate::auth::NoCredential),
}

/// The device reads [`finding_credential`] decides on — injected, so every
/// arm is testable without `paired_user.json` or a token store.
pub(crate) struct CredentialReads<'a> {
    /// Can this device present tenant `t`?
    pub device_is_bound_to: &'a dyn Fn(&uuid::Uuid) -> bool,
    /// The binding count, read ONCE; `None` = unreadable.
    pub binding_count: Option<usize>,
    /// The bearer layer's selection for a scope, given that same count.
    pub bearer: &'a dyn Fn(
        crate::auth::TenantScope,
        Option<usize>,
    ) -> Result<String, crate::auth::NoCredential>,
}

/// The credential a session-keyed finding is posted with — the scope and the
/// bearer resolved for it, once, before anything is sent — or why nothing may
/// be posted.
///
/// coord files a `/coord/agent-findings` row under the tenant of the bearer
/// it is presented with, so the bearer IS the row's tenancy. A session-owned
/// row therefore takes the session's owner through the gated constructor —
/// `Owned(owner)` only when this device can present `owner` — and never the
/// pin read now: on a device bound to A and B, a session spawned under B
/// would otherwise file its session id, config dir and pane screen line in A.
///
/// The scope is decided FIRST; the binding count matters only to it:
///
/// - An owner this device cannot present (`Unbacked`) withholds.
/// - An owner it can present is `Owned(owner)`, whatever `paired_user.json`
///   says — a known, presentable owner is never withheld for an unreadable
///   count.
/// - An unresolved owner is `Unresolved`, the ONE scope the count decides:
///   unreadable withholds; more than one binding withholds (no credential is
///   the session's); one binding lets the bearer layer present it.
/// - Whatever the scope, a bearer that does not resolve withholds — nothing
///   is ever sent bare, so coord never answers a `401` for a missing
///   credential (a revoked or expired token it rejects still answers one).
///
/// The bearer is handed the count exactly as it was read.
pub(crate) fn finding_credential(
    owner: SessionOwner,
    reads: &CredentialReads<'_>,
) -> Result<(crate::auth::TenantScope, String), FindingWithheld> {
    use crate::auth::TenantScope;
    let scope = TenantScope::for_bound_session(owner.tenant(), reads.device_is_bound_to);
    match scope {
        TenantScope::Unbacked(t) => return Err(FindingWithheld::OwnerUnpresentable(t)),
        TenantScope::Unresolved => match reads.binding_count {
            None => return Err(FindingWithheld::BindingsUnreadable),
            Some(bindings) if bindings > 1 => {
                return Err(FindingWithheld::OwnerUnknownOnMultiBound { owner, bindings })
            }
            Some(_) => {}
        },
        // `Owned` (and `Device`, which the gate never yields for a session):
        // the count does not decide it.
        _ => {}
    }
    let token =
        (reads.bearer)(scope, reads.binding_count).map_err(FindingWithheld::NoCredential)?;
    Ok((scope, token))
}

/// One log line per withheld cause — every one of them LOCAL.
fn log_withheld(who: &str, claude_session_id: &str, why: &FindingWithheld) {
    match why {
        FindingWithheld::BindingsUnreadable => tracing::warn!(
            claude_session = %claude_session_id,
            "{who}: no tenant is resolved for the session and paired_user.json could not \
             be read, so whether this device is bound to one tenant or several is unknown; \
             finding NOT posted"
        ),
        FindingWithheld::OwnerUnpresentable(tenant) => tracing::warn!(
            claude_session = %claude_session_id,
            owner_tenant = %tenant,
            "{who}: this device holds no credential for the session's owning tenant; \
             finding NOT posted (it would file under another tenant)"
        ),
        FindingWithheld::OwnerUnknownOnMultiBound {
            owner: SessionOwner::NotAUuid,
            bindings,
        } => tracing::warn!(
            claude_session = %claude_session_id,
            bindings,
            "{who}: the session's recorded tenant is not a uuid and this device is bound \
             to more than one tenant, so no credential is the session's; finding NOT posted"
        ),
        FindingWithheld::OwnerUnknownOnMultiBound { bindings, .. } => tracing::warn!(
            claude_session = %claude_session_id,
            bindings,
            "{who}: no tenant is recorded for the session (no stamp, no data-plane tenant, \
             no resolvable spawn default) and this device is bound to more than one tenant, \
             so no credential is the session's; finding NOT posted"
        ),
        FindingWithheld::NoCredential(cause) => tracing::warn!(
            claude_session = %claude_session_id,
            cause = %cause,
            "{who}: no device credential resolved for the session's scope; finding NOT \
             posted (a local miss, not a coord refusal)"
        ),
    }
}

/// What coord's findings door answered. A 2xx alone is not storage: with the
/// `coord_findings` migration unapplied coord answers **200** with
/// `{"posted": false, "reason": …}` (`coord_outside_observer`'s finding post
/// and `session::coord_sync::finding_outcome` read it the same way).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FindingAnswer {
    /// `201`, or a body saying `posted: true`.
    Stored,
    /// `posted: false`, with coord's reason when it gave one.
    NotStored(Option<String>),
    /// Another 2xx whose body does not say it was stored.
    Unconfirmed,
}

/// Pure: classify a 2xx answer from the findings door.
pub(crate) fn classify_finding_answer(
    status: u16,
    body: Option<&serde_json::Value>,
) -> FindingAnswer {
    let posted = body
        .and_then(|b| b.get("posted"))
        .and_then(serde_json::Value::as_bool);
    match posted {
        Some(false) => FindingAnswer::NotStored(
            body.and_then(|b| b.get("reason"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
        ),
        Some(true) => FindingAnswer::Stored,
        None if status == 201 => FindingAnswer::Stored,
        None => FindingAnswer::Unconfirmed,
    }
}

/// The ONE door this module and the account migration's stall report
/// (`terminal::account_migration::followup`, plan
/// `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`
/// Phase 2b) post a session-keyed coord finding through: `POST
/// <coord>/coord/agent-findings` under the SESSION OWNER's device credential
/// ([`finding_credential`]), resolved once BEFORE sending. coord stamps the
/// row's tenant from the bearer, so no pin read now may reach this function.
///
/// `owner_record` is the session's lifecycle record as the caller read it
/// (`None` = no record). The owner read ([`read_session_owner`]) and the
/// credential resolution both read disk (`paired_user.json`, the token
/// store), so they run together on the blocking pool, as the session
/// census's credential read does. Only a resolved token reaches
/// [`send_session_finding`]; every other outcome is logged as its local
/// cause. One attempt, 10 s, warn-and-continue — never retried, never
/// surfaced to the caller. `who` prefixes the log lines.
pub(crate) async fn post_session_finding(
    body: serde_json::Value,
    claude_session_id: String,
    owner_record: Option<crate::session::session_lifecycle_store::TerminalSessionRecord>,
    who: &'static str,
) {
    let resolved = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        let reads = CredentialReads {
            device_is_bound_to: &crate::auth::device_holds_usable_binding,
            binding_count: crate::auth::device_binding_count_read(),
            bearer: &crate::auth::device_bearer_scoped_with_count,
        };
        finding_credential(
            owner_record
                .as_ref()
                .map_or(SessionOwner::NotRecorded, read_session_owner),
            &reads,
        )
    })
    .await;
    match resolved {
        Ok(Ok((_scope, token))) => send_session_finding(body, &claude_session_id, token, who).await,
        Ok(Err(why)) => log_withheld(who, &claude_session_id, &why),
        Err(e) => tracing::warn!(
            claude_session = %claude_session_id,
            error = %e,
            "{who}: the owner and credential read did not complete; finding NOT posted"
        ),
    }
}

/// The send half of [`post_session_finding`]: it takes the RESOLVED token by
/// value, so no path reaches the POST without one. It takes only the coord
/// base URL (`profiles::coord_base_with_source`), never a door that also
/// carries a pin.
async fn send_session_finding(
    body: serde_json::Value,
    claude_session_id: &str,
    token: String,
    who: &'static str,
) {
    let (base, _source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "{who}: reqwest client build failed; finding not posted");
            return;
        }
    };
    let url = format!("{}/coord/agent-findings", base.trim_end_matches('/'));
    // coord-auth-exempt(device-jwt-required): `token` is the session owner's
    // device JWT, resolved once by the caller through the bearer layer's own
    // selection; this function takes it by value and is called only with a
    // resolved one, so it never posts anonymously. coord stamps the finding's
    // tenant from that bearer, so the fail-soft helper (which would send bare
    // on a miss) is wrong here.
    match client
        .post(&url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            let status = resp.status();
            let answer = resp.json::<serde_json::Value>().await.ok();
            match classify_finding_answer(status.as_u16(), answer.as_ref()) {
                FindingAnswer::Stored => tracing::info!(
                    claude_session = %claude_session_id,
                    "{who}: finding posted to coord"
                ),
                FindingAnswer::NotStored(reason) => tracing::warn!(
                    claude_session = %claude_session_id,
                    reason = ?reason,
                    "{who}: coord accepted the finding but did NOT store it \
                     (coord.findings not provisioned) — the finding is LOST"
                ),
                FindingAnswer::Unconfirmed => tracing::warn!(
                    claude_session = %claude_session_id,
                    status = %status,
                    "{who}: coord answered 2xx without saying the finding was stored — \
                     storage is NOT confirmed"
                ),
            }
        }
        Ok(resp) if resp.status() == reqwest::StatusCode::UNAUTHORIZED => tracing::warn!(
            claude_session = %claude_session_id,
            "{who}: coord answered 401 to the session owner's credential (it resolved \
             locally, so coord rejected it — expired or revoked); not retried"
        ),
        Ok(resp) => tracing::warn!(
            status = %resp.status(),
            claude_session = %claude_session_id,
            "{who}: coord refused the finding; not retried"
        ),
        Err(e) => tracing::warn!(
            error = %e,
            claude_session = %claude_session_id,
            "{who}: posting the finding failed; not retried"
        ),
    }
}

/// The finding body — pure, so its shape is pinned by a test.
pub fn finding_body(d: &DuplicateHost, holders: &str) -> serde_json::Value {
    json!({
        "title": format!(
            "session {} is live in {} processes at once (forked conversation)",
            d.session_id,
            d.holders.len()
        ),
        "body": format!(
            "Claude Code's live registry (<config>/sessions/<pid>.json) has {} VALID interactive \
             rows (live claude pid + matching procStart) naming session {}: {}. Each process \
             appends to its own transcript, so the conversation has diverged. The runner closed \
             and signalled nothing; close the unwanted pane by hand. Reported once per \
             (session, pid set) by the runner's duplicate-host detector.",
            d.holders.len(),
            d.session_id,
            holders
        ),
        "kind": "investigation",
        "topic": "session-identity",
        "resource_keys": [format!("session:{}", d.session_id)],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::claude_session_registry::StaleRow;

    fn row(pid: u32, sid: &str, cfg: &str, validity: RowValidity) -> RegistryRow {
        RegistryRow {
            pid,
            session_id: sid.into(),
            config_dir: PathBuf::from(cfg),
            kind: Some("interactive".into()),
            validity,
        }
    }
    const V: RowValidity = RowValidity::Valid;

    fn observed(v: DuplicateVerdict) -> Vec<DuplicateHost> {
        match v {
            DuplicateVerdict::Observed(f) => f,
            other => panic!("expected Observed, got {other:?}"),
        }
    }

    fn terminals() -> HashMap<u32, String> {
        [
            (46416, "601a25ac".to_string()),
            (51860, "new-pane".to_string()),
        ]
        .into_iter()
        .collect()
    }

    /// Zero, one and two holders. Two valid interactive holders of one id —
    /// the 2026-10-21 `0c4e3025` shape — is a finding naming both pids, panes
    /// and config dirs.
    ///
    /// Mutation check: changing `group.len() < 2` to `< 3` drops the
    /// two-holder finding.
    #[test]
    fn zero_one_and_two_holders() {
        let none = HandoffExclusions::default();
        assert!(observed(detect_duplicate_hosts(true, &[], &terminals(), &none)).is_empty());
        let one = [row(46416, "0c4e3025", ".claude-tiohorst", V)];
        assert!(observed(detect_duplicate_hosts(true, &one, &terminals(), &none)).is_empty());
        let two = [
            row(46416, "0c4e3025", ".claude-tiohorst", V),
            row(51860, "0c4e3025", ".claude-lukas", V),
            row(7, "other", ".claude-lukas", V),
        ];
        assert_eq!(
            observed(detect_duplicate_hosts(true, &two, &terminals(), &none)),
            vec![DuplicateHost {
                session_id: "0c4e3025".into(),
                holders: vec![
                    Holder {
                        pid: 46416,
                        terminal_id: Some("601a25ac".into()),
                        config_dir: PathBuf::from(".claude-tiohorst"),
                    },
                    Holder {
                        pid: 51860,
                        terminal_id: Some("new-pane".into()),
                        config_dir: PathBuf::from(".claude-lukas"),
                    },
                ],
            }]
        );
    }

    /// A stale file whose pid is dead, and a reused pid (procStart mismatch —
    /// the pid-38920 case), are not holders. Neither is a non-interactive row
    /// (benign SDK class).
    ///
    /// Mutation check: dropping `r.validity.is_valid()` from the filter
    /// reports every one of these groups.
    #[test]
    fn stale_reused_and_non_interactive_rows_are_ignored() {
        let none = HandoffExclusions::default();
        let mut sdk = row(5, "a", "c", V);
        sdk.kind = Some("sdk".into());
        let rows = [
            row(1, "a", "c", V),
            row(2, "a", "c", RowValidity::Stale(StaleRow::PidNotLiveClaude)),
            row(
                38920,
                "a",
                "c",
                RowValidity::Stale(StaleRow::ProcStartMismatch),
            ),
            sdk,
        ];
        assert!(observed(detect_duplicate_hosts(true, &rows, &HashMap::new(), &none)).is_empty());
    }

    fn unknown(pid: u32, sid: &str, why: UnknownRow) -> RegistryRow {
        RegistryRow {
            kind: None,
            ..row(pid, sid, "c", RowValidity::Unknown(why))
        }
    }

    /// Fix 2: an UNKNOWN-validity row is never a holder, but "no duplicates"
    /// cannot be said past one that could be a second holder — a live
    /// claude's torn file (id unreadable), an unlistable `sessions/` dir, or
    /// an unknown row naming an id another row names. An unknown row naming
    /// an id nobody else holds, and a dead predecessor's file for a pid with
    /// a VALID row (fix 7's rule), leave the verdict observed.
    ///
    /// Mutation checks: deleting the `session_id.is_empty()` arm fails the
    /// torn case; deleting the `paired` arm fails the paired case; deleting
    /// the `RegistryDirUnreadable` guard fails the dir case; deleting the
    /// `valid_pids` thinning fails the predecessor case.
    #[test]
    fn unknown_rows_that_could_be_a_second_holder_make_an_empty_verdict_unknown() {
        let none = HandoffExclusions::default();
        let verdict =
            |rows: &[RegistryRow]| detect_duplicate_hosts(true, rows, &HashMap::new(), &none);
        let base = row(1, "a", "c", V);

        let torn = [base.clone(), unknown(2, "", UnknownRow::UnreadableFile)];
        assert!(
            matches!(verdict(&torn), DuplicateVerdict::Unknown(ref w) if w.contains("pid 2")),
            "{:?}",
            verdict(&torn)
        );
        let paired = [base.clone(), unknown(4, "a", UnknownRow::NoProcStart)];
        assert!(
            matches!(verdict(&paired), DuplicateVerdict::Unknown(ref w) if w.contains("pid 4")),
            "{:?}",
            verdict(&paired)
        );
        let dir = [
            base.clone(),
            RegistryRow {
                pid: 0,
                config_dir: PathBuf::from(".claude-lukas"),
                ..unknown(0, "", UnknownRow::RegistryDirUnreadable)
            },
        ];
        assert!(matches!(verdict(&dir), DuplicateVerdict::Unknown(_)));

        let unpaired = [base.clone(), unknown(4, "b", UnknownRow::NoProcStart)];
        assert!(observed(verdict(&unpaired)).is_empty());
        let predecessor = [
            base.clone(),
            row(9, "z", "c", V),
            unknown(1, "", UnknownRow::UnreadableFile),
            unknown(9, "a", UnknownRow::NoProcStart),
        ];
        assert!(observed(verdict(&predecessor)).is_empty());
    }

    /// Fix 2: a pair of VALID holders is reported whatever else is unknown.
    ///
    /// Mutation check: moving the unknown checks above the early
    /// `return Observed(out)` turns this into `Unknown`.
    #[test]
    fn a_valid_pair_is_reported_past_unknown_rows() {
        let rows = [
            row(46416, "0c4e3025", ".claude-tiohorst", V),
            row(51860, "0c4e3025", ".claude-lukas", V),
            unknown(3, "", UnknownRow::UnreadableFile),
        ];
        let found = observed(detect_duplicate_hosts(
            true,
            &rows,
            &terminals(),
            &HandoffExclusions::default(),
        ));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].session_id, "0c4e3025");
    }

    /// Fix 3: when NO interactive row validated (the off-Windows clock, where
    /// every row reads `CreationTimeUnavailable`), finding nothing proves
    /// nothing — UNKNOWN, even though no unknown row is paired.
    ///
    /// Mutation check: deleting the no-valid-row guard returns
    /// `Observed([])`.
    #[test]
    fn no_validated_interactive_row_is_unknown() {
        let rows = [
            unknown(1, "a", UnknownRow::CreationTimeUnavailable),
            unknown(2, "b", UnknownRow::CreationTimeUnavailable),
        ];
        match detect_duplicate_hosts(true, &rows, &HashMap::new(), &HandoffExclusions::default()) {
            DuplicateVerdict::Unknown(why) => {
                assert!(
                    why.starts_with("no interactive registry row validated"),
                    "{why}"
                )
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
        // No rows at all is still a sayable "none".
        assert!(observed(detect_duplicate_hosts(
            true,
            &[],
            &HashMap::new(),
            &HandoffExclusions::default()
        ))
        .is_empty());
    }

    #[test]
    fn handoff_exclusions_match_a_terminal_or_a_session() {
        let ex = HandoffExclusions {
            terminals: ["old".to_string()].into_iter().collect(),
            sessions: ["sid".to_string()].into_iter().collect(),
        };
        assert!(ex.excludes(Some("old"), "x"));
        assert!(ex.excludes(None, "sid"));
        assert!(ex.excludes(Some("other"), "sid"));
        assert!(!ex.excludes(Some("other"), "x"));
        assert!(!ex.excludes(None, "x"));
    }

    /// The migration's own hand-off: the old pane is superseded (or the new
    /// pane / session was just respawned) — no finding.
    ///
    /// Mutation check: deleting the `in_handoff` skip fails the first
    /// assertion; deleting the `exclusions.sessions` check fails the second.
    #[test]
    fn in_flight_migration_shape_is_not_a_finding() {
        let rows = [
            row(46416, "0c4e3025", ".claude-tiohorst", V),
            row(51860, "0c4e3025", ".claude-lukas", V),
        ];
        let by_terminal = HandoffExclusions {
            terminals: ["601a25ac".to_string()].into_iter().collect(),
            sessions: HashSet::new(),
        };
        assert!(observed(detect_duplicate_hosts(
            true,
            &rows,
            &terminals(),
            &by_terminal
        ))
        .is_empty());
        let by_session = HandoffExclusions {
            terminals: HashSet::new(),
            sessions: ["0c4e3025".to_string()].into_iter().collect(),
        };
        assert!(observed(detect_duplicate_hosts(
            true,
            &rows,
            &HashMap::new(),
            &by_session
        ))
        .is_empty());
    }

    /// An unreadable table is UNKNOWN — never "no duplicates".
    ///
    /// Mutation check: removing the `!table_readable` guard returns
    /// `Observed([])` and fails.
    #[test]
    fn unreadable_table_is_unknown() {
        let none = HandoffExclusions::default();
        assert!(matches!(
            detect_duplicate_hosts(false, &[], &HashMap::new(), &none),
            DuplicateVerdict::Unknown(_)
        ));
        let rows = [row(
            1,
            "a",
            "c",
            RowValidity::Unknown(UnknownRow::ProcessTableUnreadable),
        )];
        assert!(matches!(
            detect_duplicate_hosts(true, &rows, &HashMap::new(), &none),
            DuplicateVerdict::Unknown(_)
        ));
    }

    /// One report per (sid, pid set) while it persists; a new pid set is new;
    /// a group that flickers out for fewer than `FORGET_AFTER_ABSENT_TICKS`
    /// observed ticks is NOT re-reported (fix 5); one absent that long and
    /// then recurring is.
    ///
    /// Mutation checks: never inserting into `reported` reports the same
    /// occurrence on the second tick; dropping the absent-tick memory
    /// (forgetting on the first absent tick) fails the flicker assertion.
    #[test]
    fn reporter_dedupes_per_session_and_pid_set() {
        let d = |pids: &[u32]| DuplicateHost {
            session_id: "s".into(),
            holders: pids
                .iter()
                .map(|p| Holder {
                    pid: *p,
                    terminal_id: None,
                    config_dir: PathBuf::from("c"),
                })
                .collect(),
        };
        let mut r = DuplicateReporter::default();
        assert_eq!(r.new_occurrences(&[d(&[1, 2])]).len(), 1);
        assert!(
            r.new_occurrences(&[d(&[1, 2])]).is_empty(),
            "same occurrence"
        );
        assert_eq!(r.new_occurrences(&[d(&[1, 3])]).len(), 1, "new pid set");
        // Flicker: absent for FORGET_AFTER_ABSENT_TICKS - 1 ticks, then back.
        for _ in 1..FORGET_AFTER_ABSENT_TICKS {
            assert!(r.new_occurrences(&[]).is_empty());
        }
        assert!(
            r.new_occurrences(&[d(&[1, 3])]).is_empty(),
            "a flicker is not a new occurrence"
        );
        // Absent for the full count: forgotten, so a recurrence is new.
        for _ in 0..FORGET_AFTER_ABSENT_TICKS {
            assert!(r.new_occurrences(&[]).is_empty());
        }
        assert_eq!(r.new_occurrences(&[d(&[1, 3])]).len(), 1, "recurrence");
    }

    /// The body carries exactly the keys coord's `deny_unknown_fields`
    /// `PostFindingBody` accepts, keyed on the session.
    #[test]
    fn finding_body_shape() {
        let d = DuplicateHost {
            session_id: "0c4e3025".into(),
            holders: vec![],
        };
        let b = finding_body(&d, "pid 1 (pane x, config c)");
        let mut keys: Vec<&str> = b.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["body", "kind", "resource_keys", "title", "topic"]);
        assert_eq!(b["resource_keys"], json!(["session:0c4e3025"]));
    }

    const TENANT_A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const TENANT_B: &str = "bbbbbbbb-0000-4000-8000-000000000002";

    fn tenant(s: &str) -> uuid::Uuid {
        uuid::Uuid::parse_str(s).unwrap()
    }

    /// The device reads for a credential test. `bearer` names the scope it
    /// was asked for, so a test reads back WHICH tenant the post would present.
    fn reads<'a>(
        bound: &'a dyn Fn(&uuid::Uuid) -> bool,
        bindings: Option<usize>,
        bearer: &'a dyn Fn(
            crate::auth::TenantScope,
            Option<usize>,
        ) -> Result<String, crate::auth::NoCredential>,
    ) -> CredentialReads<'a> {
        CredentialReads {
            device_is_bound_to: bound,
            binding_count: bindings,
            bearer,
        }
    }

    fn naming_bearer(
        scope: crate::auth::TenantScope,
        _bindings: Option<usize>,
    ) -> Result<String, crate::auth::NoCredential> {
        Ok(format!("bearer-for:{scope:?}"))
    }

    fn unreachable_bearer(
        _scope: crate::auth::TenantScope,
        _bindings: Option<usize>,
    ) -> Result<String, crate::auth::NoCredential> {
        panic!("a withheld finding must not resolve a bearer")
    }

    /// A multi-bound device (A = the machine's default, B = the session's
    /// owner): the finding is posted with B's credential, never A's and never
    /// `Device`'s. An owner this device cannot present resolves no bearer at
    /// all — nothing is sent, not unauthenticated, not under A.
    #[test]
    fn a_session_finding_files_under_the_sessions_owner_not_the_machine_pin() {
        use crate::auth::TenantScope;
        let (a, b) = (tenant(TENANT_A), tenant(TENANT_B));
        let bound_to_both = |t: &uuid::Uuid| *t == a || *t == b;
        let got = finding_credential(
            SessionOwner::Known(b),
            &reads(&bound_to_both, Some(2), &naming_bearer),
        );
        assert_eq!(
            got,
            Ok((
                TenantScope::Owned(b),
                format!("bearer-for:{:?}", TenantScope::Owned(b))
            ))
        );
        assert_ne!(got.as_ref().map(|(s, _)| *s), Ok(TenantScope::Owned(a)));
        assert_ne!(got.as_ref().map(|(s, _)| *s), Ok(TenantScope::Device));

        let bound_to_a_only = |t: &uuid::Uuid| *t == a;
        assert_eq!(
            finding_credential(
                SessionOwner::Known(b),
                &reads(&bound_to_a_only, Some(2), &unreachable_bearer)
            ),
            Err(FindingWithheld::OwnerUnpresentable(b))
        );
    }

    /// Review r6/r7 A1: an owner that could not be resolved is never `Device`.
    /// On a multi-bound device it is WITHHELD, naming which of the two causes
    /// it is (nothing recorded / a stamp that is not a uuid). On a
    /// single-bound device it is `Unresolved`, which presents the one binding.
    ///
    /// Mutation check: dropping the `bindings > 1` arm resolves a bearer for
    /// the multi-bound case — `unreachable_bearer` panics.
    #[test]
    fn an_unresolved_owner_on_a_multi_bound_device_posts_nothing() {
        use crate::auth::TenantScope;
        let a = tenant(TENANT_A);
        let bound = |t: &uuid::Uuid| *t == a;
        for owner in [SessionOwner::NotRecorded, SessionOwner::NotAUuid] {
            assert_eq!(
                finding_credential(owner, &reads(&bound, Some(2), &unreachable_bearer)),
                Err(FindingWithheld::OwnerUnknownOnMultiBound { owner, bindings: 2 })
            );
        }
        // Single-bound: `Unresolved`, and the bearer is handed the count that
        // was read (review r9 A7).
        let seen = std::cell::Cell::new(None);
        let recording =
            |_: TenantScope, n: Option<usize>| -> Result<String, crate::auth::NoCredential> {
                seen.set(Some(n));
                Ok("t".into())
            };
        assert_eq!(
            finding_credential(
                SessionOwner::NotRecorded,
                &reads(&bound, Some(1), &recording)
            )
            .map(|(s, _)| s),
            Ok(TenantScope::Unresolved)
        );
        assert_eq!(seen.get(), Some(Some(1)), "the bearer got the read count");
    }

    /// Review r9 A6: the real bearer read REFUSES an unresolved scope with no
    /// count rather than fall back to the counts-unreadable-as-one read — so
    /// even a caller that skipped `finding_credential`'s own withhold could
    /// not present the default binding on an unknown device shape. Hermetic:
    /// the refusal is taken before any slot or file is read.
    ///
    /// Mutation check: restoring `binding_count.unwrap_or_else(device_binding_count)`
    /// without the early refusal reaches the slot read instead.
    #[test]
    fn the_bearer_read_refuses_an_unresolved_scope_with_no_count() {
        assert_eq!(
            crate::auth::device_bearer_scoped_with_count(
                crate::auth::TenantScope::Unresolved,
                None
            ),
            Err(crate::auth::NoCredential::UnresolvedBindingsUnread)
        );
    }

    /// Review r7 A4/A5, r8 A2/A7: the scope is decided first, and the count
    /// read only matters to an UNRESOLVED owner. A known owner the device can
    /// present posts under it even when `paired_user.json` is unreadable; an
    /// unresolved owner with an unreadable count withholds. A scope the bearer
    /// layer resolves no credential for withholds with the layer's own cause —
    /// a local miss, never coord's 401. The bearer is handed the SAME count
    /// that was read.
    ///
    /// Mutation checks: requiring the count before the scope (the r7 order)
    /// withholds the `Known(a)` / `None` case; handing the bearer anything but
    /// the read count fails the `Some(3)` case.
    #[test]
    fn a_finding_without_a_resolved_credential_is_never_sent() {
        use crate::auth::{NoCredential, TenantScope};
        let a = tenant(TENANT_A);
        let bound = |t: &uuid::Uuid| *t == a;
        assert_eq!(
            finding_credential(SessionOwner::Known(a), &reads(&bound, None, &naming_bearer))
                .map(|(s, _)| s),
            Ok(TenantScope::Owned(a)),
            "a known, presentable owner is not withheld for an unreadable count"
        );
        for owner in [SessionOwner::NotRecorded, SessionOwner::NotAUuid] {
            assert_eq!(
                finding_credential(owner, &reads(&bound, None, &unreachable_bearer)),
                Err(FindingWithheld::BindingsUnreadable),
                "an unresolved owner with an unreadable count withholds"
            );
        }

        let miss = NoCredential::Unbacked { tenant: a };
        let missing =
            move |_: TenantScope, _: Option<usize>| -> Result<String, NoCredential> { Err(miss) };
        assert_eq!(
            finding_credential(SessionOwner::Known(a), &reads(&bound, Some(1), &missing)),
            Err(FindingWithheld::NoCredential(miss))
        );

        let seen = std::cell::Cell::new(None);
        let recording = |_: TenantScope, n: Option<usize>| -> Result<String, NoCredential> {
            seen.set(Some(n));
            Ok("t".into())
        };
        finding_credential(SessionOwner::Known(a), &reads(&bound, Some(3), &recording)).unwrap();
        assert_eq!(
            seen.get(),
            Some(Some(3)),
            "the bearer must get the count that was read"
        );
    }

    fn record_with(
        chosen: Option<&str>,
        spawn_default: Option<Option<&str>>,
    ) -> crate::session::session_lifecycle_store::TerminalSessionRecord {
        use crate::session::session_lifecycle_store::{
            PaneBinding, SpawnDeviceDefault, TerminalSessionRecord, ORIGIN_AUTHORITATIVE,
        };
        let mut rec = TerminalSessionRecord::bound_to_pane(
            "owner-sess",
            "C:/cfg",
            ORIGIN_AUTHORITATIVE,
            None,
            PaneBinding {
                terminal_id: "t".into(),
                working_dir: None,
                page_id: "p".into(),
                zone_index: 0,
                title: None,
                provider: "claude".into(),
            },
        );
        rec.tenant_id = chosen.map(str::to_string);
        rec.spawn_device_default = spawn_default.map(|t| SpawnDeviceDefault {
            tenant_id: t.map(str::to_string),
            unresolvable: false,
        });
        rec
    }

    /// Review r7 A1(2): the owner is the session-info report's expected
    /// tenant — row stamp, then the live data-plane tenant, then a recorded,
    /// resolvable spawn default. A LIVE default binding of A is injected into
    /// every case and moves the answer only where the report itself reads it
    /// (a `Device` data plane).
    #[test]
    fn the_owner_follows_the_reports_expected_tenant_order() {
        use crate::auth::{BindingTenantRead, TenantScope};
        let (a, b) = (tenant(TENANT_A), tenant(TENANT_B));
        let live = BindingTenantRead::Bound(a);
        let owner = |rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
                     dp: Option<TenantScope>| session_owner(rec, dp, live);

        // Row stamp first — over a data plane and a spawn default naming A.
        assert_eq!(
            owner(
                &record_with(Some(TENANT_B), Some(Some(TENANT_A))),
                Some(TenantScope::Owned(a))
            ),
            SessionOwner::Known(b)
        );
        // No stamp: the data plane's tenant, over the spawn default.
        assert_eq!(
            owner(
                &record_with(None, Some(Some(TENANT_A))),
                Some(TenantScope::Owned(b))
            ),
            SessionOwner::Known(b)
        );
        assert_eq!(
            owner(
                &record_with(None, Some(Some(TENANT_A))),
                Some(TenantScope::Unbacked(b))
            ),
            SessionOwner::Known(b)
        );
        // No stamp, a data plane naming none: the spawn default — B, though
        // the live default binding is A.
        assert_eq!(
            owner(
                &record_with(Some("  "), Some(Some(TENANT_B))),
                Some(TenantScope::Unresolved)
            ),
            SessionOwner::Known(b)
        );
        assert_eq!(
            owner(&record_with(None, Some(Some(TENANT_B))), None),
            SessionOwner::Known(b)
        );
        // A `Device` data plane acts as the default binding's tenant, as the
        // report reads it.
        assert_eq!(
            owner(&record_with(None, None), Some(TenantScope::Device)),
            SessionOwner::Known(a)
        );
        // A stamp that is not a uuid is UNKNOWN, not the next leg.
        assert_eq!(
            owner(
                &record_with(Some("not-a-uuid"), Some(Some(TENANT_A))),
                Some(TenantScope::Owned(a))
            ),
            SessionOwner::NotAUuid
        );
        // Nothing recorded, or the machine named no default at spawn.
        assert_eq!(
            owner(&record_with(None, None), None),
            SessionOwner::NotRecorded
        );
        assert_eq!(
            owner(&record_with(None, Some(None)), None),
            SessionOwner::NotRecorded
        );
        // A6: a spawn default recorded as UNRESOLVABLE is never a leg, even
        // when a tenant was written beside the flag.
        let mut unresolvable = record_with(None, Some(Some(TENANT_A)));
        unresolvable
            .spawn_device_default
            .as_mut()
            .unwrap()
            .unresolvable = true;
        assert_eq!(owner(&unresolvable, None), SessionOwner::NotRecorded);
    }

    /// The text of the item starting at `start` up to `end` in this file.
    fn item_src(start: &str, end: &str) -> &'static str {
        let src = include_str!("duplicate_hosts.rs");
        let at = src
            .find(start)
            .unwrap_or_else(|| panic!("`{start}` not found"));
        src.get(at..)
            .and_then(|rest| rest.split_once(end))
            .map(|(item, _)| item)
            .unwrap_or_else(|| panic!("end `{end}` not found after `{start}`"))
    }

    /// Readers of a pin or default read NOW, banned in the owner and post
    /// paths (review r7 A3). `default_binding_tenant` also covers its
    /// `_probe` spelling, which only [`read_session_owner`] may call.
    const PIN_READERS: &[&str] = &[
        "resolve_coord_mcp_door",
        "door.",
        "tenant_pin",
        "TenantPin",
        ".pinned()",
        "resolve_tenant_id",
    ];

    /// `post_session_finding` resolves the owner ([`read_session_owner`] of
    /// the caller's record) and the credential ([`finding_credential`] with
    /// the real gate, the count read once, and the bearer layer's own
    /// selection) together on the blocking pool, and hands ONLY a resolved
    /// token to the send half; the send half takes the token by value, reads
    /// only the coord base URL, and presents exactly that bearer. No pin
    /// reader, no re-bind of the owner, no fail-soft helper anywhere.
    ///
    /// Mutation checks: `let owner = door.tenant.or(owner)` (needs
    /// `resolve_coord_mcp_door`, and is a `let owner`); swapping the count for
    /// the counts-unreadable-as-one `device_binding_count`; resolving off the
    /// blocking pool; or letting the withheld arm reach the send — each fails
    /// it.
    #[test]
    fn post_session_finding_scopes_by_owner_and_never_by_the_door_pin() {
        let f = item_src(
            "pub(crate) async fn post_session_finding(",
            "\n/// The send half of [`post_session_finding`]",
        );
        for required in [
            "wedge_diagnostics::spawn_blocking_tracked(move || {",
            "device_is_bound_to: &crate::auth::device_holds_usable_binding,",
            "binding_count: crate::auth::device_binding_count_read(),",
            "bearer: &crate::auth::device_bearer_scoped_with_count,",
            "map_or(SessionOwner::NotRecorded, read_session_owner)",
            "Ok(Ok((_scope, token))) => send_session_finding(body, &claude_session_id, token, who)",
            "Ok(Err(why)) => log_withheld(who, &claude_session_id, &why),",
        ] {
            assert!(
                f.contains(required),
                "post_session_finding lost `{required}`"
            );
        }
        // The send is reached from exactly one arm: the resolved token's.
        assert_eq!(
            f.matches("send_session_finding(").count(),
            1,
            "only the resolved-token arm may reach the send"
        );
        let send = item_src("async fn send_session_finding(", "\n/// The finding body");
        for required in [
            "token: String,",
            "profiles::coord_base_with_source()",
            ".bearer_auth(&token)",
        ] {
            assert!(
                send.contains(required),
                "send_session_finding lost `{required}`"
            );
        }
        // The send half cannot resolve a credential of its own.
        for banned in [
            "finding_credential",
            "device_bearer",
            "CredentialReads",
            "read_session_owner",
        ] {
            assert!(
                !send.contains(banned),
                "send_session_finding reads `{banned}`"
            );
        }
        for banned in PIN_READERS.iter().chain(&[
            "default_binding_tenant",
            "let owner",
            "owner =",
            "device_binding_count,",
            "device_binding_count()",
            "attach_device_auth",
            "TenantScope::",
        ]) {
            assert!(!f.contains(banned), "post_session_finding reads `{banned}`");
            assert!(
                !send.contains(banned),
                "send_session_finding reads `{banned}`"
            );
        }
    }

    /// The owner resolver reads exactly the report's three legs through the
    /// report's own readers and order, and no pin: its live inputs are its
    /// parameters, and [`read_session_owner`] supplies them as
    /// `read_session_tenancy` does.
    #[test]
    fn session_owner_reads_the_reports_legs_and_no_pin() {
        let f = item_src(
            "pub(crate) fn session_owner(",
            "\n/// [`session_owner`] over the live reads",
        );
        for required in [
            "expected_tenant(",
            "row_tenant_leg(rec.tenant_id.as_deref())",
            "data_plane_leg(data_plane, default_binding)",
            "SpawnDefaultRead::from_record(rec)",
            ".compared_tenant()",
        ] {
            assert!(f.contains(required), "session_owner lost `{required}`");
        }
        for banned in
            PIN_READERS
                .iter()
                .chain(&["default_binding_tenant", "crate::auth::device", "tauri::"])
        {
            assert!(!f.contains(banned), "session_owner reads `{banned}`");
        }

        let r = item_src(
            "pub(crate) fn read_session_owner(",
            "\n/// Why a session-keyed finding",
        );
        for required in [
            ".and_then(|t| t.coord_session_id())",
            "data_plane_scope_of_row(terminal_row)",
            "crate::auth::default_binding_tenant_probe()",
        ] {
            assert!(r.contains(required), "read_session_owner lost `{required}`");
        }
        for banned in PIN_READERS {
            assert!(!r.contains(banned), "read_session_owner reads `{banned}`");
        }
    }

    /// Success is logged only for a STORED finding: `201`, or `posted: true`.
    /// coord's unprovisioned-table answer is a 200 with `posted: false`.
    #[test]
    fn a_2xx_is_stored_only_when_coord_says_so() {
        assert_eq!(classify_finding_answer(201, None), FindingAnswer::Stored);
        assert_eq!(
            classify_finding_answer(200, Some(&json!({"posted": true}))),
            FindingAnswer::Stored
        );
        assert_eq!(
            classify_finding_answer(
                200,
                Some(&json!({"posted": false, "reason": "coord.findings not provisioned"}))
            ),
            FindingAnswer::NotStored(Some("coord.findings not provisioned".into()))
        );
        assert_eq!(
            classify_finding_answer(201, Some(&json!({"posted": false}))),
            FindingAnswer::NotStored(None)
        );
        assert_eq!(
            classify_finding_answer(200, None),
            FindingAnswer::Unconfirmed
        );
        assert_eq!(
            classify_finding_answer(200, Some(&json!({}))),
            FindingAnswer::Unconfirmed
        );
    }
}
