//! Tauri commands bridging the webview to coord's claims API.
//!
//! Plan reference:
//! `D:/qontinui-root/plans/2026-05-18-agent-spawn-coordination.md` Phase 3.
//!
//! Three thin wrappers around `POST /claims/acquire`, `POST /claims/release`,
//! and `POST /coord/claims/steal`. The webview's `ConflictModal` calls
//! `claims_acquire` (retry after wait/steal), `claims_steal` (on the user
//! pressing Steal), and the agent-spawn flow itself can release on
//! completion via `claims_release`. Heartbeats are NOT user-driven —
//! the runner-side spawn flow spawns a tokio task at acquire time and
//! the webview never sees them.
//!
//! All three commands resolve the coord HTTP base through the shared
//! String-family door `profiles::coord_base_with_source`: env `COORD_HTTP_URL`
//! → profile `coord_url` (ws→http) → tier-aware default.
//!
//! Every command presents the device JWT. `claims_acquire` and
//! `claims_release` attach it through [`crate::claim_auth::attach_claim_auth`]:
//! the owning session's tenant slot when the registry can name it (and the
//! body then declares that `tenant_id`), otherwise the default binding's slot
//! as device proof, on every device shape (plan
//! `2026-10-15-main-merge-claims-are-takeable-by-any-caller` Phase 4a; coord
//! is moving to refuse claim writes that do not prove the device they name).
//! `claims_steal` presents the default binding's slot through
//! `attach_device_auth`: coord's `/coord/claims/steal` matches the bearer's
//! device against the originator `machine_id`, so the bearer is an
//! authorization input there, not a tenancy one.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Snake-case ClaimKind discriminator on the wire — must match coord's
/// `serde(rename_all = "snake_case")` enum at `claims.rs:31-47`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKindDto {
    AlembicRevision,
    BranchName,
    FileGlob,
    Phase,
    Worktree,
    CiWait,
}

/// Request body for `claims_acquire` (Tauri command) — wraps the
/// coord `ClaimRequest` shape but uses camelCase on the IPC boundary
/// (the existing Tauri-command convention in this codebase).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcquireArgs {
    pub kind: ClaimKindDto,
    pub resource_key: String,
    pub machine_id: String,
    /// Stable per-session UUID. Coord folds this into the claim's
    /// session-scoped owner token (`machine_id:agent_session_id`), so a
    /// caller that supplies it is a distinct holder from another session
    /// on the same machine. `None` → coord's legacy bare-machine behavior.
    /// Plan `2026-06-03-coord-session-scoped-claim-owner`. The same value
    /// MUST be sent on the matching release.
    #[serde(default)]
    pub agent_session_id: Option<String>,
    #[serde(default)]
    pub ttl_seconds: Option<i64>,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

/// Response payload for `claims_acquire` — passes coord's
/// `AcquireResult` through as opaque JSON so the frontend can pattern
/// match on the `result` discriminator. We keep this opaque because
/// the underlying enum has six variants and we'd rather not chase a
/// drift between Rust enum copies.
pub type AcquireResultDto = serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseArgs {
    pub kind: ClaimKindDto,
    pub resource_key: String,
    pub machine_id: String,
    /// Must match the `agent_session_id` sent at acquire — coord's
    /// release Lua compares the owner token, so a mismatched or omitted
    /// session yields `not_held` against a session-scoped claim. Plan
    /// `2026-06-03-coord-session-scoped-claim-owner`.
    #[serde(default)]
    pub agent_session_id: Option<String>,
}

pub type ReleaseResultDto = serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StealArgs {
    pub kind: ClaimKindDto,
    pub resource_key: String,
    pub machine_id: String,
    pub reason: String,
}

pub type StealResultDto = serde_json::Value;

/// The module's coord client, built once.
///
/// All three claim commands share the same 10s deadline, so it stays baked into
/// the client and callers are unchanged. Rebuilding a `reqwest::Client` per
/// request costs a fresh TLS handshake and a blocking-pool DNS slot each time —
/// see [`crate::coord_http::coord_client`] for why that starved coord calls into
/// spurious timeouts.
fn http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            qontinui_runner_lib::outbound_net::client_builder()
                .timeout(Duration::from_secs(10))
                .pool_idle_timeout(Duration::from_secs(90))
                .build()
                .ok()
        })
        .as_ref()
        .ok_or_else(|| "build http client".to_string())
}

/// `claims_acquire` — wrapper around `POST /claims/acquire`. Returns
/// coord's `AcquireResult` as opaque JSON; the frontend matches on the
/// `result` discriminator (`claimed`/`held`/`renewed`/`topic_conflict`/
/// `topic_unknown`/`invalid_topic`). HTTP-level errors are returned as
/// `Err(String)` for the React layer's `.catch`.
#[tauri::command]
pub async fn claims_acquire(args: AcquireArgs) -> Result<AcquireResultDto, String> {
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let base = base.trim_end_matches('/');
    let url = format!("{base}/claims/acquire");

    // Phase 5 — coord validates a declared `ClaimRequest.tenant_id` against
    // `coord.tenant_devices` and stamps it into the claim audit row, so this
    // states the owning session's tenant on BOTH halves (body + bearer) rather
    // than defaulting. `args.agent_session_id` arrives from the frontend, so
    // the registry is the only thing that can turn it into a tenant — there is
    // no Rust caller to thread one down from.
    //
    // `agent_session_id` is `Option<String>` on this DTO (the frontend sends a
    // string), so it is parsed here rather than assumed: a value that is not a
    // UUID names no registry session and correctly yields `Unresolved`.
    let scope = crate::session::session_tenant_scope(
        args.agent_session_id
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok()),
    );
    let mut body = serde_json::json!({
        "kind": args.kind,
        "resource_key": args.resource_key,
        "machine_id": args.machine_id,
        "agent_session_id": args.agent_session_id,
        "ttl_seconds": args.ttl_seconds,
        "metadata": args.metadata,
    });
    if let Some(t) = scope.declared_tenant() {
        body["tenant_id"] = serde_json::json!(t);
    }

    let client = http_client()?;
    let resp = crate::claim_auth::attach_claim_auth(client.post(&url).json(&body), scope)
        .send()
        .await
        .map_err(|e| format!("POST {url}: {e}"))?;
    // 200, 409 (topic conflict/unknown), 400 (invalid topic) all carry
    // a valid `AcquireResult` body — surface them. Anything else is an
    // unexpected error.
    let status = resp.status();
    let body_text = resp
        .text()
        .await
        .map_err(|e| format!("read /claims/acquire body: {e}"))?;
    if status == reqwest::StatusCode::OK
        || status == reqwest::StatusCode::CONFLICT
        || status == reqwest::StatusCode::BAD_REQUEST
    {
        serde_json::from_str::<serde_json::Value>(&body_text)
            .map_err(|e| format!("parse /claims/acquire body: {e} (raw: {body_text})"))
    } else {
        Err(format!(
            "POST /claims/acquire returned {} — body: {body_text}",
            status.as_u16()
        ))
    }
}

/// `claims_release` — wrapper around `POST /claims/release`. Idempotent:
/// returns `Released` on success, `NotHeld` if the claim was already
/// gone. Both are surfaced as 200; only transport-level errors yield
/// `Err`.
#[tauri::command]
pub async fn claims_release(args: ReleaseArgs) -> Result<ReleaseResultDto, String> {
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let base = base.trim_end_matches('/');
    let url = format!("{base}/claims/release");

    // Phase 5 — same rule as the acquire this releases; the release verb's audit
    // row is tenant-stamped too.
    let scope = crate::session::session_tenant_scope(
        args.agent_session_id
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok()),
    );
    let mut body = serde_json::json!({
        "kind": args.kind,
        "resource_key": args.resource_key,
        "machine_id": args.machine_id,
        "agent_session_id": args.agent_session_id,
        // /claims/release requires the full ClaimRequest shape but only
        // consults `kind`/`resource_key`/`machine_id`/`agent_session_id`
        // (the owner-token match key). The rest are ignored.
        "metadata": serde_json::Value::Object(Default::default()),
    });
    if let Some(t) = scope.declared_tenant() {
        body["tenant_id"] = serde_json::json!(t);
    }

    let client = http_client()?;
    let resp = crate::claim_auth::attach_claim_auth(client.post(&url).json(&body), scope)
        .send()
        .await
        .map_err(|e| format!("POST {url}: {e}"))?;
    let status = resp.status();
    let body_text = resp
        .text()
        .await
        .map_err(|e| format!("read /claims/release body: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "POST /claims/release returned {} — body: {body_text}",
            status.as_u16()
        ));
    }
    serde_json::from_str::<serde_json::Value>(&body_text)
        .map_err(|e| format!("parse /claims/release body: {e} (raw: {body_text})"))
}

/// `claims_steal` — wrapper around `POST /coord/claims/steal`. The
/// webview-initiated path uses the originator-machine-id JWT
/// authorization branch (per coord routes.rs:462-651 spec §1). Today
/// the runner doesn't mint a Bearer JWT for ad-hoc webview calls
/// (Phase 5 wires this in if needed); without a JWT, the operator
/// path is the only available branch and requires the admin secret
/// to be supplied via env at runner startup OR be presented in the
/// originator-from-this-machine case where coord's auth still passes
/// based on the body's `machine_id` matching the originator's row.
///
/// In practice for Phase 3: a runner stealing its own claim works
/// without a JWT because coord's StealAuthOutcome::Forbidden path
/// (routes.rs:636-650) maps to 401 only when no credential was
/// presented; the 403 path only fires when a JWT IS presented but
/// disagrees with the originator. Since we present no auth, callers
/// who aren't the originator will get 401 here — the modal renders
/// that as "you can't steal this claim."
///
/// Phase 5 will mint a self-signed token at runner startup for
/// originator-path steals so cross-machine UX works. For now the
/// 401 fallback is acceptable — the modal's "Wait" / "Abort" paths
/// remain functional.
#[tauri::command]
pub async fn claims_steal(args: StealArgs) -> Result<StealResultDto, String> {
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let base = base.trim_end_matches('/');
    let url = format!("{base}/coord/claims/steal");

    let body = serde_json::json!({
        "kind": args.kind,
        "resource_key": args.resource_key,
        "machine_id": args.machine_id,
        "reason": args.reason,
    });

    let client = http_client()?;
    // coord-tenant-scope(session-noop): body is {kind, resource_key, machine_id, reason} -- StealRequest has no tenant field and steal mutates an already-stamped claim whose tenancy is fixed. The bearer here is an AUTHORIZATION input (coord matches the originator machine_id claim), not a tenancy one, so no slot choice can move a row. Terminal.
    let mut req = crate::auth::attach_device_auth(client.post(&url).json(&body));
    // If the admin secret is exposed via env on the runner host
    // (operator-managed runner deploys), forward it. Most production
    // runners won't have this set, in which case coord falls back to the
    // JWT-originator path — which now has a JWT to work with, since the
    // builder above attaches the device bearer. It previously did not, and
    // the resulting 401 is what the second half of this comment used to
    // describe as unavoidable. Distinct headers, so the two never collide:
    // `Authorization` carries the device JWT, `X-Coord-Admin-Secret` the
    // operator override.
    if let Ok(secret) = std::env::var("COORD_ADMIN_SECRET") {
        if !secret.is_empty() {
            req = req.header("X-Coord-Admin-Secret", secret);
        }
    }

    let resp = req.send().await.map_err(|e| format!("POST {url}: {e}"))?;
    let status = resp.status();
    let body_text = resp
        .text()
        .await
        .map_err(|e| format!("read /coord/claims/steal body: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "POST /coord/claims/steal returned {} — body: {body_text}",
            status.as_u16()
        ));
    }
    serde_json::from_str::<serde_json::Value>(&body_text)
        .map_err(|e| format!("parse /coord/claims/steal body: {e} (raw: {body_text})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_kind_dto_serializes_snake_case() {
        // Must match coord's `serde(rename_all = "snake_case")`.
        assert_eq!(
            serde_json::to_string(&ClaimKindDto::AlembicRevision).unwrap(),
            "\"alembic_revision\""
        );
        assert_eq!(
            serde_json::to_string(&ClaimKindDto::FileGlob).unwrap(),
            "\"file_glob\""
        );
        assert_eq!(
            serde_json::to_string(&ClaimKindDto::Phase).unwrap(),
            "\"phase\""
        );
        assert_eq!(
            serde_json::to_string(&ClaimKindDto::CiWait).unwrap(),
            "\"ci_wait\""
        );
        assert_eq!(
            serde_json::to_string(&ClaimKindDto::Worktree).unwrap(),
            "\"worktree\""
        );
        assert_eq!(
            serde_json::to_string(&ClaimKindDto::BranchName).unwrap(),
            "\"branch_name\""
        );
    }

    #[test]
    fn acquire_args_camelcase_resource_key() {
        // Validate that the IPC payload from the webview uses the
        // expected camelCase shape (`resourceKey`) and we hand it off
        // to coord as the snake_case shape (`resource_key`).
        let s = r#"{
            "kind": "phase",
            "resourceKey": "plan:p:phase:1",
            "machineId": "00000000-0000-0000-0000-000000000000",
            "metadata": {}
        }"#;
        let parsed: AcquireArgs = serde_json::from_str(s).unwrap();
        assert_eq!(parsed.resource_key, "plan:p:phase:1");
        assert_eq!(parsed.machine_id, "00000000-0000-0000-0000-000000000000");
        assert!(matches!(parsed.kind, ClaimKindDto::Phase));
    }
}
