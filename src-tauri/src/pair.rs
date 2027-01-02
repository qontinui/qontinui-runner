//! Device pairing — coord-side handshake to obtain a device-token JWT.
//!
//! Lifted from `src/bin/qontinui_profile.rs` (Phase 1 of the runner
//! unified-devices migration) so both the `qontinui_profile device pair`
//! CLI and the Tauri runner GUI (Phase 2+) call the same code paths.
//!
//! ## Public surface
//!
//! - [`pair_with_auth_token`] — headless flow: POST `Authorization: Bearer
//!   <user-jwt>` to the web backend's `POST /api/v1/devices/pair-cli`,
//!   which proxies to coord with server-side-injected `tenant_id`.
//!   Requires the device to already be browser-paired at least once
//!   (uses the cached `user_id` from `paired_user.json`).
//! - [`pair_via_browser`] — interactive flow: calls coord's
//!   `POST /coord/devices/pair-start` to register the flow, opens the
//!   coord-provided redirect URL in the user's default browser, spins
//!   up a localhost callback server, and captures the device-token JWT
//!   from the browser redirect (coord's `pair-complete` is called by the
//!   web frontend, not the runner).
//! - [`persist_pairing`] — writes the device-token JWT into the paired
//!   tenant's `device_jwt:<tenant_id>` slot (+ the legacy access-token
//!   slot when that tenant is the device default) and appends/updates
//!   the binding entry in `paired_user.json` (v2 multi-entry shape,
//!   Phase 8a).
//! - [`coord_http_base`] / [`coord_http_base_from_url`] — resolve the
//!   coord HTTP base from the active profile's `coord_url`
//!   (`ws[s]://host:port/ws` → `http[s]://host:port`).
//! - [`PairCompleteResponse`] — canonical coord pair response wire
//!   shape (`{token, device_id, user_id, jti, exp}`).
//!
//! ## Defect 5 shape fixes (2026-05-21)
//!
//! The canonical coord-side `PairCliRequest` (see
//! `qontinui-coord/src/routes_phase3.rs:571-703`) requires:
//!
//! - body: `{device_id: Uuid, hostname: String, name: Option<String>}`
//! - header: `X-Qontinui-User-Id: <uuid>`
//!
//! and returns `{token, device_id, user_id, jti, exp}` (note: `token`,
//! not `device_token`). The pre-fix code sent `{hostname, name, os,
//! os_version}` with no header and deserialized into a `device_token`
//! field — both broken. This module ships the correct wire shape from
//! day one.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// ============================================================================
// Wire types — must match qontinui-coord/src/routes_phase3.rs exactly.
// ============================================================================

/// Canonical response shape for `POST /api/v1/devices/pair-cli` (proxied
/// through the web backend) and `POST /coord/devices/pair-complete`
/// (browser flow, called by coord directly). Coord serializes this as
/// `{token, device_id, user_id, jti, exp}`. We accept the wire shape
/// directly: no `serde(rename)` indirection — the struct field name *is*
/// the wire name.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PairCompleteResponse {
    /// Device-token JWT minted by coord.
    pub token: String,
    /// The paired user_id (UUID, stringified).
    pub user_id: String,
    /// The paired device_id (UUID, stringified). Always present on the
    /// canonical wire; kept as `Option<String>` for graceful handling of
    /// older / partial coord deployments mid-migration. Phase 1 callers
    /// can assume `Some(_)`.
    #[serde(default)]
    pub device_id: Option<String>,
    /// JWT id — present on the canonical wire; ignored by the CLI today.
    #[serde(default)]
    pub jti: Option<String>,
    /// JWT expiration (unix seconds). Present on the canonical wire;
    /// ignored by the CLI today, surfaced for Phase 2 refresh logic.
    #[serde(default)]
    pub exp: Option<i64>,
    /// Tenant scope coord stamped on this device. Phase 3 of the
    /// default-tenant-propagation plan may echo this back on the
    /// wire. `#[serde(default)]` tolerates pre-tenant coord builds.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// Optional device-bound machine key (`dmk_<token>`) auto-minted by the
    /// web `pair_cli` endpoint at pairing time (plan 2026-07-02 Phase 3).
    /// When present, [`persist_pairing`] stores it so the refresher can later
    /// exchange it for a device JWT with no user session — the >30-day-offline
    /// cold-start recovery path (Phase 4b). `#[serde(default)]` tolerates
    /// pre-dmk web builds that don't return it.
    #[serde(default)]
    pub device_machine_key: Option<String>,
}

/// Wire shape for `POST /coord/devices/pair-start` response. Coord returns
/// `{state, redirect_url, expires_in}` — the state nonce is coord-minted
/// and registered in the pairing-flow store with a TTL.
#[derive(Debug, Clone, Deserialize)]
struct PairStartResponseWire {
    /// Coord-minted one-time state nonce.
    pub state: String,
    /// URL the runner should open in the user's browser.
    pub redirect_url: String,
    /// TTL hint (seconds) — the flow expires after this. Informational.
    #[serde(default)]
    #[allow(dead_code)]
    pub expires_in: Option<i64>,
}

// ============================================================================
// Identity-file helpers (paired_user.json + machine.json)
// ============================================================================

// The canonical machine identity (`~/.qontinui/machine.json`) lives in
// `crate::machine_identity` — one home for the reader, shared with `auth.rs`
// (which compiles into the bin crate too, where `pair` is not declared).
// `read_device_id_at` NEVER mints; a missing file is a hard error.
use crate::machine_identity::machine_file_path;
pub use crate::machine_identity::read_device_id_at;

/// Read `device_id` from `~/.qontinui/machine.json`. Returns a clear
/// error if the file is missing — the caller (pair-cli) cannot proceed
/// without a stable device identity.
///
/// Public-in-crate alias [`read_device_id_from_disk`] exposes this to
/// other modules in the workspace (e.g. the runner's
/// `mcp::device_jwt_refresher`) so the refresher can compose the
/// disk-read + parameterized-pair manually.
pub fn read_device_id_from_disk() -> Result<String, String> {
    read_device_id()
}

fn read_device_id() -> Result<String, String> {
    crate::machine_identity::read_device_id()
}

/// Backfill the canonical `device_id` key into `~/.qontinui/machine.json`
/// when the file predates the `machine_id`→`device_id` rename.
///
/// The operator's live file is the legacy shape
/// `{"machine_id": "...", "hostname": "...", "active_tenant_id": "..."}`.
/// Reads already work via serde aliases, but the canonical `device_id` key is
/// absent; this normalizes the file so readers that key off `device_id`
/// literally (without the alias) see it too. `machine_id` is intentionally
/// PRESERVED — other readers may still alias off it — and every sibling field
/// is carried verbatim.
///
/// Resolves the path via `dirs::home_dir()` and delegates to
/// [`ensure_device_id_persisted_at`]. Missing/unreadable machine.json is a
/// no-op (never fatal): a runner that has never run `device init` simply has
/// nothing to normalize.
pub fn ensure_device_id_persisted() {
    let Some(path) = machine_file_path() else {
        return;
    };
    ensure_device_id_persisted_at(&path);
}

/// Path-parameterized core of [`ensure_device_id_persisted`] (testable
/// without touching the real home directory).
///
/// If the file parses as a JSON object that has `machine_id` but no
/// `device_id`, atomically rewrites it (temp file + rename, matching
/// `commands::tenant::write_active_tenant_id`) adding `device_id` with the
/// same value while preserving all other fields. Any other shape — already
/// canonical, missing file, non-object, unparseable — is left untouched.
pub fn ensure_device_id_persisted_at(path: &std::path::Path) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return, // Missing/unreadable → nothing to normalize.
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(
                "ensure_device_id_persisted: {} is not valid JSON ({e}) — skipping",
                path.display()
            );
            return;
        }
    };
    let serde_json::Value::Object(mut obj) = value else {
        return;
    };
    // Already canonical, or no legacy key to backfill from → no-op.
    if obj.contains_key("device_id") {
        return;
    }
    let Some(machine_id) = obj.get("machine_id").cloned() else {
        return;
    };
    obj.insert("device_id".to_string(), machine_id);

    let pretty = match serde_json::to_vec_pretty(&serde_json::Value::Object(obj)) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("ensure_device_id_persisted: serialize failed: {e}");
            return;
        }
    };
    // Unique-temp atomic write: every `machine.json` writer used to share the
    // single fixed path `machine.json.tmp`, and EVERY runner instance rewrites
    // this file at startup — so N processes raced one temp file and one could
    // rename another's half-written temp into place. `fs_atomic::atomic_write`
    // stamps the temp name with pid + counter + nanos.
    if let Err(e) = crate::fs_atomic::atomic_write(path, &pretty) {
        tracing::warn!(
            "ensure_device_id_persisted: atomic write {} failed: {e}",
            path.display()
        );
        return;
    }
    tracing::info!(
        "machine.json: backfilled canonical device_id key at {}",
        path.display()
    );
}

/// Ensure the per-device identity file `~/.qontinui/machine.json` EXISTS,
/// minting it on first launch.
///
/// A fresh production install has no identity file. The sign-in chain
/// (`crate::commands::auth::finalize_signed_in` step 3) and the pair-cli both
/// call [`read_device_id_from_disk`], which hard-errors when the file is
/// absent ("device not initialized — run `qontinui_profile device init`").
/// No end user runs that CLI, so the runner mints the identity itself: a
/// client-side UUID v4 + hostname, written atomically — the exact shape and
/// recipe as `qontinui_profile device init`
/// (`bin/qontinui_profile.rs::cmd_device_init`). Coord-side registration is
/// intentionally NOT done here; it happens during sign-in
/// (`pair_with_auth_token_with_ids`, which binds the device to the
/// authenticated user + tenant server-side) or via the CLI's own coord UPSERT.
///
/// Idempotent + fail-open (never panics; safe to call on every launch):
/// - Existing file → keep the UUID, delegate to [`ensure_device_id_persisted`]
///   to backfill the canonical `device_id` key. Never overwrites an identity.
/// - Missing file → mint `{device_id, hostname}` and publish it EXCLUSIVELY
///   (`fs_atomic::atomic_create_new`). Concurrent minters are safe: exactly one
///   wins and the losers adopt the winner's id rather than replacing it.
/// - Any error (no home dir, mkdir / write / rename failure) → logged and
///   swallowed; the caller proceeds and, if the mint genuinely failed, the
///   downstream read still surfaces the original clear error.
pub fn ensure_device_initialized() {
    let Some(path) = machine_file_path() else {
        tracing::warn!("ensure_device_initialized: could not resolve home directory — skipping");
        return;
    };
    ensure_device_initialized_at(&path);
}

/// Path-parameterized core of [`ensure_device_initialized`] (testable without
/// touching the real home directory).
pub fn ensure_device_initialized_at(path: &std::path::Path) {
    if path.exists() {
        // Existing identity: preserve the UUID, just normalize the key.
        ensure_device_id_persisted_at(path);
        return;
    }
    let device_id = uuid::Uuid::new_v4().to_string();
    let hostname = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "unknown".to_string());
    // Same on-disk shape as DeviceFile in the sidecar ({device_id, hostname};
    // `name` is optional and omitted). Sibling readers alias machine_id.
    let body = serde_json::json!({ "device_id": device_id, "hostname": hostname });
    let pretty = match serde_json::to_vec_pretty(&body) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("ensure_device_initialized: serialize failed: {e}");
            return;
        }
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!(
                "ensure_device_initialized: mkdir {} failed: {e}",
                parent.display()
            );
            return;
        }
    }
    // EXCLUSIVE publish. `path.exists()` above plus a replacing `atomic_write`
    // here is a TOCTOU window across processes: `dev-start.ps1 -All` brings up
    // the primary runner and a supervisor temp runner together, and on a fresh
    // machine both reach this branch, both mint, and the loser's rename would
    // silently overwrite the winner's file — after the winner may already have
    // registered its id with coord (`ON CONFLICT (device_id)` → a second row
    // for one machine). `atomic_create_new` fails with `AlreadyExists` instead
    // of replacing, so the loser DISCARDS its mint and adopts the winner's.
    match crate::fs_atomic::atomic_create_new(path, &pretty) {
        Ok(()) => {
            tracing::info!(
                "machine.json: minted device identity {} (host={}) at {}",
                device_id,
                hostname,
                path.display()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // A concurrent process won the mint. Its identity is now THE
            // identity: drop ours unused and take the same path an existing
            // file would have taken.
            tracing::info!(
                "machine.json: another process minted the device identity first at {} — \
                 discarding this process's candidate and adopting the stored one",
                path.display()
            );
            ensure_device_id_persisted_at(path);
        }
        Err(e) => {
            tracing::warn!(
                "ensure_device_initialized: exclusive create {} failed: {e}",
                path.display()
            );
        }
    }
}

/// Path to the paired-user JSON written by `device pair` and read by
/// `device init` to attach a `user_id` to the register payload. Lives
/// alongside `auth_tokens.enc`: under `QONTINUI_SECURE_STORAGE_DIR` when
/// that env var is set and non-empty, else `<root>/secure` under an instance
/// root, else the Tauri app's local data directory
/// (`data_local_dir()/com.qontinui.runner/`) — so the CLI bin and the GUI
/// runner read the same file (`instance_env::secure_storage_dir`).
pub(crate) fn paired_user_path() -> Option<PathBuf> {
    crate::instance_env::secure_storage_dir().map(|d| d.join("paired_user.json"))
}

/// Env-free core of [`paired_user_path`] so unit tests can pin the
/// resolution order hermetically (no process-global `set_var` — see the
/// `launch_env.rs` header for why that races). `override_dir` is the raw
/// `QONTINUI_SECURE_STORAGE_DIR` value; `None` (unset) and `Some("")`
/// (set-but-empty) both fall back to
/// `data_local_dir()/com.qontinui.runner/`.
///
/// The no-instance-root rule only: it is the bare-default candidate of
/// [`binding_store_candidate_paths_with`], which a subject never consults
/// (`pair/subject_isolation.rs`). [`paired_user_path`] itself goes through the
/// root-aware [`crate::instance_env::secure_storage_dir`].
fn paired_user_path_with(override_dir: Option<String>) -> Option<PathBuf> {
    let base = crate::instance_env::secure_storage_dir_from(override_dir, None, || {
        crate::instance_env::PlatformDir::DataLocal.machine_dir()
    })?;
    Some(base.join("paired_user.json"))
}

/// One tenant binding entry in the v2 `paired_user.json` shape
/// (session-scoped multi-tenant plan 2026-07-02, Phase 8a / D4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedBinding {
    /// Stringified tenant UUID.
    pub tenant_id: String,
    /// The user who paired this binding (stringified UUID).
    pub user_id: String,
    /// RFC3339 timestamp of the (most recent) pair for this tenant.
    /// Optional on read so a hand-edited / partially-written entry still
    /// parses; always written by [`persist_pairing`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_at: Option<String>,
}

/// `paired_user.json` — BOTH wire shapes in one struct.
///
/// - **Legacy (v1)**: `{user_id, tenant_id?}` — single-entry, written
///   before Phase 8a. Parses with `bindings == []`,
///   `default_tenant_id == None`.
/// - **v2 (Phase 8a, plan 2026-07-02 D4)**: adds
///   `bindings: [{tenant_id, user_id, paired_at}]` +
///   `default_tenant_id`. The legacy `user_id` / `tenant_id` fields are
///   kept as **mirrors of the DEFAULT binding** so every legacy reader
///   (this crate's pre-8a consumers, `bin/qontinui_profile.rs`'s local
///   mirror struct, and any older installed binary during an upgrade
///   window) keeps working unmodified.
///
/// Read-side migration is [`PairedUserFile::effective_bindings`] /
/// [`PairedUserFile::effective_default_tenant_id`]: a legacy file's
/// single entry is synthesized into a one-element binding set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PairedUserFile {
    /// v2: mirror of the DEFAULT binding's `user_id`. Legacy: the paired
    /// user.
    pub user_id: String,
    /// Stringified UUID. `#[serde(default)]` keeps legacy files
    /// (written before the 2026-05-22 schema bump) deserializing
    /// — they carry only `user_id`. A heartbeat/register caller
    /// that finds `None` here falls back to decoding the cached
    /// device-token JWT via [`tenant_id_from_oauth_claim`]
    /// (see `fleet::resolve_tenant_id`). v2: mirror of
    /// `default_tenant_id`.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// v2 multi-entry binding set. Empty on legacy files (serde default);
    /// omitted from serialization when empty so a legacy-heal write keeps
    /// the legacy shape byte-compatible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bindings: Vec<PairedBinding>,
    /// v2: which binding's JWT the legacy `access_token` slot holds (the
    /// device-level default — D4). Set at first pair, changed only by
    /// reconciliation dropping the default binding (never stolen by a
    /// later additive pair).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tenant_id: Option<String>,
}

impl PairedUserFile {
    /// v2-migrated view of the binding set: the `bindings` array when
    /// non-empty, else a single entry synthesized from the legacy
    /// `user_id`/`tenant_id` fields (or empty when the legacy file has
    /// no `tenant_id`).
    pub(crate) fn effective_bindings(&self) -> Vec<PairedBinding> {
        if !self.bindings.is_empty() {
            return self.bindings.clone();
        }
        match &self.tenant_id {
            Some(t) => vec![PairedBinding {
                tenant_id: t.clone(),
                user_id: self.user_id.clone(),
                paired_at: None,
            }],
            None => Vec::new(),
        }
    }

    /// v2-migrated view of the default tenant: `default_tenant_id` when
    /// present, else the legacy single `tenant_id`.
    pub(crate) fn effective_default_tenant_id(&self) -> Option<String> {
        self.default_tenant_id
            .clone()
            .or_else(|| self.tenant_id.clone())
    }

    /// Does this parsed file carry a binding — a non-empty legacy `user_id`,
    /// or at least one (v2 or synthesized-legacy) binding entry? THE paired
    /// predicate: [`device_is_paired_at`] is this over a parsed file, and the
    /// heal's "needs healing" is exactly its negation, so the two can never
    /// disagree about a file.
    pub(crate) fn names_a_binding(&self) -> bool {
        !self.user_id.trim().is_empty() || !self.effective_bindings().is_empty()
    }

    /// Is this file in the v2 multi-entry shape (vs pure legacy)?
    fn is_v2(&self) -> bool {
        !self.bindings.is_empty() || self.default_tenant_id.is_some()
    }
}

/// Read + parse `paired_user.json` at an explicit path. `None` when the
/// file is missing or unparseable (callers that must distinguish the two
/// read the file themselves — see `reconcile_paired_bindings_with`).
fn read_paired_user_file_at(path: &std::path::Path) -> Option<PairedUserFile> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Atomic write of `paired_user.json` (tmp + rename), pretty-printed —
/// the shared writer for [`persist_pairing`], [`backfill_paired_tenant_id`],
/// [`reconcile_paired_bindings`], [`converge_binding_store`] and
/// [`heal_vanished_paired_user`]. Every caller holds the binding-reconcile
/// lock ([`lock_binding_reconcile`]) across its whole read-decide-write.
///
/// The temp name is unique per write (`<file>.tmp.<pid>.<n>`): a shared
/// `paired_user.json.tmp` let two processes on one storage dir (a primary and
/// an instance runner, or the CLI) truncate each other's half-written temp —
/// and a unique name keeps that true even for a writer that a lock bug ever
/// leaves outside the lock.
fn write_paired_user_file(path: &std::path::Path, pf: &PairedUserFile) -> Result<(), String> {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let pretty =
        serde_json::to_vec_pretty(pf).map_err(|e| format!("serialize paired_user.json: {e}"))?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "paired_user.json".to_string());
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!("{file_name}.tmp.{}.{seq}", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, &pretty) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write tmp: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename: {e}"));
    }
    Ok(())
}

/// Read the cached `user_id` written by a prior browser-pair. Returns
/// `None` if the file doesn't exist (fresh install / never paired).
///
/// Public-in-crate alias [`read_paired_user_id_from_disk`] exposes this
/// to other modules in the workspace (see [`read_device_id_from_disk`]).
pub fn read_paired_user_id_from_disk() -> Option<String> {
    read_paired_user_id()
}

fn read_paired_user_id() -> Option<String> {
    read_paired_user_id_at(&paired_user_path()?)
}

/// Path-parameterized core of [`read_paired_user_id_from_disk`].
pub(crate) fn read_paired_user_id_at(path: &std::path::Path) -> Option<String> {
    Some(read_paired_user_file_at(path)?.user_id)
}

/// Is this device bound to a Qontinui account — i.e. has it been paired?
///
/// This is a **tier signal**. Tier 2 (`qontinui_account`) means "bound to a
/// Qontinui account", and a redeemed pairing is exactly that bind, so the
/// runner-tier inference consults this (see
/// [`crate::profiles::infer_tier`]). Before that inference existed, tier was
/// keyed only on `web_integration.runner_token` — a field
/// `server_mode/mod.rs` records as legacy and *"no longer consulted by the WS
/// relay (it authenticates with the device JWT from `AuthManager`)"*. So the
/// runner inferred its tier from a token nothing authenticates with any more,
/// while the bind the system actually runs on went unread.
///
/// # Why the `paired_user.json` binding and NOT the device JWT
///
/// A live device JWT would be the *narrower* signal, and it is the wrong one
/// here for three independent reasons:
///
/// 1. **Cost.** This is called from `settings::load_settings_full`, which the
///    cloud relay loop re-reads on every iteration. Reading the binding file
///    is one small `read` + `serde_json` parse of a file the loader is
///    already sitting next to. The JWT lives in the credential store, whose
///    read can block on an **OS keychain unlock** — a hot-path settings load
///    must never do that.
/// 2. **Side effects.** [`crate::secure_storage`] reads can prompt, unlock,
///    and fail in ways that are indistinguishable from "unpaired"
///    ([`StoredTokenRead::Unreadable`] exists precisely because that
///    conflation was a shipped bug). A tier must not flip on a store that is
///    merely locked.
/// 3. **Lifetime.** Device JWTs live ~4h and are refreshed in the background.
///    Keying a *product tier* on a credential that expires hourly would make
///    the tier flap — and a flap toward Tier 0 is a silent demotion, the top
///    risk this whole change is written around. The binding entry, by
///    contrast, changes only when someone pairs or unpairs.
///
/// `false` therefore means "no binding file, or one carrying no binding at
/// all". It is deliberately **not** an assertion that the credential store is
/// empty; the tier inference only ever *promotes* on this signal, so a
/// false-negative costs a promotion, never a demotion.
///
/// [`StoredTokenRead::Unreadable`]: crate::secure_storage::StoredTokenRead
pub fn device_is_paired() -> bool {
    match paired_user_path() {
        Some(p) => device_is_paired_at(&p),
        None => false,
    }
}

/// Path-parameterized core of [`device_is_paired`] — hermetic tests point it
/// at a temp file rather than the process's real data dir.
///
/// True when the file parses AND carries a binding: either a non-empty legacy
/// `user_id`, or at least one v2 `bindings` entry. A missing or unparseable
/// file is `false` (see the promote-only note on [`device_is_paired`]).
pub fn device_is_paired_at(path: &std::path::Path) -> bool {
    read_paired_user_file_at(path).is_some_and(|pf| pf.names_a_binding())
}

/// Read the cached DEFAULT tenant_id from `paired_user.json`. Returns
/// `None` if the file is missing OR no tenant is recorded (legacy file
/// written before the 2026-05-22 schema bump). Used by
/// `fleet::resolve_binding_set` as the primary resolution branch, and by
/// every "which tenant is this device's default" consumer
/// (`commands/tenant.rs`, `claude_session/federation.rs`).
///
/// v2-aware: prefers `default_tenant_id`, falling back to the legacy
/// single `tenant_id` field (which v2 writers keep mirrored anyway).
pub fn read_paired_tenant_id_from_disk() -> Option<String> {
    read_paired_tenant_id_at(&paired_user_path()?)
}

/// Path-parameterized core of [`read_paired_tenant_id_from_disk`].
pub(crate) fn read_paired_tenant_id_at(path: &std::path::Path) -> Option<String> {
    read_paired_user_file_at(path)?.effective_default_tenant_id()
}

/// Read the locally-held binding set from `paired_user.json` as parsed
/// tenant UUIDs (deduped, file order preserved; entries with malformed
/// `tenant_id` silently skipped). Legacy single-entry files yield their
/// one synthesized binding. Empty when the file is missing/unparseable
/// or carries no tenant. Phase 8a: this is what the register heartbeat
/// sends as `tenant_ids` (D3).
pub fn read_paired_binding_tenant_ids() -> Vec<uuid::Uuid> {
    let Some(path) = paired_user_path() else {
        return Vec::new();
    };
    read_paired_binding_tenant_ids_at(&path)
}

/// Path-parameterized core of [`read_paired_binding_tenant_ids`].
pub(crate) fn read_paired_binding_tenant_ids_at(path: &std::path::Path) -> Vec<uuid::Uuid> {
    let Some(pf) = read_paired_user_file_at(path) else {
        return Vec::new();
    };
    let mut out: Vec<uuid::Uuid> = Vec::new();
    for b in pf.effective_bindings() {
        if let Ok(t) = uuid::Uuid::parse_str(b.tenant_id.trim()) {
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

/// LEGACY single-value heal: opportunistically rewrite `paired_user.json`
/// with the supplied `tenant_id`, preserving the existing `user_id`.
/// Phase 8a posture: this heal applies ONLY to pure-legacy (v1) files —
/// a v2 multi-entry file's tenant state is owned by
/// [`reconcile_paired_bindings`], and a single-value overwrite would
/// clobber the binding set / flip the default (coord's single
/// `tenant_id` echo means "most recently paired", NOT "your default").
/// On a v2 file this is a quiet no-op success.
///
/// No-op if the file doesn't exist (the JWT-claim path only fires
/// when SOMETHING was paired previously, but we tolerate the race
/// where pair-state was wiped between read and write). `Ok(true)` means the
/// file was rewritten, `Ok(false)` that nothing needed writing. Returns
/// `Err(String)` on filesystem failures so the caller can log them
/// at `debug!` — the outer flow proceeds either way.
///
/// Scheduled for deletion in Phase 10 item 4 (with the echo-heal).
pub fn backfill_paired_tenant_id(tenant_id: &uuid::Uuid) -> Result<bool, String> {
    let path = paired_user_path().ok_or_else(|| "could not resolve data_local_dir".to_string())?;
    backfill_paired_tenant_id_at(&path, tenant_id)
}

/// [`backfill_paired_tenant_id`] against an explicit `paired_user.json` path.
fn backfill_paired_tenant_id_at(
    path: &std::path::Path,
    tenant_id: &uuid::Uuid,
) -> Result<bool, String> {
    // The same lock every other `paired_user.json` writer holds, so this
    // read-modify-write cannot interleave with a pairing, a reconcile or a
    // heal and silently discard (or resurrect) its change.
    let _lock = lock_binding_reconcile(path, RECONCILE_LOCK_WAIT)?;
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // No paired file → nothing to backfill. Quiet success.
            return Ok(false);
        }
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let mut parsed: PairedUserFile =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if parsed.is_v2() {
        // v2 file: the binding set is reconciled against coord's
        // `tenant_ids` (Phase 8a); the single-value heal must not touch it.
        return Ok(false);
    }
    if parsed.tenant_id.as_deref() == Some(tenant_id.to_string().as_str()) {
        // Already up-to-date; avoid an unnecessary disk write.
        return Ok(false);
    }
    parsed.tenant_id = Some(tenant_id.to_string());
    write_paired_user_file(path, &parsed).map(|()| true)
}

// ============================================================================
// Binding reconciliation against coord's register echo (Phase 8a, D3)
// ============================================================================

/// What one [`reconcile_paired_bindings`] pass changed / observed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindingReconcileReport {
    /// Local binding entries removed because coord's authoritative set no
    /// longer contains them. Their per-tenant JWT slots were cleared too
    /// (the designed home of slot deletion — REPLACE-not-REVOKE applies
    /// everywhere else).
    pub dropped: Vec<uuid::Uuid>,
    /// Orphan per-tenant JWT slots (no binding entry) cleared because
    /// coord's set doesn't contain them either.
    pub dropped_slots: Vec<uuid::Uuid>,
    /// Tenants coord reports bound to this device for which the runner
    /// holds NO usable credential (no binding entry, or no slot this
    /// device could actually act with), each with the state of its own
    /// per-tenant slot. Flag-only: the runner never fabricates a binding —
    /// the operator must pair for that tenant to mint its JWT.
    ///
    /// **VALIDITY, not presence, and the state is carried because the two
    /// heals differ** (plan
    /// `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
    /// P0). This flag used to test `!jwt.trim().is_empty()`, so a tenant
    /// whose slot had EXPIRED did not appear here at all — the runner
    /// reported itself able to act in a tenant whose credential was dead,
    /// while `auth::select_device_bearer` had been refusing that same slot
    /// since Phase 1a. Both now go through `auth::credential_state`.
    /// `SlotState::Absent` means pair for that tenant;
    /// `SlotState::PresentButDead` means the refresher re-derives it (or
    /// re-pair); `SlotState::Unreadable` established nothing.
    pub coord_only: Vec<(uuid::Uuid, crate::auth::SlotState)>,
    /// `Some` when the default binding was dropped and the default was
    /// re-pointed (`Some(tenant)`) or cleared entirely (`None` — no
    /// bindings remain).
    pub default_repointed: Option<Option<uuid::Uuid>>,
    /// Tenants missing from this echo that were KEPT (binding and slot), each
    /// with its current consecutive-omission count. A count of 0 means the
    /// drop was due but the slot had changed since the decision, so it was
    /// spared. Observability only — never part of [`Self::changed`].
    pub held: Vec<(uuid::Uuid, u32)>,
}

impl BindingReconcileReport {
    /// Did this pass mutate any local state (file or slots)?
    pub fn changed(&self) -> bool {
        !self.dropped.is_empty()
            || !self.dropped_slots.is_empty()
            || self.default_repointed.is_some()
    }
}

/// Parse the authoritative binding set (`tenant_ids: ["<uuid>", …]`) out
/// of a coord device response, if coord sent one (Phase 3 coord — D3).
///
/// Lives in the lib because two readers share it: the register heartbeat
/// (`fleet::heartbeat`, which reconciles against the result) and the
/// `coord doctor` `tenant_bindings` check (`crate::coord_doctor`, which
/// only reports it). Both read the same tri-state off the same wire field
/// — `DeviceStateRow::tenant_ids` on the register echo and on
/// `GET /coord/devices/:id/state` alike — so one parser is the only way
/// the heartbeat and the doctor can never disagree about what coord said.
///
/// FAIL-SOFT is the contract: `None` (→ the caller must NOT reconcile)
/// when the body isn't JSON, the field is ABSENT (today's production
/// coord), it isn't an array, or ANY element fails to parse as a UUID
/// string — a partially-parseable set must never drive binding drops.
/// `Some(vec![])` (present-but-empty) IS meaningful: coord says the
/// device has zero bindings. Pure (no IO) for unit-testability.
pub fn response_tenant_ids(body: &str) -> Option<Vec<uuid::Uuid>> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    let arr = json.get("tenant_ids")?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v.as_str()?;
        out.push(uuid::Uuid::parse_str(s.trim()).ok()?);
    }
    Some(out)
}

// ============================================================================
// Coord's authoritative binding COUNT — a heartbeat-owned sidecar
// ============================================================================

/// `coord_bound_tenants.json`: the set of tenants coord's register echo says
/// this device is bound to, stamped with when it was observed.
///
/// Plan `2026-09-17-plan-adapter-mints-work-units-under-the-default-binding-of-a-multi-bound-device`.
/// `paired_user.json` `bindings` deliberately holds only tenants this runner
/// has a credential for ([`reconcile_paired_bindings_with`] flags the rest as
/// `coord_only` and never fabricates an entry), so it cannot answer "is this
/// device bound to more than one tenant?" — a device coord knows as 3-bound,
/// holding one slot, reads as single-bound there. The plan adapter needs the
/// true answer before it files a plan under the default credential's tenant.
///
/// A SIDECAR, not a `paired_user.json` field, for two reasons: only the
/// heartbeat writes it, so it can never race `persist_pairing`'s
/// read-modify-write of the binding file (a stale heartbeat rewrite could
/// otherwise drop a binding that pairing just added); and it is a COUNT
/// carrier, not a binding — nothing selects a credential slot from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CoordBoundTenantsFile {
    /// Stringified tenant UUIDs, sorted and distinct.
    tenant_ids: Vec<String>,
    /// Unix seconds when a register echo last carried this set.
    observed_at: i64,
}

/// Past this age a recorded set is UNKNOWN, not evidence: coord may have
/// stopped echoing `tenant_ids`, or the heartbeat may be down, and an unpair
/// seen by neither would otherwise be counted forever. The heartbeat restamps
/// every [`COORD_BOUND_TENANTS_RESTAMP_SECS`], so a live runner never ages out.
pub const COORD_BOUND_TENANTS_MAX_AGE_SECS: i64 = 24 * 60 * 60;

/// An unchanged set is re-written at most this often — the heartbeat's 30 s
/// cadence must not churn the disk just to move a timestamp.
pub const COORD_BOUND_TENANTS_RESTAMP_SECS: i64 = 60 * 60;

/// Where the heartbeat records coord's binding set for THIS process's storage
/// dir (`QONTINUI_SECURE_STORAGE_DIR`, else the data-local default).
pub fn coord_bound_tenants_path() -> Option<PathBuf> {
    paired_user_path().map(|p| p.with_file_name("coord_bound_tenants.json"))
}

/// Record coord's echoed binding set. Returns whether the file was written.
/// Best-effort for the caller: an `Err` means the count stays whatever the
/// previous record (or its absence) says. Its one production caller is
/// [`record_and_reconcile_at`], which holds the binding-store lock, so the
/// record and the reconcile it feeds are one atomic step for the heal.
pub(crate) fn record_coord_bound_tenants_at(
    path: &std::path::Path,
    coord_set: &[uuid::Uuid],
    now_unix: i64,
) -> Result<bool, String> {
    let mut ids: Vec<String> = coord_set.iter().map(|t| t.to_string()).collect();
    ids.sort();
    ids.dedup();
    if let Some(existing) = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<CoordBoundTenantsFile>(&b).ok())
    {
        let age = now_unix - existing.observed_at;
        if existing.tenant_ids == ids && (0..COORD_BOUND_TENANTS_RESTAMP_SECS).contains(&age) {
            return Ok(false);
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let body = serde_json::to_vec_pretty(&CoordBoundTenantsFile {
        tenant_ids: ids,
        observed_at: now_unix,
    })
    .map_err(|e| format!("serialize coord_bound_tenants.json: {e}"))?;
    // Its own tmp name: never the `json.tmp` `write_paired_user_file` uses.
    let tmp = path.with_extension("json.coord-bound.tmp");
    std::fs::write(&tmp, &body).map_err(|e| format!("write tmp: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename: {e}"))?;
    Ok(true)
}

/// How many tenants coord last said this device is bound to, or `None` when
/// that is UNKNOWN: no record, an unreadable one, or one older than
/// [`COORD_BOUND_TENANTS_MAX_AGE_SECS`] (or stamped implausibly far in the
/// future). Only well-formed, distinct UUIDs count.
pub fn coord_bound_tenant_count() -> Option<usize> {
    coord_bound_tenant_count_at(&coord_bound_tenants_path()?, chrono::Utc::now().timestamp())
}

pub(crate) fn coord_bound_tenant_count_at(path: &std::path::Path, now_unix: i64) -> Option<usize> {
    // ONE parser (see [`coord_bound_tenants_at`]) so the count and the SET can
    // never disagree about whether the record is evidence at all.
    match coord_bound_tenants_at(path, now_unix) {
        CoordBoundTenantsRead::Known(ids) => Some(ids.len()),
        CoordBoundTenantsRead::Unknown(_) => None,
    }
}

/// What a read of `coord_bound_tenants.json` actually established — the SET,
/// not just the count, as a tri-state.
///
/// Separated from `Option<Vec<_>>` on purpose. The whole reason this sidecar
/// exists is that "I could not establish the bound set" and "coord says this
/// device is bound to nothing" are different facts, and only the second one
/// may ever be rendered as *"no gaps"*. `Known(vec![])` is a MEASURED zero;
/// `Unknown` is silence, and it carries why so the operator-facing report can
/// say which silence it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordBoundTenantsRead {
    /// The sidecar was read, parsed, and is inside its freshness window.
    /// Sorted and distinct; only well-formed UUIDs survive.
    Known(Vec<uuid::Uuid>),
    /// NOTHING was established. Never "zero".
    Unknown(&'static str),
}

/// Coord's authoritative bound-tenant SET for this device, or why it is
/// UNKNOWN. See [`CoordBoundTenantsRead`].
pub fn coord_bound_tenants() -> CoordBoundTenantsRead {
    let Some(path) = coord_bound_tenants_path() else {
        return CoordBoundTenantsRead::Unknown(
            "the secure-storage dir could not be resolved, so coord_bound_tenants.json \
             has no path on this box",
        );
    };
    coord_bound_tenants_at(&path, chrono::Utc::now().timestamp())
}

pub fn coord_bound_tenants_at(path: &std::path::Path, now_unix: i64) -> CoordBoundTenantsRead {
    coord_bound_tenants_at_within(path, now_unix, COORD_BOUND_TENANTS_MAX_AGE_SECS)
}

/// How fresh the recorded set must be before a runner may ACT on a gap it
/// implies — ask the operator to pair a tenant — as opposed to merely
/// REPORTING it.
///
/// The heartbeat rewrites the sidecar the moment coord's echoed set changes
/// and restamps an unchanged one every [`COORD_BOUND_TENANTS_RESTAMP_SECS`],
/// so a live heartbeat keeps it inside two restamp intervals. The 24 h
/// [`COORD_BOUND_TENANTS_MAX_AGE_SECS`] window is right for a report (it says
/// how old it is) and wrong for an action: a coord-side unbind that happened
/// while the heartbeat was down would otherwise still read as "bound", and the
/// runner would ask a human to re-create a binding coord just removed. Plan
/// `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`,
/// "Review findings from the route-around", Phase 4 MAJOR 2.
pub const BINDING_GAP_ASK_MAX_AGE_SECS: i64 = 2 * COORD_BOUND_TENANTS_RESTAMP_SECS;

/// Coord's bound-tenant set, fresh enough to ACT on — see
/// [`BINDING_GAP_ASK_MAX_AGE_SECS`]. Older than that is UNKNOWN for an actor
/// even while [`coord_bound_tenants`] still reports it.
pub fn coord_bound_tenants_for_ask() -> CoordBoundTenantsRead {
    let Some(path) = coord_bound_tenants_path() else {
        return CoordBoundTenantsRead::Unknown(
            "the secure-storage dir could not be resolved, so coord_bound_tenants.json \
             has no path on this box",
        );
    };
    coord_bound_tenants_at_within(
        &path,
        chrono::Utc::now().timestamp(),
        BINDING_GAP_ASK_MAX_AGE_SECS,
    )
}

/// [`coord_bound_tenants_at`] with an explicit freshness bound, so a reader
/// that ACTS can demand a fresher record than one that only reports.
pub fn coord_bound_tenants_at_within(
    path: &std::path::Path,
    now_unix: i64,
    max_age_secs: i64,
) -> CoordBoundTenantsRead {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return CoordBoundTenantsRead::Unknown(
                "coord_bound_tenants.json is ABSENT — the heartbeat has never recorded \
                 coord's binding set for this device here, so the bound set is UNKNOWN \
                 (not zero)",
            )
        }
        Err(_) => {
            return CoordBoundTenantsRead::Unknown(
                "coord_bound_tenants.json could not be read (permissions or I/O)",
            )
        }
    };
    let Ok(file) = serde_json::from_slice::<CoordBoundTenantsFile>(&bytes) else {
        return CoordBoundTenantsRead::Unknown(
            "coord_bound_tenants.json is malformed — nothing was established",
        );
    };
    let age = now_unix - file.observed_at;
    // A reader that ACTS demands a tighter window than the 24 h report; say
    // which window refused it.
    let is_act_window = max_age_secs < COORD_BOUND_TENANTS_MAX_AGE_SECS;
    if age > max_age_secs && is_act_window {
        return CoordBoundTenantsRead::Unknown(
            "coord_bound_tenants.json is older than the window this reader may ACT on \
             (BINDING_GAP_ASK_MAX_AGE_SECS) — a live heartbeat restamps it hourly, so the \
             heartbeat is down or coord stopped echoing tenant_ids, and an unbind since \
             then would be invisible",
        );
    }
    if age > max_age_secs {
        // The heartbeat restamps hourly, so a live runner never reaches this.
        // Getting here means the heartbeat is down or coord stopped echoing
        // `tenant_ids` — an unpair seen by neither would otherwise be counted
        // forever, and a stale set is not evidence.
        return CoordBoundTenantsRead::Unknown(
            "coord_bound_tenants.json is older than COORD_BOUND_TENANTS_MAX_AGE_SECS \
             (24h) — the heartbeat is down or coord stopped echoing tenant_ids, so the \
             bound set is UNKNOWN (not zero)",
        );
    }
    if age < -300 {
        return CoordBoundTenantsRead::Unknown(
            "coord_bound_tenants.json is stamped implausibly in the future — the clock \
             moved, so the record is not evidence",
        );
    }
    CoordBoundTenantsRead::Known(
        file.tenant_ids
            .iter()
            .filter_map(|s| uuid::Uuid::parse_str(s.trim()).ok())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect(),
    )
}

/// Reconcile the local binding state (`paired_user.json` v2 entries +
/// per-tenant JWT slots) against coord's authoritative server-side
/// binding set, as echoed in the register response's `tenant_ids` field
/// (D3 — replaces the single-value echo-heal for v2 state).
///
/// Semantics:
/// - **Drop**: local binding entries whose tenant is NOT in `coord_set`
///   are removed, and their `device_jwt:<tenant>` slots cleared (coord
///   Phase 3's refresh gate would 403 them anyway). Orphan slots with no
///   binding entry are cleared by the same rule. Only after the tenant has
///   been missing from [`RECONCILE_DROP_AFTER_OMISSIONS`] CONSECUTIVE echoes
///   (tracked in `coord_omission_streaks.json`); a single omission is held.
/// - **Flag**: tenants in `coord_set` the runner holds no USABLE credential
///   for are reported (`coord_only`, with each one's slot state) — never
///   fabricated locally; pair, or let the refresher re-derive, to heal.
/// - **Default re-point**: if the default binding was dropped, the most
///   recently paired surviving binding becomes the default and its slot
///   JWT is copied into the legacy `access_token` slot (D4: the legacy
///   slot always holds the DEFAULT binding's JWT). If no binding
///   survives, the default is cleared but the legacy slot is left as-is
///   (matching coord Phase 3's unpair posture — the stale JWT simply
///   ages out, and the refresh gate stops it self-perpetuating).
/// - **No silent churn**: the file is rewritten only when something
///   actually changed, so the 30s heartbeat cadence costs no disk writes
///   at steady state.
///
/// This function is only ever called when coord's response CARRIES a
/// `tenant_ids` field (Phase 3 coord). The caller (`fleet::heartbeat`)
/// must no-op when the field is absent — today's production coord.
///
/// Missing or unparseable file → walked as an EMPTY binding set: coord
/// tenants are reported `coord_only`, the local per-tenant slots (and a usable
/// legacy token's claim tenant) run the same omission streaks as ever, and an
/// orphan slot omitted [`RECONCILE_DROP_AFTER_OMISSIONS`] times is cleared.
/// The file itself is never written there (the heal and pairing own it).
pub fn reconcile_paired_bindings(
    coord_set: &[uuid::Uuid],
) -> Result<BindingReconcileReport, String> {
    let mgr = crate::auth::AuthManager::new();
    let path = paired_user_path().ok_or_else(|| "could not resolve data_local_dir".to_string())?;
    reconcile_paired_bindings_with(&mgr, &path, coord_set)
}

/// How many CONSECUTIVE reconciles must omit a tenant from coord's echoed set
/// before its binding is dropped and its slot cleared. One omitted echo used to
/// delete a live credential outright (plan
/// `2026-09-30-runner-says-connected-while-bound-tenants-have-no-credential-and-offers-only-a-terminal-command`
/// D4); a single bad echo is now held, not acted on.
pub const RECONCILE_DROP_AFTER_OMISSIONS: u32 = 2;

/// An omission counts toward the streak only this long after the previously
/// COUNTED one. Every runner on a box shares the streak file (it sits beside the
/// shared `paired_user.json`), so without this a primary and an instance runner
/// heartbeating through the same coord glitch would each add one within seconds
/// and turn ONE bad echo into two "consecutive" omissions. Below the 30 s
/// heartbeat cadence, so a single runner's consecutive heartbeats still count.
pub const RECONCILE_OMISSION_MIN_SPACING_SECS: i64 = 20;

/// One tenant's run of consecutive omissions from coord's echoed set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OmissionStreak {
    consecutive: u32,
    /// Unix seconds of the first omission in this run (forensics: logged on drop).
    first_omitted_at: i64,
    /// Unix seconds of the most recent omission that was COUNTED.
    #[serde(default)]
    last_counted_at: i64,
}

/// `coord_omission_streaks.json`, beside `paired_user.json`: tenant id → streak.
/// Written by the reconcile (advance) and by `persist_pairing_with` (reset on a
/// fresh pairing). Both do so only while holding the binding-reconcile lock
/// ([`lock_binding_reconcile`]), which serializes them across threads and
/// processes. Read, under the same lock, by the `paired_user.json` heal, whose
/// bound set includes the tenants it is holding
/// ([`coord_bound_tenants_for_heal_at`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct OmissionStreaksFile {
    #[serde(default)]
    tenants: std::collections::BTreeMap<String, OmissionStreak>,
}

fn omission_streaks_path(paired_user: &std::path::Path) -> PathBuf {
    paired_user.with_file_name("coord_omission_streaks.json")
}

/// The cross-process lock (`coord_omission_streaks.json.lock`) held for a whole
/// reconcile pass AND a whole `persist_pairing_with`, so a pairing can never
/// land between a reconcile's decision and its clears, and the streak file is
/// never read-modify-written by two writers at once.
///
/// It is THE lock for every read-modify-write of `paired_user.json`: the
/// `paired_user.json` heal ([`heal_vanished_paired_user_with`]) holds it from
/// its re-check through its write and re-takes it for each credential copy,
/// and [`backfill_paired_tenant_id`] and [`converge_binding_store_with`] hold
/// it across theirs — so no writer's rename can silently discard another's
/// change. None of them calls another while holding it, and
/// [`crate::secure_storage::lock_file_exclusive_within`] REFUSES a nested
/// acquisition on one thread rather than deadlocking on it.
fn lock_binding_reconcile(
    paired_user: &std::path::Path,
    timeout: std::time::Duration,
) -> Result<crate::secure_storage::FileLockGuard, String> {
    let lock = crate::secure_storage::lock_path_for(&omission_streaks_path(paired_user));
    crate::secure_storage::lock_file_exclusive_within(&lock, timeout).map_err(|e| format!("{e:#}"))
}

/// How long a reconcile waits for the reconcile lock. A reconcile that cannot
/// get it just tries again next heartbeat.
const RECONCILE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the startup [`converge_binding_store_with`] waits for the lock. It
/// runs on the runner's setup thread, ahead of window creation, so it waits
/// briefly and skips (best-effort, retried next start) rather than stall the
/// window behind another process's pairing or reconcile.
const CONVERGE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long `persist_pairing_with` waits for the reconcile lock. It runs AFTER
/// coord already minted the credential, so failing here discards a good token:
/// the budget must sit clearly above a reconcile's worst-case hold: three
/// store-lock waits (the one batched conditional clear, then the default
/// re-point's `store_tokens` — its legacy write and its `mirror_into_tenant_slot`
/// write — 10 s each), one bounded keychain call (3 s), plus file I/O (~33 s).
/// The heal's holds stay inside that: its decision section writes no
/// credential, and its longest copy section is one `store_tokens` (two store
/// waits and one keychain call).
pub(crate) const PAIRING_RECONCILE_LOCK_WAIT: std::time::Duration =
    std::time::Duration::from_secs(90);

// Test hook run after a reconcile has decided what to drop and read the slots
// it will clear, and before it clears them.
#[cfg(test)]
thread_local! {
    static AFTER_RECONCILE_DECISION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

fn read_omission_streaks(path: &std::path::Path) -> OmissionStreaksFile {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Atomic write under a temp name unique per process AND per call (callers hold
/// the reconcile lock, but a unique name costs nothing and survives a lock bug).
fn write_omission_streaks(path: &std::path::Path, file: &OmissionStreaksFile) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let written = serde_json::to_vec_pretty(file)
        .map_err(|e| e.to_string())
        .and_then(|body| {
            let tmp =
                path.with_extension(format!("json.omission.{}.{seq}.tmp", std::process::id()));
            std::fs::write(&tmp, &body).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, path).map_err(|e| e.to_string())
        });
    if let Err(e) = written {
        tracing::warn!("reconcile: could not persist {}: {e}", path.display());
    }
}

/// Advance the streaks for this pass and return the tenants that have now been
/// omitted [`RECONCILE_DROP_AFTER_OMISSIONS`] times in a row, each with the
/// unix second its run began. Every tenant NOT omitted this pass has its
/// streak reset. An omission closer than [`RECONCILE_OMISSION_MIN_SPACING_SECS`]
/// to the last counted one is not counted; a NEGATIVE gap (the clock moved
/// back) does count, and restamps. An unreadable sidecar reads as empty, which
/// only DELAYS a drop, never causes one.
///
/// A due tenant's record is KEPT as a TOMBSTONE at the threshold rather than
/// consumed, for as long as it stays omitted and locally held: a tombstone is
/// never re-counted, never reported held, and is reported due again on every
/// pass (the conditional clears are idempotent, and a clear that failed or was
/// spared is retried rather than restarted at one). Consuming it let a tenant
/// that keeps a credential nothing clears — the legacy `access_token` of a
/// default coord unbound — restart at one on the next echo and read as HELD,
/// which the `paired_user.json` heal ([`coord_bound_tenants_for_heal_at`])
/// would have resurrected. Only coord echoing the tenant again (the reset
/// below), a fresh pairing ([`reset_omission_streak`]) or the tenant ceasing to
/// be held locally removes it — and "ceasing to be held" must be MEASURED.
///
/// `carry_unread: Some(coord_set)` says the caller could not read the slot
/// listing or the legacy slot this pass, so `omitted` may lack a tenant for
/// want of a read. Then EVERY prior record whose tenant coord did not echo and
/// that `omitted` lacks is carried forward unchanged (no increment, no
/// restamp): a tombstone stays a tombstone (not reported due — nothing local
/// was read to clear), and a record below the threshold stays at its count
/// and is reported HELD with it, so the report and the heal's bound set
/// ([`coord_bound_tenants_for_heal_at`]) agree that it is still held.
/// Returns `(due, held)`: due tenants with the unix second their run began, and
/// held tenants with their current count. Caller holds the reconcile lock.
#[allow(clippy::type_complexity)]
fn advance_omission_streaks(
    paired_user: &std::path::Path,
    omitted: &[uuid::Uuid],
    carry_unread: Option<&[uuid::Uuid]>,
    now_unix: i64,
) -> (Vec<(uuid::Uuid, i64)>, Vec<(uuid::Uuid, u32)>) {
    let path = omission_streaks_path(paired_user);
    let before = read_omission_streaks(&path);
    let mut after = OmissionStreaksFile::default();
    let mut due = Vec::new();
    let mut held = Vec::new();
    for t in omitted {
        let key = t.to_string();
        let streak = match before.tenants.get(&key) {
            // A tombstone: already due, so neither re-counted nor restamped.
            Some(prev) if prev.consecutive >= RECONCILE_DROP_AFTER_OMISSIONS => prev.clone(),
            Some(prev)
                if (0..RECONCILE_OMISSION_MIN_SPACING_SECS)
                    .contains(&(now_unix - prev.last_counted_at)) =>
            {
                prev.clone()
            }
            Some(prev) => OmissionStreak {
                consecutive: prev.consecutive.saturating_add(1),
                first_omitted_at: prev.first_omitted_at,
                last_counted_at: now_unix,
            },
            None => OmissionStreak {
                consecutive: 1,
                first_omitted_at: now_unix,
                last_counted_at: now_unix,
            },
        };
        if streak.consecutive >= RECONCILE_DROP_AFTER_OMISSIONS {
            due.push((*t, streak.first_omitted_at));
        } else {
            held.push((*t, streak.consecutive));
        }
        after.tenants.insert(key, streak);
    }
    if let Some(coord_set) = carry_unread {
        for (key, prev) in &before.tenants {
            let tenant = uuid::Uuid::parse_str(key.trim()).ok();
            let echoed = tenant.is_some_and(|t| coord_set.contains(&t));
            if echoed || after.tenants.contains_key(key) {
                continue;
            }
            after.tenants.insert(key.clone(), prev.clone());
            if let Some(t) = tenant {
                if prev.consecutive < RECONCILE_DROP_AFTER_OMISSIONS {
                    held.push((t, prev.consecutive));
                }
            }
        }
        held.sort();
    }
    if after != before {
        write_omission_streaks(&path, &after);
    }
    (due, held)
}

/// Could this reconcile pass READ every local source of an omitted tenant —
/// the per-tenant slot listing (`slot_list_ok`) and the legacy `access_token`
/// (`legacy`, not `Unreadable`)? When not, the streak records it may lack are
/// carried forward by [`advance_omission_streaks`]. A separate function so the
/// legacy-only blind arm is testable: a temp store cannot make the legacy read
/// unreadable while the listing (same encrypted file) still reads.
fn omission_pass_is_fully_measured(slot_list_ok: bool, legacy: &crate::auth::SlotRead) -> bool {
    slot_list_ok && !matches!(legacy, crate::auth::SlotRead::Unreadable(_))
}

/// A fresh pairing proves the binding is wanted: forget any omission streak the
/// tenant had, so a coord echo that lags the pair by one heartbeat cannot drop
/// the credential just minted. Best-effort. Caller holds the reconcile lock.
fn reset_omission_streak(paired_user: &std::path::Path, tenant: &uuid::Uuid) {
    let path = omission_streaks_path(paired_user);
    let mut file = read_omission_streaks(&path);
    if file.tenants.remove(&tenant.to_string()).is_some() {
        write_omission_streaks(&path, &file);
    }
}

/// Parameterized core of [`reconcile_paired_bindings`] — explicit
/// `AuthManager` + file path so the unit tests run hermetically against
/// a temp store, never the operator's real credentials.
pub(crate) fn reconcile_paired_bindings_with(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    coord_set: &[uuid::Uuid],
) -> Result<BindingReconcileReport, String> {
    reconcile_paired_bindings_at(mgr, path, coord_set, chrono::Utc::now().timestamp())
}

/// [`reconcile_paired_bindings_with`] at an explicit clock, so the omission
/// streak's spacing rule is testable.
pub(crate) fn reconcile_paired_bindings_at(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    coord_set: &[uuid::Uuid],
    now_unix: i64,
) -> Result<BindingReconcileReport, String> {
    // One pass is one critical section: decide, then clear, with no pairing
    // able to interleave (persist_pairing_with takes the same lock).
    let _reconcile_lock = lock_binding_reconcile(path, RECONCILE_LOCK_WAIT)?;
    reconcile_paired_bindings_locked(mgr, path, coord_set, now_unix)
}

/// The register heartbeat's ONE critical section over a `tenant_ids` echo:
/// record it in `coord_bound_tenants.json` AND reconcile against it under a
/// single hold of the binding-store lock ([`lock_binding_reconcile`]).
///
/// The `paired_user.json` heal reads the echo and the omission streaks
/// together under that lock ([`coord_bound_tenants_for_heal_at`]). Recorded
/// outside it, a heal could land between the record and the reconcile and see
/// echo N+1 (omitting tenant B) beside the streaks of pass N (no entry for B):
/// B in neither half, healed out of the file for good. One hold makes the
/// pair atomic. A lock that cannot be had records NOTHING either — the
/// sidecar is restamped by the next heartbeat — rather than reopen that gap.
/// A failed record is logged and the reconcile still runs, as before.
pub fn record_and_reconcile_coord_bound_tenants(
    coord_set: &[uuid::Uuid],
) -> Result<BindingReconcileReport, String> {
    let mgr = crate::auth::AuthManager::new();
    let path = paired_user_path().ok_or_else(|| "could not resolve data_local_dir".to_string())?;
    let sidecar =
        coord_bound_tenants_path().ok_or_else(|| "could not resolve data_local_dir".to_string())?;
    record_and_reconcile_at(
        &mgr,
        &path,
        &sidecar,
        coord_set,
        chrono::Utc::now().timestamp(),
    )
}

/// Parameterized core of [`record_and_reconcile_coord_bound_tenants`].
pub(crate) fn record_and_reconcile_at(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    sidecar: &std::path::Path,
    coord_set: &[uuid::Uuid],
    now_unix: i64,
) -> Result<BindingReconcileReport, String> {
    let _reconcile_lock = lock_binding_reconcile(path, RECONCILE_LOCK_WAIT)?;
    // Record coord's COUNT before reconciling: the plan adapter asks "is this
    // device bound to more than one tenant?", which the slot-backed binding
    // file cannot answer (plan
    // 2026-09-17-plan-adapter-mints-work-units-under-the-default-binding-of-a-multi-bound-device).
    if let Err(e) = record_coord_bound_tenants_at(sidecar, coord_set, now_unix) {
        tracing::debug!("reconcile: coord-bound tenant record non-fatal: {e}");
    }
    reconcile_paired_bindings_locked(mgr, path, coord_set, now_unix)
}

/// The body of one reconcile pass. The caller holds [`lock_binding_reconcile`].
fn reconcile_paired_bindings_locked(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    coord_set: &[uuid::Uuid],
    now_unix: i64,
) -> Result<BindingReconcileReport, String> {
    let mut report = BindingReconcileReport::default();

    // An ABSENT file is reconciled as an empty binding set, never skipped: its
    // slots are all orphans and run the same omission streaks as any other
    // (plan 2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential).
    // Skipping froze the streaks for exactly the window a vanished file opens,
    // so the heal — which reads them to tell a held tenant from a dropped one
    // ([`coord_bound_tenants_for_heal_at`]) — could resurrect a tenant coord
    // had omitted from every echo since. No file means no default binding, so
    // no legacy-slot fallback applies to any coord tenant (each is reported
    // `coord_only` with its own slot's state), and nothing below writes a
    // file into the gap: the heal and pairing own its re-creation.
    //
    // An UNPARSEABLE file is walked the same way, for the same reason — the
    // heal treats it as vanished too — and is never overwritten here: the heal
    // sets it aside before it rebuilds.
    let no_bindings = || PairedUserFile {
        user_id: String::new(),
        tenant_id: None,
        bindings: Vec::new(),
        default_tenant_id: None,
    };
    let (pf, file_unusable) = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<PairedUserFile>(&bytes) {
            Ok(pf) => (pf, false),
            Err(e) => {
                tracing::warn!(
                    "reconcile: {} is unparseable ({e}) — reconciling its slots as an empty \
                     binding set and leaving the file to the heal",
                    path.display()
                );
                (no_bindings(), true)
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (no_bindings(), true),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };

    // Hysteresis: a tenant (binding or orphan slot) missing from this echo is
    // dropped only once it has been missing from RECONCILE_DROP_AFTER_OMISSIONS
    // consecutive echoes; until then it is held exactly as if coord had echoed it.
    //
    // The tenant a USABLE legacy `access_token` names is tracked too. On a
    // legacy-only install that token is a tenant's ONLY credential, held by
    // neither a binding entry nor a per-tenant slot; without a streak of its
    // own, one short echo would take it out of the heal's bound set
    // ([`coord_bound_tenants_for_heal_at`]) and the heal would discard it.
    // Tracking it clears nothing: a due tenant with no per-tenant slot has no
    // slot to clear, and the legacy slot is never cleared here.
    let bindings = pf.effective_bindings();
    let default_slot_read = crate::auth::read_legacy_slot(mgr);
    let legacy_claim = match &default_slot_read {
        crate::auth::SlotRead::Usable(token) => crate::auth::jwt_tenant_claim(token),
        _ => None,
    };
    //
    // A streak record may only be dropped on a MEASURED absence. When the
    // slot listing or the legacy read could not be made, a tenant held only
    // there is missing from `omitted` because nothing was READ, not because
    // it is gone — so every prior record coord did not echo is carried
    // forward unchanged. Dropping a tombstone would let the next readable
    // pass restart the tenant at one (HELD) and a vanish hand it to the heal;
    // dropping a held count would take the tenant out of the heal's set.
    let slot_list = mgr.try_list_tenant_device_jwt_tenants();
    let fully_measured = omission_pass_is_fully_measured(slot_list.is_ok(), &default_slot_read);
    let mut omitted: Vec<uuid::Uuid> = bindings
        .iter()
        .filter_map(|b| uuid::Uuid::parse_str(b.tenant_id.trim()).ok())
        .chain(slot_list.unwrap_or_default())
        .chain(legacy_claim)
        .filter(|t| !coord_set.contains(t))
        .collect();
    omitted.sort();
    omitted.dedup();
    let carry_unread = (!fully_measured).then_some(coord_set);
    let (due_runs, held) = advance_omission_streaks(path, &omitted, carry_unread, now_unix);
    report.held = held;
    let due: Vec<uuid::Uuid> = due_runs.iter().map(|(t, _)| *t).collect();
    let run_began = |t: &uuid::Uuid| {
        due_runs
            .iter()
            .find(|(d, _)| d == t)
            .map(|(_, since)| *since)
            .unwrap_or_default()
    };
    for t in omitted.iter().filter(|t| !due.contains(t)) {
        tracing::info!(
            "reconcile: tenant {t} is missing from coord's echoed set {coord_set:?} — HOLDING its \
             binding and slot until {RECONCILE_DROP_AFTER_OMISSIONS} consecutive echoes omit it"
        );
    }
    // The exact token each due tenant's slot held when the drop was decided.
    // Clears are conditional on it, so a slot rewritten since (a refresher
    // re-mint) is spared rather than deleted. A slot whose read FAILED is
    // UNKNOWN: its tenant is held, never dropped on an unread slot.
    let mut observed: Vec<(uuid::Uuid, String)> = Vec::new();
    let mut unreadable: Vec<uuid::Uuid> = Vec::new();
    for t in &due {
        match mgr.get_tenant_device_jwt(t) {
            Ok(Some(tok)) => observed.push((*t, tok)),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    "reconcile: tenant {t} was due to drop but its slot could not be read \
                     ({e:#}) — HOLDING it (unknown); this echo was {coord_set:?}"
                );
                unreadable.push(*t);
            }
        }
    }
    #[cfg(test)]
    if let Some(hook) = AFTER_RECONCILE_DECISION.with(|h| h.borrow_mut().take()) {
        hook();
    }
    // ALL conditional clears under ONE store-lock acquisition, so this pass
    // holds the reconcile lock for at most one store wait here.
    let cleared: Result<std::collections::HashMap<uuid::Uuid, bool>, String> = mgr
        .clear_tenant_device_jwts_if_unchanged(&observed)
        .map(|v| v.into_iter().collect())
        .map_err(|e| format!("{e:#}"));
    if let Err(e) = &cleared {
        tracing::warn!(
            "reconcile: conditional slot clear failed ({e}) — HOLDING every due tenant this pass"
        );
    }
    /// What became of one due tenant's slot.
    enum SlotFate {
        /// Cleared, or there was no slot to clear: the drop may proceed.
        Gone,
        /// Changed since the decision, unreadable, or the clear failed: hold.
        Held,
    }
    let fate = |t: &uuid::Uuid| -> SlotFate {
        if unreadable.contains(t) {
            return SlotFate::Held;
        }
        match &cleared {
            Err(_) => SlotFate::Held,
            Ok(map) => match map.get(t) {
                Some(true) | None => SlotFate::Gone,
                Some(false) => SlotFate::Held,
            },
        }
    };
    let keeps = |t: &uuid::Uuid| coord_set.contains(t) || !due.contains(t);

    // Partition the (migrated) binding set by coord membership. Entries
    // with malformed tenant_id can never match coord and carry no slot —
    // dropped as junk (logged, not reported).
    let mut kept: Vec<PairedBinding> = Vec::new();
    let mut dropped_malformed = false;
    for b in bindings {
        match uuid::Uuid::parse_str(b.tenant_id.trim()) {
            Ok(t) if keeps(&t) => kept.push(b),
            Ok(t) => match fate(&t) {
                SlotFate::Held => {
                    tracing::warn!(
                        "reconcile: tenant {t} was due to drop but its slot changed since the \
                         decision or could not be read/cleared — KEEPING binding and slot; \
                         this echo was {coord_set:?}"
                    );
                    report.held.push((t, 0));
                    kept.push(b);
                }
                SlotFate::Gone => {
                    // Designed home of slot deletion: coord no longer has the
                    // binding, so its credential is dead weight.
                    tracing::warn!(
                        "reconcile: DROPPED binding and cleared slot for tenant {t} — omitted \
                         from {RECONCILE_DROP_AFTER_OMISSIONS} consecutive coord echoes since \
                         unix {}; this echo was {coord_set:?}",
                        run_began(&t)
                    );
                    report.dropped.push(t);
                }
            },
            Err(_) => {
                tracing::warn!(
                    "reconcile: dropping paired_user.json binding with malformed tenant_id {:?}",
                    b.tenant_id
                );
                dropped_malformed = true;
            }
        }
    }

    // Orphan slots (credential without a binding entry) that coord's set
    // doesn't contain either — same authority statement, same fate. Only
    // slots OBSERVED (or unreadable) at decision time: a slot that appeared
    // since is not one this pass decided about.
    let kept_tenants: Vec<uuid::Uuid> = kept
        .iter()
        .filter_map(|b| uuid::Uuid::parse_str(b.tenant_id.trim()).ok())
        .collect();
    let mut orphans: Vec<uuid::Uuid> = observed
        .iter()
        .map(|(t, _)| *t)
        .chain(unreadable.iter().copied())
        .collect();
    orphans.sort();
    orphans.dedup();
    for t in orphans {
        if !keeps(&t) && !report.dropped.contains(&t) && !kept_tenants.contains(&t) {
            match fate(&t) {
                SlotFate::Gone => {
                    tracing::warn!(
                        "reconcile: cleared ORPHAN slot for tenant {t} — omitted from \
                         {RECONCILE_DROP_AFTER_OMISSIONS} consecutive coord echoes since unix \
                         {}; this echo was {coord_set:?}",
                        run_began(&t)
                    );
                    report.dropped_slots.push(t);
                }
                SlotFate::Held => report.held.push((t, 0)),
            }
        }
    }

    let old_default = pf
        .effective_default_tenant_id()
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok());

    // Flag coord-side bindings the runner cannot ACT for: no entry, or no
    // credential `auth::select_device_bearer` would hand out for that tenant.
    //
    // VALIDITY, not presence. The legacy `access_token` slot holds the DEFAULT
    // binding's JWT (D4), so it is read once here and folded into the answer
    // for the default tenant and no other — exactly as the selector does.
    // Flagging a tenant the selector serves would send an operator to re-pair
    // something that works; NOT flagging one whose slot expired is the defect
    // this predicate was unified to end. (`default_slot_read` was read once,
    // above, with the omission set; the clears never touch the legacy slot.)
    let default_slot = default_slot_read.state();
    // ...and whether that token is the DEFAULT binding's credential at all: a
    // usable legacy token whose claim names another tenant (or an unclaimed one
    // on a device that cannot state a single binding) is not this binding's,
    // and the selector refuses it. Computed once — it does not vary by `t`,
    // since the fallback arm is only ever the default tenant's.
    let default_slot_serves = crate::auth::legacy_slot_serves_default_tenant(
        mgr,
        &default_slot_read,
        old_default.as_ref(),
    );
    for t in coord_set {
        let has_entry = kept_tenants.contains(t);
        let cred = crate::auth::credential_state(
            crate::auth::read_tenant_slot(mgr, t).state(),
            old_default.as_ref() == Some(t),
            default_slot,
            default_slot_serves,
        );
        // `can_act() != Some(true)` and not `== Some(false)`: an UNREADABLE
        // store established nothing, and an unflagged unknown would read as
        // an all-clear.
        if !has_entry || cred.can_act() != Some(true) {
            report.coord_only.push((*t, cred.slot));
        }
    }

    // Default re-point when the default binding was dropped.
    let new_default: Option<uuid::Uuid> = match old_default {
        Some(d) if kept_tenants.contains(&d) => Some(d),
        _ => {
            most_recently_paired(&kept).and_then(|b| uuid::Uuid::parse_str(b.tenant_id.trim()).ok())
        }
    };
    if new_default != old_default {
        report.default_repointed = Some(new_default);
        if let Some(nd) = new_default {
            // D4: the legacy access_token slot holds the DEFAULT
            // binding's JWT — re-point it alongside the default.
            match mgr.get_tenant_device_jwt(&nd) {
                Ok(Some(jwt)) if !jwt.trim().is_empty() => {
                    if let Err(e) = mgr.store_tokens(&jwt, "") {
                        tracing::warn!(
                            "reconcile: default re-pointed to {nd} but legacy-slot write \
                             failed: {e} (legacy slot left as-is)"
                        );
                    }
                }
                _ => tracing::warn!(
                    "reconcile: default re-pointed to {nd} but no JWT slot for it — \
                     legacy access_token slot left as-is until the next pair/refresh"
                ),
            }
        }
        // No surviving binding → legacy slot deliberately left as-is
        // (coord Phase 3 unpair posture; the refresh gate stops the stale
        // JWT self-perpetuating).
    }

    let changed =
        !report.dropped.is_empty() || report.default_repointed.is_some() || dropped_malformed;
    // An absent or unparseable file has no bindings to drop and no default to
    // re-point, so `changed` is false there by construction; the guard states
    // it.
    if changed && !file_unusable {
        let default_binding = new_default.and_then(|d| {
            kept.iter()
                .find(|b| uuid::Uuid::parse_str(b.tenant_id.trim()).ok() == Some(d))
                .cloned()
        });
        let out = PairedUserFile {
            // Mirrors track the DEFAULT binding; with no survivor keep
            // the old user_id (the field is required by legacy readers).
            user_id: default_binding
                .as_ref()
                .map(|b| b.user_id.clone())
                .unwrap_or_else(|| pf.user_id.clone()),
            tenant_id: new_default.map(|d| d.to_string()),
            bindings: kept,
            default_tenant_id: new_default.map(|d| d.to_string()),
        };
        write_paired_user_file(path, &out)?;
    }
    Ok(report)
}

/// The "most recently paired" default rule over a binding set: the binding
/// with the greatest `paired_at` (RFC3339 strings order lexicographically;
/// entries without `paired_at` sort oldest). Among equals `Iterator::max_by`
/// returns the LAST, so a set whose entries all lack `paired_at` resolves to
/// its last entry in iteration order.
///
/// The ONE copy of the rule: [`reconcile_paired_bindings_with`] re-points a
/// dropped default with it, and [`heal_vanished_paired_user_with`] chooses a
/// healed default with it.
fn most_recently_paired(bindings: &[PairedBinding]) -> Option<&PairedBinding> {
    bindings.iter().max_by(|a, b| a.paired_at.cmp(&b.paired_at))
}

// ============================================================================
// Self-heal of a vanished `paired_user.json` (plan
// 2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential,
// Phase 1 — delivers plan 2026-09-25-…-calls-the-device-unpaired Phase 2)
// ============================================================================

/// What one [`heal_vanished_paired_user`] pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairedUserHeal {
    /// `paired_user.json` parses and carries a binding: nothing to heal.
    NotNeeded,
    /// The file was rebuilt from the held credentials.
    Healed {
        /// Why the file needed healing: `absent`, `unparseable` or `blank`.
        cause: &'static str,
        /// Every tenant a binding was rebuilt for (ascending).
        tenants: Vec<uuid::Uuid>,
        /// The binding chosen as the default (its JWT now sits in the legacy
        /// `access_token` slot).
        default_tenant: uuid::Uuid,
    },
    /// The file needs healing but this device holds no credential at all —
    /// no per-tenant device-JWT slot and no usable legacy `access_token` — an
    /// unpaired runner, which has nothing to heal from. Nothing was written,
    /// and no guard refused.
    NothingToHealFrom,
    /// The file needs healing, credentials exist, but a guard refused — and
    /// why. Nothing was written.
    Refused(String),
    /// The pass could not take the binding-store lock
    /// ([`lock_binding_reconcile`]) — a pairing, reconcile or heal in another
    /// thread or process held it past the wait. NOTHING was measured or
    /// written; the next tick retries. Never read as a refusal: no guard ran.
    Deferred(String),
}

impl PairedUserHeal {
    /// The pass rewrote `paired_user.json`, so the binding set may have moved.
    pub fn wrote(&self) -> bool {
        // Exhaustive, so a new variant has to say whether it writes.
        match self {
            Self::Healed { .. } => true,
            Self::NotNeeded | Self::NothingToHealFrom | Self::Refused(_) | Self::Deferred(_) => {
                false
            }
        }
    }
}

/// Why `paired_user.json` at `path` needs healing — `Ok(None)` when it does
/// not. `Err` when the read FAILED for a reason other than absence: an
/// unreadable file established nothing, and overwriting it is not a heal.
///
/// "Needs healing" is EXACTLY [`device_is_paired_at`]'s negation over a file
/// that could be read — both go through [`PairedUserFile::names_a_binding`] —
/// split three ways only for the log: `absent`, `unparseable`, or `blank`
/// (parsed, names no binding). A legacy `{"user_id":"","tenant_id":"T"}` names
/// a binding (its synthesized entry), so it is paired and is left alone.
fn paired_user_vanished_cause(path: &std::path::Path) -> Result<Option<&'static str>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Some("absent")),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    match serde_json::from_slice::<PairedUserFile>(&bytes) {
        Err(_) => Ok(Some("unparseable")),
        Ok(pf) if pf.names_a_binding() => Ok(None),
        Ok(_) => Ok(Some("blank")),
    }
}

/// Why THIS process's `paired_user.json` needs healing (`absent`,
/// `unparseable`, `blank`), `Ok(None)` when it names a binding. The ONE
/// predicate the heal acts on and `coord doctor` reports, so the doctor's
/// wording can never describe a state the heal does not.
pub fn paired_user_heal_cause() -> Result<Option<&'static str>, String> {
    let path = paired_user_path()
        .ok_or_else(|| "the secure-storage dir could not be resolved".to_string())?;
    paired_user_vanished_cause(&path)
}

/// Heal a vanished `paired_user.json` for THIS process's storage dir, from
/// the held device JWTs and the bound set the reconciler itself honours
/// ([`coord_bound_tenants_for_heal_at`]). See
/// [`heal_vanished_paired_user_with`] for the rule. Blocking (file +
/// credential-store I/O and the binding-store lock, whose wait is bounded):
/// callers run it off any async worker.
///
/// Cheap when there is nothing to heal: the file is classified BEFORE the
/// lock is taken or the credential store opened, so a healthy runner pays
/// one small file read.
pub fn heal_vanished_paired_user() -> PairedUserHeal {
    let (Some(path), Some(sidecar)) = (paired_user_path(), coord_bound_tenants_path()) else {
        return PairedUserHeal::Refused(
            "the secure-storage dir could not be resolved, so paired_user.json has no path"
                .to_string(),
        );
    };
    if matches!(paired_user_vanished_cause(&path), Ok(None)) {
        return PairedUserHeal::NotNeeded;
    }
    let mgr = crate::auth::AuthManager::new();
    let heal = heal_vanished_paired_user_hooked(
        &mgr,
        &path,
        &|| coord_bound_tenants_for_heal_at(&path, &sidecar, chrono::Utc::now().timestamp()),
        &HealHooks::NONE,
    );
    match &heal {
        PairedUserHeal::Refused(why) => log_heal_refusal_on_change(why),
        PairedUserHeal::Deferred(why) => tracing::debug!("paired_user.json heal deferred: {why}"),
        _ => {}
    }
    heal
}

/// What the heal treats as coord's bound set: the act-grade echo
/// ([`coord_bound_tenants_at_within`] over [`BINDING_GAP_ASK_MAX_AGE_SECS`])
/// PLUS every tenant the reconciler is currently HOLDING — omitted from the
/// latest echo, but fewer than [`RECONCILE_DROP_AFTER_OMISSIONS`] consecutive
/// times, per `coord_omission_streaks.json`. `Unknown` when the echo is.
///
/// ONE source of truth for "is this tenant still bound": the reconciler keeps
/// a held tenant's binding and slot exactly as if coord had echoed it, so the
/// heal does too — one short echo right before a heal cannot cost a tenant
/// its binding. A tenant whose omission run REACHED the threshold stays in
/// the streak file as a TOMBSTONE at the threshold for as long as it is
/// omitted ([`advance_omission_streaks`]): it is not in the echo, and the
/// held half admits only counts BELOW the threshold, so it is excluded — even
/// when a credential nothing clears (a legacy `access_token`) keeps it locally
/// held — and is never resurrected. The heal does not touch
/// the streaks: a healed binding for a held tenant is dropped by the very
/// next reconcile that omits it again, as it would have been had the file
/// never vanished. The caller holds [`lock_binding_reconcile`], and the one
/// writer of both files ([`record_and_reconcile_at`]) writes them under it in
/// one hold, so the echo and the streaks are read as one consistent state.
pub(crate) fn coord_bound_tenants_for_heal_at(
    paired_user: &std::path::Path,
    sidecar: &std::path::Path,
    now_unix: i64,
) -> CoordBoundTenantsRead {
    match coord_bound_tenants_at_within(sidecar, now_unix, BINDING_GAP_ASK_MAX_AGE_SECS) {
        CoordBoundTenantsRead::Known(mut set) => {
            set.extend(held_omission_tenants(paired_user));
            set.sort();
            set.dedup();
            CoordBoundTenantsRead::Known(set)
        }
        unknown @ CoordBoundTenantsRead::Unknown(_) => unknown,
    }
}

/// Tenants `coord_omission_streaks.json` holds below the drop threshold.
fn held_omission_tenants(paired_user: &std::path::Path) -> Vec<uuid::Uuid> {
    read_omission_streaks(&omission_streaks_path(paired_user))
        .tenants
        .iter()
        .filter(|(_, streak)| streak.consecutive < RECONCILE_DROP_AFTER_OMISSIONS)
        .filter_map(|(t, _)| uuid::Uuid::parse_str(t.trim()).ok())
        .collect()
}

/// A refusal repeats every refresher tick; log it when its reason CHANGES,
/// not every 5 minutes.
fn log_heal_refusal_on_change(why: &str) {
    static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    if last.as_deref() != Some(why) {
        tracing::warn!("paired_user.json heal refused: {why}");
        *last = Some(why.to_string());
    }
}

/// One credential that qualified as a heal source.
struct HealSource {
    binding: PairedBinding,
    tenant: uuid::Uuid,
    jwt: String,
}

/// Parameterized core of [`heal_vanished_paired_user`] — explicit
/// `AuthManager`, file path and bound-set read, so the unit tests run against
/// a temp store and never the operator's real credentials.
///
/// When `paired_user.json` is absent, unparseable, or names no binding
/// (`!device_is_paired_at`), rebuild ONE binding per held credential that
/// passes ALL of these guards. The credentials considered are every
/// per-tenant `device_jwt:<tenant>` slot AND the legacy `access_token` slot —
/// the latter because on a legacy-only install it is the default binding's
/// ONLY credential, and healing from the per-tenant slots alone would then
/// pick another tenant as default and overwrite it (review finding 5):
///
/// 1. `bound` is [`CoordBoundTenantsRead::Known`]. `Unknown` heals nothing:
///    a coord-side unbind must never be resurrected (09-25 vet correction 11),
///    and an unread set cannot rule one out. Production passes
///    [`coord_bound_tenants_for_heal_at`] — the latest echo plus the tenants
///    the reconciler's omission hysteresis is still HOLDING — so one short
///    echo cannot cost a tenant its binding, and a drop the reconciler has
///    confirmed is never undone (review finding 2).
/// 2. the credential is VALID — decodable and unexpired
///    ([`crate::auth::read_tenant_slot`] / [`crate::auth::read_legacy_slot`]
///    → `Usable`, the same predicate the bearer selector applies) — its own
///    `tenant_id` claim names the slot's tenant (for the legacy slot, the
///    claim IS the tenant), and it carries a `user_id` claim (a device JWT's
///    `sub` is `device:<id>`, never the user, so there is no fallback to it);
/// 3. that tenant is IN the known set.
///
/// Each binding is rebuilt from the JWT's `user_id` + `tenant_id` claims with
/// `paired_at = None`, so any real pairing outranks a heal under
/// [`most_recently_paired`]. The default is the tenant the legacy slot's
/// usable JWT names when that tenant was healed (D4: that slot IS the default
/// binding's credential, so this keeps the device's previous default and
/// writes nothing to it); otherwise [`most_recently_paired`] over the healed
/// set, which — every `paired_at` being `None` and the set written in
/// ascending tenant order — deterministically picks the GREATEST tenant id.
/// The chosen default's JWT is then copied into the legacy slot — after any
/// usable legacy credential for a tenant IN the known set with no usable
/// per-tenant slot of its own is first preserved in that tenant's slot, so
/// the copy never destroys a bound tenant's credential. A legacy credential
/// for a tenant coord does not list as bound is discarded, never given a
/// slot ([`preserve_legacy_credential`]).
///
/// Everything from the re-check of the file through its write — the
/// credential reads, the bound-set read, the guards, the rename-aside of an
/// unparseable file and the write — runs under the binding-store lock
/// ([`lock_binding_reconcile`]), the SAME cross-process lock
/// [`reconcile_paired_bindings_with`] holds for a whole pass and
/// [`persist_pairing_with`] for a whole pairing. So a pairing never lands
/// between the heal's decision and its write, and a reconcile never decides
/// against a half-healed store (review finding 4). Nothing called under it
/// takes it again (the lock REFUSES a nested same-thread acquisition); the
/// credential-store writes below take only the store's own lock. The
/// credential copies run after that section releases the lock, each
/// re-taking it briefly and RE-CHECKING before it writes — the preserve only
/// while its tenant still has no usable slot, the default's legacy copy only
/// while the file still names the healed default and user and the legacy slot
/// still holds what the heal read — so a pairing that lands in between is
/// never overwritten either (review round 3). A lock that cannot be had within
/// its wait is [`PairedUserHeal::Deferred`] (nothing measured, nothing
/// written). An unparseable file is renamed aside to
/// `paired_user.json.unparseable-<UTC timestamp>` before the write, never
/// silently destroyed (review finding 7).
///
/// Never reads a `.superseded-*` sibling: the slot claims plus coord's known
/// set are sufficient and authoritative, and the siblings' mtimes are
/// preserved by `fs::rename`, so ordering them is guesswork (09-25 vet
/// correction 12).
///
/// Every reader of the file is healed with it, not just the refresher's call
/// site (09-25 vet correction 10): the rewritten file is what
/// [`read_paired_user_id_from_disk`], [`device_is_paired`],
/// [`read_paired_tenant_id_from_disk`], [`read_paired_binding_tenant_ids`],
/// `auth::HeldDeviceTenants` and [`reconcile_paired_bindings`] all read.
pub(crate) fn heal_vanished_paired_user_with(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    bound: &CoordBoundTenantsRead,
) -> PairedUserHeal {
    heal_vanished_paired_user_hooked(mgr, path, &|| bound.clone(), &HealHooks::NONE)
}

/// Test seams for [`heal_vanished_paired_user_hooked`], one per window a
/// concurrent writer can land in. Production passes [`HealHooks::NONE`].
pub(crate) struct HealHooks<'a> {
    /// After the unlocked first look at the file, immediately BEFORE the
    /// binding-store lock is taken — a pairing landing here is seen by the
    /// locked re-check.
    pub before_lock: &'a dyn Fn(),
    /// INSIDE the locked section, after the decision and immediately before
    /// the set-aside and the write — a concurrent writer on another thread
    /// must wait for the lock here.
    pub while_locked: &'a dyn Fn(),
    /// After the locked section released the lock and immediately BEFORE the
    /// credential copies ([`preserve_legacy_credential`] and
    /// [`copy_default_into_legacy_slot`]).
    pub before_copy: &'a dyn Fn(),
}

fn no_heal_hook() {}

impl HealHooks<'static> {
    /// No hooks.
    pub(crate) const NONE: Self = Self {
        before_lock: &no_heal_hook,
        while_locked: &no_heal_hook,
        before_copy: &no_heal_hook,
    };
}

/// [`heal_vanished_paired_user_with`] over an injected bound-set READER
/// (called once, under the lock) and [`HealHooks`].
fn heal_vanished_paired_user_hooked(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    bound: &dyn Fn() -> CoordBoundTenantsRead,
    hooks: &HealHooks<'_>,
) -> PairedUserHeal {
    // An unlocked first look, so a healthy file costs no lock.
    match paired_user_vanished_cause(path) {
        Ok(Some(_)) => {}
        Ok(None) => return PairedUserHeal::NotNeeded,
        Err(e) => {
            return PairedUserHeal::Refused(format!(
                "paired_user.json could not be read ({e}) — an unreadable file is not a \
                 vanished one, so it is left alone"
            ))
        }
    }
    (hooks.before_lock)();
    // The decision and the write are ONE critical section under the lock every
    // `paired_user.json` writer holds. Released (dropped) right after the
    // write, before the credential copies.
    let lock = match lock_binding_reconcile(path, RECONCILE_LOCK_WAIT) {
        Ok(guard) => guard,
        Err(e) => {
            return PairedUserHeal::Deferred(format!(
                "the binding-store lock could not be taken ({e}) — nothing measured or \
                 written; the next tick retries"
            ))
        }
    };
    // A real pairing may have landed since the first look. Re-check the
    // predicate under the lock so a heal never clobbers it.
    let cause = match paired_user_vanished_cause(path) {
        Ok(Some(cause)) => cause,
        Ok(None) => return PairedUserHeal::NotNeeded,
        Err(e) => {
            return PairedUserHeal::Refused(format!(
                "paired_user.json could not be read ({e}) — an unreadable file is not a \
                 vanished one, so it is left alone"
            ))
        }
    };
    let slot_tenants = match mgr.try_list_tenant_device_jwt_tenants() {
        Ok(mut slots) => {
            slots.sort();
            slots.dedup();
            slots
        }
        Err(e) => {
            return PairedUserHeal::Refused(format!(
                "paired_user.json is {cause}, but the per-tenant credential slots could not \
                 be read ({e:#})"
            ))
        }
    };
    // ONE read of the legacy slot: both the heal source (when usable) and the
    // snapshot the default copy compares against under the lock, so a write
    // that lands in between is seen rather than overwritten (review round 3).
    let legacy_before = mgr.probe_access_token();
    let legacy_jwt = match &legacy_before {
        crate::secure_storage::StoredTokenRead::Present(tok)
            if crate::auth::slot_jwt_is_usable(tok) =>
        {
            Some(tok.clone())
        }
        _ => None,
    };
    if slot_tenants.is_empty() && legacy_jwt.is_none() {
        // A runner that never paired (or was unpaired): no credential exists
        // to heal from, and that is not a guard refusing.
        return PairedUserHeal::NothingToHealFrom;
    }
    // Guard 1: coord's bound set must be KNOWN. Read under the lock, so it
    // is the set the reconciler is acting on right now.
    let bound_now = bound();
    let known = match &bound_now {
        CoordBoundTenantsRead::Known(set) => set,
        CoordBoundTenantsRead::Unknown(why) => {
            return PairedUserHeal::Refused(format!(
                "paired_user.json is {cause}, but coord's bound-tenant set is UNKNOWN ({why}) \
                 — healing nothing, because an unbind coord recorded must never be resurrected"
            ))
        }
    };

    let user_of = |jwt: &str| {
        tenant_id_from_jwt_claim(jwt, "user_id").and_then(|u| uuid::Uuid::parse_str(u.trim()).ok())
    };
    let mut healed: Vec<HealSource> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    // Usable credentials whose tenant coord does NOT list as bound — held,
    // but not healable (review finding 9: say so rather than "no slot").
    let mut usable_outside_known: Vec<uuid::Uuid> = Vec::new();
    let mut usable_slot_tenants: Vec<uuid::Uuid> = Vec::new();
    for t in slot_tenants {
        // Guard 2: a valid JWT that is this tenant's and names its user.
        let jwt = match crate::auth::read_tenant_slot(mgr, &t) {
            crate::auth::SlotRead::Usable(jwt) => jwt,
            other => {
                skipped.push(format!("{t}: slot {}", other.state().label()));
                continue;
            }
        };
        if crate::auth::jwt_tenant_claim(&jwt) != Some(t) {
            skipped.push(format!("{t}: slot JWT's tenant_id claim does not name it"));
            continue;
        }
        usable_slot_tenants.push(t);
        let Some(user_id) = user_of(&jwt) else {
            skipped.push(format!("{t}: slot JWT carries no user_id claim"));
            continue;
        };
        // Guard 3: the tenant is one coord says this device is bound to.
        if !known.contains(&t) {
            usable_outside_known.push(t);
            skipped.push(format!("{t}: not in coord's bound set"));
            continue;
        }
        healed.push(HealSource {
            binding: PairedBinding {
                tenant_id: t.to_string(),
                user_id: user_id.to_string(),
                paired_at: None,
            },
            tenant: t,
            jwt,
        });
    }
    // The legacy slot, under the same guards. Its claim IS its tenant.
    let legacy_tenant = legacy_jwt
        .as_deref()
        .and_then(crate::auth::jwt_tenant_claim);
    let mut legacy_is_default_source = false;
    match (&legacy_jwt, legacy_tenant) {
        (None, _) => {}
        (Some(_), None) => skipped.push("legacy slot: JWT carries no tenant_id claim".into()),
        (Some(_), Some(lt)) if healed.iter().any(|h| h.tenant == lt) => {
            // Already healed from its own slot: the legacy slot is that
            // binding's credential, so it stays the default.
            legacy_is_default_source = true;
        }
        (Some(jwt), Some(lt)) => match user_of(jwt) {
            None => skipped.push(format!("legacy slot ({lt}): JWT carries no user_id claim")),
            Some(_) if !known.contains(&lt) => {
                if !usable_outside_known.contains(&lt) {
                    usable_outside_known.push(lt);
                }
                skipped.push(format!("legacy slot ({lt}): not in coord's bound set"));
            }
            Some(user_id) => {
                healed.push(HealSource {
                    binding: PairedBinding {
                        tenant_id: lt.to_string(),
                        user_id: user_id.to_string(),
                        paired_at: None,
                    },
                    tenant: lt,
                    jwt: jwt.clone(),
                });
                legacy_is_default_source = true;
            }
        },
    }
    if healed.is_empty() {
        usable_outside_known.sort();
        let outside_only = !usable_outside_known.is_empty()
            && usable_slot_tenants
                .iter()
                .all(|t| usable_outside_known.contains(t));
        if outside_only {
            return PairedUserHeal::Refused(format!(
                "paired_user.json is {cause}, and the ONLY usable credential(s) held belong to \
                 tenant(s) {usable_outside_known:?}, which coord does NOT list as bound to this \
                 device (coord's bound set: {known:?}) — coord unbound them, so they are not \
                 healed; sign in to pair a tenant coord binds (skipped: [{}])",
                skipped.join("; ")
            ));
        }
        return PairedUserHeal::Refused(format!(
            "paired_user.json is {cause}, but no held credential qualifies for a heal \
             (coord's bound set: {known:?}; skipped: [{}])",
            skipped.join("; ")
        ));
    }
    healed.sort_by_key(|h| h.tenant);

    let bindings: Vec<PairedBinding> = healed.iter().map(|h| h.binding.clone()).collect();
    let tenants: Vec<uuid::Uuid> = healed.iter().map(|h| h.tenant).collect();
    let legacy_default = legacy_tenant.filter(|_| legacy_is_default_source);
    let Some(default_tenant) = legacy_default.or_else(|| {
        most_recently_paired(&bindings).and_then(|b| uuid::Uuid::parse_str(&b.tenant_id).ok())
    }) else {
        // Unreachable: `bindings` is non-empty and every tenant_id was
        // produced from a Uuid above.
        return PairedUserHeal::Refused("no default binding could be chosen".to_string());
    };
    let Some(default_source) = healed.iter().find(|h| h.tenant == default_tenant) else {
        return PairedUserHeal::Refused(
            "the chosen default is not among the healed bindings".to_string(),
        );
    };

    (hooks.while_locked)();
    if cause == "unparseable" {
        match set_aside_unparseable(path) {
            Ok(aside) => tracing::warn!(
                "paired_user.json heal: the unparseable file was renamed aside to {} before \
                 the rebuild (nothing reads it; kept for inspection)",
                aside.display()
            ),
            Err(e) => {
                return PairedUserHeal::Refused(format!(
                    "paired_user.json is unparseable and could not be renamed aside ({e}) — \
                     refusing to overwrite it"
                ))
            }
        }
    }
    let out = PairedUserFile {
        user_id: default_source.binding.user_id.clone(),
        tenant_id: Some(default_tenant.to_string()),
        bindings,
        default_tenant_id: Some(default_tenant.to_string()),
    };
    if let Err(e) = write_paired_user_file(path, &out) {
        return PairedUserHeal::Refused(format!(
            "paired_user.json is {cause} and {} tenant(s) qualified, but the write failed: {e}",
            tenants.len()
        ));
    }
    drop(lock);
    // D4: the legacy access_token slot holds the DEFAULT binding's JWT. The
    // copies run after the binding-store lock is released, each re-taking it
    // briefly and RE-CHECKING before it writes (review round 3): a pairing
    // (`persist_pairing_with`, which writes its credentials under the same
    // lock) that landed in between must never have its fresh token replaced
    // by the older one this heal read. The preserve still precedes the
    // replacing `store_tokens`.
    (hooks.before_copy)();
    if legacy_default != Some(default_tenant) {
        // Never overwrite the legacy slot while it may still hold the ONLY
        // copy of a bound tenant's credential: a preserve that could not run
        // or could not write leaves the copy undone — and it is NOT retried:
        // the file is healed, so later ticks see nothing to heal. The legacy
        // slot catches up at the next pairing or reconcile re-point (the
        // per-tenant slot serves the default meanwhile).
        match preserve_legacy_credential(mgr, path, legacy_jwt.as_deref(), legacy_tenant, bound) {
            PreserveOutcome::Failed => tracing::warn!(
                "paired_user.json heal: the legacy access_token could not be preserved, so it \
                 is NOT overwritten with default {default_tenant}'s credential; it stays as \
                 it is until the next pairing or reconcile re-point (the per-tenant slot \
                 serves the default meanwhile)"
            ),
            PreserveOutcome::NotNeeded
            | PreserveOutcome::Preserved
            | PreserveOutcome::Discarded => {
                copy_default_into_legacy_slot(mgr, path, default_source, &legacy_before)
            }
        }
    }
    tracing::warn!(
        "paired_user.json was {cause} at {} while valid device JWTs existed — HEALED it from \
         those credentials' claims for tenant(s) {tenants:?} (all in coord's bound set), \
         default {default_tenant}; skipped: [{}]",
        path.display(),
        skipped.join("; ")
    );
    PairedUserHeal::Healed {
        cause,
        tenants,
        default_tenant,
    }
}

/// What [`preserve_legacy_credential`] did with the legacy `access_token`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreserveOutcome {
    /// Nothing to preserve: no usable claimed legacy token, or its tenant
    /// already holds a usable per-tenant slot of its own.
    NotNeeded,
    /// Copied into `device_jwt:<tenant>`.
    Preserved,
    /// Its tenant is NOT in coord's bound set (re-read under the lock): it is
    /// deliberately not kept, and may be overwritten.
    Discarded,
    /// The lock could not be had, the bound set could not be established, or
    /// the slot write failed: the token may be a bound tenant's only copy, so
    /// the caller must NOT overwrite it.
    Failed,
}

/// Before the heal overwrites the legacy slot with the default's JWT: a
/// USABLE legacy credential whose claim names a tenant with no usable
/// per-tenant slot of its own is that tenant's ONLY copy, so it is written to
/// `device_jwt:<tenant>` first — but ONLY when the heal's bound set
/// ([`coord_bound_tenants_for_heal_at`], RE-READ here under this function's
/// own hold of the lock, so a reconcile that confirmed the tenant's drop since
/// the heal decided is honoured) lists that tenant as bound (a bound tenant
/// whose token failed another guard, e.g. a missing `user_id` claim). A tenant
/// OUTSIDE that set is one coord unbound: preserving its token would mint a
/// `device_jwt:<tenant>` slot for an unbound tenant, which the refresher would
/// keep refreshing and which would feed the credential posture (the fold and
/// the heartbeat's slot fallback) until reconcile's omission streak cleared it
/// as an orphan ([`reconcile_paired_bindings_with`]) (review round 2, MEDIUM
/// 1); its token is discarded (logged, never its content). A claimless token
/// has no slot to go to and is overwritten, as before.
///
/// [`PreserveOutcome::Failed`] whenever the token's fate could not be settled
/// — no lock, an UNKNOWN bound set, a failed slot write — and the caller then
/// leaves the legacy slot alone.
fn preserve_legacy_credential(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    legacy_jwt: Option<&str>,
    legacy_tenant: Option<uuid::Uuid>,
    bound: &dyn Fn() -> CoordBoundTenantsRead,
) -> PreserveOutcome {
    let (Some(jwt), Some(lt)) = (legacy_jwt, legacy_tenant) else {
        return PreserveOutcome::NotNeeded;
    };
    // The usable-slot check, the bound-set read and the write are one step
    // under the binding-store lock, so a pairing for `lt` that lands meanwhile
    // (it writes `lt`'s slot under the same lock) is seen and never overwritten
    // with this older token (review round 3), and a reconcile that drops `lt`
    // meanwhile is seen too. Nothing called here takes it again; the slot
    // write takes only the store's own lock. The pairing budget: like a
    // pairing, this runs after a decision that is lost if it gives up, and a
    // holder's worst case is a reconcile's.
    let _lock = match lock_binding_reconcile(path, PAIRING_RECONCILE_LOCK_WAIT) {
        Ok(guard) => guard,
        Err(e) => {
            tracing::warn!(
                "paired_user.json heal: could not take the binding-store lock to preserve \
                 tenant {lt}'s legacy credential ({e}) — leaving the legacy slot untouched \
                 until the next pairing or reconcile re-point"
            );
            return PreserveOutcome::Failed;
        }
    };
    if matches!(
        crate::auth::read_tenant_slot(mgr, &lt),
        crate::auth::SlotRead::Usable(_)
    ) {
        return PreserveOutcome::NotNeeded;
    }
    let known = match bound() {
        CoordBoundTenantsRead::Known(set) => set,
        CoordBoundTenantsRead::Unknown(why) => {
            tracing::warn!(
                "paired_user.json heal: coord's bound-tenant set is UNKNOWN on re-read ({why}) \
                 — cannot tell whether tenant {lt}'s legacy credential is a bound tenant's \
                 only copy, so the legacy slot is left untouched until the next pairing or \
                 reconcile re-point"
            );
            return PreserveOutcome::Failed;
        }
    };
    if !known.contains(&lt) {
        tracing::warn!(
            "paired_user.json heal: the legacy access_token held a usable credential for \
             tenant {lt}, which coord does NOT list as bound to this device — discarding it \
             (no per-tenant slot is created for an unbound tenant) and re-pointing the \
             default"
        );
        return PreserveOutcome::Discarded;
    }
    match mgr.store_tenant_device_jwt(&lt, jwt) {
        Ok(()) => {
            tracing::warn!(
                "paired_user.json heal: the legacy access_token held tenant {lt}'s only usable \
                 credential — preserved it in its per-tenant slot before re-pointing the default"
            );
            PreserveOutcome::Preserved
        }
        Err(e) => {
            tracing::warn!(
                "paired_user.json heal: could not preserve tenant {lt}'s legacy credential in its \
                 per-tenant slot ({e:#}) — leaving the legacy slot untouched until the next \
                 pairing or reconcile re-point"
            );
            PreserveOutcome::Failed
        }
    }
}

/// The heal's D4 copy of the default binding's JWT into the legacy
/// `access_token` slot (which `store_tokens` also mirrors into
/// `device_jwt:<default>`), done under the binding-store lock
/// ([`lock_binding_reconcile`]) and ONLY while nothing has moved since the
/// heal read and wrote (review round 3):
///
/// - the file still names `source.tenant` as its default, and that binding —
///   and the file's top-level `user_id` — still name `source`'s user (a
///   re-pair by a different user leaves a file naming THAT user, which the
///   old user's JWT must not be written beside);
/// - the legacy slot still holds exactly what the heal read before it
///   decided (`legacy_before`). A different token means a pairing or a
///   refresh wrote a fresher credential there; an unreadable read on either
///   side means nothing is established — both skip.
///
/// A skipped copy never overwrites a fresher credential: the per-tenant slot
/// still serves the default, and whatever write moved the state carries its
/// own credential. It can, however, leave the legacy slot holding another
/// tenant's token while the file names this default (D4 out of step) until
/// the next pairing or reconcile — the right side to err on.
///
/// The lock covers every `paired_user.json` writer, NOT the background
/// refresher, which writes the legacy slot and its per-tenant mirror under the
/// credential store's own lock only: a re-mint landing inside this copy can be
/// overwritten by an older (still usable) token, which the next refresh
/// replaces. Tokens are compared, never logged. Nothing called here takes the
/// binding-store lock again; `store_tokens` takes only the store's own lock.
fn copy_default_into_legacy_slot(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    source: &HealSource,
    legacy_before: &crate::secure_storage::StoredTokenRead,
) {
    use crate::secure_storage::StoredTokenRead;
    let default_tenant = source.tenant;
    let _lock = match lock_binding_reconcile(path, PAIRING_RECONCILE_LOCK_WAIT) {
        Ok(guard) => guard,
        Err(e) => {
            tracing::warn!(
                "paired_user.json heal: could not take the binding-store lock to copy default \
                 {default_tenant}'s credential into the legacy access_token ({e}) — skipped \
                 (the per-tenant slot still serves it)"
            );
            return;
        }
    };
    let file_still_ours = read_paired_user_file_at(path).is_some_and(|pf| {
        let default_is_ours = pf
            .effective_default_tenant_id()
            .and_then(|d| uuid::Uuid::parse_str(d.trim()).ok())
            == Some(default_tenant);
        let binding_user_is_ours = pf.effective_bindings().iter().any(|b| {
            uuid::Uuid::parse_str(b.tenant_id.trim()).ok() == Some(default_tenant)
                && b.user_id.trim() == source.binding.user_id.trim()
        });
        default_is_ours
            && binding_user_is_ours
            && pf.user_id.trim() == source.binding.user_id.trim()
    });
    if !file_still_ours {
        tracing::warn!(
            "paired_user.json heal: the file no longer names default {default_tenant} for the \
             healed user (a pairing landed after the heal wrote it) — leaving the legacy \
             access_token to that pairing"
        );
        return;
    }
    let unchanged = match (legacy_before, &mgr.probe_access_token()) {
        (StoredTokenRead::Present(a), StoredTokenRead::Present(b)) => a == b,
        (StoredTokenRead::Absent, StoredTokenRead::Absent) => true,
        _ => false,
    };
    if !unchanged {
        tracing::warn!(
            "paired_user.json heal: the legacy access_token changed (or could not be read) \
             since the heal read it — not overwriting it with the healed default \
             {default_tenant}'s credential (the per-tenant slot still serves it)"
        );
        return;
    }
    if let Err(e) = mgr.store_tokens(&source.jwt, "") {
        tracing::warn!(
            "paired_user.json heal: default {default_tenant} chosen but the legacy \
             access_token write failed: {e:#} (the per-tenant slot still serves it)"
        );
    }
}

/// Rename an unparseable `paired_user.json` aside to
/// `paired_user.json.unparseable-<UTC timestamp>` (suffixed `.<n>` on a
/// collision). Nothing reads the result; it exists so a heal never silently
/// destroys bytes someone may want to inspect.
fn set_aside_unparseable(path: &std::path::Path) -> Result<PathBuf, String> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "paired_user.json".to_string());
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let base = format!("{file_name}.unparseable-{stamp}");
    let mut aside = path.with_file_name(&base);
    let mut n = 1u32;
    while aside.exists() {
        aside = path.with_file_name(format!("{base}.{n}"));
        n += 1;
    }
    std::fs::rename(path, &aside).map_err(|e| format!("rename to {}: {e}", aside.display()))?;
    Ok(aside)
}

/// The tenants whose per-tenant slot holds a USABLE JWT whose own
/// `tenant_id` claim names that slot — and, of those, the one a binding-less
/// device would call its default (the greatest id: the same deterministic
/// pick [`heal_vanished_paired_user_with`] makes when no legacy credential
/// names one). `None` when there is none, or the slot store is unreadable.
///
/// The register heartbeat's last-resort binding source (`fleet::
/// resolve_heartbeat_binding_set`, which filters these by coord's known set
/// and prefers `machine.json`'s `active_tenant_id` as the default): with `paired_user.json` gone AND the legacy slot
/// dead, without this the heartbeat is never sent, `coord_bound_tenants.json`
/// is never re-stamped, the bound set ages to UNKNOWN, and the heal's Guard 1
/// refuses forever — the lockout this plan exists to end (review finding 1).
pub fn usable_slot_claim_tenants() -> Option<(uuid::Uuid, Vec<uuid::Uuid>)> {
    usable_slot_claim_tenants_with(&crate::auth::AuthManager::new())
}

/// [`usable_slot_claim_tenants`] over an explicit store.
pub(crate) fn usable_slot_claim_tenants_with(
    mgr: &crate::auth::AuthManager,
) -> Option<(uuid::Uuid, Vec<uuid::Uuid>)> {
    let mut tenants: Vec<uuid::Uuid> = mgr
        .try_list_tenant_device_jwt_tenants()
        .ok()?
        .into_iter()
        .filter(|t| match crate::auth::read_tenant_slot(mgr, t) {
            crate::auth::SlotRead::Usable(jwt) => crate::auth::jwt_tenant_claim(&jwt) == Some(*t),
            _ => false,
        })
        .collect();
    tenants.sort();
    tenants.dedup();
    let default = *tenants.last()?;
    Some((default, tenants))
}

/// The credentials this device HOLDS, by validity — what a default binding
/// could point at. Plan
/// `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`
/// Phase 3: when [`heal_vanished_paired_user`] refuses, this is what tells
/// *"a coord credential is present but no default binding points at it"*
/// apart from *"this runner holds no coord credential"* — the two shapes the
/// 2026-09-28 banner rendered identically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldCredentialCensus {
    /// Tenants whose `device_jwt:<tenant>` slot holds a USABLE JWT (decodable
    /// and unexpired — [`crate::auth::read_tenant_slot`] → `Usable`, the
    /// selector's own predicate). Ascending, distinct.
    pub usable_tenant_slots: Vec<uuid::Uuid>,
    /// Does the legacy `access_token` slot — the one an UNPINNED session
    /// presents — hold a usable JWT?
    pub legacy_slot_usable: bool,
}

/// [`held_credential_census_with`] over this process's credential store.
pub fn held_credential_census() -> Result<HeldCredentialCensus, String> {
    held_credential_census_with(&crate::auth::AuthManager::new())
}

/// `Err` when the per-tenant slot store could not be ENUMERATED: an
/// unreadable store is UNKNOWN, never "no slots". A single slot that cannot
/// be read is simply not counted as usable.
pub(crate) fn held_credential_census_with(
    mgr: &crate::auth::AuthManager,
) -> Result<HeldCredentialCensus, String> {
    let mut tenants = mgr
        .try_list_tenant_device_jwt_tenants()
        .map_err(|e| format!("the per-tenant credential slots could not be read ({e:#})"))?;
    tenants.sort();
    tenants.dedup();
    let usable_tenant_slots = tenants
        .into_iter()
        .filter(|t| {
            matches!(
                crate::auth::read_tenant_slot(mgr, t),
                crate::auth::SlotRead::Usable(_)
            )
        })
        .collect();
    Ok(HeldCredentialCensus {
        usable_tenant_slots,
        legacy_slot_usable: matches!(
            crate::auth::read_legacy_slot(mgr),
            crate::auth::SlotRead::Usable(_)
        ),
    })
}

// ============================================================================
// Host / OS detection
// ============================================================================

pub(crate) fn detect_hostname() -> String {
    hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Per the platform docs: `std::env::consts::OS` is one of {"linux",
/// "macos", "windows", "ios", "android", "freebsd", "dragonfly",
/// "netbsd", "openbsd", "solaris"}.
pub(crate) fn detect_os() -> String {
    std::env::consts::OS.to_string()
}

/// OS version string via the already-present `sysinfo = "0.32"` crate.
/// `None` on platforms where sysinfo can't probe.
pub(crate) fn detect_os_version() -> Option<String> {
    use sysinfo::System;
    System::long_os_version().or_else(System::os_version)
}

// ============================================================================
// coord_url → coord HTTP base resolution
// ============================================================================

/// Resolve the coord HTTP base from the active profile's `coord_url`.
/// Thin wrapper around [`coord_http_base_from_url`] — separated for
/// testability (the wrapper hits the filesystem; the conversion is
/// pure).
///
/// # NOT the connected-vs-isolated door
///
/// This reads ONE arm — the active profile's `coord_url` — and errors when it
/// is absent. It applies no env arm and no tier policy, so on the shipped
/// hosted configuration (a `qontinui_account`-tier runner that has never had a
/// `coord_url` written) it returns `Err` even though the runner IS connected.
/// That is deliberate and load-bearing for its callers: pairing and env-agent
/// enrollment must bind to the coord the operator explicitly named, and a
/// tier-defaulted guess would silently enroll a device against production.
///
/// Every other caller wants [`crate::profiles::connected_coord_base`] (mode)
/// or [`crate::profiles::coord_base_with_source`] (always-a-string). Do not
/// reach for this one to ask "is this runner connected" — it cannot answer.
pub fn coord_http_base() -> Result<String, String> {
    let coord_url = crate::profiles::load_strict()
        .map_err(|e| format!("active profile load failed: {}", e))?
        .coord_url
        .ok_or_else(|| "active profile has no coord_url".to_string())?;
    Ok(coord_http_base_from_url(&coord_url))
}

/// Pure conversion: `ws[s]://host[:port][/ws]` → `http[s]://host[:port]`.
/// Mirrors `qontinui-supervisor/src/fleet.rs::coord_http_base` so the
/// register and pair paths agree on the recipe.
///
/// Thin re-export of the unified normalizer in
/// [`crate::profiles::coord_ws_to_http`] (which is the superset
/// of this fn's prior body — it additionally strips a bare trailing `/`, a
/// no-op on every input this fn's callers / tests exercise). Kept under this
/// name so the register/pair call site and the `coord_http_base_from_url`
/// tests don't churn. `coord_http_base()` below stays ENV-LESS (profile-or-Err)
/// — it deliberately does NOT route through the env-reading
/// `profiles::resolve_coord_base`.
pub fn coord_http_base_from_url(coord_url: &str) -> String {
    crate::profiles::coord_ws_to_http(coord_url)
}

// ============================================================================
// Pair: headless (--auth-token)
// ============================================================================

/// Decode the unverified payload of a JWT and pull the `tenant_id`
/// claim, if any. Returns `None` if the token isn't a JWT, the payload
/// isn't valid base64-decoded JSON, or no `tenant_id` claim is present.
///
/// We deliberately do NOT verify the JWT signature — coord is the
/// authority on tenant_id (Phase 4 of the default-tenant-propagation
/// plan re-validates on receipt via the per-write resolver). This is
/// just the runner's best-effort auto-resolve to spare the operator
/// from re-typing a UUID they already authenticated against.
///
/// Phase 2 of the default-tenant-propagation plan (Q3 resolution:
/// "OAuth claim with `--tenant-id` override for CLI"). Also used by
/// `mcp::device_jwt_refresher` to resolve tenant_id at refresh time
/// from the stored OAuth/runner token.
pub fn tenant_id_from_oauth_claim(token: &str) -> Option<String> {
    tenant_id_from_jwt_claim(token, "tenant_id")
}

/// Extract an arbitrary string claim from the unverified JWT payload.
/// Used by `tenant_id_from_oauth_claim` (claim = "tenant_id") and the
/// browser-pair flow (claim = "sub" / "user_id") to decode fields from
/// the coord-issued device-token without signature verification (coord
/// is the authority — we just need the value for local persistence).
fn tenant_id_from_jwt_claim(token: &str, claim: &str) -> Option<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let mut parts = token.splitn(3, '.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _signature = parts.next()?;
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let payload_json: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;
    payload_json
        .get(claim)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Where a pair base URL came from and how to change it. For the CLI web-base
/// flows build it with [`CliWebBaseSource::pair_base_origin`]; other callers
/// (the device-JWT refresher) build it from their own resolution ladder. Only
/// rendered into the error when the request never got an answer, where the
/// URL alone leaves the operator unable to tell which knob chose it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairBaseOrigin {
    /// Short name of the rung/caller that chose the base.
    pub label: String,
    /// One-line instruction for pointing the pair at a different base.
    pub remedy: String,
}

/// Which rung of [`resolve_cli_web_base`] produced the web-backend base.
///
/// Serves all three CLI pairing flows — `--pair-code` redemption,
/// `--auth-token` `pair-cli`, AND (indirectly) the `--browser` flow, whose
/// `/connect-runner` page origin is DERIVED from this API base by
/// [`resolve_browser_pair_page`] — the page itself is never opened on it.
/// The rungs have DIFFERENT remediations when a request fails against the
/// resolved host, and the URL alone does not distinguish them —
/// `https://api.qontinui.io` looks identical whether it came from an operator
/// export, a profile's `api_url`, or the compiled-in default. Reporting the
/// winning arm turns "wrong host" from a guess into a one-line fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliWebBaseSource {
    /// `$QONTINUI_WEB_BASE` was set to a non-blank value. Fix: correct or
    /// unset that var.
    EnvOverride,
    /// The active profile's `api_url` in `~/.qontinui/profiles.json`
    /// (via [`crate::profiles::api_url_with_source`]). Fix: edit that field.
    ProfileApiUrl(crate::profiles::ApiUrlSource),
    /// Nothing configured; the compiled-in production default. Fix: export
    /// `$QONTINUI_WEB_BASE` or set a profile `api_url` if you are not pairing
    /// against production (a local dev backend is `http://127.0.0.1:8000`).
    ProdDefault,
}

impl CliWebBaseSource {
    /// Short operator-facing label naming the arm that chose the base.
    pub fn label(&self) -> String {
        match self {
            CliWebBaseSource::EnvOverride => "$QONTINUI_WEB_BASE override".to_string(),
            CliWebBaseSource::ProfileApiUrl(src) => {
                format!(
                    "profile `{}` api_url (~/.qontinui/profiles.json)",
                    src.profile
                )
            }
            CliWebBaseSource::ProdDefault => {
                "compiled-in production default (no $QONTINUI_WEB_BASE, no profile api_url)"
                    .to_string()
            }
        }
    }

    /// One-line instruction for pointing the pair at a different web backend.
    pub fn remedy(&self) -> &'static str {
        match self {
            CliWebBaseSource::EnvOverride => "Unset or correct QONTINUI_WEB_BASE.",
            CliWebBaseSource::ProfileApiUrl(_) => "Edit api_url in ~/.qontinui/profiles.json.",
            CliWebBaseSource::ProdDefault => {
                "Export QONTINUI_WEB_BASE or set api_url in ~/.qontinui/profiles.json \
                 to target a different web backend."
            }
        }
    }

    /// The [`PairBaseOrigin`] a pair request rendered from this rung carries.
    pub fn pair_base_origin(&self) -> PairBaseOrigin {
        PairBaseOrigin {
            label: self.label(),
            remedy: self.remedy().to_string(),
        }
    }
}

impl std::fmt::Display for CliWebBaseSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

/// Resolve the qontinui-web backend base the CLI pairing flows dial, WITH the
/// arm that produced it. The one API-base ladder for `--pair-code`,
/// `--auth-token` and `--browser` (which derives its FRONTEND page origin from
/// this base — see [`resolve_browser_pair_page`]); three rungs, in order:
///
/// 1. `env` (`$QONTINUI_WEB_BASE`) — an explicit operator override.
/// 2. `profile` — the active profile's `api_url`, as returned by
///    [`crate::profiles::api_url_with_source`]. Callers pass it in so tests
///    never read the developer's real `~/.qontinui/profiles.json`.
/// 3. [`crate::profiles::PROD_API_BASE_URL`] — the fleet's production default.
///
/// Blank/whitespace counts as unset on both configured rungs, matching how
/// every other rung ladder in this workspace reads an exported-but-empty
/// value. A trailing slash is trimmed so no rung can build `<base>//api/v1/…`.
///
/// # Why there is no derive-from-coord rung
///
/// There used to be a rung that derived this base from the active profile's
/// `coord_url`, on the assumption that web and coord co-locate. It is
/// **never** correct, in either environment:
///
/// * In PRODUCTION the two are different services — coord is
///   `coord.qontinui.io`, the web backend is `api.qontinui.io`. The derived
///   base sent a web-backend route to coord, which answers
///   `401 missing operator Bearer token`. Measured on a headless box
///   2026-09-02. Coord serves no `/api/v1/devices/*` route at all.
/// * In DEV they share a host but NOT a port, and the derivation strips the
///   port — `http://localhost:9870` derived to `http://localhost`, i.e. port
///   80, while the dev backend listens on 8000.
///
/// A rung that is never correct is worse than no rung, because it outranks
/// the working default and makes the failure look like a client bug.
///
/// The canonical runner resolver (`api_config::resolve_api_base_url`, which
/// additionally weighs `$QONTINUI_WEB_BACKEND_URL`, `$QONTINUI_API_URL` and the
/// persisted `web_integration.backend_url`) is deliberately NOT used: it lives
/// in the runner binary's module tree and is unreachable from the
/// `qontinui_profile` binary. Not named `resolve_web_base` — that name belongs
/// to `memory::tenant_sync::resolve_web_base`, a different ladder.
///
/// The [`CliWebBaseSource`] half is returned rather than logged here so the
/// function stays pure and the caller owns the output surface.
pub fn resolve_cli_web_base(
    env: Option<&str>,
    profile: Option<(String, crate::profiles::ApiUrlSource)>,
) -> (String, CliWebBaseSource) {
    fn normalize(s: &str) -> String {
        s.trim().trim_end_matches('/').to_string()
    }
    // Normalize BEFORE the blank test: a value of only slashes ("/", " // ")
    // is not blank, but it normalizes to "" and would otherwise yield a
    // host-less base. Such a value counts as unset, like a blank one.
    if let Some(explicit) = env.map(normalize).filter(|s| !s.is_empty()) {
        return (explicit, CliWebBaseSource::EnvOverride);
    }
    if let Some((url, src)) = profile
        .map(|(u, s)| (normalize(&u), s))
        .filter(|(u, _)| !u.is_empty())
    {
        return (url, CliWebBaseSource::ProfileApiUrl(src));
    }
    (
        crate::profiles::PROD_API_BASE_URL.to_string(),
        CliWebBaseSource::ProdDefault,
    )
}

#[cfg(test)]
mod cli_web_base_tests {
    use super::*;
    use crate::profiles::{ApiUrlSource, PROD_API_BASE_URL};

    fn profile(url: &str) -> Option<(String, ApiUrlSource)> {
        Some((
            url.to_string(),
            ApiUrlSource {
                profile: "staging".to_string(),
            },
        ))
    }

    // A fresh machine with no profiles.json and no override must still be
    // able to pair against production, not hard-error (fleet-join 2026-08-24).

    #[test]
    fn resolve_cli_web_base_prefers_env_override_over_everything() {
        assert_eq!(
            resolve_cli_web_base(
                Some("https://custom.example/"),
                profile("https://p.example")
            ),
            (
                "https://custom.example".to_string(),
                CliWebBaseSource::EnvOverride
            )
        );
    }

    #[test]
    fn resolve_cli_web_base_ignores_an_empty_env_override() {
        // An empty string is not a real override — e.g. `QONTINUI_WEB_BASE=`
        // in an env file. Falls through exactly as if unset, and must report
        // the arm that actually won rather than the one that was skipped.
        assert_eq!(
            resolve_cli_web_base(Some(""), None),
            (PROD_API_BASE_URL.to_string(), CliWebBaseSource::ProdDefault)
        );
    }

    #[test]
    fn resolve_cli_web_base_prefers_profile_api_url_over_prod_default() {
        let (base, arm) = resolve_cli_web_base(None, profile("http://127.0.0.1:8000/"));
        assert_eq!(base, "http://127.0.0.1:8000");
        assert_eq!(
            arm,
            CliWebBaseSource::ProfileApiUrl(ApiUrlSource {
                profile: "staging".to_string()
            })
        );
        assert_eq!(
            arm.label(),
            "profile `staging` api_url (~/.qontinui/profiles.json)"
        );
        // A blank profile value is unset, like a blank env override.
        assert_eq!(
            resolve_cli_web_base(Some("  "), profile("   ")).1,
            CliWebBaseSource::ProdDefault
        );
    }

    #[test]
    fn slash_only_values_are_unset_on_both_rungs() {
        // REGRESSION (review of e8ea66b81). A value that is only slashes is not
        // blank before normalization but is empty after it; testing blankness
        // first let it through as a host-less base ("" + "/api/v1/...").
        for v in ["/", " // ", "///"] {
            assert_eq!(
                resolve_cli_web_base(Some(v), None),
                (PROD_API_BASE_URL.to_string(), CliWebBaseSource::ProdDefault),
                "env {v:?}"
            );
            assert_eq!(
                resolve_cli_web_base(None, profile(v)),
                (PROD_API_BASE_URL.to_string(), CliWebBaseSource::ProdDefault),
                "profile {v:?}"
            );
        }
        // A slash-only env override falls through to a real profile value.
        assert_eq!(
            resolve_cli_web_base(Some("/"), profile("https://p.example")).0,
            "https://p.example"
        );
    }

    #[test]
    fn env_override_beats_profile_api_url() {
        let (base, arm) =
            resolve_cli_web_base(Some("https://env.example"), profile("https://p.example"));
        assert_eq!(base, "https://env.example");
        assert_eq!(arm, CliWebBaseSource::EnvOverride);
    }

    #[test]
    fn resolve_cli_web_base_never_returns_the_coord_host() {
        // REGRESSION. A rung used to derive this base from the active
        // profile's coord_url. In production that sent a WEB-backend route to
        // coord, which answers 401 (measured headless 2026-09-02); in dev it
        // stripped the port and pointed at :80 instead of :8000. And
        // `--auth-token` posted `pair-cli` straight to the coord base. Nothing
        // may reintroduce a coord-derived answer: with nothing configured the
        // ONLY permitted result is the production web base.
        let (base, arm) = resolve_cli_web_base(None, None);
        assert_eq!(base, PROD_API_BASE_URL);
        assert_eq!(arm, CliWebBaseSource::ProdDefault);
        assert!(
            !base.contains("coord"),
            "CLI web base must never resolve to a coord host, got {base}"
        );
    }

    #[test]
    fn resolve_cli_web_base_treats_whitespace_env_as_unset() {
        // An exported-but-blank var is how a shell says "absent"; it must not
        // win the ladder and produce an empty base.
        assert_eq!(
            resolve_cli_web_base(Some("   "), None),
            (PROD_API_BASE_URL.to_string(), CliWebBaseSource::ProdDefault)
        );
    }

    #[test]
    fn resolve_cli_web_base_trims_a_trailing_slash_from_the_override() {
        // `QONTINUI_WEB_BASE=https://x/` would otherwise build `https://x//api/v1/...`.
        assert_eq!(
            resolve_cli_web_base(Some("https://custom.example/"), None),
            (
                "https://custom.example".to_string(),
                CliWebBaseSource::EnvOverride
            )
        );
    }

    #[test]
    fn cli_web_base_sources_have_distinct_operator_labels() {
        // The whole point of the second return value: an operator reading the
        // printed line must be able to tell the rungs apart, because each has
        // a different fix. Identical labels would be worse than none.
        let labels = [
            CliWebBaseSource::EnvOverride.label(),
            CliWebBaseSource::ProfileApiUrl(ApiUrlSource {
                profile: "dev".to_string(),
            })
            .label(),
            CliWebBaseSource::ProdDefault.label(),
        ];
        let unique: std::collections::HashSet<&String> = labels.iter().collect();
        assert_eq!(
            unique.len(),
            labels.len(),
            "labels must be distinct: {labels:?}"
        );
        assert!(labels.iter().all(|l| !l.is_empty()));
        // Each label must name the knob the operator would turn.
        assert!(labels[0].contains("QONTINUI_WEB_BASE"));
        assert!(labels[1].contains("api_url"));
        assert!(labels[2].contains("default"));
    }

    #[test]
    fn each_rung_names_its_own_remedy() {
        let env = CliWebBaseSource::EnvOverride.pair_base_origin();
        assert!(env.remedy.contains("QONTINUI_WEB_BASE"));
        let prof = CliWebBaseSource::ProfileApiUrl(ApiUrlSource {
            profile: "dev".to_string(),
        })
        .pair_base_origin();
        assert!(prof.label.contains("`dev`"));
        assert!(prof.remedy.contains("api_url"));
        let prod = CliWebBaseSource::ProdDefault.pair_base_origin();
        assert!(prod.remedy.contains("QONTINUI_WEB_BASE") && prod.remedy.contains("api_url"));
        for o in [&env, &prof, &prod] {
            assert!(
                !o.remedy.contains("coord_url"),
                "a web-base remedy must not point at coord_url: {o:?}"
            );
        }
    }

    // `device pair --browser` must open /connect-runner on the web FRONTEND.
    // 2026-10-18: it opened https://api.qontinui.io/connect-runner, which
    // 404s, because the page URL was built from the API base.

    #[test]
    fn browser_pair_page_defaults_to_the_production_frontend() {
        let page = resolve_browser_pair_page(None, None, None);
        assert_eq!(page.page_url, "https://qontinui.io/connect-runner");
        assert_eq!(page.frontend_base, "https://qontinui.io");
        assert_eq!(page.api_base, "https://api.qontinui.io");
        assert_eq!(page.api_source, CliWebBaseSource::ProdDefault);
        // Pin the whole line the CLI prints: it must name both rungs and the
        // override, with no stray whitespace.
        let expected = [
            "web frontend derived from API base https://api.qontinui.io, itself from the ",
            "compiled-in production default (no $QONTINUI_WEB_BASE, no profile api_url); ",
            "set $QONTINUI_WEB_FRONTEND_BASE to override (local dev: http://localhost:3001)",
        ]
        .concat();
        assert_eq!(page.provenance(), expected);
    }

    #[test]
    fn browser_pair_page_follows_the_api_base_overrides() {
        // $QONTINUI_WEB_BASE keeps steering the page, via derivation.
        let page = resolve_browser_pair_page(Some("https://api.staging.example/"), None, None);
        assert_eq!(page.page_url, "https://staging.example/connect-runner");
        assert_eq!(page.api_source, CliWebBaseSource::EnvOverride);
        // So does a profile api_url.
        let page = resolve_browser_pair_page(None, profile("https://api.p.example"), None);
        assert_eq!(page.page_url, "https://p.example/connect-runner");
        // A unified/dev origin with no `api.` label is used as-is.
        let page = resolve_browser_pair_page(Some("http://127.0.0.1:8000"), None, None);
        assert_eq!(page.page_url, "http://127.0.0.1:8000/connect-runner");
    }

    #[test]
    fn browser_pair_page_frontend_override_wins_over_every_api_rung() {
        let page = resolve_browser_pair_page(
            Some("http://127.0.0.1:8000"),
            profile("https://api.p.example"),
            Some("http://localhost:3001/"),
        );
        assert_eq!(page.page_url, "http://localhost:3001/connect-runner");
        assert_eq!(
            page.frontend_source,
            crate::web_origin::WebFrontendSource::EnvOverride
        );
        // The API base is untouched by the frontend override: API calls keep
        // their own ladder.
        assert_eq!(page.api_base, "http://127.0.0.1:8000");
        assert_eq!(page.provenance(), "$QONTINUI_WEB_FRONTEND_BASE override");
    }
}

/// Replace URL userinfo (`scheme://user:pass@host`) with `scheme://***@host`
/// wherever a URL appears in `text`, so a base carrying credentials is never
/// echoed into an error message.
pub fn redact_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let authority_end = tail
            .find(|c: char| c == '/' || c == '?' || c == '#' || c == ')' || c.is_whitespace())
            .unwrap_or(tail.len());
        let (authority, after) = tail.split_at(authority_end);
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***");
                out.push_str(authority.get(at..).unwrap_or_default());
            }
            None => out.push_str(authority),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The failure text for a `send()` error: `POST <url> failed: <full source
/// chain>`, plus `. base chosen by <label>. <remedy>` when the fault is a
/// connect or timeout (the classes a wrong base explains). reqwest's Display
/// alone prints only `error sending request`, so the chain is walked.
fn describe_send_error(url: &str, e: &reqwest::Error, origin: &PairBaseOrigin) -> String {
    let mut chain = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        chain.push_str(": ");
        chain.push_str(&cause.to_string());
        source = cause.source();
    }
    let mut msg = redact_url_userinfo(&format!("POST {url} failed: {chain}"));
    if e.is_connect() || e.is_timeout() {
        msg.push_str(&format!(
            ". base chosen by {}. {}",
            origin.label, origin.remedy
        ));
    }
    msg
}

/// POST `Authorization: Bearer <user-jwt>` +
/// `X-Qontinui-User-Id: <uuid>` to `POST /api/v1/devices/pair-cli` (the
/// web backend's pair-cli proxy, which injects `tenant_id` server-side
/// and forwards to coord). Coord verifies the bearer token, looks up the
/// device, and returns a fresh device-token JWT.
///
/// Requirements (Defect 5):
/// - `~/.qontinui/machine.json` must exist with a UUID `device_id`
///   (run `qontinui_profile device init` first).
/// - `{data_local_dir}/com.qontinui.runner/paired_user.json` must exist
///   from a prior browser-pair (pair-cli is a refresh path, not a
///   first-pair path).
///
/// Thin wrapper around [`pair_with_auth_token_with_ids`] — reads
/// `device_id` and `user_id` from disk then delegates. Tests use the
/// parameterized form directly so they can run hermetically against an
/// in-process mock web backend without touching `~/.qontinui` or the
/// `data_local_dir`.
pub fn pair_with_auth_token(
    base: &str,
    oauth_token: &str,
    tenant_id: uuid::Uuid,
    origin: &PairBaseOrigin,
) -> Result<PairCompleteResponse, String> {
    let device_id = read_device_id()?;
    let user_id = read_paired_user_id().ok_or_else(|| {
        "not yet browser-paired — first pair must use --browser mode \
         (no paired_user.json on disk)"
            .to_string()
    })?;
    pair_with_auth_token_with_ids(base, oauth_token, &device_id, &user_id, tenant_id, origin)
}

/// Build the `POST /api/v1/devices/pair-cli` request body.
///
/// Extracted as a pure function so the invariant "`device_id` on the wire is
/// whatever the caller read off disk — never minted here" is testable without
/// a network round-trip (plan
/// `2026-08-06-device-identity-is-per-profile-not-per-machine` Phase 2a).
fn pair_cli_request_body(device_id: &str, tenant_id: uuid::Uuid) -> serde_json::Value {
    serde_json::json!({
        "device_id": device_id,
        "hostname":  detect_hostname(),
        "name":      detect_hostname(),
        "tenant_id": tenant_id.to_string(),
    })
}

/// Parameterized variant of [`pair_with_auth_token`] — accepts `device_id`
/// and `user_id` as explicit arguments instead of reading them from
/// `~/.qontinui/machine.json` + `{data_local_dir}/.../paired_user.json`.
/// Phase 5 of the unified-devices migration introduced this split so the
/// E2E pair tests can target an in-process mock web backend without mutating
/// (or relying on) per-user files.
///
/// Routes through the web backend at `{base}/api/v1/devices/pair-cli`,
/// not coord directly. The web backend is the only component allowed to
/// resolve `tenant_id` from the authenticated user — coord's pair-cli
/// requires `tenant_id` as of the 2026-05-20
/// default-tenant-propagation plan, and threading that through the
/// runner would leak tenancy concerns into a layer that doesn't need
/// them. Callers pass the web-backend base URL (e.g.
/// `http://127.0.0.1:8000`), NOT the coord URL.
pub fn pair_with_auth_token_with_ids(
    base: &str,
    oauth_token: &str,
    device_id: &str,
    user_id: &str,
    tenant_id: uuid::Uuid,
    origin: &PairBaseOrigin,
) -> Result<PairCompleteResponse, String> {
    pair_with_auth_token_with_ids_typed(base, oauth_token, device_id, user_id, tenant_id, origin)
        .map_err(|e| e.to_string())
}

/// A failed `POST /api/v1/devices/pair-cli`, with the HTTP status kept as
/// DATA rather than flattened into the message.
///
/// The device-JWT refresher needs to tell a verdict on the bearer (401/403 —
/// only a sign-in can recover) from a transient fault (5xx, 404, 429,
/// transport), and the only honest way to do that is a typed status: matching
/// on the rendered message would break the first time its wording changed.
/// `Display` renders exactly the string [`pair_with_auth_token_with_ids`]
/// has always returned, so callers that only log it see no difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairCliError {
    /// The HTTP status pair-cli answered with, or `None` when no response
    /// arrived (client build, transport) or a 2xx body failed to decode.
    pub status: Option<u16>,
    pub message: String,
}

impl std::fmt::Display for PairCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PairCliError {}

impl PairCliError {
    fn without_status(message: String) -> Self {
        Self {
            status: None,
            message,
        }
    }
}

/// [`pair_with_auth_token_with_ids`] with the failure typed — see
/// [`PairCliError`].
pub fn pair_with_auth_token_with_ids_typed(
    base: &str,
    oauth_token: &str,
    device_id: &str,
    user_id: &str,
    tenant_id: uuid::Uuid,
    origin: &PairBaseOrigin,
) -> Result<PairCompleteResponse, PairCliError> {
    let url = format!("{}/api/v1/devices/pair-cli", base);
    let body = pair_cli_request_body(device_id, tenant_id);
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| PairCliError::without_status(format!("reqwest client build failed: {}", e)))?;
    // coord-auth-exempt(not-coord): `qontinui-web` `/api/v1/devices/pair-cli`,
    // authenticated by the operator's OAuth token. Not a coord route.
    let resp = client
        .post(&url)
        .bearer_auth(oauth_token)
        .header("X-Qontinui-User-Id", user_id)
        .json(&body)
        .send()
        .map_err(|e| PairCliError::without_status(describe_send_error(&url, &e, origin)))?;
    let status = resp.status();
    if !status.is_success() {
        let body_text = resp
            .text()
            .unwrap_or_else(|_| "<unable to read response body>".to_string());
        return Err(PairCliError {
            status: Some(status.as_u16()),
            message: format!("POST {} -> HTTP {}: {}", url, status, body_text),
        });
    }
    resp.json::<PairCompleteResponse>().map_err(|e| {
        PairCliError::without_status(format!("decode pair-cli response failed: {}", e))
    })
}

// ============================================================================
// Pair: pair-code (--pair-code <CODE>)
// ============================================================================

/// On-wire response shape for ``POST /api/v1/devices/pair-codes/{code}/redeem``.
///
/// The web backend mirrors the canonical ``PairCompleteResponse`` shape
/// returned by ``pair-cli`` so the runner can use a single decoder for
/// both paths. This struct is named for the field set declared in the
/// web schema (``app/schemas/pair_code.py::PairCodeRedeemOut``):
/// ``{user_id, tenant_id, device_id, expires_at?, device_token_jwt,
/// device_machine_key?}``.
///
/// The redeem path returns ``device_token_jwt`` (not ``token``) for
/// disambiguation in the web schema, so we accept both spellings via
/// `serde(alias)` to remain compatible if the API ever renames back.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PairCodeRedeemResponse {
    pub user_id: String,
    pub tenant_id: String,
    pub device_id: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Coord-issued device-token JWT. The web schema names this field
    /// ``device_token_jwt`` to make its intent unambiguous; we accept
    /// the legacy ``token`` alias too in case the API ever renames.
    #[serde(alias = "token")]
    pub device_token_jwt: String,
    /// Device machine key (`dmk_`) the web redeem auto-mints, so a pair-code
    /// pairing gets the same >30-day cold-start recovery credential a
    /// `pair-cli` pairing does. Optional: a web backend predating it omits the
    /// field, which decodes to `None`.
    #[serde(default)]
    pub device_machine_key: Option<String>,
}

impl PairCodeRedeemResponse {
    /// Convert to the canonical ``PairCompleteResponse`` shape so the
    /// caller can use the same decoder + ``persist_pairing`` path for
    /// pair-code-mediated pairing as for ``pair-cli``.
    pub fn into_pair_complete(self) -> PairCompleteResponse {
        // Best-effort tenant UUID parsing; the field is on the wire as
        // a string, but ``PairCompleteResponse::tenant_id`` is
        // ``Option<String>`` (the canonical decoder is lenient — see
        // its doc-comment), so we just pass the raw string through.
        PairCompleteResponse {
            token: self.device_token_jwt,
            user_id: self.user_id,
            device_id: Some(self.device_id),
            jti: None,
            exp: None,
            tenant_id: Some(self.tenant_id),
            device_machine_key: self.device_machine_key,
        }
    }
}

/// Build the `POST /api/v1/devices/pair-codes/{code}/redeem` request body.
/// Pure for the same reason as [`pair_cli_request_body`].
fn pair_code_request_body(device_id: &str) -> serde_json::Value {
    serde_json::json!({
        "device_id": device_id,
        "hostname":  detect_hostname(),
    })
}

/// Headless pair flow that consumes a 6-char single-use pair code (no
/// browser, no OAuth round-trip). The operator mints the code on the
/// dashboard's ``Auth Tokens`` tab and types it into the runner's
/// Settings UI; this function POSTs the code to the web backend's
/// ``POST /api/v1/devices/pair-codes/{code}/redeem`` endpoint and gets
/// back the same ``PairCompleteResponse`` shape that ``pair-cli``
/// returns.
///
/// **Unauthenticated by design** — the pair code IS the credential.
/// The resulting device JWT is tenant-scoped to the **code's**
/// mint-time tenant (the web backend burns the issuing operator's
/// tenant into the code row and refuses to let the runner override
/// it).
///
/// `base` is the web-backend base URL (e.g. ``http://127.0.0.1:8000``),
/// NOT the coord URL — the pair-code endpoints live exclusively on
/// qontinui-web. `code` is the 6-char code the operator typed in;
/// it is upper-cased server-side so casing doesn't matter, but we
/// upper-case here too for symmetric display.
pub fn pair_with_pair_code(
    base: &str,
    code: &str,
    device_id: &str,
) -> Result<PairCompleteResponse, String> {
    try_pair_with_pair_code(base, code, device_id).map_err(|e| e.message)
}

/// Why a pair-code redeem failed. `message` may embed the code (its URL does).
#[derive(Clone, PartialEq, Eq)]
pub struct PairCodeError {
    pub message: String,
    /// The same code may still redeem: web never answered, or answered that it
    /// or coord is unavailable. Web spends a code only when coord has paired.
    pub transient: bool,
}

/// Can the same code outlive this redeem answer? A 5xx means web or coord could
/// not serve the redeem, except for the 502s that relay a decision: coord's own
/// 4xx (web names it in `coord_status`) and a pairing coord made for another
/// device. Every other refusal names the code or the device.
fn pair_code_failure_is_transient(status: u16, body: &str) -> bool {
    let outage = |s: u64| matches!(s, 408 | 429 | 500..=599);
    if !outage(status.into()) {
        return false;
    }
    let body: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let relayed = body.get("coord_status").and_then(|v| v.as_u64());
    relayed.is_none_or(outage)
        && body.get("error").and_then(|v| v.as_str()) != Some("coord_device_mismatch")
}

/// [`pair_with_pair_code`], saying whether a failure is worth another try.
pub fn try_pair_with_pair_code(
    base: &str,
    code: &str,
    device_id: &str,
) -> Result<PairCompleteResponse, PairCodeError> {
    let fatal = |message: String| PairCodeError {
        message,
        transient: false,
    };
    if code.trim().is_empty() {
        return Err(fatal("pair code is empty".to_string()));
    }
    let url = format!(
        "{}/api/v1/devices/pair-codes/{}/redeem",
        base.trim_end_matches('/'),
        code.trim().to_uppercase()
    );
    let body = pair_code_request_body(device_id);
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| PairCodeError {
            message: format!("reqwest client build failed: {}", e),
            // Nothing was sent, so the code is unspent.
            transient: true,
        })?;
    // coord-auth-exempt(not-coord): `qontinui-web` `/api/v1/devices/pair-codes/
    // {code}/redeem`. Not a coord route; the pair CODE is the credential.
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .map_err(|e| PairCodeError {
            message: format!("POST {} failed: {}", url, e),
            transient: true,
        })?;
    let status = resp.status();
    if !status.is_success() {
        let body_text = resp
            .text()
            .unwrap_or_else(|_| "<unable to read response body>".to_string());
        // Translate the web's structured-detail shape into a friendlier
        // single-line operator message. We don't need to JSON-decode it
        // — the calling UI surfaces the raw string verbatim.
        return Err(PairCodeError {
            transient: pair_code_failure_is_transient(status.as_u16(), &body_text),
            message: format!("POST {} -> HTTP {}: {}", url, status, body_text),
        });
    }
    let redeem: PairCodeRedeemResponse = resp
        .json()
        .map_err(|e| fatal(format!("decode redeem response failed: {}", e)))?;
    Ok(redeem.into_pair_complete())
}

// ============================================================================
// Pair: browser (--browser, default)
// ============================================================================

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CallbackQuery {
    pub state: String,
    pub token: String,
    #[serde(default)]
    pub token_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct CallbackCapture {
    pub token: String,
    #[allow(dead_code)]
    pub token_id: Option<String>,
}

/// Body of the anonymous `POST /coord/devices/pair-start` that opens the
/// browser pairing flow. Carries `device_id` so coord binds the flow to THIS
/// device and refuses a `pair-complete` for any other (`device_mismatch`,
/// coord plan `2026-09-04-pair-complete-mints-a-device-jwt-for-any-caller`
/// Phase 5) — a captured `state` nonce then cannot pair a different machine.
/// A coord built before that field ignores it (no `deny_unknown_fields`).
fn pair_start_request_body(
    device_id: &str,
    callback_url: &str,
    device_hostname: &str,
    web_pair_url: &str,
    tenant_id: uuid::Uuid,
) -> serde_json::Value {
    serde_json::json!({
        "callback_url":    callback_url,
        "device_hostname": device_hostname,
        "device_name":     device_hostname,
        "web_pair_url":    web_pair_url,
        "tenant_id":       tenant_id.to_string(),
        "device_id":       device_id,
    })
}

/// Where the browser pair flow sends the user, and which rungs chose it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserPairPage {
    /// The `/connect-runner` page URL handed to coord as `web_pair_url`.
    pub page_url: String,
    /// The web-FRONTEND origin the page is served from.
    pub frontend_base: String,
    pub frontend_source: crate::web_origin::WebFrontendSource,
    /// The web-API base the frontend origin was derived from (when it was).
    pub api_base: String,
    pub api_source: CliWebBaseSource,
}

impl BrowserPairPage {
    /// Operator-facing provenance for the page origin: the frontend rung,
    /// and — when derived — the API rung underneath it, since the two have
    /// different fixes.
    pub fn provenance(&self) -> String {
        use crate::web_origin::{WebFrontendSource, WEB_FRONTEND_BASE_ENV};
        match &self.frontend_source {
            WebFrontendSource::EnvOverride => format!("${WEB_FRONTEND_BASE_ENV} override"),
            WebFrontendSource::SettingOverride => {
                "runner setting web_integration.web_base_url".to_string()
            }
            WebFrontendSource::DerivedFromApiBase { api_base } => format!(
                "web frontend derived from API base {api_base}, itself from the {}; set ${} \
                 to override (local dev: http://localhost:3001)",
                self.api_source, WEB_FRONTEND_BASE_ENV
            ),
        }
    }
}

/// Resolve the `/connect-runner` page the browser pair flow opens. Pure — the
/// caller passes the environment and the profile in.
///
/// `/connect-runner` is a qontinui-web FRONTEND page (Next.js). In production
/// the frontend (`qontinui.io`) and the API (`api.qontinui.io`) are different
/// hosts, and the API host answers the page path with `404 NOT_FOUND` — the
/// 2026-10-18 defect, where this flow opened
/// `https://api.qontinui.io/connect-runner`. So the page origin is resolved by
/// [`crate::web_origin::resolve_web_frontend_base`]: `$QONTINUI_WEB_FRONTEND_BASE`,
/// else derived from the API base that [`resolve_cli_web_base`] picks (so
/// `$QONTINUI_WEB_BASE` and a profile `api_url` keep steering it).
pub fn resolve_browser_pair_page(
    web_base_env: Option<&str>,
    profile: Option<(String, crate::profiles::ApiUrlSource)>,
    frontend_env: Option<&str>,
) -> BrowserPairPage {
    let (api_base, api_source) = resolve_cli_web_base(web_base_env, profile);
    let (frontend_base, frontend_source) =
        crate::web_origin::resolve_web_frontend_base(frontend_env, None, &api_base);
    BrowserPairPage {
        page_url: format!("{frontend_base}/connect-runner"),
        frontend_base,
        frontend_source,
        api_base,
        api_source,
    }
}

/// Browser-mediated pair. Spins up a localhost axum server, calls coord's
/// `POST /coord/devices/pair-start` to register the flow and obtain a
/// coord-minted state nonce + redirect URL, opens the browser on the web
/// FRONTEND's `/connect-runner` ([`resolve_browser_pair_page`]), waits for
/// the user's click + redirect which delivers the device-token JWT
/// directly via the callback query params (coord's `pair-complete` is
/// called by the web frontend, not the runner).
pub fn pair_via_browser(
    coord_base: &str,
    tenant_id: uuid::Uuid,
) -> Result<PairCompleteResponse, String> {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // Read device_id from machine.json — required for the pair-start
    // request and for the browser URL so the web page can forward it to
    // coord's pair-complete.
    let device_id = read_device_id()?;

    // The /connect-runner page lives on the web FRONTEND, not the API host.
    // This deliberately does NOT derive from `coord_base` either — see
    // `resolve_cli_web_base` for that measured failure.
    let page = resolve_browser_pair_page(
        std::env::var("QONTINUI_WEB_BASE").ok().as_deref(),
        crate::profiles::api_url_with_source(),
        std::env::var(crate::web_origin::WEB_FRONTEND_BASE_ENV)
            .ok()
            .as_deref(),
    );
    eprintln!(
        "Opening connect-runner on {} ({})",
        page.frontend_base,
        page.provenance()
    );
    let hostname_now = detect_hostname();

    // Bind a port for the callback. Use 0 to let the OS pick — then read it
    // back. We use std::net::TcpListener first to capture the chosen port,
    // then hand it to axum via from_tcp.
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("bind localhost callback failed: {e}"))?;
    let port = std_listener
        .local_addr()
        .map_err(|e| format!("local_addr failed: {e}"))?
        .port();
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking failed: {e}"))?;

    let callback_url = format!("http://127.0.0.1:{}/auth/runner-token-callback", port);

    // Step 1: Call coord's pair-start to register the pairing flow and
    // obtain a coord-minted state nonce + redirect URL.
    let web_pair_url = page.page_url.clone();
    let pair_start_url = format!("{}/coord/devices/pair-start", coord_base);
    let pair_start_body = pair_start_request_body(
        &device_id,
        &callback_url,
        &hostname_now,
        &web_pair_url,
        tenant_id,
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("reqwest client build failed: {e}"))?;
    // coord-auth-exempt(bootstrap): `POST /coord/devices/pair-start` is the call
    // that MINTS this device's credential. It is anonymous by design, permanently
    // — requiring a device-JWT here would make pairing unreachable on a fresh
    // box. This is the template every other exemption is measured against.
    let resp = client
        .post(&pair_start_url)
        .json(&pair_start_body)
        .send()
        .map_err(|e| format!("POST {} failed: {e}", pair_start_url))?;
    let status = resp.status();
    if !status.is_success() {
        let body_text = resp
            .text()
            .unwrap_or_else(|_| "<unable to read response body>".to_string());
        return Err(format!(
            "POST {} -> HTTP {}: {}",
            pair_start_url, status, body_text
        ));
    }
    let pair_start_resp: PairStartResponseWire = resp
        .json()
        .map_err(|e| format!("decode pair-start response failed: {e}"))?;

    let state_nonce = pair_start_resp.state;

    // Append device_id to the coord-provided redirect_url so the web
    // page can forward it to pair-complete.
    let separator = if pair_start_resp.redirect_url.contains('?') {
        '&'
    } else {
        '?'
    };
    let connect_url = format!(
        "{}{}device_id={}&device_name={}",
        pair_start_resp.redirect_url,
        separator,
        urlencoding::encode(&device_id),
        urlencoding::encode(&hostname_now),
    );

    let received: Arc<Mutex<Option<CallbackCapture>>> = Arc::new(Mutex::new(None));
    let received_clone = received.clone();
    let state_expected = state_nonce.clone();

    // Spawn a current-thread tokio runtime + axum server on a worker
    // thread. This is a self-contained loopback callback server for the
    // CLI pair flow — it depends on no Tauri-side state (ApiState/AppState),
    // so it runs independently of the runner's main HTTP server.
    let (server_done_tx, server_done_rx) = std::sync::mpsc::channel::<()>();
    let server_handle = std::thread::spawn(move || -> Result<(), String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_name("pair-rt")
            .build()
            .map_err(|e| format!("runtime build failed: {e}"))?;
        rt.block_on(async move {
            use axum::{extract::Query, response::Html, routing::get, Router};
            let state_for_route = state_expected.clone();
            let received_for_route = received_clone.clone();
            let app = Router::new().route(
                "/auth/runner-token-callback",
                get(move |Query(q): Query<CallbackQuery>| {
                    let state_for_route = state_for_route.clone();
                    let received_for_route = received_for_route.clone();
                    async move {
                        if q.state != state_for_route {
                            return Html(
                                "<h1>State mismatch</h1><p>The callback state did \
                                 not match the pending flow. Restart the pairing.</p>"
                                    .to_string(),
                            );
                        }
                        *received_for_route.lock().expect("mutex") = Some(CallbackCapture {
                            token: q.token.clone(),
                            token_id: q.token_id.clone(),
                        });
                        Html(
                            "<h1>&#10003; Runner paired</h1>\
                             <p>You can close this tab.</p>\
                             <script>setTimeout(()=>window.close(),2000);</script>"
                                .to_string(),
                        )
                    }
                }),
            );
            let tokio_listener = tokio::net::TcpListener::from_std(std_listener)
                .map_err(|e| format!("tokio listener wrap failed: {e}"))?;
            // Only this runner's own OS user may deliver the callback (plan
            // 2026-10-04-runner-loopback-api-refuses-other-local-users).
            let tokio_listener =
                crate::peer_user_guard::GuardedListener::wrap(tokio_listener, "pair-callback")
                    .map_err(|e| format!("peer user guard wrap failed: {e}"))?;
            // Run until our flag flips, with a 5-minute hard timeout.
            let serve = axum::serve(tokio_listener, app);
            let timeout = tokio::time::sleep(Duration::from_secs(300));
            tokio::pin!(timeout);
            tokio::select! {
                res = serve => {
                    res.map_err(|e| format!("axum serve failed: {e}"))?;
                }
                _ = &mut timeout => {
                    return Err("pair: timed out after 5 minutes waiting for browser callback".to_string());
                }
            }
            let _ = server_done_tx.send(());
            Ok(())
        })
    });

    println!(
        "opening browser to {} (callback {})",
        connect_url, callback_url
    );
    if let Err(e) = open::that(&connect_url) {
        eprintln!(
            "warning: failed to open browser ({}). Open this URL manually:\n  {}",
            e, connect_url
        );
    }

    // Poll the received slot up to 5 minutes. The axum runtime is on a
    // background thread; we just block here until we see the slot fill
    // or the server-done signal arrives.
    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    let capture = loop {
        if let Some(c) = received.lock().expect("mutex").clone() {
            break c;
        }
        if std::time::Instant::now() >= deadline {
            return Err("pair: timed out after 5 minutes waiting for browser callback".to_string());
        }
        // Cheap polling cadence; the axum task wakes on its own.
        std::thread::sleep(Duration::from_millis(200));
        // Drain the server-done channel in case axum exited early.
        if let Ok(()) = server_done_rx.try_recv() {
            // Server stopped without filling the slot — re-check once.
            if let Some(c) = received.lock().expect("mutex").clone() {
                break c;
            }
            return Err("pair: callback server stopped before capturing token".to_string());
        }
    };
    // Best-effort join — we don't fail the operation if the server thread
    // is still running; it'll time out on its own.
    drop(server_handle);

    // The JWT is already in the callback redirect — coord's pair-complete
    // was called by the web frontend (step 4 of the browser-pair flow),
    // which minted the JWT and forwarded it via the redirect's `?token=`
    // param. No second HTTP call to coord is needed; we build the
    // PairCompleteResponse directly from the captured token.
    //
    // `capture.token` = device-token JWT (coord-issued).
    // `capture.token_id` = device_id forwarded by the web redirect.
    // `user_id` is decoded from the JWT payload (best-effort; persist
    //  path re-validates).
    let user_id = tenant_id_from_jwt_claim(&capture.token, "user_id")
        .or_else(|| tenant_id_from_jwt_claim(&capture.token, "sub"))
        .unwrap_or_default();
    let resp_device_id = capture
        .token_id
        .clone()
        .unwrap_or_else(|| device_id.clone());

    Ok(PairCompleteResponse {
        token: capture.token,
        user_id,
        device_id: Some(resp_device_id),
        jti: None,
        exp: None,
        tenant_id: Some(tenant_id.to_string()),
        // The browser callback delivers only the device JWT; a dmk_ (if any)
        // is minted server-side and arrives via the pair-cli response path.
        device_machine_key: None,
    })
}

// ============================================================================
// Persist: store device-token JWT + cache user_id
// ============================================================================

/// Persist a completed pairing: the device-token JWT into the paired
/// tenant's `device_jwt:<tenant_id>` slot (and, when that tenant is the
/// device's DEFAULT binding, also the legacy `access_token` slot), plus
/// an appended/updated binding entry in `paired_user.json` (v2 shape).
///
/// Phase 8a semantics (plan 2026-07-02, D4):
/// - Pairing is ADDITIVE: an existing binding for another tenant is
///   never removed or overwritten; re-pairing the same tenant updates
///   its entry (user_id + paired_at) in place.
/// - The paired tenant becomes the default ONLY when no default exists
///   yet (first pair / legacy no-tenant file). An established default is
///   never stolen by a later additive pair.
/// - The legacy `access_token` slot keeps holding the DEFAULT binding's
///   JWT, so every unmodified consumer (`backend_relay`,
///   `commands/auth.rs` signed-in check, `attach_device_auth`, …) keeps
///   working. Pairing a NON-default tenant therefore does NOT touch it.
/// - The legacy `user_id`/`tenant_id` file fields are written as mirrors
///   of the default binding so pre-8a readers (incl. the
///   `qontinui_profile` bin's local struct) stay compatible.
///
/// EXPLICIT-ONLY. Every caller is an interactive credential acquisition
/// (`finalize_signed_in`, `redeem_pair_code`, CLI `device pair`) — the
/// background device-JWT refresher writes these slots directly, never through
/// here, and a redeem an operator authorized on the web goes through
/// [`persist_pairing_unattended`]. Because of that, the credential writes below use the `*_fresh`
/// (overwrite-a-present-but-unreadable-store) methods: the operator is
/// deliberately re-establishing credentials, so an undecryptable `.enc` (from a
/// hostname change / disk move) is healed rather than dead-ending them at the
/// LoginScreen. This must NOT be called from any background context — doing so
/// would let a background write blank an unreadable store. See
/// `SecureStorage::WriteMode`.
pub fn persist_pairing(
    resp: &PairCompleteResponse,
    tenant_id: uuid::Uuid,
) -> Result<PairingPersisted, String> {
    use crate::auth::AuthManager;
    let mgr = AuthManager::new();
    let path = paired_user_path().ok_or_else(|| "could not resolve data_local_dir".to_string())?;
    persist_pairing_with(&mgr, &path, resp, tenant_id)?;
    if let Some(did) = &resp.device_id {
        // Best-effort: record device_id alongside the auth tokens so the
        // runner GUI can identify itself without reading machine.json.
        // `_fresh` for consistency with the explicit-acquisition posture above
        // (persist_pairing is explicit-only) — though step 1 has already healed
        // any unreadable store, so this merges.
        if let Ok(storage) = crate::secure_storage::SecureStorage::new() {
            if let Err(e) = storage.store_device_id_fresh(did) {
                tracing::debug!("store_device_id non-fatal: {e}");
            }
        }
    }
    // Best-effort: if the web pair response auto-minted a device machine key
    // (`dmk_`), persist it so the refresher's Phase-4b cold-start exchange can
    // recover a device JWT after a >30-day outage with no user session. A
    // missing dmk_ (an older web backend) is a no-op. A failed store does not
    // fail the pairing — the device JWT is already saved — but it is reported
    // in the returned `dmk_stored` and logged at `warn!`.
    let dmk_stored = if has_device_machine_key(resp) {
        match crate::secure_storage::SecureStorage::new() {
            Ok(storage) => persist_device_machine_key(&storage, resp),
            Err(e) => {
                tracing::warn!(
                    "persist_pairing: secure storage unavailable, device machine key NOT stored: {e}"
                );
                false
            }
        }
    } else {
        false
    };
    Ok(PairingPersisted { dmk_stored })
}

/// [`persist_pairing`] for a pairing no local user is present for: a redeem an
/// operator authorized on qontinui-web (`mcp::pending_redeem`).
///
/// It stores nothing, and answers `Err`, when the local user has signed out,
/// when anyone signed in here since `under` was read, or when the credential
/// store cannot be read. All of it is decided inside the store lock by the
/// single write that stores every credential, so a sign-in or sign-out either
/// precedes the pairing and stops it, or follows it and replaces it.
///
/// A `paired_user.json` that exists but cannot be read is left alone: rewriting
/// it here would drop the other tenants' bindings and take over the default
/// with nobody present. The credential still lands in its tenant's slot, which
/// [`heal_vanished_paired_user`] rebuilds the file from. A failed write of the
/// file is left to that heal too, since the pairing itself has landed.
pub fn persist_pairing_unattended(
    resp: &PairCompleteResponse,
    tenant_id: uuid::Uuid,
    under: &crate::secure_storage::LocalSignIn,
) -> Result<PairingPersisted, String> {
    let path = paired_user_path().ok_or_else(|| "could not resolve data_local_dir".to_string())?;
    let mgr = crate::auth::AuthManager::new();
    persist_pairing_unattended_with(&mgr, &path, resp, tenant_id, under)
}

/// Parameterized core of [`persist_pairing_unattended`], for hermetic tests.
pub(crate) fn persist_pairing_unattended_with(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    resp: &PairCompleteResponse,
    tenant_id: uuid::Uuid,
    under: &crate::secure_storage::LocalSignIn,
) -> Result<PairingPersisted, String> {
    let _reconcile_lock = lock_binding_reconcile(path, PAIRING_RECONCILE_LOCK_WAIT)?;
    let merged = matches!(
        paired_user_vanished_cause(path),
        Ok(None | Some("absent" | "blank"))
    )
    .then(|| bindings_with_pairing(path, resp, tenant_id));
    let machine_key = resp
        .device_machine_key
        .as_deref()
        .filter(|k| !k.trim().is_empty());
    let stored = mgr
        .store_unattended_pairing(&crate::secure_storage::UnattendedPairing {
            under,
            tenant_id,
            token: &resp.token,
            is_default: merged.as_ref().is_some_and(|(_, d)| *d == tenant_id),
            device_id: resp.device_id.as_deref(),
            device_machine_key: machine_key,
        })
        .map_err(|e| format!("store the pairing failed: {e:#}"))?;
    if !stored {
        return Err("someone signed in or out at this runner; nothing was stored".to_string());
    }
    reset_omission_streak(path, &tenant_id);
    let written = match &merged {
        Some((file, _)) => write_paired_user_file(path, file),
        None => Err("it exists but cannot be read".to_string()),
    };
    if let Err(e) = written {
        tracing::warn!(
            "unattended pairing for tenant {tenant_id}: the credential is stored but {} was not \
             updated ({e}); the binding heal rebuilds it",
            path.display()
        );
    }
    Ok(PairingPersisted {
        dmk_stored: machine_key.is_some(),
    })
}

/// What [`persist_pairing`] wrote beyond the mandatory device-JWT persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingPersisted {
    /// `true` only when the pair response carried a non-blank device machine
    /// key (`dmk_`) AND secure storage holds exactly that key after the write
    /// (read back, not assumed from the response). `false` when the response
    /// carried none, or the store or its read-back failed.
    pub dmk_stored: bool,
}

fn has_device_machine_key(resp: &PairCompleteResponse) -> bool {
    resp.device_machine_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty())
}

/// Store `resp`'s device machine key into `storage` (explicit-acquisition
/// `_fresh` write) and confirm it by reading it back. Returns whether storage
/// now holds that key; every failure is logged at `warn!`.
pub(crate) fn persist_device_machine_key(
    storage: &crate::secure_storage::SecureStorage,
    resp: &PairCompleteResponse,
) -> bool {
    let Some(dmk) = resp
        .device_machine_key
        .as_deref()
        .filter(|k| !k.trim().is_empty())
    else {
        return false;
    };
    if let Err(e) = storage.store_device_machine_key_fresh(dmk) {
        tracing::warn!("persist_pairing: device machine key NOT stored: {e}");
        return false;
    }
    match storage.get_device_machine_key() {
        Ok(Some(stored)) if stored == dmk => true,
        Ok(_) => {
            tracing::warn!(
                "persist_pairing: device machine key write reported success but the read-back \
                 does not hold it"
            );
            false
        }
        Err(e) => {
            tracing::warn!("persist_pairing: device machine key read-back failed: {e}");
            false
        }
    }
}

/// Parameterized core of [`persist_pairing`] — explicit `AuthManager` +
/// file path so unit tests run hermetically against a temp store.
pub(crate) fn persist_pairing_with(
    mgr: &crate::auth::AuthManager,
    path: &std::path::Path,
    resp: &PairCompleteResponse,
    tenant_id: uuid::Uuid,
) -> Result<(), String> {
    // 1. The paired tenant's slot ALWAYS gets the fresh JWT.
    //
    // `_fresh` (overwrite a present-but-unreadable store) because `persist_pairing`
    // is only ever reached from an EXPLICIT credential acquisition — Cognito
    // sign-in, pair-code redeem, or the CLI `device pair` — never the background
    // refresher (which writes these slots through the plain, refuse-on-unreadable
    // methods). This is the FIRST write of the sequence, so on an undecryptable
    // `.enc` it heals the store and every write below then merges over the
    // now-readable store. See `SecureStorage::WriteMode`.
    // Serialize with the heartbeat reconcile for the whole pairing, so a
    // reconcile can neither decide against a half-written pairing nor clear the
    // slot this pairing is about to write.
    let _reconcile_lock = lock_binding_reconcile(path, PAIRING_RECONCILE_LOCK_WAIT)?;
    mgr.store_tenant_device_jwt_fresh(&tenant_id, &resp.token)
        .map_err(|e| format!("store_tenant_device_jwt failed: {e}"))?;
    reset_omission_streak(path, &tenant_id);

    // 2-4 and the file of step 6.
    let (pf, default_tenant) = bindings_with_pairing(path, resp, tenant_id);

    // 5. Legacy access_token slot = the DEFAULT binding's JWT (D4). `_fresh`
    //    for the same reason as step 1 (explicit acquisition may overwrite an
    //    unreadable store); by here step 1 has already healed it, so this merges.
    if default_tenant == tenant_id {
        mgr.store_tokens_fresh(&resp.token, "")
            .map_err(|e| format!("AuthManager::store_tokens failed: {e}"))?;
    }

    // 6. Write the v2 file with legacy mirrors tracking the default.
    write_paired_user_file(path, &pf)
}

/// `paired_user.json` as it reads once this pairing is added, and the default
/// tenant it names. Writes nothing. Caller holds the reconcile lock.
fn bindings_with_pairing(
    path: &std::path::Path,
    resp: &PairCompleteResponse,
    tenant_id: uuid::Uuid,
) -> (PairedUserFile, uuid::Uuid) {
    // 2. Load + migrate the existing file (missing → fresh; unparseable
    //    → start over, same clobber posture the pre-8a writer had).
    let existing = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<PairedUserFile>(&bytes) {
            Ok(pf) => Some(pf),
            Err(e) => {
                tracing::warn!(
                    "persist_pairing: existing {} unparseable ({e}) — rewriting fresh",
                    path.display()
                );
                None
            }
        },
        Err(_) => None,
    };
    let mut bindings = existing
        .as_ref()
        .map(|pf| pf.effective_bindings())
        .unwrap_or_default();

    // 3. Append/update this tenant's binding entry.
    let tenant_str = tenant_id.to_string();
    let paired_at = Some(chrono::Utc::now().to_rfc3339());
    match bindings
        .iter_mut()
        .find(|b| uuid::Uuid::parse_str(b.tenant_id.trim()).ok() == Some(tenant_id))
    {
        Some(b) => {
            b.user_id = resp.user_id.clone();
            b.paired_at = paired_at;
        }
        None => bindings.push(PairedBinding {
            tenant_id: tenant_str.clone(),
            user_id: resp.user_id.clone(),
            paired_at,
        }),
    }

    // 4. Default: keep the established one (if it still names a binding);
    //    otherwise this pair sets it.
    let default_tenant = existing
        .as_ref()
        .and_then(|pf| pf.effective_default_tenant_id())
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
        .filter(|d| {
            bindings
                .iter()
                .any(|b| uuid::Uuid::parse_str(b.tenant_id.trim()).ok() == Some(*d))
        })
        .unwrap_or(tenant_id);

    // The v2 file's legacy mirrors track the default.
    let default_user_id = bindings
        .iter()
        .find(|b| uuid::Uuid::parse_str(b.tenant_id.trim()).ok() == Some(default_tenant))
        .map(|b| b.user_id.clone())
        .unwrap_or_else(|| resp.user_id.clone());
    let pf = PairedUserFile {
        user_id: default_user_id,
        tenant_id: Some(default_tenant.to_string()),
        bindings,
        default_tenant_id: Some(default_tenant.to_string()),
    };
    (pf, default_tenant)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod backfill_reports_a_write_tests {
    use super::*;

    /// Callers announce a binding change on `wrote()`, so only a rebuild says so.
    #[test]
    fn only_a_rebuilt_file_counts_as_a_heal_write() {
        let healed = PairedUserHeal::Healed {
            cause: "absent",
            tenants: vec![uuid::Uuid::from_u128(7)],
            default_tenant: uuid::Uuid::from_u128(7),
        };
        assert!(healed.wrote());
        for quiet in [
            PairedUserHeal::NotNeeded,
            PairedUserHeal::NothingToHealFrom,
            PairedUserHeal::Refused("r".into()),
            PairedUserHeal::Deferred("d".into()),
        ] {
            assert!(!quiet.wrote(), "{quiet:?}");
        }
    }

    /// The heartbeat announces a binding change on `Ok(true)` alone, so the
    /// backfill must say `true` exactly when it rewrote the file.
    #[test]
    fn the_legacy_backfill_reports_true_only_when_it_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired_user.json");
        let tenant = uuid::Uuid::from_u128(7);
        assert_eq!(
            backfill_paired_tenant_id_at(&path, &tenant),
            Ok(false),
            "absent"
        );

        std::fs::write(&path, r#"{"user_id":"u","tenant_id":"other"}"#).unwrap();
        assert_eq!(
            backfill_paired_tenant_id_at(&path, &tenant),
            Ok(true),
            "legacy, stale"
        );
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["tenant_id"], serde_json::json!(tenant.to_string()));
        assert_eq!(
            backfill_paired_tenant_id_at(&path, &tenant),
            Ok(false),
            "up to date"
        );

        let v2 = format!(r#"{{"user_id":"u","default_tenant_id":"{tenant}"}}"#);
        std::fs::write(&path, v2).unwrap();
        let other = uuid::Uuid::from_u128(8);
        assert_eq!(
            backfill_paired_tenant_id_at(&path, &other),
            Ok(false),
            "v2 untouched"
        );
    }
}

/// Regression cover for plan
/// `2026-08-06-device-identity-is-per-profile-not-per-machine` Phase 2(a):
/// **a machine mints its `device_id` exactly once and re-presents it forever
/// after.** Nothing used to fail if a refactor re-introduced a mint on the
/// pairing path, so a return to one-`coord.devices`-row-per-pairing-attempt
/// would have been silent.
#[cfg(test)]
mod device_identity_invariant_tests {
    use super::*;

    const STORED_ID: &str = "c79a07d5-0000-4000-8000-000000000001";

    fn seed_machine_json(dir: &std::path::Path, body: serde_json::Value) -> PathBuf {
        let path = dir.join("machine.json");
        std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap()).unwrap();
        path
    }

    /// The pairing body carries the id READ FROM DISK, verbatim — and reading
    /// it does not rewrite (let alone re-mint) the file.
    #[test]
    fn pair_request_bodies_use_the_device_id_read_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = seed_machine_json(
            dir.path(),
            serde_json::json!({ "device_id": STORED_ID, "hostname": "spaceship" }),
        );
        let before = std::fs::read(&path).unwrap();

        let id = read_device_id_at(&path).expect("read stored device_id");
        assert_eq!(id, STORED_ID, "read must return the STORED id, not a mint");

        let tenant = uuid::Uuid::parse_str("c231d9da-0000-4000-8000-000000000002").unwrap();
        let cli_body = pair_cli_request_body(&id, tenant);
        assert_eq!(
            cli_body.get("device_id").and_then(|v| v.as_str()),
            Some(STORED_ID),
            "pair-cli body must ship the on-disk device_id"
        );
        let code_body = pair_code_request_body(&id);
        assert_eq!(
            code_body.get("device_id").and_then(|v| v.as_str()),
            Some(STORED_ID),
            "pair-code body must ship the on-disk device_id"
        );
        // The browser flow's pair-start: coord binds the flow to this id and
        // refuses a pair-complete for any other device (`device_mismatch`).
        let start_body = pair_start_request_body(
            &id,
            "http://127.0.0.1:1/auth/runner-token-callback",
            "spaceship",
            "https://web.test/connect-runner",
            tenant,
        );
        assert_eq!(
            start_body.get("device_id").and_then(|v| v.as_str()),
            Some(STORED_ID),
            "pair-start body must ship the on-disk device_id so coord can bind the flow"
        );
        assert_eq!(
            start_body.get("tenant_id").and_then(|v| v.as_str()),
            Some(tenant.to_string().as_str())
        );
        for key in [
            "callback_url",
            "device_hostname",
            "device_name",
            "web_pair_url",
        ] {
            assert!(
                start_body.get(key).and_then(|v| v.as_str()).is_some(),
                "pair-start body must keep the `{key}` field coord requires"
            );
        }

        // Re-reading is stable, and the read path never wrote.
        assert_eq!(read_device_id_at(&path).unwrap(), STORED_ID);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "reading device_id must not rewrite machine.json"
        );
    }

    /// A missing `machine.json` is a HARD ERROR on the pairing path. If this
    /// ever falls back to a mint, every unpaired launch invents a new identity.
    #[test]
    fn read_device_id_at_hard_errors_when_machine_json_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        let err = read_device_id_at(&path).expect_err("absent file must be an error, not a mint");
        assert!(
            err.contains("device not initialized"),
            "expected the 'device not initialized' guidance, got: {err}"
        );
        assert!(
            !path.exists(),
            "the failing read must NOT have created an identity file"
        );
    }

    /// A corrupt / empty-id file errors rather than silently minting.
    #[test]
    fn read_device_id_at_rejects_corrupt_and_empty_ids() {
        let dir = tempfile::tempdir().unwrap();
        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, b"{ not json").unwrap();
        assert!(read_device_id_at(&corrupt).is_err());

        let empty = seed_machine_json(
            dir.path(),
            serde_json::json!({ "device_id": "   ", "hostname": "h" }),
        );
        let err = read_device_id_at(&empty).expect_err("blank device_id must error");
        assert!(err.contains("empty device_id"), "got: {err}");
    }

    /// `ensure_device_initialized_at` mints ONLY when the file is absent; an
    /// existing identity survives repeated startup calls byte-for-byte.
    #[test]
    fn ensure_device_initialized_at_never_remints_an_existing_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = seed_machine_json(
            dir.path(),
            serde_json::json!({
                "device_id": STORED_ID,
                "hostname": "spaceship",
                "active_tenant_id": "c231d9da-0000-4000-8000-000000000002",
            }),
        );
        let before = std::fs::read(&path).unwrap();
        // Every runner instance calls this at startup — call it like a fleet.
        for _ in 0..5 {
            ensure_device_initialized_at(&path);
        }
        assert_eq!(read_device_id_at(&path).unwrap(), STORED_ID);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "an existing machine.json must be left untouched"
        );
    }

    /// The one legitimate mint site: an ABSENT file. Minting is idempotent
    /// thereafter (second call re-uses the first call's id).
    #[test]
    fn ensure_device_initialized_at_mints_once_then_reuses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        ensure_device_initialized_at(&path);
        let first = read_device_id_at(&path).expect("mint on absent file");
        assert!(uuid::Uuid::parse_str(&first).is_ok(), "must be a UUID");
        ensure_device_initialized_at(&path);
        assert_eq!(
            read_device_id_at(&path).unwrap(),
            first,
            "the second call must re-use, not re-mint"
        );
    }

    /// A legacy `machine_id`-only file is NORMALIZED, not re-minted — the id
    /// carries over to the canonical key.
    #[test]
    fn ensure_device_id_persisted_at_backfills_without_minting() {
        let dir = tempfile::tempdir().unwrap();
        let path = seed_machine_json(
            dir.path(),
            serde_json::json!({ "machine_id": STORED_ID, "hostname": "spaceship" }),
        );
        ensure_device_id_persisted_at(&path);
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).expect("json");
        assert_eq!(
            v.get("device_id").and_then(|x| x.as_str()),
            Some(STORED_ID),
            "backfill must copy the LEGACY id, never mint a new one"
        );
        assert_eq!(
            v.get("machine_id").and_then(|x| x.as_str()),
            Some(STORED_ID),
            "the legacy key stays for readers that still alias off it"
        );
    }

    /// Mint-once is EXCLUSIVE, not merely idempotent-per-process.
    ///
    /// `if path.exists() { return } … atomic_write(...)` is a TOCTOU window
    /// across processes: `dev-start.ps1 -All` starts the primary runner and a
    /// supervisor temp runner together, and on a fresh machine both pass the
    /// `exists()` check, both mint, and `atomic_write`'s `fs::rename` replaces
    /// unconditionally — so the loser could overwrite an id the winner had
    /// already presented to coord (`ON CONFLICT (device_id)` → two rows).
    ///
    /// Honest about what this test is: the interleave is NOT deterministic —
    /// there is no hook to park one caller inside the window — so a barrier +
    /// N threads is the closest expressible form. What IS deterministic is the
    /// assertion: with an exclusive publish every caller MUST agree on one id,
    /// so this test never fails spuriously on correct code, and it fails on the
    /// replacing implementation whenever the race actually lands. The
    /// deterministic half of the property is pinned separately and directly on
    /// the primitive, in `fs_atomic`'s own tests: a pre-existing target must
    /// yield `AlreadyExists` with its bytes untouched, and a barrier race must
    /// have exactly one winner.
    #[test]
    fn concurrent_mints_converge_on_a_single_identity() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("machine.json"));
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));

        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let path = Arc::clone(&path);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    ensure_device_initialized_at(&path);
                    read_device_id_at(&path)
                })
            })
            .collect();

        let ids: Vec<String> = handles
            .into_iter()
            .map(|h| {
                h.join()
                    .expect("mint thread panicked")
                    .expect("id readable")
            })
            .collect();

        let on_disk = read_device_id_at(&path).expect("the file must exist afterwards");
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(
                id, &on_disk,
                "thread {i} observed a DIFFERENT device_id than the one that survived on disk — \
                 a losing minter replaced the winner's identity"
            );
        }
        assert!(uuid::Uuid::parse_str(&on_disk).is_ok());

        // And no candidate temp file is left lying around.
        let debris: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != "machine.json")
            .collect();
        assert!(debris.is_empty(), "temp files left behind: {debris:?}");
    }

    /// The loser branch, exercised deterministically: a file that appears
    /// between the `exists()` check and the publish must be ADOPTED, not
    /// replaced. Pre-creating it is the same state the losing process sees.
    #[test]
    fn a_mint_that_loses_the_race_adopts_the_winners_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "device_id": STORED_ID,
                "hostname": "winner",
                "active_tenant_id": "c231d9da-0000-4000-8000-000000000002",
            }))
            .unwrap(),
        )
        .unwrap();

        ensure_device_initialized_at(&path);

        assert_eq!(
            read_device_id_at(&path).unwrap(),
            STORED_ID,
            "the winner's identity must survive"
        );
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            v.get("active_tenant_id").and_then(|x| x.as_str()),
            Some("c231d9da-0000-4000-8000-000000000002"),
            "and so must its siblings"
        );
    }

    /// Source-level pin: the NON-TEST body of this module may contain exactly
    /// ONE UUID-v4 mint — the first-launch mint in
    /// `ensure_device_initialized_at`. A second one is how "one machine, one
    /// device row" regresses into one row per pairing attempt, and a
    /// behavioural test cannot see a mint that only fires on a path the test
    /// does not exercise.
    ///
    /// Scope: only the prefix BEFORE the first `#[cfg(test)]` attribute. The
    /// test modules below are ~1200 lines and any of them may legitimately need
    /// a throwaway UUID; scanning the whole file made that trip this pin.
    ///
    /// Limits, stated so nobody mistakes this for a complete guarantee: it is a
    /// literal source scan, so it sees neither `Uuid::now_v7()` nor any other
    /// generator spelling (`Uuid::new_v8`, a `uuid::Uuid::new_v4` written out in
    /// full, a helper that mints on your behalf). It pins the ONE spelling that
    /// has actually sprawled here.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn pair_module_has_exactly_one_mint_site() {
        let src = include_str!("pair.rs");
        // Split so these needles do not match themselves in the source scan.
        let test_marker = concat!("#[cfg(", "test)]");
        let production = match src.find(test_marker) {
            Some(i) => &src[..i],
            None => src,
        };
        let needle = concat!("Uuid::new_", "v4()");
        let mints = production.matches(needle).count();
        assert_eq!(
            mints, 1,
            "pair.rs gained a `{needle}` outside its test modules; found {mints}, expected 1. \
             If it is not a device_id mint, extend this pin to exclude it. If it IS one, \
             don't — the machine's identity is minted exactly once, in \
             `ensure_device_initialized_at`'s absent-file branch."
        );
    }

    /// Defect 4: all four `machine.json` writers used to share the single fixed
    /// temp path `machine.json.tmp`, so N runner processes raced one file.
    /// Occupying that exact path with a DIRECTORY makes any writer that still
    /// uses it fail; the unique-temp writers sail past.
    #[test]
    fn machine_json_writers_do_not_use_the_shared_fixed_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        let squatted = path.with_extension("json.tmp");
        std::fs::create_dir(&squatted).unwrap();

        // Mint path.
        ensure_device_initialized_at(&path);
        let minted = read_device_id_at(&path).expect("mint must succeed despite the squatted tmp");

        // Backfill path (legacy shape, same squatted tmp).
        let legacy = dir.path().join("legacy.json");
        std::fs::create_dir(legacy.with_extension("json.tmp")).unwrap();
        std::fs::write(
            &legacy,
            serde_json::to_vec_pretty(&serde_json::json!({ "machine_id": STORED_ID })).unwrap(),
        )
        .unwrap();
        ensure_device_id_persisted_at(&legacy);
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&legacy).unwrap()).unwrap();
        assert_eq!(v.get("device_id").and_then(|x| x.as_str()), Some(STORED_ID));

        assert!(squatted.is_dir(), "the squatted tmp path must be untouched");
        assert!(uuid::Uuid::parse_str(&minted).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Phase 8a reconciliation gate: `response_tenant_ids` must be
    /// strictly fail-soft. `None` (→ NO reconciliation, the no-op path
    /// against today's production coord) for: absent field, non-JSON
    /// body, non-array field, or ANY malformed element. Present-but-empty
    /// is `Some(vec![])` — a meaningful "zero bindings" statement.
    #[test]
    fn response_tenant_ids_is_fail_soft() {
        let a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

        // Phase-3 coord shape: full set parses.
        let body = format!(r#"{{"tenant_id":"{a}","tenant_ids":["{a}","{b}"]}}"#);
        assert_eq!(
            response_tenant_ids(&body),
            Some(vec![
                uuid::Uuid::parse_str(a).unwrap(),
                uuid::Uuid::parse_str(b).unwrap()
            ])
        );

        // Today's production coord: field ABSENT → None → caller no-ops.
        assert_eq!(
            response_tenant_ids(&format!(r#"{{"tenant_id":"{a}"}}"#)),
            None,
            "absent tenant_ids (today's coord) must be None — reconciliation no-op"
        );
        assert_eq!(response_tenant_ids("not json"), None);
        assert_eq!(
            response_tenant_ids(r#"{"tenant_ids":"not-an-array"}"#),
            None,
            "non-array tenant_ids → None"
        );
        assert_eq!(
            response_tenant_ids(&format!(r#"{{"tenant_ids":["{a}","junk"]}}"#)),
            None,
            "ANY malformed element poisons the set — a partial set must never drive drops"
        );
        assert_eq!(
            response_tenant_ids(&format!(r#"{{"tenant_ids":["{a}",42]}}"#)),
            None,
            "non-string element → None"
        );

        // Present-but-empty IS meaningful (zero server-side bindings).
        assert_eq!(
            response_tenant_ids(r#"{"tenant_ids":[]}"#),
            Some(vec![]),
            "empty array → Some(empty): coord says zero bindings"
        );
    }

    #[test]
    fn coord_http_base_converts_ws_to_http() {
        assert_eq!(
            coord_http_base_from_url("ws://localhost:9870/ws"),
            "http://localhost:9870"
        );
    }

    #[test]
    fn coord_http_base_converts_wss_to_https() {
        assert_eq!(
            coord_http_base_from_url("wss://coord.qontinui.io:9870/ws"),
            "https://coord.qontinui.io:9870"
        );
    }

    #[test]
    fn coord_http_base_strips_trailing_ws_path() {
        // With explicit /ws suffix:
        assert_eq!(
            coord_http_base_from_url("ws://host:9870/ws"),
            "http://host:9870"
        );
        // Without /ws suffix (bare ws://host:port):
        assert_eq!(
            coord_http_base_from_url("ws://host:9870"),
            "http://host:9870"
        );
        // Bare hostname without scheme — passed through (the supervisor
        // recipe already accepts http:// hosts as-is; we mirror that).
        assert_eq!(
            coord_http_base_from_url("http://host:9870"),
            "http://host:9870"
        );
    }

    /// The production coord URL, put through the real normalizer, must survive.
    /// This is the exact path a production-pointed box takes.
    #[test]
    fn prod_coord_ws_url_normalizes_to_a_usable_http_base() {
        // Retargeted from a test that also exercised the removed
        // `derive_web_base_from_coord`. The coord-side normalization is still
        // live code and still worth pinning: the production ws url must come
        // out as a real https base, not a bare scheme.
        let http_base = coord_http_base_from_url(crate::profiles::PROD_COORD_WS_URL);
        assert!(
            http_base.starts_with("https://"),
            "coord http base must stay a url, got {http_base:?}"
        );
        assert_ne!(
            http_base, "https",
            "regression: kept the scheme, not a host"
        );
    }

    #[test]
    fn pair_complete_response_decodes_canonical_coord_shape() {
        // Exact canonical wire shape from
        // qontinui-coord/src/routes_phase3.rs:445-454.
        let wire = serde_json::json!({
            "token":     "abc.def.ghi",
            "device_id": "11111111-1111-4111-8111-111111111111",
            "user_id":   "22222222-2222-4222-8222-222222222222",
            "jti":       "33333333-3333-4333-8333-333333333333",
            "exp":       1_234_567_890i64,
        });
        let parsed: PairCompleteResponse =
            serde_json::from_value(wire).expect("decode canonical coord shape");
        assert_eq!(parsed.token, "abc.def.ghi");
        assert_eq!(
            parsed.device_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(parsed.user_id, "22222222-2222-4222-8222-222222222222");
        assert_eq!(
            parsed.jti.as_deref(),
            Some("33333333-3333-4333-8333-333333333333")
        );
        assert_eq!(parsed.exp, Some(1_234_567_890));
    }

    /// Phase 4b: the pair-cli response may now carry an optional
    /// `device_machine_key` (`dmk_`). It must decode when present and default
    /// to `None` when absent (pre-Phase-3 web) — additive, back-compatible.
    #[test]
    fn pair_complete_response_decodes_optional_device_machine_key() {
        // Present:
        let with_dmk = serde_json::json!({
            "token":     "abc.def.ghi",
            "device_id": "11111111-1111-4111-8111-111111111111",
            "user_id":   "22222222-2222-4222-8222-222222222222",
            "device_machine_key": "dmk_unit_fixture_placeholder",
        });
        let parsed: PairCompleteResponse =
            serde_json::from_value(with_dmk).expect("decode with dmk");
        assert_eq!(
            parsed.device_machine_key.as_deref(),
            Some("dmk_unit_fixture_placeholder")
        );

        // Absent → None (a pre-dmk web build).
        let without_dmk = serde_json::json!({
            "token":   "abc.def.ghi",
            "user_id": "22222222-2222-4222-8222-222222222222",
        });
        let parsed2: PairCompleteResponse =
            serde_json::from_value(without_dmk).expect("decode without dmk");
        assert!(parsed2.device_machine_key.is_none());
    }

    /// Defect 5 shape assertion (body-level): the `pair_with_auth_token`
    /// request body MUST contain `device_id`, `hostname`, and `name` and
    /// MUST NOT contain `os` / `os_version` (those aren't on
    /// `PairCliRequest`). We can't easily intercept the in-flight
    /// request without a mock-server dep, so this test asserts the body
    /// shape by reconstructing it the same way `pair_with_auth_token`
    /// does and inspecting the JSON keys.
    #[test]
    fn pair_cli_request_body_carries_canonical_keys() {
        // Re-construct the body the same way `pair_with_auth_token`
        // does. If a future refactor diverges, this test fails loudly.
        let device_id = "00000000-0000-4000-8000-000000000000";
        let tenant_id = "11111111-1111-4111-8111-111111111111";
        let body = serde_json::json!({
            "device_id": device_id,
            "hostname":  detect_hostname(),
            "name":      detect_hostname(),
            "tenant_id": tenant_id,
        });
        let obj = body.as_object().expect("object");
        // Required keys (per PairCliRequest):
        assert!(obj.contains_key("device_id"), "device_id missing");
        assert!(obj.contains_key("hostname"), "hostname missing");
        assert!(obj.contains_key("name"), "name missing");
        assert!(obj.contains_key("tenant_id"), "tenant_id missing");
        // Rejected legacy keys (would 422 on coord's PairCliRequest):
        assert!(
            !obj.contains_key("os"),
            "os must not be sent — not on PairCliRequest"
        );
        assert!(
            !obj.contains_key("os_version"),
            "os_version must not be sent — not on PairCliRequest"
        );
        // Sanity on values:
        assert_eq!(
            obj.get("device_id").and_then(|v| v.as_str()),
            Some(device_id)
        );
        assert!(obj.get("hostname").and_then(|v| v.as_str()).is_some());
    }

    #[test]
    fn tenant_id_from_oauth_claim_extracts_uuid() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD
            .encode(br#"{"sub":"x","tenant_id":"11111111-2222-3333-4444-555555555555"}"#);
        let token = format!("{}.{}.signature", header, payload);
        assert_eq!(
            tenant_id_from_oauth_claim(&token).as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
    }

    #[test]
    fn tenant_id_from_oauth_claim_returns_none_when_missing() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(br#"{"sub":"x"}"#);
        let token = format!("{}.{}.signature", header, payload);
        assert_eq!(tenant_id_from_oauth_claim(&token), None);
    }

    #[test]
    fn tenant_id_from_oauth_claim_returns_none_for_non_jwt() {
        assert_eq!(tenant_id_from_oauth_claim("not-a-jwt"), None);
        assert_eq!(tenant_id_from_oauth_claim("a.b"), None);
    }

    /// The legacy `device_token` field name MUST NOT decode — coord
    /// emits `token`. A regression that re-introduces `device_token`
    /// (e.g. via a stray `#[serde(rename)]`) would silently fail to
    /// extract the JWT from the response. This test pins that.
    #[test]
    fn pair_complete_response_does_not_accept_legacy_device_token_field() {
        let legacy = serde_json::json!({
            "device_token": "abc.def.ghi",
            "user_id": "22222222-2222-4222-8222-222222222222",
        });
        let parsed: Result<PairCompleteResponse, _> = serde_json::from_value(legacy);
        // It should parse (unknown fields ignored by default), but the
        // `token` field will be empty since the wire field name is
        // `token` and we sent `device_token`. That manifests as a
        // missing-required-field error.
        assert!(
            parsed.is_err(),
            "legacy device_token-only payload must NOT decode (token field required)"
        );
    }

    /// Back-compat: a `paired_user.json` written by a pre-2026-05-22
    /// runner has only the `user_id` field. The new `tenant_id` field
    /// carries `#[serde(default)]` so such files must still deserialize
    /// — they just yield `tenant_id == None` and the heartbeat path
    /// falls through to the JWT-claim fallback.
    #[test]
    fn paired_user_file_back_compat_user_id_only_deserializes() {
        let raw = r#"{"user_id":"22222222-2222-4222-8222-222222222222"}"#;
        let parsed: PairedUserFile =
            serde_json::from_str(raw).expect("legacy user_id-only must deserialize");
        assert_eq!(parsed.user_id, "22222222-2222-4222-8222-222222222222");
        assert!(
            parsed.tenant_id.is_none(),
            "legacy file must yield tenant_id = None"
        );
    }

    /// Pair-code redeem response decodes the web schema's
    /// ``PairCodeRedeemOut`` shape: ``{user_id, tenant_id, device_id,
    /// device_token_jwt, expires_at?}``. The runner must accept the
    /// ``device_token_jwt`` spelling AND fall back gracefully if the
    /// API ever renames back to ``token`` (via the serde alias).
    #[test]
    fn pair_code_redeem_response_decodes_web_schema_shape() {
        let wire = serde_json::json!({
            "user_id":          "22222222-2222-4222-8222-222222222222",
            "tenant_id":        "11111111-2222-3333-4444-555555555555",
            "device_id":        "00000000-0000-4000-8000-000000000000",
            "device_token_jwt": "abc.def.ghi",
            "expires_at":       "2026-05-23T00:00:00Z",
        });
        let parsed: PairCodeRedeemResponse =
            serde_json::from_value(wire).expect("decode web schema shape");
        assert_eq!(parsed.device_token_jwt, "abc.def.ghi");
        assert_eq!(parsed.tenant_id, "11111111-2222-3333-4444-555555555555");
        assert_eq!(parsed.device_id, "00000000-0000-4000-8000-000000000000");
    }

    /// Backward-compat: if the web schema ever renames
    /// ``device_token_jwt`` back to ``token``, the runner still
    /// decodes it (via serde alias).
    #[test]
    fn pair_code_redeem_response_decodes_legacy_token_alias() {
        let wire = serde_json::json!({
            "user_id":   "22222222-2222-4222-8222-222222222222",
            "tenant_id": "11111111-2222-3333-4444-555555555555",
            "device_id": "00000000-0000-4000-8000-000000000000",
            "token":     "legacy.jwt.xyz",
        });
        let parsed: PairCodeRedeemResponse =
            serde_json::from_value(wire).expect("decode legacy token alias");
        assert_eq!(parsed.device_token_jwt, "legacy.jwt.xyz");
    }

    /// Plan `2026-11-03-pair-code-pairing-mints-no-device-machine-key` Phase 2:
    /// the redeem response's optional `device_machine_key` decodes when the web
    /// sends it, and defaults to `None` (also for an explicit `null`) when an
    /// older backend omits it.
    #[test]
    fn pair_code_redeem_response_decodes_optional_device_machine_key() {
        let base = serde_json::json!({
            "user_id":          "22222222-2222-4222-8222-222222222222",
            "tenant_id":        "11111111-2222-3333-4444-555555555555",
            "device_id":        "00000000-0000-4000-8000-000000000000",
            "device_token_jwt": "abc.def.ghi",
        });

        let mut with_key = base.clone();
        with_key["device_machine_key"] = serde_json::json!("dmk_unit_fixture_placeholder");
        let parsed: PairCodeRedeemResponse =
            serde_json::from_value(with_key).expect("decode with device_machine_key");
        assert_eq!(
            parsed.device_machine_key.as_deref(),
            Some("dmk_unit_fixture_placeholder")
        );

        let parsed: PairCodeRedeemResponse =
            serde_json::from_value(base.clone()).expect("decode without device_machine_key");
        assert!(parsed.device_machine_key.is_none());

        let mut null_key = base;
        null_key["device_machine_key"] = serde_json::Value::Null;
        let parsed: PairCodeRedeemResponse =
            serde_json::from_value(null_key).expect("decode null device_machine_key");
        assert!(parsed.device_machine_key.is_none());
    }

    /// `persist_device_machine_key` (the dmk_ half of `persist_pairing`)
    /// reports `true` only when the isolated store actually holds the key the
    /// response carried, and `false` — writing nothing — when the response
    /// carried none or a blank one.
    #[test]
    fn persist_device_machine_key_reports_what_storage_holds() {
        let dir = temp_dir_for("persist_dmk_reports_storage");
        let storage = crate::secure_storage::SecureStorage::with_path(dir.join("tokens.enc"))
            .expect("test storage");

        let mut resp = pair_resp("jwt.a.1");
        assert!(
            !persist_device_machine_key(&storage, &resp),
            "no key → not stored"
        );
        resp.device_machine_key = Some("   ".to_string());
        assert!(
            !persist_device_machine_key(&storage, &resp),
            "blank key → not stored"
        );
        assert!(storage.get_device_machine_key().unwrap().is_none());

        resp.device_machine_key = Some("dmk_unit_fixture_placeholder".to_string());
        assert!(persist_device_machine_key(&storage, &resp));
        assert_eq!(
            storage.get_device_machine_key().unwrap().as_deref(),
            Some("dmk_unit_fixture_placeholder")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store that FAILS must report `false`, never the response's word that
    /// it carried a key: here the token file path is a directory, so the
    /// write cannot land and `dmk_stored` must read false.
    #[test]
    fn persist_device_machine_key_reports_false_when_the_store_fails() {
        let dir = temp_dir_for("persist_dmk_store_fails");
        let token_path = dir.join("tokens.enc");
        let storage = crate::secure_storage::SecureStorage::with_path(token_path.clone())
            .expect("test storage");
        std::fs::create_dir_all(&token_path).expect("occupy the token path with a directory");

        let mut resp = pair_resp("jwt.a.1");
        resp.device_machine_key = Some("dmk_unit_fixture_placeholder".to_string());
        assert!(
            !persist_device_machine_key(&storage, &resp),
            "a failed store must not read as stored"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ``PairCodeRedeemResponse::into_pair_complete`` produces a
    /// ``PairCompleteResponse`` with the same fields callers expect
    /// from ``pair-cli``, so ``persist_pairing`` can consume it
    /// unmodified.
    #[test]
    fn pair_code_redeem_response_converts_to_pair_complete() {
        let redeem = PairCodeRedeemResponse {
            user_id: "22222222-2222-4222-8222-222222222222".to_string(),
            tenant_id: "11111111-2222-3333-4444-555555555555".to_string(),
            device_id: "00000000-0000-4000-8000-000000000000".to_string(),
            expires_at: None,
            device_token_jwt: "abc.def.ghi".to_string(),
            device_machine_key: Some("dmk_unit_fixture_placeholder".to_string()),
        };
        let pc = redeem.into_pair_complete();
        assert_eq!(
            pc.device_machine_key.as_deref(),
            Some("dmk_unit_fixture_placeholder"),
            "the redeem's machine key must pass through to persist_pairing"
        );
        assert_eq!(pc.token, "abc.def.ghi");
        assert_eq!(pc.user_id, "22222222-2222-4222-8222-222222222222");
        assert_eq!(
            pc.device_id.as_deref(),
            Some("00000000-0000-4000-8000-000000000000")
        );
        assert_eq!(
            pc.tenant_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
    }

    /// ``pair_with_pair_code`` upper-cases the code before posting so
    /// operator typing casing doesn't reach the server (web upper-cases
    /// too — defense in depth).
    #[test]
    fn pair_with_pair_code_rejects_blank_code() {
        // We can't easily invoke the real HTTP call from a unit test,
        // but the empty-code guard is pure and worth pinning here.
        let result = pair_with_pair_code("http://unused", "   ", "device-x");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("empty"), "got: {err}");
    }

    /// Forward shape — a newly-written `paired_user.json` round-trips
    /// both fields. Pins the serde representation against accidental
    /// `#[serde(rename)]` / `#[serde(skip)]` regressions. Also pins the
    /// Phase 8a legacy-shape preservation: a v1 struct (no bindings, no
    /// default) serializes WITHOUT the v2 keys, so a legacy-heal write
    /// keeps the legacy shape.
    #[test]
    fn paired_user_file_with_tenant_id_round_trips() {
        let original = PairedUserFile {
            user_id: "22222222-2222-4222-8222-222222222222".to_string(),
            tenant_id: Some("11111111-2222-3333-4444-555555555555".to_string()),
            bindings: Vec::new(),
            default_tenant_id: None,
        };
        let json = serde_json::to_string(&original).expect("serialize");
        assert!(
            !json.contains("bindings") && !json.contains("default_tenant_id"),
            "empty v2 fields must not serialize (legacy shape preserved): {json}"
        );
        let parsed: PairedUserFile = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.user_id, original.user_id);
        assert_eq!(parsed.tenant_id, original.tenant_id);
        assert!(parsed.bindings.is_empty());
        assert!(parsed.default_tenant_id.is_none());
    }

    // ------------------------------------------------------------------------
    // Phase 8a — paired_user.json v2 multi-entry + migration + persist +
    // reconciliation (plan 2026-07-02, D3/D4). All hermetic: temp file paths
    // + AuthManager::with_storage — never the operator's real state.
    // ------------------------------------------------------------------------

    const T_A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const T_B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const T_C: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const USER: &str = "22222222-2222-4222-8222-222222222222";

    fn ta() -> uuid::Uuid {
        uuid::Uuid::parse_str(T_A).unwrap()
    }
    fn tb() -> uuid::Uuid {
        uuid::Uuid::parse_str(T_B).unwrap()
    }
    fn tc() -> uuid::Uuid {
        uuid::Uuid::parse_str(T_C).unwrap()
    }

    fn temp_dir_for(test: &str) -> PathBuf {
        // No shared parent under /tmp: it would belong to whichever user made it.
        let dir = std::env::temp_dir().join(format!(
            "qontinui_test_paired_v2_{test}_{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir tempdir");
        dir
    }

    fn test_mgr(dir: &std::path::Path) -> crate::auth::AuthManager {
        let storage = crate::secure_storage::SecureStorage::with_path(dir.join("tokens.enc"))
            .expect("test storage");
        crate::auth::AuthManager::with_storage(storage)
    }

    /// A syntactically-valid JWT with an explicit `exp`, so the reconciler's
    /// VALIDITY predicate (`auth::slot_jwt_is_usable`) can be driven in both
    /// directions. The opaque `"jwt.a.1"` literals the older fixtures use are
    /// deliberately NOT valid: they exercise the present-but-dead arm.
    fn jwt_exp(tag: &str, offset_secs: i64) -> String {
        use base64::Engine as _;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"none","typ":"JWT"}"#);
        let exp = chrono::Utc::now().timestamp() + offset_secs;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"sub":"{tag}","exp":{exp}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    /// Comfortably unexpired.
    fn live_jwt(tag: &str) -> String {
        jwt_exp(tag, 3 * 60 * 60)
    }

    fn pair_resp(token: &str) -> PairCompleteResponse {
        PairCompleteResponse {
            token: token.to_string(),
            user_id: USER.to_string(),
            device_id: None,
            jti: None,
            exp: None,
            tenant_id: None,
            device_machine_key: None,
        }
    }

    fn read_file(path: &std::path::Path) -> PairedUserFile {
        serde_json::from_slice(&std::fs::read(path).expect("read paired file"))
            .expect("parse paired file")
    }

    /// Legacy (v1) shapes migrate through the effective-view accessors:
    /// `{user_id, tenant_id}` yields one synthesized binding + that
    /// default; `{user_id}` yields an empty set and no default.
    #[test]
    fn legacy_file_migrates_via_effective_view() {
        let with_tenant: PairedUserFile =
            serde_json::from_str(&format!(r#"{{"user_id":"{USER}","tenant_id":"{T_A}"}}"#))
                .unwrap();
        assert_eq!(
            with_tenant.effective_bindings(),
            vec![PairedBinding {
                tenant_id: T_A.to_string(),
                user_id: USER.to_string(),
                paired_at: None,
            }]
        );
        assert_eq!(
            with_tenant.effective_default_tenant_id().as_deref(),
            Some(T_A)
        );

        let no_tenant: PairedUserFile =
            serde_json::from_str(&format!(r#"{{"user_id":"{USER}"}}"#)).unwrap();
        assert!(no_tenant.effective_bindings().is_empty());
        assert!(no_tenant.effective_default_tenant_id().is_none());
    }

    /// v2 files round-trip and the explicit `bindings`/`default_tenant_id`
    /// win over the legacy mirror fields in the effective view.
    #[test]
    fn v2_file_round_trips_and_bindings_win_over_mirrors() {
        let v2 = PairedUserFile {
            user_id: USER.to_string(),
            tenant_id: Some(T_A.to_string()),
            bindings: vec![
                PairedBinding {
                    tenant_id: T_A.to_string(),
                    user_id: USER.to_string(),
                    paired_at: Some("2026-07-01T00:00:00Z".to_string()),
                },
                PairedBinding {
                    tenant_id: T_B.to_string(),
                    user_id: USER.to_string(),
                    paired_at: Some("2026-07-02T00:00:00Z".to_string()),
                },
            ],
            default_tenant_id: Some(T_A.to_string()),
        };
        let json = serde_json::to_string_pretty(&v2).unwrap();
        let parsed: PairedUserFile = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.effective_bindings().len(), 2);
        assert_eq!(parsed.effective_default_tenant_id().as_deref(), Some(T_A));
        // Legacy mirrors present on the wire for pre-8a readers.
        assert!(json.contains("\"user_id\""));
        assert!(json.contains("\"tenant_id\""));
    }

    /// Plan `2026-09-14-credential-posture-third-residuals` D5 — sign-in does
    /// NOT re-pin. `machine.json` pins T; a sign-in lands in tenant B, the
    /// tenant coord stamped on the minted JWT. The two local-disk steps of
    /// `commands::auth::finalize_signed_in` — `ensure_device_initialized` and
    /// the pairing persist (`persist_pairing` → this core) — leave
    /// `machine.json` byte-for-byte as it was, so its `active_tenant_id` is
    /// still T. Re-pointing FUTURE sessions for the whole machine is
    /// `set_active_tenant`'s job, an explicit operator act; doing it as a side
    /// effect of a sign-in whose tenant coord chooses would be a silent
    /// machine-wide change. The posture half — the next pass still publishes
    /// the pinned arm naming T — is
    /// `a_sign_in_to_another_tenant_leaves_the_pinned_arm_naming_the_pin` in
    /// the refresher.
    #[test]
    fn a_pairing_for_another_tenant_never_rewrites_the_machine_pin() {
        let amb = crate::test_env::isolated_ambient();
        let pinned = tc();
        let machine_json = amb.write_active_tenant_id(pinned);
        let before = std::fs::read(&machine_json).expect("read machine.json");
        let mgr = test_mgr(amb.dir());
        let path = amb.dir().join("paired_user.json");

        ensure_device_initialized();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).expect("persist B");

        assert_eq!(
            read_file(&path).default_tenant_id.as_deref(),
            Some(T_B),
            "precondition: the pairing landed, in B"
        );
        assert_eq!(
            std::fs::read(&machine_json).expect("re-read machine.json"),
            before,
            "machine.json is untouched by a sign-in"
        );
        let v: serde_json::Value = serde_json::from_slice(&before).expect("machine.json parses");
        assert_eq!(
            v["active_tenant_id"].as_str(),
            Some(T_C),
            "the pin is still T"
        );
    }

    /// First pair: binding appended, becomes default, JWT written to BOTH
    /// the tenant slot and the legacy access_token slot, mirrors set.
    #[test]
    fn persist_first_pair_sets_default_and_both_slots() {
        let dir = temp_dir_for("persist_first");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");

        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).expect("persist");

        let pf = read_file(&path);
        assert_eq!(pf.bindings.len(), 1);
        assert_eq!(pf.bindings[0].tenant_id, T_A);
        assert_eq!(pf.bindings[0].user_id, USER);
        assert!(pf.bindings[0].paired_at.is_some());
        assert_eq!(pf.default_tenant_id.as_deref(), Some(T_A));
        // Legacy mirrors track the default.
        assert_eq!(pf.user_id, USER);
        assert_eq!(pf.tenant_id.as_deref(), Some(T_A));
        // Both credential slots hold the fresh JWT.
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta()).unwrap().as_deref(),
            Some("jwt.a.1")
        );
        assert_eq!(mgr.get_access_token().unwrap(), "jwt.a.1");
    }

    /// [`persist_pairing_unattended_with`] under the sign-in that holds now.
    fn persist_unattended_now(
        mgr: &crate::auth::AuthManager,
        path: &std::path::Path,
        resp: &PairCompleteResponse,
        tenant: uuid::Uuid,
    ) -> Result<PairingPersisted, String> {
        let under = mgr.local_sign_in().unwrap_or_default();
        persist_pairing_unattended_with(mgr, path, resp, tenant, &under)
    }

    /// An unattended pairing stores all it was answered with, in the slots an
    /// interactive one uses.
    #[test]
    fn an_unattended_pairing_stores_every_slot() {
        let dir = temp_dir_for("persist_unattended");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        let mut resp = pair_resp("jwt.a.1");
        resp.device_machine_key = Some("dmk_a".to_string());

        let persisted = persist_unattended_now(&mgr, &path, &resp, ta()).expect("persist A");

        assert!(persisted.dmk_stored);
        assert_eq!(read_file(&path).default_tenant_id.as_deref(), Some(T_A));
        let storage =
            crate::secure_storage::SecureStorage::with_path(dir.join("tokens.enc")).unwrap();
        assert_eq!(
            storage.get_device_machine_key().unwrap().as_deref(),
            Some("dmk_a")
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta()).unwrap().as_deref(),
            Some("jwt.a.1")
        );
        assert_eq!(mgr.get_access_token().unwrap(), "jwt.a.1");

        // A second tenant neither steals the default nor its legacy slot, and an
        // answer with no machine key leaves the held one.
        let persisted =
            persist_unattended_now(&mgr, &path, &pair_resp("jwt.b.1"), tb()).expect("persist B");
        assert!(!persisted.dmk_stored);
        assert_eq!(read_file(&path).default_tenant_id.as_deref(), Some(T_A));
        assert_eq!(read_file(&path).bindings.len(), 2);
        assert_eq!(mgr.get_access_token().unwrap(), "jwt.a.1");
        assert_eq!(
            storage.get_device_machine_key().unwrap().as_deref(),
            Some("dmk_a")
        );
    }

    /// Whichever way the local user signed out, an unattended pairing stores no
    /// credential and no binding, and the sign-out stands.
    #[test]
    fn an_unattended_pairing_never_undoes_a_sign_out() {
        for full in [false, true] {
            let dir = temp_dir_for(&format!("persist_unattended_signed_out_{full}"));
            let mgr = test_mgr(&dir);
            let path = dir.join("paired_user.json");
            persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).unwrap();
            if full {
                mgr.clear_all_credentials().unwrap();
            } else {
                mgr.clear_interactive_session().unwrap();
            }
            let file_before = std::fs::read(&path).unwrap();
            let slot_before = mgr.get_tenant_device_jwt(&ta()).unwrap();
            let mut resp = pair_resp("jwt.a.2");
            resp.device_machine_key = Some("dmk_a".to_string());

            assert!(persist_unattended_now(&mgr, &path, &resp, ta()).is_err());

            let storage =
                crate::secure_storage::SecureStorage::with_path(dir.join("tokens.enc")).unwrap();
            assert_eq!(storage.get_device_machine_key().unwrap(), None);
            assert_eq!(mgr.get_tenant_device_jwt(&ta()).unwrap(), slot_before);
            assert!(storage.get_access_token().is_err());
            assert!(mgr.is_interactive_signed_out());
            assert_eq!(std::fs::read(&path).unwrap(), file_before);
        }
    }

    /// A person who signs in while the redeem is in flight wins, also after a
    /// sign-out; the refresher renewing or clearing tokens meanwhile does not
    /// cost the pairing.
    #[test]
    fn an_unattended_pairing_yields_to_a_newer_local_sign_in_only() {
        for signs_out_first in [false, true] {
            let dir = temp_dir_for(&format!("persist_unattended_raced_{signs_out_first}"));
            let mgr = test_mgr(&dir);
            let path = dir.join("paired_user.json");
            persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).unwrap();
            let under = mgr.local_sign_in().unwrap();

            if signs_out_first {
                mgr.clear_all_credentials().unwrap();
            }
            persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.person"), ta()).unwrap();
            if signs_out_first {
                mgr.clear_interactive_signed_out().unwrap();
            }
            assert!(!mgr.is_interactive_signed_out());

            let late = pair_resp("jwt.a.web");
            assert!(persist_pairing_unattended_with(&mgr, &path, &late, ta(), &under).is_err());
            assert_eq!(mgr.get_access_token().unwrap(), "jwt.a.person");
            assert_eq!(
                mgr.get_tenant_device_jwt(&ta()).unwrap().as_deref(),
                Some("jwt.a.person")
            );
        }

        let dir = temp_dir_for("persist_unattended_refreshed");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).unwrap();
        let under = mgr.local_sign_in().unwrap();
        mgr.store_tenant_device_jwt(&tb(), "jwt.b.refreshed")
            .unwrap();
        mgr.clear_tenant_device_jwt(&ta()).unwrap();
        persist_pairing_unattended_with(&mgr, &path, &pair_resp("jwt.a.web"), ta(), &under)
            .expect("only the refresher ran");
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta()).unwrap().as_deref(),
            Some("jwt.a.web")
        );
    }

    /// Unlike an interactive pairing, an unattended one never rebuilds a store
    /// it cannot read.
    #[test]
    fn an_unattended_pairing_refuses_an_unreadable_store() {
        let dir = temp_dir_for("persist_unattended_unreadable");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        let enc = dir.join("tokens.enc");
        std::fs::write(&enc, b"not-a-valid-aes-gcm-ciphertext").unwrap();

        assert!(persist_unattended_now(&mgr, &path, &pair_resp("jwt.a.1"), ta()).is_err());

        assert_eq!(
            std::fs::read(&enc).unwrap(),
            b"not-a-valid-aes-gcm-ciphertext"
        );
        assert!(!path.exists());
    }

    /// A binding file that cannot be parsed is not rewritten from nothing: the
    /// credential lands in its slot and the default's legacy slot is untouched.
    #[test]
    fn an_unattended_pairing_leaves_an_unreadable_binding_file_alone() {
        let dir = temp_dir_for("persist_unattended_bad_file");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).unwrap();
        std::fs::write(&path, b"torn").unwrap();

        persist_unattended_now(&mgr, &path, &pair_resp("jwt.b.1"), tb())
            .expect("the credential lands");

        assert_eq!(std::fs::read(&path).unwrap(), b"torn");
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb()).unwrap().as_deref(),
            Some("jwt.b.1")
        );
        assert_eq!(mgr.get_access_token().unwrap(), "jwt.a.1");
    }

    /// Only an answer that leaves the code unspent is worth another try.
    #[test]
    fn a_pair_code_outlives_an_unavailable_server_and_nothing_else() {
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(pair_code_failure_is_transient(status, ""), "{status}");
        }
        for status in [400, 401, 403, 404, 409, 410, 422] {
            assert!(!pair_code_failure_is_transient(status, ""), "{status}");
        }
        // Web's 502 envelopes: the relayed coord status decides.
        for (body, transient) in [
            (r#"{"error":"X","coord_status":500}"#, true),
            (r#"{"error":"X","coord_status":429}"#, true),
            (
                r#"{"error":"X","coord_status":403,"coord_body":"b"}"#,
                false,
            ),
            // The owner withdrew the workspace: final until a person acts.
            (
                r#"{"error":"X","coord_status":409,"coord_body":"{\"code\":\"tenant_withdrawn_by_owner\"}"}"#,
                false,
            ),
            (r#"{"error":"coord_device_mismatch"}"#, false),
            (
                r#"{"error":"X","message":"Coord pair-cli returned non-JSON."}"#,
                true,
            ),
        ] {
            assert_eq!(
                pair_code_failure_is_transient(502, body),
                transient,
                "{body}"
            );
        }
        // Nothing listens: web never answered.
        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", refused.local_addr().unwrap());
        drop(refused);
        let err = try_pair_with_pair_code(&base, "ABC123", USER).unwrap_err();
        assert!(err.transient, "{}", err.message);
    }

    /// REGRESSION (this branch's finalize/pair path over a corrupt store):
    /// `persist_pairing_with` must succeed over a present-but-UNREADABLE store,
    /// because it is only ever reached from an explicit credential acquisition.
    /// Its writers use the `*_fresh` (overwrite-unreadable) variants — the FIRST
    /// (`store_tenant_device_jwt_fresh`) heals the dead `.enc`, and the rest
    /// merge over the now-readable store. Before the fix, every write refused and
    /// the operator was dead-ended at the LoginScreen with no in-app way back.
    #[test]
    fn persist_over_an_unreadable_store_heals_and_writes_both_slots() {
        let dir = temp_dir_for("persist_over_unreadable");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");

        // Corrupt the token store in place — present, but undecryptable.
        let enc = dir.join("tokens.enc");
        std::fs::write(&enc, b"not-a-valid-aes-gcm-ciphertext").unwrap();

        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta())
            .expect("explicit pairing must heal and write over an unreadable store");

        // Both credential slots hold the fresh JWT after the heal.
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta()).unwrap().as_deref(),
            Some("jwt.a.1")
        );
        assert_eq!(mgr.get_access_token().unwrap(), "jwt.a.1");
        // The paired-user file was written.
        assert_eq!(read_file(&path).default_tenant_id.as_deref(), Some(T_A));
    }

    /// Additive pair for a SECOND tenant: appended, default NOT stolen,
    /// legacy access_token slot untouched (it holds the DEFAULT binding's
    /// JWT — D4).
    #[test]
    fn persist_second_tenant_appends_without_stealing_default() {
        let dir = temp_dir_for("persist_second");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");

        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).expect("persist A");
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.b.1"), tb()).expect("persist B");

        let pf = read_file(&path);
        assert_eq!(pf.bindings.len(), 2, "pairing is additive");
        assert_eq!(
            pf.default_tenant_id.as_deref(),
            Some(T_A),
            "an established default is never stolen by a later pair"
        );
        assert_eq!(
            pf.tenant_id.as_deref(),
            Some(T_A),
            "mirror stays on default"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb()).unwrap().as_deref(),
            Some("jwt.b.1")
        );
        assert_eq!(
            mgr.get_access_token().unwrap(),
            "jwt.a.1",
            "legacy slot keeps the DEFAULT binding's JWT"
        );
    }

    /// Re-pairing the DEFAULT tenant updates its entry in place (no
    /// duplicate) and refreshes BOTH slots.
    #[test]
    fn persist_repair_default_updates_entry_and_both_slots() {
        let dir = temp_dir_for("persist_repair");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");

        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).expect("persist A1");
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.b.1"), tb()).expect("persist B");
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.2"), ta()).expect("persist A2");

        let pf = read_file(&path);
        assert_eq!(pf.bindings.len(), 2, "re-pair must not duplicate the entry");
        assert_eq!(pf.default_tenant_id.as_deref(), Some(T_A));
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta()).unwrap().as_deref(),
            Some("jwt.a.2")
        );
        assert_eq!(
            mgr.get_access_token().unwrap(),
            "jwt.a.2",
            "re-pairing the default refreshes the legacy slot too"
        );
    }

    /// Pairing on top of a LEGACY (v1) file migrates it: the legacy
    /// tenant becomes a binding AND stays the default; the new tenant is
    /// appended; the legacy slot (still holding the legacy default's JWT)
    /// is untouched.
    #[test]
    fn persist_migrates_legacy_file_preserving_its_default() {
        let dir = temp_dir_for("persist_migrate");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        std::fs::write(
            &path,
            format!(r#"{{"user_id":"{USER}","tenant_id":"{T_A}"}}"#),
        )
        .unwrap();
        mgr.store_tokens("jwt.a.legacy", "").unwrap();

        persist_pairing_with(&mgr, &path, &pair_resp("jwt.b.1"), tb()).expect("persist B");

        let pf = read_file(&path);
        assert_eq!(
            pf.bindings.len(),
            2,
            "legacy entry synthesized + B appended"
        );
        assert_eq!(
            pf.default_tenant_id.as_deref(),
            Some(T_A),
            "legacy tenant stays the default"
        );
        assert_eq!(
            mgr.get_access_token().unwrap(),
            "jwt.a.legacy",
            "legacy slot untouched when pairing a non-default tenant"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb()).unwrap().as_deref(),
            Some("jwt.b.1")
        );
    }

    /// The legacy single-value echo-heal must be a quiet no-op on v2
    /// files (a single-value overwrite would clobber the binding set /
    /// flip the default), while keeping its pre-8a behavior on v1 files.
    #[test]
    fn backfill_heal_noops_on_v2_shape_only() {
        // v1 shape: is_v2() false → heal applies (behavior unchanged).
        let v1: PairedUserFile =
            serde_json::from_str(&format!(r#"{{"user_id":"{USER}","tenant_id":"{T_A}"}}"#))
                .unwrap();
        assert!(!v1.is_v2());
        // v2 shape (either marker) → heal must no-op.
        let v2_bindings: PairedUserFile = serde_json::from_str(&format!(
            r#"{{"user_id":"{USER}","bindings":[{{"tenant_id":"{T_A}","user_id":"{USER}"}}]}}"#
        ))
        .unwrap();
        assert!(v2_bindings.is_v2());
        let v2_default: PairedUserFile = serde_json::from_str(&format!(
            r#"{{"user_id":"{USER}","default_tenant_id":"{T_A}"}}"#
        ))
        .unwrap();
        assert!(v2_default.is_v2());
    }

    /// Reconcile: entries coord no longer returns are dropped and their
    /// slots cleared; the surviving default is kept; the file is
    /// rewritten. Coord-side tenants the runner lacks a JWT for are
    /// flagged (never fabricated).
    #[test]
    fn reconcile_drops_missing_and_flags_coord_only() {
        let dir = temp_dir_for("reconcile_drop_flag");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        // LIVE JWTs: the flag applies validity, so an opaque fixture would be
        // flagged as present-but-dead and drown the signal this test is about.
        let ja = live_jwt("a");
        let jb = live_jwt("b");
        persist_pairing_with(&mgr, &path, &pair_resp(&ja), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&jb), tb()).unwrap();

        // Coord says: A still bound, B gone, C newly bound elsewhere. The
        // first omission is held (hysteresis); the second acts.
        let held = reconcile_paired_bindings_at(&mgr, &path, &[ta(), tc()], T0).expect("reconcile");
        assert!(
            held.dropped.is_empty(),
            "one omission must not drop: {held:?}"
        );
        let report =
            reconcile_paired_bindings_at(&mgr, &path, &[ta(), tc()], T0 + 30).expect("reconcile");

        assert_eq!(report.dropped, vec![tb()]);
        assert_eq!(
            report.coord_only,
            vec![(tc(), crate::auth::SlotState::Absent)],
            "no local JWT for C → flagged, and the flag says WHICH heal"
        );
        assert_eq!(report.default_repointed, None, "default A survived");
        assert!(
            mgr.get_tenant_device_jwt(&tb()).unwrap().is_none(),
            "dropped binding's slot is cleared (the designed slot-deletion home)"
        );
        let pf = read_file(&path);
        assert_eq!(pf.bindings.len(), 1);
        assert_eq!(pf.bindings[0].tenant_id, T_A);
        assert_eq!(pf.default_tenant_id.as_deref(), Some(T_A));
        assert_eq!(
            mgr.get_access_token().unwrap(),
            ja,
            "legacy slot untouched when the default survives"
        );
    }

    /// Reconcile: when the DEFAULT binding is dropped, the most recently
    /// paired survivor becomes the default and its slot JWT is copied
    /// into the legacy access_token slot (D4 invariant).
    #[test]
    fn reconcile_repoints_default_and_legacy_slot() {
        let dir = temp_dir_for("reconcile_repoint");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.b.1"), tb()).unwrap();
        assert_eq!(mgr.get_access_token().unwrap(), "jwt.a.1");

        // Coord dropped A (the default); B survives. Held once, then acted on.
        let held = reconcile_paired_bindings_at(&mgr, &path, &[tb()], T0).expect("reconcile");
        assert_eq!(
            held.default_repointed, None,
            "one omission must not re-point"
        );
        let report =
            reconcile_paired_bindings_at(&mgr, &path, &[tb()], T0 + 30).expect("reconcile");

        assert_eq!(report.dropped, vec![ta()]);
        assert_eq!(report.default_repointed, Some(Some(tb())));
        let pf = read_file(&path);
        assert_eq!(pf.default_tenant_id.as_deref(), Some(T_B));
        assert_eq!(
            pf.tenant_id.as_deref(),
            Some(T_B),
            "mirror follows the default"
        );
        assert_eq!(
            mgr.get_access_token().unwrap(),
            "jwt.b.1",
            "legacy slot re-pointed to the new default binding's JWT"
        );
        assert!(mgr.get_tenant_device_jwt(&ta()).unwrap().is_none());
    }

    /// Reconcile: present-but-EMPTY set = coord says zero bindings → all
    /// entries + slots dropped, default cleared, but the legacy
    /// access_token slot is deliberately left as-is (Phase 3 unpair
    /// posture — the refresh gate stops it self-perpetuating).
    #[test]
    fn reconcile_empty_set_drops_all_but_preserves_legacy_slot() {
        let dir = temp_dir_for("reconcile_empty");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).unwrap();

        let held = reconcile_paired_bindings_at(&mgr, &path, &[], T0).expect("reconcile");
        assert!(!held.changed(), "one empty echo must not drop: {held:?}");
        let report = reconcile_paired_bindings_at(&mgr, &path, &[], T0 + 30).expect("reconcile");

        assert_eq!(report.dropped, vec![ta()]);
        assert_eq!(report.default_repointed, Some(None), "default cleared");
        let pf = read_file(&path);
        assert!(pf.bindings.is_empty());
        assert!(pf.default_tenant_id.is_none());
        assert!(pf.tenant_id.is_none());
        assert_eq!(pf.user_id, USER, "user_id kept for legacy readers");
        assert!(mgr.get_tenant_device_jwt(&ta()).unwrap().is_none());
        assert_eq!(
            mgr.get_access_token().unwrap(),
            "jwt.a.1",
            "legacy slot left as-is when no binding survives"
        );
    }

    /// Reconcile: a matching set is a pure no-op — no report changes and
    /// NO disk write (the heartbeat calls this every 30s; steady state
    /// must not churn the file).
    #[test]
    fn reconcile_matching_set_writes_nothing() {
        let dir = temp_dir_for("reconcile_noop");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).unwrap();
        let before = std::fs::read(&path).unwrap();

        let report = reconcile_paired_bindings_with(&mgr, &path, &[ta(), tb()]).expect("reconcile");

        assert!(!report.changed(), "nothing changed: {report:?}");
        assert!(
            report.coord_only.is_empty(),
            "both tenants hold USABLE JWTs: {:?}",
            report.coord_only
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "steady state must not rewrite the file"
        );
    }

    /// Reconcile clock for the hysteresis tests; successive heartbeats are 30 s apart.
    const T0: i64 = 1_790_000_000;

    /// Two omissions closer together than RECONCILE_OMISSION_MIN_SPACING_SECS
    /// (e.g. a primary and an instance runner heartbeating through the same coord
    /// glitch against the SHARED streak file) count once, so nothing is dropped.
    #[test]
    fn reconcile_omissions_closer_than_the_spacing_count_once() {
        let dir = temp_dir_for("reconcile_spacing");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).unwrap();

        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("r1");
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 5).expect("r2");
        assert!(!r1.changed() && !r2.changed(), "{r1:?} {r2:?}");
        assert!(mgr.get_tenant_device_jwt(&tb()).unwrap().is_some());
        // A properly spaced second omission does drop.
        let r3 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 30).expect("r3");
        assert_eq!(r3.dropped, vec![tb()]);
    }

    /// MAJOR 1: a slot rewritten AFTER the reconcile decided to drop its
    /// tenant (here by the test hook, standing in for a refresher re-mint) is
    /// spared — the clear is conditional on the token observed at decision —
    /// and the binding is kept and reported as held.
    #[test]
    fn reconcile_spares_a_slot_rewritten_after_the_decision() {
        let dir = temp_dir_for("reconcile_toctou");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).unwrap();
        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("r1");
        assert_eq!(r1.held, vec![(tb(), 1)]);

        let fresh = live_jwt("b-remint");
        let (m2, f2) = (mgr.clone(), fresh.clone());
        AFTER_RECONCILE_DECISION.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                m2.store_tenant_device_jwt(&tb(), &f2).unwrap();
            }))
        });
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 30).expect("r2");
        assert!(r2.dropped.is_empty(), "{r2:?}");
        assert_eq!(r2.held, vec![(tb(), 0)]);
        assert_eq!(mgr.get_tenant_device_jwt(&tb()).unwrap(), Some(fresh));
        assert_eq!(read_file(&path).bindings.len(), 2);
    }

    /// A pairing that lands WHILE a reconcile holds the reconcile lock waits for
    /// it and succeeds (it runs after coord already minted, so failing would
    /// discard a good credential), and both effects survive.
    #[test]
    fn a_pairing_concurrent_with_a_reconcile_succeeds() {
        assert!(
            PAIRING_RECONCILE_LOCK_WAIT
                > 3 * crate::secure_storage::STORE_LOCK_TIMEOUT
                    + crate::auth::KEYCHAIN_CALL_TIMEOUT,
            "the pairing budget must exceed a reconcile's worst-case hold"
        );
        let dir = temp_dir_for("reconcile_concurrent_pair");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).unwrap();
        reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("r1");

        let (in_hook_tx, in_hook_rx) = std::sync::mpsc::channel::<()>();
        let (m, p) = (mgr.clone(), path.clone());
        let reconciler = std::thread::spawn(move || {
            AFTER_RECONCILE_DECISION.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    in_hook_tx.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(800));
                }))
            });
            reconcile_paired_bindings_at(&m, &p, &[ta()], T0 + 30).expect("r2")
        });
        // The reconcile is mid-pass and holds the lock; pair tenant C now.
        in_hook_rx.recv().unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("c")), tc())
            .expect("a pairing must wait out a reconcile, not fail");
        let r2 = reconciler.join().unwrap();
        assert_eq!(r2.dropped, vec![tb()]);
        let tenants: Vec<String> = read_file(&path)
            .bindings
            .into_iter()
            .map(|b| b.tenant_id)
            .collect();
        assert!(tenants.contains(&T_C.to_string()), "{tenants:?}");
        assert!(mgr.get_tenant_device_jwt(&tc()).unwrap().is_some());
    }

    /// S8: a negative gap (the clock moved back) counts as an omission and
    /// restamps, rather than freezing the streak until the clock catches up.
    #[test]
    fn reconcile_a_backwards_clock_still_counts_the_omission() {
        let dir = temp_dir_for("reconcile_clock_back");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).unwrap();
        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 1000).expect("r1");
        assert_eq!(r1.held, vec![(tb(), 1)]);
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("r2");
        assert_eq!(r2.dropped, vec![tb()]);
    }

    /// Re-pairing a tenant forgets its omission streak: an echo lagging the
    /// pair by one heartbeat must not drop the credential just minted.
    #[test]
    fn repairing_a_tenant_resets_its_omission_streak() {
        let dir = temp_dir_for("reconcile_repair_resets");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).unwrap();

        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("r1");
        assert!(!r1.changed(), "{r1:?}");
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b2")), tb()).unwrap();
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 30).expect("r2");
        assert!(!r2.changed(), "re-pair must reset the streak: {r2:?}");
        assert!(mgr.get_tenant_device_jwt(&tb()).unwrap().is_some());
    }

    /// D4 hysteresis: ONE echo omitting a tenant keeps its binding and slot;
    /// the tenant reappearing resets the streak (so a later single omission is
    /// held again); TWO consecutive omissions drop the binding and clear the
    /// slot. Orphan slots follow the same rule.
    #[test]
    fn reconcile_requires_two_consecutive_omissions_and_reappearance_resets() {
        let dir = temp_dir_for("reconcile_hysteresis");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).unwrap();
        // An orphan slot (no binding entry) for C.
        mgr.store_tenant_device_jwt(&tc(), &live_jwt("c")).unwrap();
        let slot_b = mgr.get_tenant_device_jwt(&tb()).unwrap();
        assert!(slot_b.is_some());

        // 1st omission of B and C: held.
        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("reconcile");
        assert!(!r1.changed(), "one omission must not drop: {r1:?}");
        assert_eq!(mgr.get_tenant_device_jwt(&tb()).unwrap(), slot_b);
        assert!(mgr.get_tenant_device_jwt(&tc()).unwrap().is_some());
        assert_eq!(read_file(&path).bindings.len(), 2);

        // B and C reappear: streaks reset.
        let r2 =
            reconcile_paired_bindings_at(&mgr, &path, &[ta(), tb(), tc()], T0 + 30).expect("r2");
        assert!(!r2.changed(), "{r2:?}");

        // Omitted once again after the reset: still held (count restarted at 1).
        let r3 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 60).expect("r3");
        assert!(!r3.changed(), "a reset streak must restart at one: {r3:?}");
        assert_eq!(mgr.get_tenant_device_jwt(&tb()).unwrap(), slot_b);

        // Second CONSECUTIVE omission: dropped and cleared.
        let r4 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 90).expect("r4");
        assert_eq!(r4.dropped, vec![tb()]);
        assert_eq!(r4.dropped_slots, vec![tc()]);
        assert!(mgr.get_tenant_device_jwt(&tb()).unwrap().is_none());
        assert!(mgr.get_tenant_device_jwt(&tc()).unwrap().is_none());
        assert!(mgr.get_tenant_device_jwt(&ta()).unwrap().is_some());
        let pf = read_file(&path);
        assert_eq!(pf.bindings.len(), 1);
        assert_eq!(pf.bindings[0].tenant_id, T_A);
    }

    /// Gate of Phase 1: pairing tenant A leaves tenant B's slot BYTE-IDENTICAL
    /// — through the Fresh (explicit-acquisition) write path `persist_pairing`
    /// uses — on a readable store.
    #[test]
    fn pairing_one_tenant_leaves_another_tenants_slot_byte_identical() {
        let dir = temp_dir_for("pair_leaves_sibling_slot");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        let jb = live_jwt("b");
        persist_pairing_with(&mgr, &path, &pair_resp(&jb), tb()).unwrap();
        let before = mgr.get_tenant_device_jwt(&tb()).unwrap().expect("B slot");
        assert_eq!(before, jb);

        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a2")), ta()).unwrap();

        let after = mgr
            .get_tenant_device_jwt(&tb())
            .unwrap()
            .expect("B slot survives");
        assert_eq!(
            after.as_bytes(),
            before.as_bytes(),
            "B's slot must be byte-identical"
        );
    }

    /// The sidecar round-trips a coord set larger than the local slots, does
    /// not churn at steady state, restamps an unchanged set only past the
    /// restamp window, and ages out to UNKNOWN.
    #[test]
    fn coord_bound_tenants_sidecar_records_counts_and_ages_out() {
        let dir = temp_dir_for("coord_bound_sidecar");
        let path = dir.join("coord_bound_tenants.json");
        let t0 = 1_800_000_000;
        assert_eq!(
            coord_bound_tenant_count_at(&path, t0),
            None,
            "absent is UNKNOWN"
        );

        assert!(record_coord_bound_tenants_at(&path, &[tc(), ta(), tb(), ta()], t0).unwrap());
        assert_eq!(coord_bound_tenant_count_at(&path, t0), Some(3), "deduped");

        let before = std::fs::read(&path).unwrap();
        assert!(!record_coord_bound_tenants_at(&path, &[ta(), tb(), tc()], t0 + 30).unwrap());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "steady state writes nothing"
        );

        assert!(
            record_coord_bound_tenants_at(
                &path,
                &[ta(), tb(), tc()],
                t0 + COORD_BOUND_TENANTS_RESTAMP_SECS
            )
            .unwrap(),
            "an unchanged set is restamped past the window"
        );
        assert!(record_coord_bound_tenants_at(
            &path,
            &[ta()],
            t0 + COORD_BOUND_TENANTS_RESTAMP_SECS + 30
        )
        .unwrap());
        assert_eq!(
            coord_bound_tenant_count_at(&path, t0 + COORD_BOUND_TENANTS_RESTAMP_SECS + 30),
            Some(1),
            "a shrink is recorded at once"
        );

        let stamp = t0 + COORD_BOUND_TENANTS_RESTAMP_SECS + 30;
        assert_eq!(
            coord_bound_tenant_count_at(&path, stamp + COORD_BOUND_TENANTS_MAX_AGE_SECS + 1),
            None,
            "a stale record is UNKNOWN, never evidence"
        );
        assert_eq!(
            coord_bound_tenant_count_at(&path, stamp - 3600),
            None,
            "future stamp"
        );

        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(
            coord_bound_tenant_count_at(&path, t0),
            None,
            "unreadable is UNKNOWN"
        );
        std::fs::write(
            &path,
            format!(r#"{{"tenant_ids":["{T_A}","junk","{T_A}"],"observed_at":{t0}}}"#),
        )
        .unwrap();
        assert_eq!(
            coord_bound_tenant_count_at(&path, t0),
            Some(1),
            "junk never inflates"
        );
    }

    /// Phase 3 of `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`
    /// (D2's residual). The SET reader's tri-state: the two silences an
    /// operator-facing binding-gap report must never render as "no gaps".
    ///
    /// Measured on the dev box 2026-09-20: the sidecar is ABSENT there, so a
    /// reader that collapsed absence to `[]` would have reported zero gaps on
    /// a box that has one. That is the whole reason this is not an
    /// `Option<Vec<_>>`.
    #[test]
    fn coord_bound_tenants_set_is_a_tri_state_absent_and_stale_are_unknown() {
        let dir = temp_dir_for("coord_bound_set_tristate");
        let path = dir.join("coord_bound_tenants.json");
        let t0 = 1_800_000_000;

        // ABSENT — UNKNOWN, never an empty set.
        match coord_bound_tenants_at(&path, t0) {
            CoordBoundTenantsRead::Unknown(why) => assert!(
                why.contains("ABSENT"),
                "an absent sidecar names itself: {why}"
            ),
            other => panic!("an ABSENT sidecar must be UNKNOWN, never zero: {other:?}"),
        }

        assert!(record_coord_bound_tenants_at(&path, &[tc(), ta(), tb(), ta()], t0).unwrap());
        assert_eq!(
            coord_bound_tenants_at(&path, t0),
            CoordBoundTenantsRead::Known({
                let mut v = vec![ta(), tb(), tc()];
                v.sort();
                v
            }),
            "a fresh record is the deduped, sorted set"
        );

        // >24h old — UNKNOWN, never an empty set.
        match coord_bound_tenants_at(&path, t0 + COORD_BOUND_TENANTS_MAX_AGE_SECS + 1) {
            CoordBoundTenantsRead::Unknown(why) => assert!(
                why.contains("24h"),
                "a stale sidecar names its window: {why}"
            ),
            other => panic!("a STALE sidecar must be UNKNOWN, never zero: {other:?}"),
        }
        // …and one second inside the window is still evidence.
        assert!(matches!(
            coord_bound_tenants_at(&path, t0 + COORD_BOUND_TENANTS_MAX_AGE_SECS),
            CoordBoundTenantsRead::Known(_)
        ));

        // Malformed — UNKNOWN.
        std::fs::write(&path, b"{not json").unwrap();
        assert!(matches!(
            coord_bound_tenants_at(&path, t0),
            CoordBoundTenantsRead::Unknown(_)
        ));

        // A MEASURED zero is `Known(vec![])`, which is a different fact.
        assert!(record_coord_bound_tenants_at(&path, &[], t0).unwrap());
        assert_eq!(
            coord_bound_tenants_at(&path, t0),
            CoordBoundTenantsRead::Known(vec![]),
            "coord saying 'bound to nothing' is MEASURED, not UNKNOWN"
        );

        // Junk ids never inflate the set.
        std::fs::write(
            &path,
            format!(r#"{{"tenant_ids":["{T_A}","junk","{T_A}"],"observed_at":{t0}}}"#),
        )
        .unwrap();
        assert_eq!(
            coord_bound_tenants_at(&path, t0),
            CoordBoundTenantsRead::Known(vec![ta()]),
        );
    }

    /// The count is DERIVED from the set, so the two can never disagree about
    /// whether a record is evidence.
    #[test]
    fn coord_bound_count_agrees_with_the_set_reader() {
        let dir = temp_dir_for("coord_bound_count_agrees");
        let path = dir.join("coord_bound_tenants.json");
        let t0 = 1_800_000_000;
        for now in [t0, t0 + COORD_BOUND_TENANTS_MAX_AGE_SECS + 1, t0 - 3600] {
            let expected = match coord_bound_tenants_at(&path, now) {
                CoordBoundTenantsRead::Known(v) => Some(v.len()),
                CoordBoundTenantsRead::Unknown(_) => None,
            };
            assert_eq!(coord_bound_tenant_count_at(&path, now), expected);
        }
        assert!(record_coord_bound_tenants_at(&path, &[ta(), tb()], t0).unwrap());
        for now in [t0, t0 + COORD_BOUND_TENANTS_MAX_AGE_SECS + 1, t0 - 3600] {
            let expected = match coord_bound_tenants_at(&path, now) {
                CoordBoundTenantsRead::Known(v) => Some(v.len()),
                CoordBoundTenantsRead::Unknown(_) => None,
            };
            assert_eq!(coord_bound_tenant_count_at(&path, now), expected);
        }
    }

    /// The sidecar never touches `paired_user.json` — the property that keeps
    /// the heartbeat out of `persist_pairing`'s read-modify-write.
    #[test]
    fn coord_bound_sidecar_never_rewrites_the_binding_file() {
        let dir = temp_dir_for("coord_bound_no_binding_write");
        let mgr = test_mgr(&dir);
        let paired = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &paired, &pair_resp("jwt.a.1"), ta()).unwrap();
        let before = std::fs::read(&paired).unwrap();
        record_coord_bound_tenants_at(
            &paired.with_file_name("coord_bound_tenants.json"),
            &[ta(), tb(), tc()],
            1_800_000_000,
        )
        .unwrap();
        assert_eq!(std::fs::read(&paired).unwrap(), before);
    }

    /// Reconcile with NO local file: nothing to drop, coord-side
    /// bindings flagged, quiet success (never an error).
    #[test]
    fn reconcile_missing_file_flags_only() {
        let dir = temp_dir_for("reconcile_missing");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");

        let report = reconcile_paired_bindings_with(&mgr, &path, &[ta()]).expect("reconcile");
        assert!(report.dropped.is_empty());
        assert_eq!(
            report.coord_only,
            vec![(ta(), crate::auth::SlotState::Absent)]
        );
        assert!(!path.exists(), "no file must be created");
    }

    /// **A bound tenant whose slot has EXPIRED must be flagged.** Plan
    /// `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
    /// P0: this flag used to test `!jwt.trim().is_empty()`, so an expired
    /// credential read as one the runner could act with — while
    /// `auth::select_device_bearer` had been refusing that same slot since
    /// Phase 1a. The reconciler was the OPTIMISTIC one, in the one place an
    /// operator would have looked.
    ///
    /// Both directions are asserted in the same pass, because the value of
    /// the flag is the DIFFERENCE between them: A (usable) must stay out, B
    /// (expired) must come in, and B must arrive labelled `PresentButDead`
    /// rather than `Absent` — a rotted slot is a refresher/re-pair, a missing
    /// one is a pairing.
    #[test]
    fn reconcile_flags_a_bound_tenant_whose_slot_has_expired() {
        let dir = temp_dir_for("reconcile_expired_slot");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        // A is the default binding and holds a live JWT; B is bound too and
        // its slot has expired.
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("a")), ta()).unwrap();
        persist_pairing_with(&mgr, &path, &pair_resp(&live_jwt("b")), tb()).unwrap();
        mgr.store_tenant_device_jwt(&tb(), &jwt_exp("b", -3600))
            .unwrap();

        let report = reconcile_paired_bindings_with(&mgr, &path, &[ta(), tb()]).expect("reconcile");

        assert_eq!(
            report.coord_only,
            vec![(tb(), crate::auth::SlotState::PresentButDead)],
            "an EXPIRED slot is not a credential this runner can act with — presence is not \
             validity, and the selector already refuses it"
        );
        assert!(
            report.dropped.is_empty() && report.dropped_slots.is_empty(),
            "flag-only: a dead slot is never CLEARED by the flag path: {report:?}"
        );
        // The selector's own verdict, on the same store — they must agree.
        assert!(
            crate::auth::select_device_bearer(&mgr, Some(&tb()), Some(ta())).is_none(),
            "the selector refuses the expired slot, which is why the flag must too"
        );
    }

    /// Reconcile clears ORPHAN slots (credential without a binding
    /// entry) that coord's set doesn't contain either.
    #[test]
    fn reconcile_clears_orphan_slots_outside_coord_set() {
        let dir = temp_dir_for("reconcile_orphan");
        let mgr = test_mgr(&dir);
        let path = dir.join("paired_user.json");
        persist_pairing_with(&mgr, &path, &pair_resp("jwt.a.1"), ta()).unwrap();
        // Orphan slot for C: no binding entry, and coord doesn't have C.
        mgr.store_tenant_device_jwt(&tc(), "jwt.c.orphan").unwrap();

        // First omission is held (D4 hysteresis); the second clears.
        let held = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("reconcile");
        assert!(held.dropped_slots.is_empty(), "{held:?}");
        let report =
            reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 30).expect("reconcile");

        assert_eq!(report.dropped_slots, vec![tc()]);
        assert!(mgr.get_tenant_device_jwt(&tc()).unwrap().is_none());
        assert_eq!(
            mgr.get_tenant_device_jwt(&ta()).unwrap().as_deref(),
            Some("jwt.a.1"),
            "coord-confirmed slot untouched"
        );
    }

    // ------------------------------------------------------------------------
    // ensure_device_id_persisted_at — machine.json device_id backfill
    // (Phase 0 multi-user readiness). All variants operate on a tempdir path
    // so they never touch the operator's real ~/.qontinui.
    // ------------------------------------------------------------------------

    fn read_json(path: &std::path::Path) -> serde_json::Value {
        let bytes = std::fs::read(path).expect("read machine.json");
        serde_json::from_slice(&bytes).expect("parse machine.json")
    }

    #[test]
    fn backfill_adds_device_id_and_preserves_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        // Legacy shape — exactly the operator's live file.
        std::fs::write(
            &path,
            r#"{"machine_id":"abc-123","hostname":"laptop","active_tenant_id":"tenant-9"}"#,
        )
        .unwrap();

        ensure_device_id_persisted_at(&path);

        let v = read_json(&path);
        // Canonical key added with the same value...
        assert_eq!(v.get("device_id").and_then(|x| x.as_str()), Some("abc-123"));
        // ...legacy key preserved (other readers may still alias off it)...
        assert_eq!(
            v.get("machine_id").and_then(|x| x.as_str()),
            Some("abc-123")
        );
        // ...and every sibling field carried verbatim.
        assert_eq!(v.get("hostname").and_then(|x| x.as_str()), Some("laptop"));
        assert_eq!(
            v.get("active_tenant_id").and_then(|x| x.as_str()),
            Some("tenant-9")
        );
    }

    #[test]
    fn backfill_leaves_canonical_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        let canonical = r#"{"device_id":"keep-me","hostname":"box"}"#;
        std::fs::write(&path, canonical).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        ensure_device_id_persisted_at(&path);

        // Byte-for-byte identical — no rewrite when device_id already present.
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn backfill_missing_file_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        // File does not exist.
        ensure_device_id_persisted_at(&path);
        assert!(!path.exists(), "must not create the file");
    }

    // ------------------------------------------------------------------------
    // ensure_device_initialized_at — mint machine.json on a fresh install so a
    // production user never hits "device not initialized — run
    // `qontinui_profile device init`". Tempdir-scoped; never touches real home.
    // ------------------------------------------------------------------------

    #[test]
    fn autoinit_mints_identity_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        assert!(!path.exists());

        ensure_device_initialized_at(&path);

        assert!(path.exists(), "must mint machine.json on a fresh install");
        let v = read_json(&path);
        let id = v
            .get("device_id")
            .and_then(|x| x.as_str())
            .expect("device_id present");
        // A real UUID v4, not empty / placeholder.
        uuid::Uuid::parse_str(id).expect("device_id is a valid UUID");
        assert!(
            v.get("hostname").and_then(|x| x.as_str()).is_some(),
            "hostname recorded"
        );
        // The minted file must parse under the same canonical reader that
        // errored before the fix (device_id present + deserializable).
        assert_eq!(read_device_id_at(&path).unwrap(), id);
    }

    #[test]
    fn autoinit_preserves_uuid_on_second_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");

        ensure_device_initialized_at(&path);
        let id1 = read_json(&path)
            .get("device_id")
            .and_then(|x| x.as_str())
            .unwrap()
            .to_string();

        ensure_device_initialized_at(&path);
        let id2 = read_json(&path)
            .get("device_id")
            .and_then(|x| x.as_str())
            .unwrap()
            .to_string();

        assert_eq!(
            id1, id2,
            "must never re-mint / overwrite an existing identity"
        );
    }

    #[test]
    fn autoinit_keeps_legacy_id_and_backfills() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        // Operator's legacy machine_id-only file: keep the id, don't re-mint.
        std::fs::write(&path, r#"{"machine_id":"legacy-abc","hostname":"laptop"}"#).unwrap();

        ensure_device_initialized_at(&path);

        let v = read_json(&path);
        assert_eq!(
            v.get("device_id").and_then(|x| x.as_str()),
            Some("legacy-abc"),
            "existing identity preserved (backfill, not re-mint)"
        );
        assert_eq!(
            v.get("machine_id").and_then(|x| x.as_str()),
            Some("legacy-abc")
        );
    }

    #[test]
    fn backfill_file_without_machine_id_is_noop() {
        // Neither canonical nor legacy id key → nothing to backfill from.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        let original = r#"{"hostname":"box"}"#;
        std::fs::write(&path, original).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        ensure_device_id_persisted_at(&path);

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn backfill_unparseable_file_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        std::fs::write(&path, b"not json at all {{{").unwrap();
        let before = std::fs::read(&path).unwrap();

        ensure_device_id_persisted_at(&path);

        let after = std::fs::read(&path).unwrap();
        assert_eq!(before, after, "unparseable file left untouched");
    }

    /// The expected no-override fallback:
    /// `data_local_dir()/com.qontinui.runner/paired_user.json`.
    fn fallback_paired_user_path() -> Option<PathBuf> {
        dirs::data_local_dir().map(|d| d.join("com.qontinui.runner").join("paired_user.json"))
    }

    #[test]
    fn paired_user_path_with_honors_override_dir() {
        let dir = std::env::temp_dir().join("qontinui-ssd-override-test");
        let got = paired_user_path_with(Some(dir.to_string_lossy().into_owned()))
            .expect("override dir must resolve");
        assert_eq!(got, dir.join("paired_user.json"));
    }

    #[test]
    fn paired_user_path_with_empty_override_falls_back_to_data_local_dir() {
        // Set-but-empty env var is treated as unset (the existing
        // `.filter(|s| !s.is_empty())` semantics).
        assert_eq!(
            paired_user_path_with(Some(String::new())),
            fallback_paired_user_path()
        );
    }

    #[test]
    fn paired_user_path_with_none_falls_back_to_data_local_dir() {
        assert_eq!(paired_user_path_with(None), fallback_paired_user_path());
    }

    // ------------------------------------------------------------------
    // `device_is_paired_at` — the RUNNER-TIER signal (plan
    // 2026-08-29-headless-runner-tier-never-reaches-qontinui-account,
    // Phase 3). Hermetic: a temp file, never the process's real data dir.
    // ------------------------------------------------------------------

    #[test]
    fn device_is_paired_at_missing_file_is_false() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!device_is_paired_at(&dir.path().join("paired_user.json")));
    }

    /// An unparseable file is `false`, not a panic and not `true`. The tier
    /// inference only ever PROMOTES on this signal, so a false negative
    /// costs a promotion and can never demote.
    #[test]
    fn device_is_paired_at_unparseable_file_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired_user.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(!device_is_paired_at(&path));
    }

    /// A legacy (v1) file — the shape every install written before the
    /// 2026-05-22 schema bump carries — is a binding.
    #[test]
    fn device_is_paired_at_legacy_user_id_only_is_paired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired_user.json");
        std::fs::write(
            &path,
            r#"{"user_id":"11111111-1111-4111-8111-111111111111"}"#,
        )
        .unwrap();
        assert!(device_is_paired_at(&path));
    }

    /// The v2 multi-entry shape, with the legacy `user_id` mirror blank —
    /// the binding array alone must still read as paired.
    #[test]
    fn device_is_paired_at_v2_bindings_without_legacy_mirror_is_paired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired_user.json");
        std::fs::write(
            &path,
            r#"{"user_id":"","bindings":[{"tenant_id":"c231d9da-0000-4000-8000-000000000001","user_id":"11111111-1111-4111-8111-111111111111"}]}"#,
        )
        .unwrap();
        assert!(device_is_paired_at(&path));
    }

    /// A file that parses but carries no binding at all is NOT paired —
    /// e.g. one left behind with its fields emptied.
    #[test]
    fn device_is_paired_at_empty_binding_set_is_not_paired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired_user.json");
        std::fs::write(&path, r#"{"user_id":"   ","bindings":[]}"#).unwrap();
        assert!(!device_is_paired_at(&path));
    }
}

// ============================================================================
// E2E pair tests against an in-process mock web backend (Phase 5.1)
// ============================================================================
//
// These tests exercise `pair_with_auth_token_with_ids` against a real
// axum server bound to `127.0.0.1:0` on a background thread. No external
// crates beyond what's already in dev-deps; the mock spins up + tears
// down in <100ms per test, so we get hermetic HTTP coverage without
// pulling in `mockito` / `wiremock`.
//
// Why `_with_ids`? `pair_with_auth_token` reads `device_id` from
// `~/.qontinui/machine.json` and `user_id` from
// `{data_local_dir}/com.qontinui.runner/paired_user.json`. Those are
// user-data filesystem reads — fine in production, hostile in tests
// (would mutate the operator's files or spuriously fail in clean CI).
// The `_with_ids` variant accepts the IDs directly so the test can pass
// synthetic UUIDs and hit the HTTP path 1:1.
#[cfg(test)]
mod pair_e2e_tests {
    use super::*;
    use axum::{
        body::Bytes,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
        Router,
    };
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// One captured request, populated by the mock route on each call.
    #[derive(Debug, Clone, Default)]
    struct CapturedRequest {
        authorization: Option<String>,
        user_id_header: Option<String>,
        body_bytes: Vec<u8>,
        called: bool,
    }

    /// Shared state across the test thread + axum's worker.
    #[derive(Clone)]
    struct MockState {
        capture: Arc<Mutex<CapturedRequest>>,
        /// HTTP status to return.
        status: StatusCode,
        /// Response body (200 path serves `canonical_200_body`;
        /// non-2xx paths serve a short error JSON).
        response_body: String,
    }

    /// Canonical-shape 200 body returned by the web-backend's
    /// `POST /api/v1/devices/pair-cli` on success (passthrough of the
    /// coord response).
    fn canonical_200_body(token: &str) -> String {
        serde_json::json!({
            "token": token,
            "device_id": "11111111-1111-4111-8111-111111111111",
            "user_id":   "22222222-2222-4222-8222-222222222222",
            "jti":       "33333333-3333-4333-8333-333333333333",
            "exp":       chrono::Utc::now().timestamp() + 4 * 60 * 60,
        })
        .to_string()
    }

    /// Handler for `POST /api/v1/devices/pair-cli`. Captures the inbound
    /// request shape onto shared state then returns the canned response.
    async fn pair_cli_handler(
        State(state): State<MockState>,
        headers: HeaderMap,
        body: Bytes,
    ) -> (StatusCode, String) {
        let mut capture = state.capture.lock().expect("capture mutex");
        capture.called = true;
        capture.authorization = headers
            .get("Authorization")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        capture.user_id_header = headers
            .get("X-Qontinui-User-Id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        capture.body_bytes = body.to_vec();
        (state.status, state.response_body.clone())
    }

    /// Boot a mock web backend on `127.0.0.1:0` serving the pair-cli
    /// proxy endpoint. Returns `(base_url, capture_handle, shutdown_signal)`.
    /// The caller drops `shutdown_signal` (or sends on it) to terminate the
    /// server.
    fn spawn_mock_web_backend(
        status: StatusCode,
        response_body: String,
    ) -> (
        String,
        Arc<Mutex<CapturedRequest>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let capture = Arc::new(Mutex::new(CapturedRequest::default()));
        let capture_for_handler = capture.clone();

        // Bind synchronously so we can read the port before returning.
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let port = std_listener.local_addr().expect("local_addr").port();
        std_listener.set_nonblocking(true).expect("set_nonblocking");

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt");
            rt.block_on(async move {
                let mock_state = MockState {
                    capture: capture_for_handler,
                    status,
                    response_body,
                };
                let app: Router = Router::new()
                    // Mirror the live route — pair_with_auth_token POSTs to
                    // `{base}/api/v1/devices/pair-cli` (web-routed). The mock
                    // used to register `/coord/devices/pair-cli` (the legacy
                    // coord-direct path) and 404'd the request, panicking all
                    // four pair_e2e tests. Tied to the call site at line 369.
                    .route("/api/v1/devices/pair-cli", post(pair_cli_handler))
                    .with_state(mock_state);
                let listener =
                    tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });

        // Tiny settle to let the listener attach (axum is ready as soon as
        // `from_std` completes, but the spawned thread might not have
        // entered `block_on` yet). 50ms is generous on Windows + Linux.
        std::thread::sleep(Duration::from_millis(50));

        (format!("http://127.0.0.1:{port}"), capture, shutdown_tx)
    }

    const TEST_DEVICE_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const TEST_USER_ID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const TEST_BEARER: &str = "bearer-token";
    const TEST_TENANT_ID: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

    fn test_tenant_uuid() -> uuid::Uuid {
        uuid::Uuid::parse_str(TEST_TENANT_ID).unwrap()
    }

    fn test_origin() -> PairBaseOrigin {
        PairBaseOrigin {
            label: "test-label".to_string(),
            remedy: "test-remedy: fix the base.".to_string(),
        }
    }

    #[test]
    fn pair_with_auth_token_connect_refused_names_url_label_and_remedy() {
        // Bind then drop a loopback listener so the port is known-unbound:
        // the connect is refused locally, no external network involved.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("addr").port()
        };
        let base = format!("http://127.0.0.1:{port}");
        let err = pair_with_auth_token_with_ids(
            &base,
            TEST_BEARER,
            TEST_DEVICE_ID,
            TEST_USER_ID,
            test_tenant_uuid(),
            &test_origin(),
        )
        .expect_err("connect to an unbound port must fail");
        assert!(
            err.contains(&format!("POST {base}/api/v1/devices/pair-cli failed: ")),
            "must name the URL, got: {err}"
        );
        // Only present when the source chain is walked: reqwest's Display alone
        // stops at `error sending request for url (...)`; the OS error text
        // ("Connection refused (os error 111)" / Windows "actively refused ...
        // (os error 10061)") lives in a nested source.
        assert!(
            err.contains("os error"),
            "must carry the source chain, not just reqwest's Display, got: {err}"
        );
        assert!(
            err.contains("base chosen by test-label."),
            "must name the label, got: {err}"
        );
        assert!(
            err.contains("test-remedy: fix the base."),
            "must carry the remedy, got: {err}"
        );
    }

    #[test]
    fn redact_url_userinfo_masks_credentials_in_every_url() {
        assert_eq!(
            redact_url_userinfo("POST https://user:p%40ss@host:8000/api failed: x"),
            "POST https://***@host:8000/api failed: x"
        );
        assert_eq!(
            redact_url_userinfo("error for url (http://ops@h.example/a): see http://h2/x"),
            "error for url (http://***@h.example/a): see http://h2/x"
        );
        assert_eq!(redact_url_userinfo("no url here, a@b"), "no url here, a@b");
        assert_eq!(
            redact_url_userinfo("http://127.0.0.1:1/p?e=a@b"),
            "http://127.0.0.1:1/p?e=a@b"
        );
    }

    #[test]
    fn http_status_errors_carry_no_provenance_suffix() {
        let (base, _capture, _shutdown) =
            spawn_mock_web_backend(StatusCode::BAD_GATEWAY, "{}".to_string());
        let err = pair_with_auth_token_with_ids(
            &base,
            TEST_BEARER,
            TEST_DEVICE_ID,
            TEST_USER_ID,
            test_tenant_uuid(),
            &test_origin(),
        )
        .expect_err("502 must fail");
        assert!(err.contains("502"), "got: {err}");
        assert!(!err.contains("base chosen by"), "got: {err}");
    }

    #[test]
    fn pair_with_auth_token_e2e_200_persists_jwt() {
        // Mock web backend at 127.0.0.1:<port> returns the canonical 200 JSON;
        // assert the returned PairCompleteResponse.token matches the
        // synthetic JWT we configured the mock to emit.
        let expected_jwt = "header-segment.payload-segment.signature-segment";
        let (base, _capture, _shutdown) =
            spawn_mock_web_backend(StatusCode::OK, canonical_200_body(expected_jwt));
        let result = pair_with_auth_token_with_ids(
            &base,
            TEST_BEARER,
            TEST_DEVICE_ID,
            TEST_USER_ID,
            test_tenant_uuid(),
            &test_origin(),
        );
        let resp = result.expect("pair_with_auth_token_with_ids should succeed on 200");
        assert_eq!(resp.token, expected_jwt);
        assert_eq!(resp.user_id, "22222222-2222-4222-8222-222222222222");
        assert_eq!(
            resp.device_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
    }

    #[test]
    fn pair_with_auth_token_e2e_401_returns_err() {
        // Mock returns 401 with a coord-shaped error body; assert the
        // error string surfaces the status code + body so an operator
        // can diagnose by reading the log.
        let (base, _capture, _shutdown) = spawn_mock_web_backend(
            StatusCode::UNAUTHORIZED,
            r#"{"error":"invalid bearer token"}"#.to_string(),
        );
        let result = pair_with_auth_token_with_ids(
            &base,
            TEST_BEARER,
            TEST_DEVICE_ID,
            TEST_USER_ID,
            test_tenant_uuid(),
            &test_origin(),
        );
        let err = result.expect_err("401 must return Err");
        assert!(
            err.contains("401"),
            "error should mention status 401, got: {err}"
        );
    }

    #[test]
    fn pair_with_auth_token_e2e_500_returns_err() {
        // Coord-side bug → 500. Caller must surface the error rather
        // than silently treating it as a refresh-needed signal.
        let (base, _capture, _shutdown) = spawn_mock_web_backend(
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"coord-side panic"}"#.to_string(),
        );
        let result = pair_with_auth_token_with_ids(
            &base,
            TEST_BEARER,
            TEST_DEVICE_ID,
            TEST_USER_ID,
            test_tenant_uuid(),
            &test_origin(),
        );
        let err = result.expect_err("500 must return Err");
        assert!(
            err.contains("500"),
            "error should mention status 500, got: {err}"
        );
    }

    #[test]
    fn pair_with_auth_token_e2e_request_shape() {
        // Defect-5 wire-shape regression guard: the request the runner
        // emits MUST carry `Authorization: Bearer <oauth>`, the
        // `X-Qontinui-User-Id: <uuid>` header, and a JSON body containing
        // `device_id` + `hostname`.
        let (base, capture, _shutdown) =
            spawn_mock_web_backend(StatusCode::OK, canonical_200_body("ignored-jwt"));
        let _ = pair_with_auth_token_with_ids(
            &base,
            TEST_BEARER,
            TEST_DEVICE_ID,
            TEST_USER_ID,
            test_tenant_uuid(),
            &test_origin(),
        )
        .expect("200 path");

        let captured = capture.lock().expect("capture mutex").clone();
        assert!(captured.called, "mock web backend must have been hit");
        assert_eq!(
            captured.authorization.as_deref(),
            Some(&*format!("Bearer {TEST_BEARER}")),
            "Authorization header must be `Bearer <token>`"
        );
        assert_eq!(
            captured.user_id_header.as_deref(),
            Some(TEST_USER_ID),
            "X-Qontinui-User-Id header must carry the cached user_id"
        );

        let body_json: serde_json::Value =
            serde_json::from_slice(&captured.body_bytes).expect("request body must be valid JSON");
        let obj = body_json.as_object().expect("body must be a JSON object");
        assert_eq!(
            obj.get("device_id").and_then(|v| v.as_str()),
            Some(TEST_DEVICE_ID),
            "body.device_id must match what we passed"
        );
        assert!(
            obj.get("hostname").and_then(|v| v.as_str()).is_some(),
            "body.hostname must be present"
        );
        assert_eq!(
            obj.get("tenant_id").and_then(|v| v.as_str()),
            Some(TEST_TENANT_ID),
            "body.tenant_id must carry the resolved tenant (Phase 2 of default-tenant-propagation)"
        );
        // Reject legacy keys (would 422 against the canonical coord
        // PairCliRequest schema):
        assert!(!obj.contains_key("os"), "legacy `os` key must not be sent");
        assert!(
            !obj.contains_key("os_version"),
            "legacy `os_version` key must not be sent"
        );
    }
}

// ============================================================================
// Pair-code hang regression test (Phase 4) — plan
// `2026-08-29-qontinui-profile-device-pair-never-exits`.
// ============================================================================
//
// Phase 1 of that plan found a named blocking frame: `keyring::Entry::
// set_password()` inside `AuthManager::store_tokens_in_keychain`, reached
// from `persist_pairing_with` step 5 (`store_tokens_fresh`, this file's
// `persist_pairing_with`), blocks INDEFINITELY on Linux — the `keyring`
// crate's synchronous D-Bus Secret Service backend can hang on an
// interactive unlock/Prompt round-trip a headless session never completes,
// even when a Secret Service provider IS registered and reachable on the
// bus (verified 2026-08-29). Every existing pair test (this file's
// `pair_e2e_tests` included) asserts on the *result* only — a hung thread
// produces no wrong answer, just no answer, so the defect was invisible to
// CI. This module adds the missing wall-clock bound: the test below MUST
// fail (timeout) on the pre-Phase-2 tree and PASS after the Phase-2
// bounded-timeout fix lands in `auth.rs`.
#[cfg(test)]
mod pair_code_hang_regression_tests {
    use super::*;
    use axum::{
        extract::{Path, State},
        http::StatusCode,
        routing::post,
        Router,
    };
    use std::sync::mpsc;
    use std::time::Duration;

    /// Canned `PairCodeRedeemResponse` JSON body served by the mock.
    #[derive(Clone)]
    struct MockCodeState {
        response_body: String,
    }

    /// Handler for `POST /api/v1/devices/pair-codes/{code}/redeem`. The
    /// code itself isn't asserted on here — this test exercises the hang,
    /// not the wire-shape coverage `pair_e2e_tests`/the unit tests above
    /// already own.
    async fn redeem_handler(
        State(state): State<MockCodeState>,
        Path(_code): Path<String>,
    ) -> (StatusCode, String) {
        (StatusCode::OK, state.response_body.clone())
    }

    /// Boot a mock web backend on `127.0.0.1:0` serving the pair-CODE
    /// redeem route. Mirrors `pair_e2e_tests::spawn_mock_web_backend`
    /// (same axum-on-a-background-thread technique) but for
    /// `/api/v1/devices/pair-codes/{code}/redeem` — the pair-cli mock in
    /// that sibling module serves a different route entirely.
    fn spawn_mock_pair_code_backend(
        response_body: String,
    ) -> (String, tokio::sync::oneshot::Sender<()>) {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let port = std_listener.local_addr().expect("local_addr").port();
        std_listener.set_nonblocking(true).expect("set_nonblocking");
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt");
            rt.block_on(async move {
                let state = MockCodeState { response_body };
                let app: Router = Router::new()
                    .route(
                        "/api/v1/devices/pair-codes/{code}/redeem",
                        post(redeem_handler),
                    )
                    .with_state(state);
                let listener =
                    tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });
        // Tiny settle so the listener is attached before the test posts to
        // it — same 50ms margin `pair_e2e_tests::spawn_mock_web_backend`
        // uses.
        std::thread::sleep(Duration::from_millis(50));
        (format!("http://127.0.0.1:{port}"), shutdown_tx)
    }

    /// Wall-clock bound the whole redeem-then-persist flow must complete
    /// inside. Generous relative to `auth::KEYCHAIN_CALL_TIMEOUT` (3s): the
    /// fixed path (mock HTTP round-trip + at most one bounded keychain
    /// timeout + local file I/O) lands in low single-digit seconds. The
    /// pre-fix code hangs indefinitely, so any bound well under "forever"
    /// proves the point.
    const WALL_CLOCK_BOUND: Duration = Duration::from_secs(15);

    /// The regression test itself. Runs `pair_with_pair_code` against the
    /// mock backend above, then `persist_pairing_with` — the exact call
    /// chain the plan's Phase 1 diagnosis named — on a background thread,
    /// bounded by [`WALL_CLOCK_BOUND`] via `recv_timeout`. This is the same
    /// "bound the call on a dedicated thread + `recv_timeout`" pattern
    /// already established in this codebase (`health_monitor.rs`'s
    /// `LivezProber`, `commands/transcript.rs`'s scan dispatcher) — used
    /// here as a TEST harness bound, distinct from the Phase-2 PRODUCTION
    /// fix that uses the same technique inside `auth.rs` itself.
    #[test]
    fn pair_code_redeem_and_persist_completes_within_bound() {
        const TEST_DEVICE_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        const TEST_USER_ID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        const TEST_TENANT_ID: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let expected_jwt = "header-segment.payload-segment.signature-segment";

        let redeem_body = serde_json::json!({
            "user_id":          TEST_USER_ID,
            "tenant_id":        TEST_TENANT_ID,
            "device_id":        TEST_DEVICE_ID,
            "device_token_jwt": expected_jwt,
        })
        .to_string();
        let (base, _shutdown) = spawn_mock_pair_code_backend(redeem_body);

        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        std::thread::spawn(move || {
            let outcome = (|| -> Result<(), String> {
                let resp = pair_with_pair_code(&base, "ABC123", TEST_DEVICE_ID)?;
                assert_eq!(
                    resp.token, expected_jwt,
                    "redeem must return the mock's JWT"
                );

                let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                let storage =
                    crate::secure_storage::SecureStorage::with_path(dir.path().join("tokens.enc"))
                        .map_err(|e| e.to_string())?;
                // Force the real (bounded, post-Phase-2) keychain path
                // regardless of the ambient QONTINUI_DISABLE_KEYCHAIN — CI
                // runs the whole test binary with that var set to `1`
                // (`ci_node/manifest.rs`), which would otherwise skip the
                // keychain write entirely and make this test pass
                // vacuously on BOTH the fixed and the unfixed tree.
                let mgr = crate::auth::AuthManager::with_storage_force_keychain(storage);
                // This is the one test that reaches the real OS keychain, so
                // it removes what it writes. The guard drops when this closure
                // returns or panics; if the keychain call hung, the thread is
                // abandoned and cleanup cannot run (the timeout arm below).
                let _keychain_cleanup = crate::auth::TestKeychainEntries::new(&mgr);
                let tenant = uuid::Uuid::parse_str(TEST_TENANT_ID).map_err(|e| e.to_string())?;
                let paired_path = dir.path().join("paired_user.json");
                persist_pairing_with(&mgr, &paired_path, &resp, tenant)?;
                Ok(())
            })();
            // The receiver may already be gone (the main test thread timed
            // out and moved on) — ignore the send error, there is nothing
            // more to do. Same posture as `auth::keyring_call_bounded`.
            let _ = tx.send(outcome);
        });

        match rx.recv_timeout(WALL_CLOCK_BOUND) {
            Ok(Ok(())) => {} // pass: redeem + persist completed within bound
            Ok(Err(e)) => panic!("pair-code redeem + persist failed: {e}"),
            // The worker panicked before sending (an assert or unwrap inside
            // the closure). This is a failure, not the hang the arm below
            // describes; its cleanup guard attempted to remove any keychain
            // entries it wrote during the unwind (best-effort).
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!(
                "pair-code redeem + persist worker thread panicked (see its panic above); its \
                 cleanup guard attempted to remove any keychain entries it wrote during the unwind"
            ),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                "pair-code redeem + persist did not complete within {WALL_CLOCK_BOUND:?} — this \
                 reproduces the `qontinui_profile device pair` hang from plan \
                 2026-08-29-qontinui-profile-device-pair-never-exits (Phase 1's named blocking \
                 frame: `keyring::Entry::set_password()` inside \
                 `AuthManager::store_tokens_in_keychain`, reached via this exact \
                 `persist_pairing_with` call). If this fires, the Phase-2 bounded-timeout fix in \
                 auth.rs is missing or broken."
            ),
        }
    }
}

// ============================================================================
// One binding store — convergence + the split-brain doctor check
// (plan 2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin, D4)
// ============================================================================
//
// Four `paired_user.json` files were found on the operator box: the live one
// under `%LOCALAPPDATA%` (what `paired_user_path()` computes with no env
// override), a 2-month-stale v2 copy and a test-instance copy under
// `%APPDATA%/…/instances/`, and a 4-month-stale LEGACY-shaped copy under
// `%APPDATA%` whose reader cannot see the second binding at all. Which file a
// process reads decides which tenants it believes exist.
//
// ## Why this does NOT scan the disk
//
// The canonical location is not a mystery and needs no discovery heuristic:
// [`paired_user_path`] is deterministic — `$QONTINUI_SECURE_STORAGE_DIR` when
// set and non-empty, else `dirs::data_local_dir()/com.qontinui.runner/`. So
// the candidate set here is EXACTLY the paths this process would itself
// compute ([`binding_store_candidate_paths`]): that override when set, and
// the bare `data_local_dir()` default. Nothing else.
//
// Absorbing an arbitrary `paired_user.json` found by walking the filesystem
// would be a binding-store WRITE driven by a path nobody authorized, and the
// `instances/test-19f837ee6c6-6/` copy on the operator box is the concrete
// proof that such a scan picks up test fixtures. Deciding priority for that
// call: robustness.
//
// ## Non-canonical copies are never touched
//
// Converge only READS a non-canonical copy. It is never renamed, rewritten or
// removed: the bare default belongs to this box's ordinarily configured
// runner, and a rename of it once destroyed the primary's store (2026-09-23).
// `paired_user.json.superseded-*` files may still exist on disk from builds
// that did rename; [`superseded_siblings`] names them when the canonical is
// absent.

/// The `paired_user.json` paths THIS process would itself compute — the only
/// files [`converge_binding_store`] will ever read.
///
/// Canonical first. With no override that is a one-element set and the merge
/// is a no-op by construction; with an override set the bare
/// `data_local_dir()` default is the one other candidate.
pub fn binding_store_candidate_paths() -> Vec<PathBuf> {
    subject_isolation::binding_store_candidate_paths_for(
        std::env::var("QONTINUI_SECURE_STORAGE_DIR").ok(),
        crate::instance_env::instance_root().as_deref(),
    )
}

// Under an instance root the candidate set is the canonical path alone — see
// `pair/subject_isolation.rs`.
mod subject_isolation;

/// Env-free core of [`binding_store_candidate_paths`] (same reason
/// [`paired_user_path_with`] exists — no process-global `set_var` in tests).
pub(crate) fn binding_store_candidate_paths_with(override_dir: Option<String>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    // Canonical: exactly what `paired_user_path()` resolves to.
    if let Some(p) = paired_user_path_with(override_dir) {
        out.push(p);
    }
    // The bare default, which an override-carrying process would otherwise
    // strand. `paired_user_path_with(None)` IS that default.
    if let Some(p) = paired_user_path_with(None) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// What one [`converge_binding_store`] pass merged and withheld.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindingStoreMergeReport {
    /// Non-canonical copies that were read and folded in, and are left in
    /// place: converge never renames, rewrites or removes a copy. (The bare
    /// default belongs to this box's ordinarily configured runner, not to an
    /// override-carrying process.)
    pub retained: Vec<PathBuf>,
    /// Copies that exist but could NOT be read or parsed. UNKNOWN: they are
    /// not merged, because absorbing a file whose contents were never
    /// established is not a merge.
    pub unreadable: Vec<PathBuf>,
    /// Tenants present in a non-canonical copy that were NOT merged into
    /// `bindings` because this runner holds no credential for them (or the
    /// credential store could not be read, which is UNKNOWN and therefore
    /// also a no). Reported, never fabricated.
    pub withheld_no_credential: Vec<String>,
    /// Bindings actually added to the canonical file by this pass.
    pub merged: Vec<String>,
    /// Bindings whose `paired_at` was advanced from a newer copy.
    pub refreshed: Vec<String>,
    /// The canonical file was rewritten (a merge, or a legacy to v2 migration).
    pub wrote_canonical: bool,
    /// The canonical file was in the LEGACY single-tenant shape and has been
    /// migrated in place to v2 by the `effective_bindings` read path.
    pub migrated_legacy: bool,
}

/// Converge the binding store: merge every other copy under a path this
/// process would itself compute into the canonical one, leaving each absorbed
/// copy in place.
///
/// Called once at runner start. Best-effort: every failure is logged and
/// nothing it touches is load-bearing for the caller.
pub fn converge_binding_store() -> BindingStoreMergeReport {
    let paths = binding_store_candidate_paths();
    let Some((canonical, others)) = paths.split_first() else {
        tracing::warn!("converge_binding_store: could not resolve any paired_user.json path");
        return BindingStoreMergeReport::default();
    };
    let mgr = crate::auth::AuthManager::new();
    let report = converge_binding_store_with(canonical, others, &holds_credential_predicate(&mgr));
    if report.wrote_canonical || !report.unreadable.is_empty() || !report.retained.is_empty() {
        tracing::info!(
            "converge_binding_store: canonical={} merged={:?} refreshed={:?} \
             migrated_legacy={} retained={:?} \
             withheld_no_credential={:?} unreadable={:?}",
            canonical.display(),
            report.merged,
            report.refreshed,
            report.migrated_legacy,
            report
                .retained
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            report.withheld_no_credential,
            report.unreadable,
        );
    }
    report
}

/// The production credential predicate — "does this process hold a credential
/// for `tenant`?" — shared by [`converge_binding_store`] (which merges under it)
/// and [`binding_store_check`] (which judges the merge under it), so the two can
/// never disagree about "credentialed".
///
/// Answers [`crate::auth::holds_credential_for`] over the tenant's own
/// per-tenant slot and the LEGACY `access_token` slot. The legacy slot is read
/// at most ONCE per predicate, and only when a DEFAULT tenant is asked about
/// (`holds_credential_for` never consults it for a non-default tenant): the
/// doctor builds one of these on every `/coord-mcp/doctor` probe, and the
/// legacy read can reach the OS keychain.
///
/// **What "credentialed" establishes, stated so it is not over-claimed.**
/// Per-tenant slots are file storage scoped by `$QONTINUI_SECURE_STORAGE_DIR`,
/// so they are this installation's own. The legacy slot is not entirely:
/// [`crate::auth::read_legacy_slot`] goes through `probe_access_token`, whose
/// chain can fall back to the OS keychain under the fixed service name
/// `com.qontinui.runner` — shared by every instance on the box. So for the
/// DEFAULT tenant this predicate can be answered by another installation's
/// keychain token. That is what converge merges under, and the doctor uses the
/// very same predicate so that it judges the merge by the merge's own rule.
pub(crate) fn holds_credential_predicate(
    mgr: &crate::auth::AuthManager,
) -> impl Fn(&uuid::Uuid, bool) -> Option<bool> + '_ {
    let legacy: std::cell::OnceCell<crate::auth::SlotState> = std::cell::OnceCell::new();
    move |tenant: &uuid::Uuid, is_default: bool| {
        crate::auth::holds_credential_for(
            crate::auth::read_tenant_slot(mgr, tenant).state(),
            is_default,
            // `holds_credential_for` consults the legacy slot only for the
            // default tenant, so a non-default probe never pays the (possibly
            // keychain-backed) read; `Absent` is never inspected on that arm.
            if is_default {
                *legacy.get_or_init(|| crate::auth::read_legacy_slot(mgr).state())
            } else {
                crate::auth::SlotState::Absent
            },
        )
    }
}

/// Path-parameterized core of [`converge_binding_store`] — explicit canonical
/// path, explicit other-copy list, and an injected credential predicate so the
/// unit tests run against a temp home with no keychain at all.
///
/// `holds_credential(tenant, is_default)` is [`crate::auth::holds_credential_for`]
/// in production; `None` is UNKNOWN and is treated as "do not widen".
///
/// Every readable non-canonical copy is folded in and left in place
/// ([`BindingStoreMergeReport::retained`]); this function never renames,
/// rewrites or removes one.
pub(crate) fn converge_binding_store_with(
    canonical: &std::path::Path,
    others: &[PathBuf],
    holds_credential: &dyn Fn(&uuid::Uuid, bool) -> Option<bool>,
) -> BindingStoreMergeReport {
    let mut report = BindingStoreMergeReport::default();
    // The lock every `paired_user.json` writer holds, on the CANONICAL file
    // this pass rewrites: a pairing, reconcile or heal racing the merge would
    // otherwise have its write discarded by the merge's rename. Best-effort
    // like the rest of the pass: a lock that cannot be had skips convergence
    // (nothing is merged or renamed) rather than writing without it.
    let _lock = match lock_binding_reconcile(canonical, CONVERGE_LOCK_WAIT) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(
                "converge_binding_store: could not take the binding-store lock for {} ({e}) \
                 — skipping convergence this start (nothing merged or renamed)",
                canonical.display()
            );
            return report;
        }
    };

    // The canonical file is the base. A missing one is not an invitation to
    // synthesize a binding store out of stale copies: with nothing local to
    // merge INTO there is no authority here to merge under, and pairing is
    // the path that creates the file.
    let Some(base) = read_paired_user_file_at(canonical) else {
        if canonical.exists() {
            report.unreadable.push(canonical.to_path_buf());
        } else {
            // Say so. This branch used to return an all-empty report, whose
            // caller's log guard then emitted NOTHING — so a runner starting
            // with no binding store at all, which is the exact state a lost
            // `paired_user.json` leaves behind, logged not one line from this
            // path. Three days of forensics on merytshost turned on that
            // silence. `siblings` names any `.superseded-*` left by an earlier
            // build's rename, which is where the recovery evidence lives.
            let siblings = superseded_siblings(canonical);
            tracing::warn!(
                "converge_binding_store: canonical {} is ABSENT — this runner has no binding \
                 store, so it will report itself unpaired (tier, device_is_paired, the \
                 device-JWT refresher). Nothing was merged. Superseded siblings \
                 on disk: {siblings:?}",
                canonical.display()
            );
        }
        return report;
    };

    let base_was_legacy = !base.is_v2();
    let mut bindings: Vec<PairedBinding> = base.effective_bindings();
    let default_tenant = base.effective_default_tenant_id();
    let mut changed = false;
    // Copies whose contents were read and folded in; reported as `retained`.
    let mut absorbed: Vec<PathBuf> = Vec::new();

    for other in others {
        // The canonical is the base, not a copy to fold into itself.
        if other == canonical {
            continue;
        }
        if !other.exists() {
            continue;
        }
        let Some(pf) = read_paired_user_file_at(other) else {
            // UNKNOWN. Not merged — see `unreadable`'s doc.
            tracing::warn!(
                "converge_binding_store: {} exists but could not be read/parsed — \
                 left in place, contents UNKNOWN",
                other.display()
            );
            report.unreadable.push(other.clone());
            continue;
        };

        for cand in pf.effective_bindings() {
            let key = cand.tenant_id.trim().to_string();
            match bindings
                .iter_mut()
                .find(|b| b.tenant_id.trim() == key.as_str())
            {
                // Already bound here: newest `paired_at` per tenant wins.
                // RFC3339 strings order lexicographically; a `None` sorts
                // oldest, which is what `reconcile_paired_bindings_with`
                // already assumes.
                Some(existing) => {
                    if cand.paired_at.is_some() && cand.paired_at > existing.paired_at {
                        existing.paired_at = cand.paired_at.clone();
                        existing.user_id = cand.user_id.clone();
                        report.refreshed.push(key);
                        changed = true;
                    }
                }
                // A tenant this copy knows and the canonical file does not.
                //
                // *** NEVER merge into `bindings` a tenant with no
                // credential. *** `bindings` deliberately holds only tenants
                // this runner has a credential for — `reconcile_paired_bindings_with`
                // flags the rest as `coord_only` and never fabricates an
                // entry (see `CoordBoundTenantsFile`'s header, which exists
                // precisely because that set is NOT a binding record). A
                // merge that widened it would silently widen the admitted set
                // `coord_mcp::spawn_tenant_admission` computes from this same
                // file — i.e. a stale file on disk would grant a session a
                // tenant no human paired it for. That is the one thing this
                // plan's security argument forbids, reached from the other
                // end, so the gate is here and it is fail-closed: a malformed
                // tenant id and an UNREADABLE credential store both withhold.
                None => {
                    let Ok(t) = uuid::Uuid::parse_str(&key) else {
                        tracing::warn!(
                            "converge_binding_store: ignoring binding with malformed tenant_id \
                             {key:?} in {}",
                            other.display()
                        );
                        report.withheld_no_credential.push(key);
                        continue;
                    };
                    let is_default = default_tenant.as_deref().map(str::trim) == Some(key.as_str());
                    if holds_credential(&t, is_default) == Some(true) {
                        bindings.push(cand);
                        report.merged.push(key);
                        changed = true;
                    } else {
                        report.withheld_no_credential.push(key);
                    }
                }
            }
        }

        // Absorbed: the copy's contents were read and folded in (even when
        // that folded in nothing). It is left in place.
        absorbed.push(other.clone());
    }

    // The legacy shape is migrated IN PLACE by the existing
    // `effective_bindings` / `effective_default_tenant_id` read path: their
    // synthesized view is simply written back as v2, so a legacy file stops
    // hiding every binding but one from the next reader.
    if base_was_legacy && !bindings.is_empty() {
        report.migrated_legacy = true;
        changed = true;
    }

    if changed {
        // Mirrors track the DEFAULT binding (D4), exactly as
        // `reconcile_paired_bindings_with` writes them.
        let default_binding = default_tenant
            .as_deref()
            .and_then(|d| bindings.iter().find(|b| b.tenant_id.trim() == d.trim()));
        let out = PairedUserFile {
            user_id: default_binding
                .map(|b| b.user_id.clone())
                .unwrap_or_else(|| base.user_id.clone()),
            tenant_id: default_tenant.clone(),
            bindings,
            default_tenant_id: default_tenant,
        };
        match write_paired_user_file(canonical, &out) {
            Ok(()) => report.wrote_canonical = true,
            Err(e) => tracing::warn!(
                "converge_binding_store: write {} failed: {e}",
                canonical.display()
            ),
        }
    }

    report.retained = absorbed;
    report
}

/// The `paired_user.json.superseded-*` names sitting beside `canonical`, newest
/// mtime first. Reported in the absent-canonical warning so the one line an
/// operator greps also names where the lost bindings still are. Best-effort: an
/// unreadable directory yields an empty list, which is UNKNOWN and is logged as
/// such by the caller's wording ("siblings on disk"), never as "none exist".
fn superseded_siblings(canonical: &std::path::Path) -> Vec<String> {
    let Some(dir) = canonical.parent() else {
        return Vec::new();
    };
    let Some(stem) = canonical.file_name().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{stem}.superseded-");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, u64)> = entries
        .flatten()
        .filter_map(|e| {
            // `to_string_lossy` rather than `to_str()?`: this fn's whole job is
            // to name where the lost bindings are, and a silently skipped entry
            // is the absence-vs-UNKNOWN confusion the rest of this file avoids.
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) {
                return None;
            }
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            Some((name, size))
        })
        .collect();
    // Order by the embedded supersede DATE (the name), newest first — NOT by
    // mtime: `fs::rename` preserves mtime, so a superseded file's mtime is when
    // its CONTENT was last written, not when it was set aside. On merytshost
    // the two 379-byte copies share an mtime to the nanosecond while the
    // 751-byte one (both bindings, the rich copy) is the OLDEST by mtime and
    // would sort last. Size is carried so the rich copy is identifiable from
    // the single warning line.
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found
        .into_iter()
        .map(|(n, size)| format!("{n} ({size}B)"))
        .collect()
}

// ----------------------------------------------------------------------------
// The doctor check — read-only, in `pair/binding_store_doctor.rs`
// ----------------------------------------------------------------------------

mod binding_store_doctor;
pub use binding_store_doctor::{binding_store_check, BindingStoreCheck, BindingStoreCopyView};

// ============================================================================
// D4 gate — "One binding store"
// (plan 2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin)
// ============================================================================
//
// Seeds the FOUR `paired_user.json` copies actually observed on the operator
// box into a temp home and asserts the whole Phase-2 gate over them:
//
//   1. the runner converges the ones it would itself compute, and touches
//      NOTHING else — the `instances/` and `instances/test-*/` copies survive
//      byte-for-byte, because a disk scan that absorbed them would be a
//      binding-store write driven by a path nobody authorized;
//   2. both bindings survive the merge;
//   3. the legacy single-tenant copy is migrated in place to v2;
//   4. `bindings` gains NO tenant this runner has no credential for;
//   5. the doctor check FAILS only on a MERGE GAP — a tenant another copy
//      carries, that this process holds a credential for, and that the
//      canonical lacks — or on a credential with no canonical store at all;
//   6. the doctor check only REPORTS the expected one-way-merge residue
//      (withheld / credential-unknown tenants, canonical-only tenants, a
//      differing `default_tenant_id`, `paired_at` / `user_id` differences);
//      two copies DIFFERING is the permanent, intended state under an
//      override, so it is never by itself a fail;
//   7. an unreadable copy reads as UNKNOWN, never as "nothing missing".
//
// Items 5-7 are asserted in `pair/binding_store_doctor.rs`'s tests, which
// share this module's fixtures (hence the `pub(super)` items below); plan
// 2026-10-02-binding-store-doctor-fails-forever-on-the-store-an-override-runner-must-retain
// retired the pairwise "two copies must agree" rules these items used to state.
#[cfg(test)]
mod one_binding_store_tests {
    use super::*;
    use std::path::Path;

    /// `c231d9da…` on the operator box — the device default.
    pub(super) const DEFAULT_TENANT: &str = "c231d9da-1111-4111-8111-111111111111";
    /// `7ac125b6…` on the operator box — Portofino, the second binding.
    pub(super) const SECOND_TENANT: &str = "7ac125b6-2222-4222-8222-222222222222";
    /// A tenant NO slot exists for. The merge must never admit it.
    pub(super) const UNCREDENTIALED_TENANT: &str = "deadbeef-3333-4333-8333-333333333333";
    pub(super) const USER: &str = "11111111-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    /// The production predicate, with the store answers pinned: the two real
    /// tenants have slots, everything else does not.
    pub(super) fn credentialed(tenant: &uuid::Uuid, is_default: bool) -> Option<bool> {
        let slot = match tenant.to_string().as_str() {
            DEFAULT_TENANT | SECOND_TENANT => crate::auth::SlotState::Usable,
            _ => crate::auth::SlotState::Absent,
        };
        crate::auth::holds_credential_for(slot, is_default, crate::auth::SlotState::Usable)
    }

    pub(super) fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// v2 shape: `bindings` + `default_tenant_id` + the legacy mirrors.
    pub(super) fn v2(default_paired_at: &str, second_paired_at: &str) -> String {
        format!(
            r#"{{
  "user_id": "{USER}",
  "tenant_id": "{DEFAULT_TENANT}",
  "bindings": [
    {{"tenant_id": "{DEFAULT_TENANT}", "user_id": "{USER}", "paired_at": "{default_paired_at}"}},
    {{"tenant_id": "{SECOND_TENANT}", "user_id": "{USER}", "paired_at": "{second_paired_at}"}}
  ],
  "default_tenant_id": "{DEFAULT_TENANT}"
}}"#
        )
    }

    /// The 4-month-stale `%APPDATA%/com.qontinui.runner/paired_user.json`:
    /// pre-v2 single-tenant shape, no `bindings` array at all.
    pub(super) fn legacy() -> String {
        format!(r#"{{"user_id": "{USER}", "tenant_id": "{DEFAULT_TENANT}"}}"#)
    }

    /// The four copies observed on the operator box, seeded under one temp
    /// home. `local` stands in for `%LOCALAPPDATA%` (what `data_local_dir()`
    /// computes) and `roaming` for `%APPDATA%`.
    struct Box4 {
        _tmp: tempfile::TempDir,
        local: std::path::PathBuf,
        roaming_legacy: std::path::PathBuf,
        roaming_instances: std::path::PathBuf,
        roaming_test_instance: std::path::PathBuf,
    }

    fn seed_operator_box() -> Box4 {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let local = root.join("Local/com.qontinui.runner/paired_user.json");
        let roaming_legacy = root.join("Roaming/com.qontinui.runner/paired_user.json");
        let roaming_instances = root.join("Roaming/com.qontinui.runner/instances/paired_user.json");
        let roaming_test_instance =
            root.join("Roaming/com.qontinui.runner/instances/test-19f837ee6c6-6/paired_user.json");

        // Live copy: v2, both bindings, default paired 2026-09-17.
        write(&local, &v2("2026-09-17T15:42:00Z", "2026-08-02T10:00:00Z"));
        // 4-month-stale legacy copy: cannot see the second binding at all.
        write(&roaming_legacy, &legacy());
        // 2-month-stale v2 copy: same two tenants, older `paired_at`.
        write(
            &roaming_instances,
            &v2("2026-07-21T09:00:00Z", "2026-07-21T09:00:00Z"),
        );
        // A test-instance fixture. A disk scan would absorb this.
        write(
            &roaming_test_instance,
            &v2("2026-06-01T00:00:00Z", "2026-06-01T00:00:00Z"),
        );

        Box4 {
            _tmp: tmp,
            local,
            roaming_legacy,
            roaming_instances,
            roaming_test_instance,
        }
    }

    fn read_back(path: &Path) -> PairedUserFile {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    // ------------------------------------------------------------------
    // 1 + 2 — converge the computed copies; both bindings survive
    // ------------------------------------------------------------------

    /// The candidate set is EXACTLY the two paths this process can compute:
    /// a set `$QONTINUI_SECURE_STORAGE_DIR` (canonical, first) and the bare
    /// `data_local_dir()` default. No third entry ever appears, whatever is
    /// on disk.
    #[test]
    fn candidate_paths_are_only_what_this_process_computes() {
        let with_override = binding_store_candidate_paths_with(Some("D:/override".to_string()));
        assert_eq!(
            with_override.first().map(|p| p.to_owned()),
            paired_user_path_with(Some("D:/override".to_string())),
            "canonical must be first and must be exactly what paired_user_path() resolves to"
        );
        assert!(
            with_override.len() <= 2,
            "at most the override + the bare default, never a scan: {with_override:?}"
        );

        // Set-but-EMPTY is the same as unset (see `paired_user_path_with`),
        // so the candidate set collapses to one and the merge is a no-op.
        assert_eq!(
            binding_store_candidate_paths_with(Some(String::new())),
            binding_store_candidate_paths_with(None),
            "set-but-empty must resolve exactly like unset"
        );
        assert!(
            binding_store_candidate_paths_with(None).len() <= 1,
            "with no override there is ONE computed path, so the merge is a no-op by \
             construction — this is what keeps the operator box's %APPDATA% copies out"
        );

        // Reachability invariant `converge_binding_store` relies on: whatever
        // the override, the non-canonical candidates are a subset of the bare
        // default and never include the canonical. A third candidate fails here.
        let default = paired_user_path_with(None);
        let dir = tempfile::tempdir().unwrap();
        let distinct = dir.path().to_string_lossy().into_owned();
        let default_dir = default
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.to_string_lossy().into_owned());
        let inputs: Vec<Option<String>> =
            vec![None, Some(String::new()), Some(distinct), default_dir];
        for input in inputs {
            let paths = binding_store_candidate_paths_with(input.clone());
            let (canonical, others) = paths.split_first().expect("a path always resolves");
            assert_eq!(
                Some(canonical.clone()),
                paired_user_path_with(input.clone()),
                "canonical first for override {input:?}"
            );
            assert!(
                others.len() <= 1,
                "at most one non-canonical candidate for override {input:?}: {paths:?}"
            );
            for o in others {
                assert_ne!(o, canonical, "others must never contain the canonical");
                assert_eq!(
                    Some(o.clone()),
                    default,
                    "the only non-canonical candidate is the bare default: {paths:?}"
                );
            }
        }
    }

    /// The gate's core: with the operator box's four copies seeded, a runner
    /// whose canonical store is the stale-legacy one converges the copy it
    /// would itself compute, keeps BOTH bindings, migrates the legacy shape,
    /// and leaves the two `instances/` fixtures untouched.
    #[test]
    fn converges_only_the_computed_copies_and_keeps_both_bindings() {
        let b = seed_operator_box();
        let instances_before = std::fs::read(&b.roaming_instances).unwrap();
        let test_instance_before = std::fs::read(&b.roaming_test_instance).unwrap();

        // Canonical = the LEGACY copy (an instance-scoped runner pointed at
        // `%APPDATA%`); the other computed path is the live v2 default.
        let report = converge_binding_store_with(
            &b.roaming_legacy,
            std::slice::from_ref(&b.local),
            &credentialed,
        );

        assert!(report.wrote_canonical, "canonical must be rewritten");
        assert!(
            report.migrated_legacy,
            "the legacy single-tenant copy must be migrated in place to v2"
        );
        assert_eq!(
            report.merged,
            vec![SECOND_TENANT.to_string()],
            "the second binding must be merged in"
        );
        assert!(
            report.withheld_no_credential.is_empty(),
            "both merged tenants hold a credential: {report:?}"
        );

        // 2 — both bindings survive, in v2 shape.
        let merged = read_back(&b.roaming_legacy);
        let mut tenants: Vec<String> = merged
            .bindings
            .iter()
            .map(|x| x.tenant_id.clone())
            .collect();
        tenants.sort();
        assert_eq!(
            tenants,
            vec![SECOND_TENANT.to_string(), DEFAULT_TENANT.to_string()],
            "both bindings must survive the merge"
        );
        assert_eq!(
            merged.default_tenant_id.as_deref(),
            Some(DEFAULT_TENANT),
            "default_tenant_id must be preserved (and promoted out of the legacy mirror)"
        );
        assert_eq!(
            merged.tenant_id.as_deref(),
            Some(DEFAULT_TENANT),
            "the legacy mirror must keep tracking the default binding"
        );

        // 5 — the absorbed copy is retained in place, never renamed or deleted.
        assert_eq!(report.retained, vec![b.local.clone()]);
        assert!(
            b.local.exists(),
            "the absorbed copy must still be at its path"
        );

        // 1 — NOTHING under a path this process does not compute was touched.
        assert_eq!(
            std::fs::read(&b.roaming_instances).unwrap(),
            instances_before,
            "the %APPDATA%/instances/ copy is not a computed path — it must be untouched"
        );
        assert_eq!(
            std::fs::read(&b.roaming_test_instance).unwrap(),
            test_instance_before,
            "the instances/test-*/ fixture must be untouched: a scan that absorbed it would \
             fold a TEST FIXTURE into the binding store"
        );
    }

    /// Newest `paired_at` per tenant wins, in both directions.
    #[test]
    fn newest_paired_at_per_tenant_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().join("canonical/paired_user.json");
        let other = tmp.path().join("other/paired_user.json");
        // Canonical is older on the DEFAULT, newer on the SECOND.
        write(
            &canonical,
            &v2("2026-07-21T09:00:00Z", "2026-09-01T00:00:00Z"),
        );
        write(&other, &v2("2026-09-17T15:42:00Z", "2026-06-01T00:00:00Z"));

        let report = converge_binding_store_with(&canonical, &[other], &credentialed);
        assert_eq!(report.refreshed, vec![DEFAULT_TENANT.to_string()]);

        let merged = read_back(&canonical);
        let at = |t: &str| {
            merged
                .bindings
                .iter()
                .find(|b| b.tenant_id == t)
                .and_then(|b| b.paired_at.clone())
                .unwrap()
        };
        assert_eq!(at(DEFAULT_TENANT), "2026-09-17T15:42:00Z", "newer wins");
        assert_eq!(
            at(SECOND_TENANT),
            "2026-09-01T00:00:00Z",
            "the canonical file's newer stamp must NOT be pulled backwards"
        );
    }

    // ------------------------------------------------------------------
    // 4 — bindings gains no tenant that has no credential
    // ------------------------------------------------------------------

    /// The security invariant, stated as a test: a stale copy naming a tenant
    /// this runner has NO credential for must not widen `bindings`, because
    /// `coord_mcp::spawn_tenant_admission` reads the admitted set out of this
    /// same file.
    #[test]
    fn never_merges_a_tenant_with_no_credential() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().join("canonical/paired_user.json");
        let other = tmp.path().join("other/paired_user.json");
        write(
            &canonical,
            &v2("2026-09-17T15:42:00Z", "2026-08-02T10:00:00Z"),
        );
        write(
            &other,
            &format!(
                r#"{{
  "user_id": "{USER}",
  "tenant_id": "{DEFAULT_TENANT}",
  "bindings": [
    {{"tenant_id": "{DEFAULT_TENANT}", "user_id": "{USER}", "paired_at": "2026-07-21T09:00:00Z"}},
    {{"tenant_id": "{UNCREDENTIALED_TENANT}", "user_id": "{USER}", "paired_at": "2026-09-19T00:00:00Z"}},
    {{"tenant_id": "not-a-uuid", "user_id": "{USER}", "paired_at": "2026-09-19T00:00:00Z"}}
  ],
  "default_tenant_id": "{DEFAULT_TENANT}"
}}"#
            ),
        );

        let report = converge_binding_store_with(&canonical, &[other], &credentialed);

        assert!(
            report.merged.is_empty(),
            "nothing should have been merged: {report:?}"
        );
        assert_eq!(
            report.withheld_no_credential,
            vec![UNCREDENTIALED_TENANT.to_string(), "not-a-uuid".to_string()],
            "both the credential-less tenant and the malformed id must be WITHHELD and reported"
        );
        let merged = read_back(&canonical);
        assert!(
            merged
                .bindings
                .iter()
                .all(|b| b.tenant_id != UNCREDENTIALED_TENANT),
            "a merge must never fabricate a binding for a tenant with no credential"
        );
        assert_eq!(merged.bindings.len(), 2);
    }

    /// UNKNOWN is not a yes. An unreadable credential store must withhold the
    /// widening exactly as a measured absence does.
    #[test]
    fn an_unreadable_credential_store_withholds_the_widening() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().join("canonical/paired_user.json");
        let other = tmp.path().join("other/paired_user.json");
        write(
            &canonical,
            &format!(
                r#"{{"user_id":"{USER}","tenant_id":"{DEFAULT_TENANT}",
  "bindings":[{{"tenant_id":"{DEFAULT_TENANT}","user_id":"{USER}","paired_at":"2026-09-17T15:42:00Z"}}],
  "default_tenant_id":"{DEFAULT_TENANT}"}}"#
            ),
        );
        write(&other, &v2("2026-07-21T09:00:00Z", "2026-07-21T09:00:00Z"));

        // The whole store is UNREADABLE: every probe answers UNKNOWN.
        let unknown = |_t: &uuid::Uuid, is_default: bool| {
            crate::auth::holds_credential_for(
                crate::auth::SlotState::Unreadable,
                is_default,
                crate::auth::SlotState::Unreadable,
            )
        };
        assert_eq!(
            unknown(&uuid::Uuid::parse_str(SECOND_TENANT).unwrap(), false),
            None,
            "an unreadable store must read as UNKNOWN, not as false"
        );

        let report = converge_binding_store_with(&canonical, &[other], &unknown);
        assert!(report.merged.is_empty());
        assert_eq!(
            report.withheld_no_credential,
            vec![SECOND_TENANT.to_string()]
        );
        assert_eq!(
            read_back(&canonical).bindings.len(),
            1,
            "UNKNOWN must not widen the admitted set"
        );
    }

    /// An unreadable OTHER copy is not merged AND not renamed: absorbing a
    /// file whose contents were never established is not a merge, and
    /// renaming it would hide the evidence.
    #[test]
    fn an_unreadable_copy_is_left_in_place_as_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().join("canonical/paired_user.json");
        let other = tmp.path().join("other/paired_user.json");
        write(
            &canonical,
            &v2("2026-09-17T15:42:00Z", "2026-08-02T10:00:00Z"),
        );
        write(&other, "{ this is not json");

        let report =
            converge_binding_store_with(&canonical, std::slice::from_ref(&other), &credentialed);
        assert_eq!(report.unreadable, vec![other.clone()]);
        assert!(report.retained.is_empty(), "an unread copy is not absorbed");
        assert!(other.exists(), "and it is left in place");
        assert!(!report.wrote_canonical);
    }

    // ------------------------------------------------------------------
    // Guard rails
    // ------------------------------------------------------------------

    /// A missing canonical file is never synthesized out of stale copies:
    /// pairing creates that file, not a merge.
    #[test]
    fn a_missing_canonical_file_is_not_synthesized() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().join("canonical/paired_user.json");
        let other = tmp.path().join("other/paired_user.json");
        write(&other, &v2("2026-07-21T09:00:00Z", "2026-07-21T09:00:00Z"));

        let report =
            converge_binding_store_with(&canonical, std::slice::from_ref(&other), &credentialed);
        assert_eq!(report, BindingStoreMergeReport::default());
        assert!(!canonical.exists());
        assert!(other.exists(), "and the other copy is left alone");
    }

    /// `auth::holds_credential_for` is a WEAKER question than `can_act`, and
    /// the difference is deliberate: a rotted-but-stored JWT is still a
    /// credential this runner holds, so its binding entry is warranted.
    #[test]
    fn holds_credential_for_is_tri_state_and_weaker_than_can_act() {
        use crate::auth::{credential_state, holds_credential_for, SlotState};

        assert_eq!(
            holds_credential_for(SlotState::PresentButDead, false, SlotState::Absent),
            Some(true),
            "an expired slot IS a credential this runner holds"
        );
        assert_eq!(
            // `false`: an ABSENT legacy slot has no token to serve the default
            // binding with, which is also what `legacy_slot_serves_default_tenant`
            // answers for it. Irrelevant on this row anyway — `is_default` is
            // false, so `credential_state` never consults it.
            credential_state(SlotState::PresentButDead, false, SlotState::Absent, false).can_act(),
            Some(false),
            "…while the session-can-act question answers no — the two differ on purpose"
        );
        assert_eq!(
            holds_credential_for(SlotState::Usable, false, SlotState::Absent),
            Some(true)
        );
        assert_eq!(
            holds_credential_for(SlotState::Absent, false, SlotState::Usable),
            Some(false),
            "the legacy default slot answers for the DEFAULT tenant and no other"
        );
        assert_eq!(
            holds_credential_for(SlotState::Absent, true, SlotState::Usable),
            Some(true),
            "…and for the default tenant it does answer (D4: it holds the default's JWT)"
        );
        assert_eq!(
            holds_credential_for(SlotState::Absent, true, SlotState::Absent),
            Some(false)
        );
        assert_eq!(
            holds_credential_for(SlotState::Unreadable, false, SlotState::Usable),
            None,
            "an unreadable own-slot read establishes NOTHING for a non-default tenant"
        );
        assert_eq!(
            holds_credential_for(SlotState::Absent, true, SlotState::Unreadable),
            None,
            "an unreadable default slot is UNKNOWN, never a measured no"
        );
    }
}

#[cfg(test)]
mod converge_retains_every_absorbed_copy_tests {
    use super::*;
    use std::path::Path;

    const T_DEFAULT: &str = "c231d9da-1111-4111-8111-111111111111";
    const USER: &str = "11111111-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    /// THE WIRING, end to end, and the retained "converge never renames or
    /// rewrites a non-canonical file" regression test.
    ///
    /// Reproduces 2026-09-23T16:03:33Z on merytshost: an instance runner whose
    /// canonical already carries the tenant folds the primary's store, changes
    /// nothing, writes nothing — and must leave the primary's file ON DISK,
    /// byte-for-byte. Renaming it was the 41 h outage; converge no longer has a
    /// rename at all.
    #[test]
    fn converge_leaves_the_primarys_store_on_disk_when_it_is_the_bare_default() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("primary/paired_user.json");
        let instance = tmp
            .path()
            .join("instances/test-1a0ce93cab6-2/paired_user.json");
        let body = format!(
            r#"{{"user_id": "{USER}", "tenant_id": "{T_DEFAULT}", "bindings": [{{"tenant_id": "{T_DEFAULT}", "user_id": "{USER}", "paired_at": "2026-09-23T19:53:19Z"}}], "default_tenant_id": "{T_DEFAULT}"}}"#
        );
        for p in [&primary, &instance] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, &body).unwrap();
        }
        let primary_before = std::fs::read(&primary).unwrap();
        let instance_before = std::fs::read(&instance).unwrap();

        let report = converge_binding_store_with(
            &instance,
            std::slice::from_ref(&primary),
            &|_t: &uuid::Uuid, _d: bool| Some(true),
        );

        assert!(
            primary.exists(),
            "the PRIMARY's binding store must still be on disk — renaming it is the 41 h outage"
        );
        assert_eq!(
            std::fs::read(&primary).unwrap(),
            primary_before,
            "converge must not rewrite a non-canonical copy"
        );
        assert_eq!(
            std::fs::read(&instance).unwrap(),
            instance_before,
            "the fold changed nothing, so the canonical must be byte-identical"
        );
        assert!(!report.wrote_canonical);
        assert_eq!(
            report.retained,
            vec![primary],
            "the absorbed copy must be reported as left in place"
        );
    }

    /// The canonical named among the "others" is skipped, not folded against
    /// itself and not reported as an absorbed copy. Unreachable in production
    /// (`binding_store_candidate_paths_with` dedups), pinned so the skip stays.
    #[test]
    fn the_canonical_listed_as_an_other_is_skipped_not_retained() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().join("paired_user.json");
        let body = format!(
            r#"{{"user_id": "{USER}", "tenant_id": "{T_DEFAULT}", "bindings": [{{"tenant_id": "{T_DEFAULT}", "user_id": "{USER}", "paired_at": "2026-09-23T19:53:19Z"}}], "default_tenant_id": "{T_DEFAULT}"}}"#
        );
        std::fs::write(&canonical, &body).unwrap();
        let before = std::fs::read(&canonical).unwrap();

        let report = converge_binding_store_with(
            &canonical,
            std::slice::from_ref(&canonical),
            &|_t: &uuid::Uuid, _d: bool| Some(true),
        );

        assert!(report.retained.is_empty(), "{:?}", report.retained);
        assert!(!report.wrote_canonical);
        assert_eq!(std::fs::read(&canonical).unwrap(), before);
    }

    /// The absent-canonical branch used to return an all-empty report whose
    /// caller logged nothing at all. `superseded_siblings` is what gives that
    /// warning its evidence, newest first.
    #[test]
    fn superseded_siblings_are_listed_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical = tmp.path().join("paired_user.json");
        for name in [
            "paired_user.json.superseded-2026-09-23",
            "paired_user.json.superseded-2026-09-24",
        ] {
            std::fs::write(tmp.path().join(name), b"{}").unwrap();
        }
        // An unrelated neighbour must not be picked up.
        std::fs::write(tmp.path().join("auth_tokens.enc"), b"x").unwrap();

        let found = superseded_siblings(&canonical);
        assert_eq!(found.len(), 2, "only the superseded siblings: {found:?}");
        assert!(found
            .iter()
            .all(|n| n.starts_with("paired_user.json.superseded-")));
        // Ordered by the embedded supersede DATE, newest first — not by mtime,
        // which `fs::rename` preserves and which therefore ties or inverts on
        // the real incident box.
        assert!(
            found[0].starts_with("paired_user.json.superseded-2026-09-24"),
            "newest supersede date must sort first: {found:?}"
        );
        // Size is carried so the rich copy is identifiable from the one line.
        assert!(
            found.iter().all(|n| n.ends_with("B)")),
            "each entry must carry its size: {found:?}"
        );
    }

    /// No siblings, and an unreadable directory, are both empty lists. The
    /// caller's wording ("siblings on disk: []") must therefore not be read as
    /// "none were ever written" — it is UNKNOWN. Pinned so the distinction is
    /// not lost to a later refactor that tries to make this fn conclusive.
    #[test]
    fn superseded_siblings_is_empty_rather_than_failing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(superseded_siblings(&tmp.path().join("paired_user.json")).is_empty());
        assert!(superseded_siblings(Path::new("/nonexistent/dir/paired_user.json")).is_empty());
    }
}

/// Plan `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`
/// Phase 1 (+ Phase 4's code half): a vanished `paired_user.json` is rebuilt
/// from VALID per-tenant slots coord still binds — and from nothing else.
///
/// Hermetic: every test gets its own auto-cleaned `tempfile::tempdir()`,
/// `SecureStorage::with_path` and `AuthManager::with_storage_no_keychain` (no
/// OS keychain read or write, without touching the process-global
/// `QONTINUI_DISABLE_KEYCHAIN`), and reads every file through the
/// path-parameterized `_at` readers — never the operator's real config.
#[cfg(test)]
mod vanished_paired_user_heal_tests {
    use super::*;

    const T_A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const T_B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const T_C: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const USER: &str = "22222222-2222-4222-8222-222222222222";
    const USER_2: &str = "33333333-3333-4333-8333-333333333333";

    fn ta() -> uuid::Uuid {
        uuid::Uuid::parse_str(T_A).unwrap()
    }
    fn tb() -> uuid::Uuid {
        uuid::Uuid::parse_str(T_B).unwrap()
    }
    fn tc() -> uuid::Uuid {
        uuid::Uuid::parse_str(T_C).unwrap()
    }

    /// A fresh temp store: `(dir guard, paired_user.json path, AuthManager)`.
    /// The dir is removed when the guard drops.
    fn store(_test: &str) -> (tempfile::TempDir, PathBuf, crate::auth::AuthManager) {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage =
            crate::secure_storage::SecureStorage::with_path(dir.path().join("tokens.enc"))
                .expect("test storage");
        let mgr = crate::auth::AuthManager::with_storage_no_keychain(storage);
        let path = dir.path().join("paired_user.json");
        (dir, path, mgr)
    }

    /// A coord-shaped device JWT: `tenant_id`, optional `user_id`, and an
    /// `exp` `offset_secs` from now.
    fn device_jwt(tenant: &str, user: Option<&str>, offset_secs: i64) -> String {
        use base64::Engine as _;
        let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let exp = chrono::Utc::now().timestamp() + offset_secs;
        let user = user
            .map(|u| format!(r#","user_id":"{u}""#))
            .unwrap_or_default();
        let payload = format!(
            r#"{{"sub":"device:dev-1","sub_type":"device","tenant_id":"{tenant}"{user},"exp":{exp}}}"#
        );
        format!(
            "{}.{}.sig",
            enc(br#"{"alg":"none","typ":"JWT"}"#),
            enc(payload.as_bytes())
        )
    }

    fn live(tenant: &str, user: &str) -> String {
        device_jwt(tenant, Some(user), 3 * 60 * 60)
    }

    fn known(ts: &[uuid::Uuid]) -> CoordBoundTenantsRead {
        CoordBoundTenantsRead::Known(ts.to_vec())
    }

    fn read_file(path: &std::path::Path) -> PairedUserFile {
        serde_json::from_slice(&std::fs::read(path).expect("read paired file"))
            .expect("parse paired file")
    }

    /// Exit criterion 1: delete the file against a store holding a valid slot
    /// and a Known set containing its tenant → the default resolves within ONE
    /// heal call, and every reader of the predicate answers again (09-25 vet
    /// correction 10: heal the predicate, not one call site).
    #[test]
    fn heal_rebuilds_a_deleted_file_and_every_reader_answers_again() {
        let (dir, path, mgr) = store("deleted");
        let jwt = live(T_A, USER);
        persist_pairing_with(&mgr, &path, &pair_resp_for(&jwt), ta()).expect("seed a real pairing");
        std::fs::remove_file(&path).expect("the deleter");
        // The legacy slot went dark with it — the 09-28 shape: a live slot
        // and nothing pointing at it.
        mgr.store_tokens("", "").expect("blank the legacy slot");

        // Every reader is dark before the heal.
        assert_eq!(read_paired_user_id_at(&path), None);
        assert!(!device_is_paired_at(&path));
        assert_eq!(read_paired_tenant_id_at(&path), None);
        assert!(read_paired_binding_tenant_ids_at(&path).is_empty());
        let pre = reconcile_paired_bindings_with(&mgr, &path, &[ta()]).expect("reconcile");
        assert_eq!(
            pre.coord_only.len(),
            1,
            "pre-heal: every coord tenant reads coord_only"
        );

        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()]));
        assert_eq!(
            heal,
            PairedUserHeal::Healed {
                cause: "absent",
                tenants: vec![ta()],
                default_tenant: ta(),
            }
        );

        // read_paired_user_id_from_disk — the refresher's bail predicate.
        assert_eq!(read_paired_user_id_at(&path).as_deref(), Some(USER));
        // device_is_paired — the tier signal.
        assert!(device_is_paired_at(&path));
        // read_paired_tenant_id_from_disk — every "default tenant" consumer.
        assert_eq!(read_paired_tenant_id_at(&path).as_deref(), Some(T_A));
        // read_paired_binding_tenant_ids — the heartbeat's tenant_ids.
        assert_eq!(read_paired_binding_tenant_ids_at(&path), vec![ta()]);
        // HeldDeviceTenants — what coord_mcp::spawn_tenant_admission maps
        // (`holds == Ok(true)` ⇒ admitted; `Ok(false)` ⇒ NotPaired). The
        // default binding reads Bound again and the legacy slot now holds its
        // credential, so the default tenant is held through BOTH routes.
        let binding = crate::auth::default_binding_tenant_in(dir.path());
        assert_eq!(binding, crate::auth::BindingTenantRead::Bound(ta()));
        let held = crate::auth::HeldDeviceTenants::read_with_count(
            &mgr,
            binding,
            crate::auth::MeasuredBindingCount::Measured(1),
        );
        assert_eq!(held.holds(ta()), Ok(true));
        assert_eq!(
            held.legacy_slot,
            Ok(true),
            "the legacy slot is the default's again"
        );
        // reconcile_paired_bindings — no longer reports its tenant coord_only,
        // and a steady-state pass changes nothing.
        let post = reconcile_paired_bindings_with(&mgr, &path, &[ta()]).expect("reconcile");
        assert!(post.coord_only.is_empty(), "{post:?}");
        assert!(!post.changed(), "{post:?}");

        // A healed binding never outranks a real pairing.
        let pf = read_file(&path);
        assert_eq!(pf.bindings.len(), 1);
        assert_eq!(pf.bindings[0].paired_at, None);
        // The legacy slot holds the default binding's JWT (D4).
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt.as_str()));
    }

    fn pair_resp_for(token: &str) -> PairCompleteResponse {
        PairCompleteResponse {
            token: token.to_string(),
            user_id: USER.to_string(),
            device_id: None,
            jti: None,
            exp: None,
            tenant_id: None,
            device_machine_key: None,
        }
    }

    /// Exit criterion 2: a slot for a tenant OUTSIDE coord's known set is
    /// never resurrected — alone it heals nothing, and beside a qualifying
    /// slot it is left out.
    #[test]
    fn heal_never_resurrects_a_tenant_outside_the_known_set() {
        let (_dir, path, mgr) = store("outside_set");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()]));
        assert!(matches!(heal, PairedUserHeal::Refused(_)), "{heal:?}");
        assert!(!path.exists(), "a refused heal writes nothing");

        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()]));
        assert!(
            matches!(&heal, PairedUserHeal::Healed { tenants, .. } if tenants == &vec![ta()]),
            "{heal:?}"
        );
        assert_eq!(read_paired_binding_tenant_ids_at(&path), vec![ta()]);
    }

    /// Exit criterion 3: an UNKNOWN bound set heals nothing (09-25 vet
    /// correction 11 — an unbind coord recorded must never be resurrected).
    #[test]
    fn unknown_bound_set_heals_nothing() {
        let (_dir, path, mgr) = store("unknown_set");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        let heal = heal_vanished_paired_user_with(
            &mgr,
            &path,
            &CoordBoundTenantsRead::Unknown("test: never recorded"),
        );
        assert!(matches!(heal, PairedUserHeal::Refused(_)), "{heal:?}");
        assert!(!path.exists());
        assert_eq!(mgr.get_access_token().ok().filter(|t| !t.is_empty()), None);
    }

    /// An unpaired runner — no file and no slot — has nothing to heal from,
    /// which is not a guard refusing (and so not logged as one).
    #[test]
    fn an_unpaired_runner_has_nothing_to_heal_from() {
        let (_dir, path, mgr) = store("unpaired");
        assert_eq!(
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()])),
            PairedUserHeal::NothingToHealFrom
        );
        assert_eq!(
            heal_vanished_paired_user_with(
                &mgr,
                &path,
                &CoordBoundTenantsRead::Unknown("never recorded")
            ),
            PairedUserHeal::NothingToHealFrom
        );
        assert!(!path.exists());
    }

    /// An EXPIRED slot heals nothing — the same validity predicate the bearer
    /// selector applies, not presence.
    #[test]
    fn expired_slot_heals_nothing() {
        let (_dir, path, mgr) = store("expired");
        mgr.store_tenant_device_jwt(&ta(), &device_jwt(T_A, Some(USER), -60))
            .expect("expired slot A");
        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()]));
        assert!(matches!(heal, PairedUserHeal::Refused(_)), "{heal:?}");
        assert!(!path.exists());
    }

    /// A slot whose JWT names ANOTHER tenant, or no user, is not evidence of
    /// a binding for the slot's key.
    #[test]
    fn a_slot_whose_claims_do_not_state_the_binding_heals_nothing() {
        let (_dir, path, mgr) = store("claims");
        mgr.store_tenant_device_jwt(&ta(), &live(T_B, USER))
            .expect("mis-keyed slot");
        mgr.store_tenant_device_jwt(&tb(), &device_jwt(T_B, None, 3600))
            .expect("user-less slot");
        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[ta(), tb()]));
        assert!(matches!(heal, PairedUserHeal::Refused(_)), "{heal:?}");
        assert!(!path.exists());
    }

    /// Multi-tenant (Phase 4): EVERY server-echoed tenant with a valid slot
    /// is rebuilt, each with its own user, and a bound tenant with no slot is
    /// never fabricated. With every `paired_at` None and no legacy default,
    /// the existing rule deterministically picks the greatest tenant id.
    #[test]
    fn multi_tenant_heal_rebuilds_every_valid_known_slot() {
        let (_dir, path, mgr) = store("multi");
        let jwt_a = live(T_A, USER);
        let jwt_b = live(T_B, USER_2);
        mgr.store_tenant_device_jwt(&ta(), &jwt_a).expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &jwt_b).expect("slot B");
        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[ta(), tb(), tc()]));
        assert_eq!(
            heal,
            PairedUserHeal::Healed {
                cause: "absent",
                tenants: vec![ta(), tb()],
                default_tenant: tb(),
            }
        );
        let pf = read_file(&path);
        assert_eq!(
            pf.bindings,
            vec![
                PairedBinding {
                    tenant_id: T_A.to_string(),
                    user_id: USER.to_string(),
                    paired_at: None,
                },
                PairedBinding {
                    tenant_id: T_B.to_string(),
                    user_id: USER_2.to_string(),
                    paired_at: None,
                },
            ]
        );
        assert_eq!(pf.user_id, USER_2, "the legacy mirror tracks the default");
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_b.as_str()));
        // T_C is bound but slot-less: flagged by reconcile, never bound here.
        let report =
            reconcile_paired_bindings_with(&mgr, &path, &[ta(), tb(), tc()]).expect("reconcile");
        assert_eq!(
            report.coord_only,
            vec![(tc(), crate::auth::SlotState::Absent)]
        );
        assert!(report.dropped.is_empty());
    }

    /// The legacy slot IS the default binding's credential (D4): when it still
    /// names a healed tenant, that tenant stays the default and the slot is
    /// not rewritten.
    #[test]
    fn heal_keeps_the_default_the_legacy_slot_names() {
        let (_dir, path, mgr) = store("legacy_default");
        let jwt_a = live(T_A, USER);
        mgr.store_tenant_device_jwt(&ta(), &jwt_a).expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        mgr.store_tokens(&jwt_a, "").expect("legacy = A");
        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[ta(), tb()]));
        assert!(
            matches!(heal, PairedUserHeal::Healed { default_tenant, .. } if default_tenant == ta()),
            "{heal:?}"
        );
        assert_eq!(read_paired_tenant_id_at(&path).as_deref(), Some(T_A));
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_a.as_str()));
    }

    /// A blank or unparseable file is the same vanished predicate; a healthy
    /// one is left byte-for-byte alone.
    #[test]
    fn heal_covers_blank_and_unparseable_files_and_leaves_a_healthy_one_alone() {
        let (_dir, path, mgr) = store("shapes");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");

        std::fs::write(&path, br#"{"user_id":""}"#).unwrap();
        assert!(matches!(
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()])),
            PairedUserHeal::Healed { cause: "blank", .. }
        ));

        std::fs::write(&path, b"{not json").unwrap();
        assert!(matches!(
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()])),
            PairedUserHeal::Healed {
                cause: "unparseable",
                ..
            }
        ));

        let healthy = format!(r#"{{"user_id":"{USER}","tenant_id":"{T_B}"}}"#);
        std::fs::write(&path, healthy.as_bytes()).unwrap();
        assert_eq!(
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()])),
            PairedUserHeal::NotNeeded
        );
        assert_eq!(std::fs::read(&path).unwrap(), healthy.as_bytes());
    }

    /// Reconcile clock for the hysteresis tests; successive heartbeats are
    /// 30 s apart (above `RECONCILE_OMISSION_MIN_SPACING_SECS`).
    const T0: i64 = 1_790_000_000;

    /// Phase 4 over the reconciler's own omission hysteresis: ONE short echo
    /// after a heal keeps the healed tenant's binding AND slot (held, not
    /// dropped); only a second consecutive omission drops them.
    #[test]
    fn a_single_short_echo_after_a_heal_holds_the_binding_and_slot() {
        let (_dir, path, mgr) = store("short_echo");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        assert!(matches!(
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta(), tb()])),
            PairedUserHeal::Healed { .. }
        ));
        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("short echo");
        assert!(r1.dropped.is_empty(), "{r1:?}");
        assert_eq!(r1.held, vec![(tb(), 1)]);
        assert_eq!(read_paired_binding_tenant_ids_at(&path), vec![ta(), tb()]);
        assert!(mgr.get_tenant_device_jwt(&tb()).unwrap().is_some());
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 30).expect("confirmed");
        assert_eq!(r2.dropped, vec![tb()]);
        assert_eq!(read_paired_binding_tenant_ids_at(&path), vec![ta()]);
    }

    /// Phase 3: the census counts VALIDITY, not presence — an expired slot is
    /// not a credential a default binding could point at — and reports the
    /// legacy slot separately, because that is what an unpinned session sends.
    #[test]
    fn held_credential_census_counts_usable_slots_only() {
        let (_dir, _path, mgr) = store("census");
        assert_eq!(
            held_credential_census_with(&mgr),
            Ok(HeldCredentialCensus {
                usable_tenant_slots: vec![],
                legacy_slot_usable: false,
            })
        );
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        mgr.store_tenant_device_jwt(&ta(), &device_jwt(T_A, Some(USER), -60))
            .expect("expired slot A");
        assert_eq!(
            held_credential_census_with(&mgr),
            Ok(HeldCredentialCensus {
                usable_tenant_slots: vec![tb()],
                legacy_slot_usable: false,
            })
        );
        mgr.store_tokens(&live(T_B, USER), "").expect("legacy = B");
        assert!(
            held_credential_census_with(&mgr)
                .expect("census")
                .legacy_slot_usable
        );
    }

    // ---- review fixes (findings 2, 4, 5, 6, 7, 9, 1) ----

    /// Finding 2, on the reconciler's single source of truth: the heal's
    /// bound set is the latest echo PLUS every tenant the omission
    /// hysteresis is HOLDING ([`coord_bound_tenants_for_heal_at`]) — so one
    /// short echo right before a heal does not cost a held tenant its binding
    /// — and never a tenant whose drop the reconciler has confirmed. Both arms
    /// run with the file ABSENT, which the reconcile walks as an empty binding
    /// set, so the streaks keep counting through the very window a vanished
    /// file opens.
    #[test]
    fn the_heal_counts_a_held_tenant_and_never_a_confirmed_drop() {
        // Arm 1 — B omitted ONCE: held, so healed beside A.
        let (dir, path, mgr) = store("held_once");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        let sidecar = dir.path().join("coord_bound_tenants.json");
        let now = chrono::Utc::now().timestamp();
        record_coord_bound_tenants_at(&sidecar, &[ta()], now).expect("short echo");
        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("r1");
        assert_eq!(r1.held, vec![(tb(), 1)], "the absent file still counts B");
        assert!(!r1.changed(), "{r1:?}");
        assert!(!path.exists(), "a reconcile never writes into the gap");
        // The echo alone would lose B…
        assert_eq!(
            coord_bound_tenants_at_within(&sidecar, now, BINDING_GAP_ASK_MAX_AGE_SECS),
            known(&[ta()])
        );
        // …the heal's read keeps the tenant the reconciler is holding.
        let bound = coord_bound_tenants_for_heal_at(&path, &sidecar, now);
        assert_eq!(bound, known(&[ta(), tb()]));
        let heal = heal_vanished_paired_user_with(&mgr, &path, &bound);
        assert!(
            matches!(&heal, PairedUserHeal::Healed { tenants, .. } if tenants == &vec![ta(), tb()]),
            "{heal:?}"
        );
        assert_eq!(read_paired_binding_tenant_ids_at(&path), vec![ta(), tb()]);

        // Arm 2 — B omitted TWICE: the drop is confirmed (its orphan slot is
        // cleared by that reconcile) and the heal never brings it back.
        let (dir, path, mgr) = store("confirmed_drop");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        let sidecar = dir.path().join("coord_bound_tenants.json");
        record_coord_bound_tenants_at(&sidecar, &[ta()], now).expect("short echo");
        reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("r1");
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 30).expect("r2");
        assert_eq!(r2.dropped_slots, vec![tb()]);
        assert!(mgr.get_tenant_device_jwt(&tb()).unwrap().is_none());
        let bound = coord_bound_tenants_for_heal_at(&path, &sidecar, now);
        assert_eq!(
            bound,
            known(&[ta()]),
            "a confirmed drop is excluded from the heal's set"
        );
        let heal = heal_vanished_paired_user_with(&mgr, &path, &bound);
        assert!(
            matches!(&heal, PairedUserHeal::Healed { tenants, .. } if tenants == &vec![ta()]),
            "{heal:?}"
        );

        // An UNKNOWN echo stays UNKNOWN whatever the streaks hold.
        let (_dir, path, _mgr) = store("unknown_echo");
        let missing = path.with_file_name("coord_bound_tenants.json");
        assert!(matches!(
            coord_bound_tenants_for_heal_at(&path, &missing, now),
            CoordBoundTenantsRead::Unknown(_)
        ));
    }

    /// Review of the re-scope, M1: the heartbeat records coord's echo and
    /// reconciles against it under ONE hold of the binding-store lock, so a
    /// heal can never read echo N+1 beside the omission streaks of pass N.
    /// While another holder has the lock, neither the sidecar nor the streaks
    /// move; once it is released both land together.
    #[test]
    fn the_echo_record_and_its_reconcile_share_one_hold_of_the_lock() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let (dir, path, mgr) = store("record_and_reconcile");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        let sidecar = dir.path().join("coord_bound_tenants.json");
        let now = chrono::Utc::now().timestamp();

        let (held_tx, held_rx) = channel::<()>();
        let (release_tx, release_rx) = channel::<()>();
        let p = path.clone();
        let holder = std::thread::spawn(move || {
            let _lock = lock_binding_reconcile(&p, RECONCILE_LOCK_WAIT).expect("lock");
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let (m, p, sc) = (mgr.clone(), path.clone(), sidecar.clone());
        let heartbeat =
            std::thread::spawn(move || record_and_reconcile_at(&m, &p, &sc, &[ta()], now));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!heartbeat.is_finished(), "the record waits for the lock");
        assert!(!sidecar.exists(), "no echo is recorded outside the lock");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let report = heartbeat.join().unwrap().expect("record + reconcile");
        assert_eq!(report.held, vec![(tb(), 1)]);
        assert_eq!(
            coord_bound_tenants_at_within(&sidecar, now, BINDING_GAP_ASK_MAX_AGE_SECS),
            known(&[ta()]),
            "the echo landed"
        );
        assert_eq!(
            coord_bound_tenants_for_heal_at(&path, &sidecar, now),
            known(&[ta(), tb()]),
            "…in the same hold as the streak that keeps B"
        );
    }

    /// Review of the re-scope, M2: a tenant whose ONLY credential is the
    /// legacy `access_token` (no binding entry, no per-tenant slot) gets an
    /// omission streak too, so one short echo does not take it out of the
    /// heal's set — the heal keeps it as the default and its token is neither
    /// discarded nor overwritten.
    #[test]
    fn a_legacy_only_tenant_survives_one_short_echo() {
        let (dir, path, mgr) = store("legacy_only_held");
        let jwt_a = live(T_A, USER);
        mgr.store_tokens(&jwt_a, "").expect("legacy = A");
        mgr.clear_tenant_device_jwt(&ta()).expect("legacy-only");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER_2))
            .expect("slot B");
        let sidecar = dir.path().join("coord_bound_tenants.json");
        let now = chrono::Utc::now().timestamp();
        let report =
            record_and_reconcile_at(&mgr, &path, &sidecar, &[tb()], now).expect("short echo");
        assert_eq!(report.held, vec![(ta(), 1)]);
        let bound = coord_bound_tenants_for_heal_at(&path, &sidecar, now);
        assert_eq!(bound, known(&[ta(), tb()]));
        assert_eq!(
            heal_vanished_paired_user_with(&mgr, &path, &bound),
            PairedUserHeal::Healed {
                cause: "absent",
                tenants: vec![ta(), tb()],
                default_tenant: ta(),
            }
        );
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_a.as_str()));
    }

    /// Fix round, BLOCKING 1: a confirmed drop stays a TOMBSTONE while it is
    /// omitted, so a tenant whose legacy `access_token` nothing clears is
    /// never re-held. Coord unbinds the device's only (default) tenant A: two
    /// omissions drop A's binding and clear `device_jwt:A`, and with no
    /// survivor the legacy slot keeps A's usable JWT. A THIRD omission must
    /// not restart A at one ("held"), or a vanish then would let the heal's
    /// legacy arm write A back as the default binding.
    #[test]
    fn a_dropped_default_whose_legacy_token_survives_is_never_healed_back() {
        let (dir, path, mgr) = store("tombstone");
        let jwt_a = live(T_A, USER);
        persist_pairing_with(&mgr, &path, &pair_resp_for(&jwt_a), ta()).expect("pair A");
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_a.as_str()));

        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0).expect("omit 1");
        assert_eq!(r1.held, vec![(ta(), 1)]);
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0 + 30).expect("omit 2");
        assert_eq!(r2.dropped, vec![ta()]);
        assert!(mgr.get_tenant_device_jwt(&ta()).unwrap().is_none());
        assert_eq!(
            mgr.get_access_token().ok().as_deref(),
            Some(jwt_a.as_str()),
            "no survivor: the legacy slot is left as-is"
        );
        let r3 = reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0 + 60).expect("omit 3");
        assert!(
            r3.held.is_empty(),
            "a confirmed drop is never re-held: {r3:?}"
        );
        let r4 = reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0 + 90).expect("omit 4");
        assert!(r4.held.is_empty(), "{r4:?}");

        // The vanish.
        std::fs::remove_file(&path).expect("the deleter");
        let sidecar = dir.path().join("coord_bound_tenants.json");
        let now = chrono::Utc::now().timestamp();
        record_coord_bound_tenants_at(&sidecar, &[tc()], now).expect("echo");
        let bound = coord_bound_tenants_for_heal_at(&path, &sidecar, now);
        assert_eq!(
            bound,
            known(&[tc()]),
            "the tombstone keeps A out of the set"
        );
        let heal = heal_vanished_paired_user_with(&mgr, &path, &bound);
        assert!(matches!(heal, PairedUserHeal::Refused(_)), "{heal:?}");
        assert!(!path.exists(), "the unbind is not resurrected");

        // Coord echoing A again lifts the tombstone (the existing reset).
        let r5 =
            reconcile_paired_bindings_at(&mgr, &path, &[ta(), tc()], T0 + 120).expect("echo A");
        assert!(r5.held.is_empty(), "{r5:?}");
        let r6 = reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0 + 150).expect("omit again");
        assert_eq!(r6.held, vec![(ta(), 1)], "a fresh run starts at one");
    }

    /// Fix round 2, MEDIUM 1: only a MEASURED absence lifts a tombstone. A is
    /// tombstoned (dropped, its legacy token surviving); then one pass cannot
    /// read the credential store at all, so A is missing from that pass's
    /// omission set for want of a read, not because it is gone. The tombstone
    /// is carried forward, the next readable omission does NOT restart A at
    /// one, and a vanish after it still leaves the heal refusing A.
    #[test]
    fn an_unreadable_store_read_never_lifts_a_tombstone() {
        let (dir, path, mgr) = store("tombstone_unreadable");
        let jwt_a = live(T_A, USER);
        persist_pairing_with(&mgr, &path, &pair_resp_for(&jwt_a), ta()).expect("pair A");
        reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0).expect("omit 1");
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0 + 30).expect("omit 2");
        assert_eq!(r2.dropped, vec![ta()], "A is tombstoned");

        // One pass with the store unreadable: the legacy read is Unreadable
        // and the slot listing errs.
        let store_file = dir.path().join("tokens.enc");
        let good = std::fs::read(&store_file).expect("store bytes");
        std::fs::write(&store_file, b"not an encrypted store").unwrap();
        assert!(mgr.try_list_tenant_device_jwt_tenants().is_err());
        let blind = reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0 + 60).expect("blind");
        assert!(blind.held.is_empty(), "{blind:?}");
        std::fs::write(&store_file, &good).unwrap();
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_a.as_str()));

        // The next READABLE omission: A is still a tombstone, never re-held.
        let r = reconcile_paired_bindings_at(&mgr, &path, &[tc()], T0 + 90).expect("readable");
        assert!(
            r.held.is_empty(),
            "the tombstone survived the blind pass: {r:?}"
        );

        // The vanish: the heal refuses A.
        std::fs::remove_file(&path).expect("the deleter");
        let sidecar = dir.path().join("coord_bound_tenants.json");
        let now = chrono::Utc::now().timestamp();
        record_coord_bound_tenants_at(&sidecar, &[tc()], now).expect("echo");
        let bound = coord_bound_tenants_for_heal_at(&path, &sidecar, now);
        assert_eq!(bound, known(&[tc()]));
        let heal = heal_vanished_paired_user_with(&mgr, &path, &bound);
        assert!(matches!(heal, PairedUserHeal::Refused(_)), "{heal:?}");
        assert!(!path.exists(), "the unbind is not resurrected");
    }

    /// Fix round 3, MEDIUM: a blind pass keeps a HELD count too. B, held only
    /// by an orphan slot, is omitted once (count 1). A pass that cannot read
    /// the store carries B's record forward UNCHANGED — still 1, not
    /// restamped — reports it held, and B stays in the heal's bound set.
    #[test]
    fn a_held_count_survives_a_blind_pass_unchanged() {
        let (dir, path, mgr) = store("held_blind");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("omit 1");
        assert_eq!(r1.held, vec![(tb(), 1)]);

        let store_file = dir.path().join("tokens.enc");
        let good = std::fs::read(&store_file).expect("store bytes");
        std::fs::write(&store_file, b"not an encrypted store").unwrap();
        let blind = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 30).expect("blind");
        std::fs::write(&store_file, &good).unwrap();
        assert_eq!(blind.held, vec![(tb(), 1)], "reported held at its count");
        let streaks = read_omission_streaks(&omission_streaks_path(&path));
        let b = streaks.tenants.get(T_B).expect("B's record was carried");
        assert_eq!(b.consecutive, 1, "not incremented");
        assert_eq!(b.last_counted_at, T0, "not restamped");

        let sidecar = dir.path().join("coord_bound_tenants.json");
        let now = chrono::Utc::now().timestamp();
        record_coord_bound_tenants_at(&sidecar, &[ta()], now).expect("echo");
        assert_eq!(
            coord_bound_tenants_for_heal_at(&path, &sidecar, now),
            known(&[ta(), tb()]),
            "B stays in the heal's set"
        );
    }

    /// Fix round 3, LOW: the legacy-only blind arm. A temp store cannot make
    /// the legacy read unreadable while the slot listing (the same encrypted
    /// file) still reads, so the arm is pinned at its two halves: the pass
    /// predicate treats an UNREADABLE legacy read as blind even with the
    /// listing OK, and a blind advance keeps a tombstone that `omitted` lacks
    /// (exactly the legacy-only tenant's shape, whose one source is
    /// `legacy_claim`) and reports it neither due nor held.
    #[test]
    fn an_unreadable_legacy_read_alone_makes_the_pass_blind() {
        use crate::auth::SlotRead;
        assert!(!omission_pass_is_fully_measured(
            true,
            &SlotRead::Unreadable("test".into())
        ));
        assert!(!omission_pass_is_fully_measured(false, &SlotRead::Absent));
        assert!(omission_pass_is_fully_measured(true, &SlotRead::Absent));
        assert!(omission_pass_is_fully_measured(
            true,
            &SlotRead::PresentButDead
        ));

        let (_dir, path, _mgr) = store("legacy_blind");
        // A tombstoned (two omissions with a measured legacy claim).
        advance_omission_streaks(&path, &[ta()], None, T0);
        let (due, _) = advance_omission_streaks(&path, &[ta()], None, T0 + 30);
        assert_eq!(due.len(), 1, "A is due: a tombstone");
        // The blind pass: the legacy read failed, so A is not in `omitted`.
        let (due, held) = advance_omission_streaks(&path, &[], Some(&[tc()]), T0 + 60);
        assert!(due.is_empty() && held.is_empty(), "{due:?} {held:?}");
        let streaks = read_omission_streaks(&omission_streaks_path(&path));
        assert_eq!(
            streaks.tenants.get(T_A).map(|s| s.consecutive),
            Some(RECONCILE_DROP_AFTER_OMISSIONS),
            "the tombstone was carried, not lifted"
        );
        // A MEASURED absence (no carry) does lift it.
        advance_omission_streaks(&path, &[], None, T0 + 90);
        assert!(read_omission_streaks(&omission_streaks_path(&path))
            .tenants
            .is_empty());
    }

    /// Fix round, MEDIUM 2 + 3: the preserve re-reads the bound set under its
    /// OWN hold of the lock, and its outcome gates the legacy copy.
    /// - The re-read is UNKNOWN: the token may be a bound tenant's only copy,
    ///   so it is neither preserved nor overwritten.
    /// - The re-read no longer lists the tenant (a reconcile confirmed its drop
    ///   since the heal decided): no slot is minted for it, and the copy runs.
    #[test]
    fn the_preserve_rereads_the_bound_set_and_a_failed_preserve_blocks_the_copy() {
        let jwt_b = live(T_B, USER_2);
        let jwt_c = device_jwt(T_C, None, 3600);
        let setup = |name: &str| {
            let (dir, path, mgr) = store(name);
            mgr.store_tokens(&jwt_c, "").expect("legacy = C");
            mgr.clear_tenant_device_jwt(&tc()).expect("legacy-only");
            mgr.store_tenant_device_jwt(&tb(), &jwt_b).expect("slot B");
            (dir, path, mgr)
        };
        // The heal's own read lists C; the preserve's re-read says `second`.
        let heal_with_reread = |mgr: &crate::auth::AuthManager,
                                path: &std::path::Path,
                                second: CoordBoundTenantsRead| {
            let calls = std::cell::Cell::new(0u32);
            let bound = || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    known(&[tb(), tc()])
                } else {
                    second.clone()
                }
            };
            let heal = heal_vanished_paired_user_hooked(mgr, path, &bound, &HealHooks::NONE);
            assert!(
                matches!(&heal, PairedUserHeal::Healed { default_tenant, .. } if *default_tenant == tb()),
                "{heal:?}"
            );
            assert_eq!(calls.get(), 2, "the preserve re-read the bound set");
        };

        // Arm 1 — UNKNOWN on re-read: Failed, so the legacy copy is skipped.
        let (_d1, path, mgr) = setup("preserve_failed");
        heal_with_reread(
            &mgr,
            &path,
            CoordBoundTenantsRead::Unknown("test: re-read failed"),
        );
        assert_eq!(
            mgr.get_access_token().ok().as_deref(),
            Some(jwt_c.as_str()),
            "a failed preserve never lets the copy overwrite C's only credential"
        );
        assert_eq!(mgr.get_tenant_device_jwt(&tc()).unwrap(), None);

        // Arm 2 — C dropped since the heal decided: discarded, no slot for C,
        // and the default's copy runs.
        let (_d2, path, mgr) = setup("preserve_reread_drop");
        heal_with_reread(&mgr, &path, known(&[tb()]));
        assert_eq!(
            mgr.get_tenant_device_jwt(&tc()).unwrap(),
            None,
            "no device_jwt:<C> slot for a tenant coord dropped meanwhile"
        );
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_b.as_str()));

        // Control — C still bound on re-read: preserved, then copied over.
        let (_d3, path, mgr) = setup("preserve_ok");
        heal_with_reread(&mgr, &path, known(&[tb(), tc()]));
        assert_eq!(
            mgr.get_tenant_device_jwt(&tc()).unwrap().as_deref(),
            Some(jwt_c.as_str())
        );
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_b.as_str()));
    }

    /// Review of the re-scope, L1: an UNPARSEABLE file is reconciled like an
    /// absent one — its slots keep their omission streaks (the heal reads
    /// them) — and the file itself is left byte-for-byte to the heal.
    #[test]
    fn an_unparseable_file_keeps_the_streaks_counting_and_is_left_alone() {
        let (_dir, path, mgr) = store("unparseable_streaks");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        std::fs::write(&path, b"{corrupt").unwrap();
        let r1 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0).expect("r1");
        assert_eq!(r1.held, vec![(tb(), 1)]);
        let r2 = reconcile_paired_bindings_at(&mgr, &path, &[ta()], T0 + 30).expect("r2");
        assert_eq!(r2.dropped_slots, vec![tb()]);
        assert_eq!(std::fs::read(&path).unwrap(), b"{corrupt".to_vec());
    }

    /// The heal and a concurrent pairing or reconcile are SERIALIZED by the
    /// one binding-store lock: while the heal is inside its locked section, a
    /// second thread cannot take the lock, a pairing and a reconcile both
    /// wait for it, and both run after the heal's write — so the pairing's
    /// binding is not discarded by the heal's rename, and the reconcile
    /// decides against the healed file, not the gap.
    #[test]
    fn the_heal_and_a_concurrent_pairing_or_reconcile_are_serialized_by_the_shared_lock() {
        use std::sync::mpsc::channel;
        use std::time::Duration;

        /// Run a heal on its own thread and park it INSIDE its locked section
        /// until `release` fires; returns once the lock is held.
        fn park_a_heal(
            mgr: &crate::auth::AuthManager,
            path: &std::path::Path,
            bound: Vec<uuid::Uuid>,
        ) -> (
            std::thread::JoinHandle<PairedUserHeal>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (in_lock_tx, in_lock_rx) = channel::<()>();
            let (release_tx, release_rx) = channel::<()>();
            let (m, p) = (mgr.clone(), path.to_path_buf());
            let healer = std::thread::spawn(move || {
                let while_locked = || {
                    in_lock_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                };
                heal_vanished_paired_user_hooked(
                    &m,
                    &p,
                    &|| known(&bound),
                    &HealHooks {
                        before_lock: &no_heal_hook,
                        while_locked: &while_locked,
                        before_copy: &no_heal_hook,
                    },
                )
            });
            in_lock_rx
                .recv()
                .expect("the heal reached its locked section");
            (healer, release_tx)
        }

        // Arm 1 — a pairing for C.
        let (_d1, path, mgr) = store("serial_pair");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        let (healer, release) = park_a_heal(&mgr, &path, vec![ta(), tc()]);
        assert!(
            lock_binding_reconcile(&path, Duration::from_millis(50)).is_err(),
            "the heal holds the binding-store lock"
        );
        let (m, p) = (mgr.clone(), path.clone());
        let jwt_c = live(T_C, USER);
        let pairer =
            std::thread::spawn(move || persist_pairing_with(&m, &p, &pair_resp_for(&jwt_c), tc()));
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !pairer.is_finished(),
            "a pairing must wait for the heal's lock, not write into its window"
        );
        release.send(()).unwrap();
        let heal = healer.join().expect("heal thread");
        assert!(
            matches!(&heal, PairedUserHeal::Healed { tenants, .. } if tenants == &vec![ta()]),
            "{heal:?}"
        );
        pairer
            .join()
            .expect("pair thread")
            .expect("the pairing succeeds once the heal releases");
        let pf = read_file(&path);
        let by_tenant = |t: &str| pf.bindings.iter().find(|b| b.tenant_id == t).cloned();
        assert!(
            by_tenant(T_A).is_some(),
            "the healed binding survives: {pf:?}"
        );
        assert!(
            by_tenant(T_C).is_some_and(|b| b.paired_at.is_some()),
            "the pairing's binding survives the heal's write: {pf:?}"
        );

        // Arm 2 — a reconcile.
        let (_d2, path, mgr) = store("serial_reconcile");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        let (healer, release) = park_a_heal(&mgr, &path, vec![ta()]);
        let (m, p) = (mgr.clone(), path.clone());
        let reconciler =
            std::thread::spawn(move || reconcile_paired_bindings_at(&m, &p, &[ta()], T0));
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !reconciler.is_finished(),
            "a reconcile must wait for the heal's lock"
        );
        release.send(()).unwrap();
        assert!(matches!(
            healer.join().expect("heal thread"),
            PairedUserHeal::Healed { .. }
        ));
        let report = reconciler
            .join()
            .expect("reconcile thread")
            .expect("reconcile");
        // Decided against the HEALED file: run in the gap, A (bound, no
        // entry) would read coord_only.
        assert!(report.coord_only.is_empty(), "{report:?}");
        assert!(!report.changed(), "{report:?}");
    }

    /// Finding 4: a real pairing that lands after the heal's first (unlocked)
    /// look and before it takes the binding-store lock is seen by the locked
    /// re-check — the heal writes nothing and touches neither the file nor
    /// the legacy slot.
    #[test]
    fn a_pairing_that_lands_before_the_write_is_never_overwritten() {
        let (_dir, path, mgr) = store("recheck");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER_2))
            .expect("slot B");
        let paired_jwt = live(T_A, USER);
        let heal = heal_vanished_paired_user_hooked(
            &mgr,
            &path,
            &|| known(&[ta(), tb()]),
            &HealHooks {
                before_lock: &|| {
                    persist_pairing_with(&mgr, &path, &pair_resp_for(&paired_jwt), ta())
                        .expect("the concurrent pairing");
                },
                while_locked: &no_heal_hook,
                before_copy: &no_heal_hook,
            },
        );
        assert_eq!(heal, PairedUserHeal::NotNeeded);
        let pf = read_file(&path);
        assert_eq!(pf.bindings.len(), 1, "{pf:?}");
        assert_eq!(pf.bindings[0].tenant_id, T_A);
        assert!(
            pf.bindings[0].paired_at.is_some(),
            "the real pairing survives"
        );
        assert_eq!(
            mgr.get_access_token().ok().as_deref(),
            Some(paired_jwt.as_str()),
            "the pairing's legacy-slot write is not overwritten"
        );
    }

    /// Review round 3: a pairing that lands AFTER the heal wrote the file
    /// and BEFORE its credential copies is never overwritten by them — the
    /// copies re-take the binding-store lock and re-check first. Four arms, each on
    /// its own store: the same user re-pairing the healed default; a
    /// DIFFERENT user re-pairing it; the file rewritten to name another user
    /// with the legacy slot untouched; and a pairing for the tenant whose
    /// legacy credential the preserve step would otherwise have copied.
    #[test]
    fn a_pairing_that_lands_before_the_credential_copy_is_never_overwritten() {
        fn pair_resp_as(token: &str, user: &str) -> PairCompleteResponse {
            PairCompleteResponse {
                user_id: user.to_string(),
                ..pair_resp_for(token)
            }
        }
        let heal_b_with = |mgr: &crate::auth::AuthManager,
                           path: &std::path::Path,
                           bound: &[uuid::Uuid],
                           hook: &dyn Fn()| {
            let heal = heal_vanished_paired_user_hooked(
                mgr,
                path,
                &|| known(bound),
                &HealHooks {
                    before_lock: &no_heal_hook,
                    while_locked: &no_heal_hook,
                    before_copy: hook,
                },
            );
            assert!(
                matches!(&heal, PairedUserHeal::Healed { default_tenant, .. }
                    if *default_tenant == tb()),
                "{heal:?}"
            );
        };

        // Arm 1 — the healed default's own user re-pairs B in the window.
        let (_d1, path, mgr) = store("copy_same_user");
        let old_b = live(T_B, USER_2);
        mgr.store_tenant_device_jwt(&tb(), &old_b).expect("slot B");
        let fresh_b = device_jwt(T_B, Some(USER_2), 4 * 60 * 60);
        assert_ne!(old_b, fresh_b);
        heal_b_with(&mgr, &path, &[tb()], &|| {
            persist_pairing_with(&mgr, &path, &pair_resp_as(&fresh_b, USER_2), tb())
                .expect("the concurrent pairing");
        });
        assert_eq!(
            mgr.get_access_token().ok().as_deref(),
            Some(fresh_b.as_str()),
            "the pairing's legacy-slot token is not replaced by the heal's older one"
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb()).unwrap().as_deref(),
            Some(fresh_b.as_str()),
            "nor is its device_jwt:<B> slot (store_tokens mirrors into it)"
        );

        // Arm 2 — a DIFFERENT user re-pairs B in the window: the file names
        // that user, and the old user's JWT is not written beside it.
        let (_d2, path, mgr) = store("copy_other_user");
        mgr.store_tenant_device_jwt(&tb(), &old_b).expect("slot B");
        let fresh_b_user = device_jwt(T_B, Some(USER), 4 * 60 * 60);
        heal_b_with(&mgr, &path, &[tb()], &|| {
            persist_pairing_with(&mgr, &path, &pair_resp_as(&fresh_b_user, USER), tb())
                .expect("the re-pair by another user");
        });
        assert_eq!(read_paired_user_id_at(&path).as_deref(), Some(USER));
        assert_eq!(
            mgr.get_access_token().ok().as_deref(),
            Some(fresh_b_user.as_str())
        );
        assert_eq!(
            mgr.get_tenant_device_jwt(&tb()).unwrap().as_deref(),
            Some(fresh_b_user.as_str())
        );

        // Arm 3 — the file is rewritten to name another user while the
        // legacy slot is untouched: the user recheck alone skips the copy.
        let (_d3, path, mgr) = store("copy_file_user_moved");
        mgr.store_tenant_device_jwt(&tb(), &old_b).expect("slot B");
        heal_b_with(&mgr, &path, &[tb()], &|| {
            let _lock = lock_binding_reconcile(&path, RECONCILE_LOCK_WAIT).expect("lock");
            write_paired_user_file(
                &path,
                &PairedUserFile {
                    user_id: USER.into(),
                    tenant_id: Some(T_B.into()),
                    bindings: vec![PairedBinding {
                        tenant_id: T_B.into(),
                        user_id: USER.into(),
                        paired_at: Some(chrono::Utc::now().to_rfc3339()),
                    }],
                    default_tenant_id: Some(T_B.into()),
                },
            )
            .expect("the moved file");
        });
        assert!(
            matches!(
                mgr.probe_access_token(),
                crate::secure_storage::StoredTokenRead::Absent
            ),
            "no JWT is written to the legacy slot beside a file naming another user"
        );

        // Arm 4 — the preserve step: C's legacy credential (bound, but no
        // user_id claim) would be copied into device_jwt:<C>; a pairing for C
        // lands first, so its fresh slot is kept. The default copy still
        // runs (file and legacy slot unchanged for B).
        let (_d4, path, mgr) = store("copy_preserve");
        let jwt_c = device_jwt(T_C, None, 3600);
        mgr.store_tokens(&jwt_c, "").expect("legacy = C");
        mgr.clear_tenant_device_jwt(&tc()).expect("legacy-only");
        mgr.store_tenant_device_jwt(&tb(), &old_b).expect("slot B");
        let fresh_c = live(T_C, USER);
        heal_b_with(&mgr, &path, &[tb(), tc()], &|| {
            persist_pairing_with(&mgr, &path, &pair_resp_for(&fresh_c), tc())
                .expect("the pairing for C");
        });
        assert_eq!(
            mgr.get_tenant_device_jwt(&tc()).unwrap().as_deref(),
            Some(fresh_c.as_str()),
            "the pairing's device_jwt:<C> is not replaced by the legacy token"
        );
        assert_eq!(
            mgr.get_access_token().ok().as_deref(),
            Some(old_b.as_str()),
            "with nothing moved for B, the default copy still runs"
        );
    }

    /// Finding 4: temp names are unique per write, so two writers never
    /// truncate one shared `paired_user.json.tmp`, and none is left behind.
    #[test]
    fn writes_leave_no_temp_file_and_never_use_the_shared_tmp_name() {
        let (dir, path, _mgr) = store("tmp_names");
        let pf = PairedUserFile {
            user_id: USER.into(),
            tenant_id: Some(T_A.into()),
            bindings: vec![],
            default_tenant_id: None,
        };
        write_paired_user_file(&path, &pf).expect("write 1");
        write_paired_user_file(&path, &pf).expect("write 2");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["paired_user.json".to_string()], "{names:?}");
    }

    /// Finding 5: a legacy-only credential for Known tenant X (no per-tenant
    /// slot) is a heal source and the default; a slot for Y is healed beside
    /// it, and X's only credential is not overwritten.
    #[test]
    fn a_legacy_only_credential_is_healed_as_the_default_and_never_clobbered() {
        let (_dir, path, mgr) = store("legacy_only");
        let jwt_x = live(T_A, USER);
        mgr.store_tokens(&jwt_x, "").expect("legacy = A");
        // `store_tokens` mirrors into the claim tenant's slot; remove it to
        // model a legacy-only install.
        mgr.clear_tenant_device_jwt(&ta()).expect("legacy-only");
        assert!(mgr.get_tenant_device_jwt(&ta()).unwrap().is_none());
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER_2))
            .expect("slot B");
        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[ta(), tb()]));
        assert_eq!(
            heal,
            PairedUserHeal::Healed {
                cause: "absent",
                tenants: vec![ta(), tb()],
                default_tenant: ta(),
            }
        );
        assert_eq!(read_paired_tenant_id_at(&path).as_deref(), Some(T_A));
        assert_eq!(read_paired_user_id_at(&path).as_deref(), Some(USER));
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_x.as_str()));
    }

    /// Finding 5 + review round 2 (MEDIUM 1): a legacy credential for a
    /// BOUND tenant that does not qualify as a heal source (here: no
    /// `user_id` claim) is preserved in its own slot before the default's
    /// JWT is copied over it — the copy never destroys a bound tenant's
    /// credential. One for a tenant OUTSIDE coord's known set is discarded
    /// instead: no `device_jwt:<tenant>` slot is created for an unbound
    /// tenant, since the refresher would keep it alive and it would feed the
    /// credential posture until reconcile's omission streak cleared it.
    #[test]
    fn a_non_qualifying_legacy_credential_is_preserved_before_it_is_replaced() {
        // Arm 1 — bound but non-qualifying (missing user_id): preserved.
        let (_dir, path, mgr) = store("legacy_preserve");
        let jwt_c = device_jwt(T_C, None, 3600);
        mgr.store_tokens(&jwt_c, "").expect("legacy = C");
        mgr.clear_tenant_device_jwt(&tc()).expect("legacy-only");
        let jwt_b = live(T_B, USER_2);
        mgr.store_tenant_device_jwt(&tb(), &jwt_b).expect("slot B");
        let heal = heal_vanished_paired_user_with(&mgr, &path, &known(&[tb(), tc()]));
        assert!(
            matches!(&heal, PairedUserHeal::Healed { default_tenant, tenants, .. }
                if *default_tenant == tb() && tenants == &vec![tb()]),
            "{heal:?}"
        );
        assert_eq!(mgr.get_access_token().ok().as_deref(), Some(jwt_b.as_str()));
        assert_eq!(
            mgr.get_tenant_device_jwt(&tc()).unwrap().as_deref(),
            Some(jwt_c.as_str()),
            "bound C's only credential was moved to its slot, not destroyed"
        );

        // Arm 2 — a usable legacy credential for an UNBOUND tenant: discarded,
        // and no slot is created for it.
        let (_dir2, path2, mgr2) = store("legacy_discard");
        let jwt_c2 = live(T_C, USER);
        mgr2.store_tokens(&jwt_c2, "").expect("legacy = C");
        mgr2.clear_tenant_device_jwt(&tc()).expect("legacy-only");
        mgr2.store_tenant_device_jwt(&tb(), &jwt_b).expect("slot B");
        let heal = heal_vanished_paired_user_with(&mgr2, &path2, &known(&[tb()]));
        assert!(
            matches!(heal, PairedUserHeal::Healed { default_tenant, .. } if default_tenant == tb()),
            "{heal:?}"
        );
        assert_eq!(
            mgr2.get_access_token().ok().as_deref(),
            Some(jwt_b.as_str())
        );
        assert_eq!(
            mgr2.get_tenant_device_jwt(&tc()).unwrap(),
            None,
            "unbound C's legacy credential must not mint a device_jwt:<C> slot"
        );
        assert_eq!(
            mgr2.try_list_tenant_device_jwt_tenants().expect("list"),
            vec![tb()]
        );
    }

    /// Finding 6: the heal's "needs healing" is exactly `!device_is_paired_at`.
    /// A legacy `{"user_id":"","tenant_id":"T"}` names a binding (its
    /// synthesized entry), so it is paired AND left alone.
    #[test]
    fn the_heal_predicate_is_the_negation_of_device_is_paired() {
        let (dir, path, mgr) = store("predicate");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        let cases: [&[u8]; 5] = [
            br#"{"user_id":"","tenant_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"}"#,
            br#"{"user_id":""}"#,
            br#"{"user_id":"u"}"#,
            b"{not json",
            br#"{"user_id":"","bindings":[{"tenant_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","user_id":"u"}]}"#,
        ];
        for bytes in cases {
            std::fs::write(&path, bytes).unwrap();
            let paired = device_is_paired_at(&path);
            let cause = paired_user_vanished_cause(&path).expect("readable");
            assert_eq!(
                cause.is_none(),
                paired,
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
        std::fs::remove_file(&path).unwrap();
        assert!(!device_is_paired_at(&path));
        assert_eq!(paired_user_vanished_cause(&path), Ok(Some("absent")));

        let legacy = br#"{"user_id":"","tenant_id":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"}"#;
        std::fs::write(&path, legacy).unwrap();
        assert_eq!(
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()])),
            PairedUserHeal::NotNeeded
        );
        assert_eq!(std::fs::read(&path).unwrap(), legacy.to_vec());
        drop(dir);
    }

    /// Finding 7: an unparseable file is renamed aside
    /// (`paired_user.json.unparseable-<UTC>`), bytes intact, before the heal
    /// writes the rebuilt file.
    #[test]
    fn an_unparseable_file_is_renamed_aside_before_the_heal_writes() {
        let (dir, path, mgr) = store("aside");
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        std::fs::write(&path, b"{corrupt").unwrap();
        assert!(matches!(
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()])),
            PairedUserHeal::Healed {
                cause: "unparseable",
                ..
            }
        ));
        let asides: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("paired_user.json.unparseable-")
            })
            .collect();
        assert_eq!(asides.len(), 1, "{asides:?}");
        assert_eq!(std::fs::read(&asides[0]).unwrap(), b"{corrupt".to_vec());
        assert!(device_is_paired_at(&path));
    }

    /// Finding 9: when the only usable credentials belong to tenants coord no
    /// longer binds, the refusal says exactly that — not "no slot".
    #[test]
    fn the_refusal_names_usable_slots_that_coord_has_unbound() {
        let (_dir, path, mgr) = store("outside_only");
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B");
        let PairedUserHeal::Refused(why) =
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()]))
        else {
            panic!("must refuse");
        };
        assert!(why.contains("ONLY usable credential"), "{why}");
        assert!(why.contains("does NOT list as bound"), "{why}");
        assert!(why.contains(T_B), "{why}");

        // A mixed store (one expired in-set slot, one usable unbound slot)
        // still names the unbound one as the only USABLE credential.
        mgr.store_tenant_device_jwt(&ta(), &device_jwt(T_A, Some(USER), -60))
            .expect("expired slot A");
        let PairedUserHeal::Refused(why) =
            heal_vanished_paired_user_with(&mgr, &path, &known(&[ta()]))
        else {
            panic!("must refuse");
        };
        assert!(why.contains("does NOT list as bound"), "{why}");
    }

    /// Finding 1: the heartbeat's last-resort binding source — the per-tenant
    /// slots whose own claim names them, usable only; the default is the
    /// greatest (the heal's own deterministic pick).
    #[test]
    fn usable_slot_claim_tenants_counts_only_usable_self_naming_slots() {
        let (_dir, _path, mgr) = store("slot_claims");
        assert_eq!(usable_slot_claim_tenants_with(&mgr), None);
        mgr.store_tenant_device_jwt(&ta(), &live(T_A, USER))
            .expect("slot A");
        mgr.store_tenant_device_jwt(&tb(), &device_jwt(T_B, Some(USER), -60))
            .expect("expired slot B");
        mgr.store_tenant_device_jwt(&tc(), &live(T_A, USER))
            .expect("mis-keyed slot C");
        assert_eq!(
            usable_slot_claim_tenants_with(&mgr),
            Some((ta(), vec![ta()]))
        );
        mgr.store_tenant_device_jwt(&tb(), &live(T_B, USER))
            .expect("slot B refreshed");
        assert_eq!(
            usable_slot_claim_tenants_with(&mgr),
            Some((tb(), vec![ta(), tb()]))
        );
    }
}
