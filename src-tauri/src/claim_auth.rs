//! Which credential a coord **claim write** presents.
//!
//! Plan `2026-10-15-main-merge-claims-are-takeable-by-any-caller` Phase 4a.
//!
//! Every runner write to coord's `/claims/{acquire,heartbeat,release}` doors
//! goes through [`attach_claim_auth`]. It exists because the general seam,
//! [`crate::auth::attach_device_auth_for`], applies the D2 degrade rule: a
//! [`TenantScope::Unresolved`] write on a device bound to more than one tenant
//! is sent with NO bearer, so that the default binding's slot never files a
//! tenant-owned row under the wrong tenant. At the claim doors that degrade is
//! the wrong answer: coord is moving to refuse claim writes that do not prove
//! the device they name (the plan's Phase 5), and an unauthenticated write
//! proves nothing.
//!
//! At the claim doors a paired-device bearer is **evidence of the device, not
//! of the tenant** (the plan's D4). The claim's tenancy comes from the body's
//! `tenant_id` when the caller declares one, and otherwise coord derives it
//! from the resource and the device's bindings (D5) — never from which slot
//! happened to sign the bearer. So presenting the default binding's slot on an
//! unresolved claim carries none of the cross-tenant hazard D2 exists for.
//!
//! | Scope | Bearer presented | Body `tenant_id` |
//! |---|---|---|
//! | `Owned(t)` | `t`'s slot (never another tenant's on a miss) | `t` |
//! | `Device` | the default binding's slot | none |
//! | `Unresolved` | the default binding's slot, on every device shape | none |
//! | `Unbacked(t)` | the default binding's slot | none |
//!
//! The body rule is unchanged: callers keep declaring
//! [`TenantScope::declared_tenant`], which is `Some` only for `Owned`.
//!
//! The bearer is resolved through `auth`'s own counted core
//! (`count_and_resolve_bearer`), so claim writes stay inside the data-plane
//! coverage counters. A non-claim write keeps calling `attach_device_auth_for`
//! and keeps D2 untouched.

use crate::auth::TenantScope;

/// The scope whose slot a claim write PRESENTS for a caller's `scope`.
///
/// Only `Owned` selects a tenant's slot. Every other scope presents the
/// default binding's slot as device proof — see the module table.
pub(crate) fn presentation_scope(scope: TenantScope) -> TenantScope {
    match scope {
        TenantScope::Device | TenantScope::Unresolved | TenantScope::Unbacked(_) => {
            TenantScope::Device
        }
        // `Owned`: the only scope that names a slot, passed through unchanged.
        owned => owned,
    }
}

/// Attach the device credential a coord claim write presents.
///
/// `scope` is the CLAIM's tenant scope, the same value the caller uses for the
/// body's `tenant_id` (via [`TenantScope::declared_tenant`]). Never fatal: with
/// no credential held at all (an unpaired runner) the builder is returned
/// unchanged, exactly as [`crate::auth::attach_device_auth_for`] does.
///
/// The token only ever moves into the request header.
pub fn attach_claim_auth(
    rb: reqwest::RequestBuilder,
    scope: TenantScope,
) -> reqwest::RequestBuilder {
    match crate::auth::count_and_resolve_bearer(presentation_scope(scope)) {
        Some(token) => rb.header("Authorization", format!("Bearer {token}")),
        None => rb,
    }
}

/// How long a claim write waits for the repo -> tenant lookup before it goes
/// out with the scope it already had.
///
/// Waiting stops here; the lookup does not. It runs detached (see
/// [`refine_scope`]), so a slow coord read still completes and lands in
/// `repo_tenant`'s caches, and the next claim write for that repo reads the
/// warm cache instead of paying this wait again. While coord stays slower
/// than this on every read, each claim write pays it once.
const REPO_TENANT_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// Refine a claim's scope from the resource it names, when the caller could
/// not name the tenant itself.
///
/// A `worktree` claim names a checkout, which names a repo, and the runner's
/// repo tenant resolver (`repo_detection::tenant_scope_for_path`) answers which
/// bound tenant owns it. `repo_path` is the checkout path AS THE CALLER HELD
/// IT (`ClaimSpawnContext::repo_path`): the claim's `resource_key` is
/// lowercased for the guard, so a path rebuilt from it names no directory on a
/// case-sensitive filesystem.
///
/// Only an `Owned` answer replaces the caller's scope: an `Owned` scope the
/// caller already holds (the session's spawn tenant) wins, and any other
/// resolver answer leaves the scope as it was. Plan-keyed kinds (`phase`,
/// `semantic_resource`) carry the session's spawn tenant already and name no
/// path, so they are not looked up.
pub async fn claim_scope_for_resource(
    scope: TenantScope,
    kind: &str,
    repo_path: Option<&std::path::Path>,
) -> TenantScope {
    refine_scope(
        scope,
        kind,
        repo_path,
        REPO_TENANT_BUDGET,
        repo_scope_for_path,
    )
    .await
}

/// [`claim_scope_for_resource`] with the budget and resolver injected, so
/// every arm is testable without git or coord.
///
/// The resolver runs in its OWN task. Dropping a timed-out `timeout(.., fut)`
/// would drop the lookup with it, and the canonical-repo cache stores an
/// answer only when its fetch completes, so a coord read slower than the
/// budget would never be cached and every claim write would pay the budget
/// again. A spawned task outlives the waiter that gave up on it.
async fn refine_scope<F, Fut>(
    scope: TenantScope,
    kind: &str,
    repo_path: Option<&std::path::Path>,
    budget: std::time::Duration,
    resolve: F,
) -> TenantScope
where
    F: FnOnce(std::path::PathBuf) -> Fut,
    Fut: std::future::Future<Output = TenantScope> + Send + 'static,
{
    // `declared_tenant` is `Some` exactly for `Owned`.
    if scope.declared_tenant().is_some() || kind != "worktree" {
        return scope;
    }
    // Never spawn `git` for a path that is not there.
    let Some(path) = repo_path.filter(|p| p.is_dir()) else {
        return scope;
    };
    let lookup = tokio::spawn(resolve(path.to_path_buf()));
    match tokio::time::timeout(budget, lookup).await {
        // Only an `Owned` answer (already gated on this device holding a
        // usable slot for it by the resolver) replaces the scope.
        Ok(Ok(resolved)) if resolved.declared_tenant().is_some() => resolved,
        _ => scope,
    }
}

/// The production resolver. Test builds never reach git or coord from here:
/// the resolver's coord read is a live HTTP call, and a unit test whose
/// worktree path is a real checkout would otherwise make it.
#[cfg(not(test))]
async fn repo_scope_for_path(path: std::path::PathBuf) -> TenantScope {
    crate::repo_detection::tenant_scope_for_path(&path).await
}

#[cfg(test)]
async fn repo_scope_for_path(_path: std::path::PathBuf) -> TenantScope {
    TenantScope::Unresolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{
        select_device_bearer_result_with, select_scoped_bearer_lazy, AuthManager,
        MeasuredBindingCount,
    };
    use crate::secure_storage::SecureStorage;
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    /// A hermetic two-binding device: a default slot plus tenant A's and
    /// tenant B's slots, over a temp-dir store with no keychain.
    struct TwoBindings {
        mgr: AuthManager,
        a: Uuid,
        b: Uuid,
        default_jwt: String,
        jwt_b: String,
    }

    fn jwt_for(tag: &str) -> String {
        use base64::Engine as _;
        let exp = chrono::Utc::now().timestamp() + 3 * 60 * 60;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"sub":"{tag}","exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    fn two_bindings(test_name: &str) -> TwoBindings {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_claim_auth");
        let path = dir.join(format!("{test_name}.enc"));
        let _ = std::fs::remove_file(&path);
        let mgr = AuthManager::with_storage_no_keychain(SecureStorage::with_path(path).unwrap());
        let a = Uuid::from_bytes([0xA7; 16]);
        let b = Uuid::from_bytes([0xB7; 16]);
        let default_jwt = jwt_for("default.jwt");
        mgr.store_tokens(&default_jwt, "").unwrap();
        mgr.store_tenant_device_jwt(&a, &jwt_for("jwt.a")).unwrap();
        let jwt_b = jwt_for("jwt.b");
        mgr.store_tenant_device_jwt(&b, &jwt_b).unwrap();
        TwoBindings {
            mgr,
            a,
            b,
            default_jwt,
            jwt_b,
        }
    }

    /// What a CLAIM write presents on a device with `count` bindings, over an
    /// injected store AND an injected binding count.
    ///
    /// [`presentation_scope`] yields only `Owned` or `Device`, and for those
    /// two `select_scoped_bearer_lazy` is exactly `select_device_bearer_result`
    /// with the owned tenant or none. That function measures the binding count
    /// by reading the box's real `paired_user.json`; its `_with` form takes the
    /// count instead, so these tests never touch the machine's secure-storage
    /// dir.
    fn claim_bearer(d: &TwoBindings, scope: TenantScope, count: usize) -> Option<String> {
        let tenant = presentation_scope(scope).declared_tenant();
        select_device_bearer_result_with(
            &d.mgr,
            tenant.as_ref(),
            Some(d.a),
            MeasuredBindingCount::Measured(count),
        )
        .ok()
    }

    #[test]
    fn an_unresolved_claim_write_carries_a_bearer_on_a_multi_bound_device() {
        let d = two_bindings("unresolved_claim_has_bearer");
        assert_eq!(
            claim_bearer(&d, TenantScope::Unresolved, 2).as_deref(),
            Some(d.default_jwt.as_str()),
            "an unresolved claim write must present the default slot as device proof"
        );
        // And it declares no tenant in the body: the body rule is unchanged.
        assert_eq!(TenantScope::Unresolved.declared_tenant(), None);
    }

    #[test]
    fn an_owned_claim_write_carries_that_tenants_slot() {
        let d = two_bindings("owned_claim_has_tenant_slot");
        assert_eq!(
            claim_bearer(&d, TenantScope::Owned(d.b), 2).as_deref(),
            Some(d.jwt_b.as_str())
        );
        assert_eq!(TenantScope::Owned(d.b).declared_tenant(), Some(d.b));
    }

    #[test]
    fn a_non_claim_unresolved_write_still_sends_none_on_a_multi_bound_device() {
        // The D2 rule everywhere else is untouched: the general seam's
        // selection for the same scope and store is still no bearer.
        let d = two_bindings("non_claim_unresolved_sends_none");
        assert_eq!(
            select_scoped_bearer_lazy(&d.mgr, TenantScope::Unresolved, Some(d.a), || 2),
            None
        );
    }

    #[test]
    fn a_claim_device_scope_presents_what_attach_device_auth_presents() {
        // `looping_agent_coord.rs` (whose slot logic lives in
        // `looping_agent/lease.rs` / `holder.rs`) writes its slot leases
        // through `attach_device_auth`, i.e. `TenantScope::Device`. A claim
        // write through this module with the same scope presents the same
        // slot, so those writers already present device proof.
        //
        // `attach_device_auth`'s `Device` selection is
        // `select_device_bearer_result(am, None, default)`, i.e. this `_with`
        // call with the box's measured count, which the `None` arm never
        // consults; the count is injected so the box is never read.
        let d = two_bindings("device_scope_matches_attach_device_auth");
        let general = select_device_bearer_result_with(
            &d.mgr,
            None,
            Some(d.a),
            MeasuredBindingCount::Measured(2),
        )
        .ok();
        assert_eq!(claim_bearer(&d, TenantScope::Device, 2), general);
        assert_eq!(general.as_deref(), Some(d.default_jwt.as_str()));
    }

    #[test]
    fn an_unbacked_claim_write_presents_device_proof_and_declares_nothing() {
        let d = two_bindings("unbacked_claim_device_proof");
        let foreign = Uuid::from_bytes([0xC7; 16]);
        assert_eq!(
            claim_bearer(&d, TenantScope::Unbacked(foreign), 2).as_deref(),
            Some(d.default_jwt.as_str())
        );
        assert_eq!(TenantScope::Unbacked(foreign).declared_tenant(), None);
    }

    /// A resolver the test asserts is never called. It panics in the CALL,
    /// not in the returned future: the future runs in a spawned task, where a
    /// panic would only read as a failed lookup.
    fn never(why: &'static str) -> impl FnOnce(PathBuf) -> std::future::Ready<TenantScope> {
        move |_| panic!("resolver must not run: {why}")
    }

    const BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

    #[tokio::test]
    async fn a_worktree_claim_takes_the_repo_owner_only_when_the_caller_had_none() {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_claim_auth_repo");
        let owner = Uuid::from_bytes([0xD7; 16]);
        let session = Uuid::from_bytes([0xE7; 16]);
        let path = Some(dir.as_path());

        // Unresolved + a repo the resolver attributes -> Owned(owner).
        let got = refine_scope(TenantScope::Unresolved, "worktree", path, BUDGET, |_| {
            std::future::ready(TenantScope::Owned(owner))
        })
        .await;
        assert_eq!(got, TenantScope::Owned(owner));

        // A caller-known tenant wins; the resolver is not consulted.
        let got = refine_scope(
            TenantScope::Owned(session),
            "worktree",
            path,
            BUDGET,
            never("the caller named the tenant"),
        )
        .await;
        assert_eq!(got, TenantScope::Owned(session));

        // A non-Owned resolver answer leaves the scope as it was.
        let got = refine_scope(TenantScope::Unresolved, "worktree", path, BUDGET, |_| {
            std::future::ready(TenantScope::Unbacked(Uuid::from_bytes([0xF7; 16])))
        })
        .await;
        assert_eq!(got, TenantScope::Unresolved);

        // Plan-keyed kinds, absent paths and no path at all are never looked up.
        let missing = Path::new("/no/such/dir/x");
        for (kind, p) in [
            ("phase", path),
            ("worktree", Some(missing)),
            ("worktree", None),
        ] {
            let got =
                refine_scope(TenantScope::Unresolved, kind, p, BUDGET, never("no lookup")).await;
            assert_eq!(got, TenantScope::Unresolved);
        }
    }

    #[tokio::test]
    async fn a_mixed_case_worktree_path_is_resolved_from_the_callers_path_not_the_key() {
        // The claim key is lowercased for the coord guard; the path the
        // resolver sees must be the checkout as the caller held it.
        let root = crate::test_env::process_scratch_dir("qontinui_test_claim_auth_case");
        let checkout = root.join("MixedCase").join("Qontinui-Runner");
        std::fs::create_dir_all(&checkout).unwrap();
        let ctx = crate::agent_worktree::ClaimSpawnContext::worktree_for_path(&checkout, None);
        assert_eq!(ctx.repo_path.as_deref(), Some(checkout.as_path()));
        // On a case-sensitive filesystem the key names no directory, which is
        // exactly why the key cannot be the resolver's input.
        if cfg!(target_os = "linux") {
            assert!(!Path::new(&ctx.resource_key).is_dir());
        }

        let owner = Uuid::from_bytes([0xA9; 16]);
        let expected = checkout.clone();
        let got = refine_scope(
            TenantScope::Unresolved,
            ctx.kind,
            ctx.repo_path.as_deref(),
            BUDGET,
            move |seen| {
                assert_eq!(seen, expected, "the resolver must see the caller's path");
                std::future::ready(TenantScope::Owned(owner))
            },
        )
        .await;
        assert_eq!(got, TenantScope::Owned(owner));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_slower_than_the_budget_still_runs_to_its_end() {
        // The claim stops waiting at the budget, but the lookup is not
        // cancelled: it completes in its own task, which is what lets the
        // repo-tenant cache store a slow answer for the next claim write.
        let dir = crate::test_env::process_scratch_dir("qontinui_test_claim_auth_slow");
        let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = finished.clone();
        let got = refine_scope(
            TenantScope::Unresolved,
            "worktree",
            Some(dir.as_path()),
            BUDGET,
            move |_| async move {
                tokio::time::sleep(BUDGET * 2).await;
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                TenantScope::Owned(Uuid::from_bytes([0xB9; 16]))
            },
        )
        .await;
        assert_eq!(
            got,
            TenantScope::Unresolved,
            "the waiter gives up at the budget"
        );
        assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));

        tokio::time::sleep(BUDGET * 2).await;
        assert!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            "the lookup must outlive the waiter that gave up on it"
        );
    }
}
