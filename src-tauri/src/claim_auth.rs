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

/// Upper bound on the repo → tenant lookup a claim write may wait for. The
/// lookup is cached, so this is paid at most once per cache TTL; past it the
/// claim goes out with the scope it already had.
const REPO_TENANT_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// Refine a claim's scope from the resource it names, when the caller could
/// not name the tenant itself.
///
/// A `worktree` claim is keyed by a checkout path, which names a repo, and the
/// runner's repo tenant resolver (`repo_detection::tenant_scope_for_path`)
/// answers which bound tenant owns it. Only an `Owned` answer replaces the
/// caller's scope: an `Owned` scope the caller already holds (the session's
/// spawn tenant) wins, and any other resolver answer leaves the scope as it
/// was. Plan-keyed kinds (`phase`, `semantic_resource`) carry the session's
/// spawn tenant already, so they are not looked up.
pub async fn claim_scope_for_resource(
    scope: TenantScope,
    kind: &str,
    resource_key: &str,
) -> TenantScope {
    refine_scope(scope, kind, resource_key, repo_scope_for_path).await
}

/// [`claim_scope_for_resource`] with the resolver injected, so every arm is
/// testable without git or coord.
async fn refine_scope<F, Fut>(
    scope: TenantScope,
    kind: &str,
    resource_key: &str,
    resolve: F,
) -> TenantScope
where
    F: FnOnce(std::path::PathBuf) -> Fut,
    Fut: std::future::Future<Output = TenantScope>,
{
    // `declared_tenant` is `Some` exactly for `Owned`.
    if scope.declared_tenant().is_some() || kind != "worktree" {
        return scope;
    }
    let path = std::path::PathBuf::from(resource_key);
    // The key is normalized (lowercased, forward slashes), so on a
    // case-sensitive filesystem it may name no directory; never spawn `git`
    // for a path that is not there.
    if !path.is_dir() {
        return scope;
    }
    match tokio::time::timeout(REPO_TENANT_BUDGET, resolve(path)).await {
        // Only an `Owned` answer (already gated on this device holding a
        // usable slot for it by the resolver) replaces the scope.
        Ok(resolved) if resolved.declared_tenant().is_some() => resolved,
        _ => scope,
    }
}

/// The production resolver. Test builds never reach git or coord from here:
/// the resolver's coord read is a live HTTP call, and a unit test whose
/// worktree key is a real checkout would otherwise make it.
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
    use crate::auth::{select_scoped_bearer_lazy, AuthManager};
    use crate::secure_storage::SecureStorage;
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

    /// What a CLAIM write presents on a device with `count` bindings — the
    /// exact selection [`attach_claim_auth`] makes, over an injected store.
    fn claim_bearer(d: &TwoBindings, scope: TenantScope, count: usize) -> Option<String> {
        select_scoped_bearer_lazy(&d.mgr, presentation_scope(scope), Some(d.a), || count)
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
        let d = two_bindings("device_scope_matches_attach_device_auth");
        let general = select_scoped_bearer_lazy(&d.mgr, TenantScope::Device, Some(d.a), || 2);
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

    #[tokio::test]
    async fn a_worktree_claim_takes_the_repo_owner_only_when_the_caller_had_none() {
        let dir = crate::test_env::process_scratch_dir("qontinui_test_claim_auth_repo");
        let key = dir.to_string_lossy().to_string();
        let owner = Uuid::from_bytes([0xD7; 16]);
        let session = Uuid::from_bytes([0xE7; 16]);

        // Unresolved + a repo the resolver attributes → Owned(owner).
        let got = refine_scope(TenantScope::Unresolved, "worktree", &key, |_| async move {
            TenantScope::Owned(owner)
        })
        .await;
        assert_eq!(got, TenantScope::Owned(owner));

        // A caller-known tenant wins; the resolver is not consulted.
        let got = refine_scope(TenantScope::Owned(session), "worktree", &key, |_| async {
            panic!("resolver must not run when the caller named the tenant")
        })
        .await;
        assert_eq!(got, TenantScope::Owned(session));

        // A non-Owned resolver answer leaves the scope as it was.
        let got = refine_scope(TenantScope::Unresolved, "worktree", &key, |_| async {
            TenantScope::Unbacked(Uuid::from_bytes([0xF7; 16]))
        })
        .await;
        assert_eq!(got, TenantScope::Unresolved);

        // Plan-keyed kinds and absent paths are never looked up.
        for (kind, key) in [("phase", key.as_str()), ("worktree", "/no/such/dir/x")] {
            let got = refine_scope(TenantScope::Unresolved, kind, key, |_| async {
                panic!("resolver must not run for {kind}")
            })
            .await;
            assert_eq!(got, TenantScope::Unresolved);
        }
    }
}
