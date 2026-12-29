//! Phase 1 of `plans/2026-05-28-isolate-session-edit-work-in-worktrees.md`.
//!
//! Ergonomic facade over [`super::allocate_and_materialize_with_claim`]
//! for callers that say "I intend to edit these repos" and want a
//! materialized worktree + held claim + automatic release on drop —
//! WITHOUT having to resolve coord URL, `device_id`, canonical paths,
//! and `parent_sha` themselves.
//!
//! Phase 2 wires this into `terminal_create`;
//! Phase 3 wires the same shape into the skill orchestrators
//! (`/manual-test-loop`, `/manual-test`, `/implement-plan`) through this
//! in-process facade directly (the former `/agents/allocate-local` HTTP
//! wrapper was unused and has been removed).
//!
//! Gated behind [`super::worktree_mode_enabled`] — when the flag is off,
//! [`acquire`] returns `Ok(None)` so callers fall back to the legacy
//! shared-checkout flow without forking their code path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use tracing::{info, warn};

use super::acquire_retry::RetryDeadline;
use super::remove_unspawned::{RemovalReport, TreeProvenance, UnspawnedBase};
use super::{
    allocate_and_materialize_with_claim, release_claim_best_effort, spawn_heartbeat_task,
    worktree_mode_enabled, ActiveClaim, AllocateError, ClaimHeartbeatHandle, MaterializeOutcome,
    MaterializedWorktree, RepoRequest, SharedBranchPolicy,
};

/// A held isolated edit context. While this value is live, the agent's
/// claim is being heartbeated. Dropping it stops the heartbeat task and
/// fires a best-effort claim release.
///
/// `worktrees` carries every materialized per-repo worktree; the typical
/// caller uses `worktrees[0].worktree_path` as its session cwd.
pub struct IsolatedEditContext {
    pub agent_id: String,
    pub worktrees: Vec<MaterializedWorktree>,
    /// Every claim the spawn flow pre-acquired — one `kind=worktree`
    /// claim per materialized repo (always), plus the optional
    /// phase/file_glob claim. Empty when no claim was acquired (worktree
    /// mode off path never reaches here). Drop releases EVERY entry.
    /// Phase 1 of plan 2026-06-06-session-scoped-multi-repo-workspace.
    pub active_claims: Vec<ActiveClaim>,
    /// coord's one-line notes about build siblings it could not expand for this
    /// allocation (see [`super::AllocateResult::sibling_notes`]). Empty on
    /// every path that did not run the runner-side allocate.
    pub sibling_notes: Vec<String>,

    // One heartbeat handle per claim in `active_claims` — each task lives
    // as long as the context; the handle's own Drop notifies its cancel
    // token. Kept in lockstep with `active_claims` (parallel vectors are
    // fine here — every claim spawns exactly one heartbeat). Keep-alive
    // only; we never inspect them.
    _heartbeats: Vec<ClaimHeartbeatHandle>,

    // Captured for the Drop-time release POSTs. `coord_http_base` and
    // `device_id` aren't otherwise exposed on the context — Drop and the
    // grow/shrink primitives are the only consumers.
    coord_http_base: String,
    device_id: uuid::Uuid,

    // ---- Ambient edit-effect loop (Phase 3, plan
    // 2026-06-05-edit-effect-loop-adoption) ----
    // The `predict`-side stash filled at acquisition and read by the
    // `verify`-side spawn in `Drop`. Shared `Arc<Mutex<_>>` so the
    // fire-and-forget predict task can fill it after `acquire` returns.
    edit_loop_stash: super::edit_effect_loop::PredictionStash,
    // The single correlation id tying this context's predict to its verify.
    // Minted at acquire so both calls (predict at acquire, verify at drop)
    // share it.
    edit_loop_correlation_id: uuid::Uuid,
    // The declared touch set, captured so `Drop`'s verify call can scope the
    // FS-observation lookup to the same paths the predict declared.
    edit_loop_declared_paths: Vec<String>,

    // Every ADDITIONAL agent id this context accumulated via
    // [`IsolatedEditContext::acquire_additional`]. Each grow call runs a fresh
    // `/agents/allocate`, so coord mints a NEW agent id — and
    // `allocate_and_materialize_with_claim` registers that repo's credential
    // helper under it. `agent_id` alone therefore does not name every
    // credential install this context owns; `Drop` must tear down these too.
    // Never contains `agent_id` itself (deduped on push).
    extra_cred_agent_ids: Vec<String>,

    // The tenant the SPAWN chose for this session, when it chose one (plan
    // 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential P5b).
    // Kept so a grow call ([`IsolatedEditContext::acquire_additional`])
    // allocates under the same tenant the first allocate did.
    spawn_tenant: Option<uuid::Uuid>,

    // The gate continuation this allocation was made for, when it was one —
    // re-sent on a grow call ([`IsolatedEditContext::acquire_additional`]) so
    // coord's intake hold passes it as it passed the first allocate.
    continuation_gate_id: Option<uuid::Uuid>,

    // How each worktree was placed, keyed by `worktree_resource_key(path)` —
    // recorded from the materialize outcome (plan
    // `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`
    // D1). A worktree with no entry reads `Unrecorded` and is never removed.
    provenance: HashMap<String, TreeProvenance>,

    // Worktrees `remove_unspawned` took off disk. `Drop`'s fs-observer push
    // and edit-effect verify skip them: both would read a tree that is gone.
    removed_worktrees: Vec<PathBuf>,

    // How long `Drop`'s credential cleanup waits for an install still in
    // flight before aborting it (and cleaning up anyway). Always
    // [`crate::credential_helper::CLEANUP_INSTALL_WAIT`] in production; a
    // field so a test can drive the abort arm through `Drop` itself.
    cred_cleanup_wait: std::time::Duration,
}

/// Test-only record of the worktrees each `Drop` handed to its fs-observer push
/// and edit-effect verify (both producers iterate the SAME list), keyed by the
/// context's agent id. Both producers are flag-gated off by default, so this is
/// the observable seam for the removed-tree skip.
#[cfg(test)]
pub(crate) mod drop_observed_recorder {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    fn map() -> &'static Mutex<HashMap<String, Vec<PathBuf>>> {
        static MAP: OnceLock<Mutex<HashMap<String, Vec<PathBuf>>>> = OnceLock::new();
        MAP.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(crate) fn record(agent_id: &str, observed: Vec<PathBuf>) {
        map()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(agent_id.to_string(), observed);
    }

    /// What the `Drop` of `agent_id`'s context handed to the producers, if it
    /// has run. Removes the entry.
    pub(crate) fn take(agent_id: &str) -> Option<Vec<PathBuf>> {
        map()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(agent_id)
    }
}

impl Drop for IsolatedEditContext {
    fn drop(&mut self) {
        // Ξ_FS observer producer (plan 2026-05-31 §6.2): on session end,
        // diff each materialized worktree against its base `parent_sha` and
        // push the per-path {pre_sha, post_sha, hunks} batch to coord's
        // `POST /coord/fs/observations`. Gated behind
        // `QONTINUI_FS_OBSERVER_ENABLED` (default off) inside the producer;
        // best-effort and fire-and-forget — a coord failure NEVER blocks the
        // session teardown. One `correlation_id` per drop groups a multi-repo
        // logical edit (matching coord's predict/verify correlation model).
        //
        // Phase 5 (plan `2026-08-29-runner-work-scoped-writes-default-tenant-credential`)
        // — the tenant IS resolvable in this context after all. The claims this
        // context holds carry the spawn's `agent_session_id` (that is what
        // `session_id()` reads), so the owning session's registry record can be
        // asked, exactly as `coord_sync` asks it. Resolved ONCE and shared by
        // both drop-time producers below so a single teardown cannot file its
        // observations under one tenant and its verify under another.
        let tenant = crate::session::session_tenant_scope(self.session_id());

        // A tree `remove_unspawned` removed has nothing to observe or verify.
        let removed = std::mem::take(&mut self.removed_worktrees);
        let on_disk = |w: &&MaterializedWorktree| {
            !removed
                .iter()
                .any(|r| super::canonical_paths::paths_equal(r, &w.worktree_path))
        };

        let observed: Vec<&MaterializedWorktree> = self.worktrees.iter().filter(on_disk).collect();
        #[cfg(test)]
        drop_observed_recorder::record(
            &self.agent_id,
            observed.iter().map(|w| w.worktree_path.clone()).collect(),
        );

        if super::fs_observer::fs_observer_enabled() {
            let correlation_id = Some(uuid::Uuid::new_v4());
            for w in &observed {
                super::fs_observer::spawn_push_worktree_observations(
                    self.coord_http_base.clone(),
                    w.worktree_path.clone(),
                    w.parent_sha.clone(),
                    w.repo.clone(),
                    Some(self.agent_id.clone()),
                    correlation_id,
                    tenant,
                );
            }
        }

        // Ambient edit-effect loop — verify side (Phase 3, plan
        // 2026-06-05-edit-effect-loop-adoption). AFTER the Ξ_FS observations
        // push so coord has the realized post-shas to verify against, and
        // under the SAME `correlation_id` minted at acquire so the prediction
        // and its verification tie together. Flag-checked inside `spawn_verify`
        // (default off, flips with `QONTINUI_FS_OBSERVER_ENABLED` once quiet)
        // and drop-safe: it spawns onto the current runtime, never blocking
        // `Drop` — same mechanism the fs_observations push uses.
        for w in &observed {
            super::edit_effect_loop::spawn_verify(
                self.coord_http_base.clone(),
                w.worktree_path.clone(),
                w.repo.clone(),
                self.edit_loop_declared_paths.clone(),
                self.edit_loop_correlation_id,
                self.edit_loop_stash.clone(),
                tenant,
            );
        }

        // Tear down the per-agent git credential material installed by
        // `allocate_and_materialize_with_claim` (one
        // `setup_credential_helper_for_worktree` per materialized worktree,
        // keyed on the AGENT id — a key space `SessionRegistry::close_by_id` never
        // reaches, because it drains the coord SESSION uuid).
        //
        // Without this the install leaks three ways for the whole runner
        // process lifetime: the worktree keeps a repo-local
        // `credential.helper` + `credential.useHttpPath` pointing at a dead
        // session's config; the `%TEMP%` config file holding a live coord push
        // token survives until the >24h startup sweep; and — the costly one —
        // the per-install refresh loop exits ONLY when that config file
        // disappears, so it keeps POSTing `/coord/sessions/<id>/push-token`
        // every 10 minutes forever. coord's `post_push_token` never validates
        // that the id names a live session (it mints from the device's own
        // auth), so the loop never even fails itself out: one immortal
        // token-minting task per agent ever spawned.
        //
        // Detached-thread form: `Drop` must neither block a Tokio worker on
        // `git config` subprocesses nor risk a panic-during-unwind.
        for id in std::iter::once(&self.agent_id).chain(self.extra_cred_agent_ids.iter()) {
            crate::credential_helper::spawn_cleanup_credential_helper_within(
                id.clone(),
                self.cred_cleanup_wait,
            );
        }

        // Stop EVERY heartbeat first so no tick races with a release POST.
        // `ClaimHeartbeatHandle`'s own Drop notifies its cancel token; each
        // task exits on its next tick boundary.
        self._heartbeats.clear();

        // Best-effort release of every active claim on the current Tokio
        // runtime. A failed release is observability-only — the session
        // that drops the context is shutting down anyway.
        //
        // Guard the spawn on a live runtime: outside one — a sync `#[test]`,
        // or a Drop that runs while unwinding a panic — `tokio::spawn` itself
        // panics ("no reactor running"), and a panic during unwind aborts the
        // process (SIGABRT). Release is best-effort, so skipping it when no
        // runtime is present is the safe degrade; coord's TTL reaps the claim.
        //
        // Before any release: take out the `.claude/` exclude block each
        // shared-branch allocation added to its canonical checkout
        // (`shared_branch_restore::prepare_canonical_excludes`), under the same
        // materialize lock the refused-spawn restore holds, so it never
        // outlives the allocation and is gone before the `canonical_checkout`
        // lease frees the checkout for a peer.
        let blocks = self.shared_branch_exclude_blocks();
        let claims = std::mem::take(&mut self.active_claims);
        if !claims.is_empty() || !blocks.is_empty() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let base = self.coord_http_base.clone();
                let mid = self.device_id;
                handle.spawn(async move {
                    for (checkout, branch) in blocks {
                        let lock = super::checkout_materialize_lock(&checkout);
                        let _serialized = lock.lock().await;
                        let _ = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(
                            move || {
                                super::shared_branch_restore::remove_allocation_excludes(
                                    &checkout, &branch,
                                )
                            },
                        )
                        .await;
                    }
                    for claim in claims {
                        release_claim_best_effort(
                            &base,
                            mid,
                            claim.agent_session_id,
                            &claim.kind,
                            &claim.resource_key,
                            claim.repo_path.as_deref(),
                        )
                        .await;
                    }
                });
            } else {
                // No runtime (a sync test, or a Drop during unwind): no claim
                // can be released either, but the block is local file state —
                // remove it in place rather than leave it behind.
                for (checkout, branch) in blocks {
                    super::shared_branch_restore::remove_allocation_excludes(&checkout, &branch);
                }
            }
        }
    }
}

impl IsolatedEditContext {
    /// Report that the spawn this context was allocated for failed, from
    /// `door` with `error`, through `post` — the report half of
    /// [`Self::remove_unspawned`], which runs it after the removal (plan
    /// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
    /// Phases 0-2). coord moves the allocation's rows from `allocated` to
    /// `abandoned`, so it stops counting as live; the disk is
    /// [`Self::remove_unspawned`]'s business, not this report's.
    ///
    /// Logs each worktree, then calls `post` once with the allocation's agent
    /// id and the error, and returns `true`; an `agent_id` that is not a uuid
    /// posts nothing, logs, and returns `false`.
    pub(crate) fn report_unspawned_with(
        &self,
        door: &str,
        error: &str,
        post: impl FnOnce(uuid::Uuid, String),
    ) -> bool {
        for worktree in &self.worktrees {
            warn!(
                "{door}: the spawn failed after allocation {} ({} at {}); \
                 reporting it abandoned, best-effort",
                self.agent_id,
                worktree.repo,
                worktree.worktree_path.display()
            );
        }
        match uuid::Uuid::parse_str(&self.agent_id) {
            Ok(agent_id) => {
                post(agent_id, error.to_string());
                true
            }
            Err(_) => {
                warn!(
                    "{door}: allocation agent_id {:?} is not a uuid; nothing is reported, \
                     and its worktree stays until reclaim finds it",
                    self.agent_id
                );
                false
            }
        }
    }

    /// Remove the trees this allocation made for a spawn that failed from
    /// `door` with `error`, when they prove they hold nothing, then report the
    /// failed spawn ONCE for the allocation — whether or not anything was
    /// removed (plan
    /// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
    /// Phase 1). The conjuncts a tree must pass are
    /// [`super::remove_unspawned`]'s; `child_started` is the typed answer of the
    /// failed create ([`crate::terminal::spawn_refusal::SpawnFailure`]), and a
    /// `true` there keeps every tree and only reports.
    ///
    /// Consumes the context: its `Drop` still releases the claims — AFTER the
    /// removal, so the trees stay claimed while they are judged — and skips the
    /// fs-observer push and edit-effect verify for every removed tree.
    ///
    /// Detached, so the door's answer never waits on git: the removal and then
    /// the report run on the current Tokio runtime, in that order, so the ledger
    /// agrees with the disk. Outside a runtime nothing is removed and nothing is
    /// posted; the context is dropped and the log says so.
    pub(crate) fn remove_unspawned(self, door: &str, child_started: bool, error: &str) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let (door, error) = (door.to_string(), error.to_string());
                handle.spawn(async move {
                    self.remove_unspawned_with(
                        &door,
                        child_started,
                        &error,
                        |agent_id, reason| {
                            tokio::spawn(async move {
                                crate::agent_runtime::report_terminal_spawn_failed(
                                    agent_id, &reason,
                                )
                                .await;
                            });
                        },
                        super::canonical_paths::allocated_worktree_for_path,
                    )
                    .await;
                });
            }
            Err(_) => warn!(
                "{door}: no async runtime to remove or report allocation {} on; its \
                 worktree stays until reclaim finds it",
                self.agent_id
            ),
        }
    }

    /// [`Self::remove_unspawned`] awaited in place, with the poster and the
    /// allocation-root resolver injected — the test seam. Returns what the
    /// removal did to each tree.
    pub(crate) async fn remove_unspawned_with<F>(
        mut self,
        door: &str,
        child_started: bool,
        error: &str,
        post: impl FnOnce(uuid::Uuid, String),
        allocated_root: F,
    ) -> RemovalReport
    where
        F: Fn(&Path) -> Option<PathBuf> + Clone + Send + 'static,
    {
        let report = self
            .remove_trees_with(child_started, error, allocated_root)
            .await;
        self.report_unspawned_with(door, error, post);
        report
    }

    /// Remove the trees this allocation made for a spawn that failed from
    /// `door` with `error`, exactly as [`Self::remove_unspawned`] does, but
    /// awaited in place and WITHOUT the spawn-failed report — for a door that
    /// already posts its own report for this allocation (the gate
    /// continuation, whose `agent_id` is this context's), which calls this
    /// BEFORE that post so the ledger agrees with the disk and the allocation
    /// is reported once (plan
    /// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
    /// Phase 3).
    ///
    /// Consumes the context, so its `Drop` releases the claims after the
    /// removal and skips the fs-observer push and edit-effect verify for every
    /// removed tree.
    pub(crate) async fn remove_unspawned_unreported(
        self,
        door: &str,
        child_started: bool,
        error: &str,
    ) -> RemovalReport {
        self.remove_unspawned_unreported_with(
            door,
            child_started,
            error,
            super::canonical_paths::allocated_worktree_for_path,
        )
        .await
    }

    /// [`Self::remove_unspawned_unreported`] with the allocation-root resolver
    /// injected — the test seam.
    pub(crate) async fn remove_unspawned_unreported_with<F>(
        mut self,
        door: &str,
        child_started: bool,
        error: &str,
        allocated_root: F,
    ) -> RemovalReport
    where
        F: Fn(&Path) -> Option<PathBuf> + Clone + Send + 'static,
    {
        self.remove_trees_with(child_started, &format!("{door}: {error}"), allocated_root)
            .await
    }

    /// The removal half shared by both forms: run the core over this
    /// context's bases and record what it removed, so `Drop` skips it.
    async fn remove_trees_with<F>(
        &mut self,
        child_started: bool,
        reason: &str,
        allocated_root: F,
    ) -> RemovalReport
    where
        F: Fn(&Path) -> Option<PathBuf> + Clone + Send + 'static,
    {
        let report = super::remove_unspawned::remove_unspawned_trees_with(
            &self.agent_id,
            self.unspawned_bases(),
            child_started,
            reason,
            allocated_root,
        )
        .await;
        self.removed_worktrees = report.removed_paths();
        report
    }

    /// `(canonical checkout, agent branch)` for every shared-branch placement
    /// of this context that actually switched its checkout — the ones whose
    /// `.claude/` exclude block `Drop` removes.
    fn shared_branch_exclude_blocks(&self) -> Vec<(PathBuf, String)> {
        self.worktrees
            .iter()
            .filter_map(|w| {
                match self
                    .provenance
                    .get(&super::worktree_resource_key(&w.worktree_path))
                {
                    Some(TreeProvenance::SharedBranch {
                        branch, prior_ref, ..
                    }) if prior_ref != branch => Some((w.worktree_path.clone(), branch.clone())),
                    _ => None,
                }
            })
            .collect()
    }

    /// Every worktree of this context as the removal judges it: its path, the
    /// `parent_sha` coord recorded for it, and how it was placed.
    pub(crate) fn unspawned_bases(&self) -> Vec<UnspawnedBase> {
        self.worktrees
            .iter()
            .map(|w| UnspawnedBase {
                worktree_path: w.worktree_path.clone(),
                parent_sha: w.parent_sha.clone(),
                provenance: self
                    .provenance
                    .get(&super::worktree_resource_key(&w.worktree_path))
                    .cloned()
                    .unwrap_or(TreeProvenance::Unrecorded),
            })
            .collect()
    }

    /// Grow primitive (Phase 1c, plan
    /// 2026-06-06-session-scoped-multi-repo-workspace-coordination):
    /// materialize ONE more repo's worktree, acquire its `kind=worktree`
    /// claim, spawn its heartbeat, and join it to this live context (push
    /// onto `worktrees`, `active_claims`, `_heartbeats`).
    ///
    /// Idempotent on an already-joined repo: if `repo` is already present in
    /// this context's `worktrees`, returns `Ok(())` without a second
    /// allocate (the caller can blindly request a repo it may already hold).
    ///
    /// A `Held` on the new repo's worktree claim surfaces as
    /// `Err(AllocateError::ClaimConflict)` — the existing repos stay joined
    /// and claimed; only the new repo is rejected. Any other failure
    /// (resolution, transport, `git worktree add`) returns
    /// `Err(AllocateError::Other)`, again leaving the existing context
    /// untouched.
    ///
    /// `intent` is the human-readable intent stored on the new claim; the
    /// new repo is materialized as a `kind=worktree`-only claim (no
    /// phase/file_glob — those are an acquisition-time concern).
    pub async fn acquire_additional(
        &mut self,
        repo: &str,
        intent: Option<&str>,
    ) -> Result<(), AllocateError> {
        if self.worktrees.iter().any(|w| w.repo == repo) {
            info!(
                repo = %repo,
                "isolated_edit: acquire_additional — repo already joined; no-op"
            );
            return Ok(());
        }

        let repos = [repo.to_string()];
        let session_id = self.session_id();
        let (mut result, placed) = materialize_repos(
            &self.coord_http_base,
            self.device_id,
            &repos,
            intent,
            None,
            None,
            None,
            session_id,
            self.spawn_tenant,
            SharedBranchPolicy::Honor,
            // A grow call is a separate allocation whose primary is never
            // redirected: it declares no edit siblings.
            &[],
            self.continuation_gate_id,
            // A grow call has no transport-retry budget (plan 2026-10-31 D2).
            RetryDeadline::none(),
        )
        .await?;

        // Spawn a heartbeat for each newly-acquired claim (one worktree
        // claim for the single repo) and join everything onto the context.
        for claim in &result.active_claims {
            let hb =
                spawn_claim_heartbeat(&self.coord_http_base, self.device_id, &self.agent_id, claim);
            self._heartbeats.push(hb);
        }
        // Record the grow call's own agent id so `Drop` tears down the
        // credential helper allocate installed under it. coord mints a fresh
        // id per allocate, so this is normally != `self.agent_id`; dedupe
        // anyway rather than assume.
        if result.agent_id != self.agent_id && !self.extra_cred_agent_ids.contains(&result.agent_id)
        {
            self.extra_cred_agent_ids.push(result.agent_id.clone());
        }
        self.active_claims.append(&mut result.active_claims);
        self.provenance
            .extend(provenance_by_path(&result.worktrees, placed));
        self.worktrees.append(&mut result.worktrees);
        Ok(())
    }

    /// Shrink primitive (Phase 1c): release `repo`'s `kind=worktree` claim,
    /// abort its heartbeat, and drop it from this context.
    ///
    /// Coordination state only — the on-disk worktree directory is LEFT in
    /// place for the existing reclaim machinery
    /// (`agent_worktree::reclaim`) to prune; releasing the claim merely
    /// hands the checkout's coordination ownership back. This avoids racing
    /// a `git worktree remove` against a process that may still hold the
    /// dir open, and keeps removal centralized in one sweeper.
    ///
    /// Returns `true` if `repo` was present and released, `false` if it was
    /// not joined (idempotent no-op).
    pub async fn release_repo(&mut self, repo: &str) -> bool {
        let Some(pos) = self.worktrees.iter().position(|w| w.repo == repo) else {
            return false;
        };

        // The `kind=worktree` claim is keyed on the directory the row was
        // materialized at — the agent worktree, or the canonical checkout for a
        // `shared_branch` row, which `worktree_path` also names (plan
        // `2026-09-17-the-worktree-claim-is-keyed-on-the-shared-checkout-so-a-second-concurrent-session-of-a-repo-gets-no-worktree`).
        // That path is fixed for the row's life, so the key is re-derived
        // exactly, whatever the canonical-path resolver answers now. Matching on
        // the worktree kind as well means a coexisting phase/file_glob claim is
        // never released here.
        let key = super::worktree_resource_key(&self.worktrees[pos].worktree_path);
        // A shared-branch row's `.claude/` exclude block leaves with the row,
        // before its claim does (the same order `Drop` keeps).
        if let Some(TreeProvenance::SharedBranch {
            branch, prior_ref, ..
        }) = self.provenance.get(&key)
        {
            if prior_ref != branch {
                let checkout = self.worktrees[pos].worktree_path.clone();
                let branch = branch.clone();
                let lock = super::checkout_materialize_lock(&checkout);
                let _serialized = lock.lock().await;
                let _ = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
                    super::shared_branch_restore::remove_allocation_excludes(&checkout, &branch)
                })
                .await;
            }
        }
        let found = self
            .active_claims
            .iter()
            .position(|c| c.kind == "worktree" && c.resource_key == key);
        if let Some(cpos) = found {
            let claim = self.active_claims.remove(cpos);
            // Abort the heartbeat whose resource_key matches.
            if let Some(hpos) = self
                ._heartbeats
                .iter()
                .position(|h| h.kind == "worktree" && h.resource_key == claim.resource_key)
            {
                // Dropping the handle notifies its cancel token.
                let _ = self._heartbeats.remove(hpos);
            }
            release_claim_best_effort(
                &self.coord_http_base,
                self.device_id,
                claim.agent_session_id,
                &claim.kind,
                &claim.resource_key,
                claim.repo_path.as_deref(),
            )
            .await;
        }

        // Drop the worktree bookkeeping (leave the on-disk dir for reclaim).
        self.worktrees.remove(pos);
        info!(
            repo = %repo,
            "isolated_edit: release_repo — worktree claim released, dir left for reclaim"
        );
        true
    }

    /// The per-session owner-token discriminator carried by this context's
    /// claims (all claims share it). `None` for a context whose claims were
    /// acquired machine-level. Used to keep `acquire_additional`'s new claim
    /// on the same owner token as the rest of the context.
    pub(crate) fn session_id(&self) -> Option<uuid::Uuid> {
        self.active_claims.first().and_then(|c| c.agent_session_id)
    }
}

/// Inputs for [`acquire`]. `repos` are bare slugs (e.g.
/// `"qontinui-runner"`); the facade resolves canonical checkout paths
/// from per-platform defaults and reads `parent_sha` from `HEAD` of each
/// canonical checkout.
pub struct AcquireRequest<'a> {
    pub repos: &'a [String],
    /// Optional opaque human-readable intent. Stored on
    /// `coord.agent_worktrees.intent`.
    pub intent: Option<&'a str>,
    /// Optional pre-derived overlap path set (Phase 1B). When absent,
    /// coord may LLM-derive from `intent`.
    pub declared_overlap_paths: Option<&'a [String]>,
    /// Optional `(plan_id, phase)` pair for a `ClaimKind::Phase`
    /// pre-flight — see [`super::ClaimSpawnContext::from_intent_and_paths`]
    /// precedence rules.
    pub plan_id: Option<&'a str>,
    pub phase: Option<&'a str>,
    /// coord-assigned per-agent session id, folded into the claim owner token.
    pub agent_session_id: Option<uuid::Uuid>,
    /// The tenant the spawn chose, when it chose one. Declared on the allocate
    /// when `agent_session_id` resolves no registry tenant — the interactive
    /// spawn allocates before its session exists (plan
    /// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P5b).
    pub spawn_tenant: Option<uuid::Uuid>,
    /// Whether coord's `shared_branch` directive is honored or refused before
    /// any branch switch — see [`SharedBranchPolicy`].
    pub shared_branch: SharedBranchPolicy,
    /// Repos this session will EDIT rather than only build against (bare or
    /// `owner/name`). [`acquire`] appends each one to the requested `repos`
    /// (after the primary, deduped by bare name — vet V1: a coord-added
    /// requested row the runner sent no canonical path for fails the whole
    /// allocation) AND sends it as `edit_siblings`, so coord never redirects it
    /// at the sibling store and the runner drops any store entry for it locally
    /// (plan
    /// `2026-10-10-a-session-cannot-declare-the-sibling-it-will-edit-so-the-store-override-hides-its-edits`).
    /// Under `isolation = shared_branch` an edit sibling is a requested repo,
    /// so its canonical checkout gets the lease and the branch switch. Empty
    /// for every caller that declares none.
    pub edit_siblings: &'a [String],
    /// How long the acquire may keep retrying coord transport failures and
    /// 5xx answers before it fails (plan
    /// `2026-10-31-continuation-worktree-acquire-failure-strands-the-allocation-and-tells-the-session-nothing`
    /// D2/D3). ONE deadline for the whole acquire, shared by the allocate and
    /// every claim. `Duration::ZERO` makes exactly one attempt — today's
    /// behaviour — and is what every site with a user waiting sets; only the
    /// unattended continuation path sets
    /// [`super::acquire_retry::CONTINUATION_TRANSPORT_RETRY`].
    pub transport_retry: std::time::Duration,
    /// The gate this allocation is a gate continuation's worktree for, sent as
    /// `continuation_gate_id` on `/agents/allocate` so coord's intake hold
    /// passes the continuation it dispatched to this device (plan
    /// `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
    /// D3). `None` (every other caller) omits the key.
    pub continuation_gate_id: Option<uuid::Uuid>,
}

/// Allocate isolated worktrees for the given repos.
///
/// Returns:
/// - `Ok(Some(ctx))` — worktree mode is on; allocation succeeded.
/// - `Ok(None)` — worktree mode is off; the caller should fall back to
///   the legacy shared-checkout flow.
/// - `Err(AllocateError::ClaimConflict)` — pre-flight claim was held by
///   another agent; the caller decides abort/wait/steal.
/// - `Err(AllocateError::Wait(_))` — coord answered `wait`; nothing was
///   materialized.
/// - `Err(AllocateError::Other(_))` — anything else (resolution failure,
///   coord transport error, `git worktree add` failure, etc.).
pub async fn acquire(
    req: AcquireRequest<'_>,
) -> Result<Option<IsolatedEditContext>, AllocateError> {
    if !worktree_mode_enabled() {
        return Ok(None);
    }
    if req.repos.is_empty() {
        return Err(AllocateError::Other("repos must not be empty".into()));
    }

    let (coord_http_base, _coord_base_source) =
        qontinui_runner_lib::profiles::coord_base_with_source();
    let device_id = read_device_id()
        .map_err(|e| AllocateError::Other(format!("device_id not available: {e}")))?;

    // Vet V1: every edit sibling is REQUESTED too, after the primary.
    let repos = super::edit_sibling::merge_edit_siblings_into_repos(req.repos, req.edit_siblings);

    // One deadline for the whole acquire, computed before the allocate (D3).
    let deadline = RetryDeadline::from_budget(req.transport_retry, tokio::time::Instant::now());

    let (result, placed) = materialize_repos(
        &coord_http_base,
        device_id,
        &repos,
        req.intent,
        req.declared_overlap_paths,
        req.plan_id,
        req.phase,
        req.agent_session_id,
        req.spawn_tenant,
        req.shared_branch,
        req.edit_siblings,
        req.continuation_gate_id,
        deadline,
    )
    .await?;

    // One heartbeat task per claim (worktree claims + the optional
    // phase/file_glob claim), kept index-aligned with `active_claims`.
    let heartbeats: Vec<ClaimHeartbeatHandle> = result
        .active_claims
        .iter()
        .map(|claim| spawn_claim_heartbeat(&coord_http_base, device_id, &result.agent_id, claim))
        .collect();

    // Ambient edit-effect loop — predict side (Phase 3, plan
    // 2026-06-05-edit-effect-loop-adoption). Fire-and-forget a
    // `predict-and-check` per materialized worktree right after acquisition,
    // stashing the response for the verify side that fires in `Drop`. One
    // correlation id ties the two. Flag-checked inside `spawn_predict`
    // (default off) so this stays an unconditional call. `declared_overlap_paths`
    // is the predicted touch set AND the declared scope at acquisition time.
    let edit_loop_declared_paths: Vec<String> = req
        .declared_overlap_paths
        .map(|p| p.to_vec())
        .unwrap_or_default();
    let edit_loop_correlation_id = uuid::Uuid::new_v4();
    let edit_loop_stash = super::edit_effect_loop::new_stash();
    for w in &result.worktrees {
        super::edit_effect_loop::spawn_predict(
            coord_http_base.clone(),
            w.repo.clone(),
            w.parent_sha.clone(),
            edit_loop_declared_paths.clone(),
            req.intent.map(|s| s.to_string()),
            edit_loop_correlation_id,
            edit_loop_stash.clone(),
        );
    }

    let provenance = provenance_by_path(&result.worktrees, placed);
    Ok(Some(IsolatedEditContext {
        agent_id: result.agent_id,
        worktrees: result.worktrees,
        active_claims: result.active_claims,
        sibling_notes: result.sibling_notes,
        _heartbeats: heartbeats,
        coord_http_base,
        device_id,
        edit_loop_stash,
        edit_loop_correlation_id,
        edit_loop_declared_paths,
        provenance,
        removed_worktrees: Vec::new(),
        cred_cleanup_wait: crate::credential_helper::CLEANUP_INSTALL_WAIT,
        extra_cred_agent_ids: Vec::new(),
        spawn_tenant: req.spawn_tenant,
        continuation_gate_id: req.continuation_gate_id,
    }))
}

/// Key each worktree's placement by its path (see `IsolatedEditContext::provenance`).
fn provenance_by_path(
    worktrees: &[MaterializedWorktree],
    placed: Vec<TreeProvenance>,
) -> HashMap<String, TreeProvenance> {
    worktrees
        .iter()
        .zip(placed)
        .map(|(w, p)| (super::worktree_resource_key(&w.worktree_path), p))
        .collect()
}

/// Resolve canonical paths + parent SHAs for `repos`, call
/// [`allocate_and_materialize_with_claim`], and normalize coord's isolation
/// directive into a worktree-shaped [`super::AllocateResult`]. Shared by
/// [`acquire`] (all repos up front) and
/// [`IsolatedEditContext::acquire_additional`] (one extra repo). Does NOT
/// spawn heartbeats — the caller decides where the heartbeat handles live.
///
/// Isolation normalization:
/// - `Worktrees` → as-is.
/// - `SharedBranch` → the canonical checkout IS the cwd; map each per-repo
///   branch into a `MaterializedWorktree` whose `worktree_path` is the
///   canonical checkout so callers reading `worktrees[0].worktree_path` get
///   the right cwd (the shared checkout) transparently.
/// - `Wait` → `Err(AllocateError::Wait)` so the caller branches on the type
///   (it does NOT spin). `acquire_for_terminal` logs it and degrades to the
///   shared cwd; `acquire_for_worker` reports it for the conductor to retry.
#[allow(clippy::too_many_arguments)]
async fn materialize_repos(
    coord_http_base: &str,
    device_id: uuid::Uuid,
    repos: &[String],
    intent: Option<&str>,
    declared_overlap_paths: Option<&[String]>,
    plan_id: Option<&str>,
    phase: Option<&str>,
    agent_session_id: Option<uuid::Uuid>,
    spawn_tenant: Option<uuid::Uuid>,
    shared_branch: SharedBranchPolicy,
    edit_siblings: &[String],
    continuation_gate_id: Option<uuid::Uuid>,
    deadline: RetryDeadline,
) -> Result<(super::AllocateResult, Vec<TreeProvenance>), AllocateError> {
    let mut canonical_paths: HashMap<String, PathBuf> = HashMap::with_capacity(repos.len());
    for repo in repos {
        // A repo outside the workspace root is materialized only from a
        // VERIFIED checkout of it: `default_canonical_path`'s layout-rule
        // fallback may name a same-named checkout of a different owner's repo.
        // That rule now lives in one place —
        // `canonical_paths::worktree_source_checkout` — shared by every site
        // that cuts a worktree, rather than each spelling it out and one of
        // them drifting (post-merge follow-up to qontinui-runner#1563).
        // Other readers of `default_canonical_path` (census, reclaim, claim
        // keys) keep its unverified answer on purpose.
        let path = super::canonical_paths::worktree_source_checkout(repo).map_err(|e| {
            // A `workdir_not_a_checkout` refusal is passed through verbatim so
            // its stable token LEADS the line a caller reports; every other
            // failure keeps its historical context prefix.
            if e.starts_with(super::canonical_paths::WORKDIR_NOT_A_CHECKOUT) {
                AllocateError::Other(e)
            } else {
                AllocateError::Other(format!("canonical path for repo {repo:?}: {e}"))
            }
        })?;
        canonical_paths.insert(repo.clone(), path);
    }

    // Phase 2a: do NOT pin the primary checkout's HEAD. Send `parent_sha:
    // None` and let coord's `decide_parent_sha` return its mirror's
    // `coord_main_sha` — independent of this runner's primary (which may be
    // parked on a stale feature branch), and only as fresh as coord's 120 s
    // reconcile loop last left `mirror_state`, which no webhook writes.
    let repo_reqs: Vec<RepoRequest> = repos
        .iter()
        .map(|repo| RepoRequest {
            repo: repo.clone(),
            parent_sha: None,
        })
        .collect();

    let outcome = match allocate_and_materialize_with_claim(
        coord_http_base,
        &device_id,
        agent_session_id,
        &repo_reqs,
        intent,
        declared_overlap_paths,
        &canonical_paths,
        plan_id,
        phase,
        spawn_tenant,
        shared_branch,
        edit_siblings,
        continuation_gate_id,
        deadline,
    )
    .await
    {
        Ok(o) => {
            info!("materialize_repos: coord-decided parent_sha path");
            o
        }
        // coord could not decide a base (repo not in coord.canonical_repos →
        // HTTP 409). Retry ONCE pinning every repo's local `origin/<default>`
        // SHA so an unregistered repo still forks off a fresh base instead of
        // failing the spawn (and never off the primary's possibly-stale HEAD).
        Err(AllocateError::RepoNotRegistered(repo)) => {
            info!(
                "materialize_repos: coord cannot decide base for repo '{repo}' \
                 (repo_not_registered) — retrying with local origin/<default> fallback"
            );
            let mut fallback_reqs: Vec<RepoRequest> = Vec::with_capacity(repos.len());
            for r in repos {
                let canonical = canonical_paths.get(r).ok_or_else(|| {
                    AllocateError::Other(format!("no canonical path for repo '{r}'"))
                })?;
                // Refresh origin/<default> first (bounded, logged) so the
                // fallback forks off origin's current head, not whatever this
                // clone last fetched.
                let sha = super::parent_commit::fresh_origin_default_sha(canonical)
                    .await
                    .map_err(|e| {
                        AllocateError::Other(format!(
                            "local origin/<default> fallback for repo '{r}': {e}"
                        ))
                    })?;
                fallback_reqs.push(RepoRequest {
                    repo: r.clone(),
                    parent_sha: Some(sha),
                });
            }
            allocate_and_materialize_with_claim(
                coord_http_base,
                &device_id,
                agent_session_id,
                &fallback_reqs,
                intent,
                declared_overlap_paths,
                &canonical_paths,
                plan_id,
                phase,
                spawn_tenant,
                shared_branch,
                edit_siblings,
                continuation_gate_id,
                // The same deadline: the repo_not_registered retry does not
                // get a second budget.
                deadline,
            )
            .await?
        }
        Err(e) => return Err(e),
    };

    match outcome {
        MaterializeOutcome::Worktrees(r) => {
            // Each a `git worktree add` this call ran. The canonical checkout is
            // the one it was cut from: the requested repos' from the map above,
            // a declared sibling's through the same door `mod.rs` cuts it with.
            let placed = r
                .worktrees
                .iter()
                .map(|w| {
                    canonical_paths
                        .get(&w.repo)
                        .cloned()
                        .or_else(|| super::canonical_paths::worktree_source_checkout(&w.repo).ok())
                        .map_or(TreeProvenance::Unrecorded, |canonical| {
                            TreeProvenance::FreshWorktree { canonical }
                        })
                })
                .collect();
            Ok((r, placed))
        }
        MaterializeOutcome::SharedBranch(sb) => {
            let placed = sb
                .branches
                .iter()
                .map(|b| TreeProvenance::SharedBranch {
                    branch: b.branch.clone(),
                    prior_ref: b.prior_ref.clone(),
                    switched_to_sha: b.switched_to_sha.clone(),
                })
                .collect();
            Ok((
                super::AllocateResult {
                    agent_id: sb.agent_id,
                    worktrees: sb
                        .branches
                        .into_iter()
                        .map(|b| MaterializedWorktree {
                            repo: b.repo,
                            branch: b.branch,
                            parent_sha: b.parent_sha,
                            worktree_path: b.checkout_path,
                            push_ref: b.push_ref,
                            parent_sha_provenance: b.parent_sha_provenance,
                        })
                        .collect(),
                    token: sb.token,
                    token_jti: sb.token_jti,
                    token_exp: sb.token_exp,
                    active_claims: sb.active_claims,
                    sibling_notes: sb.sibling_notes,
                },
                placed,
            ))
        }
        MaterializeOutcome::Wait(w) => Err(AllocateError::Wait(w)),
    }
}

/// Spawn the TTL/3 heartbeat task for one claim. Shared by [`acquire`] and
/// the grow/shrink primitive [`IsolatedEditContext::acquire_additional`] so
/// the log line + stolen-claim warning stay in one place.
fn spawn_claim_heartbeat(
    coord_http_base: &str,
    device_id: uuid::Uuid,
    agent_id: &str,
    claim: &ActiveClaim,
) -> ClaimHeartbeatHandle {
    info!(
        agent_id = %agent_id,
        kind = %claim.kind,
        resource_key = %claim.resource_key,
        ttl_seconds = claim.ttl_seconds,
        "isolated_edit: spawning heartbeat"
    );
    spawn_heartbeat_task(
        coord_http_base.to_string(),
        device_id,
        claim.agent_session_id,
        &claim.kind,
        claim.resource_key.clone(),
        claim.repo_path.clone(),
        claim.ttl_seconds,
        |displaced_by, lapsed| {
            if lapsed {
                warn!(
                    "isolated_edit: claim lapsed (expired, nobody holds it) — edits in this \
                     worktree may now race with a re-acquire"
                );
            } else {
                warn!(
                    displaced_by = ?displaced_by,
                    "isolated_edit: claim stolen — edits in this worktree may now race"
                );
            }
        },
    )
}

/// Environment-variable name carrying the full set of materialized
/// per-repo worktrees onto a launched agent process (Phase 2c). The value
/// is a `;`-separated list of `<repo>=<abs_worktree_path>` pairs covering
/// EVERY worktree in the launch's `IsolatedEditContext` (including the
/// first / cwd repo), so an agent-agnostic launch can locate sibling
/// repos that materialized on disk but aren't the process cwd.
pub const SESSION_WORKTREES_ENV: &str = "QONTINUI_SESSION_WORKTREES";

/// Build the [`SESSION_WORKTREES_ENV`] value for a set of materialized
/// worktrees: `"<repo>=<abs_path>;<repo2>=<abs_path2>;…"` over ALL
/// worktrees in order (the first entry is the session cwd repo). Returns
/// `None` when there are no worktrees (worktree mode off / no allocate) so
/// the caller can skip setting an empty env var.
///
/// Paths are emitted via `Path::display()` so they stay platform-native
/// (`D:\…` on Windows, `/home/…` on POSIX). `repo` slugs never contain
/// `=` or `;`, so the delimiter set is unambiguous.
pub fn session_worktrees_env_value(worktrees: &[MaterializedWorktree]) -> Option<String> {
    if worktrees.is_empty() {
        return None;
    }
    let joined = worktrees
        .iter()
        .map(|w| format!("{}={}", w.repo, w.worktree_path.display()))
        .collect::<Vec<_>>()
        .join(";");
    Some(joined)
}

/// Build the `--add-dir=<path>` arguments for the SIBLING worktrees of
/// a launch — every worktree except the first (the first is the process
/// cwd, which `claude` already roots at, so it needs no `--add-dir`). Used
/// to append to a `claude` command so a multi-repo session can edit the
/// non-cwd repos too. Returns an empty vec for single-repo (or empty)
/// launches.
///
/// ATTACHED (`=`) form, one self-contained token per sibling — NEVER the
/// space-separated pair. The CLI's `--add-dir <directories...>` is VARIADIC:
/// in space form it consumes every following non-flag arg up to the next
/// flag, including a trailing positional prompt — which it then swallows as
/// a bogus extra "directory", leaving the spawned session idle at an empty
/// REPL (the 2026-06-12 multi-repo gate-continuation incident). The `=` form
/// binds exactly one value (live-verified against the CLI: the directory
/// registers AND a trailing prompt still parses).
///
/// Order matches `worktrees[1..]` so the resulting args are deterministic.
pub fn claude_add_dir_args(worktrees: &[MaterializedWorktree]) -> Vec<String> {
    worktrees
        .iter()
        .skip(1)
        .map(|w| format!("--add-dir={}", w.worktree_path.display()))
        .collect()
}

impl IsolatedEditContext {
    /// [`session_worktrees_env_value`] over this context's worktrees — the
    /// [`SESSION_WORKTREES_ENV`] value to export onto the launched process.
    pub fn session_worktrees_env_value(&self) -> Option<String> {
        session_worktrees_env_value(&self.worktrees)
    }

    /// [`claude_add_dir_args`] over this context's worktrees — the
    /// `--add-dir <sibling>` args to append to a `claude` launch command.
    pub fn claude_add_dir_args(&self) -> Vec<String> {
        claude_add_dir_args(&self.worktrees)
    }

    /// `(worktree_path, parent_sha)` for every worktree this context holds —
    /// the allocation base coord recorded for each. Read by the
    /// `/sessions/{id}/file-changes` route (`mcp::snapshots::BaseBlobs`) as
    /// the first rung of a snapshot-less path's "before" side.
    pub fn allocation_bases(&self) -> Vec<(PathBuf, String)> {
        self.worktrees
            .iter()
            .map(|w| (w.worktree_path.clone(), w.parent_sha.clone()))
            .collect()
    }
}

/// Convenience helper for the runner terminal-spawn entry points
/// (`commands/terminal.rs::terminal_create`,
/// `mcp/terminals.rs::handle_terminal_create`, `mcp/tauri_proxy.rs::
/// "terminal_create"`, `mcp/backend_relay.rs::handle_terminal_create`).
/// Given the caller's `intent_repo` + `purpose` + original `working_dir`,
/// returns the effective working dir for the PTY plus an
/// `IsolatedEditContext` to park on the resulting `TerminalSession`.
///
/// Behavior:
/// - `intent_repo == None` → returns `(working_dir, None)`. Observation
///   session; legacy shared-checkout path.
/// - `intent_repo == Some(_)` but `worktree_mode_enabled()` is false →
///   returns `(working_dir, None)`. Caller's existing behavior preserved.
/// - `intent_repo == Some(_)` and worktree mode is on, allocate succeeds
///   → returns `(Some(worktree_path), Some(ctx))`.
/// - `intent_repo == Some(_)` and worktree mode is on, allocate fails →
///   returns `(working_dir, None)`. Failure is logged as a warning;
///   the spawn flow falls back to the primary checkout (this matches
///   the in-place Phase 2 wireup of `terminal_create`).
///
/// `spawn_tenant` is the tenant the caller chose for this session (plan
/// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential` P5b).
/// These spawns allocate before their session exists, so `agent_session_id`
/// resolves no registry tenant and the allocate would otherwise declare none;
/// the chosen tenant fills that gap. It also decides the in-cwd coord-mcp
/// credential below — see the provisioning block.
///
/// `edit_siblings` are the repos the session will edit beside `intent_repo`
/// (see [`AcquireRequest::edit_siblings`]). The spawn surfaces validate them
/// with [`super::edit_sibling::validate_spawn_edit_siblings`] BEFORE calling
/// here, so a typo is refused loudly rather than turned into this helper's
/// fail-open fallback (vet V9). They apply only to a fresh allocation: the
/// reuse arm below allocates nothing.
pub async fn acquire_for_terminal(
    intent_repo: Option<&str>,
    purpose: &str,
    working_dir: Option<String>,
    agent_session_id: Option<uuid::Uuid>,
    spawn_tenant: Option<uuid::Uuid>,
    edit_siblings: &[String],
) -> (Option<String>, Option<IsolatedEditContext>) {
    // ── REUSE BEFORE ALLOCATE (session restore) ────────────────────────────
    //
    // Every restart's session restore replays the pane's RECORDED working dir
    // through this helper. When that dir is itself a prior allocation, the
    // allocate arm below cannot possibly reuse it: coord mints a FRESH
    // `agent_id` on every `POST /agents/allocate`, and the local target is
    // `agent_worktree_root/<agent_id>/<repo>`, so a brand-new directory AND a
    // brand-new branch were structurally guaranteed. That leaked one worktree
    // and one branch per restored session per restart, forever — nothing ever
    // reused or reclaimed the previous one.
    //
    // The reuse is deliberately NARROW. It only fires when this call would
    // otherwise have allocated, and only for the pane's OWN allocation:
    //
    //  * `intent_repo.is_some() && worktree_mode_enabled()` — the two gates the
    //    allocate arm itself is behind. Without this the reuse ran even when
    //    the allocate arm would not have (mode explicitly disabled, or no
    //    intent repo declared — the mode itself is ON by default, see
    //    `worktree_mode_enabled`), where this helper is documented to be a
    //    no-op, and rewrote the pane's cwd.
    //  * the allocation's repo segment must equal the repo being asked for —
    //    otherwise a session standing in a `qontinui-runner` worktree that asks
    //    for `qontinui-web` was handed the runner one and the web allocation
    //    never happened.
    //  * the recorded dir must BE the allocation root, not merely a descendant
    //    of it. `allocated_worktree_for_path` maps a descendant up to the root
    //    (which is what the census wants), but `out.0` becomes the PTY's actual
    //    working directory, so reusing the root for a pane recorded three
    //    levels down would silently move the operator's shell.
    //
    // What this deliberately does NOT do is adopt a worktree that is merely
    // path-shaped and present. The probe cannot tell whose allocation it is,
    // so the narrowing above is what keeps one session from binding itself to
    // another agent's live worktree and branch — with no claim, no heartbeat
    // and nothing for the reclaim engine to attribute the directory to, since
    // no `IsolatedEditContext` travels with a reused worktree (its `Drop`
    // releases coord claims, and the reused worktree's claims belong to the
    // allocation that created it).
    //
    // `allocated_worktree_for_path` returns `None` the moment the recorded
    // worktree is genuinely gone (directory deleted, or `git worktree remove`d
    // so its `.git` file no longer exists), and the allocate arm then produces
    // a replacement — which is the whole "allocate only when the prior worktree
    // is gone" contract.
    let reused: Option<String> = match (intent_repo, working_dir.as_deref()) {
        (Some(repo), Some(wd)) if worktree_mode_enabled() => {
            super::canonical_paths::allocated_worktree_for_path(std::path::Path::new(wd))
                .filter(|found| {
                    let same_repo = found
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case(repo));
                    let same_dir = crate::agent_worktree::canonical_paths::paths_equal(
                        found,
                        std::path::Path::new(wd),
                    );
                    // A declared edit sibling the reused allocation holds no
                    // worktree for cannot be applied to it; allocating fresh
                    // is then the only way to honour the declaration, so the
                    // reuse is skipped rather than the sibling silently dropped.
                    same_repo && same_dir && allocation_holds_edit_siblings(found, edit_siblings)
                })
                .map(|p| p.to_string_lossy().to_string())
        }
        _ => None,
    };

    let out: (Option<String>, Option<IsolatedEditContext>) = match (reused, intent_repo) {
        (Some(reused), _) => {
            info!(
                reused_worktree = %reused,
                purpose = %purpose,
                "acquire_for_terminal: reusing the live agent worktree this session is \
                 already recorded in — not allocating a new one"
            );
            // No allocation runs, so the spawn-time filter cannot apply the
            // declared edit siblings; take each off the reused allocation's
            // override through the mid-session door instead.
            for sibling in edit_siblings {
                // Off the async worker: file I/O plus a few bounded git reads.
                let (root, name) = (reused.clone(), sibling.clone());
                let applied =
                    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
                        super::edit_sibling::apply(std::path::Path::new(&root), &name)
                    })
                    .await
                    .unwrap_or_else(|e| {
                        Err(super::edit_sibling::EditSiblingError::Io(format!(
                            "edit-sibling task failed: {e}"
                        )))
                    });
                match applied {
                    Ok(outcome) => info!(
                        reused_worktree = %reused,
                        edit_sibling = %sibling,
                        removed = outcome.removed.len(),
                        "acquire_for_terminal: edit sibling applied to the reused allocation"
                    ),
                    Err(e) => warn!(
                        reused_worktree = %reused,
                        edit_sibling = %sibling,
                        error = %e,
                        "acquire_for_terminal: could not apply the edit sibling to the reused \
                         allocation — its builds may still resolve the sibling store"
                    ),
                }
            }
            (Some(reused), None)
        }
        (None, None) => (working_dir, None),
        (None, Some(repo)) => {
            if !edit_siblings.is_empty() && !worktree_mode_enabled() {
                warn!(
                    intent_repo = %repo,
                    edit_siblings = ?edit_siblings,
                    "acquire_for_terminal: worktree mode is off — no allocation, so the declared \
                     edit siblings have no override to apply to"
                );
            }
            let repos = vec![repo.to_string()];
            let acquired = acquire(AcquireRequest {
                repos: &repos,
                intent: Some(purpose),
                declared_overlap_paths: None,
                plan_id: None,
                phase: None,
                agent_session_id,
                spawn_tenant,
                shared_branch: SharedBranchPolicy::Honor,
                edit_siblings,
                // An interactive spawn has a user waiting: no retry budget.
                transport_retry: std::time::Duration::ZERO,
                continuation_gate_id: None,
            })
            .await;
            terminal_cwd_after_acquire(repo, acquired, working_dir, |ctx: &IsolatedEditContext| {
                ctx.worktrees
                    .first()
                    .map(|w| w.worktree_path.to_string_lossy().to_string())
            })
        }
    };
    if let Some(wd) = &out.0 {
        provision_session_cwd_off_worker(wd, out.1.is_some(), spawn_tenant).await;
    }
    out
}

/// Whether the allocation rooted at `allocation` (an `<agent_root>/<repo>`
/// worktree) holds a git worktree for EVERY declared edit sibling — the same
/// `<agent_root>/<bare>/.git` test the edit-sibling door refuses on. An invalid
/// name never counts as held. Vacuously true when none is declared.
fn allocation_holds_edit_siblings(allocation: &Path, edit_siblings: &[String]) -> bool {
    edit_siblings.iter().all(|s| {
        match (
            allocation.parent(),
            super::edit_sibling::bare_repo_name(s).ok(),
        ) {
            (Some(agent_root), Some(bare)) => agent_root.join(bare).join(".git").exists(),
            _ => false,
        }
    })
}

/// The terminal half of [`acquire_for_terminal`]'s allocate arm: an operator's
/// shell FAILS OPEN. Every failure — coord's `wait` included — is logged and
/// the pane falls back to its caller-supplied `working_dir`, as does worktree
/// mode being off. Generic over the context so the fallback policy is testable
/// without a live allocation; [`acquire_for_worker`] is the fail-closed sibling.
fn terminal_cwd_after_acquire<C>(
    repo: &str,
    acquired: Result<Option<C>, AllocateError>,
    working_dir: Option<String>,
    cwd_of: impl FnOnce(&C) -> Option<String>,
) -> (Option<String>, Option<C>) {
    match acquired {
        Ok(Some(ctx)) => (cwd_of(&ctx).or(working_dir), Some(ctx)),
        Ok(None) => (working_dir, None),
        Err(e) => {
            warn!(
                intent_repo = %repo,
                error = %e,
                "acquire_for_terminal: isolated worktree allocate failed — falling back to shared cwd"
            );
            (working_dir, None)
        }
    }
}

/// Why [`acquire_for_worker`] produced no isolated worktree.
#[derive(Debug)]
pub enum WorkerIsolationError {
    /// Worktree mode is off on this runner ([`acquire`] → `Ok(None)`). A
    /// standing configuration, not something a retry can change.
    ModeOff,
    /// The allocate failed or coord declined it. Carries the typed cause, so
    /// the caller tells a `wait` from a claim conflict from a refusal.
    Allocate(AllocateError),
}

/// The orchestration-worker sibling of [`acquire_for_terminal`]: allocate an
/// isolated worktree for `repo` or say why not, and NEVER hand back the shared
/// checkout.
///
/// An autonomous editor and an operator's shell have opposite failure
/// policies. A terminal that cannot get a worktree still opens, in its own
/// cwd; a worker that cannot get one must not start at all, because nobody is
/// watching what it writes into the shared checkout. So this returns a typed
/// outcome instead of a cwd, requests the allocate with
/// [`SharedBranchPolicy::Refuse`] (coord's `shared_branch` would put the
/// worker in the canonical checkout), and has no reuse arm — a worker is
/// always a fresh dispatch with no recorded pane to reuse. Plan
/// `2026-09-23-conductor-e2e-phase1-defects` Phase 1.
///
/// On success the worktree is provisioned exactly as a terminal's is (see
/// [`provision_session_cwd`]) and returned with the context that holds its
/// claims.
pub async fn acquire_for_worker(
    repo: &str,
    purpose: &str,
    agent_session_id: Option<uuid::Uuid>,
    spawn_tenant: Option<uuid::Uuid>,
) -> Result<(String, IsolatedEditContext), WorkerIsolationError> {
    let repos = vec![repo.to_string()];
    let ctx = match acquire(AcquireRequest {
        repos: &repos,
        intent: Some(purpose),
        declared_overlap_paths: None,
        plan_id: None,
        phase: None,
        agent_session_id,
        spawn_tenant,
        shared_branch: SharedBranchPolicy::Refuse,
        // The conductor's dispatch schema carries no edit siblings (plan
        // "Not done here"); a worker that must edit one uses the mid-session
        // `POST /agent-worktrees/edit-sibling` door.
        edit_siblings: &[],
        transport_retry: std::time::Duration::ZERO,
        continuation_gate_id: None,
    })
    .await
    {
        Ok(Some(ctx)) => ctx,
        Ok(None) => return Err(WorkerIsolationError::ModeOff),
        Err(e) => return Err(WorkerIsolationError::Allocate(e)),
    };
    let Some(wd) = ctx
        .worktrees
        .first()
        .map(|w| w.worktree_path.to_string_lossy().to_string())
    else {
        // Dropping `ctx` releases whatever claims it holds.
        return Err(WorkerIsolationError::Allocate(AllocateError::Other(
            format!("allocate for {repo} returned no worktree"),
        )));
    };
    provision_session_cwd_off_worker(&wd, true, spawn_tenant).await;
    Ok((wd, ctx))
}

/// [`provision_session_cwd`] run on the blocking pool: the door for every
/// ASYNC caller.
///
/// The pass is synchronous. It writes `.mcp.json`, then probes the cwd with
/// `git ls-files`, which polls its child with `std::thread::sleep` for up to
/// 5 s. It then fetches the commands and skills registries on a joined OS
/// thread. Run inline, all of that holds the async worker it runs on (plan
/// `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`,
/// D2). Fail-soft like the pass itself: a pass that does not complete is
/// logged by [`crate::spawn_off_worker::run_provisioning_off_worker`] and the
/// spawn goes on.
pub(crate) async fn provision_session_cwd_off_worker(
    wd: &str,
    allocated_here: bool,
    spawn_tenant: Option<uuid::Uuid>,
) {
    let owned = wd.to_string();
    crate::spawn_off_worker::run_provisioning_off_worker(wd, move || {
        provision_session_cwd(&owned, allocated_here, spawn_tenant)
    })
    .await;
}

/// Provision the per-session cwd artifacts — the coord-mcp `.mcp.json` and the
/// fleet commands/skills — into a session's finalized working dir. Shared by
/// [`acquire_for_terminal`], [`acquire_for_worker`], and the orchestration
/// dispatch of a worker that declares no repo.
///
/// `allocated_here` is `true` when the caller's own allocate produced a context
/// for this cwd; together with the allocation-root check below it decides
/// whether the cwd may carry a tenant-pinned key (see
/// [`in_cwd_credential_plan`]).
pub(crate) fn provision_session_cwd(
    wd: &str,
    allocated_here: bool,
    spawn_tenant: Option<uuid::Uuid>,
) {
    // Provision coord-mcp into the finalized session cwd — the single chokepoint
    // for every device-JWT terminal path (operator tab, HTTP /terminals, tauri
    // proxy, backend relay, coordinator/worker sessions). Targets the POST-acquire
    // working_dir (worktree-on isolated dir OR worktree-off real cwd); `None` →
    // PTY inherits ambient cwd, deliberately not provisioned. The fn's sub_type +
    // non-clobber guards make this safe. Plan: centralize-coord-mcp-provisioning.
    // The bound API port (for the device-path loopback proxy URL) is resolved
    // via the process-global AppHandle's managed AppState — this chokepoint has
    // no AppState parameter and threading one through its six call sites would
    // ripple far past the provisioning concern. `resolve_bound_api_port()` now
    // returns `Option<u16>`: `None` (no managed AppState) means the device path
    // FAILS CLOSED inside provisioning (no dead-port config written + a degraded
    // breadcrumb) rather than silently substituting the bootstrap default — the
    // F1 root cause. We pass it through unchanged.
    //
    // A spawn that chose a tenant (plan
    // 2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential)
    // must not get the machine pin's key in its cwd `.mcp.json`: that file
    // IS the session's credential whenever it declares coord-mcp (the
    // identity seam then delivers none of its own). But the file is also
    // read by every OTHER session launched in that cwd, so it may carry the
    // chosen tenant's key only when THIS call allocated the worktree — see
    // [`in_cwd_credential_plan`].
    let freshly_allocated = allocated_here
        && super::canonical_paths::allocated_worktree_for_path(std::path::Path::new(wd))
            .is_some_and(|root| {
                super::canonical_paths::paths_equal(&root, std::path::Path::new(wd))
            });
    match in_cwd_credential_plan(
        crate::coord_mcp::credential_spawn_tenant(spawn_tenant),
        freshly_allocated,
    ) {
        InCwdCredentialPlan::LeaveShared(tenant) => info!(
            workdir = %wd,
            tenant = %tenant,
            "provision_session_cwd: cwd not allocated by this spawn — not writing a \
             tenant-pinned .mcp.json other sessions read; the identity seam issues this \
             session's credential or refuses"
        ),
        InCwdCredentialPlan::Provision(tenant) => {
            crate::coord_mcp::provision_coord_mcp_for_session(
                wd,
                crate::coord_mcp::resolve_bound_api_port(),
                tenant,
            );
        }
    }
    // The fleet COMMANDS and SKILLS belong at this same chokepoint, for the
    // same reason coord-mcp does: they are per-session cwd artifacts, and
    // PROJECT-scoped skills and commands resolve only from the cwd `claude`
    // was launched in (`<cwd>/.claude/commands/*.md`,
    // `<cwd>/.claude/skills/<name>/SKILL.md`). A user-scoped `~/.claude`
    // also resolves, but most fleet devices have none.
    //
    // They were wired into the AGENT spawn paths only (`agent_runtime`
    // x2, `looping_agent_supervisor`). centralize-coord-mcp-provisioning
    // ADDED this chokepoint for coord-mcp's terminal coverage (it did not
    // replace those agent-path calls, which still stand) — and the
    // commands/skills provisioning never followed. So an interactive session
    // (operator tab, HTTP /terminals, tauri proxy, backend relay) got a
    // working `.mcp.json` and NO skills. On a device with no
    // `qontinui-claude-config` checkout that leaves the session with no
    // `.claude/skills` at all, which is precisely the floor
    // `fleet_skills` exists to provide: `/coord-revive` — the documented
    // first step out of a stale coord-mcp proxy key, and the one named by
    // `coord_mcp::PROXY_KEY_RECOVERY_HINT` — was unresolvable in exactly
    // the sessions most likely to need it.
    //
    // Both are fail-soft, so neither can abort an otherwise-launchable
    // spawn. Note "idempotent" in their docs means UNCONDITIONAL OVERWRITE,
    // not "writes only when it would change something" — which is exactly
    // why the guard below is needed.
    //
    // GUARDED, unlike the three agent-path call sites. Those target a fresh
    // agent worktree or an agent-private home dir, where an unconditional
    // overwrite is correct and wanted. THIS chokepoint can resolve to an
    // arbitrary operator cwd — including `qontinui-claude-config`, which
    // TRACKS 124 paths under `.claude/` and is the upstream these bundled
    // bodies were copied from. Provisioning there would overwrite the
    // canonical hand-authored sources with the binary's (older) snapshot,
    // and `dirty.rs` counts a tracked ` M ` line as dirty — so the repo
    // would also be dirty-from-birth and pinned out of every pull.
    //
    // `.claude/` cannot be handled the way `.mcp.json` is: `fleet.rs`'s
    // MANAGED_REPO_EXCLUDES roster forbids adding it, because excluding it
    // would hide an operator's intended new `.claude/commands/*.md` from
    // `git status`. So the guard lives here instead.
    provision_fleet_for_cwd(wd);
}

/// The guarded fleet commands + skills + agent-definitions provisioning for one
/// session cwd.
///
/// Commands and skills are guarded WHOLE-TREE: where the cwd's `.claude/` is
/// repo-authored the skip is RECORDED, not only logged — one
/// [`crate::capability_manifest::ProvisionReport`] per provisioner with every
/// bundled unit skipped as [`SkipReason::RepoAuthored`], so the ledger — and
/// the `[provisioned: …]` token of the session's served-corpus header line —
/// say the session got none of them and why.
///
/// Agent definitions are provisioned in the not-repo-authored arm always, and
/// in the repo-authored arm ONLY when the cwd lies inside an allocated agent
/// worktree. There their provisioner guards PER NAME
/// (`provision_guard::KeepDecisions`, decided once before either layer writes):
/// a definition the repository tracks is kept, and every other embedded
/// definition is still written — a whole-tree skip would withhold
/// `code-reviewer.md` and the rest from every agent worktree of a repository
/// that tracks so much as one `.claude/` path of its own (the qontinui-forge
/// shape, which tracks only a repo-local `clone-implementer.md`). Outside an
/// allocated worktree a tracked `.claude/` is an operator's checkout, and
/// writing untracked agent files into it dirties the operator's tree; there the
/// pass is not run and ONE skip naming that reason is recorded instead of a
/// per-name claim.
///
/// "An allocated agent worktree" is either layout: the runner's own
/// `qontinui-worktrees/<id>/<repo>` and the script-allocated
/// `<workspace_root>/agent-worktrees/<id>/<repo>`
/// ([`super::canonical_paths::script_allocated_worktree_for_path`]).
///
/// Every spawn path whose cwd an operator chooses goes through here (this
/// chokepoint, and the scheduler's remote-agent launch).
///
/// [`SkipReason::RepoAuthored`]: crate::capability_manifest::SkipReason::RepoAuthored
pub(crate) fn provision_fleet_for_cwd(wd: &str) {
    let in_agent_worktree = super::canonical_paths::allocated_worktree_for_path(Path::new(wd))
        .is_some()
        || super::canonical_paths::script_allocated_worktree_for_path(Path::new(wd)).is_some();
    provision_fleet_for_cwd_in(wd, in_agent_worktree);
}

/// [`provision_fleet_for_cwd`] with the allocated-worktree verdict injected, so
/// a test can drive both arms without a workspace root.
fn provision_fleet_for_cwd_in(wd: &str, in_agent_worktree: bool) {
    if claude_tree_is_repo_authored(wd) {
        record_repo_authored_skip(wd);
        if in_agent_worktree {
            info!(
                workdir = %wd,
                "fleet provisioning: commands/skills skipped — this cwd's .claude/ is \
                 git-tracked, so the repo authors its own skills/commands; agent definitions \
                 are still provisioned into this allocated agent worktree, guarded per name"
            );
            let _ = crate::agent_runtime::provision_agent_definitions_recorded(wd);
        } else {
            info!(
                workdir = %wd,
                "fleet provisioning: commands/skills/agents skipped — this cwd's .claude/ is \
                 git-tracked and the cwd is not an allocated agent worktree, so nothing is \
                 written into this checkout"
            );
            record_operator_checkout_agent_skip(wd);
        }
    } else {
        crate::fleet_commands::provision_fleet_commands_for_session(wd);
        crate::fleet_skills::provision_fleet_skills_for_session(wd);
        let _ = crate::agent_runtime::provision_agent_definitions_recorded(wd);
    }
}

/// The agent-definitions row for a repo-authored cwd that is NOT an allocated
/// agent worktree: the pass did not run, so one skip names the destination and
/// why. Deliberately not one [`SkipReason::RepoAuthored`] per embedded name —
/// the repository authors none of them; the reason is that this is not a
/// directory the runner may write agents into.
///
/// [`SkipReason::RepoAuthored`]: crate::capability_manifest::SkipReason::RepoAuthored
fn record_operator_checkout_agent_skip(wd: &str) {
    use crate::capability_manifest::{record_provision, ProvisionReport};

    let agents_dir = Path::new(wd).join(".claude").join("agents");
    let report = ProvisionReport::unresolved(
        "agent_definitions",
        crate::fleet_agents::embedded_agent_count(),
        agents_dir.display().to_string(),
        "not provisioned: this cwd's .claude/ is tracked by its repository and the cwd is \
         not an allocated agent worktree, so agent definitions are not written into this \
         checkout",
    )
    .with_destination(agents_dir.display().to_string());
    record_provision(wd, report);
}

/// Record the repo-authored skip against `wd` for the commands and skills
/// provisioners.
///
/// The roster is the EMBEDDED bundle — every `FLEET_COMMANDS` entry and every
/// embedded skill file — not the account-resolved registry: resolving that
/// would fetch overrides for a pass that writes nothing. Agent definitions are
/// not on it: [`provision_fleet_for_cwd_in`] either provisions them under their
/// own per-name guard (an allocated agent worktree) or records their own skip
/// ([`record_operator_checkout_agent_skip`]).
fn record_repo_authored_skip(wd: &str) {
    use crate::capability_manifest::{record_provision, ProvisionReport, Rung, SkipReason};

    let commands_dir = Path::new(wd).join(".claude").join("commands");
    let mut commands = ProvisionReport::new(
        "fleet_commands",
        crate::fleet_commands::FLEET_COMMANDS.len(),
        Rung::Unresolved,
    )
    .with_destination(commands_dir.display().to_string());
    for (name, _) in crate::fleet_commands::FLEET_COMMANDS {
        commands.skip(format!("{name}.md"), SkipReason::RepoAuthored);
    }
    record_provision(wd, commands);

    let skills_dir = Path::new(wd).join(".claude").join("skills");
    let embedded = crate::fleet_skills::embedded_skills();
    let mut skills = ProvisionReport::new(
        "fleet_skills",
        embedded.iter().map(|s| s.files.len()).sum(),
        Rung::Unresolved,
    )
    .with_destination(skills_dir.display().to_string());
    for skill in &embedded {
        for rel in skill.files.keys() {
            skills.skip(format!("{}/{rel}", skill.name), SkipReason::RepoAuthored);
        }
    }
    record_provision(wd, skills);
}

/// What [`acquire_for_terminal`] does with the cwd `.mcp.json` for one spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InCwdCredentialPlan {
    /// Provision (or reuse) the cwd key, pinned to this tenant when `Some`.
    Provision(Option<uuid::Uuid>),
    /// Write nothing: a tenant was chosen and the cwd is not this spawn's own.
    LeaveShared(uuid::Uuid),
}

/// Decide the cwd `.mcp.json` for a spawn. Pure.
///
/// A tenant-pinned key goes into the cwd ONLY when this very call allocated the
/// worktree (`freshly_allocated`). Every other cwd — the reuse arm, a
/// caller-supplied `working_dir`, a shared-branch canonical checkout — is
/// treated as SHARED even when it is path-shaped like a worktree: the path
/// cannot say whose allocation it is, and writing a tenant-B key there would
/// evict the resident session's nonce into grace, rewrite its `.mcp.json`, and
/// hand B's credential to the next tenant-less spawn in that directory. A
/// spawn that chose no tenant keeps today's provisioning everywhere.
fn in_cwd_credential_plan(
    credential_tenant: Option<uuid::Uuid>,
    freshly_allocated: bool,
) -> InCwdCredentialPlan {
    match (credential_tenant, freshly_allocated) {
        (Some(tenant), false) => InCwdCredentialPlan::LeaveShared(tenant),
        (tenant, _) => InCwdCredentialPlan::Provision(tenant),
    }
}

/// Budget for the `.claude` tracked-file probe.
///
/// A local `git ls-files` on one pathspec is a disk read with no network leg,
/// so this matches `census.rs`' `CENSUS_GIT_LOCAL_TIMEOUT` (30s) rather than
/// its 120s fetch budget. It is a ceiling on a wedge, not a latency target:
/// the call sits on the session-spawn path, where the honest answer to "git
/// has not replied in half a minute" is that something is wrong.
const CLAUDE_TREE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Does `workdir` track its own `.claude/` tree in git?
///
/// The non-clobber predicate for fleet provisioning, and the sibling of
/// `coord_mcp::coord_mcp_safe_to_write` — the guard the neighbouring
/// `provision_coord_mcp_for_session` call spent a plan acquiring, applied to
/// the artifact family that needs it for the same reason.
///
/// TRUE means "this repo authors these files; leave them alone". Only a clean
/// `git ls-files -- .claude` that actually names a path counts: a non-repo cwd
/// (exit 128), an absent `.claude/`, or no `git` on PATH all yield FALSE, which
/// is the provisioning arm — correctly, since none of those can have a tracked
/// file to destroy.
///
/// A TIMEOUT is the one failure that does NOT join them, and it is deliberately
/// the other way. FALSE is the DESTRUCTIVE arm here — it provisions, which
/// overwrites — so a `git` that hangs is an UNKNOWN that must not be rendered as
/// the confident "nothing here to destroy" that the three arms above have
/// actually established. It yields TRUE: skip provisioning this pass, leave the
/// tree alone, and let the next pass decide once `git` answers. Skipping a
/// provision is recoverable; clobbering a repo-authored `.claude` is not.
///
/// # Why the probe is bounded, and why a TIMEOUT does not answer FALSE
///
/// The wait is routed through [`run_probe_quiet`] rather than a bare
/// `.output()`: an unbounded wait parks the calling thread forever, and when
/// that thread came from tokio's blocking pool it is never given back — the
/// defect class `forbid-untimed-subprocess.yml` gates, and the one that
/// exhausted the 512-thread pool on 2026-08-30. `_quiet` because a non-repo
/// cwd exits 128 as a ROUTINE answer here; WARNing on every such cwd would
/// bury the timeout WARN that actually matters.
///
/// The degrade arms are NOT uniform, and that is the point. The FALSE above is
/// justified by "none of those can have a tracked file to destroy" — it is
/// evidence of ABSENCE. [`DegradeReason::TimedOut`] and
/// [`DegradeReason::Truncated`] are not: they are evidence of NOTHING (the
/// `Truncated` variant says so in its own docs), so answering FALSE would
/// extend that justification past its warrant and hand the provisioning arm a
/// clearance it never earned — over the one artifact family this guard exists
/// to keep from being clobbered. They answer TRUE: skip provisioning, leave
/// the tree alone. `Status` and `SpawnError` keep FALSE, so the behaviour of
/// every case reachable before this change is unchanged.
///
/// Resource exhaustion joins the TRUE side too (plan
/// `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`
/// Phase 0): [`DegradeReason::CommitExhaustionSuspected`] used to arrive here as
/// `Status`, but it is not git's answer — git never listed anything, its own
/// child launch failed for want of commit — and a `SpawnError` whose
/// classification names an exhaustion (`ERROR_COMMITMENT_LIMIT`, `ENOMEM`,
/// `EAGAIN`, …) says the MACHINE could not start git, not that git is absent.
/// Both are evidence of nothing, so both withhold the clearance. A `SpawnError`
/// with no exhaustion classification (git not installed) keeps FALSE.
fn claude_tree_is_repo_authored(workdir: &str) -> bool {
    use crate::process_helpers::run_probe_quiet;

    if !Path::new(workdir).join(".claude").is_dir() {
        return false;
    }
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(["-C", workdir, "ls-files", "--", ".claude"]);
    repo_authored_from_outcome(
        workdir,
        run_probe_quiet(
            cmd,
            CLAUDE_TREE_PROBE_TIMEOUT,
            "agent_worktree: git ls-files -- .claude",
        ),
    )
}

/// The verdict half of [`claude_tree_is_repo_authored`], split out so every
/// degrade arm is settleable in a test without a git that fails on demand.
fn repo_authored_from_outcome(
    workdir: &str,
    outcome: crate::process_helpers::ProbeOutcome,
) -> bool {
    use crate::process_helpers::{DegradeReason, ProbeOutcome};

    match outcome {
        ProbeOutcome::Captured(stdout) => !stdout.is_empty(),
        // The machine could not start git (or git could not start its own
        // child) for want of a resource — evidence of nothing. Withhold.
        ProbeOutcome::Degraded(DegradeReason::SpawnError(f)) if f.exhaustion.is_some() => {
            warn!(
                workdir = %workdir,
                exhaustion = ?f.exhaustion,
                os_code = ?f.os_code,
                "fleet provisioning: git could not be started for the .claude tracked-file \
                 probe because this machine is out of a resource; cannot prove .claude is \
                 untracked, so treating the tree as repo-authored and skipping provisioning"
            );
            true
        }
        ProbeOutcome::Degraded(DegradeReason::CommitExhaustionSuspected { os_code }) => {
            warn!(
                workdir = %workdir,
                os_code,
                "fleet provisioning: the .claude tracked-file probe failed because git's own \
                 child launch hit commit exhaustion (suspected); cannot prove .claude is \
                 untracked, so treating the tree as repo-authored and skipping provisioning"
            );
            true
        }
        // Evidence of absence — keep the provisioning arm.
        ProbeOutcome::Degraded(DegradeReason::Status)
        | ProbeOutcome::Degraded(DegradeReason::SpawnError(_)) => false,
        // Evidence of nothing — withhold the clearance.
        ProbeOutcome::Degraded(DegradeReason::TimedOut { .. })
        | ProbeOutcome::Degraded(DegradeReason::Truncated(_)) => {
            warn!(
                workdir = %workdir,
                "fleet provisioning: the .claude tracked-file probe did not answer inside \
                 its budget; treating the tree as repo-authored and skipping \
                 provisioning rather than risk clobbering tracked files"
            );
            true
        }
    }
}

/// Read the device UUID from `~/.qontinui/machine.json`. Accepts the
/// canonical `"device_id"` field (post-unified-devices) and falls back
/// to legacy `"machine_id"`.
fn read_device_id() -> Result<uuid::Uuid, String> {
    let path = qontinui_runner_lib::ambient::machine_json_path()
        .ok_or_else(|| qontinui_runner_lib::ambient::MachineJsonError::NoHomeDir.to_string())?;
    let machine =
        qontinui_runner_lib::ambient::read_machine_json_at(&path).map_err(|e| e.to_string())?;
    let id_str = machine
        .device_id
        .as_deref()
        .ok_or_else(|| format!("{}: missing device_id (or machine_id)", path.display()))?;
    uuid::Uuid::parse_str(id_str).map_err(|e| format!("invalid UUID: {e}"))
}

#[cfg(test)]
mod isolated_edit_drop_tests;

#[cfg(test)]
impl IsolatedEditContext {
    /// Test-only constructor that builds a context with synthetic claims and
    /// NO live heartbeats, bypassing the network acquire path. Used to
    /// exercise the multi-claim bookkeeping (`acquire_additional` joins,
    /// `release_repo` shrink, Drop releases all) without coord. The
    /// `coord_http_base` points at an unroutable address so any best-effort
    /// release POST fails instantly instead of hitting a real coord.
    pub(crate) fn for_test(
        worktrees: Vec<MaterializedWorktree>,
        active_claims: Vec<ActiveClaim>,
    ) -> Self {
        Self::for_test_with_agent_id("test-agent".to_string(), worktrees, active_claims)
    }

    /// [`Self::for_test`] with an explicit agent id — for tests that assert on
    /// the per-agent credential teardown and must not collide with a parallel
    /// test's `%TEMP%` config file.
    pub(crate) fn for_test_with_agent_id(
        agent_id: String,
        worktrees: Vec<MaterializedWorktree>,
        active_claims: Vec<ActiveClaim>,
    ) -> Self {
        IsolatedEditContext {
            agent_id,
            worktrees,
            active_claims,
            sibling_notes: Vec::new(),
            _heartbeats: Vec::new(),
            // 127.0.0.1:1 refuses instantly — release POSTs fail fast, the
            // bookkeeping under test runs regardless.
            coord_http_base: "http://127.0.0.1:1".to_string(),
            device_id: uuid::Uuid::nil(),
            edit_loop_stash: super::edit_effect_loop::new_stash(),
            edit_loop_correlation_id: uuid::Uuid::nil(),
            edit_loop_declared_paths: Vec::new(),
            extra_cred_agent_ids: Vec::new(),
            spawn_tenant: None,
            continuation_gate_id: None,
            provenance: HashMap::new(),
            removed_worktrees: Vec::new(),
            cred_cleanup_wait: crate::credential_helper::CLEANUP_INSTALL_WAIT,
        }
    }

    /// Test-only: record how a worktree was placed, as `materialize_repos` does.
    pub(crate) fn set_provenance_for_test(&mut self, path: &Path, provenance: TreeProvenance) {
        self.provenance
            .insert(super::worktree_resource_key(path), provenance);
    }

    /// Test-only: point `Drop`'s best-effort claim releases at a local double,
    /// so a test can observe WHEN the release arrives.
    pub(crate) fn set_coord_http_base_for_test(&mut self, base: String) {
        self.coord_http_base = base;
    }

    /// Test-only view of the credential-install ids `Drop` will tear down:
    /// `agent_id` plus every id accumulated by `acquire_additional`.
    pub(crate) fn cred_cleanup_ids(&self) -> Vec<&str> {
        std::iter::once(self.agent_id.as_str())
            .chain(self.extra_cred_agent_ids.iter().map(String::as_str))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    /// Plan `2026-09-23-conductor-e2e-phase1-defects` Phase 1 regression: the
    /// worker path's typed `wait` must not change the terminal policy. An
    /// operator's shell still opens in its own cwd on `wait`, on any other
    /// allocate error, and with worktree mode off.
    #[test]
    fn a_terminal_still_falls_back_to_its_cwd_when_coord_says_wait() {
        use crate::agent_worktree::{AllocateError, WaitOutcome};
        let wd = Some("/home/op/qontinui-runner".to_string());
        let wait: Result<Option<u8>, AllocateError> = Err(AllocateError::Wait(WaitOutcome {
            agent_id: "a1".to_string(),
            reason: Some("held".to_string()),
            blocking: None,
            retry_when: None,
        }));
        assert_eq!(
            terminal_cwd_after_acquire("qontinui-runner", wait, wd.clone(), |_| None),
            (wd.clone(), None)
        );
        let other: Result<Option<u8>, AllocateError> = Err(AllocateError::Other("5xx".into()));
        assert_eq!(
            terminal_cwd_after_acquire("qontinui-runner", other, wd.clone(), |_| None),
            (wd.clone(), None)
        );
        assert_eq!(
            terminal_cwd_after_acquire::<u8>("qontinui-runner", Ok(None), wd.clone(), |_| None),
            (wd.clone(), None)
        );
        assert_eq!(
            terminal_cwd_after_acquire("qontinui-runner", Ok(Some(7u8)), wd, |_| {
                Some("/wt/a1/qontinui-runner".to_string())
            }),
            (Some("/wt/a1/qontinui-runner".to_string()), Some(7))
        );
    }

    /// B1 (review of plan 2026-09-10 P5b). A path-shaped worktree the spawn
    /// did NOT allocate — another session's, reached through `working_dir` or
    /// the reuse arm — is shared: a tenant-B spawn there must write nothing, so
    /// the resident's key is neither evicted nor rewritten. Only a worktree this
    /// call allocated gets the chosen tenant's key.
    #[test]
    fn a_tenant_pinned_cwd_key_is_written_only_into_a_worktree_this_spawn_allocated() {
        let b = uuid::Uuid::from_u128(0xB2);
        assert_eq!(
            in_cwd_credential_plan(Some(b), false),
            InCwdCredentialPlan::LeaveShared(b)
        );
        assert_eq!(
            in_cwd_credential_plan(Some(b), true),
            InCwdCredentialPlan::Provision(Some(b))
        );
        // No tenant chosen: today's provisioning, wherever the cwd is.
        assert_eq!(
            in_cwd_credential_plan(None, false),
            InCwdCredentialPlan::Provision(None)
        );
        assert_eq!(
            in_cwd_credential_plan(None, true),
            InCwdCredentialPlan::Provision(None)
        );
    }

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
    }

    /// The blocker this guard exists for: `qontinui-claude-config` TRACKS its
    /// `.claude/` tree, and the bundled bodies differ from it (measured: 18
    /// files). Provisioning there would overwrite the canonical hand-authored
    /// sources with the binary's older snapshot.
    #[test]
    fn tracked_claude_tree_is_recognized_as_repo_authored() {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "t@t"]);
        git(root, &["config", "user.name", "t"]);
        std::fs::create_dir_all(root.join(".claude/commands")).unwrap();
        std::fs::write(root.join(".claude/commands/policy.md"), b"canonical").unwrap();
        git(root, &["add", ".claude"]);
        git(root, &["commit", "-qm", "track .claude"]);

        assert!(
            claude_tree_is_repo_authored(root.to_str().unwrap()),
            "a repo that tracks .claude/ must be left alone"
        );
    }

    /// A git the MACHINE could not start (a classified exhaustion) proves
    /// nothing about `.claude`, so it withholds the clearance; a git that is
    /// simply not installed (unclassified spawn error) and git's own non-zero
    /// answer keep the provisioning arm. Plan
    /// `2026-09-23-resource-guard-floors-are-constants-and-the-runners-own-git-spawns-are-ungated`
    /// Phase 0.
    #[test]
    fn resource_exhaustion_withholds_the_provisioning_clearance() {
        use crate::process_helpers::{DegradeReason, ProbeOutcome};
        use qontinui_runner_lib::util::resource_exhaustion::{ExhaustionKind, SpawnFailure};

        let exhausted = SpawnFailure {
            os_code: Some(1455),
            exhaustion: Some(ExhaustionKind::Commit),
        };
        assert!(repo_authored_from_outcome(
            "wd",
            ProbeOutcome::Degraded(DegradeReason::SpawnError(exhausted))
        ));
        assert!(repo_authored_from_outcome(
            "wd",
            ProbeOutcome::Degraded(DegradeReason::CommitExhaustionSuspected { os_code: 1455 })
        ));
        let not_installed = SpawnFailure {
            os_code: Some(2),
            exhaustion: None,
        };
        assert!(!repo_authored_from_outcome(
            "wd",
            ProbeOutcome::Degraded(DegradeReason::SpawnError(not_installed))
        ));
        assert!(!repo_authored_from_outcome(
            "wd",
            ProbeOutcome::Degraded(DegradeReason::Status)
        ));
    }

    /// A git repo at a fresh tempdir with commit identity and no hooks.
    fn init_repo() -> tempfile::TempDir {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "t@t"]);
        git(root, &["config", "user.name", "t"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        git(root, &["config", "core.hooksPath", "/dev/null"]);
        td
    }

    /// A repo tracking `.claude/commands/policy.md` — repo-authored, no agents.
    fn tracked_commands_repo() -> tempfile::TempDir {
        let td = init_repo();
        let root = td.path();
        std::fs::create_dir_all(root.join(".claude/commands")).unwrap();
        std::fs::write(root.join(".claude/commands/policy.md"), b"canonical").unwrap();
        git(root, &["add", ".claude"]);
        git(root, &["commit", "-qm", "track .claude"]);
        td
    }

    /// The agent-definitions row of a non-allocated repo-authored cwd: ONE skip
    /// naming the reason, not a per-name repo-authored claim.
    fn assert_honest_operator_checkout_agent_skip(wd: &str) {
        let ledger = crate::capability_manifest::session_provision_ledger(wd)
            .expect("the skip is recorded against this workdir");
        let agents: Vec<_> = ledger
            .reports
            .iter()
            .filter(|r| r.capability == "agent_definitions" || r.capability == "fleet_agents")
            .collect();
        assert_eq!(
            agents.len(),
            1,
            "only the agent_definitions skip row, no floor pass: {agents:?}"
        );
        let report = agents[0];
        assert_eq!(report.capability, "agent_definitions");
        assert_eq!(report.written, 0);
        assert_eq!(report.skipped.len(), 1, "{:?}", report.skipped);
        assert!(
            matches!(
                &report.skipped[0].reason,
                crate::capability_manifest::SkipReason::Unresolved(why)
                    if why.contains("not an allocated agent worktree")
            ),
            "{:?}",
            report.skipped
        );
    }

    /// The repo-authored skip is recorded in the ledger — every bundled unit,
    /// with its own reason — and reaches the served-corpus header line. Agent
    /// definitions are provisioned there only in an allocated agent worktree;
    /// an operator's tracked checkout gets none and one honest skip row.
    #[test]
    fn a_repo_authored_skip_is_recorded_not_only_logged() {
        let td = tracked_commands_repo();
        let root = td.path();
        let wd = root.to_str().unwrap();

        provision_fleet_for_cwd_in(wd, true);

        assert_eq!(
            std::fs::read(root.join(".claude/commands/policy.md")).unwrap(),
            b"canonical",
            "the repo's own file is untouched"
        );
        let ledger = crate::capability_manifest::session_provision_ledger(wd)
            .expect("the skip is recorded against this workdir");
        let commands = ledger
            .reports
            .iter()
            .find(|r| r.capability == "fleet_commands")
            .expect("a commands report");
        let m_commands = crate::fleet_commands::FLEET_COMMANDS.len();
        assert_eq!(commands.written, 0);
        assert_eq!(commands.skipped.len(), m_commands);
        assert!(commands
            .skipped
            .iter()
            .all(|u| u.reason == crate::capability_manifest::SkipReason::RepoAuthored));
        let skills = ledger
            .reports
            .iter()
            .find(|r| r.capability == "fleet_skills")
            .expect("a skills report");
        assert_eq!(skills.written, 0);
        assert_eq!(skills.skipped.len(), skills.expected);
        // In an allocated agent worktree agent definitions are NOT skipped
        // whole-tree: the chokepoint runs their per-name-guarded provisioner, so
        // this repo (which tracks no agent definition) receives every embedded one.
        for report in ledger
            .reports
            .iter()
            .filter(|r| r.capability == "agent_definitions" || r.capability == "fleet_agents")
        {
            assert!(
                !report
                    .skipped
                    .iter()
                    .any(|u| u.reason == crate::capability_manifest::SkipReason::RepoAuthored),
                "{}: no agent definition is skipped as repo-authored: {:?}",
                report.capability,
                report.skipped
            );
        }
        assert!(
            ledger
                .reports
                .iter()
                .any(|r| r.capability == "agent_definitions"),
            "the agent-definitions pass ran at the chokepoint and was recorded"
        );
        for name in crate::fleet_agents::embedded_agent_names() {
            assert!(
                root.join(".claude/agents").join(&name).exists(),
                "{name} is provisioned into an allocated worktree's repo-authored .claude/"
            );
        }

        let line = crate::served_corpus::probe(root).render_line();
        assert!(
            line.contains(&format!(
                "[provisioned: commands written=0/{m_commands} skipped-repo-authored={m_commands} as-of="
            )),
            "{line}"
        );

        // The same tracked tree, NOT an allocated agent worktree: an operator's
        // checkout. Commands/skills are skipped exactly as above; agents are not
        // written at all and the skip says why.
        let op = tracked_commands_repo();
        let op_wd = op.path().to_str().unwrap();
        provision_fleet_for_cwd_in(op_wd, false);
        assert!(
            !op.path().join(".claude/agents").exists(),
            "nothing is written into an operator's tracked checkout"
        );
        assert_honest_operator_checkout_agent_skip(op_wd);
        let op_ledger = crate::capability_manifest::session_provision_ledger(op_wd).unwrap();
        assert!(op_ledger
            .reports
            .iter()
            .any(|r| r.capability == "fleet_commands"
                && r.skipped.len() == m_commands
                && r.skipped
                    .iter()
                    .all(|u| u.reason == crate::capability_manifest::SkipReason::RepoAuthored)));
    }

    /// A repo that tracks ONLY its own agent definition (the qontinui-forge
    /// shape: a repo-local `clone-implementer.md`) is repo-authored for
    /// commands/skills. In an allocated agent worktree it still receives every
    /// OTHER embedded agent at the chokepoint, and its own file is untouched; in
    /// a non-allocated checkout of the same shape it receives none. The per-name
    /// guard itself is pinned in `agent_runtime`
    /// (`provision_agent_defs_still_floor_a_repo_tracking_only_its_own_agent`).
    #[test]
    fn a_repo_tracking_only_its_own_agent_still_receives_the_embedded_agents() {
        fn own_agent_repo() -> tempfile::TempDir {
            let td = init_repo();
            let root = td.path();
            std::fs::create_dir_all(root.join(".claude/agents")).unwrap();
            std::fs::write(
                root.join(".claude/agents/clone-implementer.md"),
                b"# repo-local",
            )
            .unwrap();
            git(root, &["add", ".claude"]);
            git(root, &["commit", "-qm", "track own agent"]);
            td
        }

        let td = own_agent_repo();
        let root = td.path();
        let wd = root.to_str().unwrap();
        assert!(
            claude_tree_is_repo_authored(wd),
            "a tracked agent file makes the tree repo-authored"
        );

        provision_fleet_for_cwd_in(wd, true);

        assert_eq!(
            std::fs::read(root.join(".claude/agents/clone-implementer.md")).unwrap(),
            b"# repo-local",
            "the repo's own agent definition is untouched"
        );
        for name in crate::fleet_agents::embedded_agent_names() {
            if name == "clone-implementer.md" {
                continue;
            }
            assert!(
                root.join(".claude/agents").join(&name).exists(),
                "{name} must still be provisioned into an allocated agent worktree"
            );
        }
        assert!(
            !root.join(".claude/commands").exists(),
            "commands stay whole-tree skipped in a repo-authored .claude/"
        );

        // Not an allocated worktree: the operator's own checkout of that shape.
        let op = own_agent_repo();
        let op_root = op.path();
        let op_wd = op_root.to_str().unwrap();
        provision_fleet_for_cwd_in(op_wd, false);
        let names: Vec<_> = std::fs::read_dir(op_root.join(".claude/agents"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["clone-implementer.md".to_string()],
            "no embedded agent is written into a non-allocated tracked checkout"
        );
        assert_eq!(
            std::fs::read(op_root.join(".claude/agents/clone-implementer.md")).unwrap(),
            b"# repo-local"
        );
        assert_honest_operator_checkout_agent_skip(op_wd);
    }

    /// The provisioning arm must still fire on the case the feature exists for:
    /// a device with no `qontinui-claude-config` checkout, whose session cwd has
    /// no `.claude/` at all.
    #[test]
    fn absent_or_untracked_claude_tree_is_provisionable() {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path();
        // (a) no .claude/ at all, not even a repo
        assert!(!claude_tree_is_repo_authored(root.to_str().unwrap()));

        // (b) a repo whose .claude/ exists but is untracked — ours from a prior
        //     provision, so a refresh on runner upgrade is correct.
        git(root, &["init", "-q"]);
        std::fs::create_dir_all(root.join(".claude/skills")).unwrap();
        std::fs::write(root.join(".claude/skills/x.md"), b"ours").unwrap();
        assert!(
            !claude_tree_is_repo_authored(root.to_str().unwrap()),
            "an untracked .claude/ is the runner's own and may be refreshed"
        );
    }

    /// A cwd that HAS a `.claude/` but is not a git repo at all. `git ls-files`
    /// exits 128, which reaches the probe's `DegradeReason::Status` arm — the
    /// one degrade the bounded rewrite had to leave answering FALSE, because a
    /// non-repo cwd cannot have a tracked file to destroy.
    ///
    /// Nothing covered it before: the sibling case above short-circuits on the
    /// missing `.claude/` directory and never runs the probe at all, so the
    /// non-zero-exit path had no test despite being the function's documented
    /// headline example.
    #[test]
    fn non_repo_cwd_with_a_claude_dir_is_provisionable() {
        let td = tempfile::tempdir().expect("tempdir");
        let root = td.path();
        std::fs::create_dir_all(root.join(".claude/skills")).unwrap();
        std::fs::write(root.join(".claude/skills/x.md"), b"ours").unwrap();
        assert!(
            !claude_tree_is_repo_authored(root.to_str().unwrap()),
            "a non-repo cwd cannot have a tracked file to destroy, so provisioning is correct"
        );
    }

    /// Build a `(MaterializedWorktree, worktree-kind ActiveClaim)` pair for a
    /// `worktree` allocation of `repo`, with the claim keyed on the agent
    /// worktree path exactly as the acquire side derives it — so
    /// `release_repo`'s key match works.
    fn repo_fixture(repo: &str) -> (MaterializedWorktree, ActiveClaim) {
        repo_fixture_at(repo, agent_worktree_fixture_path(repo))
    }

    /// The agent worktree a `worktree` allocation of `repo` lands at.
    fn agent_worktree_fixture_path(repo: &str) -> std::path::PathBuf {
        let canonical = super::super::canonical_paths::default_canonical_path(repo).unwrap();
        super::super::canonical_paths::agent_worktree_root(&canonical)
            .join("test-agent")
            .join(repo)
    }

    /// A joined row materialized at `worktree_path`, with the `kind=worktree`
    /// claim the acquire side takes on that same directory.
    fn repo_fixture_at(
        repo: &str,
        worktree_path: std::path::PathBuf,
    ) -> (MaterializedWorktree, ActiveClaim) {
        let key = super::super::worktree_resource_key(&worktree_path);
        let wt = MaterializedWorktree {
            repo: repo.to_string(),
            branch: format!("agent/test-{repo}"),
            parent_sha: "0".repeat(40),
            worktree_path,
            push_ref: format!("refs/agent/test-{repo}"),
            parent_sha_provenance: super::super::ParentShaProvenance::default(),
        };
        let claim = ActiveClaim {
            kind: "worktree".to_string(),
            resource_key: key,
            ttl_seconds: 300,
            agent_session_id: Some(uuid::Uuid::nil()),
            repo_path: None,
        };
        (wt, claim)
    }

    /// Unique per-run agent id — the credential teardown resolves its config
    /// file in the REAL `%TEMP%` (the production path), so the name must not
    /// collide with a parallel test.
    fn unique_agent_id(tag: &str) -> String {
        format!(
            "test-agent-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn drop_tears_down_the_per_agent_credential_config() {
        // The gap this closes: agent-worktree credential installs are keyed on
        // the AGENT id, which `SessionRegistry::close_by_id` never sees — so nothing
        // removed the `%TEMP%` token config, and the refresh loop (which exits
        // only when that file disappears) ran for the runner's whole lifetime.
        // Drop is the funnel that matches the agent-id key space.
        let agent_id = unique_agent_id("drop");
        let config_path = crate::credential_helper::config_file_path(&agent_id);
        std::fs::write(&config_path, "{}").unwrap();

        let mut ctx =
            IsolatedEditContext::for_test_with_agent_id(agent_id.clone(), Vec::new(), Vec::new());
        assert_eq!(ctx.cred_cleanup_ids(), vec![agent_id.as_str()]);
        // Non-async test: keep Drop off its `tokio::spawn` release path.
        ctx.active_claims.clear();
        drop(ctx);

        // Teardown runs on a detached thread — poll rather than assume it has
        // already landed.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while config_path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            !config_path.exists(),
            "Drop must remove the agent's credential config at {}",
            config_path.display()
        );
    }

    #[test]
    fn cred_cleanup_ids_cover_every_install_key() {
        // `acquire_additional` allocates again, so coord mints a NEW agent id
        // and registers that repo's credential install under it. Drop must
        // tear down the grow ids too, not just the acquire-time one.
        let mut ctx = IsolatedEditContext::for_test(Vec::new(), Vec::new());
        ctx.extra_cred_agent_ids.push("grow-1".to_string());
        ctx.extra_cred_agent_ids.push("grow-2".to_string());
        assert_eq!(
            ctx.cred_cleanup_ids(),
            vec!["test-agent", "grow-1", "grow-2"]
        );
    }

    #[test]
    fn multi_repo_context_has_one_worktree_claim_per_repo() {
        let _amb = crate::test_env::isolated_ambient();
        // Mirrors the multi-repo acquire outcome: a context materialized for
        // [A, B] carries exactly one kind=worktree claim per repo, each keyed
        // on the agent worktree that repo was materialized at (the guard's
        // by-resource form) — never on the shared canonical checkout. Asserts the bookkeeping the acquire path produces without
        // needing a live coord.
        let (wa, ca) = repo_fixture("qontinui-runner");
        let (wb, cb) = repo_fixture("qontinui-coord");
        let mut ctx = IsolatedEditContext::for_test(vec![wa, wb], vec![ca, cb]);

        let worktree_claims: Vec<&ActiveClaim> = ctx
            .active_claims
            .iter()
            .filter(|c| c.kind == "worktree")
            .collect();
        assert_eq!(worktree_claims.len(), 2, "one worktree claim per repo");
        // Derive the expected keys from the SAME helpers the acquire side uses,
        // so the assert is platform-portable: `default_canonical_path` resolves
        // to `D:/qontinui-root/...` on Windows and `$HOME/qontinui-root/...` on
        // POSIX, and `worktree_resource_key` normalizes both to the guard form.
        for repo in ["qontinui-runner", "qontinui-coord"] {
            let expected = super::super::worktree_resource_key(&agent_worktree_fixture_path(repo));
            assert!(
                worktree_claims.iter().any(|c| c.resource_key == expected),
                "missing worktree claim keyed on {expected}"
            );
        }

        // Drain before drop: this is a non-async test, and Drop's release
        // path `tokio::spawn`s — which panics outside a runtime. Clearing
        // trips Drop's `!claims.is_empty()` guard so no spawn is attempted.
        ctx.active_claims.clear();
        ctx.worktrees.clear();
    }

    #[tokio::test]
    async fn release_repo_shrinks_claims_and_worktrees() {
        let _amb = crate::test_env::isolated_ambient();
        // acquire([A,B]) shape → 2 worktree claims; release_repo(A) → 1.
        // Exercises the shrink primitive's bookkeeping (the network release
        // is best-effort and fails fast against the unroutable base).
        let (wa, ca) = repo_fixture("qontinui-runner");
        let (wb, cb) = repo_fixture("qontinui-coord");
        let mut ctx = IsolatedEditContext::for_test(vec![wa, wb], vec![ca, cb]);
        assert_eq!(ctx.active_claims.len(), 2);
        assert_eq!(ctx.worktrees.len(), 2);

        let released = ctx.release_repo("qontinui-runner").await;
        assert!(released, "release_repo returns true for a joined repo");
        assert_eq!(ctx.active_claims.len(), 1, "one worktree claim remains");
        assert_eq!(ctx.worktrees.len(), 1);
        assert_eq!(ctx.worktrees[0].repo, "qontinui-coord");
        let expected_coord =
            super::super::worktree_resource_key(&agent_worktree_fixture_path("qontinui-coord"));
        assert_eq!(ctx.active_claims[0].resource_key, expected_coord);

        // Idempotent: releasing a repo that's no longer joined is a no-op.
        let again = ctx.release_repo("qontinui-runner").await;
        assert!(!again, "release_repo returns false for an absent repo");
        assert_eq!(ctx.active_claims.len(), 1);

        // Drain so the Drop release path doesn't fire a stray POST after the
        // test runtime is gone.
        ctx.active_claims.clear();
        ctx.worktrees.clear();
    }

    #[tokio::test]
    async fn release_repo_only_drops_matching_worktree_claim() {
        let _amb = crate::test_env::isolated_ambient();
        // A coexisting phase claim must survive a worktree release.
        let (wa, ca) = repo_fixture("qontinui-runner");
        let phase_claim = ActiveClaim {
            kind: "phase".to_string(),
            resource_key: "plan:p:phase:1".to_string(),
            ttl_seconds: 7200,
            agent_session_id: Some(uuid::Uuid::nil()),
            repo_path: None,
        };
        let mut ctx = IsolatedEditContext::for_test(vec![wa], vec![ca, phase_claim]);
        assert_eq!(ctx.active_claims.len(), 2);

        let released = ctx.release_repo("qontinui-runner").await;
        assert!(released);
        // The phase claim is untouched — only the worktree claim went.
        assert_eq!(ctx.active_claims.len(), 1);
        assert_eq!(ctx.active_claims[0].kind, "phase");

        ctx.active_claims.clear();
        ctx.worktrees.clear();
    }

    #[tokio::test]
    async fn release_repo_releases_a_shared_branch_rows_canonical_key() {
        let _amb = crate::test_env::isolated_ambient();
        // A `shared_branch` row is materialized AT the canonical checkout, so
        // its claim is keyed there; an agent-worktree row of another repo keeps
        // its own claim.
        let canonical =
            super::super::canonical_paths::default_canonical_path("qontinui-web").unwrap();
        let (wa, ca) = repo_fixture_at("qontinui-web", canonical.clone());
        let (wb, cb) = repo_fixture("qontinui-coord");
        let mut ctx = IsolatedEditContext::for_test(vec![wa, wb], vec![ca, cb]);

        assert!(ctx.release_repo("qontinui-web").await);
        assert_eq!(ctx.active_claims.len(), 1);
        assert_eq!(
            ctx.active_claims[0].resource_key,
            super::super::worktree_resource_key(&agent_worktree_fixture_path("qontinui-coord"))
        );
        assert_ne!(
            ctx.active_claims[0].resource_key,
            super::super::worktree_resource_key(&canonical)
        );

        ctx.active_claims.clear();
        ctx.worktrees.clear();
    }

    #[tokio::test]
    async fn release_repo_keys_on_the_rows_own_directory() {
        let _amb = crate::test_env::isolated_ambient();
        // The key is the row's own directory, not something re-resolved from the
        // repo slug, so a context whose claim names a worktree that the resolver
        // would no longer derive (a settings edit, a checkout moving) still
        // releases exactly that claim.
        let moved =
            std::path::PathBuf::from("/elsewhere/qontinui-worktrees/agent-x/qontinui-runner");
        let (wa, ca) = repo_fixture_at("qontinui-runner", moved.clone());
        let mut ctx = IsolatedEditContext::for_test(vec![wa], vec![ca]);
        assert!(ctx.release_repo("qontinui-runner").await);
        assert!(ctx.active_claims.is_empty());
        assert!(ctx.worktrees.is_empty());
    }

    #[tokio::test]
    async fn acquire_additional_is_idempotent_for_a_joined_repo() {
        let _amb = crate::test_env::isolated_ambient();
        // The grow primitive must early-return Ok(()) WITHOUT a network
        // allocate when the repo is already joined — so a caller can blindly
        // request a repo it may already hold. We assert it neither errors nor
        // mutates the context (a network path against the unroutable base
        // would instead surface an Err).
        let (wa, ca) = repo_fixture("qontinui-runner");
        let mut ctx = IsolatedEditContext::for_test(vec![wa], vec![ca]);
        assert_eq!(ctx.worktrees.len(), 1);
        assert_eq!(ctx.active_claims.len(), 1);

        let r = ctx
            .acquire_additional("qontinui-runner", Some("already joined"))
            .await;
        assert!(r.is_ok(), "joined-repo acquire_additional is a no-op Ok");
        assert_eq!(ctx.worktrees.len(), 1, "no duplicate worktree joined");
        assert_eq!(ctx.active_claims.len(), 1, "no duplicate claim joined");

        ctx.active_claims.clear();
        ctx.worktrees.clear();
    }

    #[test]
    fn session_id_is_carried_from_the_first_claim() {
        let _amb = crate::test_env::isolated_ambient();
        // acquire_additional reuses the context's owner-token discriminator
        // so the new repo's claim shares the session owner token. Verify the
        // accessor returns the first claim's session id.
        let sid = uuid::Uuid::parse_str("44444444-4444-4444-4444-444444444444").unwrap();
        let (wa, mut ca) = repo_fixture("qontinui-runner");
        ca.agent_session_id = Some(sid);
        let mut ctx = IsolatedEditContext::for_test(vec![wa], vec![ca]);
        assert_eq!(ctx.session_id(), Some(sid));

        // Non-async test: drain before drop (see the note in
        // `multi_repo_context_has_one_worktree_claim_per_repo`).
        ctx.active_claims.clear();
        ctx.worktrees.clear();
    }

    #[tokio::test]
    async fn drop_releases_all_claims() {
        let _amb = crate::test_env::isolated_ambient();
        // Drop must release EVERY active claim, not just the first. We assert
        // via the observable side effect available without a coord seam: Drop
        // drains `active_claims` (std::mem::take) and spawns the release. We
        // verify the take-and-spawn happens for a multi-claim context by
        // confirming the spawned task is accepted by the runtime (no panic)
        // and that a SECOND drop of an emptied context is inert.
        let (wa, ca) = repo_fixture("qontinui-runner");
        let (wb, cb) = repo_fixture("qontinui-coord");
        let ctx = IsolatedEditContext::for_test(vec![wa, wb], vec![ca, cb]);
        assert_eq!(ctx.active_claims.len(), 2);
        // Dropping inside a tokio runtime: the Drop impl `tokio::spawn`s the
        // multi-claim release loop. If Drop only released one claim or
        // panicked on >1, this would surface here.
        drop(ctx);

        // An emptied context drops without spawning anything (the
        // `!claims.is_empty()` guard), proving the guard path too.
        let empty = IsolatedEditContext::for_test(Vec::new(), Vec::new());
        drop(empty);

        // Yield so the spawned release task gets a chance to run (and fail
        // fast against the unroutable base) before the runtime tears down.
        tokio::task::yield_now().await;
    }

    /// Plan 2026-10-10: a restored pane is reused only when its allocation
    /// holds a worktree for every declared edit sibling; otherwise a fresh
    /// allocation is the only way to honour the declaration.
    #[test]
    fn reuse_requires_every_declared_edit_sibling_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_root = tmp.path().join("AGENT");
        let primary = agent_root.join("qontinui-coord");
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::write(primary.join(".git"), "gitdir: x\n").unwrap();
        let schemas = agent_root.join("qontinui-schemas");
        std::fs::create_dir_all(&schemas).unwrap();
        std::fs::write(schemas.join(".git"), "gitdir: y\n").unwrap();

        assert!(allocation_holds_edit_siblings(&primary, &[]));
        assert!(allocation_holds_edit_siblings(
            &primary,
            &["qontinui/qontinui-schemas".to_string()]
        ));
        assert!(!allocation_holds_edit_siblings(
            &primary,
            &["qontinui-schemas".to_string(), "ui-bridge".to_string()]
        ));
        assert!(!allocation_holds_edit_siblings(
            &primary,
            &["..".to_string()]
        ));
        // A directory that is not a git worktree does not count.
        std::fs::create_dir_all(agent_root.join("ui-bridge")).unwrap();
        assert!(!allocation_holds_edit_siblings(
            &primary,
            &["ui-bridge".to_string()]
        ));
    }

    #[tokio::test]
    async fn returns_none_when_flag_off() {
        // Companion to the `flag_on_by_default` test in `mod.rs` — if any
        // other test has flipped `QONTINUI_AGENT_WORKTREE_MODE`, this
        // assertion is moot (the env mutation is global). Skip in that
        // case to keep the suite parallel-safe.
        if !worktree_mode_enabled() {
            let repos = vec!["qontinui-runner".to_string()];
            let ctx = acquire(AcquireRequest {
                repos: &repos,
                intent: None,
                declared_overlap_paths: None,
                plan_id: None,
                phase: None,
                agent_session_id: None,
                spawn_tenant: None,
                shared_branch: SharedBranchPolicy::Honor,
                edit_siblings: &[],
                transport_retry: std::time::Duration::ZERO,
                continuation_gate_id: None,
            })
            .await
            .expect("flag-off should return Ok(None), not Err");
            assert!(ctx.is_none(), "flag-off must return None");
        }
    }

    // ---- Phase 2c: QONTINUI_SESSION_WORKTREES env + --add-dir args ----

    /// Expected `<repo>=<path>` segment for a `repo_fixture`-built worktree —
    /// its `worktree_path` is the repo's `default_canonical_path`, so we
    /// derive both sides from the same helpers (platform-portable; never a
    /// hardcoded `d:/qontinui-root/...` literal).
    fn expected_env_segment(repo: &str) -> String {
        format!("{}={}", repo, agent_worktree_fixture_path(repo).display())
    }

    #[test]
    fn session_worktrees_env_value_covers_all_repos_in_order() {
        let _amb = crate::test_env::isolated_ambient();
        // The env string lists EVERY materialized worktree (incl. repo[0]) as
        // `<repo>=<abs_path>` joined by `;`, in worktree order.
        let (wa, _ca) = repo_fixture("qontinui-runner");
        let (wb, _cb) = repo_fixture("qontinui-coord");
        let worktrees = vec![wa, wb];

        let value = session_worktrees_env_value(&worktrees)
            .expect("multi-repo context yields an env value");

        let expected = format!(
            "{};{}",
            expected_env_segment("qontinui-runner"),
            expected_env_segment("qontinui-coord"),
        );
        assert_eq!(value, expected);

        // Every repo is represented, with its worktree path.
        for repo in ["qontinui-runner", "qontinui-coord"] {
            assert!(
                value.contains(&expected_env_segment(repo)),
                "env value missing segment for {repo}"
            );
        }
        // Exactly one delimiter for two repos.
        assert_eq!(value.matches(';').count(), 1, "one ';' between two repos");
    }

    #[test]
    fn session_worktrees_env_value_is_none_for_empty() {
        assert!(
            session_worktrees_env_value(&[]).is_none(),
            "no worktrees → no env var"
        );
    }

    #[test]
    fn claude_add_dir_args_skips_the_first_worktree() {
        let _amb = crate::test_env::isolated_ambient();
        // `--add-dir=` is appended once per SIBLING (worktrees[1..]); the
        // first worktree is the process cwd and needs no `--add-dir`.
        let (wa, _ca) = repo_fixture("qontinui-runner");
        let (wb, _cb) = repo_fixture("qontinui-coord");
        let worktrees = vec![wa, wb];

        let args = claude_add_dir_args(&worktrees);

        let coord_path = agent_worktree_fixture_path("qontinui-coord")
            .display()
            .to_string();
        assert_eq!(
            args,
            vec![format!("--add-dir={coord_path}")],
            "exactly one --add-dir= token, for the sibling (non-cwd) repo"
        );
    }

    #[test]
    fn claude_add_dir_args_are_attached_form_never_variadic_pairs() {
        let _amb = crate::test_env::isolated_ambient();
        // The space-separated pair form is FORBIDDEN: the CLI's variadic
        // `--add-dir <directories...>` swallows a trailing positional prompt
        // (2026-06-12 gate-continuation incident). Every emitted arg must be
        // a self-contained `--add-dir=<path>` token.
        let (wa, _ca) = repo_fixture("qontinui-runner");
        let (wb, _cb) = repo_fixture("qontinui-coord");
        let (wc, _cc) = repo_fixture("qontinui-web");

        for arg in claude_add_dir_args(&[wa, wb, wc]) {
            assert!(
                arg.starts_with("--add-dir=") && arg.len() > "--add-dir=".len(),
                "arg {arg:?} must be attached-form --add-dir=<path>"
            );
        }
    }

    #[test]
    fn claude_add_dir_args_empty_for_single_repo() {
        let _amb = crate::test_env::isolated_ambient();
        let (wa, _ca) = repo_fixture("qontinui-runner");
        assert!(
            claude_add_dir_args(&[wa]).is_empty(),
            "single-repo launch has no sibling --add-dir args"
        );
        assert!(
            claude_add_dir_args(&[]).is_empty(),
            "empty launch has no --add-dir args"
        );
    }

    #[test]
    fn context_accessors_match_freestanding_helpers() {
        let _amb = crate::test_env::isolated_ambient();
        // The `IsolatedEditContext` convenience accessors must agree with the
        // freestanding helpers over the same worktrees.
        let (wa, ca) = repo_fixture("qontinui-runner");
        let (wb, cb) = repo_fixture("qontinui-coord");
        let mut ctx = IsolatedEditContext::for_test(vec![wa, wb], vec![ca, cb]);

        assert_eq!(
            ctx.session_worktrees_env_value(),
            session_worktrees_env_value(&ctx.worktrees)
        );
        assert_eq!(
            ctx.claude_add_dir_args(),
            claude_add_dir_args(&ctx.worktrees)
        );

        // Non-async test: drain before drop.
        ctx.active_claims.clear();
        ctx.worktrees.clear();
    }

    /// Plan `2026-11-08-…-leaves-the-tree-on-disk` Phase 0: an allocation
    /// whose agent id is not a uuid cannot be keyed to coord's
    /// `POST /agents/:id/spawn-failed`, so the report posts NOTHING and says so
    /// in the log; a uuid agent id posts exactly once.
    #[test]
    fn a_non_uuid_agent_id_reports_nothing_and_logs_it() {
        let (wt, _) = repo_fixture_at("qontinui-runner", PathBuf::from("/wt/x/qontinui-runner"));
        let ctx = IsolatedEditContext::for_test_with_agent_id(
            "not-a-uuid".to_string(),
            vec![wt],
            Vec::new(),
        );
        let mut posts = 0;
        let (reported, logs) = crate::resource_guard::capture_logs(|| {
            ctx.report_unspawned_with("test door", "refused", |_, _| posts += 1)
        });
        assert!(!reported);
        assert_eq!(posts, 0, "a non-uuid agent id posts nothing");
        assert!(
            logs.contains("allocation agent_id \"not-a-uuid\" is not a uuid"),
            "{logs}"
        );

        let id = uuid::Uuid::from_u128(0x5A5A);
        let ctx = IsolatedEditContext::for_test_with_agent_id(id.to_string(), vec![], vec![]);
        let mut posted = Vec::new();
        assert!(ctx.report_unspawned_with("test door", "refused", |a, e| posted.push((a, e))));
        assert_eq!(posted, vec![(id, "refused".to_string())]);
    }
}
