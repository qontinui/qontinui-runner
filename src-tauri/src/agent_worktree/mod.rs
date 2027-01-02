//! Worktree-per-agent spawn path (Coordination Phase 1).
//!
//! Plan reference:
//! `D:/qontinui-root/plans/2026-05-14-branch-per-agent-coordination-plan.md`
//! §4.1. New code path that, on session creation, calls qontinui-coord's
//! `POST /agents/allocate`, materializes the per-repo worktrees via
//! `git worktree add`, and returns the agent_id + per-repo materialized
//! paths so the caller (PTY-spawn, slash-command, UI) can use them as
//! CWD.
//!
//! Controlled by the `QONTINUI_AGENT_WORKTREE_MODE` env var — **default ON**
//! (repo-freshness Phase 2b): every session forks an isolated worktree from
//! coord's authoritative base (Phase 2a). Set the var to a falsy value
//! (`0`/`false`/`no`) to opt a machine out (operator escape hatch); when off,
//! the existing shared-tree spawn path stays exclusively active.
//!
//! ## Scope (Phase 1)
//!
//! - Call coord `/agents/allocate` with `{ device_id, repos: [{repo,
//!   parent_sha}], intent? }`. The body's `device_id` key matches
//!   coord's `AllocateRequest.device_id` field
//!   (`qontinui-coord/src/agent_worktrees.rs:77`) after the
//!   `coord.machines → coord.devices` rename. The runner's local
//!   variable is still `machine_id` because the rest of the runner
//!   (claims acquire/heartbeat/release, JWT issuance) hasn't been
//!   renamed; only the on-the-wire JSON body to `/agents/allocate`
//!   needs the new key.
//! - `git worktree add <suggested-path> -b <branch> <parent_sha>` for
//!   each returned worktree row.
//! - Return materialized rows.
//!
//! ## Not yet in scope
//!
//! - Cross-repo Cargo.toml path-dep rewriting. Memory
//!   `feedback_worktree_path_dep_hooks` documents the gotcha for
//!   committed rewrites; uncommitted rewrites get stashed by the
//!   pre-commit cargo hook. Phase 1 surfaces the worktrees with the
//!   path deps pointing at the **canonical** sibling tree (not the
//!   sibling worktree). Cross-repo work that needs the sibling
//!   worktree's HEAD is a follow-up (see tracker Row 5 "Cross-repo
//!   path-deps").
//! - Status lifecycle (`allocated → active`). Phase 1 writes the row
//!   in `allocated` state via coord, and the runner doesn't yet
//!   transition it. Phase 3+ (merge proposal API) drives the rest of
//!   the state machine.
//! - Cleanup of materialized worktrees. The sweeper on coord prunes
//!   `coord.agent_worktrees` rows; pruning the on-disk worktree
//!   directories is Phase 6+ territory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::worktree::run_git_command;

#[cfg(test)]
mod acquire_flow_tests;
pub mod acquire_retry;
pub mod canonical_paths;
pub mod cargo_locks;
pub mod census;
pub(crate) mod census_size_memo;
/// WIP custody — who owns the uncommitted work in a worktree (plan
/// `2026-08-22-wip-custody-rebuild-survivable-attribution`, Phase 3).
pub mod custody;
pub mod dirty;
pub mod disk_survey;
pub mod edit_effect_loop;
pub mod edit_sibling;
pub mod fs_backstop;
pub(crate) mod fs_capacity;
pub mod fs_observer;
pub mod isolated_edit;
pub mod maintenance_executor;
mod materialize_serial;
use materialize_serial::checkout_materialize_lock;
pub mod on_demand;
pub mod orphan_target_reaper;
pub(crate) mod parent_commit;
pub mod reclaim;
pub(crate) mod remove_unspawned;
pub(crate) mod retire_abandoned;
pub mod session_env;
pub(crate) mod shared_branch_restore;
pub(crate) mod sibling_store;
pub(crate) mod temp_volumes;

/// Env var that controls the worktree-per-session spawn path. **Default ON**
/// (Phase 2b); set to a falsy value (`0`/`false`/`no`) to opt a machine out.
const FLAG_ENV: &str = "QONTINUI_AGENT_WORKTREE_MODE";

// =============================================================================
// Pre-allocate claim acquire + heartbeat task — Phase 3 of
// plan 2026-05-18-agent-spawn-coordination.
// =============================================================================

/// Spawn-time claim conflict — surfaced when coord's
/// `POST /claims/acquire` returns `Held`. The runner caller bubbles
/// this up to the webview via the `agent-claim-conflict` Tauri event;
/// the user decides abort / wait / steal.
///
/// `current_holder` is coord's best-effort `machine_id` of the agent
/// currently holding the claim (per `AcquireResult::Held` at
/// `coord:claims.rs:162-167`). Empty when the Redis key vanished
/// between coord's SET-NX and follow-up GET.
#[derive(Debug, Clone, Serialize)]
pub struct ClaimConflict {
    pub kind: String,
    pub resource_key: String,
    pub current_holder: String,
    pub intent: Option<String>,
}

/// Pre-allocate claim parameters passed into
/// [`allocate_and_materialize_with_claim`].
///
/// Constructed via [`ClaimSpawnContext::from_intent_and_paths`] and the
/// callers' optional explicit plan-id / phase / file-glob hints.
#[derive(Debug, Clone)]
pub struct ClaimSpawnContext {
    /// snake_case ClaimKind matching coord's enum (`phase`, `file_glob`).
    pub kind: &'static str,
    pub resource_key: String,
    pub intent: Option<String>,
    pub plan_id: Option<String>,
    pub phase: Option<String>,
    /// The checkout path a `worktree` claim names, as the caller held it —
    /// NOT rebuilt from `resource_key`, which is lowercased for the guard and
    /// so names no directory on a case-sensitive filesystem. Lets
    /// [`crate::claim_auth::claim_scope_for_resource`] resolve the repo's
    /// owning tenant. `None` for every other kind.
    pub repo_path: Option<std::path::PathBuf>,
}

/// Normalize a canonical checkout path into the exact `resource_key` form
/// the coord-guard derives for a `kind=worktree` claim: forward slashes,
/// lowercase (so a `D:/` drive letter and a `d:/` one collide), and no
/// trailing slash. The guard observes the form `d:/qontinui-root/<repo>`.
///
/// This MUST stay byte-identical to whatever the guard produces when it
/// looks up `GET /coord/claims/by-resource?kind=worktree&key=<path>`. The
/// guard runs its own `realpath`-style resolution which can emit a
/// `/d/qontinui-root/...` (MSYS) shape; the contract test below pins the
/// Windows-native form so a guard-side divergence surfaces as a failing
/// contract test rather than a silent never-matching claim in prod.
pub fn worktree_resource_key(canonical: &std::path::Path) -> String {
    canonical
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

impl ClaimSpawnContext {
    /// Build a `kind=worktree` claim context for one canonical checkout
    /// path. The `resource_key` is normalized via [`worktree_resource_key`]
    /// so it matches the coord-guard's `by-resource` lookup byte-for-byte.
    ///
    /// Unlike [`Self::from_intent_and_paths`] this is unconditional — a
    /// session always claims the worktree(s) it materializes regardless of
    /// whether a plan_id/phase/file_glob was declared. This closes the
    /// gate-continuation gap where worktrees materialized with NO claim at
    /// all (intent/plan_id/phase/declared_overlap_paths all `None`).
    pub fn worktree_for_path(canonical: &std::path::Path, intent: Option<&str>) -> Self {
        Self {
            kind: "worktree",
            resource_key: worktree_resource_key(canonical),
            intent: intent.map(|s| s.to_string()),
            plan_id: None,
            phase: None,
            repo_path: Some(canonical.to_path_buf()),
        }
    }

    /// Ξ_Worktree Phase 7.5b — build a `kind=canonical_checkout` claim
    /// context for one repo. coord's Rule-2 precondition P3 probe
    /// (`load_canonical_lease_claim` in `agent_worktrees.rs`) looks up a
    /// `ClaimKind::CanonicalCheckout` holder on `resource_key = "repo:<repo>"`
    /// (the bare repo slug, NOT a filesystem path) and serializes the
    /// shared-branch grant when a DIFFERENT machine holds it. coord's
    /// `normalize_resource_key` is a PASS-THROUGH for non-`Worktree` kinds, so
    /// the key must be the verbatim `repo:<repo>` form — no path canonicalization.
    /// When the runner honors a `SharedBranch` decision it acquires this lease
    /// per repo so the P3 probe observes the live holder on the next decision.
    pub fn canonical_checkout_for_repo(repo: &str, intent: Option<&str>) -> Self {
        Self {
            kind: "canonical_checkout",
            resource_key: format!("repo:{repo}"),
            intent: intent.map(|s| s.to_string()),
            plan_id: None,
            phase: None,
            repo_path: None,
        }
    }

    /// Derive a claim context from the spawn payload's optional fields.
    ///
    /// Precedence (per plan Phase 3 spec):
    /// 1. Both `plan_id` AND `phase` present → `ClaimKind::Phase` with
    ///    `resource_key = "plan:<plan_id>:phase:<phase>"`.
    /// 2. Otherwise, if `declared_overlap_paths` non-empty → first non-empty
    ///    path joined with `,` becomes a `ClaimKind::FileGlob` claim.
    /// 3. Otherwise `None` — proceed to allocate without claim pre-flight
    ///    (preserves existing behavior for legacy callers).
    pub fn from_intent_and_paths(
        intent: Option<&str>,
        plan_id: Option<&str>,
        phase: Option<&str>,
        declared_overlap_paths: Option<&[String]>,
    ) -> Option<Self> {
        let intent_s = intent.map(|s| s.to_string());
        if let (Some(p), Some(n)) = (plan_id, phase) {
            if !p.is_empty() && !n.is_empty() {
                return Some(Self {
                    kind: "phase",
                    resource_key: format!("plan:{p}:phase:{n}"),
                    intent: intent_s,
                    plan_id: Some(p.to_string()),
                    phase: Some(n.to_string()),
                    repo_path: None,
                });
            }
        }
        if let Some(paths) = declared_overlap_paths {
            let non_empty: Vec<&str> = paths
                .iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.as_str())
                .collect();
            if !non_empty.is_empty() {
                return Some(Self {
                    kind: "file_glob",
                    resource_key: non_empty.join(","),
                    intent: intent_s,
                    plan_id: None,
                    phase: None,
                    repo_path: None,
                });
            }
        }
        None
    }
}

/// Outcome of the pre-allocate `/claims/acquire` call.
#[derive(Debug)]
enum AcquireOutcome {
    /// `result: claimed` or `renewed` — proceed to `/agents/allocate`.
    Acquired { ttl_seconds: i64 },
    /// `result: held` — return [`ClaimConflict`] to the caller.
    Held(ClaimConflict),
    /// Topic / unknown / invalid_topic results from
    /// `AcquireResult::TopicConflict | TopicUnknown | InvalidTopic`.
    /// Treated as a hard error — the spawn path doesn't pass `topic`
    /// today so these shouldn't fire, but handle defensively.
    Other(String),
}

/// Build the JSON body shared by coord's
/// `/claims/{acquire,heartbeat,release}` endpoints.
///
/// `agent_session_id` is ALWAYS emitted — as a JSON string when present,
/// as `null` when absent. It is the per-session discriminator coord folds
/// into the claim **owner token** (`machine:session`) so two agents on a
/// single machine are distinct holders rather than silently renewing each
/// other's claim (plan 2026-06-03-coord-session-scoped-claim-owner).
/// Machine-level acquirers (daemons, the merge scheduler) pass `None`,
/// which coord maps to the legacy bare-machine owner token.
///
/// `tenant` is the OWNING session's scope (Phase 5, plan
/// `2026-08-29-runner-work-scoped-writes-default-tenant-credential` §D1).
/// Coord's `ClaimRequest.tenant_id` is validated against `coord.tenant_devices`
/// and stamped into the claim audit row's `metadata.tenant_id`, so it is a
/// tenancy input and D1's rule requires it be populated with the same tenant
/// the bearer names. Unlike `agent_session_id` the key is OMITTED rather than
/// nulled when unknown: `null` and absent are identical to coord here, and
/// omitting keeps the wire shape a caller can read as "declared nothing".
fn claim_request_body(
    kind: &str,
    resource_key: &str,
    machine_id: &uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    tenant: crate::auth::TenantScope,
    metadata: serde_json::Value,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "kind": kind,
        "resource_key": resource_key,
        "machine_id": machine_id.to_string(),
        "agent_session_id": agent_session_id,
        "metadata": metadata,
    });
    if let Some(t) = tenant.declared_tenant() {
        body["tenant_id"] = serde_json::json!(t);
    }
    body
}

/// Why one `/claims/acquire` attempt produced no outcome: a transient coord
/// failure the caller may retry within its budget (a transport error, a body
/// read that failed, a 5xx), or a final one (any other non-success status, an
/// unparseable fully read body, no shared client).
#[derive(Debug)]
enum ClaimCallError {
    Transient(String),
    Final(String),
}

async fn pre_allocate_claim(
    coord_http_base: &str,
    machine_id: &uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    ctx: &ClaimSpawnContext,
    timeout: Duration,
) -> Result<AcquireOutcome, ClaimCallError> {
    let url = format!("{}/claims/acquire", coord_http_base.trim_end_matches('/'));
    let mut metadata = serde_json::json!({});
    if let Some(intent) = &ctx.intent {
        metadata["intent"] = serde_json::json!(intent);
    }
    if let Some(plan_id) = &ctx.plan_id {
        metadata["plan_id"] = serde_json::json!(plan_id);
    }
    if let Some(phase) = &ctx.phase {
        metadata["phase"] = serde_json::json!(phase);
    }
    // Phase 5 — the claim row coord writes is tenant-stamped, so both halves of
    // D1's rule apply: declare the tenant in the body AND present that tenant's
    // slot. `agent_session_id` is a loose id space here (some callers pass an
    // orchestration `task_run_id`, the operator's own terminal passes `None`),
    // so `Unresolved` is the common answer; a `worktree` key then takes its
    // repo's owning tenant when the resolver can name a bound one. Whatever
    // the scope, the claim presents device proof (`claim_auth`, plan
    // `2026-10-15-main-merge-claims-are-takeable-by-any-caller` Phase 4a).
    let scope = crate::claim_auth::claim_scope_for_resource(
        crate::session::session_tenant_scope(agent_session_id),
        ctx.kind,
        ctx.repo_path.as_deref(),
    )
    .await;
    let body = claim_request_body(
        ctx.kind,
        &ctx.resource_key,
        machine_id,
        agent_session_id,
        scope,
        metadata,
    );

    let client = crate::coord_http::coord_client()
        .ok_or_else(|| ClaimCallError::Final("no shared coord client".to_string()))?;
    let resp =
        crate::claim_auth::attach_claim_auth(client.post(&url).timeout(timeout).json(&body), scope)
            .send()
            .await
            .map_err(|e| {
                ClaimCallError::Transient(format!(
                    "POST {url}: {}",
                    acquire_retry::describe_reqwest_error(&e)
                ))
            })?;
    let status = resp.status();
    let body_text = resp.text().await.map_err(|e| {
        ClaimCallError::Transient(format!(
            "read /claims/acquire body: {}",
            acquire_retry::describe_reqwest_error(&e)
        ))
    })?;
    if !status.is_success() && status != reqwest::StatusCode::CONFLICT {
        let msg = format!(
            "POST /claims/acquire returned {} — body: {body_text}",
            status.as_u16()
        );
        return Err(if acquire_retry::status_is_transient(status) {
            ClaimCallError::Transient(msg)
        } else {
            ClaimCallError::Final(msg)
        });
    }
    let v: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
        ClaimCallError::Final(format!(
            "parse /claims/acquire body: {e} (raw: {body_text})"
        ))
    })?;
    match v.get("result").and_then(|r| r.as_str()) {
        Some("claimed") | Some("renewed") => {
            let ttl = v
                .get("ttl_seconds")
                .and_then(|n| n.as_i64())
                .unwrap_or_else(|| default_ttl_seconds_for(ctx.kind));
            Ok(AcquireOutcome::Acquired { ttl_seconds: ttl })
        }
        Some("held") => {
            let current_holder = v
                .get("current_holder")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            Ok(AcquireOutcome::Held(ClaimConflict {
                kind: ctx.kind.to_string(),
                resource_key: ctx.resource_key.clone(),
                current_holder,
                intent: ctx.intent.clone(),
            }))
        }
        Some(other) => Ok(AcquireOutcome::Other(format!(
            "/claims/acquire unexpected result `{other}` — body: {body_text}"
        ))),
        None => Ok(AcquireOutcome::Other(format!(
            "/claims/acquire body missing `result` discriminator: {body_text}"
        ))),
    }
}

/// The per-attempt bound on `/claims/acquire` when no retry budget is set —
/// today's 10 s.
const CLAIM_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// Acquire ONE claim from a [`ClaimSpawnContext`] and map the outcome into
/// an [`ActiveClaim`] (on `Acquired`) or an [`AllocateError`] (on `Held` →
/// `ClaimConflict`, on `Other`/transport → `Other`). Shared by both the
/// pre-allocate phase/file_glob claim and the per-repo `kind=worktree`
/// claims (Phase 1) so the acquire-and-map logic lives in one place.
///
/// A transient failure (transport, body read, 5xx) is retried while
/// `deadline` has room — the ONE deadline of the whole acquire (plan
/// `2026-10-31-continuation-worktree-acquire-failure-strands-the-allocation-and-tells-the-session-nothing`
/// D3). With [`acquire_retry::RetryDeadline::none`] exactly one attempt is
/// made, as before. A `held` is a real answer and is never retried.
async fn acquire_one_claim(
    coord_http_base: &str,
    machine_id: &uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    ctx: &ClaimSpawnContext,
    deadline: acquire_retry::RetryDeadline,
) -> Result<ActiveClaim, AllocateError> {
    let outcome = acquire_retry::retry_transient(
        "claims/acquire",
        deadline,
        |timeout| async move {
            let timeout = timeout.unwrap_or(CLAIM_ACQUIRE_TIMEOUT);
            match pre_allocate_claim(coord_http_base, machine_id, agent_session_id, ctx, timeout)
                .await
            {
                Ok(o) => acquire_retry::Attempt::Done(Ok(o)),
                Err(ClaimCallError::Final(e)) => acquire_retry::Attempt::Done(Err(e)),
                Err(ClaimCallError::Transient(e)) => acquire_retry::Attempt::Transient(e),
            }
        },
        |e| e,
    )
    .await;
    match outcome {
        Ok(AcquireOutcome::Acquired { ttl_seconds }) => {
            info!(
                "claims/acquire ok kind={} key={} ttl={}s",
                ctx.kind, ctx.resource_key, ttl_seconds
            );
            Ok(ActiveClaim {
                kind: ctx.kind.to_string(),
                resource_key: ctx.resource_key.clone(),
                ttl_seconds,
                agent_session_id,
                repo_path: ctx.repo_path.clone(),
            })
        }
        Ok(AcquireOutcome::Held(conflict)) => {
            warn!(
                "claims/acquire held kind={} key={} current_holder={}",
                conflict.kind, conflict.resource_key, conflict.current_holder
            );
            Err(AllocateError::ClaimConflict(conflict))
        }
        Ok(AcquireOutcome::Other(msg)) => Err(AllocateError::Other(msg)),
        Err(e) => Err(AllocateError::Other(e)),
    }
}

/// Release every claim in `claims` best-effort (used to unwind a partial
/// multi-claim acquire when a later claim is `Held`, and on the `Wait`
/// teardown path). Each release matches the owner token its acquire used.
async fn release_all_claims_best_effort(
    coord_http_base: &str,
    machine_id: &uuid::Uuid,
    claims: &[ActiveClaim],
) {
    for c in claims {
        release_claim_best_effort(
            coord_http_base,
            *machine_id,
            c.agent_session_id,
            &c.kind,
            &c.resource_key,
            c.repo_path.as_deref(),
        )
        .await;
    }
}

/// Ξ_Worktree Phase 7.5b — outcome of planning the per-repo
/// `canonical_checkout` lease acquire for a [`Isolation::SharedBranch`]
/// honor. Pure decision logic, no I/O: given the acquire outcome for each
/// repo in turn it decides whether the honor proceeds (all leases acquired,
/// appended to the session's `active_claims`) or bails (a peer holds one →
/// the partial set must be released and an [`AllocateError`] returned).
///
/// Extracted so the honor's serialize-or-bail contract is unit-testable
/// WITHOUT a live coord: the production loop performs the same per-repo
/// acquire and the same unwind-on-`Held`; this models that exact shape over
/// pre-computed per-repo outcomes.
#[derive(Debug)]
enum CanonicalLeasePlan {
    /// Every repo's lease acquired — append these to `active_claims` and
    /// proceed with the branch switch.
    Proceed { acquired: Vec<ActiveClaim> },
    /// A repo's lease was `Held`/errored — release `to_release` (the leases
    /// acquired BEFORE the failing repo) and bail with `error`.
    Bail {
        to_release: Vec<ActiveClaim>,
        error: AllocateError,
    },
}

/// Pure planner mirroring the production canonical-lease acquire loop: walk
/// the per-repo acquire outcomes in order, accumulating successes; the first
/// `Err` stops the walk and yields a [`CanonicalLeasePlan::Bail`] carrying the
/// successes-so-far (to release) and the error. All-`Ok` yields
/// [`CanonicalLeasePlan::Proceed`].
fn plan_canonical_leases(outcomes: Vec<Result<ActiveClaim, AllocateError>>) -> CanonicalLeasePlan {
    let mut acquired: Vec<ActiveClaim> = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        match outcome {
            Ok(claim) => acquired.push(claim),
            Err(error) => {
                return CanonicalLeasePlan::Bail {
                    to_release: acquired,
                    error,
                };
            }
        }
    }
    CanonicalLeasePlan::Proceed { acquired }
}

/// Per-kind default TTL — must stay in sync with coord's `default_ttl_for`
/// at `claims.rs:119-128`. Used only as a fallback when coord's response
/// omits `ttl_seconds` (shouldn't happen on success but be defensive).
fn default_ttl_seconds_for(kind: &str) -> i64 {
    match kind {
        "phase" => 7200,
        "file_glob" => 90,
        "worktree" => 300,
        "canonical_checkout" => 300,
        "branch_name" => 1800,
        "alembic_revision" => 600,
        "ci_wait" => 1800,
        _ => 300,
    }
}

/// Handle to the heartbeat task spawned for a claim. Dropping it stops
/// the task immediately.
#[derive(Debug)]
pub struct ClaimHeartbeatHandle {
    cancel: CancellationToken,
    join: Option<tokio::task::JoinHandle<()>>,
    /// Snake-case ClaimKind — for the eventual release call.
    pub kind: String,
    pub resource_key: String,
    pub machine_id: uuid::Uuid,
    pub coord_http_base: String,
    /// Same value carried so the release POST matches the acquire's owner token.
    pub agent_session_id: Option<uuid::Uuid>,
    /// The claim's checkout path, for the release's repo-tenant resolution
    /// (see [`ClaimSpawnContext::repo_path`]).
    pub repo_path: Option<std::path::PathBuf>,
}

impl Drop for ClaimHeartbeatHandle {
    /// Cancel, then abort — the third instance of the same defect fixed in
    /// `dirty_poller` and `agent_pusher`, found by sweeping for the shape.
    ///
    /// `Notify::notify_waiters()` stores no permit, so a shutdown arriving
    /// while this task was inside `heartbeat_once` was discarded; dropping
    /// the `JoinHandle` then detached the task instead of aborting it.
    ///
    /// The consequence here is the sharpest of the three. A leaked
    /// heartbeat keeps POSTing `/claims/heartbeat` forever, so the CLAIM
    /// never expires — the coordination layer goes on seeing a live holder
    /// for work that finished, and a `phase` claim (7200 s TTL) or a
    /// `worktree` claim blocks peers indefinitely instead of ageing out.
    /// A claim's TTL is only a backstop if something stops renewing it.
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

/// Spawn a tokio task that posts `/claims/heartbeat` every TTL/3 seconds.
/// On `HeartbeatResult::Stolen` or a `not_held` lapse, the task invokes
/// `on_stolen(current_holder, lapsed)` and exits — the displaced agent's
/// runner is responsible for surfacing the banner from there. `lapsed` is
/// `true` only for the no-rival `NotHeld` case, so a consumer that wants to
/// keep pre-#1557 behaviour (one generic "no longer held" message) can
/// still ignore it, while one that wants to stop calling an expiry a theft
/// can act on it.
///
/// The cancellation token returned via the handle's `Drop` is the
/// shutdown signal — the task exits on the next tick boundary.
pub fn spawn_heartbeat_task<F>(
    coord_http_base: String,
    machine_id: uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    kind: &str,
    resource_key: String,
    repo_path: Option<std::path::PathBuf>,
    ttl_seconds: i64,
    on_stolen: F,
) -> ClaimHeartbeatHandle
where
    F: Fn(Option<String>, bool) + Send + Sync + 'static,
{
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let kind_owned = kind.to_string();
    let resource_clone = resource_key.clone();
    let base_clone = coord_http_base.clone();

    let interval_secs: u64 = (ttl_seconds / 3).max(15) as u64;

    let join = tokio::spawn(heartbeat_loop(
        base_clone,
        machine_id,
        agent_session_id,
        kind_owned,
        resource_clone,
        repo_path.clone(),
        interval_secs,
        cancel_clone,
        on_stolen,
    ));

    ClaimHeartbeatHandle {
        cancel,
        join: Some(join),
        kind: kind.to_string(),
        resource_key,
        machine_id,
        coord_http_base,
        agent_session_id,
        repo_path,
    }
}

/// The heartbeat task's body, lifted out of [`spawn_heartbeat_task`] so a
/// test can drive it and observe the task actually ending. Mirrors the
/// `run` free functions in `dirty_poller` and `agent_pusher`, which exist
/// for the same reason.
#[allow(clippy::too_many_arguments)]
async fn heartbeat_loop<F>(
    base_clone: String,
    machine_id: uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    kind_owned: String,
    resource_clone: String,
    repo_path: Option<std::path::PathBuf>,
    interval_secs: u64,
    cancel_clone: CancellationToken,
    on_stolen: F,
) where
    F: Fn(Option<String>, bool) + Send + Sync + 'static,
{
    {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Skip the first tick (fires immediately) — we just acquired
        // the claim, no need to heartbeat in the same second.
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = cancel_clone.cancelled() => {
                    debug!(
                        "claim-heartbeat: stopping kind={kind_owned} key={resource_clone}"
                    );
                    return;
                }
            }
            // Cancellation must beat the heartbeat POST itself, not just
            // the wait: renewing a claim for work that has already been
            // torn down is precisely the phantom-holder this fixes.
            let outcome = tokio::select! {
                biased;
                _ = cancel_clone.cancelled() => {
                    debug!(
                        "claim-heartbeat: cancelled mid-beat kind={kind_owned} \
                         key={resource_clone}"
                    );
                    return;
                }
                res = heartbeat_once(
                    &base_clone,
                    machine_id,
                    agent_session_id,
                    &kind_owned,
                    &resource_clone,
                    repo_path.as_deref(),
                ) => res,
            };
            match outcome {
                Ok(HeartbeatTickOutcome::Ok) => {}
                Ok(HeartbeatTickOutcome::Stolen { current_holder }) => {
                    warn!(
                        "claim-heartbeat: stolen kind={kind_owned} key={resource_clone} \
                         current_holder={current_holder:?}"
                    );
                    on_stolen(current_holder, false);
                    return;
                }
                Ok(HeartbeatTickOutcome::NotHeld) => {
                    warn!(
                        "claim-heartbeat: claim lapsed (expired, nobody holds it) kind={kind_owned} key={resource_clone} — re-acquire before further work"
                    );
                    // `lapsed=true` lets a consumer distinguish this no-rival
                    // expiry from an actual theft; `current_holder` stays
                    // `None` either way since nothing names a stealer here.
                    on_stolen(None, true);
                    return;
                }
                Err(e) => {
                    warn!(
                        "claim-heartbeat: tick failed kind={kind_owned} key={resource_clone}: {e}"
                    );
                }
            }
        }
    }
}

enum HeartbeatTickOutcome {
    Ok,
    Stolen {
        current_holder: Option<String>,
    },
    /// The claim EXPIRED or was never held: coord says nobody holds it. We no
    /// longer hold it either, so the task stops exactly as it does on `Stolen`
    /// — the difference is that no rival is named.
    NotHeld,
}

async fn heartbeat_once(
    coord_http_base: &str,
    machine_id: uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    kind: &str,
    resource_key: &str,
    repo_path: Option<&std::path::Path>,
) -> Result<HeartbeatTickOutcome, String> {
    let url = format!("{}/claims/heartbeat", coord_http_base.trim_end_matches('/'));
    // Phase 5 — same rule as the acquire this renews: declare the tenant and
    // present its slot. Resolved per tick rather than captured at spawn so a
    // session that registers after the heartbeat loop starts is picked up.
    // Presented through `claim_auth`, so an unresolved scope still proves the
    // device.
    let scope = crate::claim_auth::claim_scope_for_resource(
        crate::session::session_tenant_scope(agent_session_id),
        kind,
        repo_path,
    )
    .await;
    let body = claim_request_body(
        kind,
        resource_key,
        &machine_id,
        agent_session_id,
        scope,
        serde_json::json!({}),
    );
    let client =
        crate::coord_http::coord_client().ok_or_else(|| "no shared coord client".to_string())?;
    let resp = crate::claim_auth::attach_claim_auth(
        client
            .post(&url)
            .timeout(Duration::from_secs(5))
            .json(&body),
        scope,
    )
    .send()
    .await
    .map_err(|e| format!("POST {url}: {e}"))?;
    let status = resp.status();
    let body_text = resp.text().await.map_err(|e| format!("read body: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "POST /claims/heartbeat {} — body: {body_text}",
            status.as_u16()
        ));
    }
    let v: serde_json::Value =
        serde_json::from_str(&body_text).map_err(|e| format!("parse heartbeat body: {e}"))?;
    match v.get("result").and_then(|r| r.as_str()) {
        Some("ok") => Ok(HeartbeatTickOutcome::Ok),
        Some("stolen") => {
            let h = v
                .get("current_holder")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string());
            Ok(HeartbeatTickOutcome::Stolen { current_holder: h })
        }
        // An expired or absent claim — coord's own verdict, not a transport
        // fault. It MUST NOT fall to the `Err` arm below: that arm only warns
        // and loops, so the task would beat a dead claim forever and never run
        // `on_stolen`. Plan
        // `2026-09-15-coord-claims-heartbeat-answers-an-expired-claim-as-stolen-with-no-holder`.
        Some("not_held") => Ok(HeartbeatTickOutcome::NotHeld),
        _ => Err(format!("heartbeat: unexpected body: {body_text}")),
    }
}

/// Best-effort release of a claim. Idempotent — returns `Ok(())` on
/// `Released` AND `NotHeld` outcomes, and on transport-level errors
/// (the caller is shutting down the spawn flow; observability matters
/// but correctness does not).
pub async fn release_claim_best_effort(
    coord_http_base: &str,
    machine_id: uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    kind: &str,
    resource_key: &str,
    repo_path: Option<&std::path::Path>,
) {
    let url = format!("{}/claims/release", coord_http_base.trim_end_matches('/'));
    // Phase 5 — the release verb matches the acquire's owner token, and coord
    // stamps `metadata.tenant_id` on the release audit row too, so it states
    // the same scope rather than defaulting, and presents device proof through
    // `claim_auth` like the acquire.
    let scope = crate::claim_auth::claim_scope_for_resource(
        crate::session::session_tenant_scope(agent_session_id),
        kind,
        repo_path,
    )
    .await;
    let body = claim_request_body(
        kind,
        resource_key,
        &machine_id,
        agent_session_id,
        scope,
        serde_json::json!({}),
    );
    let Some(client) = crate::coord_http::coord_client() else {
        warn!("release_claim_best_effort: no shared coord client");
        return;
    };
    match crate::claim_auth::attach_claim_auth(
        client
            .post(&url)
            .timeout(Duration::from_secs(5))
            .json(&body),
        scope,
    )
    .send()
    .await
    {
        Ok(r) => {
            debug!(
                "release_claim_best_effort: kind={kind} key={resource_key} status={}",
                r.status().as_u16()
            );
        }
        Err(e) => {
            debug!("release_claim_best_effort: kind={kind} key={resource_key} err={e}");
        }
    }
}

/// Returns true iff the worktree-per-session mode is enabled.
///
/// Phase 2b: **default ON** — every session (agent + operator/interactive
/// edit-declaring terminal) forks an isolated worktree from coord's
/// authoritative base (Phase 2a). Disabled only when `QONTINUI_AGENT_WORKTREE_MODE`
/// is an explicit falsy value (`0`/`false`/`no`, case-insensitive) — the
/// operator escape hatch. Mirrors `pull_executor_enabled()` in `fleet.rs`.
pub fn worktree_mode_enabled() -> bool {
    std::env::var(FLAG_ENV)
        .ok()
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true)
}

/// A repo the caller wants a worktree for, optionally paired with the
/// commit the worktree should branch off of.
///
/// `parent_sha` is `Option`:
/// - `None` (the default, omitted from the wire JSON via
///   `skip_serializing_if`) → coord deserializes it as `None` and runs
///   `decide_parent_sha`, returning its mirror's `coord_main_sha` — a base
///   independent of this runner's primary checkout (which may be parked
///   on a stale feature branch), but only as fresh as coord's 120 s
///   reconcile loop last left `mirror_state`; the response's
///   [`ParentShaProvenance`] says how fresh that was.
/// - `Some(sha)` → coord honors it verbatim (no re-resolve). Used only as
///   the local-`origin/<default>` fallback when coord can't decide a base
///   (repo not registered → HTTP 409 [`AllocateError::RepoNotRegistered`]).
#[derive(Debug, Clone, Serialize)]
pub struct RepoRequest {
    pub repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_sha: Option<String>,
}

/// How fresh the `parent_sha` coord stamped on an allocated worktree row
/// was, as coord itself judged it (plan
/// `2026-09-13-coord-allocate-serves-a-stale-mirror-sha-as-a-fresh-parent`
/// D3). Coord's `mirror_state` has no webhook writer — it is refreshed only
/// by the 120 s reconcile loop — so the sha it serves can be behind GitHub,
/// and this is the field that says so.
///
/// `Unknown` is the default AND the `#[serde(other)]` arm on purpose: a row
/// from an older coord (field absent) or a coord speaking a newer vocabulary
/// (string unrecognised) must never read as `Fresh`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ParentShaFreshness {
    /// Coord fetched the default branch from GitHub inside its freshness
    /// window before deciding the sha.
    Fresh,
    /// Coord served the sha knowing its mirror was behind (a failed or
    /// timed-out refresh, a bare repo behind the served GitHub tip, …); the
    /// `parent_sha_basis` names which.
    Stale,
    /// The caller pinned `parent_sha` itself, so coord did not decide it and
    /// has nothing to say about its age.
    CallerPinned,
    /// Coord could not judge, or said nothing at all. Last on purpose:
    /// serde requires the `other` arm to be the final variant.
    #[default]
    #[serde(other)]
    Unknown,
}

impl ParentShaFreshness {
    /// The wire spelling, for log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            ParentShaFreshness::Fresh => "fresh",
            ParentShaFreshness::Stale => "stale",
            ParentShaFreshness::Unknown => "unknown",
            ParentShaFreshness::CallerPinned => "caller_pinned",
        }
    }
}

/// The four freshness fields coord emits on every `/agents/allocate`
/// worktree row (D3), flattened into the row on the wire. Every field
/// defaults, so a body from a coord that predates them reads
/// `Unknown` / `None` — never `Fresh`, never an age of `0`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, Default)]
pub struct ParentShaProvenance {
    #[serde(default)]
    pub parent_sha_freshness: ParentShaFreshness,
    /// RFC 3339 instant coord last observed the sha's ref, when it has one.
    #[serde(default)]
    pub parent_sha_observed_at: Option<String>,
    /// Seconds between that observation and the allocate; `None` when
    /// unmeasured (coord never emits `0` to mean "unknown").
    #[serde(default)]
    pub parent_sha_age_secs: Option<i64>,
    /// Coord's ASCII reason for the verdict — `fetched`, `fetch_failed`,
    /// `no_fetch_stamp`, `refresh_timeout`, `bare_behind_served_github`,
    /// `diverged`, `caller_pinned`, …
    #[serde(default)]
    pub parent_sha_basis: Option<String>,
}

impl ParentShaProvenance {
    /// WARN when coord did not vouch for the sha as fresh. This is the
    /// runner's whole response to a stale parent (D6): it is logged, never
    /// fast-forwarded — a client-side fast-forward would disagree with the
    /// `parent_sha` coord stamped on `coord.agent_worktrees` and with
    /// `fs_observer`'s diff base, so the worktree forks off the sha exactly
    /// as served and the log line is what an operator reads.
    pub fn warn_if_not_fresh(&self, repo: &str, parent_sha: &str) {
        if self.parent_sha_freshness == ParentShaFreshness::Fresh {
            return;
        }
        warn!(
            "allocate: parent_sha not vouched fresh by coord (forking off it as served, \
             no client-side fast-forward): repo={} parent_sha={} freshness={} basis={} \
             observed_at={} age_secs={}",
            repo,
            parent_sha,
            self.parent_sha_freshness.as_str(),
            self.parent_sha_basis.as_deref().unwrap_or("<none>"),
            self.parent_sha_observed_at.as_deref().unwrap_or("<none>"),
            self.parent_sha_age_secs
                .map(|a| a.to_string())
                .unwrap_or_else(|| "<unmeasured>".to_string()),
        );
    }
}

/// A single materialized worktree as returned by
/// `allocate_and_materialize_with_claim`.
/// `worktree_path` is the actual on-disk path the runner created (matches
/// coord's `suggested_path` in the happy path, but the runner is allowed
/// to deviate — e.g. tighter disk).
#[derive(Debug, Clone, Serialize)]
pub struct MaterializedWorktree {
    pub repo: String,
    pub branch: String,
    pub parent_sha: String,
    pub worktree_path: PathBuf,
    /// Coordination Phase 5 / bottleneck Row 4 — the non-`heads`
    /// remote ref this worktree's branch pushes to
    /// (`refs/agent/<m>-<a>`). Source of truth is coord's allocate
    /// response; [`remote_agent_ref`] recomputes it as a fallback
    /// when talking to a pre-Phase-5 coord.
    pub push_ref: String,
    /// How fresh coord judged `parent_sha` to be, as served on the row.
    #[serde(flatten)]
    pub parent_sha_provenance: ParentShaProvenance,
}

/// Mirror of `qontinui-coord::ref_namespace::remote_agent_ref` — kept
/// in lockstep (no shared crate). Logical branch `agent/<m>-<a>` maps
/// to the non-`heads` remote ref `refs/agent/<m>-<a>` so the default
/// `+refs/heads/*:...` fetch refspec skips the ~10K agent refs at
/// fleet scale (Row 4). A non-agent branch maps verbatim under the
/// prefix (defensive — allocated agents always start with `agent/`).
pub fn remote_agent_ref(branch: &str) -> String {
    let rest = branch.strip_prefix("agent/").unwrap_or(branch);
    format!("refs/agent/{rest}")
}

/// Resolve a repo's local default branch from `origin/HEAD`, falling back
/// to `main`.
///
/// This was a third hand-rolled copy of the same `origin/HEAD` read, kept
/// local because importing `fleet::resolve_default_branch` would have pulled
/// the allocation path into fleet internals. [`crate::git_trunk`] is not
/// fleet internals — it is a leaf module with no dependency of its own — so
/// that reason no longer holds and all the copies now share one resolver.
///
/// The shared resolver additionally `rev-parse`-verifies the ref, which
/// matters more here than anywhere else: [`resolve_origin_default_sha`] turns
/// this branch name into the **parent SHA a new worktree is forked from**, so
/// a stale `origin/HEAD` naming a deleted branch used to fail the allocation
/// outright. It now falls through to `origin/main` and only guesses `main`
/// when nothing at all resolves.
fn resolve_local_default_branch(canonical: &Path) -> String {
    crate::git_trunk::resolve_trunk_branch(canonical).unwrap_or_else(|| "main".to_string())
}

/// Resolve the local `origin/<default>` SHA for `canonical` — the base used
/// as the local fallback when coord can't decide a parent
/// ([`AllocateError::RepoNotRegistered`]). Forking off `origin/<default>`
/// (not the primary checkout's possibly-stale HEAD) is the whole point of
/// Phase 2a. `<default>` is resolved via [`resolve_local_default_branch`].
fn resolve_origin_default_sha(canonical: &Path) -> Result<String, String> {
    let default = resolve_local_default_branch(canonical);
    let sha = run_git_command(canonical, &["rev-parse", &format!("origin/{default}")])
        .map_err(|e| format!("git rev-parse origin/{default}: {e}"))?;
    let sha = sha.trim().to_string();
    if sha.is_empty() {
        return Err(format!("git rev-parse origin/{default}: empty SHA"));
    }
    Ok(sha)
}

/// Result of a full allocate + materialize round-trip.
///
/// Row 9 Phase 2 added `token`/`token_jti`/`token_exp`: the scoped
/// JWT coord issued at allocation. Phase 3's pusher daemon
/// (`crate::agent_pusher`) consumes these to authenticate
/// pushes to the coord-hosted git origin. Empty `token` (JWT keys
/// not configured on coord) means "skip pusher spawn for this
/// allocation."
///
/// Plan 2026-05-18-agent-spawn-coordination Phase 3 added the spawn-time
/// claim; plan 2026-06-06-session-scoped-multi-repo-workspace-coordination
/// Phase 1 widened it from a single claim to a collection:
/// `active_claims` carries EVERY claim the spawn flow pre-acquired —
/// one `kind=worktree` claim per materialized repo (always), plus the
/// optional `phase`/`file_glob` claim as just one more entry when the
/// caller declared a plan_id/phase or `declared_overlap_paths`. Callers
/// spawn one heartbeat task per entry and release every entry on agent
/// completion. Empty when no claim was acquired (worktree mode off, or
/// the no-op test builders).
#[derive(Debug, Clone, Serialize)]
pub struct AllocateResult {
    pub agent_id: String,
    pub worktrees: Vec<MaterializedWorktree>,
    pub token: String,
    pub token_jti: uuid::Uuid,
    pub token_exp: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub active_claims: Vec<ActiveClaim>,
    /// coord's `sibling_notes` for this allocation, each already forced onto one
    /// bounded line by [`sibling_note_log_line`]. A spawn path with a prompt to
    /// carry them puts them in front of the agent, so a skipped build sibling is
    /// known before cargo fails on the missing checkout.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sibling_notes: Vec<String>,
}

/// Per-spawn active claim — the resource_key / kind / TTL acquired
/// before `/agents/allocate`. Surfaced via [`AllocateResult`] so the
/// caller can spawn a heartbeat task and release on agent completion.
#[derive(Debug, Clone, Serialize)]
pub struct ActiveClaim {
    pub kind: String,
    pub resource_key: String,
    pub ttl_seconds: i64,
    /// coord-assigned per-agent session id; folded into the claim owner
    /// token so two agents on one machine are distinct holders. Sent
    /// identically on acquire/heartbeat/release. Plan
    /// 2026-06-03-coord-session-scoped-claim-owner follow-up.
    pub agent_session_id: Option<uuid::Uuid>,
    /// [`ClaimSpawnContext::repo_path`], carried so the heartbeat and the
    /// release resolve the same repo tenant the acquire did. Runner-local:
    /// never serialized to the webview.
    #[serde(skip)]
    pub repo_path: Option<std::path::PathBuf>,
}

// =============================================================================
// Phase 3 — allocate-response `isolation` directive.
// =============================================================================

/// coord's per-allocation isolation directive (Ξ_Worktree Phase 3). The
/// runner honors whichever mode coord picks; an absent or unknown
/// `isolation` field on the response defaults to
/// [`Isolation::Worktree`] with [`TargetMode::Junctioned`] — today's
/// behavior — so an older coord (no field) keeps working unchanged.
///
/// Wire shape (serde-tagged by `mode`):
/// ```json
/// {"mode":"worktree","target":"junctioned"}
/// {"mode":"worktree","target":"dedicated"}
/// {"mode":"shared_branch"}
/// {"mode":"wait","reason":"...","blocking":"...","retry_when":"..."}
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Isolation {
    /// Materialize a `git worktree add`. `target` controls whether the
    /// build `target` dir is junctioned to the canonical tree (today's
    /// default) or left as a real dedicated dir.
    Worktree {
        #[serde(default)]
        target: TargetMode,
    },
    /// Do NOT create a worktree — the agent works on a feature branch in
    /// the canonical checkout.
    SharedBranch,
    /// Do NOT materialize anything; surface the wait reason to the caller
    /// (e.g. a held upstream resource). The runner does not spin — it
    /// returns this as a typed outcome the caller logs / retries on.
    Wait {
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        blocking: Option<String>,
        #[serde(default)]
        retry_when: Option<String>,
    },
}

impl Default for Isolation {
    fn default() -> Self {
        // Back-compat: a response with no `isolation` field (older coord)
        // deserializes the `Option<Isolation>` as `None`; the caller maps
        // that to this default — a junctioned worktree, today's behavior.
        Isolation::Worktree {
            target: TargetMode::Junctioned,
        }
    }
}

/// Build-`target` junction policy for [`Isolation::Worktree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TargetMode {
    /// Junction the build `target` dir into the worktree from the
    /// canonical tree (shared compiled artifacts). Today's default.
    #[default]
    Junctioned,
    /// Leave the build `target` dir as a real, dedicated dir for this
    /// worktree (no `target` junction step). `node_modules` may still
    /// junction per the runner's default.
    Dedicated,
}

/// Outcome of a full allocate + materialize round-trip. Widened (Phase 3)
/// from a bare [`AllocateResult`] so coord's `isolation` directive can
/// steer the runner into a non-worktree materialization without a silent
/// fallthrough.
///
/// - [`MaterializeOutcome::Worktrees`] — coord chose `worktree` (junctioned
///   or dedicated target); carries the same [`AllocateResult`] the legacy
///   flow returned, so the heartbeat / daemon / pusher wiring is unchanged.
/// - [`MaterializeOutcome::SharedBranch`] — coord chose `shared_branch`;
///   the runner created / checked out the feature branch in the canonical
///   checkout. The materialized `path` is the canonical checkout itself.
/// - [`MaterializeOutcome::Wait`] — coord chose `wait`; nothing was
///   materialized. The caller logs and retries later; it MUST NOT spin.
#[derive(Debug, Clone, Serialize)]
pub enum MaterializeOutcome {
    Worktrees(AllocateResult),
    SharedBranch(SharedBranchResult),
    Wait(WaitOutcome),
}

/// Result of an [`Isolation::SharedBranch`] materialization: a real
/// feature branch checked out in the canonical checkout (NOT a worktree).
#[derive(Debug, Clone, Serialize)]
pub struct SharedBranchResult {
    pub agent_id: String,
    /// Per-repo branches created/checked out in the canonical checkout.
    pub branches: Vec<SharedBranchRepo>,
    pub token: String,
    pub token_jti: uuid::Uuid,
    pub token_exp: i64,
    /// Every pre-acquired claim for this shared-branch allocation — one
    /// `kind=worktree` claim per repo (keyed on the canonical checkout the
    /// branch lives in) plus the optional phase/file_glob claim. Converted
    /// in lockstep with [`AllocateResult::active_claims`] (Phase 1) so the
    /// shared-branch path is never single-claim.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub active_claims: Vec<ActiveClaim>,
    /// coord's `sibling_notes` for this allocation, carried exactly as on
    /// [`AllocateResult::sibling_notes`] so the shared-branch arm does not drop
    /// what the worktree arm hands to the agent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sibling_notes: Vec<String>,
}

/// One repo's shared-branch checkout.
#[derive(Debug, Clone, Serialize)]
pub struct SharedBranchRepo {
    pub repo: String,
    pub branch: String,
    pub parent_sha: String,
    /// The canonical checkout path the branch was created in (the agent's
    /// cwd is this path, NOT a separate worktree dir).
    pub checkout_path: PathBuf,
    pub push_ref: String,
    #[serde(flatten)]
    pub parent_sha_provenance: ParentShaProvenance,
    /// The ref the canonical checkout was on BEFORE this allocation switched
    /// it: a branch name, or the commit sha when HEAD was detached. Equal to
    /// `branch` when the checkout was already on the agent branch and no
    /// switch happened. What a refused spawn's restore
    /// ([`shared_branch_restore`]) switches back to.
    pub prior_ref: String,
    /// `git rev-parse HEAD` read right after the switch succeeded — the commit
    /// the restore requires HEAD to still be at, so a commit made on the agent
    /// branch since is never switched away from.
    pub switched_to_sha: String,
}

/// The leading token of a session refused because it got no worktree of its
/// own: a foreign-repo gate continuation (`agent_runtime`), coord's
/// `shared_branch` refused by a caller that does not accept it, and an
/// orchestration worker (`orchestration_loop::ai_session_executor`). Stable,
/// like [`canonical_paths::WORKDIR_NOT_A_CHECKOUT`].
pub const NO_ISOLATED_WORKTREE: &str = "no_isolated_worktree";

/// The leading token of a gate continuation's `spawn_failed` detail when it
/// asked for isolation and coord's `/agents/allocate` kept failing transiently
/// until the acquire's retry budget ran out ([`AllocateError::Unavailable`]).
/// Gate continuations only: such a continuation is refused rather than run in
/// the shared workspace root, and coord re-offers the gate on its bounded
/// spawn-retry schedule; a work-unit continuation keeps the fallback and its
/// note, since it posts no outcome to be re-offered from
/// (plan
/// `2026-11-26-allocate-under-a-continuation-burst-sends-isolated-continuations-to-the-shared-workspace-root`
/// D2). Stable, because coord must match it: the re-offer REQUIRES coord's
/// `classify_spawn_failure` to class this head as retriable (the qontinui-coord
/// half, plan Phase 1; landed as qontinui-coord `d316bf690`). A coord build
/// predating it treats the refusal as deterministic and raises a spawn-failed
/// alert instead of re-offering.
pub const WORKTREE_ALLOCATE_UNAVAILABLE: &str = "worktree_allocate_unavailable";

/// Whether an allocate may honor coord's `shared_branch` directive, which
/// checks the agent's branch out IN the canonical checkout instead of cutting
/// a worktree.
///
/// An interactive terminal honors it: an operator's shell on a feature branch
/// of the shared checkout is a supported mode. An autonomous orchestration
/// worker refuses it, because for an editor that nobody watches the shared
/// checkout IS the failure isolation exists to prevent (plan
/// `2026-09-23-conductor-e2e-phase1-defects` Phase 1). The refusal happens
/// BEFORE any lease or branch switch, so the operator's checkout is never
/// parked on a branch that nothing will work on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedBranchPolicy {
    Honor,
    Refuse,
}

/// The refusal [`allocate_and_materialize_with_claim`] returns when coord
/// chose `shared_branch` under [`SharedBranchPolicy::Refuse`]. Leads with the
/// `no_isolated_worktree` token the continuation path already uses for the
/// same condition, so a reader greps one token for both.
pub(crate) fn shared_branch_policy_refusal(repos: &[RepoRequest]) -> String {
    let names: Vec<&str> = repos.iter().map(|r| r.repo.as_str()).collect();
    format!(
        "{}: coord chose shared_branch for {}, and this caller does not accept the shared \
         checkout; refused before any branch switch",
        NO_ISOLATED_WORKTREE,
        names.join(", ")
    )
}

/// Result of an [`Isolation::Wait`] directive — nothing materialized.
#[derive(Debug, Clone, Serialize)]
pub struct WaitOutcome {
    pub agent_id: String,
    pub reason: Option<String>,
    pub blocking: Option<String>,
    pub retry_when: Option<String>,
}

/// Coord's JSON response shape for `POST /agents/allocate`. Mirrored
/// here so we don't have to share a crate just for two structs.
#[derive(Debug, Deserialize)]
struct CoordAllocateResponse {
    agent_id: String,
    worktrees: Vec<CoordAllocatedWorktree>,
    /// Row 9 Phase 2 — scoped JWT covering all branches in this
    /// allocation. Empty when coord's JWT keys aren't configured
    /// (dev fallback).
    #[serde(default)]
    token: String,
    #[serde(default)]
    token_jti: Option<uuid::Uuid>,
    #[serde(default)]
    token_exp: Option<i64>,
    /// Coordination Phase 5 — per-agent out-of-tree Cargo path-dep
    /// override. Absent (pre-Phase-5 coord) or null (single-repo
    /// agent) → no override written.
    #[serde(default)]
    cargo_config: Option<CoordCargoConfig>,
    /// Ξ_Worktree Phase 3 — per-allocation isolation directive. Absent
    /// (older coord) → `None`, which the materializer maps to
    /// [`Isolation::default`] (junctioned worktree, today's behavior).
    #[serde(default)]
    isolation: Option<Isolation>,
    /// Plan `2026-10-02-allocate-skips-a-declared-sibling-silently`: one
    /// redacted line per thing coord could NOT establish while expanding the
    /// requested repos' declared build siblings — a cold or stale canonical
    /// mirror, an unparseable `.qontinui/ci.toml`, a repo missing from coord's
    /// registry. A non-empty list means a sibling this allocation may need was
    /// NOT provisioned, which otherwise surfaces minutes later as a cargo
    /// `failed to read …/Cargo.toml`. Absent on an older coord, and empty
    /// (key omitted) when there is nothing to report — absent is UNKNOWN, not
    /// "nothing skipped", so nothing is logged for it either way.
    #[serde(default)]
    sibling_notes: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CoordCargoConfig {
    /// Absolute target path —
    /// `<COORD_WORKTREE_ROOT>/<agent_id>/.cargo/config.toml`.
    path: String,
    contents: String,
}

#[derive(Debug, Clone, Deserialize)]
struct CoordAllocatedWorktree {
    repo: String,
    branch: String,
    parent_sha: String,
    worktree_path: String,
    #[allow(dead_code)]
    status: String,
    /// Coordination Phase 5 — non-`heads` push ref. `#[serde(default)]`
    /// so a pre-Phase-5 coord (no field) still deserializes; the
    /// empty string triggers the [`remote_agent_ref`] fallback at
    /// materialization.
    #[serde(default)]
    push_ref: String,
    /// `requested` (a repo this allocation asked for) or `declared_sibling`
    /// (a build-dependency sibling coord added from the repo's
    /// `.qontinui/ci.toml` `[[siblings]]`). Absent on an older coord.
    #[serde(default)]
    origin: Option<String>,
    /// Plan `2026-10-03-an-explicitly-named-sibling-is-allocated-without-the-cargo-override-so-every-build-copies-it`
    /// - set by coord on a `requested` row that a co-requested consumer also
    /// declares as a build sibling and that is not plausibly being edited: the
    /// commit its `.siblings/<repo>@<sha>/` store entry must hold. The row's
    /// own worktree is cut as usual; only coord's `cargo_config` override
    /// points at the store. Absent on an older coord.
    #[serde(default)]
    sibling_store_sha: Option<String>,
    /// D3 — the four `parent_sha_*` freshness fields, flattened. Each
    /// defaults, so an older coord's row reads `Unknown` / `None`.
    #[serde(flatten)]
    parent_sha_provenance: ParentShaProvenance,
    /// Set when coord cut this worktree from an overlapping peer's OPEN PR
    /// head instead of main (plan
    /// `2026-10-01-hub-conflicts-are-prevented-at-intent-time` Phase 1): the
    /// base is then not on the default branch, so [`ensure_stacked_parent`]
    /// fetches `refs/pull/<pr_number>/head` first and a miss keeps its own
    /// typed refusal. Coord sends it only to a caller that
    /// declared `accepts_stacked_parent: true`. Absent on an older coord.
    #[serde(default)]
    stacked_on: Option<CoordStackedOn>,
}

/// `worktrees[].stacked_on` on coord's allocate response (coord
/// `stack_parent::StackedOn`). The overlap paths that triggered the stack are
/// logged by coord only — `POST /agents/allocate` is anonymous.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct CoordStackedOn {
    pub(crate) repo: String,
    pub(crate) pr_number: i64,
    pub(crate) head_sha: String,
    /// A fixed enum string coord emits (`overlaps_open_peer_pr` today).
    #[serde(default)]
    pub(crate) reason: String,
}

/// Why a stacked base could not be materialised. Never a fall-back to main:
/// cutting the worktree from main instead would hand the session a base coord
/// did not choose, and the stack edge coord recorded would then describe a
/// branch that is not stacked at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackedParentUnavailable {
    pub repo: String,
    pub pr_number: i64,
    pub parent_sha: String,
    pub detail: String,
}

/// The refspec that brings a stacked base into the local object store, after
/// checking the row is self-consistent. Pure, so the refusals are testable
/// without a repo: a non-positive PR number, or a `stacked_on.head_sha` that is
/// not the row's `parent_sha`, is refused rather than fetched and guessed at.
pub(crate) fn stacked_parent_refspec(
    stacked: &CoordStackedOn,
    row_repo: &str,
    parent_sha: &str,
) -> Result<String, String> {
    // Coord stacks only on a peer in the same repo; compare bare names (the
    // row may be `name`, `stacked_on.repo` is `owner/name`), so a cross-repo
    // row is refused before fetching an unrelated PR number from this origin.
    let bare = |r: &str| {
        let t = r.trim_end_matches('/');
        t.rsplit('/').next().unwrap_or(t).to_ascii_lowercase()
    };
    if bare(&stacked.repo) != bare(row_repo) {
        return Err(format!(
            "stacked_on names repo {} but the row is for {row_repo}",
            stacked.repo
        ));
    }
    if stacked.pr_number <= 0 {
        return Err(format!(
            "stacked_on names PR #{} — not a pull request number",
            stacked.pr_number
        ));
    }
    if !stacked.head_sha.eq_ignore_ascii_case(parent_sha) {
        return Err(format!(
            "stacked_on.head_sha {} disagrees with the row's parent_sha {parent_sha}",
            stacked.head_sha
        ));
    }
    Ok(format!("refs/pull/{}/head", stacked.pr_number))
}

/// For a row coord stacked on a peer PR head: fetch `refs/pull/<n>/head` into
/// `canonical`, then require the parent commit to be present. A row with no
/// `stacked_on` is a no-op. A failed fetch is not fatal by itself (the commit
/// may already be local); the commit being absent afterwards is, and it is
/// returned typed — never a silent fall-back to main.
fn ensure_stacked_parent(
    canonical: &Path,
    w: &CoordAllocatedWorktree,
) -> Result<(), AllocateError> {
    let Some(stacked) = w.stacked_on.as_ref() else {
        return Ok(());
    };
    let unavailable = |detail: String| {
        AllocateError::StackedParentUnavailable(StackedParentUnavailable {
            repo: w.repo.clone(),
            pr_number: stacked.pr_number,
            parent_sha: w.parent_sha.clone(),
            detail,
        })
    };
    let refspec = stacked_parent_refspec(stacked, &w.repo, &w.parent_sha).map_err(unavailable)?;
    let fetch_err = match run_git_command(canonical, &["fetch", "origin", &refspec]) {
        Ok(_) => None,
        Err(e) => {
            let e = parent_commit::scrub(&e);
            warn!(
                "stacked base fetch failed: repo={} {refspec}: {e} (checking whether the \
                 commit is already present)",
                w.repo
            );
            Some(e)
        }
    };
    let probe = format!("{}^{{commit}}", w.parent_sha);
    match run_git_command(canonical, &["cat-file", "-e", &probe]) {
        Ok(_) => {
            info!(
                "stacked base present: repo={} branch={} parent_sha={} peer={}#{} reason={}",
                w.repo, w.branch, w.parent_sha, stacked.repo, stacked.pr_number, stacked.reason
            );
            Ok(())
        }
        Err(e) => Err(unavailable(match fetch_err {
            Some(f) => format!("fetch of {refspec} failed ({f}); commit absent ({e})"),
            None => format!("fetched {refspec} but the commit is absent ({e})"),
        })),
    }
}

/// One coord `sibling_notes` entry, made safe for a single log line. coord
/// already sanitizes every note to one line, but the runner does not take a
/// remote peer's word for what lands in its own log: control characters and
/// every non-space whitespace (a newline, or U+2028/U+2029, would forge an
/// extra apparent log line) and bidi overrides/isolates (which visually
/// reorder a line) become spaces, and the line is bounded.
pub(crate) fn sibling_note_log_line(note: &str) -> String {
    const MAX_CHARS: usize = 600;
    let one_line: String = note
        .chars()
        .map(|c| {
            let bidi = matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
            if c.is_control() || (c.is_whitespace() && c != ' ') || bidi {
                ' '
            } else {
                c
            }
        })
        .take(MAX_CHARS)
        .collect();
    if note.chars().count() > MAX_CHARS {
        format!("{one_line}…")
    } else {
        one_line
    }
}

/// Error variants returned by [`allocate_and_materialize_with_claim`]. Distinct
/// from a plain `String` so the runner-side caller can pattern-match
/// the spawn-time claim conflict and surface a structured Tauri event
/// to the webview (per plan 2026-05-18-agent-spawn-coordination Phase 3).
#[derive(Debug, Clone)]
pub enum AllocateError {
    /// `POST /claims/acquire` returned `result: held`. The webview's
    /// ConflictModal listens for `agent-claim-conflict` events with
    /// this payload.
    ClaimConflict(ClaimConflict),
    /// Coord's `decide_parent_sha` returned `RepoNotRegistered` (HTTP 409,
    /// body `{"error":"repo_not_registered","repo":<repo>}`): the repo is
    /// not in `coord.canonical_repos` so coord has no authoritative base to
    /// branch off and no `parent_sha` was supplied. The String is the
    /// offending repo slug. The caller retries ONCE pinning the local
    /// `origin/<default>` SHA so the worktree still forks off a fresh base.
    RepoNotRegistered(String),
    /// Coord answered `isolation: wait` — nothing was materialized and every
    /// pre-acquired claim was already released. Typed rather than a `"wait:"`
    /// string prefix because callers branch on it: an interactive terminal logs
    /// it and falls back to its shared cwd, while an orchestration worker
    /// treats it as "not yet" and stays queued (plan
    /// `2026-09-23-conductor-e2e-phase1-defects` Phase 1).
    Wait(WaitOutcome),
    /// Coord stacked a row on a peer PR head (`stacked_on`) and that commit
    /// could not be brought into the local repo. A distinct variant so the
    /// failure names its cause (repo, PR, sha) in logs and refusal text; callers
    /// today treat it like any other allocate error, and a retry goes back
    /// through coord, so it is never a runner-side fall-back to main.
    StackedParentUnavailable(StackedParentUnavailable),
    /// `/agents/allocate` failed transiently (transport error, timeout, 5xx)
    /// on every attempt until a NON-ZERO retry budget ran out, or a retry was
    /// answered `client_allocation_id_duplicate` (an earlier attempt committed
    /// and only its answer was lost). Coord was there but could not answer in
    /// time; nothing was materialized and the claims are released. Only a
    /// budgeted (unattended) acquire produces it — a zero-budget caller's
    /// single transient failure stays [`AllocateError::Other`], as before. A
    /// gate continuation that asked for isolation refuses its fallback cwd on
    /// it (plan
    /// `2026-11-26-allocate-under-a-continuation-burst-sends-isolated-continuations-to-the-shared-workspace-root`
    /// D2).
    Unavailable(String),
    /// Anything else — config errors, transport failures, coord 5xx,
    /// `git worktree add` failures, etc.
    Other(String),
}

impl std::fmt::Display for AllocateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AllocateError::ClaimConflict(c) => write!(
                f,
                "claim already held: kind={} resource_key={} current_holder={}",
                c.kind, c.resource_key, c.current_holder
            ),
            AllocateError::RepoNotRegistered(repo) => write!(
                f,
                "repo {repo} not registered in coord.canonical_repos and no parent_sha supplied"
            ),
            AllocateError::Wait(w) => write!(
                f,
                "wait: coord declined to materialize agent_id={} reason={:?} blocking={:?} \
                 retry_when={:?}",
                w.agent_id, w.reason, w.blocking, w.retry_when
            ),
            AllocateError::StackedParentUnavailable(u) => write!(
                f,
                "stacked base unavailable: repo={} pr=#{} parent_sha={} ({}); not falling \
                 back to main",
                u.repo, u.pr_number, u.parent_sha, u.detail
            ),
            AllocateError::Unavailable(s) | AllocateError::Other(s) => f.write_str(s),
        }
    }
}

impl From<String> for AllocateError {
    fn from(s: String) -> Self {
        AllocateError::Other(s)
    }
}

/// Resolve the runner-local target for one agent worktree, OUTSIDE the
/// project tree.
///
/// Coord's `suggest_worktree_path` is host-neutral and its absolute form is
/// computed for coord's OWN host, so neither is usable here. The runner owns
/// its on-disk layout: the worktree lands at
/// `agent_worktree_root(canonical)/<agent_id>/<repo_name>` — a sibling of the
/// project root by default (see [`canonical_paths::agent_worktree_root`]),
/// NOT under `canonical`. Materializing INSIDE the checkout caused Windows
/// watcher deletion-locks, dirty-tree pollution, and editor noise; relocating
/// outside fixes all three.
///
/// The env escape hatch now lives in the resolver (an *absolute*
/// `QONTINUI_WORKTREE_ROOT` / `COORD_WORKTREE_ROOT`); this fn no longer
/// passes a coord-suggested path through, because a relative cwd silently
/// resolves against the runner process's ambient cwd at PTY spawn (observed
/// as coord-spawned sessions landing in the user's home dir).
fn local_worktree_target(canonical: &Path, agent_id: &str, repo_name: &str) -> PathBuf {
    canonical_paths::agent_worktree_root(canonical)
        .join(agent_id)
        .join(repo_name)
}

/// Re-root coord's per-agent Cargo override (`cc.path` + the `paths = [ … ]`
/// body in `cc.contents`) from coord's host agent-root onto this runner's
/// local agent-root.
///
/// Coord's [`render`](../../../qontinui-coord/src/cargo_overrides.rs) computes
/// `cc.path = <coord_agent_root>/.cargo/config.toml` and lists each sibling
/// worktree under `<coord_agent_root>/<repo>`. After the runner relocates its
/// worktrees, BOTH are stale. This rewrites every occurrence of coord's
/// agent-root prefix to `local_agent_root`, preserving coord's eligibility
/// allowlist decision (we relocate, never re-derive). Returns
/// `(rerooted_path, rerooted_contents)`.
///
/// - coord's agent-root is recovered as `parent(parent(cc.path))` (since
///   `cc.path` ends in `<agent_root>/.cargo/config.toml`).
/// - If coord emitted a RELATIVE path (no `COORD_WORKTREE_ROOT` set), or its
///   agent-root cannot be recovered, the prefix replacement is best-effort: we
///   still force `cc.path` under the local agent-root and rewrite contents by
///   the recovered (possibly relative) prefix where possible.
///
/// All comparisons are on forward-slash-normalized strings so the Windows
/// `D:\…` and POSIX `/…` shapes both match. The emitted paths use forward
/// slashes (Cargo + the local target builder both accept them).
fn reroot_cargo_override(
    cc_path: &str,
    cc_contents: &str,
    local_agent_root: &Path,
    agent_id: &str,
) -> (String, String) {
    let local_root = local_agent_root.to_string_lossy().replace('\\', "/");
    let local_root = local_root.trim_end_matches('/').to_string();

    let norm_path = cc_path.replace('\\', "/");
    // coord agent-root = parent of parent of cc.path
    // (`<root>/.cargo/config.toml`).
    let coord_root = std::path::Path::new(&norm_path)
        .parent() // <root>/.cargo
        .and_then(|p| p.parent()) // <root>
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());

    let new_path = format!("{local_root}/.cargo/config.toml");

    // Normalize the body's backslashes to forward slashes so the prefix match
    // is shape-agnostic (coord emits forward slashes today, but be robust).
    let norm_contents = cc_contents.replace('\\', "/");

    let new_contents = match &coord_root {
        // Robust path: replace coord's agent-root prefix everywhere in the
        // body. This covers BOTH the absolute (`COORD_WORKTREE_ROOT` set) and
        // the relative (host-neutral `agent-worktrees/<agent_id>`) shapes,
        // since `parent(parent(cc.path))` recovers the same relative or
        // absolute prefix that the `paths` entries are built from. Preserves
        // the `<repo>` tail coord chose per eligible crate.
        Some(root) => norm_contents.replace(root, &local_root),
        // Degenerate: cc.path had no recoverable agent-root (fewer than two
        // path components). Re-anchor by the `/<agent_id>/` segment if present;
        // otherwise warn and keep the body unmodified (file still relocated).
        None => {
            let anchor = format!("/{agent_id}/");
            if !agent_id.is_empty() && norm_contents.contains(&anchor) {
                // Replace `<anything>/<agent_id>/` prefixes with
                // `<local_root>/<agent_id>/` — coord always emits
                // `<root>/<agent_id>/<repo>`, so cut at the agent_id segment.
                reanchor_by_agent_id(&norm_contents, agent_id, &local_root)
            } else {
                warn!(
                    "phase5 cargo override: could not recover coord agent-root \
                     from path {cc_path:?}; contents written unmodified \
                     (best-effort), file relocated to {new_path}"
                );
                norm_contents
            }
        }
    };

    (new_path, new_contents)
}

/// Degenerate-case fallback for [`reroot_cargo_override`]: rewrite each
/// `"<prefix>/<agent_id>/<rest>"` token to `"<local_root>/<agent_id>/<rest>"`
/// by re-anchoring at the `/<agent_id>/` segment. Operates on
/// already-forward-slash-normalized `contents`.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn reanchor_by_agent_id(contents: &str, agent_id: &str, local_root: &str) -> String {
    let anchor = format!("/{agent_id}/");
    let mut out = String::with_capacity(contents.len());
    for line in contents.lines() {
        if let Some(idx) = line.find(&anchor) {
            // Keep everything from the anchor onward; the path token starts
            // after the opening quote. Find the quote that opens this path.
            let before = &line[..idx];
            let quote_pos = before.rfind('"').map(|q| q + 1).unwrap_or(0);
            out.push_str(&line[..quote_pos]);
            out.push_str(local_root);
            out.push_str(&line[idx..]); // begins with `/<agent_id>/...`
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    // Preserve the trailing-newline shape of the original (lines() drops it).
    if !contents.ends_with('\n') {
        out.pop();
    }
    out
}

/// Build the JSON body for coord's `POST /agents/allocate`.
///
/// Phase 1B: declared_overlap_paths is optional; when present, coord
/// skips its LLM-based derivation step and uses our paths directly.
/// When absent, coord derives from `intent` (or falls back to empty).
///
/// Body key is `device_id` to match coord's `AllocateRequest.device_id`
/// (`qontinui-coord/src/agent_worktrees.rs:77`) after the
/// `coord.machines → coord.devices` rename. The runner-side variable
/// stays `machine_id` for symmetry with claims acquire/heartbeat/release,
/// which coord's `claims.rs` still expects as `machine_id`.
/// Serialize each RepoRequest directly so its `skip_serializing_if` on
/// `parent_sha` drops the key entirely when `None` — coord then
/// deserializes `parent_sha: None` and runs `decide_parent_sha`. A
/// hand-built `json!({ "parent_sha": r.parent_sha })` would instead emit
/// an explicit `null`, which is still `None` to coord but loses the
/// skip-on-none contract the serialization test pins.
///
/// `agent_session_id` is ALWAYS emitted — as a JSON string when present,
/// as `null` when absent — matching the [`claim_request_body`] convention.
/// Coord's `AllocateRequest` deserializes it as `#[serde(default)]
/// Option<Uuid>` (null and absent both map to `None`) and persists it on
/// the worktree rows, keying the per-session footprint-confidence
/// downgrade (plan 2026-06-06-twin-worktree-phase7-informed-isolation).
///
/// `tenant` is the OWNING session's scope, and on THIS route the body is the
/// tenancy, not the bearer (Phase 5, plan
/// `2026-08-29-runner-work-scoped-writes-default-tenant-credential` §D1/§Phase 5).
/// Coord's `post_allocate` resolves ownership as: explicit
/// `AllocateRequest.tenant_id` → the device's sole binding → the legacy
/// `coord.devices.tenant_id` pointer, and its auth extractor is observe-only
/// (`DataPlaneAuthObservation`, `Rejection = Infallible`). So changing only the
/// credential here would move a divergence metric and leave the row exactly
/// where it was. The bearer is set to match anyway, so that metric stays quiet
/// and coord's eventual flip of the route to `require` does not break
/// allocation.
///
/// The key is OMITTED when the tenant is unknown, so coord's sole-binding arm
/// keeps running unchanged — declaring a guessed tenant on a body-derived route
/// would BE the misattribution, not a metric about one.
///
/// `work_unit_id` (`agent_worktrees.rs:137`) stays absent: the runner has no
/// work unit in scope on this path, so there is no second derivation to agree
/// with. When one is threaded here, its tenant and this one must be asserted
/// equal rather than resolved twice.
///
/// `accepts_shared_branch` is ALWAYS `true`, and that is only correct because
/// this builder's sole production caller is
/// [`allocate_and_materialize_with_claim`] — the lease-holding materializer.
/// Coord (`AllocateRequest.accepts_shared_branch`, qontinui-coord #2059) answers
/// `isolation: shared_branch` only to a caller that declares it can honor the
/// placement. This path can: on `shared_branch` it takes an exclusive
/// `canonical_checkout` lease per repo before any branch switch, bails
/// (releasing every claim) when a peer holds one, and `checkout_shared_branch`
/// re-checks the canonical tree live and refuses a dirty one. A future caller
/// that does NOT take that lease must not reuse this body as-is — give it a
/// parameter and send `false` there. An older coord ignores the unknown key.
///
/// `materializes_sibling_store` is ALWAYS `true` for the same reason: the same
/// sole caller materialises `.siblings/<repo>@<sha>/` for every declared
/// sibling (see [`sibling_store`]) and writes coord's `cargo_config` `paths`
/// override only once every entry it names exists. Coord emits that override
/// ONLY to a caller declaring this (plan
/// `2026-09-28-shared-cargo-target-holds-one-build-copy-per-sibling-checkout-path`
/// Phase 2), because an override naming a store nobody filled fails every build
/// in the allocation. An older coord ignores the unknown key.
///
/// `accepts_stacked_parent` is ALWAYS `true` for the same reason: the same
/// sole caller runs [`ensure_stacked_parent`] on every row before cutting it,
/// fetching `refs/pull/<n>/head` when coord stacked the row on a peer PR and
/// failing the allocation typed when that leaves the commit absent. Coord
/// stacks a worktree on an overlapping peer's PR head ONLY for a caller that
/// declares this (plan `2026-10-01-hub-conflicts-are-prevented-at-intent-time`
/// Phase 1). An older coord ignores the unknown key.
///
/// `edit_siblings` is ALWAYS emitted, empty or not: the repos this session will
/// EDIT, which coord must never redirect at the sibling store (plan
/// `2026-10-10-a-session-cannot-declare-the-sibling-it-will-edit-so-the-store-override-hides-its-edits`
/// Phase 2). Callers also list each one in `repos` (vet V1). The field exists on
/// every coord since qontinui-coord `540f4a07`, and `AllocateRequest` has no
/// `deny_unknown_fields`, so it is harmless against any coord.
fn allocate_request_body(
    machine_id: &uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    repos: &[RepoRequest],
    intent: Option<&str>,
    declared_overlap_paths: Option<&[String]>,
    tenant: crate::auth::TenantScope,
    edit_siblings: &[String],
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "device_id": machine_id.to_string(),
        "repos": repos,
        "intent": intent,
        "declared_overlap_paths": declared_overlap_paths,
        "agent_session_id": agent_session_id,
        "accepts_shared_branch": true,
        "accepts_stacked_parent": true,
        "materializes_sibling_store": true,
        "edit_siblings": edit_siblings,
    });
    if let Some(t) = tenant.declared_tenant() {
        body["tenant_id"] = serde_json::json!(t);
    }
    body
}

/// Declare the gate continuation an allocate is made for: `continuation_gate_id`
/// on the body when there is one, the key ABSENT otherwise. coord's intake hold
/// passes a held repo's allocate that names a continuation its own gate row
/// shows dispatched to the requesting device (plan
/// `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns` D3,
/// Phase 1); an older coord ignores the unknown key (`AllocateRequest` has no
/// `deny_unknown_fields`).
fn with_continuation_gate_id(
    mut body: serde_json::Value,
    continuation_gate_id: Option<uuid::Uuid>,
) -> serde_json::Value {
    if let Some(gate_id) = continuation_gate_id {
        body["continuation_gate_id"] = serde_json::json!(gate_id);
    }
    body
}

/// The tenant an allocate is made under: the owning session's registry tenant,
/// else the tenant the spawn chose.
///
/// The interactive spawn surfaces allocate BEFORE their session is registered
/// (`commands::terminal::terminal_create` and its lockstep siblings), so
/// `session_tenant_scope` answers `Unresolved` for them — which declares no
/// `tenant_id` and, on a multi-bound device, presents no bearer — even though
/// the operator's chosen tenant was parsed a few lines earlier. Plan
/// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P5b.
///
/// The registry wins whenever it answers: a registered session's stamped tenant
/// is the authority, and a spawn tenant that disagreed with it would be a
/// runner-side drift this must not paper over.
///
/// The spawn tenant is DECLARED in the allocate body (`tenant_id`), so it goes
/// through the gated [`crate::auth::TenantScope::for_bound_session`]: `Owned`
/// only when this device can present that tenant's credential, else
/// `Unbacked` — which declares nothing and presents nothing, rather than a
/// body naming a tenant the bearer lookup will not back.
fn allocate_tenant_scope(
    registry: crate::auth::TenantScope,
    spawn_tenant: Option<uuid::Uuid>,
) -> crate::auth::TenantScope {
    allocate_tenant_scope_with(
        registry,
        spawn_tenant,
        &crate::auth::device_holds_usable_binding,
    )
}

/// [`allocate_tenant_scope`] with the binding predicate injected, so a test
/// can pin it without a credential store on disk.
fn allocate_tenant_scope_with(
    registry: crate::auth::TenantScope,
    spawn_tenant: Option<uuid::Uuid>,
    device_is_bound_to: &dyn Fn(&uuid::Uuid) -> bool,
) -> crate::auth::TenantScope {
    match (registry, spawn_tenant) {
        (crate::auth::TenantScope::Unresolved, Some(t)) => {
            crate::auth::TenantScope::for_bound_session(Some(t), device_is_bound_to)
        }
        (scope, _) => scope,
    }
}

/// How long `POST /agents/allocate` may take, from connect to the end of the
/// response body, before the allocate fails. This route runs git on coord's
/// side, and an allocate that fails here sends an interactive session to its
/// fallback cwd with no isolation (an isolated gate continuation is refused
/// instead, `worktree_allocate_unavailable`), so a bound a busy coord can
/// exceed would trade a hang for unisolated or refused work. A budgeted
/// caller's attempts use it too, capped by the remaining budget. 80 s leaves room for that work. It also ends under the 90 s
/// TTL of a `file_glob` claim taken before this POST, though the materialisation
/// that follows can still outlast that TTL. Short under test, where the bound's
/// effect is what is pinned.
#[cfg(not(test))]
const ALLOCATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(80);
#[cfg(test)]
const ALLOCATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

/// Call coord's `/agents/allocate` and then `git worktree add` for each
/// returned row.
///
/// `coord_http_base` is the HTTP base URL of qontinui-coord (e.g. the
/// dev-localhost base, `profiles::DEV_LOCALHOST_COORD_BASE`). The runner's
/// profile stores `coord_url` as a `ws://` URL — callers should convert via
/// [`coord_ws_to_http`] before calling here.
///
/// `repo_canonical_paths` maps `repo` slug to the canonical checkout
/// path on the runner's host. The runner's host typically holds one
/// canonical checkout per repo at `D:/qontinui-root/<repo>/`; this map
/// is the dependency injection point so tests can substitute scratch
/// repos.
///
/// `agent_session_id` is the per-session claim-owner discriminator
/// threaded onto acquire/heartbeat/release (see [`claim_request_body`]).
/// `plan_id` / `phase`, when both present, select `ClaimKind::Phase` with
/// `resource_key = "plan:<plan>:phase:<phase>"`; when only
/// `declared_overlap_paths` is present the claim kind is `FileGlob`.
///
/// `spawn_tenant` is the tenant the spawning caller chose, used only when
/// `agent_session_id` resolves no registry tenant — see
/// [`allocate_tenant_scope`].
///
/// Claim acquisition. Two kinds of claim, taken at two different moments:
///   1. The optional `phase`/`file_glob` claim, when a plan_id + phase or
///      non-empty `declared_overlap_paths` was supplied — BEFORE
///      `/agents/allocate`, so a real scope conflict fails fast without minting
///      an allocation. A `Held` returns `Err(AllocateError::ClaimConflict)`.
///   2. One `kind=worktree` claim per materialized row, keyed on the directory
///      the session is actually given (normalized to the guard's `by-resource`
///      form): the agent worktree path in the `worktree` arm, the canonical
///      checkout in the `shared_branch` arm. Taken AFTER coord answers, because
///      only then is that directory known, and BEFORE anything touches disk.
///      It is per-directory, not per-repo, so N concurrent sessions of one repo
///      each get their own worktree instead of the second one being refused
///      (plan
///      `2026-09-17-the-worktree-claim-is-keyed-on-the-shared-checkout-so-a-second-concurrent-session-of-a-repo-gets-no-worktree`).
///
/// Every failure arm after the first claim releases every claim acquired so
/// far. Because the directory claims follow the allocate, a `Held` or a
/// transport failure on one of them leaves coord's allocation row (and, for
/// `shared_branch`, its primary-park stamp) to coord's sweeper; with a fresh
/// agent id in every worktree target a `Held` there is practically
/// unreachable. On success the caller spawns one heartbeat task per claim and
/// releases every claim on agent completion (see [`spawn_heartbeat_task`] and
/// [`release_claim_best_effort`]); [`AllocateResult::active_claims`] carries
/// them all for that purpose.
///
/// `shared_branch` decides whether coord's `shared_branch` directive is
/// honored or refused before any lease or branch switch — see
/// [`SharedBranchPolicy`].
///
/// `edit_siblings` names the repos this session will EDIT (each also in
/// `repos`, vet V1). It is sent to coord, and enforced locally as well (plan D4,
/// so it holds against a coord that ignores the field): their entries are
/// dropped from coord's `cargo_config` before it is gated and written, their
/// store entries are not filled, and `<agent_root>/.cargo/edit-siblings`
/// records them — see [`edit_sibling`]. Under `isolation = shared_branch` an
/// edit sibling is a requested repo, so its canonical checkout gets the lease
/// and the branch switch like any requested repo (a declared sibling would not).
///
/// On success returns `AllocateResult`. When a non-zero `deadline` runs out on
/// transient allocate failures, returns `Err(AllocateError::Unavailable)`.
/// Whenever the allocate fails after an attempt carrying the run's
/// `client_allocation_id` went unanswered, it hands back by that id anything
/// such an attempt committed. On any other non-claim error,
/// returns `Err(AllocateError::Other(String))`. Partial failure is
/// handled at the boundary: if anything fails after coord has minted rows (a
/// claim, a refused placement, a `git worktree add`), the materialization
/// stops and every row coord returned is handed back through
/// `POST /coord/worktree-done/:device_id` with `abandoned: true` in a detached
/// retire ([`retire_abandoned`]); a row coord refuses to retire ages out
/// through reclaim as before.
///
/// `deadline` is the acquire's ONE transport-retry deadline
/// ([`acquire_retry`]), shared by the allocate and every claim.
/// [`acquire_retry::RetryDeadline::none`] makes one attempt of each.
pub async fn allocate_and_materialize_with_claim(
    coord_http_base: &str,
    machine_id: &uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    repos: &[RepoRequest],
    intent: Option<&str>,
    declared_overlap_paths: Option<&[String]>,
    repo_canonical_paths: &std::collections::HashMap<String, PathBuf>,
    plan_id: Option<&str>,
    phase: Option<&str>,
    spawn_tenant: Option<uuid::Uuid>,
    shared_branch: SharedBranchPolicy,
    edit_siblings: &[String],
    continuation_gate_id: Option<uuid::Uuid>,
    deadline: acquire_retry::RetryDeadline,
) -> Result<MaterializeOutcome, AllocateError> {
    if !worktree_mode_enabled() {
        return Err(AllocateError::Other(format!(
            "{} is not enabled; spawn path is disabled",
            FLAG_ENV
        )));
    }
    if repos.is_empty() {
        return Err(AllocateError::Other("repos must not be empty".to_string()));
    }

    // Pre-flight: every requested repo must have a canonical path the
    // runner can `git worktree add` from. Surface this BEFORE acquiring any
    // claim or minting an allocation.
    for r in repos {
        if !repo_canonical_paths.contains_key(&r.repo) {
            return Err(AllocateError::Other(format!(
                "no canonical checkout known for repo '{}' — pass it in \
                 repo_canonical_paths",
                r.repo
            )));
        }
    }

    // The per-directory `kind=worktree` claims are taken once coord has
    // answered (see the fn doc); only the optional phase/file_glob claim is
    // taken here, fail-fast, before an allocation is minted.
    let mut active_claims: Vec<ActiveClaim> = Vec::with_capacity(repos.len() + 1);

    let claim_ctx =
        ClaimSpawnContext::from_intent_and_paths(intent, plan_id, phase, declared_overlap_paths);
    if let Some(ref ctx) = claim_ctx {
        match acquire_one_claim(coord_http_base, machine_id, agent_session_id, ctx, deadline).await
        {
            Ok(claim) => active_claims.push(claim),
            Err(e) => {
                release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
                return Err(e);
            }
        }
    }

    let scope = allocate_tenant_scope(
        crate::session::session_tenant_scope(agent_session_id),
        spawn_tenant,
    );
    let body = with_continuation_gate_id(
        allocate_request_body(
            machine_id,
            agent_session_id,
            repos,
            intent,
            declared_overlap_paths,
            scope,
            edit_siblings,
        ),
        continuation_gate_id,
    );

    let url = format!("{}/agents/allocate", coord_http_base.trim_end_matches('/'));
    // One id for this allocation run, sent unchanged on every retry, so a
    // timed-out attempt coord DID commit can be found and handed back (plan
    // 2026-11-26-allocate-under-a-continuation-burst-sends-isolated-continuations-to-the-shared-workspace-root
    // D4). coord requires a UUIDv7.
    let client_allocation_id = uuid::Uuid::now_v7();
    // Claims already held are released only once the allocate is FINAL: a
    // retried attempt keeps them (plan 2026-10-31 Phase 1).
    let (posted, hand_back) =
        post_allocate(&url, &body, scope, deadline, client_allocation_id).await;
    let coord_resp = match posted {
        Ok(r) => r,
        Err(e) => {
            release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
            if hand_back {
                // An attempt that carried the id went unanswered (a timeout, a
                // transport error, a 5xx), or answered 2xx with a body that
                // did not decode, so it may have committed rows no response
                // named: hand back whatever this run's id holds.
                // Gated on the id having been SENT, not on the error's type, so
                // an interactive single-attempt timeout hands back too and a
                // run that dropped the id hands back nothing.
                retire_abandoned::spawn_retire_client_allocation(
                    coord_http_base,
                    *machine_id,
                    client_allocation_id,
                    &e,
                );
            }
            return Err(e);
        }
    };

    // Phase 3 — honor coord's `isolation` directive. Absent (older
    // coord) → the junctioned-worktree default (today's behavior).
    let isolation = coord_resp.isolation.clone().unwrap_or_default();
    info!(
        "coord allocated agent_id={} repos={} isolation={:?}",
        coord_resp.agent_id,
        coord_resp.worktrees.len(),
        isolation
    );
    // D3/D6 — the first read of every row: say so when coord did not vouch
    // for the parent sha, before any parent-commit fetch or `worktree add` acts
    // on it. The sha itself is used exactly as served.
    for w in &coord_resp.worktrees {
        w.parent_sha_provenance
            .warn_if_not_fresh(&w.repo, &w.parent_sha);
    }
    // Forced onto bounded single lines once; logged here and carried on both
    // the shared-branch and worktree results below.
    let sibling_notes: Vec<String> = coord_resp
        .sibling_notes
        .iter()
        .map(|n| sibling_note_log_line(n))
        .collect();
    for note in &sibling_notes {
        warn!(
            "allocate: coord sibling note agent_id={}: {}",
            coord_resp.agent_id, note
        );
    }

    // `wait` — coord declined to materialize. Surface a typed Wait
    // outcome WITHOUT touching the disk; the caller logs / retries. We do
    // NOT spin here.
    if let Isolation::Wait {
        reason,
        blocking,
        retry_when,
    } = isolation
    {
        info!(
            "allocate: coord returned wait agent_id={} reason={:?} blocking={:?} retry_when={:?}",
            coord_resp.agent_id, reason, blocking, retry_when
        );
        // Pre-acquired claims must not linger while we wait — release every
        // one so no held resource (worktree checkout or phase/file_glob) is
        // pinned by an agent that never materialized.
        release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
        return Ok(MaterializeOutcome::Wait(WaitOutcome {
            agent_id: coord_resp.agent_id,
            reason,
            blocking,
            retry_when,
        }));
    }

    // Plan 2026-10-31 Phase 3 — from here coord holds rows for this
    // allocation, so every unwind below would strand them `allocated` with no
    // directory. Capture coord's rows exactly as returned (`planned` is not
    // "each row coord returned": `plan_worktree_rows` consumes the list and can
    // skip a sibling), and on ANY error hand them back in a detached retire
    // that never delays the caller or changes its error.
    let retire_rows = retire_abandoned::rows_to_retire(&coord_resp.worktrees);
    let agent_id = coord_resp.agent_id.clone();
    let outcome = materialize_allocation(
        coord_http_base,
        machine_id,
        agent_session_id,
        repos,
        intent,
        repo_canonical_paths,
        shared_branch,
        edit_siblings,
        deadline,
        coord_resp,
        isolation,
        sibling_notes,
        active_claims,
    )
    .await;
    if let Err(e) = &outcome {
        retire_abandoned::spawn_retire_abandoned(
            coord_http_base,
            *machine_id,
            &agent_id,
            retire_rows,
            e,
        );
    }
    outcome
}

/// Everything [`allocate_and_materialize_with_claim`] does after coord has
/// answered a non-`wait` allocation: place the session (shared branch or
/// worktree), take its directory claims and materialize. Split out so that
/// every one of its unwinds reaches the single retire in the caller.
#[allow(clippy::too_many_arguments)]
async fn materialize_allocation(
    coord_http_base: &str,
    machine_id: &uuid::Uuid,
    agent_session_id: Option<uuid::Uuid>,
    repos: &[RepoRequest],
    intent: Option<&str>,
    repo_canonical_paths: &std::collections::HashMap<String, PathBuf>,
    shared_branch: SharedBranchPolicy,
    edit_siblings: &[String],
    deadline: acquire_retry::RetryDeadline,
    coord_resp: CoordAllocateResponse,
    isolation: Isolation,
    sibling_notes: Vec<String>,
    mut active_claims: Vec<ActiveClaim>,
) -> Result<MaterializeOutcome, AllocateError> {
    // `shared_branch` — do NOT create a worktree. Create / check out the
    // feature branch in the canonical checkout and return the canonical
    // path as the materialized cwd. A real branch, never a silent
    // worktree fallthrough.
    if matches!(isolation, Isolation::SharedBranch) {
        // A repo outside the workspace root is never switched in place: its
        // checkout is the operator's own tree, on no managed repo's
        // `.git/info/exclude` roster, so the session's `.mcp.json` nonce and
        // provisioned `.claude/` would land untracked in it. Refused BEFORE any
        // lease or branch switch, so nothing needs putting back. Plan
        // `2026-09-12-continuation-for-a-repo-outside-the-workspace-root-spawns-into-an-empty-directory`.
        if let Some(refusal) = shared_branch_foreign_refusal(repos) {
            release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
            return Err(AllocateError::Other(refusal));
        }
        // A caller that does not accept the shared checkout at all (an
        // orchestration worker) is refused at the same point, for the same
        // reason: nothing has been leased or switched yet.
        if shared_branch == SharedBranchPolicy::Refuse {
            release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
            return Err(AllocateError::Other(shared_branch_policy_refusal(repos)));
        }
        // Ξ_Worktree Phase 7.5b — BEFORE switching any canonical checkout's
        // branch, acquire an exclusive `canonical_checkout` lease per repo so
        // coord's already-deployed Rule-2 P3 probe (`load_canonical_lease_claim`,
        // resource_key `repo:<repo>`, kind `canonical_checkout`, TTL 300s) sees a
        // live holder on the next isolation decision and serializes any peer's
        // shared-branch grant for the same canonical tree. The lease is pushed
        // into `active_claims` so it RELEASES on the existing session-end drain
        // (the caller spawns one heartbeat per entry and releases every entry on
        // agent completion) — no separate release path. A `Held` by another owner
        // means a peer already owns this canonical tree → unwind every claim
        // acquired so far and bail with an AllocateError; we never proceed to
        // switch the branch.
        //
        // Declared build-dependency siblings are NOT placed. In the shared-branch
        // layout each sibling's own canonical checkout already sits beside the
        // requested one, which is what the relative path deps need, and switching
        // an operator's sibling checkout onto this agent's branch is neither
        // needed nor safe. Only requested rows get a lease and a branch.
        let rows = shared_branch_rows(&coord_resp.worktrees);
        // Resolve every canonical path BEFORE the first lease or branch switch,
        // so a missing one can never leave a half-switched set behind.
        let mut targets: Vec<(&CoordAllocatedWorktree, &PathBuf)> = Vec::with_capacity(rows.len());
        for w in rows {
            match repo_canonical_paths.get(&w.repo) {
                Some(canonical) => targets.push((w, canonical)),
                None => {
                    release_all_claims_best_effort(coord_http_base, machine_id, &active_claims)
                        .await;
                    return Err(AllocateError::Other(format!(
                        "missing canonical path for repo '{}'",
                        w.repo
                    )));
                }
            }
        }
        // The session's cwd in this arm IS the canonical checkout, so that is
        // the directory its `kind=worktree` claim names — taken before the lease
        // and the branch switch, and unwound with everything else on a `Held`.
        for (_, canonical) in &targets {
            let ctx = ClaimSpawnContext::worktree_for_path(canonical, intent);
            match acquire_one_claim(
                coord_http_base,
                machine_id,
                agent_session_id,
                &ctx,
                deadline,
            )
            .await
            {
                Ok(claim) => active_claims.push(claim),
                Err(e) => {
                    release_all_claims_best_effort(coord_http_base, machine_id, &active_claims)
                        .await;
                    return Err(e);
                }
            }
        }
        let mut lease_outcomes: Vec<Result<ActiveClaim, AllocateError>> =
            Vec::with_capacity(targets.len());
        for (w, _) in &targets {
            let ctx = ClaimSpawnContext::canonical_checkout_for_repo(&w.repo, intent);
            let outcome = acquire_one_claim(
                coord_http_base,
                machine_id,
                agent_session_id,
                &ctx,
                deadline,
            )
            .await;
            // Stop at the first failure — never acquire a lease for a later repo
            // once an earlier one is Held (it would leak past the unwind, which
            // only releases up to the failing repo).
            let failed = outcome.is_err();
            lease_outcomes.push(outcome);
            if failed {
                break;
            }
        }
        match plan_canonical_leases(lease_outcomes) {
            CanonicalLeasePlan::Proceed { mut acquired } => {
                // Append the leases to the session's release-tracked collection
                // so they release on the existing session-end drain.
                active_claims.append(&mut acquired);
            }
            CanonicalLeasePlan::Bail { to_release, error } => {
                // Unwind the canonical leases acquired before the held repo,
                // plus every worktree/phase claim already in `active_claims`,
                // then bail.
                active_claims.extend(to_release);
                release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
                return Err(error);
            }
        }
        // All or nothing: a failed switch (a dirty tree, say) puts back every
        // checkout already switched, and every claim, including the leases
        // just taken, is released rather than left to expire.
        // Git on each checkout, so off the async workers like the worktree arm.
        let owned_targets: Vec<(CoordAllocatedWorktree, PathBuf)> = targets
            .iter()
            .map(|(row, checkout)| ((*row).clone(), (*checkout).clone()))
            .collect();
        let switched = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
            let targets: Vec<(&CoordAllocatedWorktree, &PathBuf)> = owned_targets
                .iter()
                .map(|(row, checkout)| (row, checkout))
                .collect();
            checkout_shared_branches(&targets)
        })
        .await
        .unwrap_or_else(|e| {
            Err(AllocateError::Other(format!(
                "shared-branch checkout did not complete (which checkouts it switched is \
                 unknown): {e}"
            )))
        });
        let branches = match switched {
            Ok(b) => b,
            Err(e) => {
                release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
                return Err(e);
            }
        };
        return Ok(MaterializeOutcome::SharedBranch(SharedBranchResult {
            agent_id: coord_resp.agent_id,
            branches,
            token: coord_resp.token,
            token_jti: coord_resp.token_jti.unwrap_or(uuid::Uuid::nil()),
            token_exp: coord_resp.token_exp.unwrap_or(0),
            active_claims,
            sibling_notes,
        }));
    }

    // `worktree` — junctioned or dedicated target. The only distinction
    // the runner draws today is the build-`target` junction step (which
    // is performed out-of-band today, not in this fn): `Dedicated`
    // suppresses it so the worktree gets a real, isolated target dir.
    let target_mode = match isolation {
        Isolation::Worktree { target } => target,
        // Wait/SharedBranch already returned above.
        _ => TargetMode::Junctioned,
    };

    // Resolve every row's checkout and target BEFORE any claim or disk write.
    let planned = match plan_worktree_rows(
        coord_resp.worktrees,
        repo_canonical_paths,
        &coord_resp.agent_id,
        declared_sibling_checkout,
    ) {
        Ok(p) => p,
        Err(e) => {
            release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
            return Err(e);
        }
    };

    // One `kind=worktree` claim per row, keyed on the worktree THIS session is
    // given — never on the shared checkout it is cut from, which every
    // concurrent session of the repo would otherwise contend for.
    for ctx in worktree_claim_contexts(&planned, intent) {
        match acquire_one_claim(
            coord_http_base,
            machine_id,
            agent_session_id,
            &ctx,
            deadline,
        )
        .await
        {
            Ok(claim) => active_claims.push(claim),
            Err(e) => {
                release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
                return Err(e);
            }
        }
    }

    // The declared build siblings this allocation materialised, captured before
    // `planned` is consumed: the sibling store below is cut from the same
    // checkout at the same coord-pinned sha. An edit sibling's entry is never
    // filled: the override written below names none for it, so nothing would
    // read it.
    let sibling_sources = drop_edit_sibling_sources(sibling_store_sources(&planned), edit_siblings);

    let mut materialized: Vec<MaterializedWorktree> = Vec::with_capacity(planned.len());
    for row in planned {
        // Concurrent sessions of one repo now materialize side by side, so the
        // parent-commit fetch and `git worktree add` against one shared checkout are
        // serialized in-process rather than racing on its ref and worktree locks.
        // In-process only: a second runner instance on the box can still race
        // this checkout, and git's own ref/worktree locks then fail it loudly.
        // The git work runs on the blocking pool with the checkout's lock moved
        // into it, so neither the work nor its waiters hold an async worker
        // (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap,
        // D2; see `materialize_serial`).
        let outcome = materialize_serial::materialize_row(row, target_mode).await;
        match outcome {
            Ok(m) => materialized.push(m),
            Err(e) => {
                release_all_claims_best_effort(coord_http_base, machine_id, &active_claims).await;
                return Err(e);
            }
        }
    }

    // Coordination Phase 5 / Row 5 — write coord's per-agent Cargo
    // path-dep override. It lands at
    // <local_agent_root>/.cargo/config.toml, i.e. the PARENT of the
    // per-repo worktree dirs — outside every git repo, so it never
    // merges and pre-commit cargo hooks never see it
    // (feedback_worktree_path_dep_hooks).
    //
    // Post-relocation the override is RE-ROOTED onto the runner's external
    // worktree root: coord computes `cc.path` AND the `paths = [ … ]` body
    // for ITS OWN host's agent-root, so after relocating the worktrees both
    // go stale (the file lands where Cargo's upward search misses it, and the
    // `paths` entries point at non-existent dirs). We preserve coord's
    // eligibility decision and only relocate the prefix. Best-effort: a write
    // failure logs + continues (the agent then builds against the canonical
    // sibling — degraded, not broken).
    //
    // The local agent-root: `agent_worktree_root(<primary canonical>)/<agent_id>`.
    // The primary repo is the first materialized worktree (the consumer
    // whose PTY opens), matching coord's `render(primary_repo)`.
    let local_agent_root = materialized
        .first()
        .and_then(|primary| repo_canonical_paths.get(&primary.repo))
        .map(|canonical| {
            canonical_paths::agent_worktree_root(canonical).join(&coord_resp.agent_id)
        });

    if let Some(cc) = &coord_resp.cargo_config {
        let (write_path, write_contents) = match &local_agent_root {
            Some(root) => reroot_cargo_override(&cc.path, &cc.contents, root, &coord_resp.agent_id),
            None => {
                warn!(
                    "phase5 cargo override: no primary canonical for re-root; \
                     writing coord-emitted path verbatim (may miss on Cargo's \
                     upward search): {}",
                    cc.path
                );
                (cc.path.clone(), cc.contents.clone())
            }
        };

        // Plan 2026-10-10 Phase 2 (D4): take every declared edit sibling off the
        // RE-ROOTED body before it is gated, so the guarantee holds against a
        // coord that ignores `edit_siblings`. Textual, header-preserving, and
        // re-parsed; `None` = write no config at all.
        let write_contents =
            edit_sibling::filter_spawn_cargo_config(&write_contents, edit_siblings);

        // Plan 2026-09-28 Phase 2: coord's body is a relative `paths` override
        // into the SHA-keyed sibling store. Fill the store first, then write the
        // config only when every entry it names exists — an override naming a
        // missing directory fails every build in the allocation, while an
        // unwritten one only costs the old per-allocation rebuild.
        // Off the async worker: `git archive` + unpack of a sibling is blocking
        // I/O measured in seconds.
        if let (Some(worktree_root), Some(_)) = (
            local_agent_root
                .as_ref()
                .and_then(|root| root.parent())
                .map(Path::to_path_buf),
            write_contents.as_ref(),
        ) {
            let sources = sibling_sources;
            if let Err(e) =
                tokio::task::spawn_blocking(move || fill_sibling_store(&worktree_root, &sources))
                    .await
            {
                warn!("sibling store: fill task failed: {e}");
            }
        }
        if let Some(write_contents) = write_contents
            .as_deref()
            .filter(|contents| cargo_override_is_backed(&write_path, contents))
        {
            if let Some(parent) = std::path::Path::new(&write_path).parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    warn!(
                        "phase5 cargo override: mkdir {} failed: {e}",
                        parent.display()
                    );
                }
            }
            match std::fs::write(&write_path, write_contents) {
                Ok(()) => info!(
                    "phase5 cargo override written (re-rooted): {} ({} bytes)",
                    write_path,
                    write_contents.len()
                ),
                Err(e) => warn!("phase5 cargo override: write {write_path} failed: {e}"),
            }
            // A store reaper may have taken an entry between the gate and the
            // write. A config naming a vanished entry fails every build, so
            // take it back rather than leave it.
            withdraw_override_if_unbacked(&write_path, write_contents);
        }
    }

    // Plan 2026-10-10 Phase 2: record every declared edit sibling in
    // `<agent_root>/.cargo/edit-siblings` — whether or not coord emitted a
    // `cargo_config` — so a census can tell this deliberate opt-out from a
    // hand-disabled config. Best-effort: the allocation is already made.
    record_spawn_edit_siblings(
        local_agent_root.as_deref(),
        edit_siblings,
        &coord_resp.agent_id,
    );

    // Install the git credential helper in each materialized worktree so
    // that direct `git push` from within the worktree routes through coord,
    // and set http.lowSpeedLimit/Time so interactive pushes can't hang
    // forever on a stalled server (2026-07-12 incident hardening).
    // Best-effort: failure to install degrades to direct GitHub push (the
    // agent pusher daemon still pushes through coord regardless).
    for w in &materialized {
        let sid = coord_resp.agent_id.clone();
        let wt_path = w.worktree_path.clone();
        // Tracked, not fire-and-forget: a removal or a context `Drop` for this
        // agent waits for (or reaps) the install before tearing the
        // credential down, so a fast refusal cannot clean up ahead of the
        // install and leave its token file and refresh loop behind.
        let install = tokio::spawn({
            let sid = sid.clone();
            async move {
                crate::credential_helper::setup_credential_helper_for_worktree(&wt_path, &sid)
                    .await;
            }
        });
        crate::credential_helper::track_install(&sid, install);
    }

    Ok(MaterializeOutcome::Worktrees(AllocateResult {
        agent_id: coord_resp.agent_id,
        worktrees: materialized,
        token: coord_resp.token,
        token_jti: coord_resp.token_jti.unwrap_or(uuid::Uuid::nil()),
        token_exp: coord_resp.token_exp.unwrap_or(0),
        active_claims,
        sibling_notes,
    }))
}

/// `POST /agents/allocate`, retried through transient coord failures while
/// `deadline` has room (plan 2026-10-31 Phase 1). Releases nothing: the
/// caller unwinds its claims only on the final answer.
///
/// Each attempt is bounded by `min(ALLOCATE_REQUEST_TIMEOUT, remaining
/// budget)`, never by the claims' 10 s `PER_ATTEMPT_TIMEOUT`: under a burst
/// coord's allocate legitimately waits up to its 20 s mirror-refresh cap, and a
/// slow but alive answer must count (plan
/// `2026-11-26-allocate-under-a-continuation-burst-sends-isolated-continuations-to-the-shared-workspace-root`
/// D3). With no budget the single attempt keeps the same 80 s bound.
///
/// Every attempt carries the same `client_allocation_id` (D4), coord's
/// idempotency key for one allocation run. A retry after an attempt that
/// committed but whose answer was lost is therefore answered 409
/// `client_allocation_id_duplicate` instead of minting a second allocation;
/// that answer carries no token, so it ends this acquire as
/// [`AllocateError::Unavailable`] and the caller hands the committed rows back
/// by the id. A coord that cannot store the id (503 `schema_migration_pending`
/// naming it) or refuses it as invalid (400 `client_allocation_id_invalid`, a
/// skewed clock) is re-sent at once WITHOUT the id, and the rest of this run
/// goes without it, rather than failing every allocate on it.
///
/// Exhausting a NON-ZERO budget on transient failures is
/// [`AllocateError::Unavailable`]; a zero budget's single failure stays
/// [`AllocateError::Other`].
///
/// The second value says whether the caller must hand the run back by its id
/// on failure: true when an attempt CARRYING the id may have committed rows no
/// usable answer named, and the id was never dropped (a coord that refused it
/// stores no row under it). Two outcomes say so: an unanswered attempt (a
/// transient outcome, which may have committed), and a 2xx whose body does not
/// decode, after which coord has almost certainly committed (coord finding
/// `c939c5a0-690b-49d4-8436-d813a53d018d`). The undecodable 2xx is handed back
/// rather than retried: a retry with the same id is answered
/// `client_allocation_id_duplicate`, which carries no token either.
async fn post_allocate(
    url: &str,
    body: &serde_json::Value,
    scope: crate::auth::TenantScope,
    deadline: acquire_retry::RetryDeadline,
    client_allocation_id: uuid::Uuid,
) -> (Result<CoordAllocateResponse, AllocateError>, bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut with_id = body.clone();
    with_id["client_allocation_id"] = serde_json::json!(client_allocation_id);
    let send_id = AtomicBool::new(true);
    let id_attempt_may_have_committed = AtomicBool::new(false);
    let budgeted = deadline.is_active();
    let result = acquire_retry::retry_transient_within(
        "agents/allocate",
        deadline,
        ALLOCATE_REQUEST_TIMEOUT,
        |timeout| {
            let (with_id, send_id, may_have_committed) =
                (&with_id, &send_id, &id_attempt_may_have_committed);
            async move {
                let sending_id = send_id.load(Ordering::Relaxed);
                let b = if sending_id { with_id } else { body };
                match post_allocate_once(url, b, scope, timeout).await {
                    AllocateAttempt::Answer(a) => {
                        if sending_id && matches!(*a, acquire_retry::Attempt::Transient(_)) {
                            may_have_committed.store(true, Ordering::Relaxed);
                        }
                        *a
                    }
                    AllocateAttempt::UndecodableSuccess(msg) => {
                        // Coord answered 2xx, so it has almost certainly
                        // committed rows under the id this attempt carried; no
                        // token came back to name them. Final, and handed back
                        // by the id.
                        if sending_id {
                            may_have_committed.store(true, Ordering::Relaxed);
                        }
                        acquire_retry::Attempt::Done(Err(AllocateError::Other(msg)))
                    }
                    AllocateAttempt::IdRefused(msg) => {
                        // Nothing was allocated. Re-send at once without the
                        // id, inside this same attempt, so a zero-budget caller
                        // is not failed by a coord that predates the column.
                        warn!(
                            %client_allocation_id,
                            "agents/allocate: coord refused client_allocation_id; \
                             re-sending this run without it: {msg}"
                        );
                        send_id.store(false, Ordering::Relaxed);
                        // Bounded by what is left of the budget, not by a fresh
                        // full bound (None with no budget: the 80 s default).
                        let resend = deadline.attempt_timeout_within(
                            ALLOCATE_REQUEST_TIMEOUT,
                            tokio::time::Instant::now(),
                        );
                        match post_allocate_once(url, body, scope, resend).await {
                            AllocateAttempt::Answer(a) => *a,
                            // Sent without the id: there is no id to hand
                            // the rows back by.
                            AllocateAttempt::UndecodableSuccess(m)
                            | AllocateAttempt::IdRefused(m)
                            | AllocateAttempt::IdDuplicate(m) => {
                                acquire_retry::Attempt::Done(Err(AllocateError::Other(m)))
                            }
                        }
                    }
                    AllocateAttempt::IdDuplicate(msg) => {
                        acquire_retry::Attempt::Done(Err(AllocateError::Unavailable(format!(
                            "{msg} (an earlier attempt of this run committed and its answer \
                             was lost)"
                        ))))
                    }
                }
            }
        },
        |msg| {
            if budgeted {
                AllocateError::Unavailable(msg)
            } else {
                AllocateError::Other(msg)
            }
        },
    )
    .await;
    let hand_back = result.is_err()
        && id_attempt_may_have_committed.load(Ordering::Relaxed)
        && send_id.load(Ordering::Relaxed);
    (result, hand_back)
}

/// One allocate attempt's result, with the two `client_allocation_id`
/// refusals and the undecodable 2xx [`post_allocate`] handles itself split
/// out.
enum AllocateAttempt {
    /// Boxed: the coord response is large, and the other arms carry only
    /// a message (clippy `large_enum_variant`).
    Answer(Box<acquire_retry::Attempt<CoordAllocateResponse, AllocateError>>),
    /// Coord cannot store the id (503 `schema_migration_pending`) or refused it
    /// (400 `client_allocation_id_invalid`); nothing was allocated.
    IdRefused(String),
    /// 409 `client_allocation_id_duplicate`: this device already holds rows
    /// made with this id; nothing new was allocated and no token came back.
    IdDuplicate(String),
    /// A 2xx whose body does not decode as [`CoordAllocateResponse`]: coord
    /// has almost certainly committed the allocation, but no token came back to
    /// name its rows.
    UndecodableSuccess(String),
}

/// Which `client_allocation_id` refusal, if any, a non-2xx allocate answer is.
/// Read from coord's typed `error` code (and, for the schema arm, the `column`
/// it names), never from free text.
fn client_allocation_id_refusal(
    status: reqwest::StatusCode,
    body: &str,
) -> Option<fn(String) -> AllocateAttempt> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = v.get("error").and_then(|e| e.as_str())?;
    match (status.as_u16(), code) {
        (409, "client_allocation_id_duplicate") => Some(AllocateAttempt::IdDuplicate),
        (400, "client_allocation_id_invalid") => Some(AllocateAttempt::IdRefused),
        (503, "schema_migration_pending")
            if v.get("column")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.ends_with("client_allocation_id")) =>
        {
            Some(AllocateAttempt::IdRefused)
        }
        _ => None,
    }
}

/// Apply `timeout` to a request when one is given; leave it unbounded when not.
fn with_optional_timeout(
    rb: reqwest::RequestBuilder,
    timeout: Option<Duration>,
) -> reqwest::RequestBuilder {
    match timeout {
        Some(t) => rb.timeout(t),
        None => rb,
    }
}

/// One allocate attempt. Transient: a transport error, a body that could not
/// be READ (distinct from one read in full that does not parse, which is
/// final), and a 5xx. Final: a `repo_not_registered` 409 and any other
/// non-2xx. The two `client_allocation_id` refusals and a 2xx whose body does
/// not decode come back split out ([`AllocateAttempt`]) for [`post_allocate`]
/// to handle.
///
/// Every attempt goes through the shared coord client and is bounded: with a
/// budget, by the attempt's timeout, because a hung send never returns and
/// would escape the deadline; with no budget (`timeout == None`), by
/// [`ALLOCATE_REQUEST_TIMEOUT`], because a coord that accepts the connection
/// and never answers must fail this allocate rather than hold it for good
/// (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap,
/// D2). A timeout is transient like any other transport failure, and its
/// message names the bound.
async fn post_allocate_once(
    url: &str,
    body: &serde_json::Value,
    scope: crate::auth::TenantScope,
    timeout: Option<Duration>,
) -> AllocateAttempt {
    use acquire_retry::Attempt;
    fn answer(a: Attempt<CoordAllocateResponse, AllocateError>) -> AllocateAttempt {
        AllocateAttempt::Answer(Box::new(a))
    }
    // The client is chosen first so the `.post(` stays inside the
    // `attach_device_auth_for(` statement (the coord-auth pin test reads it
    // there).
    let bound = timeout.unwrap_or(ALLOCATE_REQUEST_TIMEOUT);
    let client = crate::coord_http::coord_client()
        .cloned()
        .unwrap_or_else(reqwest::Client::new);
    let resp = match crate::auth::attach_device_auth_for(
        with_optional_timeout(client.post(url).json(body), Some(bound)),
        scope,
    )
    .send()
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let timed_out = if e.is_timeout() {
                format!("timed out after {}s: ", bound.as_secs())
            } else {
                String::new()
            };
            return answer(Attempt::Transient(format!(
                "POST {url}: {timed_out}{}",
                acquire_retry::describe_reqwest_error(&e)
            )));
        }
    };
    let status = resp.status();
    let bytes = match resp.bytes().await {
        Ok(b) => b.to_vec(),
        // A success or a 5xx whose body could not be read is a transport
        // failure. Any other status is already a final answer; its body is
        // only detail, as before.
        Err(e) if status.is_success() || acquire_retry::status_is_transient(status) => {
            return answer(Attempt::Transient(format!(
                "read /agents/allocate body ({}): {}",
                status.as_u16(),
                acquire_retry::describe_reqwest_error(&e)
            )))
        }
        Err(_) => Vec::new(),
    };
    if !status.is_success() {
        let body_text = String::from_utf8_lossy(&bytes).to_string();
        let msg = format!(
            "POST {url} returned {} — body: {}",
            status.as_u16(),
            body_text
        );
        // The id's own refusals first: a 503 `schema_migration_pending` naming
        // it must not be retried WITH the id, and a 409 duplicate is not a
        // `repo_not_registered`.
        if let Some(refusal) = client_allocation_id_refusal(status, &body_text) {
            return refusal(msg);
        }
        if acquire_retry::status_is_transient(status) {
            return answer(Attempt::Transient(msg));
        }
        // Coord's `decide_parent_sha` → RepoNotRegistered surfaces as a
        // 409 with body `{"error":"repo_not_registered","repo":<repo>}`.
        // Surface it typed so the caller can retry once pinning the local
        // `origin/<default>` base instead of failing the spawn.
        if status == reqwest::StatusCode::CONFLICT {
            if let Some(repo) = serde_json::from_str::<serde_json::Value>(&body_text)
                .ok()
                .filter(|v| v.get("error").and_then(|e| e.as_str()) == Some("repo_not_registered"))
                .and_then(|v| {
                    v.get("repo")
                        .and_then(|r| r.as_str())
                        .map(|s| s.to_string())
                })
            {
                return answer(Attempt::Done(Err(AllocateError::RepoNotRegistered(repo))));
            }
        }
        return answer(Attempt::Done(Err(AllocateError::Other(msg))));
    }
    match serde_json::from_slice::<CoordAllocateResponse>(&bytes) {
        Ok(r) => answer(Attempt::Done(Ok(r))),
        Err(e) => AllocateAttempt::UndecodableSuccess(format!(
            "decode coord response ({}): {e}",
            status.as_u16()
        )),
    }
}

/// One row of a `worktree` allocation, resolved before anything touches disk.
struct PlannedWorktreeRow {
    row: CoordAllocatedWorktree,
    canonical: PathBuf,
    target: PathBuf,
}

/// The checkout a `declared_sibling` row is cut from when the caller did not
/// request that repo: its canonical checkout, only if one is actually there.
///
/// Goes through [`canonical_paths::worktree_source_checkout`], the same door
/// the three other worktree-source sites use, so the ownership rule has ONE
/// spelling. A sibling whose owner is not `qontinui` is therefore resolved
/// strictly: `default_canonical_path`'s layout-rule fallback names
/// `<workspace-root>/<name>`, which on a box holding a same-named checkout of a
/// DIFFERENT owner's repo is that other repo, and `.git` being present says
/// only that the directory is *a* checkout, never that it is a checkout OF
/// `repo`. Cutting a build sibling from it would hand the session a worktree of
/// the wrong repository, silently — the failure
/// `2026-09-12-continuation-for-a-repo-outside-the-workspace-root-spawns-into-an-empty-directory`
/// Phase 1 closed on the requested side and left open here.
///
/// The `.git` filter still applies on top, because this resolver must answer
/// `Option`: the layout-rule arm can name a directory that is not there, and
/// unlike the other three sites a missing sibling must DEGRADE rather than
/// fail. [`plan_worktree_rows`] skips it with a warning; a missing build
/// dependency degrades the session, a wrong one corrupts it. (On the foreign
/// arm the filter is redundant — `resolve_checkout` already proved `.git` —
/// and it is written once rather than branched on.)
fn declared_sibling_checkout(repo: &str) -> Option<PathBuf> {
    match canonical_paths::worktree_source_checkout(repo) {
        Ok(path) if path.join(".git").exists() => Some(path),
        Ok(path) => {
            debug!(
                "allocate: declared build sibling '{repo}' resolves to {}, which is not a \
                 checkout — skipping it (next line)",
                path.display()
            );
            None
        }
        Err(e) => {
            // Paired with the "skipping declared build sibling" line
            // `plan_worktree_rows` logs next: that one says only that the
            // sibling was skipped, which reads as ABSENT. This is the line
            // that says it may well be present and simply could not be
            // proven to be this repo.
            warn!(
                "allocate: declared build sibling '{repo}' is not cut from any checkout \
                 this device can verify as '{repo}' — skipping it (next line); {e}"
            );
            None
        }
    }
}

/// Resolve every row of a `worktree` allocation to `(canonical, target)`.
///
/// A REQUESTED row with no canonical path is an error. A `declared_sibling`
/// row coord added for a repo the caller did not request is resolved through
/// `sibling_checkout`, and SKIPPED with a warning when this box holds no
/// checkout of it — a missing build sibling degrades the session, it must not
/// fail the allocation the caller asked for (plan
/// `2026-08-27-coord-allocate-provisions-sibling-build-dependencies`).
///
/// Every target is `agent_worktree_root(canonical)/<agent_id>/<repo>`, so two
/// allocations of one repo never share a target — which is what lets the
/// `kind=worktree` claim be keyed on it.
fn plan_worktree_rows(
    rows: Vec<CoordAllocatedWorktree>,
    repo_canonical_paths: &std::collections::HashMap<String, PathBuf>,
    agent_id: &str,
    sibling_checkout: impl Fn(&str) -> Option<PathBuf>,
) -> Result<Vec<PlannedWorktreeRow>, AllocateError> {
    // Requested rows first, in coord's order, so `worktrees[0]` — the session's
    // cwd — is always a repo the caller asked for, never a build sibling.
    let (mut rows, siblings): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .partition(|r| r.origin.as_deref() != Some("declared_sibling"));
    rows.extend(siblings);
    // A build sibling is placed beside the FIRST requested worktree, at the same
    // depth, whatever root its own checkout lives under — that placement is
    // what the consumer's `../<sibling>` path dependencies resolve against.
    let primary_agent_root = rows
        .iter()
        .find_map(|r| repo_canonical_paths.get(&r.repo))
        .map(|c| canonical_paths::agent_worktree_root(c).join(agent_id));
    let mut planned = Vec::with_capacity(rows.len());
    for row in rows {
        let is_sibling = row.origin.as_deref() == Some("declared_sibling");
        let canonical = match repo_canonical_paths.get(&row.repo) {
            Some(c) => c.clone(),
            None if is_sibling => match sibling_checkout(&row.repo) {
                Some(c) => c,
                None => {
                    warn!(
                        "allocate: skipping declared build sibling '{}' — no checkout of it \
                             on this device",
                        row.repo
                    );
                    continue;
                }
            },
            None => {
                return Err(AllocateError::Other(format!(
                    "missing canonical path for repo '{}'",
                    row.repo
                )))
            }
        };
        // Bare repo name (`qontinui/qontinui-runner` -> `qontinui-runner`) for
        // the relocated, out-of-tree worktree layout.
        let repo_name = canonical_paths::canonical_segment(&row.repo)
            .map_err(|e| AllocateError::Other(format!("repo slug for '{}': {e}", row.repo)))?;
        let target = match (&primary_agent_root, is_sibling) {
            (Some(root), true) if !repo_canonical_paths.contains_key(&row.repo) => {
                root.join(&repo_name)
            }
            _ => local_worktree_target(&canonical, agent_id, &repo_name),
        };
        planned.push(PlannedWorktreeRow {
            row,
            canonical,
            target,
        });
    }
    Ok(planned)
}

/// One declared build sibling to cut into the SHA-keyed store: `(bare repo
/// name, the checkout its worktree was cut from, coord's pinned sha)`.
type SiblingSource = (String, PathBuf, String);

/// The rows of a planned allocation that need a store entry: every
/// `declared_sibling` (at its `parent_sha`) and every row carrying a
/// `sibling_store_sha` (at that sha, cut from the row's own canonical checkout). Rows
/// [`plan_worktree_rows`] skipped (no checkout on this device) are simply absent,
/// so their store entry is never filled and the override gate below refuses.
fn sibling_store_sources(planned: &[PlannedWorktreeRow]) -> Vec<SiblingSource> {
    planned
        .iter()
        .filter_map(|p| {
            let sha = match (&p.row.sibling_store_sha, p.row.origin.as_deref()) {
                (Some(sha), _) => sha.clone(),
                (None, Some("declared_sibling")) => p.row.parent_sha.clone(),
                _ => return None,
            };
            let name = canonical_paths::canonical_segment(&p.row.repo).ok()?;
            Some((name, p.canonical.clone(), sha))
        })
        .collect()
}

/// Record a spawn's declared edit siblings in `<agent_root>/.cargo/edit-siblings`
/// — independent of whether coord emitted a `cargo_config`, so a census can
/// tell the deliberate opt-out from a hand-disabled config. Best-effort: the
/// allocation is already made, so a failure is logged, never raised. Returns
/// the marker's contents when it was written.
fn record_spawn_edit_siblings(
    local_agent_root: Option<&Path>,
    edit_siblings: &[String],
    agent_id: &str,
) -> Option<Vec<String>> {
    if edit_siblings.is_empty() {
        return None;
    }
    let Some(root) = local_agent_root else {
        warn!(
            "edit siblings: no agent root resolved for allocation {agent_id} — {edit_siblings:?} \
             not recorded"
        );
        return None;
    };
    match edit_sibling::record_edit_siblings(root, edit_siblings) {
        Ok(recorded) => {
            info!(
                "edit siblings recorded in {}: {}",
                edit_sibling::marker_path(root).display(),
                recorded.join(", ")
            );
            Some(recorded)
        }
        Err(e) => {
            warn!(
                "edit siblings: could not record {edit_siblings:?} in {}: {e}",
                edit_sibling::marker_path(root).display()
            );
            None
        }
    }
}

/// `sources` without any declared edit sibling's entry (matched by bare name,
/// case-insensitive). The cargo override never names an edit sibling's store
/// entry, so archiving one would cost seconds of `git archive` for nothing.
fn drop_edit_sibling_sources(
    sources: Vec<SiblingSource>,
    edit_siblings: &[String],
) -> Vec<SiblingSource> {
    if edit_siblings.is_empty() {
        return sources;
    }
    let edit: Vec<String> = edit_siblings
        .iter()
        .filter_map(|e| edit_sibling::bare_repo_name(e).ok())
        .map(|b| b.to_ascii_lowercase())
        .collect();
    sources
        .into_iter()
        .filter(|(name, _, _)| !edit.contains(&name.to_ascii_lowercase()))
        .collect()
}

/// Materialise `<worktree_root>/.siblings/<repo>@<sha>/` for every source.
/// Never fails the allocation: a failure is logged, and the override gate then
/// declines to write a config that would name the missing entry.
fn fill_sibling_store(worktree_root: &Path, sources: &[SiblingSource]) {
    let store = sibling_store::store_root(worktree_root);
    for (name, canonical, sha) in sources {
        if let Err(e) = sibling_store::materialize(&store, canonical, name, sha) {
            warn!("sibling store: could not materialise {name}@{sha}: {e}");
        }
    }
}

/// Post-write re-check: remove the config just written when an entry it names
/// has vanished since [`cargo_override_is_backed`] passed. Returns whether it
/// was removed.
fn withdraw_override_if_unbacked(write_path: &str, contents: &str) -> bool {
    if !Path::new(write_path).exists() || cargo_override_is_backed(write_path, contents) {
        return false;
    }
    match std::fs::remove_file(write_path) {
        Ok(()) => {
            warn!("phase5 cargo override withdrawn: a sibling store entry vanished after {write_path} was written");
            true
        }
        Err(e) => {
            warn!("phase5 cargo override: {write_path} names a vanished store entry and could not be removed: {e}");
            false
        }
    }
}

/// The render gate for coord's cargo override: `true` only when every `paths`
/// entry in `contents` exists, resolved against the directory that holds
/// `.cargo/` (the grandparent of `write_path`), exactly as cargo resolves it.
fn cargo_override_is_backed(write_path: &str, contents: &str) -> bool {
    let Some(agent_root) = Path::new(write_path).parent().and_then(Path::parent) else {
        warn!("phase5 cargo override: {write_path} has no agent root — not written");
        return false;
    };
    match sibling_store::missing_override_entries(agent_root, contents) {
        Ok(missing) if missing.is_empty() => true,
        Ok(missing) => {
            warn!(
                "phase5 cargo override NOT written: {} `paths` entr{} missing ({}) — builds \
                 in this allocation resolve the per-allocation sibling instead",
                missing.len(),
                if missing.len() == 1 {
                    "y is"
                } else {
                    "ies are"
                },
                missing
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            false
        }
        Err(e) => {
            warn!("phase5 cargo override NOT written: {e}");
            false
        }
    }
}

/// The `kind=worktree` claim for each planned row: keyed on the row's TARGET,
/// the agent worktree the session is given — never on the shared checkout it
/// is cut from.
fn worktree_claim_contexts(
    planned: &[PlannedWorktreeRow],
    intent: Option<&str>,
) -> Vec<ClaimSpawnContext> {
    planned
        .iter()
        .map(|row| ClaimSpawnContext::worktree_for_path(&row.target, intent))
        .collect()
}

/// The allocate path's `git worktree add` failure, with URL userinfo masked
/// exactly as the launch path masks it ([`parent_commit::scrub`]).
fn worktree_add_failure(repo: &str, branch: &str, stderr: &str) -> AllocateError {
    AllocateError::Other(format!(
        "git worktree add for repo '{repo}' (branch {branch}) failed: {}",
        parent_commit::scrub(stderr)
    ))
}

/// Materialize one planned row: make the parent commit present
/// ([`parent_commit::ensure_allocated_parent`]), `git worktree add`, push ref.
fn materialize_one_worktree(
    planned: PlannedWorktreeRow,
    target_mode: TargetMode,
) -> Result<MaterializedWorktree, AllocateError> {
    let PlannedWorktreeRow {
        row: w,
        canonical,
        target,
    } = planned;
    let canonical = canonical.as_path();
    // Ensure the parent dir exists. `git worktree add` will create
    // the leaf, but the parent (`D:/qontinui-root.wt/<agent>/`)
    // doesn't exist on first allocation.
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            AllocateError::Other(format!(
                "create parent dir {} for worktree {}: {}",
                parent.display(),
                w.repo,
                e
            ))
        })?;
    }

    // A stacked base is a peer PR head: bring its PR ref in first, so a miss
    // is refused as `StackedParentUnavailable`. The guarantee below then finds
    // the commit present and fetches nothing.
    ensure_stacked_parent(canonical, &w)?;
    // Locality guarantee: coord's decided base (`parent_sha`) may be a
    // commit this local repo hasn't fetched yet, which makes the
    // `worktree add` below fail with `invalid reference`. Fetch it when
    // absent and refuse with a typed reason when no fetch brings it
    // (`parent_commit` module doc). It also refuses a `parent_sha` that is not
    // a hex object id, so nothing option-shaped reaches the add below.
    parent_commit::ensure_allocated_parent(canonical, &w.parent_sha).map_err(|e| {
        AllocateError::Other(format!(
            "git worktree add for repo '{}' (branch {}) not attempted: {e}",
            w.repo, w.branch
        ))
    })?;

    // `git -C <canonical> worktree add -b <branch> -- <target> <parent_sha>`.
    // Plan §4.1 step 4 spelled this command; `--` keeps the positionals from
    // ever parsing as options.
    let target_str = target.to_string_lossy().to_string();
    let args: [&str; 7] = [
        "worktree",
        "add",
        "-b",
        &w.branch,
        "--",
        &target_str,
        &w.parent_sha,
    ];
    match run_git_command(canonical, &args) {
        Ok(stdout) => {
            info!(
                "git worktree add ok: repo={} branch={} path={} target_mode={:?} stdout={}",
                w.repo,
                w.branch,
                target.display(),
                target_mode,
                stdout.trim()
            );
        }
        Err(e) => {
            let e = parent_commit::scrub(&e);
            warn!(
                "git worktree add failed: repo={} branch={} path={}: {}",
                w.repo,
                w.branch,
                target.display(),
                e
            );
            return Err(worktree_add_failure(&w.repo, &w.branch, &e));
        }
    }

    // Build-`target` junction policy (Phase 3). `Junctioned` (the
    // default) shares the canonical tree's compiled `target`;
    // `Dedicated` leaves a real per-worktree target. The junction
    // step itself runs out-of-band (the runner does not junction
    // `target` inside this fn today — node_modules/dist/target
    // junctioning is performed by the spawn wrapper), so honoring
    // `Dedicated` here means recording the intent + skipping any
    // junction the wrapper would otherwise apply. We surface the
    // decision via the log line above; a dedicated target needs no
    // affirmative action (absence of the junction IS the dedicated
    // target).
    match target_mode {
        TargetMode::Junctioned => {
            debug!(
                "isolation: repo={} target=junctioned (shares canonical build target)",
                w.repo
            );
        }
        TargetMode::Dedicated => {
            debug!(
                "isolation: repo={} target=dedicated (no build-target junction)",
                w.repo
            );
        }
    }

    let push_ref = if w.push_ref.is_empty() {
        remote_agent_ref(&w.branch)
    } else {
        w.push_ref
    };
    Ok(MaterializedWorktree {
        repo: w.repo,
        branch: w.branch,
        parent_sha: w.parent_sha,
        worktree_path: target,
        push_ref,
        parent_sha_provenance: w.parent_sha_provenance,
    })
}

/// `Some(refusal)` when a `shared_branch` answer would switch the checkout of a
/// repo owned by anyone but `qontinui` — see the shared-branch arm of
/// [`allocate_and_materialize_with_claim`]. Keyed on the REQUESTED slugs, which
/// carry the owner; coord's rows may name a bare repo.
fn shared_branch_foreign_refusal(repos: &[RepoRequest]) -> Option<String> {
    let foreign: Vec<&str> = repos
        .iter()
        .map(|r| r.repo.as_str())
        .filter(|r| canonical_paths::has_foreign_owner(r))
        .collect();
    (!foreign.is_empty()).then(|| {
        format!(
            "no_isolated_worktree: coord chose shared_branch for {}, which would switch a \
             checkout outside the workspace root in place; refused before any branch switch",
            foreign.join(", ")
        )
    })
}

/// The rows of a `shared_branch` allocation that the runner places: every row
/// except coord's `declared_sibling` build-dependency rows (see the
/// shared-branch arm of [`allocate_and_materialize_with_claim`]).
fn shared_branch_rows(worktrees: &[CoordAllocatedWorktree]) -> Vec<&CoordAllocatedWorktree> {
    worktrees
        .iter()
        .filter(|w| w.origin.as_deref() != Some("declared_sibling"))
        .collect()
}

/// Switch every target canonical checkout onto its agent branch, all or
/// nothing. If any switch fails, every checkout already switched in this call
/// is put back on the ref it was on, and an agent branch this call created is
/// deleted again (best effort, logged). So a failure never leaves an
/// operator's primary checkout parked on an agent branch with no lease behind
/// it, and a retry never reuses a stale branch cut from an older `parent_sha`.
/// A checkout whose current ref cannot be read is refused rather than switched,
/// because it could not be put back. The caller releases the claims.
fn checkout_shared_branches(
    targets: &[(&CoordAllocatedWorktree, &PathBuf)],
) -> Result<Vec<SharedBranchRepo>, AllocateError> {
    // (checkout, prior ref, agent branch, whether this call created it)
    let mut switched: Vec<(&PathBuf, String, &str, bool)> = Vec::with_capacity(targets.len());
    let mut branches: Vec<SharedBranchRepo> = Vec::with_capacity(targets.len());
    let rollback = |switched: &[(&PathBuf, String, &str, bool)]| {
        for (path, prior, branch, created) in switched.iter().rev() {
            // The allocation is failing: its `.claude/` exclude block goes
            // with it, whether or not the checkout can be put back. Only one
            // that actually switched added a block; a checkout that was
            // already on the branch may carry a LIVE allocation's block.
            if prior.as_str() != *branch {
                shared_branch_restore::remove_allocation_excludes(path, branch);
            }
            if let Err(e) = run_git_command(path, &["checkout", prior]) {
                warn!(
                    "shared_branch rollback: could not return {} to '{prior}': {e}",
                    path.display()
                );
                continue;
            }
            if *created {
                if let Err(e) = run_git_command(path, &["branch", "-D", branch]) {
                    warn!(
                        "shared_branch rollback: could not delete '{branch}' in {}: {e}",
                        path.display()
                    );
                }
            }
        }
    };
    for (w, canonical) in targets {
        let fail = |detail: String| {
            AllocateError::Other(format!(
                "shared_branch checkout for repo '{}' (branch {}) failed: {detail}",
                w.repo, w.branch
            ))
        };
        let Some(prior) = current_ref(canonical) else {
            rollback(&switched);
            return Err(fail(format!(
                "cannot read the current ref of {}, so the switch could not be undone",
                canonical.display()
            )));
        };
        // A stacked base must be present before the switch; a missing one fails
        // the allocation typed (after undoing earlier switches), never cuts the
        // branch from whatever the checkout happens to hold.
        if let Err(e) = ensure_stacked_parent(canonical, w) {
            rollback(&switched);
            return Err(e);
        }
        // `created` comes from the switch itself (it ran `checkout -b`), never
        // from a separate probe: a failed probe must not read as "absent" and
        // license force-deleting a branch that already existed.
        let created = match checkout_shared_branch(canonical, &w.branch, &w.parent_sha) {
            Ok(created) => created,
            Err(e) => {
                rollback(&switched);
                return Err(fail(e));
            }
        };
        switched.push((canonical, prior.clone(), w.branch.as_str(), created));
        // The post-switch HEAD is what a refused spawn's restore proves it is
        // still at. Unreadable means that restore could never act, so the
        // switch is put back now instead, like a checkout whose prior ref
        // could not be read.
        let switched_to_sha = match run_git_command(canonical, &["rev-parse", "HEAD"])
            .map(|s| s.trim().to_string())
        {
            Ok(sha) if !sha.is_empty() => sha,
            Ok(_) => {
                rollback(&switched);
                return Err(fail(
                    "`git rev-parse HEAD` printed nothing after the switch".into(),
                ));
            }
            Err(e) => {
                rollback(&switched);
                return Err(fail(format!(
                    "cannot read HEAD after the switch, so a refused spawn could not restore \
                     it: {e}"
                )));
            }
        };
        // The session provisioned into this checkout writes `.mcp.json`,
        // `.coord-mcp-status` and the fleet `.claude/` bundle into it; exclude
        // exactly those here so a refused spawn's restore finds it clean.
        shared_branch_restore::prepare_canonical_excludes(canonical, &prior, &w.branch);
        let push_ref = if w.push_ref.is_empty() {
            remote_agent_ref(&w.branch)
        } else {
            w.push_ref.clone()
        };
        branches.push(SharedBranchRepo {
            repo: w.repo.clone(),
            branch: w.branch.clone(),
            parent_sha: w.parent_sha.clone(),
            checkout_path: (*canonical).clone(),
            push_ref,
            parent_sha_provenance: w.parent_sha_provenance.clone(),
            prior_ref: prior,
            switched_to_sha,
        });
    }
    Ok(branches)
}

/// The ref a checkout is on: its branch name, or the commit sha when HEAD is
/// detached. `None` when neither can be read.
fn current_ref(path: &std::path::Path) -> Option<String> {
    let read = |args: &[&str]| {
        run_git_command(path, args)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    // The full ref with `refs/heads/` stripped, never `--short`: that
    // abbreviates a branch sharing its name with a tag to `heads/<name>`,
    // which names no branch, so a refused spawn's restore would read a live
    // prior branch as missing.
    read(&["symbolic-ref", "--quiet", "HEAD"])
        .and_then(|r| r.strip_prefix("refs/heads/").map(str::to_string))
        .or_else(|| read(&["rev-parse", "HEAD"]))
}

/// Create or check out a feature branch in the canonical checkout for the
/// [`Isolation::SharedBranch`] path. Idempotent w.r.t. an existing branch:
/// if `<branch>` already exists locally we `git checkout <branch>`,
/// otherwise we `git checkout -b <branch> <parent_sha>`. Never creates a
/// worktree. Returns `true` exactly when it created `<branch>` (ran
/// `checkout -b`), so a rollback knows the branch is its own to delete.
fn checkout_shared_branch(
    canonical: &std::path::Path,
    branch: &str,
    parent_sha: &str,
) -> Result<bool, String> {
    // Ξ_Worktree Phase 7.1 — NEVER switch the branch of a checkout that carries
    // uncommitted work. SharedBranch mutates the *canonical* checkout (the
    // operator's primary), so a bare `git checkout` here would either carry
    // dirty WIP onto the agent's branch or fail the switch. Fail CLOSED: if the
    // tree is dirty — or we can't prove it clean — bail with a typed error
    // (never `-f`, never stash). The allocation then fails; no runner caller
    // retries it as a worktree today (`materialize_repos` retries only on
    // `RepoNotRegistered`).
    //
    // Carve-out: if we're already ON the target branch, no switch happens and
    // nothing can be clobbered — allow it (and skip the dirty check) so a
    // re-allocate to an already-active shared branch doesn't spuriously fail.
    // `symbolic-ref` yields empty on detached HEAD → treated as "not on branch"
    // → dirty check applies (detached + dirty correctly bails).
    let current = run_git_command(canonical, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if current != branch {
        // A FAILED status command means we cannot prove the tree clean → unsafe
        // → bail. (Distinct from the reclaim-side `worktree_is_dirty`, which
        // fails OPEN because it's deciding whether to REMOVE, not to mutate.)
        let porcelain =
            run_git_command(canonical, dirty::STATUS_PORCELAIN_ALL_UNTRACKED).map_err(|e| {
                format!(
                    "refusing shared-branch switch to '{branch}' in {}: could not determine \
                 working-tree state ({e})",
                    canonical.display()
                )
            })?;
        if !porcelain.trim().is_empty() {
            return Err(format!(
                "refusing shared-branch switch to '{branch}' in {}: working tree has \
                 uncommitted changes (would carry WIP across the switch). Commit, stash, \
                 or isolate in a worktree instead.",
                canonical.display()
            ));
        }
    }

    // Does the branch already exist? `git rev-parse --verify --quiet
    // refs/heads/<branch>` exits non-zero when absent.
    let exists = run_git_command(
        canonical,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok();

    if exists {
        run_git_command(canonical, &["checkout", branch]).map(|_| false)
    } else {
        run_git_command(canonical, &["checkout", "-b", branch, parent_sha]).map(|_| true)
    }
}

/// Convert a `ws://` or `wss://` coord URL into the matching HTTP base.
/// Profiles store `coord_url` as a WebSocket URL because the `/ws`
/// endpoint is the dominant runner-side use case; HTTP callers (this
/// module, build_events POSTs, fleet-health panel) flip the scheme AND
/// strip the trailing `/ws` so paths like `/coord/fleet/health` don't
/// get appended onto the WS upgrade path (which JWT-rejects with 401).
/// Mirrors the supervisor's resolver at
/// `qontinui-supervisor/src/fleet.rs::coord_http_base`.
///
/// Thin re-export of the unified normalizer in
/// [`qontinui_runner_lib::profiles::coord_ws_to_http`] — kept under this name
/// so its existing ~6 call sites (and the doc-comment cross-refs) don't churn.
/// The unified fn is the byte-identical superset of this fn's prior body.
pub fn coord_ws_to_http(coord_url: &str) -> String {
    qontinui_runner_lib::profiles::coord_ws_to_http(coord_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The allocate door redacts a credential URL in `git worktree add`'s
    /// stderr exactly as the launch door does. Kills the mutant that drops the
    /// scrub from `worktree_add_failure`.
    #[test]
    fn the_allocate_add_failure_masks_a_credential_url() {
        let e = worktree_add_failure(
            "r",
            "agent/x",
            "fatal: unable to access 'https://x-access-token:SECRET@github.com/o/r.git/': 403",
        );
        assert_eq!(
            e.to_string(),
            "git worktree add for repo 'r' (branch agent/x) failed: fatal: unable to access 'https://***@github.com/o/r.git/': 403"
        );
    }

    /// coord#2779 added `sibling_notes`; the runner must decode it (so it can
    /// log it) and must still decode a coord that predates it.
    #[test]
    fn coord_allocate_response_decodes_sibling_notes_and_tolerates_their_absence() {
        let with: CoordAllocateResponse = serde_json::from_value(serde_json::json!({
            "agent_id": "a",
            "worktrees": [],
            "sibling_notes": ["qontinui/x: coord could not read .qontinui/ci.toml"],
        }))
        .unwrap();
        assert_eq!(with.sibling_notes.len(), 1);

        let without: CoordAllocateResponse =
            serde_json::from_value(serde_json::json!({"agent_id": "a", "worktrees": []})).unwrap();
        assert!(without.sibling_notes.is_empty());
    }

    /// A remote peer's text lands in the runner's own log: a newline in it
    /// must not forge a second log line, and its length is bounded.
    #[test]
    fn sibling_note_log_line_is_one_bounded_line() {
        assert_eq!(sibling_note_log_line("a\nFORGED: b\tc"), "a FORGED: b c");
        assert_eq!(sibling_note_log_line("a\u{2028}b\u{202E}c"), "a b c");
        let long = sibling_note_log_line(&"x".repeat(5000));
        assert_eq!(long.chars().count(), 601, "600 chars plus the ellipsis");
        assert!(long.ends_with('…'));
        assert_eq!(sibling_note_log_line("short"), "short");
    }

    // =======================================================================
    // D3 — the four `parent_sha_*` freshness fields on the allocate row
    // (plan `2026-09-13-coord-allocate-serves-a-stale-mirror-sha-as-a-fresh-parent`
    // Phase 4). The property under test: a row that says nothing, or says
    // something this build does not recognise, reads `Unknown` — never
    // `Fresh`, never an age of `0`.
    // =======================================================================

    #[test]
    fn coord_allocated_worktree_without_freshness_fields_reads_unknown() {
        let row: CoordAllocatedWorktree = serde_json::from_str(
            r#"{"repo":"qontinui-runner","branch":"agent/m-a","parent_sha":"abc123",
                "worktree_path":"agent-worktrees/a/qontinui-runner","status":"allocated"}"#,
        )
        .unwrap();
        assert_eq!(
            row.parent_sha_provenance.parent_sha_freshness,
            ParentShaFreshness::Unknown
        );
        assert_eq!(row.parent_sha_provenance.parent_sha_age_secs, None);
        assert_eq!(row.parent_sha_provenance.parent_sha_observed_at, None);
        assert_eq!(row.parent_sha_provenance.parent_sha_basis, None);
    }

    #[test]
    fn coord_allocated_worktree_round_trips_a_stale_verdict() {
        let row: CoordAllocatedWorktree = serde_json::from_str(
            r#"{"repo":"qontinui-runner","branch":"agent/m-a","parent_sha":"abc123",
                "worktree_path":"agent-worktrees/a/qontinui-runner","status":"allocated",
                "parent_sha_freshness":"stale","parent_sha_age_secs":1234,
                "parent_sha_basis":"fetch_failed",
                "parent_sha_observed_at":"2026-09-13T03:47:11Z"}"#,
        )
        .unwrap();
        let p = &row.parent_sha_provenance;
        assert_eq!(p.parent_sha_freshness, ParentShaFreshness::Stale);
        assert_eq!(p.parent_sha_age_secs, Some(1234));
        assert_eq!(p.parent_sha_basis.as_deref(), Some("fetch_failed"));
        assert_eq!(
            p.parent_sha_observed_at.as_deref(),
            Some("2026-09-13T03:47:11Z")
        );
        // The other two known spellings read as themselves, not as `other`.
        let fresh: ParentShaFreshness = serde_json::from_str(r#""fresh""#).unwrap();
        assert_eq!(fresh, ParentShaFreshness::Fresh);
        let pinned: ParentShaFreshness = serde_json::from_str(r#""caller_pinned""#).unwrap();
        assert_eq!(pinned, ParentShaFreshness::CallerPinned);
    }

    #[test]
    fn coord_allocated_worktree_unrecognised_freshness_reads_unknown() {
        let row: CoordAllocatedWorktree = serde_json::from_str(
            r#"{"repo":"qontinui-runner","branch":"agent/m-a","parent_sha":"abc123",
                "worktree_path":"agent-worktrees/a/qontinui-runner","status":"allocated",
                "parent_sha_freshness":"extremely_fresh","parent_sha_age_secs":5}"#,
        )
        .unwrap();
        assert_eq!(
            row.parent_sha_provenance.parent_sha_freshness,
            ParentShaFreshness::Unknown
        );
        // The unrecognised verdict does not poison its neighbours.
        assert_eq!(row.parent_sha_provenance.parent_sha_age_secs, Some(5));
    }

    /// Cancelling must end the heartbeat task, not merely ask it nicely.
    ///
    /// This is the third instance of the leak fixed in `dirty_poller` and
    /// `agent_pusher`, and the one with the sharpest consequence: a
    /// detached heartbeat keeps renewing a coord CLAIM forever, so the
    /// claim never expires and peers keep seeing a live holder for work
    /// that finished. The TTL is only a backstop if something stops
    /// renewing.
    #[tokio::test]
    async fn cancelling_stops_the_claim_heartbeat_task() {
        let cancel = CancellationToken::new();
        // Long interval so the task is parked in the wait when we cancel;
        // the base is unreachable, so no heartbeat can escape either way.
        let join = tokio::spawn(heartbeat_loop(
            "http://127.0.0.1:1".to_string(),
            uuid::Uuid::nil(),
            None,
            "phase".to_string(),
            "plan:test:phase:1".to_string(),
            None,
            3600,
            cancel.clone(),
            |_, _| {},
        ));
        tokio::task::yield_now().await;
        assert!(!join.is_finished(), "task should be running before cancel");

        cancel.cancel();
        for _ in 0..100 {
            if join.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            join.is_finished(),
            "cancelling must stop the claim-heartbeat task; a detached one \
             renews a claim for work that is already gone"
        );
    }

    #[test]
    fn flag_on_by_default() {
        // Phase 2b: worktree mode is ON unless explicitly disabled. We
        // don't mutate process env here because the runner test harness
        // mutates env globally (memory `feedback_env_var_tests_serialize`);
        // this assertion holds as long as no test sets
        // QONTINUI_AGENT_WORKTREE_MODE to a falsy value before this runs.
        if std::env::var(FLAG_ENV).is_err() {
            assert!(worktree_mode_enabled());
        }
    }

    #[test]
    fn coord_ws_to_http_swaps_scheme() {
        assert_eq!(coord_ws_to_http("ws://h:9870"), "http://h:9870");
        assert_eq!(coord_ws_to_http("wss://h:9870"), "https://h:9870");
        assert_eq!(coord_ws_to_http("http://h:9870"), "http://h:9870");
        assert_eq!(coord_ws_to_http("https://h:9870"), "https://h:9870");
    }

    #[test]
    fn coord_ws_to_http_strips_ws_suffix() {
        // The dominant profile shape is `ws://host:port/ws` — the
        // resolver MUST strip `/ws` so callers building
        // `format!("{base}/coord/fleet/health")` don't end up at
        // `/ws/coord/fleet/health` (the WS upgrade path, which 401s).
        assert_eq!(coord_ws_to_http("ws://h:9870/ws"), "http://h:9870");
        assert_eq!(coord_ws_to_http("wss://h:9870/ws"), "https://h:9870");
        assert_eq!(coord_ws_to_http("http://h:9870/ws"), "http://h:9870");
        // Trailing-slash tolerance: `ws://h:9870/ws/` collapses too.
        assert_eq!(coord_ws_to_http("ws://h:9870/ws/"), "http://h:9870");
        // Bare trailing slash (no `/ws`) is also stripped so callers
        // don't double-slash when appending a path.
        assert_eq!(coord_ws_to_http("ws://h:9870/"), "http://h:9870");
    }

    #[test]
    fn local_worktree_target_lands_outside_canonical_at_external_root() {
        // Post-relocation: the worktree must land at the EXTERNAL root
        // `agent_worktree_root(canonical)/<agent_id>/<repo>` — a sibling of
        // the project root, NOT inside the checkout (which caused Windows
        // watcher deletion-locks + dirty-tree pollution). A drive-letter
        // path is only absolute on Windows, so pick a platform-absolute
        // canonical.
        let canonical = if cfg!(windows) {
            Path::new("D:/qontinui-root/qontinui-coord")
        } else {
            Path::new("/srv/qontinui-root/qontinui-coord")
        };
        let got = local_worktree_target(canonical, "019e", "qontinui-coord");
        assert!(got.is_absolute(), "must be absolute, got {}", got.display());
        // Outside canonical — the whole point of the relocation.
        assert!(
            !got.starts_with(canonical),
            "worktree must NOT be under the checkout: {}",
            got.display()
        );
        let expected = canonical_paths::agent_worktree_root(canonical)
            .join("019e")
            .join("qontinui-coord");
        assert_eq!(got, expected);
    }

    #[test]
    fn reroot_cargo_override_relocates_path_and_paths_body() {
        // Coord computed the override for ITS OWN host's agent-root. After
        // relocation, both cc.path and every `paths` entry must move onto the
        // runner's local agent-root, and the file must sit OUTSIDE any git repo
        // (= directly under the local agent-root, parent of the per-repo dirs).
        let coord_root = "/root/qontinui-root.wt/AG";
        let cc_path = format!("{coord_root}/.cargo/config.toml");
        let cc_contents = format!(
            "# header\n\npaths = [\n    \"{coord_root}/qontinui-runner-client\",\n    \"{coord_root}/qontinui-types\",\n]\n"
        );

        let local_agent_root = if cfg!(windows) {
            Path::new("D:/qontinui-root/qontinui-worktrees/AG")
        } else {
            Path::new("/srv/qontinui-root/qontinui-worktrees/AG")
        };
        let (path, contents) =
            reroot_cargo_override(&cc_path, &cc_contents, local_agent_root, "AG");

        let local_root_str = local_agent_root.to_string_lossy().replace('\\', "/");
        // cc.path moved under the local agent-root.
        assert_eq!(path, format!("{local_root_str}/.cargo/config.toml"));
        // Every paths entry re-rooted; none still point at coord's root.
        assert!(
            !contents.contains(coord_root),
            "stale coord root remains:\n{contents}"
        );
        assert!(contents.contains(&format!("{local_root_str}/qontinui-types")));
        assert!(contents.contains(&format!("{local_root_str}/qontinui-runner-client")));

        // The override file lives OUTSIDE every git repo: it is directly under
        // the agent-root (parent of the per-repo worktree dirs), and the
        // per-repo dirs are its children — so the config dir is not under any
        // per-repo checkout. Assert it is NOT under a per-repo worktree path.
        let per_repo = format!("{local_root_str}/qontinui-types");
        assert!(
            !path.starts_with(&per_repo),
            "override must not live inside a per-repo worktree: {path}"
        );
        // And it is under the agent-root (the safe out-of-repo parent).
        assert!(path.starts_with(&local_root_str));
    }

    #[test]
    fn reroot_cargo_override_relative_coord_path() {
        // Host-neutral coord (no COORD_WORKTREE_ROOT): emits a relative
        // `agent-worktrees/<agent_id>/...` override. parent(parent(path))
        // recovers the relative prefix, so the same prefix replacement applies.
        let cc_path = "agent-worktrees/AG/.cargo/config.toml";
        let cc_contents = "paths = [\n    \"agent-worktrees/AG/qontinui-types\",\n]\n".to_string();
        let local_agent_root = if cfg!(windows) {
            Path::new("D:/qontinui-root/qontinui-worktrees/AG")
        } else {
            Path::new("/srv/qontinui-root/qontinui-worktrees/AG")
        };
        let (path, contents) = reroot_cargo_override(cc_path, &cc_contents, local_agent_root, "AG");
        let local_root_str = local_agent_root.to_string_lossy().replace('\\', "/");
        assert_eq!(path, format!("{local_root_str}/.cargo/config.toml"));
        assert!(contents.contains(&format!("{local_root_str}/qontinui-types")));
        assert!(
            !contents.contains("agent-worktrees/AG"),
            "relative root remains:\n{contents}"
        );
    }

    #[test]
    fn local_worktree_target_threads_agent_id_and_repo_under_root() {
        // The composed target is exactly `<root>/<agent_id>/<repo>` where
        // `<root>` is whatever the resolver returns (env-independent assertion
        // — compares against the resolver itself, not a hardcoded sibling, so
        // it stays green even if a CI env sets an absolute *_WORKTREE_ROOT).
        let canonical = if cfg!(windows) {
            Path::new("D:/qontinui-root/qontinui-coord")
        } else {
            Path::new("/srv/qontinui-root/qontinui-coord")
        };
        let got = local_worktree_target(canonical, "agent-xyz", "qontinui-types");
        assert_eq!(
            got,
            canonical_paths::agent_worktree_root(canonical)
                .join("agent-xyz")
                .join("qontinui-types")
        );
    }

    #[test]
    fn repo_request_omits_parent_sha_when_none() {
        // Phase 2a wire contract: `parent_sha: None` MUST NOT appear in the
        // serialized allocate item — coord deserializes the missing key as
        // `None` and runs `decide_parent_sha`. An explicit `null` would also
        // be `None` to coord, but the skip-on-none keeps the request minimal
        // and is what the allocate body builder relies on.
        let none_req = RepoRequest {
            repo: "qontinui-coord".to_string(),
            parent_sha: None,
        };
        let v = serde_json::to_value(&none_req).unwrap();
        assert_eq!(v["repo"], "qontinui-coord");
        assert!(
            v.get("parent_sha").is_none(),
            "parent_sha key must be ABSENT when None, got: {v}"
        );

        // `Some(sha)` (the local-fallback path) DOES carry the key verbatim.
        let some_req = RepoRequest {
            repo: "qontinui-web".to_string(),
            parent_sha: Some("abc123".to_string()),
        };
        let v = serde_json::to_value(&some_req).unwrap();
        assert_eq!(v["parent_sha"], "abc123");
    }

    #[test]
    fn resolve_local_default_branch_prefers_origin_head_over_parked_branch() {
        // The Phase 2a fallback resolver must read origin/HEAD (origin/main),
        // NOT the branch the checkout is currently parked on. Build a temp
        // repo on `main`, point origin/HEAD at main, then park the checkout
        // on a feature branch and assert the resolver still returns `main`,
        // and that `resolve_origin_default_sha` returns origin/main's tip
        // (not the feature tip).
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let p = path.to_str().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args([&["-C", p], args].concat())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(path.join("a.txt"), b"x").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "c1"]);
        let main_sha = String::from_utf8(
            Command::new("git")
                .args(["-C", p, "rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        // Simulate a remote: a self-referential `origin` pointing at this
        // repo, mirror-fetched so `origin/main` and `origin/HEAD` exist.
        git(&["remote", "add", "origin", p]);
        git(&["fetch", "-q", "origin"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);

        // Park the checkout on a feature branch with a NEW commit so its tip
        // differs from origin/main — the stale-feature-tip scenario.
        git(&["checkout", "-q", "-b", "feature/parked"]);
        std::fs::write(path.join("b.txt"), b"y").unwrap();
        git(&["add", "b.txt"]);
        git(&["commit", "-q", "-m", "c2"]);
        let feature_sha = String::from_utf8(
            Command::new("git")
                .args(["-C", p, "rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        assert_ne!(main_sha, feature_sha, "feature tip must differ from main");

        // Resolver returns the default branch from origin/HEAD, not the
        // parked branch.
        assert_eq!(resolve_local_default_branch(path), "main");

        // And the fallback SHA is origin/main's tip, NOT the feature tip.
        let resolved = resolve_origin_default_sha(path).unwrap();
        assert_eq!(resolved, main_sha);
        assert_ne!(resolved, feature_sha);
    }

    #[test]
    fn resolve_local_default_branch_falls_back_to_main() {
        // No origin/HEAD ref (fresh local-only repo) → the resolver must
        // fall back to "main" rather than erroring.
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let p = path.to_str().unwrap();
        Command::new("git")
            .args(["-C", p, "init", "-q", "-b", "trunk"])
            .output()
            .unwrap();
        assert_eq!(resolve_local_default_branch(path), "main");
    }

    #[test]
    fn remote_agent_ref_mirrors_coord_mapping() {
        // Must stay byte-identical to
        // qontinui-coord::ref_namespace::remote_agent_ref.
        assert_eq!(remote_agent_ref("agent/m12-a34"), "refs/agent/m12-a34");
        // No redundant agent/agent/ segment.
        assert!(!remote_agent_ref("agent/x-y").contains("agent/agent"));
        // Result is outside refs/heads/* — the whole Row 4 point.
        assert!(!remote_agent_ref("agent/x-y").starts_with("refs/heads/"));
        assert_eq!(remote_agent_ref("weird"), "refs/agent/weird");
    }

    #[test]
    fn claim_body_sends_session_id_as_owner_discriminator() {
        // The whole point of plan 2026-06-03-coord-session-scoped-claim-owner:
        // when a session id is present it MUST reach coord on the wire so the
        // owner token becomes `machine:session` and two same-machine agents
        // are distinct holders. Asserts the wire contract of every
        // acquire/heartbeat/release body the runner emits.
        let machine = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        let session = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        let body = claim_request_body(
            "phase",
            "plan:p:phase:1",
            &machine,
            Some(session),
            crate::auth::TenantScope::Unresolved,
            serde_json::json!({}),
        );
        assert_eq!(body["kind"], "phase");
        assert_eq!(body["resource_key"], "plan:p:phase:1");
        assert_eq!(body["machine_id"], machine.to_string());
        // uuid serializes hyphenated-lowercase, matching to_string().
        assert_eq!(body["agent_session_id"], session.to_string());
    }

    #[test]
    fn worktree_resource_key_normalizes_to_guard_form() {
        // Pins the canonical worktree-claim resource_key form the
        // coord-guard's `by-resource` lookup expects: forward slashes,
        // lowercase drive letter, no trailing slash. A guard-side
        // `realpath` (/d/… MSYS) divergence is caught by THIS contract.
        let p = std::path::Path::new("D:\\qontinui-root\\qontinui-runner");
        assert_eq!(worktree_resource_key(p), "d:/qontinui-root/qontinui-runner");

        // Forward-slash input + uppercase drive collapses identically.
        let p2 = std::path::Path::new("D:/qontinui-root/qontinui-runner");
        assert_eq!(
            worktree_resource_key(p2),
            "d:/qontinui-root/qontinui-runner"
        );

        // Trailing slash is stripped so `<root>/<repo>` and `<root>/<repo>/`
        // produce the same key.
        let p3 = std::path::Path::new("D:/qontinui-root/qontinui-coord/");
        assert_eq!(worktree_resource_key(p3), "d:/qontinui-root/qontinui-coord");
    }

    #[test]
    fn worktree_for_path_builds_worktree_kind_claim_ctx() {
        let p = std::path::Path::new("D:/qontinui-root/qontinui-runner");
        let ctx = ClaimSpawnContext::worktree_for_path(p, Some("editing the runner"));
        assert_eq!(ctx.kind, "worktree");
        assert_eq!(ctx.resource_key, "d:/qontinui-root/qontinui-runner");
        assert_eq!(ctx.intent.as_deref(), Some("editing the runner"));
        assert!(ctx.plan_id.is_none());
        assert!(ctx.phase.is_none());
        // worktree claims use the coord-default 300s TTL.
        assert_eq!(default_ttl_seconds_for(ctx.kind), 300);
    }

    #[test]
    fn allocate_body_sends_session_id_and_drops_absent_parent_sha() {
        // Ξ_Worktree Phase 7.6(d): the allocate body MUST carry
        // `agent_session_id` so coord can key the per-session footprint-drift
        // confidence downgrade on the conversation. Present → a hyphenated
        // string; absent → explicit null (never a missing key). Also pins the
        // RepoRequest `skip_serializing_if` contract: a `None` parent_sha drops
        // the key entirely (coord then runs `decide_parent_sha`), while a
        // `Some` is emitted verbatim.
        let machine = uuid::Uuid::parse_str("44444444-4444-4444-4444-444444444444").unwrap();
        let session = uuid::Uuid::parse_str("55555555-5555-5555-5555-555555555555").unwrap();
        let repos = vec![
            RepoRequest {
                repo: "qontinui-coord".to_string(),
                parent_sha: None,
            },
            RepoRequest {
                repo: "qontinui-web".to_string(),
                parent_sha: Some("deadbeef".to_string()),
            },
        ];
        let paths = vec!["qontinui-coord/src/**".to_string()];

        // Session present → string; declared paths forwarded verbatim.
        let body = allocate_request_body(
            &machine,
            Some(session),
            &repos,
            Some("editing coord"),
            Some(paths.as_slice()),
            crate::auth::TenantScope::Unresolved,
            &[],
        );
        assert_eq!(body["device_id"], machine.to_string());
        assert_eq!(body["agent_session_id"], session.to_string());
        assert_eq!(body["intent"], "editing coord");
        assert_eq!(body["declared_overlap_paths"][0], "qontinui-coord/src/**");
        // parent_sha dropped for the None repo, present for the Some repo.
        assert!(!body["repos"][0]
            .as_object()
            .unwrap()
            .contains_key("parent_sha"));
        assert_eq!(body["repos"][1]["parent_sha"], "deadbeef");
        // The lease-holding materializer is the only production caller, so it
        // opts in to coord's `shared_branch` placement (qontinui-coord #2059).
        assert_eq!(body["accepts_shared_branch"], true);
        // The same caller fetches `refs/pull/<n>/head` for a stacked row, so it
        // declares the capability coord stacks for (plan
        // 2026-10-01-hub-conflicts-are-prevented-at-intent-time Phase 1).
        assert_eq!(body["accepts_stacked_parent"], true);
        // Plan 2026-09-28 Phase 2 — coord emits the `.siblings` `paths`
        // override only to a caller that declares it fills the store.
        assert_eq!(body["materializes_sibling_store"], true);

        // Session absent → the key is still present and explicitly null.
        let body2 = allocate_request_body(
            &machine,
            None,
            &repos,
            None,
            None,
            crate::auth::TenantScope::Unresolved,
            &[],
        );
        assert!(
            body2.as_object().unwrap().contains_key("agent_session_id"),
            "agent_session_id key must always be present on the wire"
        );
        assert!(body2["agent_session_id"].is_null());
    }

    /// Plan 2026-12-12-merge-train-sessions-take-precedence-over-other-spawns
    /// Phase 4 (D3): a gate continuation's allocate names its gate as
    /// `continuation_gate_id`; any other allocate omits the key entirely.
    #[test]
    fn a_gate_continuations_allocate_names_its_gate_and_no_other_does() {
        let machine = uuid::Uuid::now_v7();
        let repos = vec![RepoRequest {
            repo: "qontinui-runner".to_string(),
            parent_sha: None,
        }];
        let body = || {
            allocate_request_body(
                &machine,
                None,
                &repos,
                None,
                None,
                crate::auth::TenantScope::Unresolved,
                &[],
            )
        };
        let gate = uuid::Uuid::now_v7();
        let named = with_continuation_gate_id(body(), Some(gate));
        assert_eq!(named["continuation_gate_id"], serde_json::json!(gate));
        let omitted = with_continuation_gate_id(body(), None);
        assert!(
            omitted.get("continuation_gate_id").is_none(),
            "absent, not null, when there is no gate: {omitted}"
        );
        assert_eq!(omitted, body(), "nothing else changes");
    }

    /// Plan 2026-10-10 Phase 2: `edit_siblings` is always on the wire — an
    /// empty array when the session declares none, the names verbatim when it
    /// does.
    #[test]
    fn allocate_request_body_emits_edit_siblings() {
        let machine = uuid::Uuid::parse_str("44444444-4444-4444-4444-444444444444").unwrap();
        let repos = vec![
            RepoRequest {
                repo: "qontinui-coord".to_string(),
                parent_sha: None,
            },
            RepoRequest {
                repo: "qontinui-schemas".to_string(),
                parent_sha: None,
            },
        ];
        let none = allocate_request_body(
            &machine,
            None,
            &repos,
            None,
            None,
            crate::auth::TenantScope::Unresolved,
            &[],
        );
        assert_eq!(none["edit_siblings"], serde_json::json!([]));

        let edit = vec!["qontinui-schemas".to_string()];
        let some = allocate_request_body(
            &machine,
            None,
            &repos,
            None,
            None,
            crate::auth::TenantScope::Unresolved,
            &edit,
        );
        assert_eq!(
            some["edit_siblings"],
            serde_json::json!(["qontinui-schemas"])
        );
        // The edit sibling is requested too (vet V1) — the body carries both.
        assert_eq!(some["repos"][1]["repo"], "qontinui-schemas");
    }

    /// The marker is written for a spawn's edit siblings even when coord sent
    /// NO `cargo_config` (nothing else in the allocation touches `.cargo/`), and
    /// never when the spawn declared none.
    #[test]
    fn spawn_records_edit_siblings_without_a_cargo_config() {
        let root = tempfile::tempdir().unwrap();
        assert!(!root.path().join(".cargo").exists());
        let recorded = record_spawn_edit_siblings(
            Some(root.path()),
            &["qontinui/qontinui-schemas".to_string()],
            "AGENT",
        );
        assert_eq!(recorded, Some(vec!["qontinui-schemas".to_string()]));
        assert_eq!(
            std::fs::read_to_string(edit_sibling::marker_path(root.path())).unwrap(),
            "qontinui-schemas\n"
        );
        assert!(!edit_sibling::config_path(root.path()).exists());

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            record_spawn_edit_siblings(Some(empty.path()), &[], "AGENT"),
            None
        );
        assert!(!edit_sibling::marker_path(empty.path()).exists());
        assert_eq!(
            record_spawn_edit_siblings(None, &["qontinui-schemas".to_string()], "AGENT"),
            None
        );
    }

    /// The spawn-time filter runs on the RE-ROOTED body: re-rooting rewrites
    /// only coord's agent-root prefix, so the relative `../.siblings/` entries
    /// survive it and the edit sibling's are then dropped while the header and
    /// every other sibling stay.
    #[test]
    fn spawn_filter_applies_to_the_rerooted_body() {
        let sha = "a".repeat(40);
        let coord_body = format!(
            "# Generated by qontinui-coord\n\npaths = [\n    \"../.siblings/qontinui-schemas@{sha}/rust\",\n    \"../.siblings/ui-bridge@{sha}\",\n]\n"
        );
        let (path, rerooted) = reroot_cargo_override(
            "agent-worktrees/AG/.cargo/config.toml",
            &coord_body,
            Path::new("D:/w/qontinui-worktrees/AG"),
            "AG",
        );
        assert_eq!(path, "D:/w/qontinui-worktrees/AG/.cargo/config.toml");
        let filtered =
            edit_sibling::filter_spawn_cargo_config(&rerooted, &["qontinui-schemas".to_string()])
                .expect("ui-bridge remains");
        assert!(filtered.starts_with("# Generated by qontinui-coord"));
        assert_eq!(
            sibling_store::override_path_entries(&filtered).unwrap(),
            vec![format!("../.siblings/ui-bridge@{sha}")]
        );
        // Every entry an edit sibling's → no config to write, so the store
        // fill (gated on a body to write) is skipped as well.
        assert_eq!(
            edit_sibling::filter_spawn_cargo_config(
                &rerooted,
                &["qontinui-schemas".to_string(), "ui-bridge".to_string()],
            ),
            None
        );
    }

    #[test]
    fn drop_edit_sibling_sources_skips_only_edit_siblings() {
        let src = |name: &str| (name.to_string(), PathBuf::from(name), "a".repeat(40));
        let sources = vec![src("qontinui-schemas"), src("ui-bridge")];
        let kept =
            drop_edit_sibling_sources(sources.clone(), &["qontinui/QONTINUI-SCHEMAS".to_string()]);
        assert_eq!(kept, vec![src("ui-bridge")]);
        assert_eq!(drop_edit_sibling_sources(sources.clone(), &[]), sources);
    }

    #[test]
    fn claim_body_emits_null_session_id_for_machine_level_acquirers() {
        // Daemons / merge-scheduler acquire at machine scope (no session).
        // The field must still be PRESENT and explicitly null so coord
        // falls back to the legacy bare-machine owner token rather than
        // mis-parsing a missing key.
        let machine = uuid::Uuid::parse_str("33333333-3333-3333-3333-333333333333").unwrap();
        let body = claim_request_body(
            "file_glob",
            "src/**",
            &machine,
            None,
            crate::auth::TenantScope::Unresolved,
            serde_json::json!({}),
        );
        assert!(
            body.as_object().unwrap().contains_key("agent_session_id"),
            "agent_session_id key must always be present on the wire"
        );
        assert!(body["agent_session_id"].is_null());
    }

    #[test]
    fn claim_and_allocate_bodies_declare_the_owning_tenant_only_when_it_is_known() {
        // Phase 5, D1's declared-tenant half. `/claims/*` stamps
        // `metadata.tenant_id` from `ClaimRequest.tenant_id`, and
        // `/agents/allocate` resolves ownership from the BODY (its auth
        // extractor rejects nothing), so both must carry the owning tenant when
        // it is known — and must carry NOTHING when it is not, so coord's
        // sole-binding arm still runs instead of being handed a guess.
        let machine = uuid::Uuid::parse_str("66666666-6666-6666-6666-666666666666").unwrap();
        let session = uuid::Uuid::parse_str("77777777-7777-7777-7777-777777777777").unwrap();
        let tenant = uuid::Uuid::parse_str("88888888-8888-8888-8888-888888888888").unwrap();
        let repos = vec![RepoRequest {
            repo: "qontinui-coord".to_string(),
            parent_sha: None,
        }];

        for scope in [
            crate::auth::TenantScope::Unresolved,
            crate::auth::TenantScope::Device,
        ] {
            let claim = claim_request_body(
                "phase",
                "plan:p:phase:1",
                &machine,
                Some(session),
                scope,
                serde_json::json!({}),
            );
            assert!(
                !claim.as_object().unwrap().contains_key("tenant_id"),
                "{scope:?} must declare no tenant on a claim body"
            );
            let alloc =
                allocate_request_body(&machine, Some(session), &repos, None, None, scope, &[]);
            assert!(
                !alloc.as_object().unwrap().contains_key("tenant_id"),
                "{scope:?} must declare no tenant on an allocate body"
            );
        }

        let owned = crate::auth::TenantScope::Owned(tenant);
        let claim = claim_request_body(
            "phase",
            "plan:p:phase:1",
            &machine,
            Some(session),
            owned,
            serde_json::json!({}),
        );
        assert_eq!(claim["tenant_id"], tenant.to_string());
        let alloc = allocate_request_body(&machine, Some(session), &repos, None, None, owned, &[]);
        assert_eq!(alloc["tenant_id"], tenant.to_string());
        // The pre-existing wire contract is untouched by the added field.
        assert_eq!(alloc["agent_session_id"], session.to_string());
        assert_eq!(claim["machine_id"], machine.to_string());
    }

    /// P5b (plan 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential).
    /// `terminal_create` allocates BEFORE its session exists, so the registry
    /// answers `Unresolved` — and on origin/main the allocate declared no tenant
    /// and, on a multi-bound device, presented NO bearer. The tenant the spawn
    /// chose now fills that gap: the body declares B and B's slot is presented.
    /// A registry tenant, when there is one, still wins.
    #[test]
    fn an_interactive_spawn_allocates_under_the_tenant_it_chose() {
        use crate::auth::{AuthManager, TenantScope};
        use base64::Engine as _;

        let machine = uuid::Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
        let a = uuid::Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
        let b = uuid::Uuid::parse_str("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb").unwrap();
        let repos = vec![RepoRequest {
            repo: "qontinui-coord".to_string(),
            parent_sha: None,
        }];

        // The pre-session interactive spawn: no registry tenant, spawn chose B.
        let scope = allocate_tenant_scope_with(TenantScope::Unresolved, Some(b), &|_| true);
        assert_eq!(scope, TenantScope::Owned(b));
        let body = allocate_request_body(&machine, None, &repos, None, None, scope, &[]);
        assert_eq!(body["tenant_id"], b.to_string());

        // ...and the bearer attached to that allocate is B's slot, on a device
        // bound to A (the default) and B.
        let jwt = |tag: &str| {
            let enc = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
            let exp = chrono::Utc::now().timestamp() + 3 * 60 * 60;
            format!(
                "{}.{}.{}",
                enc(br#"{"alg":"none","typ":"JWT"}"#),
                enc(format!(r#"{{"exp":{exp},"tag":"{tag}"}}"#).as_bytes()),
                enc(b"sig")
            )
        };
        // A private directory per run: a fixed name under /tmp belongs to
        // whichever user created it first and fails for everyone else.
        let store_dir = tempfile::TempDir::new().expect("tempdir");
        let store_path = store_dir.path().join("store.enc");
        let mgr = AuthManager::with_storage(
            crate::secure_storage::SecureStorage::with_path(store_path).unwrap(),
        );
        let (jwt_a, jwt_b) = (jwt("a"), jwt("b"));
        mgr.store_tenant_device_jwt(&a, &jwt_a).unwrap();
        mgr.store_tenant_device_jwt(&b, &jwt_b).unwrap();
        assert_eq!(
            crate::auth::select_scoped_bearer(&mgr, scope, Some(a), 2).as_deref(),
            Some(jwt_b.as_str()),
            "the allocate must present B's slot"
        );
        assert_eq!(
            crate::auth::select_scoped_bearer(&mgr, TenantScope::Unresolved, Some(a), 2),
            None,
            "the pre-P5b scope presented nothing on a multi-bound device"
        );

        // No choice keeps the old answer; a registry tenant outranks the choice.
        assert_eq!(
            allocate_tenant_scope(TenantScope::Unresolved, None),
            TenantScope::Unresolved
        );
        assert_eq!(
            allocate_tenant_scope(TenantScope::Owned(a), Some(b)),
            TenantScope::Owned(a)
        );

        // A spawn tenant this device cannot present is NOT declared: the scope
        // is `Unbacked`, so the body carries no `tenant_id`.
        let unbacked = allocate_tenant_scope_with(TenantScope::Unresolved, Some(b), &|_| false);
        assert_eq!(unbacked, TenantScope::Unbacked(b));
        let body = allocate_request_body(&machine, None, &repos, None, None, unbacked, &[]);
        assert!(body.get("tenant_id").is_none(), "got: {body}");
    }

    #[test]
    fn shared_branch_is_refused_for_a_foreign_repo_only() {
        let req = |r: &str| RepoRequest {
            repo: r.to_string(),
            parent_sha: None,
        };
        assert_eq!(
            shared_branch_foreign_refusal(&[req("qontinui/qontinui-runner"), req("qontinui-web")]),
            None
        );
        let refusal = shared_branch_foreign_refusal(&[
            req("qontinui/qontinui-runner"),
            req("portofino-pizzeria/backend"),
        ])
        .expect("a foreign repo refuses");
        assert!(refusal.starts_with("no_isolated_worktree: "), "{refusal}");
        assert!(refusal.contains("portofino-pizzeria/backend"), "{refusal}");
        assert!(!refusal.contains("qontinui/qontinui-runner"), "{refusal}");
    }

    /// Plan `2026-09-23-conductor-e2e-phase1-defects` Phase 1: the refusal a
    /// `SharedBranchPolicy::Refuse` caller gets leads with the same token as
    /// the foreign-repo refusal, and names every repo, managed ones included.
    #[test]
    fn a_shared_branch_policy_refusal_leads_with_the_no_isolated_worktree_token() {
        let refusal = shared_branch_policy_refusal(&[RepoRequest {
            repo: "qontinui-runner".to_string(),
            parent_sha: None,
        }]);
        assert!(refusal.starts_with("no_isolated_worktree: "), "{refusal}");
        assert!(refusal.contains("qontinui-runner"), "{refusal}");
        assert!(refusal.contains("before any branch switch"), "{refusal}");
    }

    /// A `wait` is typed, and its text keeps the `wait:` line a terminal's
    /// fallback warning has always logged.
    #[test]
    fn a_wait_allocate_error_displays_coords_directive() {
        let e = AllocateError::Wait(WaitOutcome {
            agent_id: "a1".to_string(),
            reason: Some("upstream held".to_string()),
            blocking: None,
            retry_when: Some("after #12".to_string()),
        });
        let text = e.to_string();
        assert!(
            text.starts_with("wait: coord declined to materialize agent_id=a1"),
            "{text}"
        );
        assert!(
            text.contains("upstream held") && text.contains("after #12"),
            "{text}"
        );
    }

    #[test]
    fn shared_branch_rows_skip_declared_siblings() {
        let rows: Vec<CoordAllocatedWorktree> = serde_json::from_value(serde_json::json!([
            {"repo": "qontinui-runner", "branch": "b", "parent_sha": "p", "worktree_path": "w",
             "status": "allocated", "origin": "requested"},
            {"repo": "qontinui-schemas", "branch": "b", "parent_sha": "p", "worktree_path": "w",
             "status": "allocated", "origin": "declared_sibling"},
            {"repo": "qontinui-web", "branch": "b", "parent_sha": "p", "worktree_path": "w",
             "status": "allocated"}
        ]))
        .unwrap();
        let placed: Vec<&str> = shared_branch_rows(&rows)
            .iter()
            .map(|w| w.repo.as_str())
            .collect();
        // A sibling is never switched; a row from an older coord (no origin) is.
        assert_eq!(placed, vec!["qontinui-runner", "qontinui-web"]);
    }

    #[test]
    fn reroot_leaves_a_relative_sibling_store_override_untouched() {
        // Plan 2026-09-28 Phase 2 contract: the body is relative to the agent
        // root, so only the file location moves — never the `paths` entries.
        let body = "paths = [\"../.siblings/qontinui-schemas@0123456789abcdef0123456789abcdef01234567/rust\"]\n";
        let (path, contents) = reroot_cargo_override(
            "/srv/coord/agent-worktrees/agent-a/.cargo/config.toml",
            body,
            Path::new("/home/u/agent-worktrees/agent-a"),
            "agent-a",
        );
        assert_eq!(path, "/home/u/agent-worktrees/agent-a/.cargo/config.toml");
        assert_eq!(contents, body);
    }

    #[test]
    fn the_override_is_written_only_when_every_store_entry_exists() {
        let ws = tempfile::tempdir().unwrap();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let agent_root = ws.path().join("agent-a");
        let write_path = agent_root.join(".cargo").join("config.toml");
        let write_path = write_path.to_string_lossy().to_string();
        let body = format!("paths = [\"../.siblings/qontinui-schemas@{sha}/rust\"]\n");
        // The agent root exists in the real flow (the worktrees live in it), and
        // the OS resolves `agent-a/..` only through an existing `agent-a`.
        std::fs::create_dir_all(&agent_root).unwrap();

        assert!(!cargo_override_is_backed(&write_path, &body));
        let crate_dir = ws
            .path()
            .join(".siblings")
            .join(format!("qontinui-schemas@{sha}"))
            .join("rust");
        std::fs::create_dir_all(&crate_dir).unwrap();
        std::fs::write(
            crate_dir
                .parent()
                .unwrap()
                .join(sibling_store::COMPLETE_MARKER),
            "",
        )
        .unwrap();
        // A directory with no Cargo.toml is not a crate cargo can use.
        assert!(!cargo_override_is_backed(&write_path, &body));
        std::fs::write(crate_dir.join("Cargo.toml"), "").unwrap();
        assert!(cargo_override_is_backed(&write_path, &body));
        assert!(!cargo_override_is_backed(&write_path, "paths = ["));

        // Written while backed, then the entry is reaped → the config is taken back.
        std::fs::create_dir_all(agent_root.join(".cargo")).unwrap();
        std::fs::write(&write_path, &body).unwrap();
        assert!(!withdraw_override_if_unbacked(&write_path, &body));
        assert!(Path::new(&write_path).exists());
        std::fs::remove_dir_all(ws.path().join(".siblings")).unwrap();
        assert!(withdraw_override_if_unbacked(&write_path, &body));
        assert!(!Path::new(&write_path).exists());
    }

    #[test]
    fn only_planned_declared_siblings_become_store_sources() {
        let dir = tempfile::tempdir().unwrap();
        let runner = dir.path().join("qontinui-runner");
        let schemas = dir.path().join("qontinui-schemas");
        let canonical: std::collections::HashMap<String, PathBuf> =
            [("qontinui-runner".to_string(), runner.clone())].into();
        let rows = allocated_rows(serde_json::json!([
            {"repo": "qontinui-runner", "branch": "b", "parent_sha": "r",
             "worktree_path": "w", "status": "allocated", "origin": "requested"},
            {"repo": "qontinui/qontinui-schemas", "branch": "b", "parent_sha": "s",
             "worktree_path": "w", "status": "allocated", "origin": "declared_sibling"},
            {"repo": "qontinui-web", "branch": "b", "parent_sha": "w",
             "worktree_path": "w", "status": "allocated", "origin": "declared_sibling"}
        ]));
        let planned = plan_worktree_rows(rows, &canonical, "agent-a", |repo| {
            (repo == "qontinui/qontinui-schemas").then(|| schemas.clone())
        })
        .unwrap();
        assert_eq!(
            sibling_store_sources(&planned),
            vec![(
                "qontinui-schemas".to_string(),
                schemas.clone(),
                "s".to_string()
            )]
        );
    }

    #[test]
    fn a_requested_row_with_a_store_sha_becomes_a_store_source_at_that_sha() {
        let dir = tempfile::tempdir().unwrap();
        let coord = dir.path().join("qontinui-coord");
        let schemas = dir.path().join("qontinui-schemas");
        let canonical: std::collections::HashMap<String, PathBuf> = [
            ("qontinui-coord".to_string(), coord.clone()),
            ("qontinui-schemas".to_string(), schemas.clone()),
        ]
        .into();
        let pin = "b".repeat(40);
        let rows = allocated_rows(serde_json::json!([
            {"repo": "qontinui-coord", "branch": "b", "parent_sha": "c",
             "worktree_path": "w", "status": "allocated", "origin": "requested"},
            {"repo": "qontinui-schemas", "branch": "b", "parent_sha": "s",
             "worktree_path": "w", "status": "allocated", "origin": "requested",
             "sibling_store_sha": pin}
        ]));
        let planned = plan_worktree_rows(rows, &canonical, "agent-a", |_| None).unwrap();
        assert_eq!(
            sibling_store_sources(&planned),
            vec![("qontinui-schemas".to_string(), schemas, pin)]
        );
    }

    #[test]
    fn an_older_coord_row_without_the_field_deserialises_with_none() {
        let rows = allocated_rows(serde_json::json!([
            {"repo": "r", "branch": "b", "parent_sha": "p",
             "worktree_path": "w", "status": "allocated"}
        ]));
        assert_eq!(rows[0].sibling_store_sha, None);
    }

    fn allocated_rows(json: serde_json::Value) -> Vec<CoordAllocatedWorktree> {
        serde_json::from_value(json).unwrap()
    }

    /// Plan `2026-10-01-hub-conflicts-are-prevented-at-intent-time` Phase 1 (C):
    /// coord's `stacked_on` wire shape deserializes, and a row without it (an
    /// older coord, or a main-based row) reads `None`.
    #[test]
    fn a_stacked_row_carries_its_peer_and_a_plain_row_does_not() {
        let rows = allocated_rows(serde_json::json!([
            {"repo": "qontinui-coord", "branch": "b", "parent_sha": "abc123",
             "worktree_path": "w", "status": "allocated",
             "parent_sha_basis": "stacked", "parent_sha_freshness": "fresh",
             "stacked_on": {"repo": "qontinui/qontinui-coord", "pr_number": 42,
                            "head_sha": "abc123", "reason": "overlaps_open_peer_pr"}},
            {"repo": "qontinui-coord", "branch": "c", "parent_sha": "def456",
             "worktree_path": "w2", "status": "allocated"},
        ]));
        assert_eq!(
            rows[0].stacked_on,
            Some(CoordStackedOn {
                repo: "qontinui/qontinui-coord".into(),
                pr_number: 42,
                head_sha: "abc123".into(),
                reason: "overlaps_open_peer_pr".into(),
            })
        );
        assert_eq!(
            rows[0].parent_sha_provenance.parent_sha_basis.as_deref(),
            Some("stacked")
        );
        assert_eq!(rows[1].stacked_on, None);
    }

    #[test]
    fn a_stacked_refspec_is_the_pr_head_and_inconsistent_rows_are_refused() {
        let ok = CoordStackedOn {
            repo: "owner/r".into(),
            pr_number: 7,
            head_sha: "ABC".into(),
            reason: String::new(),
        };
        assert_eq!(
            stacked_parent_refspec(&ok, "r", "abc").as_deref(),
            Ok("refs/pull/7/head")
        );
        let mismatched = CoordStackedOn {
            head_sha: "other".into(),
            ..ok.clone()
        };
        assert!(stacked_parent_refspec(&mismatched, "r", "abc")
            .unwrap_err()
            .contains("disagrees"));
        let other_repo = CoordStackedOn {
            repo: "owner/elsewhere".into(),
            ..ok.clone()
        };
        assert!(stacked_parent_refspec(&other_repo, "r", "abc")
            .unwrap_err()
            .contains("row is for r"));
        for n in [0, -3] {
            let bad = CoordStackedOn {
                pr_number: n,
                ..ok.clone()
            };
            assert!(stacked_parent_refspec(&bad, "r", "abc").is_err(), "pr {n}");
        }
    }

    /// The materializer fetches `refs/pull/<n>/head` for a stacked row, so a
    /// base that is NOT on the default branch is present before `worktree add`;
    /// when the PR ref does not bring the commit in, the allocation fails typed
    /// instead of cutting the branch from anything else. A row with no
    /// `stacked_on` is never fetched for.
    #[test]
    fn a_stacked_base_is_fetched_from_the_pr_ref_or_the_allocation_fails_typed() {
        use std::process::Command;
        let git = |dir: &std::path::Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let (origin, clone) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let o = origin.path();
        git(o, &["init", "-q", "-b", "main"]);
        git(o, &["config", "user.email", "t@example.com"]);
        git(o, &["config", "user.name", "t"]);
        git(o, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let c = clone.path().join("c");
        git(
            clone.path(),
            &["clone", "-q", o.to_str().unwrap(), c.to_str().unwrap()],
        );
        // A peer's PR head: a commit only under refs/pull/9/head, never on main.
        git(o, &["checkout", "-q", "-b", "peer"]);
        git(o, &["commit", "-q", "--allow-empty", "-m", "peer work"]);
        let peer_sha = git(o, &["rev-parse", "HEAD"]);
        git(o, &["update-ref", "refs/pull/9/head", &peer_sha]);
        git(o, &["checkout", "-q", "main"]);
        git(o, &["branch", "-q", "-D", "peer"]);
        let probe = format!("{peer_sha}^{{commit}}");
        assert!(
            run_git_command(&c, &["cat-file", "-e", &probe]).is_err(),
            "fixture: the peer head must start absent from the clone"
        );

        let row = |pr: i64, sha: &str, stacked: bool| -> CoordAllocatedWorktree {
            let mut v = serde_json::json!({
                "repo": "r", "branch": "agent/x", "parent_sha": sha,
                "worktree_path": "w", "status": "allocated"});
            if stacked {
                v["stacked_on"] = serde_json::json!({
                    "repo": "o/r", "pr_number": pr, "head_sha": sha,
                    "reason": "overlaps_open_peer_pr"});
            }
            serde_json::from_value(v).unwrap()
        };

        // Not stacked: a no-op, even for a commit the clone lacks.
        ensure_stacked_parent(&c, &row(9, &peer_sha, false)).expect("plain row is a no-op");
        assert!(run_git_command(&c, &["cat-file", "-e", &probe]).is_err());

        // A PR ref that does not exist: typed failure, nothing fetched.
        match ensure_stacked_parent(&c, &row(10, &peer_sha, true)) {
            Err(AllocateError::StackedParentUnavailable(u)) => {
                assert_eq!(u.pr_number, 10);
                assert_eq!(u.parent_sha, peer_sha);
                assert!(u.detail.contains("refs/pull/10/head"), "{}", u.detail);
            }
            other => panic!("expected StackedParentUnavailable, got {other:?}"),
        }

        // The real PR ref: fetched, present, and `worktree add` can cut it.
        ensure_stacked_parent(&c, &row(9, &peer_sha, true)).expect("stacked base fetched");
        run_git_command(&c, &["cat-file", "-e", &probe]).expect("peer head now present");
        let wt = clone.path().join("wt");
        git(
            &c,
            &[
                "worktree",
                "add",
                "-q",
                wt.to_str().unwrap(),
                "-b",
                "agent/x",
                &peer_sha,
            ],
        );
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), peer_sha);
    }

    #[test]
    fn two_allocations_of_one_repo_claim_two_different_directories() {
        let _amb = crate::test_env::isolated_ambient();
        // The defect: the worktree claim was keyed on the canonical checkout, so
        // a second concurrent session of a repo was `Held` for the first one's
        // whole life. Keyed on the planned target, two allocations (two coord
        // agent ids) never contend.
        let canonical = PathBuf::from("/ws/qontinui-root/qontinui-runner");
        let map: std::collections::HashMap<String, PathBuf> =
            [("qontinui-runner".to_string(), canonical.clone())].into();
        let row = || {
            allocated_rows(serde_json::json!([
                {"repo": "qontinui-runner", "branch": "b", "parent_sha": "p",
                 "worktree_path": "w", "status": "allocated", "origin": "requested"}
            ]))
        };
        let first = plan_worktree_rows(row(), &map, "agent-1", |_| None).unwrap();
        let second = plan_worktree_rows(row(), &map, "agent-2", |_| None).unwrap();
        let key =
            |p: &[PlannedWorktreeRow]| worktree_claim_contexts(p, None)[0].resource_key.clone();
        assert_ne!(key(&first), key(&second));
        assert_eq!(
            key(&first),
            worktree_resource_key(&local_worktree_target(
                &canonical,
                "agent-1",
                "qontinui-runner"
            ))
        );
        assert_ne!(key(&first), worktree_resource_key(&canonical));
    }

    #[test]
    fn a_declared_sibling_is_resolved_or_skipped_never_fatal() {
        let _amb = crate::test_env::isolated_ambient();
        let map: std::collections::HashMap<String, PathBuf> = [(
            "qontinui-runner".to_string(),
            PathBuf::from("/ws/qontinui-root/qontinui-runner"),
        )]
        .into();
        let rows = || {
            allocated_rows(serde_json::json!([
                {"repo": "qontinui-runner", "branch": "b", "parent_sha": "p",
                 "worktree_path": "w", "status": "allocated", "origin": "requested"},
                {"repo": "qontinui-schemas", "branch": "b", "parent_sha": "p",
                 "worktree_path": "w", "status": "allocated", "origin": "declared_sibling"},
                {"repo": "qontinui-web", "branch": "b", "parent_sha": "p",
                 "worktree_path": "w", "status": "allocated", "origin": "declared_sibling"}
            ]))
        };
        // schemas has a checkout here, web does not.
        let resolve = |repo: &str| {
            (repo == "qontinui-schemas")
                .then(|| PathBuf::from("/ws/qontinui-root/qontinui-schemas"))
        };
        let planned = plan_worktree_rows(rows(), &map, "agent-1", resolve).unwrap();
        let repos: Vec<&str> = planned.iter().map(|p| p.row.repo.as_str()).collect();
        assert_eq!(repos, vec!["qontinui-runner", "qontinui-schemas"]);
        // The sibling lands beside the consumer, at the same depth.
        assert_eq!(planned[0].target.parent(), planned[1].target.parent());
    }

    #[test]
    fn a_sibling_is_placed_beside_the_consumer_even_when_its_checkout_lives_elsewhere() {
        let _amb = crate::test_env::isolated_ambient();
        // Consumer checked out OUTSIDE the workspace root, sibling inside it;
        // coord listed the sibling first.
        let map: std::collections::HashMap<String, PathBuf> =
            [("acme/app".to_string(), PathBuf::from("/home/op/acme/app"))].into();
        let rows = allocated_rows(serde_json::json!([
            {"repo": "qontinui-schemas", "branch": "b", "parent_sha": "p",
             "worktree_path": "w", "status": "allocated", "origin": "declared_sibling"},
            {"repo": "acme/app", "branch": "b", "parent_sha": "p",
             "worktree_path": "w", "status": "allocated", "origin": "requested"}
        ]));
        let planned = plan_worktree_rows(rows, &map, "agent-9", |_| {
            Some(PathBuf::from("/ws/qontinui-root/qontinui-schemas"))
        })
        .unwrap();
        assert_eq!(
            planned[0].row.repo, "acme/app",
            "the requested row is the cwd"
        );
        assert_eq!(planned[1].row.repo, "qontinui-schemas");
        assert_eq!(planned[0].target.parent(), planned[1].target.parent());
        assert_eq!(
            planned[1].canonical,
            PathBuf::from("/ws/qontinui-root/qontinui-schemas"),
            "still cut from its own checkout"
        );
    }

    /// Write a checkout fixture: a `.git/config` naming `origin`, which is all
    /// `origin_url` reads (it parses the file, it never runs `git`).
    fn fixture_checkout(dir: &Path, origin: Option<&str>) {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        if let Some(url) = origin {
            std::fs::write(
                dir.join(".git").join("config"),
                format!("[remote \"origin\"]\n\turl = {url}\n"),
            )
            .unwrap();
        }
    }

    /// Post-merge follow-up to qontinui-runner#1563. A build sibling owned by
    /// someone other than `qontinui` is cut ONLY from a checkout verified to be
    /// that repo.
    ///
    /// Drives the REAL `declared_sibling_checkout`, not an injected core: the
    /// regression this guards against is the two arms being wired the wrong way
    /// round at the call site, which an injected-resolver test cannot see.
    #[test]
    fn a_foreign_sibling_is_cut_only_from_a_verified_checkout() {
        let amb = crate::test_env::isolated_ambient();
        let root = amb.root();
        let owner_root = root.parent().unwrap().join("acme").join("backend");

        // The hazard, built for real: the workspace root holds a `backend`
        // checkout of SOMEONE ELSE's repo, which is what the layout rule names
        // and what the old `.git`-exists filter accepted.
        fixture_checkout(
            &root.join("backend"),
            Some("https://github.com/portofino/backend.git"),
        );
        fixture_checkout(&owner_root, Some("https://github.com/other/backend.git"));
        assert_eq!(
            declared_sibling_checkout("acme/backend"),
            None,
            "no checkout on this box is verifiably acme/backend, so the sibling is \
             skipped — never cut from the same-named checkout under the root"
        );

        // Same directory, now actually acme/backend: resolved, and to the
        // owner-root checkout rather than to the layout rule's `<root>/backend`.
        fixture_checkout(&owner_root, Some("git@github.com:acme/backend.git"));
        assert_eq!(declared_sibling_checkout("acme/backend"), Some(owner_root));
    }

    /// The `qontinui/*` and bare-slug arms keep the layout rule untouched — no
    /// settings read, no origin probe. A box that holds a subset of the repos,
    /// or a fork-origin clone, must resolve exactly as it did before #1563.
    ///
    /// The fixture deliberately writes NO `origin`, so this fails the moment
    /// the arms are swapped: strict resolution of a remote-less checkout
    /// returns `None`.
    ///
    /// The bare-slug arm is unverified BY CONVENTION, not by proof: coord emits
    /// `owner/name` on every allocation row, so a bare slug here is one of our
    /// own repo names from a local caller. Nothing in the code enforces that,
    /// which is why it is written down.
    #[test]
    fn a_qontinui_sibling_still_takes_the_layout_rule_unverified() {
        let amb = crate::test_env::isolated_ambient();
        let expected = amb.root().join("qontinui-schemas");
        fixture_checkout(&expected, None);

        for slug in ["qontinui/qontinui-schemas", "qontinui-schemas"] {
            assert_eq!(
                declared_sibling_checkout(slug),
                Some(expected.clone()),
                "{slug} must resolve by the layout rule with no origin probe"
            );
        }

        // Still `None` — not a panic and not the layout path — when the box
        // holds no such checkout: a missing build sibling degrades.
        assert_eq!(declared_sibling_checkout("qontinui/qontinui-absent"), None);
    }

    #[test]
    fn a_requested_row_with_no_checkout_is_still_an_error() {
        let _amb = crate::test_env::isolated_ambient();
        let map = std::collections::HashMap::new();
        let rows = allocated_rows(serde_json::json!([
            {"repo": "qontinui-runner", "branch": "b", "parent_sha": "p",
             "worktree_path": "w", "status": "allocated", "origin": "requested"},
        ]));
        // Even a resolver that would answer must not be consulted for it.
        let err = plan_worktree_rows(rows, &map, "agent-1", |_| Some(PathBuf::from("/x")))
            .err()
            .expect("a requested row with no canonical path fails");
        assert!(err.to_string().contains("missing canonical path"), "{err}");
    }

    #[test]
    fn checkout_shared_branches_rolls_back_on_a_later_failure() {
        use std::process::Command;
        let init = |dir: &std::path::Path| -> String {
            let git = |args: &[&str]| {
                let out = Command::new("git")
                    .args(args)
                    .current_dir(dir)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {args:?}: {out:?}");
                String::from_utf8(out.stdout).unwrap().trim().to_string()
            };
            git(&["init", "-q"]);
            git(&["config", "user.email", "t@example.com"]);
            git(&["config", "user.name", "t"]);
            std::fs::write(dir.join("f"), "x").unwrap();
            git(&["add", "f"]);
            git(&["commit", "-q", "-m", "init"]);
            git(&["rev-parse", "HEAD"])
        };
        let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (p1, p2) = (d1.path().to_path_buf(), d2.path().to_path_buf());
        let (sha1, sha2) = (init(&p1), init(&p2));
        let original = current_ref(&p1).expect("branch");
        // The second canonical checkout is dirty, so its switch is refused.
        std::fs::write(p2.join("wip"), "uncommitted").unwrap();
        let row = |repo: &str, sha: &str| CoordAllocatedWorktree {
            repo: repo.to_string(),
            branch: "agent/sb".to_string(),
            parent_sha: sha.to_string(),
            worktree_path: String::new(),
            status: "allocated".to_string(),
            push_ref: String::new(),
            origin: Some("requested".to_string()),
            sibling_store_sha: None,
            parent_sha_provenance: ParentShaProvenance::default(),
            stacked_on: None,
        };
        let (w1, w2) = (row("r1", &sha1), row("r2", &sha2));

        let err = checkout_shared_branches(&[(&w1, &p1), (&w2, &p2)]).unwrap_err();
        assert!(format!("{err:?}").contains("r2"), "{err:?}");
        // The first checkout was switched, then put back, and the agent branch
        // the call created there is gone (a retry must not reuse it).
        assert_eq!(current_ref(&p1).as_deref(), Some(original.as_str()));
        assert!(
            run_git_command(
                &p1,
                &["rev-parse", "--verify", "--quiet", "refs/heads/agent/sb"]
            )
            .is_err(),
            "rollback must delete the branch it created"
        );
    }

    #[test]
    fn checkout_shared_branches_rollback_keeps_a_branch_that_already_existed() {
        use std::process::Command;
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let init = |dir: &std::path::Path| -> String {
            git(dir, &["init", "-q"]);
            git(dir, &["config", "user.email", "t@example.com"]);
            git(dir, &["config", "user.name", "t"]);
            std::fs::write(dir.join("f"), "x").unwrap();
            git(dir, &["add", "f"]);
            git(dir, &["commit", "-q", "-m", "init"]);
            git(dir, &["rev-parse", "HEAD"])
        };
        let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (p1, p2) = (d1.path().to_path_buf(), d2.path().to_path_buf());
        let (sha1, sha2) = (init(&p1), init(&p2));
        // The agent branch already exists in the first checkout (a re-allocate).
        git(&p1, &["branch", "agent/sb"]);
        let original = current_ref(&p1).expect("branch");
        std::fs::write(p2.join("wip"), "uncommitted").unwrap();
        let row = |repo: &str, sha: &str| CoordAllocatedWorktree {
            repo: repo.to_string(),
            branch: "agent/sb".to_string(),
            parent_sha: sha.to_string(),
            worktree_path: String::new(),
            status: "allocated".to_string(),
            push_ref: String::new(),
            origin: Some("requested".to_string()),
            sibling_store_sha: None,
            parent_sha_provenance: ParentShaProvenance::default(),
            stacked_on: None,
        };
        let (w1, w2) = (row("r1", &sha1), row("r2", &sha2));

        assert!(checkout_shared_branches(&[(&w1, &p1), (&w2, &p2)]).is_err());
        assert_eq!(current_ref(&p1).as_deref(), Some(original.as_str()));
        assert!(
            run_git_command(
                &p1,
                &["rev-parse", "--verify", "--quiet", "refs/heads/agent/sb"]
            )
            .is_ok(),
            "a branch that existed before the call must survive the rollback"
        );
    }

    #[test]
    fn checkout_shared_branch_bails_on_dirty_tree() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let p = path.to_str().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args([&["-C", p], args].concat())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(path.join("a.txt"), b"x").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "c1"]);
        let parent = String::from_utf8(
            Command::new("git")
                .args(["-C", p, "rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let parent = parent.trim();

        // Clean tree on `main`, switching to a NEW branch → allowed.
        assert!(checkout_shared_branch(path, "agent/clean", parent).is_ok());
        // Switch back to main so the next case starts off-target.
        Command::new("git")
            .args(["-C", p, "checkout", "-q", "main"])
            .output()
            .unwrap();

        // Dirty the tree, then attempt a switch to a different branch → bail.
        std::fs::write(path.join("a.txt"), b"dirty").unwrap();
        let err = checkout_shared_branch(path, "agent/dirty", parent).unwrap_err();
        assert!(
            err.contains("uncommitted changes"),
            "expected dirty bail, got: {err}"
        );

        // Carve-out: already ON the target branch + dirty → no switch, allowed.
        git(&["checkout", "-q", "-b", "agent/oncurrent"]);
        std::fs::write(path.join("a.txt"), b"still dirty").unwrap();
        assert!(
            checkout_shared_branch(path, "agent/oncurrent", parent).is_ok(),
            "same-branch re-checkout must not bail on dirty"
        );
    }

    /// Edge 9171555e: an untracked file hidden by `status.showUntrackedFiles=no`
    /// must still stop a shared-branch switch of the canonical checkout.
    #[test]
    fn checkout_shared_branch_bails_on_an_untracked_file_hidden_by_show_untracked_no() {
        let repo = dirty::repo_with_hidden_untracked_file();
        let parent = run_git_command(repo.path(), &["rev-parse", "HEAD"]).unwrap();
        let err = checkout_shared_branch(repo.path(), "agent/hidden", parent.trim()).unwrap_err();
        assert!(
            err.contains("uncommitted changes"),
            "expected dirty bail, got: {err}"
        );
        assert_eq!(
            run_git_command(repo.path(), &["symbolic-ref", "--short", "HEAD"])
                .unwrap()
                .trim(),
            "main",
            "the refused switch must leave the checkout where it was"
        );
    }

    // ----- Ξ_Worktree Phase 7.5b: canonical_checkout lease ---------------

    #[test]
    fn canonical_checkout_for_repo_builds_repo_scoped_lease_ctx() {
        // The resource_key MUST be the verbatim `repo:<repo>` form coord's P3
        // probe (`load_canonical_lease_claim`) looks up — coord's
        // `normalize_resource_key` is a PASS-THROUGH for non-Worktree kinds, so
        // NO path canonicalization is applied. A drift here = a lease the probe
        // never sees → no serialization → the exact race 7.5b closes.
        let ctx = ClaimSpawnContext::canonical_checkout_for_repo(
            "qontinui-coord",
            Some("shared-branch on coord"),
        );
        assert_eq!(ctx.kind, "canonical_checkout");
        assert_eq!(ctx.resource_key, "repo:qontinui-coord");
        assert_eq!(ctx.intent.as_deref(), Some("shared-branch on coord"));
        assert!(ctx.plan_id.is_none());
        assert!(ctx.phase.is_none());
        // Kind wire-name + TTL match coord's enum (claims.rs:183 / 302).
        assert_eq!(default_ttl_seconds_for(ctx.kind), 300);
    }

    #[test]
    fn shared_branch_acquires_canonical_checkout_lease() {
        // A SharedBranch honor acquires one canonical_checkout claim per repo
        // with the correct kind + resource_key, and the lease lands in the
        // release-tracked collection (`active_claims`) so it RELEASES on the
        // existing session-end drain. Models the production per-repo acquire
        // loop over an all-success outcome set.
        let session = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        let outcomes: Vec<Result<ActiveClaim, AllocateError>> = ["qontinui-coord", "qontinui-web"]
            .iter()
            .map(|repo| {
                let ctx = ClaimSpawnContext::canonical_checkout_for_repo(repo, Some("sb"));
                Ok(ActiveClaim {
                    kind: ctx.kind.to_string(),
                    resource_key: ctx.resource_key,
                    ttl_seconds: default_ttl_seconds_for(ctx.kind),
                    agent_session_id: Some(session),
                    repo_path: None,
                })
            })
            .collect();

        match plan_canonical_leases(outcomes) {
            CanonicalLeasePlan::Proceed { acquired } => {
                // One lease per repo, all in the release-tracked collection.
                assert_eq!(acquired.len(), 2);
                assert!(acquired
                    .iter()
                    .all(|c| c.kind == "canonical_checkout" && c.ttl_seconds == 300));
                assert_eq!(acquired[0].resource_key, "repo:qontinui-coord");
                assert_eq!(acquired[1].resource_key, "repo:qontinui-web");
                // The same vec the session-end release path drains.
                assert!(acquired.iter().all(|c| c.agent_session_id == Some(session)));
            }
            CanonicalLeasePlan::Bail { .. } => panic!("expected Proceed on all-Ok outcomes"),
        }
    }

    #[test]
    fn shared_branch_bails_when_canonical_lease_held() {
        // When a peer holds the canonical_checkout lease for a repo, the honor
        // bails with an AllocateError and releases any partial leases acquired
        // for the earlier repos (so a partial acquire never strands a held
        // canonical tree). Models the production unwind-on-`Held`.
        let session = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap();
        let first_ctx = ClaimSpawnContext::canonical_checkout_for_repo("qontinui-coord", None);
        let first = ActiveClaim {
            kind: first_ctx.kind.to_string(),
            resource_key: first_ctx.resource_key,
            ttl_seconds: default_ttl_seconds_for(first_ctx.kind),
            agent_session_id: Some(session),
            repo_path: None,
        };
        let conflict = ClaimConflict {
            kind: "canonical_checkout".to_string(),
            resource_key: "repo:qontinui-web".to_string(),
            current_holder: "machine-b:session-x".to_string(),
            intent: None,
        };
        // First repo acquires; second is Held by a peer.
        let outcomes: Vec<Result<ActiveClaim, AllocateError>> =
            vec![Ok(first), Err(AllocateError::ClaimConflict(conflict))];

        match plan_canonical_leases(outcomes) {
            CanonicalLeasePlan::Bail { to_release, error } => {
                // The earlier-acquired lease is handed back for release.
                assert_eq!(to_release.len(), 1);
                assert_eq!(to_release[0].kind, "canonical_checkout");
                assert_eq!(to_release[0].resource_key, "repo:qontinui-coord");
                // Bails with a typed ClaimConflict naming the held repo.
                match error {
                    AllocateError::ClaimConflict(c) => {
                        assert_eq!(c.resource_key, "repo:qontinui-web");
                        assert_eq!(c.current_holder, "machine-b:session-x");
                    }
                    other => panic!("expected ClaimConflict, got {other:?}"),
                }
            }
            CanonicalLeasePlan::Proceed { .. } => panic!("expected Bail when a lease is Held"),
        }
    }

    /// D2 of plan
    /// `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`:
    /// `/agents/allocate` is bounded. The REAL allocate is driven against a
    /// listener that takes the connection and never answers. It must fail after
    /// `ALLOCATE_REQUEST_TIMEOUT` (3 s under test), with the timeout named in the
    /// error, rather than hold its caller indefinitely. On 2026-10-27 the
    /// continuation coord POSTs failed 32 to 39 minutes after dispatch.
    ///
    /// Driven with NO retry budget, the arm that used to send with no timeout
    /// (interactive and worker allocates). A budgeted caller — the gate
    /// continuation — is bounded per attempt by the SAME bound, capped by its
    /// remaining budget (`min(ALLOCATE_REQUEST_TIMEOUT, remaining)`, plan
    /// `2026-11-26-allocate-under-a-continuation-burst-sends-isolated-continuations-to-the-shared-workspace-root`
    /// D3), and no longer by `acquire_retry`'s `PER_ATTEMPT_TIMEOUT`, which
    /// stays the bound of the claims alone.
    ///
    /// Mutation check: in `post_allocate_once`, pass `timeout` (not
    /// `Some(bound)`) to `with_optional_timeout`. Then the allocate is still
    /// waiting when the test's own 30 s bound fires, and this test fails.
    #[tokio::test]
    async fn allocate_times_out_against_a_coord_that_never_answers() {
        assert_eq!(ALLOCATE_REQUEST_TIMEOUT, Duration::from_secs(3));
        let _amb = crate::test_env::isolated_ambient();
        // Bound and never accepted: the OS completes the handshake into the
        // backlog, takes the request bytes, and no response ever comes.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let repos = vec![RepoRequest {
            repo: "qontinui-runner".to_string(),
            parent_sha: None,
        }];
        let canonical: std::collections::HashMap<String, PathBuf> = [(
            "qontinui-runner".to_string(),
            PathBuf::from("D:/allocate-timeout-test/qontinui-runner"),
        )]
        .into();

        let started = std::time::Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(30),
            allocate_and_materialize_with_claim(
                &base,
                &uuid::Uuid::nil(),
                None,
                &repos,
                None,
                None,
                &canonical,
                None,
                None,
                None,
                SharedBranchPolicy::Honor,
                &[],
                None,
                acquire_retry::RetryDeadline::none(),
            ),
        )
        .await
        .expect("the allocate was still waiting after 30 s: /agents/allocate has no timeout");
        let elapsed = started.elapsed();
        drop(listener);

        let msg = match out {
            Err(AllocateError::Other(msg)) => msg,
            Err(other) => panic!("expected AllocateError::Other, got {other:?}"),
            Ok(_) => panic!("a coord that never answered produced an allocation"),
        };
        assert!(
            msg.starts_with(&format!(
                "POST {base}/agents/allocate: timed out after 3s: "
            )),
            "{msg}"
        );
        assert!(
            elapsed >= Duration::from_millis(2_500) && elapsed < Duration::from_secs(20),
            "the allocate gave up after {elapsed:?}, not at its 3 s bound"
        );
    }

    /// The production bound stays above what coord's own git work can take: at
    /// 10 s, one slow `ls-tree` on coord's side would send a continuation to the
    /// fallback cwd with no isolation. The literal is built here so this test
    /// cannot match its own source.
    #[test]
    fn the_production_allocate_bound_leaves_room_for_coords_git_work() {
        let declared = format!(
            "const ALLOCATE_REQUEST_TIMEOUT: Duration = Duration::from_secs({});",
            60 + 20
        );
        assert!(
            include_str!("mod.rs").contains(&declared),
            "the production allocate bound moved: expected `{declared}`"
        );
    }
}
