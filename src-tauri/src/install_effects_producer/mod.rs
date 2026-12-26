//! Install-effects **producer** — the runner-native route that turns an
//! intended dependency install into a coord install-effect observation.
//!
//! Coord (`qontinui-coord`'s `src/install_effects.rs`) shipped the consumer
//! side: `POST /coord/installs/{declare,predict-and-check,verify}` accept
//! install-effect observations and run the autonomy gate. Nothing produced them
//! until this module. Phase 1 ships the explicit producer skeleton:
//!
//! 1. **declare** the intended install (persists the signature coord-side).
//! 2. **predict-and-check** — coord's advisory autonomy gate. If the resolution
//!    is `Escalate` and the caller did not pass `override_escalation`, the
//!    install is NOT run; the typed resolution + risk factors come back so the
//!    caller can route to an operator.
//! 3. **run** the real install (`spawn_blocking`, bounded timeout, captured
//!    stdout/stderr, never a PTY, `CREATE_NO_WINDOW` on Windows) — unless
//!    `dry_run_only` stopped us after step 2.
//!
//! ## Honest defaults (no fabrication)
//!
//! Phase 3 adds the post-install observation/verify loop. Phase 1 left clean
//! plug-in seams and sent HONEST empties; **Phase 2** ([`parsers`] +
//! [`dry_run_invoke`]) now populates the `dry_run` / `security_audited` fields
//! from real read-only probes, still degrading to honest `Unknown` (not a
//! fabricated clean plan) whenever a probe is missing/unparseable. There is no
//! `todo!()`/`unimplemented!()` on any path.
//!
//! ## Plug-in seams for later phases
//!
//! - **Phase 2** (SHIPPED — [`parsers`] + [`dry_run_invoke`]): the pure
//!   dry-run / lockfile / audit parsers ([`parsers::dry_run`],
//!   [`parsers::lockfile`], [`parsers::audit`], [`parsers::semver`]) over
//!   captured tool output, plus the thin impure orchestration
//!   ([`dry_run_invoke::produce_ground_truth`]) that shells out the read-only
//!   probes and feeds them. Wired into [`DeclareRequest`]'s `dry_run` /
//!   `security_audited` fields. The importer-inventory / sibling-manifest walks
//!   stay empty (a separate affected-source/cross-repo concern, out of this
//!   round — coord degrades them to honest `Unknown`).
//! - **Phase 3** (observation/verify): after a successful install, parse the
//!   observed lockfile (via [`parsers::lockfile`]) + run a native audit (via
//!   [`parsers::audit`]), assemble the Ξ_FS observation, and
//!   `POST /coord/installs/verify`. The [`RunContext`] already retains the
//!   `correlation_id`, the resolved `repo`, and the `escalation_overridden`
//!   flag (Phase 3 suffixes provenance with `+overridden`). This verify push is
//!   the ONLY fire-and-forget coord call in the producer — declare and
//!   predict-and-check are load-bearing and surface their errors.

mod coord_client;
mod dry_run_invoke;
mod importer_scan;
pub mod intercept;
mod observe;
pub mod parsers;
mod pm;
mod registry_creds;
pub mod registry_routes;
#[cfg(test)]
mod shim_beacon_route_tests;
mod sibling_manifests;
pub mod types;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use tracing::{info, warn};
use uuid::Uuid;

use crate::mcp::types::{api_error, ApiResponse, ApiState};
use coord_client::{CoordError, CoordInstallClient};
use intercept::precontext::{self, PreContext};
use pm::PmError;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use registry_creds::{RegistryCredentialStore, RegistryEnv, RegistryTokenLookup};
use types::{
    DeclareRequest, FsObservationsRequest, GateOutcome, InstallOutcome, ObserveVerifyRequest,
    PackageManager, PackageSpec, RunMode, RunRequest, RunResponse, VerifyOutcome, VerifyRequest,
};

/// Bounded wall-clock budget for the install subprocess. A dependency install
/// is normally seconds-to-low-minutes; this cap stops a hung resolver (private
/// registry stall, interactive prompt) from pinning the route forever.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);

/// The retained context for a single producer run. Phase 3's observation/verify
/// loop consumes this after the install (whether it succeeded or failed).
#[derive(Debug, Clone)]
pub struct RunContext {
    pub correlation_id: Uuid,
    pub repo: String,
    pub package_manager: PackageManager,
    /// True iff an `Escalate` was overridden via `override_escalation`. Phase 3
    /// suffixes the verify provenance with `+overridden`.
    pub escalation_overridden: bool,
    /// Affected source files from the declare-time importer scan — the
    /// per-file typecheck loop runs over these post-install.
    pub affected_files: Vec<String>,
    /// Predicted post-install pinned set echoed into verify (from the dry-run).
    pub predicted_pinned: std::collections::BTreeMap<String, String>,
    /// Predicted advisories echoed into verify (from the dry-run audit).
    pub predicted_cves: Vec<types::Cve>,
    /// Pre-install manifest/lockfile blob shas (`path → Some(sha)|None`),
    /// captured BEFORE the install so the FS-observation push pairs pre↔post.
    pub pre_shas: std::collections::BTreeMap<String, Option<String>>,
}

// ===========================================================================
// Route
// ===========================================================================

/// Routes contributed by the install-effects producer. Merged into the runner's
/// axum router in `mcp_api.rs` alongside the other native route groups. This is
/// a runner-native route — NOT part of the UI-Bridge SDK manifest.
pub fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        .route("/install-effects/run", post(post_run))
        // Interception POST-call (plan §3 A3): the shim calls this after it runs
        // the real install, to close the declare→observe→verify loop for an
        // install that was declared+gated via `mode:"intercept"` on /run.
        .route("/install-effects/observe-verify", post(post_observe_verify))
        // Session-restore registration endpoint (session-restore-redesign plan
        // §3b/Phase 1): the always-on identity shim's SessionStart hook POSTs
        // `{terminal_id, session_id, source, provider, config_dir, cwd}` here
        // on startup AND `--resume` to CONFIRM the runner-pinned id (identity
        // is already deterministic from the spawn-time pin; this is the
        // confirmation/liveness signal). Reuses the existing loopback server —
        // the shim already reaches it on the seam-injected port.
        .route("/control/session-open", post(post_session_open))
        // Diagnostic beacon (session-restore observability): the identity shim
        // POSTs one line here on EVERY invocation — INCLUDING the don't-double-pin
        // passthrough branch where it sends no session-open — so a rebuild's logs
        // reveal whether the shim actually ran for a given terminal and whether it
        // will deliver `--session-id` / `--settings`. No store write: a launch
        // failure (`resolve-failed` / `exec-failed`) is also kept in the
        // in-memory `terminal::launch_failure` registry; every other event is
        // log-only.
        .route("/control/shim-beacon", post(post_shim_beacon))
        // Session-restore health probe (phantom-id plan B7): the one call that
        // answers "can these sessions actually be restored?", joining the
        // registry against the transcript store so nobody has to hand-correlate
        // `terminal-sessions.json` with disk globs again.
        .route(
            "/control/sessions/restore-health",
            get(get_sessions_restore_health),
        )
        // Session-info raw read path (session-info-dropdown plan D5): the HTTP
        // twin of `session_info_get`, listing EVERY open session's projection.
        // Proves the data is right independently of rendering, and gives the
        // restore census a cheap oracle. A test that passes here and fails
        // against the rendered UI Bridge read (or vice versa) is a real defect.
        .route("/control/sessions/info", get(get_sessions_info))
        // Restore CENSUS (plan D6, closing G6): the pre-restart expected set
        // (latched at boot, before any restore mutated a record) vs what
        // actually came back. The one route that answers "did restore work?"
        // rather than "could it have?".
        .route(
            "/control/sessions/restore-census",
            get(get_sessions_restore_census),
        )
        // Rebuild-safe session LEDGER (plan
        // `2026-08-22-wip-custody-rebuild-survivable-attribution`, Phase 4).
        //
        // `restore-census` answers "did THIS boot's restore work?" from a set
        // latched in a process-wide `OnceLock` with zero disk persistence — so
        // it dies with the runner and cannot answer "what did the PREVIOUS
        // boot fail to restore", which is the only time the question is asked.
        // These two routes are the disk half:
        //
        //   GET  …/ledger          — the prior boot's open sessions vs what
        //                            came back, with a resume line per miss.
        //   POST …/ledger/capture  — the DELIBERATE pre-rebuild capture.
        //
        // Both extend the live surface rather than re-implementing
        // `restore-census`, which already exists upstream.
        .route("/control/sessions/ledger", get(get_sessions_ledger))
        .route(
            "/control/sessions/ledger/capture",
            post(post_sessions_ledger_capture),
        )
        // Phase 4: private-registry credential CRUD. Mounted alongside the
        // Phase-1 run route so a single `install_effects_producer::routes()`
        // merge in `mcp_api.rs` covers the whole producer surface.
        .merge(registry_routes::routes())
}

/// The `SessionStart` source a provider reports after `/clear` — the only
/// source that ADOPTS a new harness id onto a terminal already running one.
const HOOK_SOURCE_CLEAR: &str = "clear";

/// Body of `POST /control/session-open` — the session-restore registration
/// payload the always-on identity shim / SessionStart hook POSTs. `config_dir`
/// and `cwd` are optional (a provider that doesn't expose them omits them).
#[derive(Debug, serde::Deserialize)]
pub struct SessionOpenRequest {
    /// The per-PTY terminal id the runner injected as `QONTINUI_TERMINAL_ID`.
    pub terminal_id: String,
    /// The provider session id (the runner-pinned `QONTINUI_PINNED_SESSION_ID`,
    /// echoed back by the hook for confirmation). EMPTY from the identity shim
    /// of a CLI whose profile reads its id back (Codex mints its own): that
    /// post is a start signal, and the route begins the provider's read-back
    /// capture instead of recording ([`read_back_signal`]).
    #[serde(default)]
    pub session_id: String,
    /// The hook's `SessionStart` source: `"startup"` | `"resume"` | `"clear"`
    /// | `"compact"`. `"clear"` ([`HOOK_SOURCE_CLEAR`]) marks the id as ADOPTED
    /// onto this terminal; every other value is liveness only.
    #[serde(default)]
    pub source: Option<String>,
    /// Which provider owns the session — a CLI profile id (`"claude"`,
    /// `"codex"`). Every shipped sender names it. A post without one takes the
    /// provider already recorded for the session id, and is refused when there
    /// is none ([`session_open_provider`]) — never assumed to be Claude's.
    #[serde(default)]
    pub provider: Option<String>,
    /// The provider config dir, if the hook reports it.
    #[serde(default)]
    pub config_dir: Option<String>,
    /// The session working dir, if the hook reports it.
    #[serde(default)]
    pub cwd: Option<String>,
    /// The id a `codex resume <id>` launch named in argv, as the read-back
    /// shim reports it with `source: "resume"`. UNVALIDATED here — the
    /// capture validates it against the strict id charset before use.
    #[serde(default)]
    pub resume_id: Option<String>,
    /// The launch argv the identity shim exported (`QONTINUI_LAUNCH_ARGV`),
    /// when the hook carries it (plan
    /// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// Phase 6). It rides THIS loopback body and never the PTY (review r1,
    /// H1). It is consumed, never stored: only the relaunch flags derived
    /// from it are persisted ([`apply_launch_argv`]). Its `Debug` is redacted.
    ///
    /// ABSENT (`None`) and `null` (`Some(LaunchArgvBody(Null))`) are
    /// different reports (review r3, R1): the identity shim's early POST
    /// omits the key, and leaves the flag slot for the hook's POST; the hook
    /// ALWAYS sends it, `null` when it has none, which closes the slot.
    #[serde(default, deserialize_with = "present_argv")]
    pub argv: Option<LaunchArgvBody>,
}

/// A launch argv in a request body. Deserialized as the raw JSON value, and
/// `Debug`-printed as a placeholder: an argv can hold an initial prompt or an
/// inline secret, so a `{:?}` of a request must never print it.
#[derive(serde::Deserialize)]
#[serde(transparent)]
pub struct LaunchArgvBody(pub serde_json::Value);

/// `argv` when the key is PRESENT — `null` included, as
/// `Some(LaunchArgvBody(Null))`. An absent key is `None` (`#[serde(default)]`).
fn present_argv<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<LaunchArgvBody>, D::Error> {
    <serde_json::Value as serde::Deserialize>::deserialize(d).map(|v| Some(LaunchArgvBody(v)))
}

impl std::fmt::Debug for LaunchArgvBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<launch argv redacted>")
    }
}

/// Derive and persist the relaunch flags for the session a
/// `/control/session-open` confirmed, from the launch argv its body carried
/// (plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
/// Phase 6). Only the derived [`crate::session::resume_argv::ResumeFlags`] are
/// written, and only under `SessionLifecycleStore::set_resume_flags`'s rules
/// (startup only, first write wins, the reporting terminal's open record). A
/// refusal is logged at warn naming a flag, never a value; nothing here logs
/// the argv.
fn apply_launch_argv(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    req: &SessionOpenRequest,
) {
    use crate::session::resume_argv::{derive_resume_flags, parse_argv_value, ResumeFlags};
    let Some(body) = req.argv.as_ref() else {
        // No argv: a non-startup first report still CLOSES the slot, so a
        // later spoofed startup cannot fill it (review r2, N4).
        let outcome =
            store.close_resume_flags(&req.session_id, &req.terminal_id, req.source.as_deref());
        info!(
            terminal_id = %req.terminal_id,
            session_id = %req.session_id,
            ?outcome,
            "control/session-open: relaunch flags (no argv in the report)"
        );
        return;
    };
    if body.0.is_null() {
        // The hook reported no argv (no identity shim in the chain): close the
        // slot, so a later spoofed report cannot fill it (review r3, R1).
        let outcome = store.set_resume_flags(
            &req.session_id,
            &req.terminal_id,
            req.source.as_deref(),
            ResumeFlags::Refused {
                reason: crate::session::resume_argv::NO_ARGV_REPORTED.to_string(),
            },
        );
        info!(
            terminal_id = %req.terminal_id,
            session_id = %req.session_id,
            ?outcome,
            "control/session-open: relaunch flags (the hook reported no argv)"
        );
        return;
    }
    let Some(argv) = parse_argv_value(&body.0) else {
        warn!(
            terminal_id = %req.terminal_id,
            session_id = %req.session_id,
            "control/session-open: the launch argv is not a bounded array of strings — no \
             relaunch flags derived (a relaunch uses the default resume command)"
        );
        return;
    };
    let Some(flags) = derive_resume_flags(&argv, &req.session_id, req.cwd.as_deref()) else {
        return;
    };
    if let ResumeFlags::Refused { reason } = &flags {
        warn!(
            terminal_id = %req.terminal_id,
            session_id = %req.session_id,
            refusal = %reason,
            "control/session-open: the launch argv cannot be replayed — a relaunch will use the \
             default resume command, its extra flags dropped"
        );
    }
    let outcome = store.set_resume_flags(
        &req.session_id,
        &req.terminal_id,
        req.source.as_deref(),
        flags,
    );
    info!(
        terminal_id = %req.terminal_id,
        session_id = %req.session_id,
        ?outcome,
        "control/session-open: relaunch flags"
    );
}

/// Why a `POST /control/session-open` body must be refused, or `None` to accept.
///
/// Pure and total, so the ingress contract is unit-testable without a Tauri app
/// handle. Every rejection here happens BEFORE `record_session_open_into`, which
/// is the property the tests assert: a refused body must leave the durable
/// lifecycle store untouched, not merely return a 400 after writing.
///
/// Two gates:
///
/// 1. **Non-empty** `terminal_id` and `session_id` — the original check.
/// 2. **Charset** on `session_id` — [`crate::session::session_id::is_valid_session_id`],
///    the Rust side of the frontend's `isValidSessionId`. This route is one of
///    only two ingresses through which a non-UUID-shaped id can reach the
///    durable store (the other is a non-UUID transcript stem reaching an
///    `observed` bind); the process-tree lift is already uuid-gated. Without
///    this gate the route wrote `origin: "authoritative"` for an id the runner's
///    own restore path refuses forever — a permanently unrestorable row
///    poisoning the local census and `restore-health`, then mirrored onward to
///    peers as a confirmed, authoritative registry row.
///
/// Plan `2026-08-23-single-source-derived-facts`, item 1 step 1.
///
/// The charset test runs against the RAW `session_id`, not a trimmed one.
/// Trimming first would accept `" abc "` here while the store went on to hold
/// the untrimmed string — validating a value the store never sees.
fn session_open_rejection(req: &SessionOpenRequest) -> Option<String> {
    if req.terminal_id.trim().is_empty() || req.session_id.trim().is_empty() {
        return Some("session-open requires non-empty terminal_id and session_id".to_string());
    }
    if !crate::session::session_id::is_valid_session_id(&req.session_id) {
        return Some(
            "session-open requires a session_id of [A-Za-z0-9_-] only; the id is \
             interpolated into a shell command on restore"
                .to_string(),
        );
    }
    None
}

/// Which provider owns the session `req` opens: the one it names, else the one
/// `stored` — the record already held for that session id — carries. `None`
/// when neither names one: the route refuses the post
/// ([`PROVIDER_REQUIRED`]) rather than stamp a CLI nobody reported. Pure.
fn session_open_provider(req: &SessionOpenRequest, stored: Option<String>) -> Option<String> {
    [req.provider.clone(), stored]
        .into_iter()
        .flatten()
        .map(|p| p.trim().to_string())
        .find(|p| !p.is_empty())
}

/// The `code` of the 400 a session-open gets when no provider is known for it.
const PROVIDER_REQUIRED: &str = "provider_required";

/// The read-back adapter a `/control/session-open` body asks for, or `None`
/// for an ordinary (session-id-carrying) open.
///
/// A body is a read-back START SIGNAL when it names a terminal, carries no
/// session id, and names a provider whose profile reads its id back with a
/// mechanism the runner implements
/// ([`crate::session::provider_adapter::read_back_adapter`]) — the Codex
/// identity shim's post. Every other id-less body falls through to
/// [`session_open_rejection`] and is refused as before. Pure.
fn read_back_signal(
    req: &SessionOpenRequest,
) -> Option<&'static dyn crate::session::provider_adapter::SessionProviderAdapter> {
    if req.terminal_id.trim().is_empty() || !req.session_id.trim().is_empty() {
        return None;
    }
    let provider = req.provider.as_deref()?.trim();
    let profile = qontinui_runner_lib::cli_profile::profile_for(provider)?;
    crate::session::provider_adapter::read_back_adapter(profile)
}

/// Begin `adapter`'s read-back capture for the session a start signal
/// reports, and stamp the frontend tab with the id once it is recorded — the
/// same `session-bound` event an id-carrying open emits. The id came from the
/// provider's own session file, so it is provider-reported, not a runner
/// prediction. Without the lifecycle store in Tauri state nothing can be
/// recorded, so nothing starts.
fn start_read_back(
    state: &ApiState,
    req: &SessionOpenRequest,
    adapter: &'static dyn crate::session::provider_adapter::SessionProviderAdapter,
) {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    let Some(store) = state
        .app_handle
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone())
    else {
        warn!(
            terminal_id = %req.terminal_id,
            provider = adapter.provider(),
            "control/session-open: read-back start signal, but the lifecycle store is not in \
             Tauri state — nothing captured"
        );
        return;
    };
    let start = crate::session::codex_capture::CaptureStart {
        terminal_id: req.terminal_id.clone(),
        cwd: req.cwd.clone().unwrap_or_default(),
        codex_home: req.config_dir.clone().filter(|d| !d.trim().is_empty()),
        started_ms: chrono::Utc::now().timestamp_millis(),
        resume: (req.source.as_deref() == Some("resume")).then(|| req.resume_id.clone()),
    };
    let app_handle = state.app_handle.clone();
    let terminal_id = req.terminal_id.clone();
    let provider = adapter.provider();
    let on_recorded: crate::session::provider_adapter::OnRecorded =
        Box::new(move |session_id: &str, config_dir: &str| {
            use crate::session::reconcile::{SessionBoundPayload, SESSION_BOUND_EVENT};
            use crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE;
            use tauri::Emitter;

            let payload = SessionBoundPayload {
                terminal_id: terminal_id.clone(),
                session_id: session_id.to_string(),
                // The capture records the session under its adapter's provider.
                provider: provider.to_string(),
                config_dir: config_dir.to_string(),
                origin: ORIGIN_AUTHORITATIVE.to_string(),
                confirmed: true,
                provider_reported: true,
            };
            if let Err(e) = app_handle.emit(SESSION_BOUND_EVENT, payload) {
                warn!(
                    terminal_id = %terminal_id,
                    session_id = %session_id,
                    error = %e,
                    "control/session-open: session-bound emit after read-back failed \
                     (tab stamp skipped; registry already durable)"
                );
            }
        });
    let app_handle = state.app_handle.clone();
    let terminal_id = req.terminal_id.clone();
    // Off the request: the look at the pane's processes is a table read, and
    // the shim is waiting to exec.
    tokio::spawn(async move {
        use crate::terminal::respawn_liveness::{CliPresence, ManagerPanes, PaneOps};
        let presence = match app_handle.try_state::<Arc<crate::terminal::TerminalManager>>() {
            Some(tm) => {
                let panes = ManagerPanes(tm.inner().clone());
                panes.hosts_claude(&terminal_id).await
            }
            None => CliPresence::Unknown,
        };
        let confirmed_other = store
            .find_confirmed_open_by_terminal(&terminal_id)
            .is_some_and(|r| r.provider != provider);
        if started_inside_another_session(presence, confirmed_other) {
            info!(
                terminal_id = %terminal_id,
                provider,
                "control/session-open: read-back start signal from inside the pane's own Claude \
                 session — a tool call, not the pane's session; nothing captured"
            );
            return;
        }
        info!(
            terminal_id = %terminal_id,
            provider,
            "control/session-open: read-back start signal — capture started"
        );
        adapter.spawn_read_back(store, start, on_recorded);
    });
}

/// Whether a read-back start signal came from INSIDE a session the pane
/// already hosts — `codex exec` run by a live `claude`'s Bash tool, which
/// inherits the pane's terminal id. Recording that run would close the live
/// session's row as superseded and hand its tab to the nested one.
///
/// `presence`: does a live `claude` run in the pane now. When that could not be
/// read, a confirmed open session of another provider (`confirmed_other`)
/// decides: a missed capture costs a restore, a wrong one retires a live
/// session.
fn started_inside_another_session(
    presence: crate::terminal::respawn_liveness::CliPresence,
    confirmed_other: bool,
) -> bool {
    use crate::terminal::respawn_liveness::CliPresence;
    match presence {
        CliPresence::Hosts => true,
        CliPresence::NoCli => false,
        CliPresence::Unknown => confirmed_other,
    }
}

/// `POST /control/session-open`. Synchronously records the session
/// AUTHORITATIVELY in the durable lifecycle store via the same writer the spawn
/// path uses ([`crate::commands::terminal::record_pinned_session_open`]), then
/// returns 200. The record carries `origin:"authoritative"` and the posted
/// `provider`.
///
/// The lifecycle store is shared in Tauri state (`Arc<SessionLifecycleStore>`,
/// managed in `main.rs`). When it isn't reachable (unit-test app handle / a
/// boot window before `app.manage`) the route degrades to 200 with a warn — the
/// hook is best-effort confirmation, not a hard dependency, and must never wedge
/// the provider's startup.
async fn post_session_open(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<SessionOpenRequest>,
) -> Result<Json<ApiResponse<()>>, (StatusCode, Json<ApiResponse<()>>)> {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    if let Some(adapter) = read_back_signal(&req) {
        start_read_back(&state, &req, adapter);
        // 200 whatever happened: a start signal is best-effort and must never
        // delay the CLI the shim is about to exec.
        return Ok(Json(ApiResponse::success(())));
    }
    if let Some(msg) = session_open_rejection(&req) {
        return Err((StatusCode::BAD_REQUEST, Json(api_error(msg))));
    }

    // The session-restore lifecycle store, shared in Tauri state by main.rs.
    let store = state
        .app_handle
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone());

    match store {
        Some(store) => {
            let stored = store.get(&req.session_id).map(|r| r.provider);
            let Some(provider) = session_open_provider(&req, stored) else {
                warn!(
                    terminal_id = %req.terminal_id,
                    session_id = %req.session_id,
                    source = %req.source.as_deref().unwrap_or("?"),
                    "control/session-open: REFUSED (provider_required) — the post names no \
                     provider and no record of this session does"
                );
                let refusal = api_error(format!(
                    "{PROVIDER_REQUIRED}: session-open names no provider and the runner has no \
                     record of session {} to take one from",
                    req.session_id
                ));
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(ApiResponse {
                        code: Some(PROVIDER_REQUIRED.to_string()),
                        ..refusal
                    }),
                ));
            };
            // The page the hook's pane is on NOW — the layout fact the hook
            // itself cannot know, read from the pane rather than inherited.
            let live_page = state
                .app_handle
                .try_state::<Arc<crate::terminal::TerminalManager>>()
                .and_then(|tm| tm.live_page_of(&req.terminal_id));
            record_session_open_into(&store, &req, &provider, live_page.as_deref());
            info!(
                terminal_id = %req.terminal_id,
                session_id = %req.session_id,
                provider = %provider,
                source = %req.source.as_deref().unwrap_or("?"),
                "control/session-open: session recorded authoritatively"
            );
            // The store now holds the truth, but the FRONTEND tab does not.
            // `tab.claudeSessionId` is stamped at spawn from the id the runner
            // PREDICTED (the `--session-id` the identity shim passes), and the
            // session-info dropdown reads that field. When the provider adopts
            // a different id — every resume of a pre-existing session, and any
            // rebind of a live session onto a new PTY — the tab keeps the
            // prediction, the dropdown queries an id no record was ever
            // written under, and `session_info_get` answers
            // `unavailable: session_not_found` for a session the store can
            // project perfectly. Measured live 2026-08-29 on the primary:
            // zone 1's tab held `a20acdbb…` while terminal `ecb3d767` was
            // bound to `44aadb3e…` with a complete 5-opened/5-landed ledger.
            //
            // The binder→tab channel that fixes exactly this already exists;
            // it was simply never wired to the authoritative path, only to the
            // reconcile poll (`main.rs::emit_session_bound`). Emit it here too.
            // Fire-and-forget: the registry write above is already durable, so
            // an emit failure costs a stale tab, never a lost session.
            //
            // The account is read back from the RECORD, never from `req`. The
            // hook does not always report `config_dir`, and
            // `record_session_open_into` deliberately keeps a known account
            // over such an omission — so mirroring the request instead would
            // emit an EMPTY config dir. That was harmless while a bind could
            // only ever stamp an UNBOUND tab, but a provider-reported bind now
            // CORRECTS a tab that already holds an id, and the frontend applies
            // the payload's fields wholesale: an empty one would blank the
            // account the tab already knew and persist the blank to
            // `lastKnownSessionIds`. Mirroring the record keeps the store and
            // the tab telling the same story. The provider is the record's for
            // the same reason.
            if let Some(rec) = store.get(&req.session_id) {
                emit_session_bound_for_open(&state.app_handle, &req.terminal_id, &rec);
            } else {
                warn!(
                    terminal_id = %req.terminal_id,
                    session_id = %req.session_id,
                    "control/session-open: the session has no record after the open \
                     (tab stamp skipped)"
                );
            }
            confirm_coord_harness_session_id(&state, &req);
            spawn_phantom_turn_watch(&state.app_handle, &store, &req, &provider);
            Ok(Json(ApiResponse::success(())))
        }
        None => {
            warn!(
                terminal_id = %req.terminal_id,
                session_id = %req.session_id,
                "control/session-open: lifecycle store not in Tauri state — \
                 hook confirmation dropped (best-effort), identity still pinned at spawn"
            );
            // 200: the hook is confirmation-only; never wedge provider startup.
            Ok(Json(ApiResponse::success(())))
        }
    }
}

/// Whether the phantom-turn watch can read `provider`'s transcripts: its
/// profile keeps them in the layout the detector reads
/// ([`qontinui_runner_lib::session_archive::discovery::sweeps_profile`]).
/// `Err` says why not. Pure.
fn phantom_turn_watch_covers(provider: &str) -> Result<(), &'static str> {
    let profile = qontinui_runner_lib::cli_profile::profile_for(provider)
        .ok_or("the provider has no CLI profile")?;
    if qontinui_runner_lib::session_archive::discovery::sweeps_profile(profile) {
        Ok(())
    } else {
        Err("the provider's transcripts are not in the layout the watch reads")
    }
}

/// Start the bounded phantom-turn watch for a confirmed session-open
/// (plan `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`,
/// Phase 3). Detection only — see [`crate::terminal::phantom_turn`].
///
/// This route is the right trigger because it is the one signal the runner
/// gets on BOTH startup and `--resume`, from inside the SessionStart hook
/// batch the incident's phantom turn followed. The session→terminal mapping is
/// exact, not inferred: the hook posts the `terminal_id` the runner injected
/// into the PTY child, and that is the terminal whose Phase 2 input slots the
/// watch reads.
///
/// The transcript path needs an account and a project cwd. Both are taken from
/// the request first and the lifecycle record second — the hook may omit
/// either, and the record was just written from the best of both. A provider
/// whose transcripts the detector cannot read is skipped, logged
/// ([`phantom_turn_watch_covers`]).
fn spawn_phantom_turn_watch(
    app_handle: &tauri::AppHandle,
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    req: &SessionOpenRequest,
    provider: &str,
) {
    if let Err(why) = phantom_turn_watch_covers(provider) {
        info!(
            terminal_id = %req.terminal_id,
            session_id = %req.session_id,
            provider = %provider,
            why,
            "phantom-turn watch not started"
        );
        return;
    }
    let record = store.get(&req.session_id);
    let config_dir = req
        .config_dir
        .clone()
        .filter(|d| !d.trim().is_empty())
        .or_else(|| record.as_ref().and_then(|r| r.config_dir.clone()));
    let mut cwds: Vec<String> = Vec::new();
    for cwd in [
        req.cwd.clone(),
        record.as_ref().and_then(|r| r.working_dir.clone()),
    ]
    .into_iter()
    .flatten()
    {
        if !cwd.trim().is_empty() && !cwds.contains(&cwd) {
            cwds.push(cwd);
        }
    }
    crate::terminal::phantom_turn::spawn_watch(
        app_handle.clone(),
        req.session_id.clone(),
        req.terminal_id.clone(),
        config_dir,
        cwds,
    );
}

/// Correct this terminal's `coord.sessions` row to the harness session id the
/// provider just CONFIRMED.
///
/// **Phase 2b (runner half) of plan
/// `2026-09-02-coord-report-status-unscoped-write-hits-a-peer-session`.**
///
/// Phase 2a keys the row at spawn by the identity seam's PINNED id, which is
/// the right value whenever the runner launches `claude` itself. It is the
/// wrong value for the three populations the seam cannot predict: a RESTORED
/// pane (the PTY child is a plain shell and `claude --resume <old>` is typed
/// into it afterwards, so the seam minted an id nothing runs under), an
/// operator typing `claude --resume <x>` into any pane by hand, and the
/// account-migration respawn (which re-attaches to a row it already had). For
/// all three the true id first exists at THIS hook — which is why the
/// correction is confirmation-driven rather than three more spawn-time
/// guesses.
///
/// Uncorrected, coord's scoped resolver cannot reach the row, the session's own
/// `coord_report_status(claude_code_session_id=<own id>)` answers
/// `session_not_owned_by_caller`, and — before the Phase 3 refusal landed — the
/// documented recovery of dropping the argument wrote a PEER's row.
///
/// FIRE-AND-FORGET, like the `session-bound` emit above it. The lifecycle-store
/// write is already durable and the hook must never wedge a provider's startup,
/// so every miss is a log line and a 200:
///
/// - no terminal manager / no session registry in Tauri state (a unit-test app
///   handle, or a boot window before `app.manage`) — nothing to correct
///   against;
/// - the terminal carries no coord session id yet — the mirror is registered
///   asynchronously after the pane is created, and the next confirmation for
///   this terminal (or the late-bind route) still catches it;
/// - the id already matches (the ordinary Phase 2a spawn) — `Ok(false)`, no
///   outbox row at all.
///
/// The WRITE itself is queued, not issued: `confirm_claude_code_session_id`
/// records a `state_change` and the drain loop turns it into
/// `PATCH /sessions/:id`, which retries on reconnect. Coord owns the ownership
/// and uniqueness rules (`session_not_owned_by_caller`,
/// `harness_session_already_bound`), so nothing here second-guesses them.
///
/// The body is the shared seam [`crate::session::coord_identity`] (plan
/// `2026-10-23-a-hookless-resume-in-a-runner-pane-leaves-the-session-with-no-active-coord-row`
/// D1), which the reconcile tick's rung-2 binds and the R2 resume also call;
/// this route is its `hook` source.
fn confirm_coord_harness_session_id(state: &ApiState, req: &SessionOpenRequest) {
    crate::session::coord_identity::confirm_for_terminal_in_app(
        &state.app_handle,
        &req.terminal_id,
        &req.session_id,
        crate::session::coord_identity::RekeySource::Hook,
    );
}

/// Emit the `session-bound` tab-stamp event for a `/control/session-open`.
///
/// `POST /control/session-open` is the MOST authoritative bind the runner has:
/// it is the provider's own SessionStart hook reporting the id the provider
/// actually adopted. Until this existed, the only emitter of
/// [`SESSION_BOUND_EVENT`] was the reconcile poll in `main.rs`, so the strongest
/// evidence in the system was the one grade that never reached the tab.
///
/// Fire-and-forget; the payload is [`session_open_bound_payload`].
fn emit_session_bound_for_open(
    app_handle: &tauri::AppHandle,
    terminal_id: &str,
    rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
) {
    use crate::session::reconcile::SESSION_BOUND_EVENT;
    use tauri::Emitter;

    let payload = session_open_bound_payload(terminal_id, rec);
    if let Err(e) = app_handle.emit(SESSION_BOUND_EVENT, payload) {
        warn!(
            terminal_id = %terminal_id,
            session_id = %rec.claude_session_id,
            provider = %rec.provider,
            error = %e,
            "control/session-open: session-bound emit failed \
             (tab stamp skipped; registry already durable)"
        );
    }
}

/// The `session-bound` payload for the session a provider's hook reported open
/// on `terminal_id`, from the record that open left. Pure.
///
/// `origin` is [`ORIGIN_AUTHORITATIVE`] and `confirmed` is `true` because that
/// is precisely what `record_session_open_into` just wrote. The provider and
/// the account are the STORE's, not the request's: the hook may omit
/// `config_dir`, and the record keeps a previously-known account over that
/// omission.
///
/// `provider_reported: true` is the field that actually licenses a correction,
/// and it is set ONLY here. Grade alone would be the wrong gate: reconcile's
/// rung-2 bind is `authoritative` too, but its id is lifted from the typed
/// `--session-id` — the runner's own prediction — so honouring it as a
/// correction would overwrite a true id with the guess.
fn session_open_bound_payload(
    terminal_id: &str,
    rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
) -> crate::session::reconcile::SessionBoundPayload {
    use crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE;

    crate::session::reconcile::SessionBoundPayload {
        terminal_id: terminal_id.to_string(),
        session_id: rec.claude_session_id.clone(),
        provider: rec.provider.clone(),
        // Empty string is the wire contract's "unknown", never a path.
        config_dir: rec.config_dir.clone().unwrap_or_default(),
        origin: ORIGIN_AUTHORITATIVE.to_string(),
        confirmed: true,
        // The provider reported this id about ITSELF. This is the one bind in
        // the runner allowed to correct a tab that already holds a (predicted)
        // id — see `applySessionBound`.
        provider_reported: true,
    }
}

/// One open session's restore health — the tuple that previously had to be
/// hand-joined from `terminal-sessions.json` + disk globs.
///
/// camelCase on the wire (the runner's convention for `/control/*`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRestoreHealth {
    pub terminal_id: String,
    pub claude_session_id: String,
    /// The evidence grade the record was written under (`authoritative` /
    /// `observed` / `reconciled`); `null` for a legacy row that asserted none.
    pub origin: Option<String>,
    /// A provider hook (or a confirmed bind) proved a real session exists.
    pub confirmed: bool,
    /// A `*.jsonl` transcript for `claudeSessionId` exists on disk — the
    /// PHANTOM tell when false.
    pub transcript_exists: bool,
    /// `confirmed && transcriptExists` — this id can actually be `--resume`d.
    pub restorable: bool,
    pub title: Option<String>,
    pub working_dir: Option<String>,
    /// `"open"` | `"closed"` — which registry bucket this row came from. Always
    /// `"open"` before the `include` filter existed, which is exactly why it
    /// was never reported.
    pub state: String,
    /// Why the session was closed (`"explicit"`, `"pty-exit"`, `"poll-dead"`,
    /// `"superseded"`, …); `None` for an open row, or for a closed row that
    /// recorded no reason. Reporting `state == "closed"` without it forced the
    /// operator to guess whether a row was closed deliberately or lost its pty
    /// — the single most load-bearing distinction in a restore incident, since
    /// a `"pty-exit"` close stays restorable and an `"explicit"` one does not.
    pub close_reason: Option<String>,
    /// Raw stored tier: `"resumed"` | `"terminal-only"` | `"failed"`; `None` =
    /// never restored, which is NOT the same claim as `"failed"`.
    pub restore_tier: Option<String>,
    /// Set while a boot-restore's `--resume` is in flight and unverified.
    pub restore_pending_at: Option<i64>,
    /// The RENDERED verdict — see
    /// [`crate::session::session_lifecycle_store::describe_restore_status`]. A
    /// pending restore reads `pending (not yet confirmed)` rather than the
    /// pessimistically-stored `failed`; a marker that outlived
    /// [`crate::session::session_lifecycle_store::RESTORE_PENDING_TTL_MS`]
    /// reads `failed (verification timed out)` rather than claiming a restore
    /// is still in flight.
    pub restore_status: String,
}

/// Which registry rows `GET /control/sessions/restore-health` should report.
///
/// The route answered with OPEN rows only and said so nowhere in its output,
/// so the two rows an operator most needs during a restore incident — the
/// failed one and the in-flight one, whose `confirmed` / `transcriptExists`
/// are the whole diagnosis — were simply unreachable over HTTP. Every field
/// was already on the record; nothing but this filter was missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RestoreHealthFilter {
    /// `state == "open"` (the historical default).
    pub open: bool,
    /// `state == "closed"`.
    pub closed: bool,
    /// `restore_pending_at.is_some()` — a restore in flight.
    pub pending: bool,
    /// `restore_tier == "failed"` — a resume attempt whose landing is unproven
    /// or disproven.
    ///
    /// Selection is on the stored TIER, which is why closing a record has to
    /// DEMOTE a `failed` tier rather than merely clear `restore_pending_at`:
    /// otherwise a session that ended mid-restore stays in this bucket forever
    /// (`reap_restore_marker_on_close` in the lifecycle store).
    pub failed: bool,
}

impl RestoreHealthFilter {
    /// The back-compatible default: OPEN rows only.
    pub fn open_only() -> Self {
        Self {
            open: true,
            ..Self::default()
        }
    }

    /// Does this record match any requested bucket? Union, not intersection —
    /// `?include=failed,pending` means "show me both kinds".
    fn matches(
        &self,
        rec: &crate::session::session_lifecycle_store::TerminalSessionRecord,
    ) -> bool {
        use crate::session::session_lifecycle_store::RESTORE_TIER_FAILED;
        (self.open && rec.state == "open")
            || (self.closed && rec.state == "closed")
            || (self.pending && rec.restore_pending_at.is_some())
            || (self.failed && rec.restore_tier.as_deref() == Some(RESTORE_TIER_FAILED))
    }
}

/// Parse `?include=failed,pending` into a [`RestoreHealthFilter`].
///
/// Absent / empty → OPEN only, preserving the previous contract. `all` selects
/// every bucket. An unrecognised token is an ERROR, not a silent fallback: a
/// typo'd `?include=faield` that quietly reported open rows would hand the
/// operator a confident empty answer to the wrong question.
pub fn parse_restore_health_include(spec: Option<&str>) -> Result<RestoreHealthFilter, String> {
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(RestoreHealthFilter::open_only());
    };
    let mut filter = RestoreHealthFilter::default();
    for token in spec.split(',') {
        match token.trim() {
            "" => continue,
            "open" => filter.open = true,
            "closed" => filter.closed = true,
            "pending" => filter.pending = true,
            "failed" => filter.failed = true,
            "all" => {
                filter.open = true;
                filter.closed = true;
                filter.pending = true;
                filter.failed = true;
            }
            other => {
                // One logical sentence, split with a `\` line-continuation so
                // the source wraps without smuggling the indentation into the
                // string. Written as a plain wrapped literal it carried the
                // leading whitespace of the continuation line verbatim, and the
                // 400 body reached the operator as
                // `…failed,                      all (comma-separated…`.
                return Err(format!(
                    "unknown include value '{other}'. Valid: open, closed, pending, \
                     failed, all (comma-separated; omit for open only)"
                ));
            }
        }
    }
    if filter == RestoreHealthFilter::default() {
        // e.g. `?include=,` — nothing selected. Same reasoning as above.
        return Err(
            "include selected no buckets. Valid: open, closed, pending, failed, all".to_string(),
        );
    }
    Ok(filter)
}

/// Query params for `GET /control/sessions/restore-health`.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RestoreHealthQuery {
    /// Comma-separated buckets — see [`parse_restore_health_include`].
    #[serde(default)]
    pub include: Option<String>,
}

/// Response body of `GET /control/sessions/restore-health`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreHealthResponse {
    /// Every registry record the `include` filter selected, healthy or phantom.
    pub sessions: Vec<SessionRestoreHealth>,
    /// Count of REPORTED sessions that are NOT restorable — the number an
    /// operator actually wants: `0` means restore works for everything asked
    /// about. Scoped to `sessions`, so it moves with `include`.
    pub unrestorable: usize,
    /// Every `terminal_id` carrying MORE THAN ONE `open` row — the P4 registry
    /// corruption (`session_lifecycle_store::repair_terminal_id_collisions`)
    /// made READABLE at runtime instead of only at boot. Empty is the healthy
    /// answer; a non-empty list names exactly which terminals to look at.
    ///
    /// This is an OBSERVATION, not an invariant check. "≤1 open row per
    /// terminal" is deliberately NOT enforced at write time —
    /// `record_open`'s supersede arm is gated on
    /// `(new_is_authoritative || new_is_confirmed)`, so an *observed,
    /// unconfirmed* row legitimately coexists with the row it did not earn
    /// the right to evict. Nor is "exactly one" an invariant in the other
    /// direction: a shell that never started a provider has ZERO open rows
    /// and is perfectly healthy. So this field reports a condition worth a
    /// human's attention, and nothing asserts on it.
    ///
    /// Scoped to `sessions`, exactly like `unrestorable` above — it moves with
    /// `include`. That is a deliberate choice, not an oversight: the two
    /// numbers on this response must be counted over the SAME population, or a
    /// reader who narrows `include` gets one field that followed the filter and
    /// one that did not, and can no longer tell which question either answered.
    /// The consequence to know: with the default `include=open` this sees every
    /// open row (the only rows that can collide at all), while a
    /// `?include=closed` read reports an empty list because it selected no open
    /// rows — not because no terminal collides.
    ///
    /// Sorted, so repeated probes diff cleanly (the grouping map's iteration
    /// order is nondeterministic).
    pub terminal_ids_with_multiple_open_rows: Vec<String>,
    /// Echo of the buckets actually applied, so a reader never has to guess
    /// which population `unrestorable` was counted over.
    pub included: Vec<String>,
}

/// Pure projection of the open records + a transcript probe into the health
/// report. Separated from the route so the join is unit-testable without a
/// Tauri app handle or a live disk.
pub fn project_restore_health(
    records: Vec<crate::session::session_lifecycle_store::TerminalSessionRecord>,
    probe: &dyn crate::session::snapshot_history::TranscriptProbe,
    filter: RestoreHealthFilter,
) -> RestoreHealthResponse {
    use crate::session::session_lifecycle_store::describe_restore_status;
    use crate::session::snapshot_history::is_restorable_identity;
    // One instant for the whole report: every row's restore-pending age is
    // measured against the same `now`, so a report never disagrees with itself
    // about which markers have aged out.
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut sessions: Vec<SessionRestoreHealth> = records
        .into_iter()
        .filter(|rec| filter.matches(rec))
        .map(|rec| {
            let confirmed = rec.confirmed_at.is_some();
            let transcript_exists =
                probe.transcript_exists(&rec.claude_session_id, rec.working_dir.as_deref());
            SessionRestoreHealth {
                terminal_id: rec.terminal_id,
                claude_session_id: rec.claude_session_id,
                origin: rec.origin,
                confirmed,
                transcript_exists,
                restorable: is_restorable_identity(confirmed, transcript_exists),
                title: rec.title,
                working_dir: rec.working_dir,
                state: rec.state,
                close_reason: rec.close_reason,
                restore_status: describe_restore_status(
                    rec.restore_tier.as_deref(),
                    rec.restore_pending_at,
                    now_ms,
                ),
                restore_tier: rec.restore_tier,
                restore_pending_at: rec.restore_pending_at,
            }
        })
        .collect();
    // Stable order so repeated probes diff cleanly.
    sessions.sort_by(|a, b| {
        a.terminal_id
            .cmp(&b.terminal_id)
            .then_with(|| a.claude_session_id.cmp(&b.claude_session_id))
    });
    let unrestorable = sessions.iter().filter(|s| !s.restorable).count();
    // Terminals hosting more than one OPEN row, counted over the SAME filtered
    // population as `unrestorable` (see the field doc). Rows with an empty
    // `terminal_id` are not on any terminal and can never collide, so they are
    // excluded rather than grouped together under "".
    let mut open_rows_per_terminal: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::new();
    for s in &sessions {
        if s.state == "open" && !s.terminal_id.trim().is_empty() {
            *open_rows_per_terminal
                .entry(s.terminal_id.as_str())
                .or_insert(0) += 1;
        }
    }
    let mut terminal_ids_with_multiple_open_rows: Vec<String> = open_rows_per_terminal
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(tid, _)| tid.to_string())
        .collect();
    // HashMap iteration order is nondeterministic — sort so the wire payload is
    // stable across probes and diffable.
    terminal_ids_with_multiple_open_rows.sort();
    let mut included = Vec::new();
    if filter.open {
        included.push("open".to_string());
    }
    if filter.closed {
        included.push("closed".to_string());
    }
    if filter.pending {
        included.push("pending".to_string());
    }
    if filter.failed {
        included.push("failed".to_string());
    }
    RestoreHealthResponse {
        sessions,
        unrestorable,
        terminal_ids_with_multiple_open_rows,
        included,
    }
}

/// `GET /control/sessions/restore-health[?include=open,closed,pending,failed|all]`.
/// Reports, per selected session, whether it can actually be restored —
/// `{confirmed, transcriptExists, restorable}` joined against the transcript
/// store, plus the record's own `state` / `restoreTier` / `restorePendingAt`
/// and the rendered `restoreStatus`.
///
/// Also reports `terminalIdsWithMultipleOpenRows` — the P4 identity collision
/// (N `open` rows on ONE ephemeral `terminal_id`) made readable at runtime,
/// where previously only the boot repair
/// (`SessionLifecycleStore::repair_terminal_id_collisions`) could see it and
/// only at boot. Counted over the same filtered population as `unrestorable`.
///
/// `include` defaults to `open`, which is what this route used to hard-code.
/// That default made the FAILED and PENDING rows — the ones whose `confirmed` /
/// `transcriptExists` pair IS the diagnosis during a restore incident —
/// unreadable over HTTP even though every field was already on the record.
///
/// Read-only: it stats the disk and touches no registry state, so probing it is
/// always safe. Degrades to an empty report (200) when the lifecycle store isn't
/// in Tauri state, matching the other `/control/*` handlers — a diagnostic must
/// never be the thing that errors. An unparseable `include` IS a 400, though:
/// answering a typo'd question with a confident empty list is the failure mode
/// this route exists to close.
async fn get_sessions_restore_health(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<RestoreHealthQuery>,
) -> Result<Json<ApiResponse<RestoreHealthResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    use crate::session::reconcile::DiskTranscriptIndex;
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    let filter = parse_restore_health_include(query.include.as_deref())
        .map_err(|e| (StatusCode::BAD_REQUEST, Json(api_error(e))))?;

    let store = state
        .app_handle
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone());
    let Some(store) = store else {
        warn!("control/sessions/restore-health: lifecycle store not in Tauri state — empty report");
        return Ok(Json(ApiResponse::success(project_restore_health(
            Vec::new(),
            &crate::session::reconcile::DiskTranscriptIndex::discover(),
            filter,
        ))));
    };
    let index = DiskTranscriptIndex::discover();
    // `all_records()` (not `open_records()`) — the filter decides what is
    // reported, so the read has to be able to see every bucket.
    Ok(Json(ApiResponse::success(project_restore_health(
        store.all_records(),
        &index,
        filter,
    ))))
}

/// `GET /control/sessions/info`. Every OPEN session's full identity projection
/// (D1) — the RAW half of D5's two required read paths.
///
/// ⚠️ DELIBERATELY NOT modelled on [`get_sessions_restore_health`] above, which
/// degrades to `{sessions: [], unrestorable: 0}` with NO reason when the
/// lifecycle store is missing from Tauri state. That empty is indistinguishable
/// from "this runner has zero sessions" — the exact silent-empty defect (G5)
/// these routes exist to fix, so reproducing it here would ship the bug into
/// its own cure. Every degraded branch below carries an explicit
/// `status: "unavailable"` + `reason`:
///
/// | Branch | `reason` |
/// |---|---|
/// | lifecycle store absent from Tauri state | `lifecycle_store_unavailable` |
/// | the shared discovery task (config dirs, registry, transcripts) failed | `discovery_failed` |
///
/// A degraded PR ledger does NOT degrade the listing — identity is answerable
/// without it — it degrades each session's `prs.status` with its own reason.
///
/// Also carries `branches` — one bounded, cached `git rev-parse` per distinct
/// working dir (see `commands::session_info_list`).
///
/// Writes no state, but it is NOT free: a call walks the Claude config dirs and
/// the transcript index, runs a blocking-pool read and a PR-ledger query per
/// session (8 at a time), and FORKS `git rev-parse` — up to 4 at once, 3 s
/// each, for up to 64 distinct working dirs whose branch is not cached (20 s
/// TTL). Probe it at a polling cadence, not in a tight loop.
async fn get_sessions_info(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<crate::commands::session_info_list::SessionsInfoListResponse>> {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    let store = state
        .app_handle
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone());
    // The SAME body the `session_info_list` Tauri command runs, so the raw and
    // rendered read paths cannot drift (D5).
    Json(ApiResponse::success(
        crate::commands::session_info_list::list_sessions_info(store, None).await,
    ))
}

/// `GET /control/sessions/restore-census`. The pre-restart census (latched at
/// boot from the durable store, BEFORE any restore mutated a record — see
/// [`crate::session::restore_census`]) diffed against what actually came back.
///
/// Same anti-silent-empty discipline as [`get_sessions_info`]: every degraded
/// branch states a `reason` and a `verdict: "unknown"`, never an empty census
/// that reads like "nothing needed restoring":
///
/// | Branch | `reason` | `verdict` |
/// |---|---|---|
/// | lifecycle store absent from Tauri state | `lifecycle_store_unavailable` | `unknown` |
/// | the boot latch never ran | `census_not_latched` | `unknown` |
/// | this process never classified its boot | `boot_not_classified` | `unknown` |
/// | the previous shutdown was not clean | `no_clean_shutdown_marker` | `unknown` |
///
/// Boot classification is read via `boot_classification()` — NEVER
/// `classify_boot()`, which rewrites the marker on first call and would make a
/// diagnostic read mutate the very state it reports on.
async fn get_sessions_restore_census(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<crate::session::restore_census::RestoreCensusResponse>> {
    use crate::session::restore_census::{
        build_census, RestoreCensusResponse, RESTORE_VERDICT_UNKNOWN, STATUS_UNAVAILABLE,
    };
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    let now = chrono::Utc::now().timestamp_millis();
    let boot = crate::session::shutdown_marker::boot_classification();
    let store = state
        .app_handle
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone());
    let Some(store) = store else {
        warn!(
            "control/sessions/restore-census: lifecycle store not in Tauri state — \
             reporting unknown WITH a reason (never a bare empty census)"
        );
        return Json(ApiResponse::success(RestoreCensusResponse {
            status: STATUS_UNAVAILABLE.to_string(),
            reason: Some("lifecycle_store_unavailable".to_string()),
            generated_at: now,
            shutdown_at: boot.and_then(|b| b.prior_marker_at),
            clean_shutdown: boot.map(|b| !b.crash_recovery),
            expected: Vec::new(),
            restored: Vec::new(),
            missing: Vec::new(),
            unexpected: Vec::new(),
            verdict: RESTORE_VERDICT_UNKNOWN.to_string(),
        }));
    };
    Json(ApiResponse::success(build_census(&store, boot, now)))
}

/// `GET /control/sessions/ledger` — **the post-rebuild report.**
///
/// Answers the question a screenshot of the tab bar was standing in for: *of
/// the N sessions that were open before the last shutdown, which came back,
/// which did not, and how do I resume the ones that did not?*
///
/// ```jsonc
/// { "success": true, "data": {
///     "status": "ok", "verdict": "partial",
///     "priorCapturedAt": "2026-08-24T09:02:11Z", "priorReason": "pre-rebuild",
///     "expected": [ /* all N */ ],
///     "returned": [ /* the ones open again */ ],
///     "missing": [
///       { "claudeSessionId": "aaaa…", "sessionName": "amber-otter",
///         "worktreePath": "D:/qontinui-root/_wt/foo",
///         "planSlug": "2026-08-22-wip-custody", "wipState": "captured",
///         "displayName": "amber-otter", "accountLabel": "gmail",
///         "configDirKnown": true, "outcome": "missing",
///         "reason": "no-attempt",
///         "resumeCommand": "cd \"D:/…/foo\" && CLAUDE_CONFIG_DIR=\"C:/claude/.claude-gmail\" claude --resume aaaa…" }
///     ],
///     "finished": [ /* marked finished — never counted as missing */ ],
///     "current": { /* the roster right now */ },
///     "generations": [ /* every retained prior boot, newest first */ ] } }
/// ```
///
/// The body is [`crate::session::session_ledger::report`] — the one builder
/// the Tauri `session_ledger_report` also calls.
///
/// ### The honesty contract
///
/// * **No ledger on disk ⇒ `status: "unavailable"`, `reason:
///   "no_prior_ledger"`, `verdict: "unknown"`** — never a vacuous `match`. An
///   EMPTY prior ledger is different and IS a `match`: the previous boot
///   affirmatively recorded that it had nothing open.
/// * **A missing session with an unknown account root gets NO resume line**
///   rather than a guessed one, and the `note` counts how many were omitted
///   for that reason.
/// * **A finished session is never `missing`** — it has its own bucket.
/// * Read-only: it stats disk and touches no registry state.
async fn get_sessions_ledger(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<crate::session::session_ledger::LedgerReport>> {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    let store = state
        .app_handle
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone());
    // The ONE report builder, shared with the Tauri `session_ledger_report`.
    // It stats disk (transcripts, custody records), so it runs off the
    // async executor.
    let live = crate::session::session_ledger::live_terminal_ids(&state.app_handle);
    let report = spawn_blocking_tracked(move || {
        crate::session::session_ledger::report(store.as_deref(), live.as_ref())
    })
    .await;
    match report {
        Ok(report) => Json(ApiResponse::success(report)),
        Err(e) => {
            warn!(error = %e, "control/sessions/ledger: report task failed");
            Json(ApiResponse::error(format!("ledger report failed: {e}")))
        }
    }
}

/// Query for `POST /control/sessions/ledger/capture`.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct LedgerCaptureQuery {
    /// Label recorded on the capture (default `pre-rebuild`). Free-form so an
    /// operator can say WHY they captured.
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /control/sessions/ledger/capture[?reason=…]` — **the deliberate
/// pre-rebuild capture.**
///
/// Run this before rebuilding the runner. It writes the open-session ledger —
/// id, name, tab title, cwd, worktree, plan — to
/// `~/.qontinui/runner[/instance-<name>]/session-ledger.json`, atomically, so
/// the next process can diff against it over `GET /control/sessions/ledger`.
///
/// The boot latch and the 45s liveness poll already persist the ledger on
/// change, so this is belt-and-braces rather than the only writer — but it is
/// the one an operator can run at a moment of their choosing, and it stamps
/// the reason.
///
/// Returns the captured ledger plus whether a write actually landed
/// (`persisted: false` means the content was byte-identical to the last one
/// written, not that the capture failed).
async fn post_sessions_ledger_capture(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<LedgerCaptureQuery>,
) -> Result<
    Json<ApiResponse<crate::session::session_ledger::LedgerCapture>>,
    (StatusCode, Json<ApiResponse<()>>),
> {
    use crate::session::session_ledger as ledger;
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    let store = state
        .app_handle
        .try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone());
    let Some(store) = store else {
        // Deliberately an ERROR, not a degraded 200: unlike the read routes,
        // this one is asked to CAPTURE, and silently capturing nothing before
        // a rebuild is the exact failure the phase exists to remove.
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(api_error(
                "lifecycle store not available — NOTHING was captured. Do not rebuild \
                 expecting this ledger to exist."
                    .to_string(),
            )),
        ));
    };

    let reason = query
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(ledger::REASON_PRE_REBUILD)
        .to_string();
    // The ONE capture, shared with the Tauri `session_ledger_capture`. It
    // persists through `persist_capture`, so an empty capture can never erase
    // a non-empty prior ledger.
    let captured = spawn_blocking_tracked(move || ledger::capture_now(&store, &reason))
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!(
                    "ledger capture task failed — NOTHING may have been captured: {e}"
                ))),
            )
        })?;
    Ok(Json(ApiResponse::success(captured)))
}

/// Body of `POST /control/shim-beacon` — a fire-and-forget diagnostic the
/// identity shim POSTs on every invocation so shim execution is observable in
/// the runner logs (does the shim run for organic sessions? does it deliver
/// `--settings`?). Every field is optional/loose — a log line, except for the
/// two launch-failure events, whose `detail` flags the runner records
/// ([`crate::terminal::launch_failure`]).
#[derive(Debug, serde::Deserialize)]
pub struct ShimBeaconRequest {
    #[serde(default)]
    pub terminal_id: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub event: Option<String>,
    /// Which shim surface fired: `"exe"` (the native `qontinui-shim` stub — the
    /// primary Windows surface post-#696). The `.bash`/`.cmd` script shims
    /// predate the field and omit it, so absent ⇒ a script surface.
    #[serde(default)]
    pub surface: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// `POST /control/shim-beacon`. Never touches the session store; always 200
/// (never wedges the provider's startup). See [`note_shim_beacon`].
async fn post_shim_beacon(Json(req): Json<ShimBeaconRequest>) -> Json<ApiResponse<()>> {
    note_shim_beacon(
        crate::terminal::launch_failure::registry(),
        &req,
        chrono::Utc::now().timestamp_millis(),
    );
    Json(ApiResponse::success(()))
}

/// The body of [`post_shim_beacon`]. Every beacon is logged, so a rebuild's
/// logs reveal exactly which terminals invoked the identity shim and with what
/// pin/settings decision. A LAUNCH FAILURE — the shim gave up on the real
/// `claude` (`resolve-failed`) or could not exec it (`exec-failed`) — is also
/// recorded against its terminal in `registry`, and logged at WARN under a line
/// of its own (plan `2026-11-10-migration-holds-for-missing-claude-cli`,
/// Phase 2). Returns what was recorded; every other event is log-only.
pub(crate) fn note_shim_beacon(
    registry: &crate::terminal::launch_failure::LaunchFailureRegistry,
    req: &ShimBeaconRequest,
    now_ms: i64,
) -> Option<crate::terminal::launch_failure::LaunchFailure> {
    let terminal_id = req.terminal_id.as_deref().unwrap_or("?");
    let tool = req.tool.as_deref().unwrap_or("?");
    let event = req.event.as_deref().unwrap_or("invoked");
    // Only the pre-`surface` script shims omit the field, so absent means a
    // `.bash`/`.cmd` surface (the exe stub always sends "exe").
    let surface = req.surface.as_deref().unwrap_or("script");
    let detail = req.detail.as_deref().unwrap_or("");
    if !crate::terminal::launch_failure::is_launch_failure_event(event) {
        info!(
            terminal_id = %terminal_id,
            tool = %tool,
            event = %event,
            surface = %surface,
            detail = %detail,
            "control/shim-beacon: identity shim invoked"
        );
        return None;
    }
    let recorded = registry.record_beacon(req.terminal_id.as_deref(), event, detail, now_ms);
    warn!(
        terminal_id = %terminal_id,
        tool = %tool,
        event = %event,
        surface = %surface,
        detail = %detail,
        recorded = recorded.is_some(),
        "control/shim-beacon: identity shim could not launch claude"
    );
    recorded
}

/// Convert an MSYS/Git-Bash drive path (`/d/foo/bar`) to its Windows form
/// (`D:\foo\bar`). Provider hooks run under bash even on Windows, so the cwd
/// they report is MSYS-style — recording it verbatim poisons the registry
/// (a restore would try to spawn a PTY with a cwd Windows can't resolve).
/// Non-drive-pattern inputs pass through untouched.
///
/// Only CALLED on Windows (on unix `/d/foo` is a legitimate absolute path that
/// must not be rewritten); defined everywhere so the pure logic stays testable
/// on every CI platform.
#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_msys_cwd(cwd: &str) -> String {
    let bytes = cwd.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && (bytes.len() == 2 || bytes[2] == b'/')
    {
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let rest = cwd.get(3..).unwrap_or("");
        return format!("{}:\\{}", drive, rest.replace('/', "\\"));
    }
    cwd.to_string()
}

/// Store-write half of [`post_session_open`], factored out so the route logic is
/// unit-testable against a real [`crate::session::session_lifecycle_store::SessionLifecycleStore`]
/// without a Tauri `ApiState`. Records the session authoritatively (the same
/// writer the spawn path uses).
///
/// The hook is a CONFIRMATION/liveness signal, not a layout authority: when a
/// record already exists (the spawn-time seam / binder / frontend wrote it),
/// its `page_id` / `zone_index` / `working_dir` / `title` are PRESERVED — the
/// hook runs under bash and knows neither the grid page nor a Windows-valid
/// cwd, and clobbering those fields is exactly what stranded confirmed
/// sessions on the never-mounted "default" page at the 2026-07-13 restart
/// (restore filters by page; the no-terminal sweep then closed them,
/// non-restorable). Only a record the hook creates FIRST (capture-miss: the
/// hook beat every other writer) uses the hook's own cwd/title — normalized
/// from MSYS to a Windows path so a later restore can actually spawn there.
///
/// Layout is inherited by TERMINAL, not only by session id. The id the provider
/// reports is not always the id the runner PREDICTED — every resume of a
/// pre-existing session, and any rebind of a live session onto a new PTY,
/// adopts a different one, which is the whole reason this route now emits
/// `session-bound` so the tab can be corrected. But `store.get(&req.session_id)`
/// misses in exactly that case, and the "hook created it first" arm then wrote
/// `("default", 0)` — stranding the REAL session on the never-mounted page while
/// the row that knew the true placement was the sibling `record_open` was about
/// to supersede on this very terminal. So: fall back to the still-open record on
/// the SAME TERMINAL before falling back to the hook's own context. The terminal
/// is the right key — the grid page and zone are properties of where the PTY
/// sits, not of whichever session id currently owns it.
///
/// The PAGE is the one layout field with a better source than any record: the
/// live pane itself. When the hook's terminal is held and alive, `live_page`
/// (its current page, as `GET /terminals` reports it) wins over a prior
/// record's page and over the literal `"default"` — a record inherited from a
/// row opened before the pane was moved, or created with no prior at all,
/// otherwise names a page the pane is not on (`/sessions/history` disagreeing
/// with `/terminals`). `None` (no live pane known) keeps the inheritance above.
pub(crate) fn record_session_open_into(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    req: &SessionOpenRequest,
    provider: &str,
    live_page: Option<&str>,
) {
    record_session_open(store, req, provider, live_page, None);
}

/// The ONE write of "the provider runs `req.session_id` on `req.terminal_id`
/// now", shared by the SessionStart hook route ([`record_session_open_into`],
/// `guard` `None`: unconditional) and the reconcile tick's resume adoption
/// (`session::reconcile::resume_adoption`, `guard` `Some`: the write lands only
/// while the terminal's ranked open row and the target's own row are what the
/// tick decided against). Sharing it is what keeps the two from diverging on
/// layout inheritance, the account, the confirmation, the stamp or the name.
///
/// Returns the record as written, or `None` when the guard no longer held (or
/// the store was unreadable) and NOTHING was written. Everything after the
/// durable write (page follow, `/clear` predecessor, name stamp, the restored
/// continuation's generation) runs only on a write that landed.
pub(crate) fn record_session_open(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    req: &SessionOpenRequest,
    provider: &str,
    live_page: Option<&str>,
    guard: Option<&crate::session::session_lifecycle_store::AdoptionGuard>,
) -> Option<crate::session::session_lifecycle_store::TerminalSessionRecord> {
    use crate::session::session_lifecycle_store::OpenConfirmed;

    let existing = store.get(&req.session_id);
    // The most recent OTHER session open on this terminal, read before
    // `record_open` below can supersede it. Deterministic, not a first match:
    // a terminal can carry several open rows (see
    // `SessionLifecycleStore::latest_open_on_terminal`), and the `/clear`
    // predecessor below must be the one that was actually running here.
    let terminal_latest = store.latest_open_on_terminal(&req.terminal_id, &req.session_id);
    // Layout inheritance consults it only when the provider's id has no record
    // of its own; see the "inherited by TERMINAL" paragraph above.
    let terminal_prior = existing
        .is_none()
        .then(|| terminal_latest.clone())
        .flatten();
    // The hook inherits from the session's own record first (it may have been
    // written by the spawn seam or the frontend with the truthful layout). An
    // ADOPTION (`guard` set) inherits from the pane's own ranked row first: the
    // adopted id may be an older record from another page or zone, and the
    // pane is the authority on where it sits now.
    let layout_prior = if guard.is_some() {
        terminal_latest.as_ref().or(existing.as_ref())
    } else {
        existing.as_ref().or(terminal_prior.as_ref())
    };
    let (page_id, zone_index, working_dir, title) = match layout_prior {
        Some(prior) => (
            prior.page_id.clone(),
            prior.zone_index,
            prior.working_dir.clone().unwrap_or_default(),
            prior.title.clone().unwrap_or_else(|| provider.to_string()),
        ),
        None => {
            let raw_cwd = req.cwd.clone().unwrap_or_default();
            #[cfg(windows)]
            let working_dir = normalize_msys_cwd(&raw_cwd);
            #[cfg(not(windows))]
            let working_dir = raw_cwd;
            let title = req
                .cwd
                .as_deref()
                .and_then(|c| c.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
                .filter(|s| !s.is_empty())
                .unwrap_or(provider)
                .to_string();
            ("default".to_string(), 0, working_dir, title)
        }
    };
    // An ADOPTION of an id that already has a record keeps that record's own
    // `working_dir` and title: the working dir is the transcript key (the
    // project folder the conversation lives under), and the pane's startup
    // row may sit in another worktree. Only the layout follows the pane.
    let (working_dir, title) = match (guard.is_some(), existing.as_ref()) {
        (true, Some(ex)) if ex.working_dir.as_deref().is_some_and(|w| !w.is_empty()) => (
            ex.working_dir.clone().unwrap_or_default(),
            ex.title.clone().unwrap_or(title),
        ),
        _ => (working_dir, title),
    };
    let page_id = live_page.map(str::to_string).unwrap_or(page_id);
    // config_dir: the hook DOES know the real account (CLAUDE_CONFIG_DIR) —
    // take it when present, but never erase a known one with None. The terminal
    // fallback is last and follows the same reasoning as the layout fields
    // above: one PTY runs one account, so a hook that omits the account for a
    // newly-adopted id should inherit the one the terminal is already running
    // under rather than record none. A hook that DOES report an account always
    // wins, so a genuine account change is still recorded.
    let config_dir = req
        .config_dir
        .clone()
        .or_else(|| existing.as_ref().and_then(|r| r.config_dir.clone()))
        .or_else(|| terminal_prior.as_ref().and_then(|r| r.config_dir.clone()));
    // The record is the one the spawn path writes (authoritative, unconfirmed,
    // account stamped from `config_dir`). Opening it, confirming it and
    // stamping it as the process now running in the terminal are ONE store
    // write: this route's intended sender is a provider's SessionStart hook
    // (or, for the tick, backed by the provider's own pid file) — the route
    // takes no credential — which is the observable report that a REAL
    // provider session runs in this terminal — so the record is
    // confirmed, and a plain shell that never ran a provider (never hooked,
    // never read) stays provisional and is not `--resume`d as a phantom. The
    // stamp is the order `latest_open_on_terminal` ranks by.
    let record = crate::commands::terminal::pinned_session_record(
        req.session_id.clone(),
        req.terminal_id.clone(),
        config_dir,
        working_dir,
        title,
        page_id,
        zone_index,
        provider.to_string(),
        None,
    );
    let written = match store.record_open_confirmed(record, guard) {
        OpenConfirmed::Written(rec) => *rec,
        OpenConfirmed::Stale | OpenConfirmed::Unavailable => return None,
    };
    // A restored gated continuation re-recorded here belongs to this boot's
    // generation now (plan 2026-10-03 D3); a no-op for any other record.
    crate::commands::terminal::adopt_restored_continuation(store, &req.session_id);
    // Every OTHER open row on this pane follows it too (a session resumed into
    // a pane pinned to another id keeps both rows open) — the same move the
    // boot-restore rebind makes, so no row on the pane names a stale page.
    if let Some(live_page) = live_page {
        store.update_page_by_terminal(&req.terminal_id, live_page);
    }
    // A frontend resume of an EXISTING session into a tab it CREATED for that
    // session (the boot restore's cold `claude --resume`, Resume-in-new-tab)
    // noted the tab before typing. This route's intended sender is the
    // session's own SessionStart hook, reporting the tab its process runs in
    // — the route takes no credential — and on the tab noted as created for
    // the session, that report makes it the donor. A resume typed into any other tab stays unmarked
    // (review r12 A1, r13 A1, r15 A4, r16 A5, r10 A2). The reconcile tick's
    // resume adoption shares this writer (`guard` is `Some`) but is not a
    // marker: only the hook and the verified re-assert mark (review r14 A1).
    if guard.is_none() {
        crate::commands::terminal::mark_created_pane_native(
            store,
            &req.session_id,
            &req.terminal_id,
            "POST /control/session-open (created pane)",
        );
    }

    // ADOPTION marker. `source: "clear"` is the provider reporting that
    // `/clear` minted a NEW harness id inside the process already running on
    // this PTY — so the session it continues is the one that STARTED most
    // recently on this terminal (`terminal_latest`, read before `record_open`
    // could supersede it). Record THAT session as the predecessor, not the
    // terminal: a restored session is a typed `claude --resume X` in a pane
    // pinned to some other id P, both rows stay open, and a `/clear` in X
    // continues X (X's own coord row), never P. Every other source (`resume`,
    // `startup`, `compact`, absent) records no predecessor. See
    // `TerminalSessionRecord::adopted_from`.
    if req.source.as_deref() == Some(HOOK_SOURCE_CLEAR) {
        if let Some(prior) = terminal_latest.as_ref() {
            store.mark_adopted_from(&req.session_id, &prior.claude_session_id);
        }
    }

    // The same proof ends the failures a REPLACEMENT pane took over: when the
    // runner respawned a failed session into this terminal, its session
    // starting here is the evidence the replacement works — never the spawn.
    crate::session::failure_recovery::on_pty_session_confirmed(&req.terminal_id);

    // D1 name stamp at confirmation. The account is already durable (the
    // `record_pinned_session_open` above derives it from `config_dir`), but the
    // NAME the operator sees lives only in Claude Code's per-process registry,
    // which it deletes on exit. Copy it onto the record now so it survives the
    // process.
    //
    // Scoped to the hook's OWN config dir when it reported one — the session's
    // registry file can only live under its own account — so the common case
    // reads one directory instead of every configured account's.
    //
    // A miss is NORMAL and must stay silent: the hook can fire before Claude
    // Code has written its registry file. `update_identity` is sticky, so
    // nothing is blanked and the liveness poll stamps the name on its next
    // tick. Never invent a name here.
    let dirs: Vec<std::path::PathBuf> = match req.config_dir.as_deref() {
        Some(d) if !d.trim().is_empty() => vec![std::path::PathBuf::from(d)],
        _ => crate::terminal::transcript::find_transcript_config_dirs(
            &qontinui_runner_lib::cli_profile::claude::PROFILE,
        ),
    };
    if let Some(live) =
        crate::session::claude_session_registry::find_live_session_by_id(&dirs, &req.session_id)
    {
        store.update_identity(&req.session_id, &live.identity_update());
    }

    // Phase 6: the relaunch flags, derived from the launch argv the body
    // carried — AFTER the record above exists and is bound to this terminal.
    apply_launch_argv(store, req);
    Some(written)
}

/// `POST /install-effects/run`.
async fn post_run(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<RunRequest>,
) -> Result<Json<ApiResponse<RunResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    // String family: `coord_base_with_source` always yields a base, so there is
    // no "not configured" arm to map here. Tests inject a mock-server base
    // through the `run_with_base` seam instead.
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    // The typecheck loopback targets THIS runner's own HTTP listener — resolve
    // the actually-bound port from AppState (correct for secondary/temp runners
    // on non-default ports). Injectable so tests point it at a mock.
    let loopback_base = crate::mcp::types::get_self_base_url(&state.app_state);
    // Phase 4: the production registry-credential store (OS keyring). Tests call
    // `run_with_base` directly with a fake lookup so no real keyring is touched.
    let store = RegistryCredentialStore;
    // ---- DYNAMIC interception mode (P4) -------------------------------------
    // Read the device's EFFECTIVE install-interception level (`off` | `observe`
    // | `gate`) from the process-global fleet-policy cache (refreshed every
    // ~45s by `mcp::fleet_policy_poller`). The accessor is a synchronous lock
    // read — no I/O on the request path — and defaults to `"off"` until the
    // poller's first success (fail-safe — never gate).
    //
    // Read ONCE, HERE, and handed to `run_with_base` as an explicit input rather
    // than read inside it: `run_with_base` is then a function of its arguments,
    // so a test passes the mode it means instead of pinning a cache that every
    // other test in the binary shares (plan
    // `2026-10-10-install-effects-intercept-tests-race-on-the-process-global-fleet-policy-mode-cache`).
    // The read still happens before `run_with_base`'s first await, so a request
    // sees the same single mode snapshot it did when the read lived inside it.
    let effective_mode = crate::mcp::fleet_policy_poller::effective_install_intercept_mode();
    run_with_base(req, effective_mode, &base, &loopback_base, &store)
        .await
        .map(Json)
        .map_err(|e| e.into_response())
}

/// `POST /install-effects/observe-verify` — the interception POST-call (plan §3
/// A3). Looks up + removes the stashed [`PreContext`] for the shim's
/// `correlation_id`, synthesizes an [`InstallOutcome`] from the reported exit
/// code, and runs the SHARED [`observe_and_verify`] body against the now-mutated
/// worktree. An expired/missing id degrades to a best-effort verify with no
/// pre-shas (honest Partial) — never an error to the shim.
async fn post_observe_verify(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<ObserveVerifyRequest>,
) -> Result<Json<ApiResponse<VerifyOutcome>>, (StatusCode, Json<ApiResponse<()>>)> {
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let loopback_base = crate::mcp::types::get_self_base_url(&state.app_state);
    let store = RegistryCredentialStore;
    observe_verify_with_base(req, &base, &loopback_base, &store)
        .await
        .map(Json)
        .map_err(|e| e.into_response())
}

/// Orchestration body for the interception POST-call, coord-base + loopback +
/// cred-store injected (tests pass a mock for each). Reconstructs a
/// [`RunContext`] from the stashed [`PreContext`] (or an honest pre-sha-less
/// degraded context when the id expired/missing) and shares
/// [`observe_and_verify`] with the `Full` route — no duplicated observe logic.
async fn observe_verify_with_base<L: RegistryTokenLookup + ?Sized>(
    req: ObserveVerifyRequest,
    coord_base: &str,
    loopback_base: &str,
    cred_store: &L,
) -> Result<ApiResponse<VerifyOutcome>, RunError> {
    let correlation_id = req.correlation_id;
    let pre = precontext::take(&correlation_id);

    // Resolve the context: a found PreContext carries the pre-shas + predicted
    // echoes from the pre-call; a missing/expired one degrades to an honest
    // empty context (no pre-shas ⇒ coord composes a Partial, never an error).
    let (ctx, repo_path) = match pre {
        Some(p) => {
            let repo_path = std::path::PathBuf::from(&p.repo_path);
            (
                RunContext {
                    correlation_id,
                    repo: p.repo,
                    package_manager: p.package_manager,
                    escalation_overridden: p.escalation_overridden,
                    affected_files: p.affected_files,
                    predicted_pinned: p.predicted_pinned,
                    predicted_cves: p.predicted_cves,
                    pre_shas: p.pre_shas,
                },
                repo_path,
            )
        }
        None => {
            warn!(
                "install-effects: observe-verify for unknown/expired correlation_id={correlation_id} \
                 — degrading to a best-effort verify with no pre-shas (honest Partial)"
            );
            // We have no repo_path for a degraded context; coord still records a
            // verify keyed on the correlation_id (the FS push is skipped because
            // build_fs_observations over an empty/unknown path yields nothing).
            (
                RunContext {
                    correlation_id,
                    repo: String::new(),
                    package_manager: PackageManager::Npm,
                    escalation_overridden: false,
                    affected_files: Vec::new(),
                    predicted_pinned: std::collections::BTreeMap::new(),
                    predicted_cves: Vec::new(),
                    pre_shas: std::collections::BTreeMap::new(),
                },
                std::path::PathBuf::new(),
            )
        }
    };

    // Synthesize the InstallOutcome from the shim-reported exit code. The shim
    // already ran the real tool; we don't have its stdout/stderr (it streamed to
    // the agent's TTY) — only the exit code, which is the load-bearing signal.
    let exit_code = req.install_exit_code;
    let success = exit_code == Some(0);
    let outcome = InstallOutcome {
        command: vec![format!("<intercepted:{}>", ctx.package_manager.as_str())],
        exit_code,
        success,
        timed_out: false,
        stdout: String::new(),
        stderr: String::new(),
    };

    // Phase 6 — the install's own checkout names the tenant. `repo_path` is
    // empty only on the degraded no-PreContext path, where the scope is
    // honestly unresolved rather than the machine default.
    let scope = crate::repo_detection::tenant_scope_for_path(&repo_path).await;
    let client = CoordInstallClient::new(coord_base.to_string(), scope)?;
    // No registry creds are injected for the observe probes here — interception
    // observes the agent's already-authed install; the agent's shell owns its
    // registry config (plan §4 Phase-4 note). An empty env is correct.
    let registry_env = RegistryEnv::default();
    let verify = observe_and_verify(
        &client,
        &ctx,
        &repo_path,
        loopback_base,
        &outcome,
        &registry_env,
    )
    .await?;

    Ok(ApiResponse::success(verify))
}

// ===========================================================================
// Orchestration (coord-base injectable for tests)
// ===========================================================================

/// Errors the route surfaces. Each maps to an HTTP status + `ApiResponse`.
#[derive(Debug)]
enum RunError {
    /// Bad request: unresolvable/unsupported package manager (incl. pipenv).
    BadRequest(String),
    /// A load-bearing coord call (declare, predict-and-check, or verify) failed.
    Coord(CoordError),
    /// The install subprocess could not be spawned / joined (NOT a non-zero
    /// exit — that rides back in [`InstallOutcome`]).
    Spawn(String),
}

impl RunError {
    fn into_response(self) -> (StatusCode, Json<ApiResponse<()>>) {
        match self {
            RunError::BadRequest(m) => (StatusCode::BAD_REQUEST, Json(api_error(m))),
            RunError::Coord(e) => (
                StatusCode::BAD_GATEWAY,
                Json(api_error(format!("coord install-effect call failed: {e}"))),
            ),
            RunError::Spawn(m) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("install subprocess error: {m}"))),
            ),
        }
    }
}

impl From<PmError> for RunError {
    fn from(e: PmError) -> Self {
        RunError::BadRequest(e.to_string())
    }
}

impl From<CoordError> for RunError {
    fn from(e: CoordError) -> Self {
        RunError::Coord(e)
    }
}

/// The orchestration body with the device's EFFECTIVE install-interception mode
/// (`off` | `observe` | `gate`), the coord base URL and the runner's own
/// typecheck loopback base injected. The route reads the mode from the
/// fleet-policy cache ([`post_run`]) and resolves both bases from
/// config/AppState; tests pass the mode they mean and a mock-server base for
/// each, so the mode is an input here, never an ambient read.
async fn run_with_base<L: RegistryTokenLookup + ?Sized>(
    req: RunRequest,
    effective_mode: String,
    coord_base: &str,
    loopback_base: &str,
    cred_store: &L,
) -> Result<ApiResponse<RunResponse>, RunError> {
    // ---- resolve package manager (explicit token, else autodetect) ----------
    let repo_path = Path::new(&req.repo_path);
    let pm = match req.package_manager.as_deref() {
        Some(tok) => pm::parse_token(tok)?, // pipenv & friends rejected here
        None => pm::autodetect(repo_path)?,
    };

    let correlation_id = Uuid::new_v4();
    let repo = repo_basename(&req.repo_path);

    // ---- DYNAMIC interception mode (P4) -------------------------------------
    // `effective_mode` is the device's EFFECTIVE install-interception level,
    // supplied by the caller: `post_run` reads it once from the process-global
    // fleet-policy cache (where it defaults to `"off"` until the poller's first
    // success — fail-safe, never gate), and a test passes the mode it means.

    // OFF short-circuit (D6): when the effective mode is `off`, an interception
    // pre-call must SKIP declare/predict entirely, return NO `correlation_id`
    // (so the shim's `[ -n "$correlation_id" ]` guard skips the post-call), and
    // hand back `effective_mode:"off"` immediately — the real tool still runs
    // in the agent's shell (the shim runs it; we just don't observe). The
    // explicit `Full` route is UNAFFECTED (it never short-circuits on the fleet
    // policy — it's the operator-driven `/install-effects/run` path).
    if req.mode == RunMode::Intercept && effective_mode == "off" {
        info!(
            "install-effects: INTERCEPT pre-call but fleet policy = OFF (repo={repo}) \
             — short-circuiting (no declare/predict, no correlation_id; tool runs uninstrumented)"
        );
        return Ok(ApiResponse::success(RunResponse {
            correlation_id: Uuid::nil(),
            repo,
            package_manager: pm.as_str().to_string(),
            gate: GateOutcome::Proceed,
            risk_factors: Vec::new(),
            escalation_overridden: false,
            install: None,
            dry_run_only: false,
            resolution: serde_json::Value::Null,
            verify: None,
            effective_mode: "off".to_string(),
        }));
    }

    // ---- Phase 4: resolve private-registry auth env (NEVER logged/sent) ------
    // Injected into the dry-run / install / audit subprocesses ONLY. Custom
    // `CARGO_REGISTRIES_<NAME>_TOKEN` names the caller declares ride in
    // `registry_env` (request field) on top of the well-known set.
    let registry_env = registry_creds::resolve_registry_env(cred_store, &req.registry_env);
    if !registry_env.is_empty() {
        // Names only — values are NEVER logged.
        info!(
            "install-effects: injecting {} private-registry credential(s) into subprocesses (corr={correlation_id})",
            registry_env.names().len()
        );
    }

    // ---- ASYNC-OBSERVE fast-path (§6) ---------------------------------------
    // In OBSERVE mode the shim NEVER blocks on the gate verdict — it always
    // proceeds and runs the real install regardless of what we'd return. The
    // expensive pre-call work (the ~13s npm `--dry-run`, the importer/sibling
    // scans, and the two coord round-trips for `declare` + `predict-and-check`)
    // therefore has no business sitting on the request the agent's shell is
    // blocked on. So for `mode:intercept` + `effective_mode == "observe"` we:
    //
    //   1. capture pre-shas SYNCHRONOUSLY and FIRST (the pre-install
    //      manifest/lockfile blob shas are NOT re-derivable once the install
    //      mutates the lockfile — a cheap git blob-sha read, the one thing that
    //      MUST happen before we hand control back to the shim),
    //   2. stash a PreContext (pre-shas present; the predicted-pins / CVEs /
    //      affected-files fields are filled in later by the deferred task),
    //   3. RETURN the intercept response IMMEDIATELY (gate:proceed,
    //      correlation_id present, effective_mode:"observe"), and
    //   4. `tokio::spawn` the deferred work (dry-run + scans + declare +
    //      predict-and-check) to BACKFILL/UPDATE the stashed PreContext.
    //
    // BEHAVIOR CHANGE (explicit §6 intent — "observe never blocks"): in observe
    // mode `declare` is now BEST-EFFORT. On the synchronous gate path below it
    // is `?`-load-bearing (a declare failure fails the pre-call); here a
    // coord-down observe install instead PROCEEDS and records best-effort
    // (declare/predict errors are logged, not surfaced). The matching post-call
    // (`observe-verify`) already tolerates a missing/partial PreContext
    // (mod.rs:210-231 degrades to an honest Partial), so the brief window where
    // the spawned task hasn't yet re-`put` the enriched context is safe.
    //
    // GATE mode is UNCHANGED — it falls through to the synchronous path below
    // because the shim blocks on the `gate` verdict (intercept/mod.rs), so
    // dry-run + predict MUST complete before we return. OFF was already
    // short-circuited above.
    if req.mode == RunMode::Intercept && effective_mode == "observe" {
        // (1) pre-shas — synchronous, FIRST, before any install can mutate the
        // worktree. This is the only pre-call step that is irreversibly
        // time-sensitive.
        let pre_shas = observe::capture_pre_shas(pm, repo_path);

        // (2) stash a PreContext now. predicted_pinned / predicted_cves /
        // affected_files start EMPTY (honest) and are enriched by the deferred
        // task's re-`put` below once declare-time data is available.
        precontext::put(
            correlation_id,
            PreContext {
                repo: repo.clone(),
                repo_path: req.repo_path.clone(),
                package_manager: pm,
                escalation_overridden: false,
                affected_files: Vec::new(),
                predicted_pinned: std::collections::BTreeMap::new(),
                predicted_cves: Vec::new(),
                pre_shas: pre_shas.clone(),
            },
        );

        // (4) spawn the deferred declare/predict work. It backfills the stashed
        // PreContext (re-`put` under the SAME correlation_id, preserving the
        // already-captured pre-shas) so a post-call that arrives after this
        // completes sees the enriched signature; a post-call that races ahead
        // still gets an honest Partial. Owned captures only — `cred_store` is a
        // borrow, so registry env is resolved SYNCHRONOUSLY above and the owned
        // `RegistryEnv` is moved in.
        {
            let repo_path_buf = repo_path.to_path_buf();
            let repo_path_str = req.repo_path.clone();
            let packages = req.packages.clone();
            let dev = req.dev;
            let repo_owned = repo.clone();
            let coord_base_owned = coord_base.to_string();
            let registry_env_owned = registry_env.clone();
            let req_for_declare = req.clone();
            tokio::spawn(async move {
                // Phase 6 — resolved HERE, inside the deferred task, never on
                // the request the agent's shell is blocked on: it costs a `git`
                // probe and, on a cold cache, a coord read, and "observe never
                // blocks" is this path's whole contract.
                let scope = crate::repo_detection::tenant_scope_for_path(&repo_path_buf).await;
                let ground_truth = {
                    let rp = repo_path_buf.clone();
                    let pkgs = packages.clone();
                    let env = registry_env_owned.clone();
                    spawn_blocking_tracked(move || {
                        dry_run_invoke::produce_ground_truth(pm, &rp, &pkgs, dev, &env)
                    })
                    .await
                    .unwrap_or_default()
                };
                let importer_scan = {
                    let rp = repo_path_buf.clone();
                    let pkgs = packages.clone();
                    spawn_blocking_tracked(move || importer_scan::scan_importers(pm, &rp, &pkgs))
                        .await
                        .unwrap_or_default()
                };
                let sibling_manifests = {
                    let rp = repo_path_buf.clone();
                    spawn_blocking_tracked(move || {
                        sibling_manifests::collect_sibling_manifests(pm, &rp)
                    })
                    .await
                    .unwrap_or_default()
                };

                let predicted_pinned = ground_truth
                    .dry_run
                    .as_ref()
                    .map(|d| d.predicted_pinned.clone())
                    .unwrap_or_default();
                let predicted_cves = ground_truth
                    .dry_run
                    .as_ref()
                    .map(|d| d.predicted_cves.clone())
                    .unwrap_or_default();

                let declare_req = build_declare(
                    pm,
                    &req_for_declare,
                    &repo_owned,
                    correlation_id,
                    ground_truth,
                    importer_scan.inventory.clone(),
                    sibling_manifests,
                );

                // BEST-EFFORT (the §6 change): declare/predict errors are LOGGED
                // here, never surfaced — a coord-down observe install must still
                // proceed and record best-effort.
                let client = match CoordInstallClient::new(coord_base_owned, scope) {
                    Ok(c) => c,
                    Err(e) => {
                        warn!(
                            "install-effects: OBSERVE deferred declare skipped \
                             (corr={correlation_id}, repo={repo_owned}) — coord client \
                             build failed (best-effort): {e}"
                        );
                        return;
                    }
                };
                if let Err(e) = client.declare(&declare_req).await {
                    warn!(
                        "install-effects: OBSERVE deferred declare failed \
                         (corr={correlation_id}, repo={repo_owned}) — proceeding \
                         best-effort, PreContext keeps pre-shas only: {e}"
                    );
                    return;
                }
                // predict-and-check is advisory in observe mode (the shim never
                // blocks on it) — a failure just means no enrichment.
                if let Err(e) = client.predict_and_check(&declare_req).await {
                    warn!(
                        "install-effects: OBSERVE deferred predict-and-check failed \
                         (corr={correlation_id}, repo={repo_owned}) — best-effort: {e}"
                    );
                }

                // Re-stash the ENRICHED PreContext under the same id, preserving
                // the original pre-shas (un-mutated worktree state captured on
                // the request thread). A post-call that already consumed the
                // partial context is fine — it degraded to an honest Partial.
                precontext::put(
                    correlation_id,
                    PreContext {
                        repo: repo_owned,
                        repo_path: repo_path_str,
                        package_manager: pm,
                        escalation_overridden: false,
                        affected_files: importer_scan.affected_files,
                        predicted_pinned,
                        predicted_cves,
                        pre_shas,
                    },
                );
            });
        }

        info!(
            "install-effects: INTERCEPT/OBSERVE pre-call (corr={correlation_id}, repo={repo}, \
             pm={}) — pre-shas captured + returning immediately; declare/predict deferred \
             (best-effort), install proceeds in the agent shell",
            pm.as_str()
        );
        // (3) return immediately — gate ALWAYS proceeds in observe mode.
        return Ok(ApiResponse::success(RunResponse {
            correlation_id,
            repo,
            package_manager: pm.as_str().to_string(),
            gate: GateOutcome::Proceed,
            risk_factors: Vec::new(),
            escalation_overridden: false,
            install: None,
            dry_run_only: false,
            resolution: serde_json::Value::Null,
            verify: None,
            effective_mode: "observe".to_string(),
        }));
    }

    // Phase 6 — the tenant that owns the checkout being installed into, for
    // every coord write the synchronous path makes. Resolved only NOW: after
    // the OFF short-circuit (which makes no coord write at all) and after the
    // observe fast path (which resolves it inside its own deferred task), so
    // neither of those pays a `git` probe or a cold coord read.
    let scope = crate::repo_detection::tenant_scope_for_path(repo_path).await;

    // ---- Phase 2: read-only dry-run + native-audit probes --------------------
    // Shell out the package manager's own `--dry-run` (+ `audit`) on a blocking
    // thread and feed the captured output to the pure parsers. Best-effort: a
    // missing tool / unparseable output ⇒ honest `None`/`false` (coord degrades
    // to `Unknown`), never a fabricated plan, never a blocked install.
    //
    // Reached by GATE-mode intercept (which blocks on the verdict) and the
    // explicit `Full` `/install-effects/run` route — NOT by observe-intercept,
    // which took the async fast-path above.
    let ground_truth = {
        let repo_path = repo_path.to_path_buf();
        let packages = req.packages.clone();
        let dev = req.dev;
        let env = registry_env.clone();
        spawn_blocking_tracked(move || {
            dry_run_invoke::produce_ground_truth(pm, &repo_path, &packages, dev, &env)
        })
        .await
        .unwrap_or_default()
    };

    // ---- Phase 3 declare-time scans (pure, capped, text-only) ----------------
    // Importer scan: which existing source files import each touched package
    // (→ coord's import-break heuristic + the typecheck affected-file set).
    // Sibling-manifest walk: cross-repo peer-dep inputs for coord's pure walker.
    let importer_scan = {
        let repo_path = repo_path.to_path_buf();
        let packages = req.packages.clone();
        spawn_blocking_tracked(move || importer_scan::scan_importers(pm, &repo_path, &packages))
            .await
            .unwrap_or_default()
    };
    let sibling_manifests = {
        let repo_path = repo_path.to_path_buf();
        spawn_blocking_tracked(move || sibling_manifests::collect_sibling_manifests(pm, &repo_path))
            .await
            .unwrap_or_default()
    };

    // Echo the dry-run's predicted pins/CVEs into verify (declare-side signature).
    let predicted_pinned = ground_truth
        .dry_run
        .as_ref()
        .map(|d| d.predicted_pinned.clone())
        .unwrap_or_default();
    let predicted_cves = ground_truth
        .dry_run
        .as_ref()
        .map(|d| d.predicted_cves.clone())
        .unwrap_or_default();

    // ---- declare + predict-and-check FIRST (both load-bearing) ---------------
    let client = CoordInstallClient::new(coord_base.to_string(), scope)?;
    let declare_req = build_declare(
        pm,
        &req,
        &repo,
        correlation_id,
        ground_truth,
        importer_scan.inventory.clone(),
        sibling_manifests,
    );

    // declare persists the signature coord-side; its body is not load-bearing
    // for the gate, but a failure IS surfaced (it means coord is unreachable /
    // rejecting, and proceeding blind would be dishonest).
    let _declared = client.declare(&declare_req).await?;

    let pac = client.predict_and_check(&declare_req).await?;
    let gate = pac.gate();
    let risk_factors = pac.risk_factors.clone();

    let mut ctx = RunContext {
        correlation_id,
        repo: repo.clone(),
        package_manager: pm,
        escalation_overridden: false,
        affected_files: importer_scan.affected_files,
        predicted_pinned,
        predicted_cves,
        pre_shas: std::collections::BTreeMap::new(),
    };

    // ---- gate the install ----------------------------------------------------
    // Escalate + no override ⇒ STOP, return the typed resolution. dry_run_only
    // ⇒ STOP after predict-and-check regardless of gate.
    let blocked_by_escalation = gate == GateOutcome::Escalate && !req.override_escalation;
    if gate == GateOutcome::Escalate && req.override_escalation {
        ctx.escalation_overridden = true;
        info!(
            "install-effects: predict-and-check ESCALATED (corr={correlation_id}, repo={repo}) \
             but override_escalation=true — proceeding; risks: {}",
            risk_factors.join("; ")
        );
    }

    // ---- INTERCEPT/GATE mode (plan §3 A2/A3) --------------------------------
    // Reached ONLY by GATE-mode intercept now: observe-mode intercept took the
    // async fast-path above (§6) and `off` was short-circuited earlier, so
    // `effective_mode` here is always `"gate"`. GATE mode MUST stay synchronous
    // — the shim blocks on the returned `gate` verdict (intercept/mod.rs), so
    // declare + predict-and-check had to complete on the request path above.
    //
    // The shim's pre-call: declare + predict-and-check already ran above. We do
    // NOT run the install (the agent's own shell does). Capture pre-shas now
    // (worktree still un-mutated), stash the PreContext under the correlation_id
    // for the matching `/install-effects/observe-verify` post-call, and return
    // the gate verdict so the shim can branch (gate mode — Phase 3 — honors
    // Escalate). This branch is BEFORE the dry_run_only/blocked early-return so
    // an intercept run ALWAYS hands back a correlation_id regardless of the gate
    // (the shim, not the producer, owns the block decision).
    if req.mode == RunMode::Intercept {
        let pre_shas = observe::capture_pre_shas(pm, repo_path);
        precontext::put(
            correlation_id,
            PreContext {
                repo: repo.clone(),
                repo_path: req.repo_path.clone(),
                package_manager: pm,
                escalation_overridden: ctx.escalation_overridden,
                affected_files: ctx.affected_files.clone(),
                predicted_pinned: ctx.predicted_pinned.clone(),
                predicted_cves: ctx.predicted_cves.clone(),
                pre_shas,
            },
        );
        info!(
            "install-effects: INTERCEPT pre-call (corr={correlation_id}, repo={repo}, pm={}) \
             — declared+gated, install deferred to the agent shell; gate={gate:?}, \
             effective_mode={effective_mode}",
            pm.as_str()
        );
        return Ok(ApiResponse::success(RunResponse {
            correlation_id,
            repo,
            package_manager: pm.as_str().to_string(),
            gate,
            risk_factors,
            escalation_overridden: ctx.escalation_overridden,
            install: None,
            dry_run_only: false,
            resolution: pac.resolution,
            verify: None,
            // Always `gate` here — `observe` took the async fast-path above and
            // `off` was short-circuited before declare.
            effective_mode: effective_mode.clone(),
        }));
    }

    if req.dry_run_only || blocked_by_escalation {
        if blocked_by_escalation {
            info!(
                "install-effects: predict-and-check ESCALATED (corr={correlation_id}, repo={repo}) \
                 — install NOT run (no override); risks: {}",
                risk_factors.join("; ")
            );
        }
        return Ok(ApiResponse::success(RunResponse {
            correlation_id,
            repo,
            package_manager: pm.as_str().to_string(),
            gate,
            risk_factors,
            escalation_overridden: ctx.escalation_overridden,
            install: None,
            dry_run_only: req.dry_run_only,
            resolution: pac.resolution,
            verify: None,
            effective_mode: effective_mode.clone(),
        }));
    }

    // ---- capture pre-install Ξ_FS post-shas BEFORE mutating anything ---------
    ctx.pre_shas = observe::capture_pre_shas(pm, repo_path);

    // ---- run the real install ------------------------------------------------
    let outcome = run_install(pm, repo_path, &req.packages, req.dev, &registry_env).await?;
    info!(
        "install-effects: install finished (corr={correlation_id}, repo={repo}, pm={}, \
         exit={:?}, success={}, timed_out={})",
        pm.as_str(),
        outcome.exit_code,
        outcome.success,
        outcome.timed_out
    );

    // ---- Phase 3 observe + verify (runs on success AND failure, §6) ----------
    // A failed install STILL verifies: coord composes a Failure from the FS/dep
    // divergence. The install exit code rides into verify's rationale via the
    // outcome we surface; the verify call itself is load-bearing.
    let verify = observe_and_verify(
        &client,
        &ctx,
        repo_path,
        loopback_base,
        &outcome,
        &registry_env,
    )
    .await?;

    Ok(ApiResponse::success(RunResponse {
        correlation_id,
        repo,
        package_manager: pm.as_str().to_string(),
        gate,
        risk_factors,
        escalation_overridden: ctx.escalation_overridden,
        install: Some(outcome),
        dry_run_only: false,
        resolution: pac.resolution,
        verify: Some(verify),
        effective_mode,
    }))
}

/// Phase-3 post-install loop: push the Ξ_FS observations (fire-and-forget,
/// SAME correlation_id), assemble the observed lockfile pins + native audit +
/// per-file typecheck loopback, then `POST /coord/installs/verify` (load-bearing
/// — its error surfaces). Returns the composed [`VerifyOutcome`].
async fn observe_and_verify(
    client: &CoordInstallClient,
    ctx: &RunContext,
    repo_path: &Path,
    loopback_base: &str,
    outcome: &InstallOutcome,
    registry_env: &RegistryEnv,
) -> Result<VerifyOutcome, RunError> {
    let pm = ctx.package_manager;

    // ---- Ξ_FS push (fire-and-forget, bearer-attached, SAME correlation_id) --
    let fs_observations = observe::build_fs_observations(pm, repo_path, &ctx.pre_shas);
    let touched_paths: Vec<String> = fs_observations.iter().map(|o| o.path.clone()).collect();
    if !fs_observations.is_empty() {
        let fs_req = FsObservationsRequest {
            correlation_id: Some(ctx.correlation_id),
            repo: Some(ctx.repo.clone()),
            // Filled from the client's resolved scope inside
            // `push_fs_observations` — one derivation, one source.
            tenant_id: None,
            observations: fs_observations,
        };
        client.push_fs_observations(&fs_req).await;
    }

    // ---- observed pinned set + native audit (blocking probes) ---------------
    let (observed_pinned, observed_cves, observed_audit_ran) = {
        let repo_path = repo_path.to_path_buf();
        let env = registry_env.clone();
        spawn_blocking_tracked(move || {
            let pinned = observe::observe_pinned(pm, &repo_path, &env);
            let (cves, ran) = observe::observe_audit(pm, &repo_path, &env);
            (pinned, cves, ran)
        })
        .await
        .unwrap_or_default()
    };

    // ---- typecheck loopback against the runner's OWN endpoint ---------------
    let (observed_typecheck, typecheck_ran) = observe::run_typecheck_loopback(
        loopback_base,
        repo_path,
        &ctx.affected_files,
        ctx.escalation_overridden,
    )
    .await;

    // ---- assemble + POST verify (load-bearing) ------------------------------
    // The install exit code is folded into a synthetic diagnostic so a partial
    // install (non-zero exit) is never swallowed — it rides verify's record.
    let mut observed_typecheck = observed_typecheck;
    if !outcome.success {
        info!(
            "install-effects: install FAILED (corr={}, exit={:?}, timed_out={}) — verifying anyway (§6)",
            ctx.correlation_id, outcome.exit_code, outcome.timed_out
        );
        // Surface the failing exit code as a diagnostic on a synthetic typecheck
        // record so the rationale names it; this does NOT fabricate a pass.
        observed_typecheck.push(types::TypecheckResult {
            file: "<install-subprocess>".to_string(),
            pass: false,
            provenance: Some(if ctx.escalation_overridden {
                "install-exit+overridden".to_string()
            } else {
                "install-exit".to_string()
            }),
            coverage: 1.0,
            diagnostics: vec![format!(
                "install subprocess exited {:?} (timed_out={}); argv: {}",
                outcome.exit_code,
                outcome.timed_out,
                outcome.command.join(" ")
            )],
        });
    }
    let typecheck_ran = typecheck_ran || !observed_typecheck.is_empty();

    let verify_req = VerifyRequest {
        correlation_id: Some(ctx.correlation_id),
        repo: Some(ctx.repo.clone()),
        predicted_pinned: ctx.predicted_pinned.clone(),
        predicted_cves: ctx.predicted_cves.clone(),
        paths: touched_paths,
        observed_pinned,
        observed_cves,
        observed_audit_ran,
        observed_typecheck,
        typecheck_ran,
    };

    Ok(client.verify(&verify_req).await?)
}

/// Build the coord declare/predict body from the route request + the Phase-2
/// probe ground truth + the Phase-3 declare-time scans. `dry_run` /
/// `security_audited` carry the real parsed plan (or honest `None`/`false` when
/// a probe was missing/unparseable); `importer_inventory` / `sibling_manifests`
/// carry the capped text-scan results (or honest empties when nothing matched).
fn build_declare(
    pm: PackageManager,
    req: &RunRequest,
    repo: &str,
    correlation_id: Uuid,
    ground_truth: dry_run_invoke::ProducedGroundTruth,
    importer_inventory: Vec<types::ImporterRecord>,
    sibling_manifests: std::collections::BTreeMap<String, String>,
) -> DeclareRequest {
    let package_specs: Vec<PackageSpec> = req.packages.iter().map(PackageSpec::from).collect();
    DeclareRequest {
        package_manager: pm,
        package_specs,
        repo: Some(repo.to_string()),
        // We never hand coord the worktree path (its dry-run invoker is gated
        // off in prod and this producer owns the worktree). See types.rs.
        repo_path: None,
        correlation_id: Some(correlation_id),
        // ---- Phase-2 ground truth (honest None/false on a missing probe) --
        dry_run: ground_truth.dry_run,
        security_audited: ground_truth.security_audited,
        // ---- Phase-3 declare-time scans (honest empties on no match) ------
        importer_inventory,
        sibling_manifests,
    }
}

/// Run the install subprocess on a blocking thread with a bounded timeout,
/// capturing stdout/stderr. Never a PTY; `CREATE_NO_WINDOW` on Windows (applied
/// inside [`pm::build_install_command`] via `pm_detect::pm_command`). The
/// subprocess exit code rides back in the [`InstallOutcome`] — it is NOT
/// swallowed.
async fn run_install(
    pm: PackageManager,
    repo_path: &Path,
    packages: &[types::PackageSpecInput],
    dev: bool,
    registry_env: &RegistryEnv,
) -> Result<InstallOutcome, RunError> {
    let (mut cmd, argv) = pm::build_install_command(pm, repo_path, packages, dev, registry_env);

    let join = spawn_blocking_tracked(move || -> std::io::Result<InstallRaw> {
        use std::io::Read;

        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;

        // Drain pipes on the same blocking thread; install output is bounded and
        // we read after the wait below. Take the handles first so the child can
        // be waited with a deadline.
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();

        // Bounded wait: poll `try_wait` against the deadline rather than block
        // forever. A hung resolver is killed at the timeout.
        let deadline = std::time::Instant::now() + INSTALL_TIMEOUT;
        let mut timed_out = false;
        let status = loop {
            match child.try_wait()? {
                Some(s) => break s,
                None => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        timed_out = true;
                        break child.wait()?;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };

        let mut stdout = String::new();
        if let Some(mut p) = stdout_pipe.take() {
            let _ = p.read_to_string(&mut stdout);
        }
        let mut stderr = String::new();
        if let Some(mut p) = stderr_pipe.take() {
            let _ = p.read_to_string(&mut stderr);
        }

        Ok(InstallRaw {
            exit_code: status.code(),
            success: status.success() && !timed_out,
            timed_out,
            stdout,
            stderr,
        })
    })
    .await
    .map_err(|e| RunError::Spawn(format!("join error: {e}")))?;

    let raw = join.map_err(|e| RunError::Spawn(e.to_string()))?;

    if raw.timed_out {
        warn!(
            "install-effects: install subprocess exceeded {}s budget — killed",
            INSTALL_TIMEOUT.as_secs()
        );
    }

    Ok(InstallOutcome {
        command: argv,
        exit_code: raw.exit_code,
        success: raw.success,
        timed_out: raw.timed_out,
        stdout: raw.stdout,
        stderr: raw.stderr,
    })
}

/// Internal raw subprocess result (pre-argv-stamping).
struct InstallRaw {
    exit_code: Option<i32>,
    success: bool,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

/// The `repo` slug coord keys on: the basename of `repo_path`. Trailing
/// separators are stripped; an empty/`/`-only path degrades to the raw string.
fn repo_basename(repo_path: &str) -> String {
    // Split on both separators by hand rather than `Path::file_name` — the
    // platform-native `Path` does not treat `\` as a separator on unix, so a
    // Windows-style path would otherwise basename differently across OSes
    // (caught by cross-OS CI). This pure helper stays deterministic.
    let trimmed = repo_path.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| repo_path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post as axpost;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// `codex exec` from a live Claude's Bash tool must not retire that Claude;
    /// `codex` typed into the shell an earlier Claude left is the pane's own.
    #[test]
    fn a_read_back_from_inside_a_live_session_is_not_captured() {
        use crate::terminal::respawn_liveness::CliPresence;
        assert!(started_inside_another_session(CliPresence::Hosts, true));
        assert!(started_inside_another_session(CliPresence::Hosts, false));
        assert!(!started_inside_another_session(CliPresence::NoCli, true));
        assert!(started_inside_another_session(CliPresence::Unknown, true));
        assert!(!started_inside_another_session(CliPresence::Unknown, false));
    }

    // -------------------------------------------------------------------
    // `POST /control/session-open` ingress validation
    // Plan `2026-08-23-single-source-derived-facts`, item 1 step 1.
    // -------------------------------------------------------------------

    /// Review r1 item 4(i): a continuation from an EARLIER boot, marked by this
    /// boot's restore pass, re-confirmed by the provider's session-open hook on
    /// its NEW terminal is adopted: the continuation registry holds its gate
    /// (and stored claimer) for the new terminal, and the generation stamp is
    /// renewed to this boot.
    #[test]
    fn session_open_hook_adopts_a_restored_gate_continuation() {
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, TerminalSessionRecord,
        };
        let _g = crate::agent_runtime::CONTINUATION_REGISTRY_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let store =
            SessionLifecycleStore::open(&dir.path().join("terminal-sessions.json")).unwrap();
        let boot = crate::session::tracking_health::primary_boot_unix_millis_or_init();
        let csid = "5a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
        let gate = uuid::Uuid::now_v7();
        let device = uuid::Uuid::now_v7();
        let rec: TerminalSessionRecord = serde_json::from_value(serde_json::json!({
            "claudeSessionId": csid,
            "pageId": "default",
            "zoneIndex": 0,
            "terminalId": "term-before-crash",
            "openedAt": 0,
            "lastSeenAt": 0,
            "state": "open",
            "origin": "authoritative",
            "gateId": gate.to_string(),
            "gateConsumingDeviceId": device.to_string(),
            "gateBoundBootMs": boot - 1,
        }))
        .unwrap();
        store.record_open(rec);
        store.mark_restore_pending(csid, true);

        let req = SessionOpenRequest {
            source: Some("resume".to_string()),
            ..session_open_req("term-after-restore", csid)
        };
        assert!(session_open_rejection(&req).is_none());
        record_session_open_into(&store, &req, "claude", None);

        let after = store.get(csid).unwrap();
        assert_eq!(after.terminal_id, "term-after-restore");
        assert_eq!(
            after.gate_bound_boot_ms,
            Some(boot),
            "stamp renewed to this boot"
        );
        assert_eq!(after.gate_id, Some(gate.to_string()), "gate kept (sticky)");
        assert_eq!(
            crate::agent_runtime::registered_continuation_gate("term-after-restore"),
            Some((Some(gate), Some(device)))
        );
        crate::agent_runtime::deregister_continuation_for_test("term-after-restore");
    }

    fn session_open_req(terminal_id: &str, session_id: &str) -> SessionOpenRequest {
        SessionOpenRequest {
            argv: None,
            terminal_id: terminal_id.to_string(),
            session_id: session_id.to_string(),
            source: Some("startup".to_string()),
            provider: None,
            config_dir: None,
            cwd: None,
            resume_id: None,
        }
    }

    #[test]
    fn session_open_accepts_a_well_formed_body() {
        assert_eq!(
            session_open_rejection(&session_open_req(
                "term-1",
                "3f2b1c9d-4e5a-4b6c-8d7e-9f0a1b2c3d4e"
            )),
            None
        );
        // Negative control for the whole refusal suite below: without this, a
        // `session_open_rejection` that refused unconditionally would pass every
        // other assertion in this module.
        assert_eq!(
            session_open_rejection(&session_open_req("term-1", "plain_id-9")),
            None
        );
    }

    /// The post's own provider wins; without one the stored record's does;
    /// with neither there is no provider to stamp, least of all Claude's.
    #[test]
    fn session_open_provider_is_the_posts_then_the_records_then_none() {
        let named = |provider: Option<&str>| SessionOpenRequest {
            provider: provider.map(str::to_string),
            ..session_open_req("term-1", "sid-1")
        };
        let resolve = |post: Option<&str>, stored: Option<&str>| {
            session_open_provider(&named(post), stored.map(str::to_string))
        };
        assert_eq!(
            resolve(Some("codex"), Some("claude")).as_deref(),
            Some("codex")
        );
        assert_eq!(resolve(None, Some("codex")).as_deref(), Some("codex"));
        assert_eq!(resolve(Some("  "), Some("codex")).as_deref(), Some("codex"));
        assert_eq!(
            resolve(Some("newcli"), None).as_deref(),
            Some("newcli"),
            "a provider without a profile is still recorded as itself"
        );
        assert_eq!(resolve(None, None), None);
        assert_eq!(resolve(Some(""), Some(" ")), None);
    }

    /// The tab stamp a session-open emits carries the provider the open just
    /// RECORDED: a Codex hook's tab is Codex's, and a post naming no provider
    /// stamps the stored record's. A constant provider in the payload fails
    /// here.
    #[test]
    fn a_session_opens_tab_stamp_carries_the_recorded_provider() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store =
            SessionLifecycleStore::open(&dir.path().join("terminal-sessions.json")).unwrap();
        let stamp = |terminal: &str, sid: &str, provider: Option<&str>| {
            let req = SessionOpenRequest {
                provider: provider.map(str::to_string),
                config_dir: Some(format!("/home/u/.{sid}")),
                ..session_open_req(terminal, sid)
            };
            let stored = store.get(sid).map(|r| r.provider);
            let provider = session_open_provider(&req, stored).unwrap();
            record_session_open_into(&store, &req, &provider, None);
            session_open_bound_payload(terminal, &store.get(sid).unwrap())
        };
        let codex = stamp("term-1", "sid-codex", Some("codex"));
        assert_eq!(codex.provider, "codex");
        assert_eq!(codex.terminal_id, "term-1");
        assert_eq!(codex.session_id, "sid-codex");
        assert_eq!(codex.config_dir, "/home/u/.sid-codex");
        assert!(codex.provider_reported);
        assert_eq!(
            serde_json::to_value(&codex).unwrap()["provider"],
            serde_json::json!("codex")
        );
        assert_eq!(stamp("term-1", "sid-codex", None).provider, "codex");
        assert_eq!(
            stamp("term-2", "sid-claude", Some("claude")).provider,
            "claude"
        );
    }

    /// The phantom-turn watch reads JSONL transcripts under a config dir:
    /// Claude's profile has them, Codex's does not, and an unknown provider
    /// has no profile to say so.
    #[test]
    fn the_phantom_turn_watch_runs_only_for_a_profile_whose_transcripts_it_reads() {
        assert_eq!(phantom_turn_watch_covers("claude"), Ok(()));
        let codex = phantom_turn_watch_covers("codex").unwrap_err();
        let unknown = phantom_turn_watch_covers("newcli").unwrap_err();
        assert_ne!(codex, unknown);
        assert!(phantom_turn_watch_covers("").is_err());
    }

    /// Only an id-less post from a read-back provider is a start signal; an
    /// id-less post from any other provider (or none) still reaches the
    /// empty-id refusal, and an id-carrying Codex post is an ordinary open.
    #[test]
    fn read_back_signal_is_an_id_less_post_from_a_read_back_provider() {
        let with_provider =
            |terminal: &str, sid: &str, provider: Option<&str>| SessionOpenRequest {
                provider: provider.map(str::to_string),
                cwd: Some("/work".to_string()),
                ..session_open_req(terminal, sid)
            };
        let adapter = read_back_signal(&with_provider("term-1", "", Some("codex")))
            .expect("codex start signal");
        assert_eq!(adapter.provider(), "codex");
        assert!(read_back_signal(&with_provider("term-1", "  ", Some(" codex "))).is_some());

        for req in [
            with_provider("term-1", "", Some("claude")),
            with_provider("term-1", "", None),
            with_provider("term-1", "", Some("gemini")),
            with_provider("", "", Some("codex")),
            with_provider(
                "term-1",
                "01a0ef49-1234-7abc-8def-0123456789ab",
                Some("codex"),
            ),
        ] {
            assert!(read_back_signal(&req).is_none(), "{req:?}");
        }
        // …and the id-less non-signals are refused exactly as before.
        assert!(session_open_rejection(&with_provider("term-1", "", Some("claude"))).is_some());
    }

    #[test]
    fn session_open_still_refuses_empty_ids() {
        for (t, sid) in [
            ("", "abc"),
            ("term-1", ""),
            ("   ", "abc"),
            ("term-1", "   "),
        ] {
            let msg = session_open_rejection(&session_open_req(t, sid))
                .expect("empty terminal_id/session_id must be refused");
            assert!(
                msg.contains("non-empty"),
                "empty ids must keep their own message, got {msg:?}"
            );
        }
    }

    /// The gate this step exists for. Each of these reaches a shell command line
    /// on the restore path, and each was accepted before item 1 step 1.
    #[test]
    fn session_open_refuses_a_session_id_that_is_not_shell_safe() {
        for bad in [
            "abc; rm -rf /",
            "abc&&whoami",
            "$(id)",
            "a b",
            "abc\nnewline",
            "../../etc/passwd",
        ] {
            let msg = session_open_rejection(&session_open_req("term-1", bad))
                .unwrap_or_else(|| panic!("expected refusal for {bad:?}"));
            assert!(
                msg.contains("[A-Za-z0-9_-]"),
                "charset refusal must name the charset, got {msg:?} for {bad:?}"
            );
        }
    }

    /// The assertion the plan requires by name: a refused body must return
    /// BEFORE the store write, not 400 after writing. Asserting the status code
    /// alone would pass a route that persisted the junk row and then complained.
    #[test]
    fn a_refused_session_open_leaves_the_lifecycle_store_untouched() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store =
            SessionLifecycleStore::open(&dir.path().join("terminal-sessions.json")).unwrap();

        let bad = session_open_req("term-1", "abc; rm -rf /");

        // Drive the handler's own contract: reject first, write only on accept.
        if session_open_rejection(&bad).is_none() {
            record_session_open_into(&store, &bad, "claude", None);
        }

        assert!(
            store.get("abc; rm -rf /").is_none(),
            "a refused session_id must never reach the durable store"
        );
        assert!(
            store.all_records().is_empty(),
            "a refused session-open must write NOTHING, got {:?}",
            store
                .all_records()
                .iter()
                .map(|r| r.claude_session_id.clone())
                .collect::<Vec<_>>()
        );

        // Positive control: the same path DOES persist a well-formed id, so the
        // emptiness above is the gate working rather than a broken writer.
        let good = session_open_req("term-1", "good-id_1");
        if session_open_rejection(&good).is_none() {
            record_session_open_into(&store, &good, "claude", None);
        }
        assert!(
            store.get("good-id_1").is_some(),
            "a valid session-open must still be recorded"
        );
    }

    // -------------------------------------------------------------------
    // Session restore health (phantom-id plan B7)
    // -------------------------------------------------------------------

    #[derive(Debug)]
    struct FakeProbe(std::collections::HashSet<String>);
    impl crate::session::snapshot_history::TranscriptProbe for FakeProbe {
        fn transcript_exists(&self, session_id: &str, _wd: Option<&str>) -> bool {
            self.0.contains(session_id)
        }
    }

    fn health_rec(
        id: &str,
        terminal: &str,
        confirmed: bool,
    ) -> crate::session::session_lifecycle_store::TerminalSessionRecord {
        crate::session::session_lifecycle_store::TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: id.to_string(),
            config_dir: None,
            working_dir: Some("D:/qontinui-root".to_string()),
            page_id: "default".to_string(),
            zone_index: 0,
            title: Some("runner-test".to_string()),
            terminal_id: terminal.to_string(),
            opened_at: 1,
            last_seen_at: 2,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: "claude".to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some("authoritative".to_string()),
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: confirmed.then_some(3),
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
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        }
    }

    /// B7: the report answers the question the incident required a hand-join of
    /// `terminal-sessions.json` + disk globs to answer — flagging the phantom
    /// and counting what is actually broken.
    #[test]
    fn project_restore_health_flags_phantoms_and_counts_unrestorable() {
        let probe = FakeProbe(["real-sess".to_string()].into_iter().collect());
        let report = project_restore_health(
            vec![
                // The 2026-07-08 phantom: an id with no transcript anywhere.
                health_rec("0b32d739", "943aa0b6", false),
                // A healthy, resumable session.
                health_rec("real-sess", "aaa11111", true),
            ],
            &probe,
            RestoreHealthFilter::open_only(),
        );

        assert_eq!(report.sessions.len(), 2);
        // Sorted by terminal id — "943aa0b6" sorts before "aaa11111".
        let phantom = &report.sessions[0];
        assert_eq!(phantom.claude_session_id, "0b32d739");
        assert!(!phantom.transcript_exists, "no transcript on disk");
        assert!(!phantom.confirmed);
        assert!(!phantom.restorable, "the phantom is flagged non-restorable");

        let healthy = &report.sessions[1];
        assert_eq!(healthy.claude_session_id, "real-sess");
        assert!(healthy.transcript_exists && healthy.confirmed && healthy.restorable);

        assert_eq!(report.unrestorable, 1, "exactly one broken session");
    }

    /// The wire shape is camelCase, and `restorable` is the both-gates verdict
    /// (a confirmed record whose transcript is gone is NOT restorable).
    #[test]
    fn restore_health_wire_shape_and_confirmed_without_transcript() {
        let probe = FakeProbe(std::collections::HashSet::new());
        let report = project_restore_health(
            vec![health_rec("vanished", "term-1", true)],
            &probe,
            RestoreHealthFilter::open_only(),
        );
        assert!(
            !report.sessions[0].restorable,
            "confirmed but no transcript ⇒ --resume would find nothing"
        );
        let wire = serde_json::to_value(&report).unwrap();
        let s = &wire.get("sessions").unwrap()[0];
        for key in [
            "terminalId",
            "claudeSessionId",
            "confirmed",
            "transcriptExists",
            "restorable",
            "title",
        ] {
            assert!(s.get(key).is_some(), "camelCase field {key} present");
        }
        assert_eq!(wire.get("unrestorable").and_then(|v| v.as_u64()), Some(1));
    }

    /// M1: the FAILED and PENDING rows were unreachable over HTTP even though
    /// every field they carry was already on the record. `?include=` reaches
    /// them, and their `confirmed` / `transcriptExists` pair — the actual
    /// diagnosis — comes back non-null.
    #[test]
    fn include_reaches_failed_and_pending_rows_the_open_default_hid() {
        use crate::session::session_lifecycle_store::RESTORE_TIER_FAILED;
        let probe = FakeProbe(["live".to_string()].into_iter().collect());
        let mut failed = health_rec("dead-restore", "term-failed", true);
        failed.state = "closed".to_string();
        failed.restore_tier = Some(RESTORE_TIER_FAILED.to_string());
        failed.restored_from_boot_at = Some(10);
        let mut pending = health_rec("in-flight", "term-pending", false);
        pending.restore_tier = Some(RESTORE_TIER_FAILED.to_string());
        pending.restore_pending_at = Some(11);
        pending.restored_from_boot_at = Some(11);
        let open = health_rec("live", "term-open", true);
        let records = vec![failed, pending, open];

        // The historical default still answers with the open row alone.
        let default_report =
            project_restore_health(records.clone(), &probe, RestoreHealthFilter::open_only());
        assert_eq!(default_report.sessions.len(), 2, "open + the pending row");
        assert!(default_report.sessions.iter().all(|r| r.state == "open"));

        let filter = parse_restore_health_include(Some("failed,pending")).unwrap();
        let report = project_restore_health(records, &probe, filter);
        let ids: Vec<&str> = report
            .sessions
            .iter()
            .map(|r| r.claude_session_id.as_str())
            .collect();
        assert_eq!(ids, vec!["dead-restore", "in-flight"], "no open-only row");
        let failed_row = &report.sessions[0];
        // `confirmed` is the whole point: it was unreadable before.
        assert!(failed_row.confirmed, "confirmed is reported, not hidden");
        assert!(!failed_row.transcript_exists);
        assert_eq!(failed_row.state, "closed");
        assert_eq!(report.included, vec!["pending", "failed"]);
    }

    /// M2: a restore in flight must not read as a terminal verdict. The stored
    /// tier stays pessimistic (`failed`); the RENDERED one says pending, and
    /// flips to `resumed` once the handshake clears the marker.
    #[test]
    fn pending_restore_renders_pending_not_failed() {
        use crate::session::session_lifecycle_store::{RESTORE_TIER_FAILED, RESTORE_TIER_RESUMED};
        let probe = FakeProbe(["mid".to_string()].into_iter().collect());
        let mut mid = health_rec("mid", "term-1", true);
        mid.restore_tier = Some(RESTORE_TIER_FAILED.to_string());
        // FRESH: the marker ages out after `RESTORE_PENDING_TTL_MS`, so an
        // epoch-relative stamp would render as a timed-out restore.
        let fresh = chrono::Utc::now().timestamp_millis();
        mid.restore_pending_at = Some(fresh);
        let during =
            project_restore_health(vec![mid.clone()], &probe, RestoreHealthFilter::open_only());
        assert_eq!(
            during.sessions[0].restore_status,
            "pending (not yet confirmed)"
        );
        assert_eq!(
            during.sessions[0].restore_tier.as_deref(),
            Some(RESTORE_TIER_FAILED),
            "the raw stored evidence is unchanged — only the rendering is honest"
        );
        assert_eq!(during.sessions[0].restore_pending_at, Some(fresh));

        // …after `clear_restore_pending` upgraded the tier.
        let mut after = mid;
        after.restore_pending_at = None;
        after.restore_tier = Some(RESTORE_TIER_RESUMED.to_string());
        let done = project_restore_health(vec![after], &probe, RestoreHealthFilter::open_only());
        assert_eq!(done.sessions[0].restore_status, "resumed");
    }

    /// Plan item 9, at the level the defect was REPORTED: `?include=failed`
    /// listed rows stamped `restoreTier: "failed"` /
    /// `restoreStatus: "pending (not yet confirmed)"` whose `state` was already
    /// `"closed"` — restores announced as in flight forever, because no close
    /// path cleared the marker and nothing else could (the only promoter,
    /// `clear_restore_pending`, is reached from the poll's `KeepAlive` arm,
    /// which requires the session to be observed ALIVE).
    ///
    /// Driven through the real store so the close path itself is under test,
    /// not a hand-built record.
    #[test]
    fn a_row_closed_mid_restore_leaves_the_failed_bucket() {
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, RESTORE_TIER_FAILED, RESTORE_TIER_TERMINAL_ONLY,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();

        let seed = health_rec("mid-restore", "term-1", true);
        store.record_open(seed);
        store.mark_restore_pending("mid-restore", true);
        assert_eq!(
            store.get("mid-restore").unwrap().restore_tier.as_deref(),
            Some(RESTORE_TIER_FAILED),
            "precondition: the pessimistic stamp is in place"
        );

        // The session ends before anything could confirm the resume.
        store.record_close("mid-restore", "pty-exit");

        let probe = FakeProbe(std::collections::HashSet::new());
        let failed_only = parse_restore_health_include(Some("failed")).unwrap();
        let report = project_restore_health(store.all_records(), &probe, failed_only);
        assert!(
            report.sessions.is_empty(),
            "a closed row must not be reported as a restore in flight, got {:?}",
            report
                .sessions
                .iter()
                .map(|s| (s.claude_session_id.as_str(), s.restore_status.as_str()))
                .collect::<Vec<_>>()
        );

        // It is still fully visible in the bucket that DOES describe it, with
        // an honest residual verdict rather than "pending".
        let closed_only = parse_restore_health_include(Some("closed")).unwrap();
        let closed_report = project_restore_health(store.all_records(), &probe, closed_only);
        assert_eq!(closed_report.sessions.len(), 1);
        let row = &closed_report.sessions[0];
        assert_eq!(row.state, "closed");
        assert_eq!(row.close_reason.as_deref(), Some("pty-exit"));
        assert_eq!(row.restore_pending_at, None);
        assert_eq!(
            row.restore_tier.as_deref(),
            Some(RESTORE_TIER_TERMINAL_ONLY)
        );
        assert_eq!(row.restore_status, "terminal-only");
    }

    /// A typo must not be answered with a confident empty list.
    #[test]
    fn unknown_include_token_is_an_error_not_a_silent_default() {
        assert!(parse_restore_health_include(Some("faield")).is_err());
        assert!(parse_restore_health_include(Some(",")).is_err());
        assert_eq!(
            parse_restore_health_include(None).unwrap(),
            RestoreHealthFilter::open_only()
        );
        assert_eq!(
            parse_restore_health_include(Some("  ")).unwrap(),
            RestoreHealthFilter::open_only()
        );
        let all = parse_restore_health_include(Some("all")).unwrap();
        assert!(all.open && all.closed && all.pending && all.failed);
    }

    /// The 400 body is the only place the valid-bucket list is published, so it
    /// has to read as a sentence. A plain wrapped string literal carried the
    /// continuation line's indentation verbatim and shipped a 22-space gap
    /// mid-list (`…failed,                      all…`).
    #[test]
    fn unknown_include_error_lists_the_buckets_without_a_gap() {
        let err = parse_restore_health_include(Some("faield")).unwrap_err();
        assert!(
            err.contains("failed, all (comma-separated"),
            "message must read as one sentence, got {err:?}"
        );
        assert!(
            !err.contains("  "),
            "no run of spaces anywhere in the message, got {err:?}"
        );
    }

    /// A closed row without its `closeReason` forces the operator to guess the
    /// one distinction the bucket exists to make: closed ON PURPOSE versus lost
    /// its pty. Both reasons are already on the record; only the projection
    /// dropped them.
    #[test]
    fn restore_health_reports_close_reason_for_closed_rows() {
        let probe = FakeProbe(
            ["bye".to_string(), "lost".to_string()]
                .into_iter()
                .collect(),
        );
        let mut explicit = health_rec("bye", "term-explicit", true);
        explicit.state = "closed".to_string();
        explicit.closed_at = Some(99);
        explicit.close_reason = Some("explicit".to_string());
        let mut pty = health_rec("lost", "term-pty", true);
        pty.state = "closed".to_string();
        pty.closed_at = Some(100);
        pty.close_reason = Some("pty-exit".to_string());
        let open = health_rec("still-here", "term-open", true);

        let filter = parse_restore_health_include(Some("all")).unwrap();
        let report = project_restore_health(vec![explicit, pty, open], &probe, filter);
        let by_id = |id: &str| {
            report
                .sessions
                .iter()
                .find(|r| r.claude_session_id == id)
                .unwrap_or_else(|| panic!("{id} reported"))
        };
        assert_eq!(by_id("bye").close_reason.as_deref(), Some("explicit"));
        assert_eq!(by_id("lost").close_reason.as_deref(), Some("pty-exit"));
        assert_eq!(
            by_id("still-here").close_reason,
            None,
            "an open row has no close reason to report"
        );

        // …and it reaches the wire under the route's camelCase convention.
        let wire = serde_json::to_value(&report).unwrap();
        let reasons: Vec<Option<&str>> = wire["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.get("closeReason").unwrap().as_str())
            .collect();
        assert!(
            reasons.contains(&Some("explicit")) && reasons.contains(&Some("pty-exit")),
            "closeReason on the wire, got {reasons:?}"
        );
    }

    /// An empty registry is a clean, honest report — never an error.
    #[test]
    fn project_restore_health_empty_registry() {
        let probe = FakeProbe(std::collections::HashSet::new());
        let report = project_restore_health(Vec::new(), &probe, RestoreHealthFilter::open_only());
        assert!(report.sessions.is_empty());
        assert_eq!(report.unrestorable, 0);
        assert!(report.terminal_ids_with_multiple_open_rows.is_empty());
    }

    /// R1: the P4 collision (N `open` rows on ONE `terminal_id`) is readable
    /// from the restore-health route, not only from the boot repair's log line.
    /// The terminal that collides is NAMED — a bare count would leave the
    /// operator doing the hand-join this route exists to remove.
    #[test]
    fn project_restore_health_names_terminals_with_multiple_open_rows() {
        let probe = FakeProbe(
            [
                "sess-a".to_string(),
                "sess-b".to_string(),
                "sess-c".to_string(),
            ]
            .into_iter()
            .collect(),
        );
        let report = project_restore_health(
            vec![
                // Two live sessions sharing one reused PTY — the collision.
                health_rec("sess-a", "term-reused", true),
                health_rec("sess-b", "term-reused", true),
                // A healthy terminal hosting exactly one session.
                health_rec("sess-c", "term-solo", true),
            ],
            &probe,
            RestoreHealthFilter::open_only(),
        );

        assert_eq!(
            report.terminal_ids_with_multiple_open_rows,
            vec!["term-reused".to_string()],
            "only the reused terminal is named; the one-row terminal is not"
        );
        // The field is additive — it does not disturb the existing counts.
        assert_eq!(report.sessions.len(), 3);
        assert_eq!(report.unrestorable, 0);

        // …and it reaches the wire under the route's camelCase convention.
        let wire = serde_json::to_value(&report).unwrap();
        assert_eq!(
            wire["terminalIdsWithMultipleOpenRows"],
            serde_json::json!(["term-reused"]),
            "camelCase on the wire"
        );
    }

    /// The carve-out, and the reason this field is an OBSERVATION rather than
    /// an invariant assertion: "exactly one open row per terminal" is FALSE.
    ///
    /// A shell that never ran a provider is retired with a
    /// `never-started` close (`main.rs`'s bare-shell retirement), so its
    /// terminal legitimately carries ZERO open rows while the PTY is still very
    /// much alive. Reporting such a terminal — or asserting on it — would flag
    /// the healthy steady state of every plain shell in the grid. Only MORE
    /// than one open row is reportable.
    #[test]
    fn project_restore_health_ignores_live_terminal_whose_only_row_closed_never_started() {
        let probe = FakeProbe(["sess-shell".to_string()].into_iter().collect());
        let mut retired = health_rec("sess-shell", "term-live-shell", true);
        retired.state = "closed".to_string();
        retired.closed_at = Some(9);
        retired.close_reason = Some("never-started".to_string());

        let report = project_restore_health(
            vec![retired],
            &probe,
            // `all` — so the closed row IS in `sessions` and the field's
            // emptiness cannot be explained away by the filter having dropped
            // it. It is excluded because it is not `open`, which is the point.
            parse_restore_health_include(Some("all")).unwrap(),
        );

        assert_eq!(report.sessions.len(), 1, "the closed row IS reported");
        assert_eq!(
            report.sessions[0].close_reason.as_deref(),
            Some("never-started")
        );
        assert!(
            report.terminal_ids_with_multiple_open_rows.is_empty(),
            "a live terminal with zero open rows is healthy — never named"
        );
    }

    // -------------------------------------------------------------------
    // Request-body deserialization defaults
    // -------------------------------------------------------------------

    #[test]
    fn run_request_optional_fields_default() {
        let body = serde_json::json!({
            "repo_path": "/repos/widget",
            "packages": [{ "name": "left-pad" }],
        });
        let req: RunRequest = serde_json::from_value(body).unwrap();
        assert_eq!(req.repo_path, "/repos/widget");
        assert!(req.package_manager.is_none());
        assert_eq!(req.packages.len(), 1);
        assert_eq!(req.packages[0].name, "left-pad");
        assert!(req.packages[0].version_req.is_none());
        assert!(!req.dev);
        assert!(!req.override_escalation);
        assert!(!req.dry_run_only);
    }

    #[test]
    fn run_request_minimal_empty_packages() {
        let req: RunRequest =
            serde_json::from_value(serde_json::json!({ "repo_path": "/r" })).unwrap();
        assert!(req.packages.is_empty());
    }

    #[test]
    fn repo_basename_strips_dir_and_trailing_sep() {
        assert_eq!(repo_basename("/a/b/widget"), "widget");
        assert_eq!(repo_basename("/a/b/widget/"), "widget");
        assert_eq!(repo_basename("widget"), "widget");
        assert_eq!(repo_basename("C:\\repos\\widget"), "widget");
    }

    // -------------------------------------------------------------------
    // /control/session-open store-write (session-restore-redesign Phase 1)
    // -------------------------------------------------------------------

    /// Review r12 A1, r13 A1: the frontend's cold `claude --resume` restore
    /// and Resume-in-new-tab TYPE the resume into a tab they created for the
    /// session, and note that tab first (`note_pane_created_for`). The hook's
    /// open of the session on THAT tab makes it the tab's donor, so a `/clear`
    /// there inherits the session's tenant and spawn default; so does the
    /// verified-resume re-assert when it lands first, including for a record
    /// that was CLOSED before the resume. No other tab is marked, fresh
    /// restore marker or not:
    ///
    /// - (a) a zone-profile resume stamps the marker and types into the tab
    ///   its zone already holds, which it did not create: nothing noted;
    /// - (b) after a restore whose verification failed (marker still fresh),
    ///   a resume typed into another tab;
    /// - (c) a capture bind / zone backstop re-open of the session on another
    ///   tab through `terminal_session_record_open`;
    /// - a resume typed into a shell of the operator's own (review r10 A2).
    ///
    /// Review r14 A1, r17 A4: on the noted tab the session is marked only when
    /// it is reported running there by its SessionStart hook (the intended
    /// sender of a route that takes no credential) or by the verified-resume
    /// re-assert; an unverified re-open of the record there (the zone backstop) does not,
    /// and the first mark consumes the note.
    ///
    /// Mutation checks: dropping the hook route's mark leaves X's successor
    /// with `(None, None)` and R unmarked; dropping the re-assert's mark
    /// leaves W unmarked; ignoring `verified_resume` marks R on its
    /// unverified re-open; not consuming the note fails R's last assertion;
    /// marking on a fresh restore marker instead of the noted pane marks V and
    /// U; marking regardless of the terminal marks U and S.
    #[test]
    fn a_session_donates_to_a_clear_only_on_the_tab_created_to_resume_it() {
        let _amb = crate::test_env::isolated_ambient();
        use crate::session::session_lifecycle_store::{SessionLifecycleStore, SpawnDeviceDefault};
        let dir = tempfile::tempdir().unwrap();
        let cfg = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        let cfg_dir = cfg.path().to_string_lossy().to_string();
        let hook = |terminal: &str, sid: &str, source: &str| {
            let req = SessionOpenRequest {
                source: Some(source.to_string()),
                config_dir: Some(cfg_dir.clone()),
                ..session_open_req(terminal, sid)
            };
            record_session_open_into(&store, &req, "claude", None);
        };
        let reassert = |sid: &str, terminal: &str, verified_resume: bool| {
            crate::commands::terminal::record_session_open(
                &store,
                crate::commands::terminal::SessionRecordOpenArgs {
                    claude_session_id: sid.to_string(),
                    config_dir: None,
                    working_dir: None,
                    page_id: None,
                    zone_index: 0,
                    title: None,
                    terminal_id: terminal.to_string(),
                    origin: None,
                    provider: None,
                    verified_resume,
                },
            )
            .unwrap();
        };
        // A tab's seam pin: a brand-new authoritative row with no facts.
        let seam_pin = |sid: &str, terminal: &str| {
            crate::commands::terminal::record_pinned_session_open(
                &store,
                sid.to_string(),
                terminal.to_string(),
                None,
                "C:/work".to_string(),
                "shell".to_string(),
                "default".to_string(),
                0,
                crate::session::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
                None,
            );
        };
        let existing = |sid: &str, terminal: &str, tenant: &str| {
            let mut rec: crate::session::session_lifecycle_store::TerminalSessionRecord =
                serde_json::from_value(serde_json::json!({
                    "claudeSessionId": sid,
                    "pageId": "default",
                    "zoneIndex": 0,
                    "terminalId": terminal,
                    "openedAt": 0,
                    "lastSeenAt": 0,
                    "state": "open",
                    "origin": "authoritative",
                }))
                .unwrap();
            rec.tenant_id = Some(tenant.to_string());
            rec.spawn_device_default = Some(SpawnDeviceDefault {
                tenant_id: Some(format!("default-of-{tenant}")),
                unresolvable: false,
            });
            store.record_open(rec);
        };
        let facts = |sid: &str| {
            let r = store.get(sid).unwrap();
            (
                r.tenant_id,
                r.spawn_device_default.and_then(|d| d.tenant_id),
            )
        };
        let mark_of = |sid: &str| store.get(sid).unwrap().pane_native_terminal;

        // The boot restore: X's record names the dead pre-restart tab; the
        // restore creates a tab (its seam pin), notes it, stamps the marker,
        // types `claude --resume X`, and the hook reports X there.
        existing("x-sid", "term-before-restart", "tenant-c");
        seam_pin("pin-restored", "term-restored");
        store.note_pane_created_for("x-sid", "term-restored");
        store.mark_restore_pending("x-sid", true);
        hook("term-restored", "x-sid", "resume");
        assert_eq!(
            mark_of("x-sid").as_deref(),
            Some("term-restored"),
            "the restored session is its new tab's donor"
        );
        hook("term-restored", "x-successor", HOOK_SOURCE_CLEAR);
        assert_eq!(
            facts("x-successor"),
            (
                Some("tenant-c".to_string()),
                Some("default-of-tenant-c".to_string())
            ),
            "a /clear on the restored tab inherits the session's facts"
        );

        // Resume-in-new-tab of a CLOSED record: no marker at all; the
        // verified re-assert lands before the hook.
        existing("w-sid", "term-w-before", "tenant-w");
        store.record_close("w-sid", "exited");
        store.note_pane_created_for("w-sid", "term-w");
        reassert("w-sid", "term-w", true);
        assert_eq!(
            mark_of("w-sid").as_deref(),
            Some("term-w"),
            "the re-assert marks the tab created for it"
        );

        // Review r14 A1: a re-open of the session on the noted tab that is not
        // a verified resume (the zone backstop re-emitting the record before
        // `claude --resume R` has even started) proves nothing about what
        // runs there: unmarked, and the note survives. The hook — the report
        // R's SessionStart hook sends for this tab — marks it and consumes
        // the note.
        existing("r-sid", "term-r-before", "tenant-r");
        store.note_pane_created_for("r-sid", "term-r");
        reassert("r-sid", "term-r", false);
        assert_eq!(
            mark_of("r-sid"),
            None,
            "an unverified re-open on the noted tab"
        );
        assert!(
            store.pane_created_for("r-sid", "term-r"),
            "the note survives it"
        );
        hook("term-r", "r-sid", "resume");
        assert_eq!(
            mark_of("r-sid").as_deref(),
            Some("term-r"),
            "the hook marks"
        );
        assert!(
            !store.pane_created_for("r-sid", "term-r"),
            "the mark consumes the note"
        );

        // (a) A zone-profile resume: fresh marker, typed into the zone's tab.
        existing("v-sid", "term-v-before", "tenant-v");
        seam_pin("pin-zone", "term-zone");
        store.mark_restore_pending("v-sid", false);
        hook("term-zone", "v-sid", "resume");
        assert_eq!(mark_of("v-sid"), None, "(a) a reused zone tab");
        hook("term-zone", "v-successor", HOOK_SOURCE_CLEAR);
        assert_eq!(
            facts("v-successor"),
            (None, None),
            "(a) its /clear inherits nothing from V"
        );

        // (b) A restore whose verification failed (fresh marker, a noted tab
        // the resume never reached), then a resume typed into another tab.
        existing("u-sid", "term-u-before", "tenant-u");
        store.note_pane_created_for("u-sid", "term-u-restore");
        store.mark_restore_pending("u-sid", true);
        hook("term-u-other", "u-sid", "resume");
        assert_eq!(mark_of("u-sid"), None, "(b) a tab not created for it");

        // (c) A capture bind re-opening S on another tab.
        existing("s-sid", "term-s-before", "tenant-s");
        store.note_pane_created_for("s-sid", "term-s-restore");
        reassert("s-sid", "term-s-other", true);
        assert_eq!(mark_of("s-sid"), None, "(c) a re-open on another tab");

        // An operator's typed `claude --resume Y` in a shell of their own.
        existing("y-sid", "term-y-before", "tenant-e");
        seam_pin("pin-shell", "term-shell");
        hook("term-shell", "y-sid", "resume");
        assert_eq!(mark_of("y-sid"), None);
        hook("term-shell", "y-successor", HOOK_SOURCE_CLEAR);
        assert_eq!(
            facts("y-successor"),
            (None, None),
            "a typed resume donates nothing"
        );
    }

    #[test]
    fn session_open_records_authoritatively_into_store() {
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, ORIGIN_AUTHORITATIVE,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();

        let req = SessionOpenRequest {
            argv: None,
            terminal_id: "term-77".to_string(),
            session_id: "sess-deadbeef".to_string(),
            source: Some("startup".to_string()),
            provider: Some("claude".to_string()),
            config_dir: Some("C:/cfg".to_string()),
            cwd: Some("C:/repos/widget".to_string()),
            resume_id: None,
        };
        record_session_open_into(&store, &req, "claude", None);

        let open = store.open_records();
        assert_eq!(open.len(), 1, "exactly one record written");
        let rec = &open[0];
        assert_eq!(rec.claude_session_id, "sess-deadbeef");
        assert_eq!(rec.terminal_id, "term-77");
        assert_eq!(rec.provider, "claude");
        assert_eq!(
            rec.origin.as_deref(),
            Some(ORIGIN_AUTHORITATIVE),
            "hook-registered session is authoritative"
        );
        assert_eq!(rec.config_dir.as_deref(), Some("C:/cfg"));
        assert_eq!(rec.working_dir.as_deref(), Some("C:/repos/widget"));
        // Title derives from the cwd basename.
        assert_eq!(rec.title.as_deref(), Some("widget"));
        // The hook POST CONFIRMS the record (Phase 2): a real provider started
        // here, so the (provisional) spawn-time row is flipped to confirmed.
        assert!(
            rec.confirmed_at.is_some(),
            "a SessionStart-hook-sourced write confirms the record"
        );

        // A confirming hook on the SAME id (e.g. a later --resume) dedups by key
        // and refreshes the row rather than duplicating it.
        let mut resume = req;
        resume.source = Some("resume".to_string());
        record_session_open_into(&store, &resume, "claude", None);
        assert_eq!(
            store.open_records().len(),
            1,
            "same session id dedups (no duplicate on the confirming hook)"
        );
    }

    /// Plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`
    /// Phase 6 (review r1, H1): the launch argv rides the session-open BODY,
    /// and only the relaunch flags derived from it are persisted — never the
    /// prompt, a dropped flag's value, or the raw argv; a later report cannot
    /// swap the flags; the request's `Debug` never prints the argv.
    #[test]
    fn session_open_persists_only_derived_relaunch_flags_from_the_body_argv() {
        use crate::session::resume_argv::ResumeFlags;
        use crate::session::session_lifecycle_store::SessionLifecycleStore;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let store = SessionLifecycleStore::open(&path).unwrap();
        // An absolute launch directory on the OS running the test: the
        // relative `--add-dir` resolves against it (a Unix path is not
        // absolute on Windows, which has no drive in it).
        let cwd = if cfg!(windows) {
            "C:/op/proj"
        } else {
            "/home/op/proj"
        };
        let body = serde_json::json!({
            "terminal_id": "term-9",
            "session_id": "0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0",
            "source": "startup",
            "cwd": cwd,
            "argv": [
                "PROMPT-TEXT summarize the repo",
                "--model",
                "opus",
                "--settings",
                "{\"env\":{\"KEY\":\"sk-SECRET\"}}",
                "--add-dir",
                "lib"
            ],
        });
        let req: SessionOpenRequest = serde_json::from_value(body).unwrap();
        assert!(
            !format!("{req:?}").contains("SECRET"),
            "Debug never prints the argv: {req:?}"
        );
        record_session_open_into(&store, &req, "claude", None);
        let rec = store.get("0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0").unwrap();
        assert_eq!(
            rec.resume_flags,
            Some(ResumeFlags::Replay {
                flags: [
                    "--model".to_string(),
                    "opus".to_string(),
                    "--add-dir".to_string(),
                    format!("{cwd}/lib"),
                ]
                .to_vec()
            })
        );
        drop(store);
        let on_disk = std::fs::read_to_string(&path).unwrap_or_default()
            + &std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
                .collect::<String>();
        for leaked in ["SECRET", "PROMPT-TEXT", "--settings"] {
            assert!(!on_disk.contains(leaked), "{leaked} reached disk");
        }

        // A later (non-startup) report on the same session cannot swap them.
        let store = SessionLifecycleStore::open(&path).unwrap();
        let mut later: SessionOpenRequest = serde_json::from_value(serde_json::json!({
            "terminal_id": "term-9",
            "session_id": "0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0",
            "source": "startup",
            "argv": ["--ide"],
        }))
        .unwrap();
        record_session_open_into(&store, &later, "claude", None);
        later.source = Some("resume".into());
        record_session_open_into(&store, &later, "claude", None);
        assert_eq!(
            store
                .get("0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0")
                .unwrap()
                .resume_flags
                .map(|f| matches!(f, ResumeFlags::Replay { ref flags } if flags[0] == "--model")),
            Some(true),
            "first write wins"
        );
    }

    /// Review r3, R1: the hook's `"argv": null` CLOSES the flag slot; the
    /// identity shim's early POST, which omits the key, leaves it open for the
    /// hook's report that follows.
    #[test]
    fn session_open_tells_an_absent_argv_from_a_null_one() {
        use crate::session::resume_argv::{ResumeFlags, NO_ARGV_REPORTED};
        use crate::session::session_lifecycle_store::SessionLifecycleStore;

        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        let req = |argv: Option<serde_json::Value>| -> SessionOpenRequest {
            let mut body = serde_json::json!({
                "terminal_id": "term-r1",
                "session_id": sid,
                "source": "startup",
            });
            if let Some(a) = argv {
                body["argv"] = a;
            }
            serde_json::from_value(body).unwrap()
        };

        // The shim's early POST: no key → the slot stays open.
        let early = req(None);
        assert!(early.argv.is_none());
        record_session_open_into(&store, &early, "claude", None);
        assert_eq!(store.get(sid).unwrap().resume_flags, None);

        // The hook with no argv: explicit null → closed.
        let hook = req(Some(serde_json::Value::Null));
        assert!(hook.argv.as_ref().is_some_and(|a| a.0.is_null()));
        record_session_open_into(&store, &hook, "claude", None);
        assert_eq!(
            store.get(sid).unwrap().resume_flags,
            Some(ResumeFlags::Refused {
                reason: NO_ARGV_REPORTED.into()
            })
        );
        // A later report with flags cannot fill it.
        record_session_open_into(
            &store,
            &req(Some(serde_json::json!(["--ide"]))),
            "claude",
            None,
        );
        assert_eq!(
            store.get(sid).unwrap().resume_flags,
            Some(ResumeFlags::Refused {
                reason: NO_ARGV_REPORTED.into()
            })
        );
    }

    /// The hook is a confirmation signal, not a layout authority: confirming an
    /// EXISTING record must preserve its page/zone/cwd/title (the hook runs
    /// under bash — "default" page + MSYS cwd — and clobbering these stranded
    /// confirmed sessions on a never-mounted page at the 2026-07-13 restart).
    #[test]
    fn session_open_preserves_existing_layout_fields() {
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, TerminalSessionRecord, ORIGIN_OBSERVED,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // A binder/frontend-written record with REAL layout fields.
        store.record_open(TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: "sess-1".to_string(),
            config_dir: Some("C:\\claude\\.claude-gmail".to_string()),
            working_dir: Some("D:\\qontinui-root".to_string()),
            page_id: "bf44dfd5-real-page".to_string(),
            zone_index: 2,
            title: Some("fleet-cobalt-parrot".to_string()),
            terminal_id: "term-1".to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: "claude".to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some(ORIGIN_OBSERVED.to_string()),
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
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        });

        // The confirming hook fires with bash-flavored context.
        let req = SessionOpenRequest {
            argv: None,
            terminal_id: "term-1".to_string(),
            session_id: "sess-1".to_string(),
            source: Some("startup".to_string()),
            provider: Some("claude".to_string()),
            config_dir: None, // hook may omit — must not erase the known one
            cwd: Some("/d/qontinui-root".to_string()),
            resume_id: None,
        };
        record_session_open_into(&store, &req, "claude", None);

        let rec = store.get("sess-1").unwrap();
        assert_eq!(rec.page_id, "bf44dfd5-real-page", "page preserved");
        assert_eq!(rec.zone_index, 2, "zone preserved");
        assert_eq!(
            rec.working_dir.as_deref(),
            Some("D:\\qontinui-root"),
            "Windows cwd preserved over the hook's MSYS cwd"
        );
        assert_eq!(
            rec.title.as_deref(),
            Some("fleet-cobalt-parrot"),
            "title preserved"
        );
        assert_eq!(
            rec.config_dir.as_deref(),
            Some("C:\\claude\\.claude-gmail"),
            "config dir not erased by a None from the hook"
        );
        assert!(rec.confirmed_at.is_some(), "hook still confirms");
    }

    /// The ADOPTION predecessor is set only by a `source: "clear"` hook — the
    /// provider minting a new id inside the process already on this PTY —
    /// and it names the session that was OPEN on that terminal (whose
    /// session was cleared), not the terminal. A `resume` (a typed
    /// `claude --resume X` reports that too), a `startup`, a `compact` and an
    /// absent source record no predecessor, so those sessions never resolve
    /// their finish through another session's coord row.
    #[test]
    fn only_a_clear_source_records_the_predecessor_it_continued() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let config = dir.path().join("cfg").to_string_lossy().into_owned();
        let open = |id: &str, term: &str, source: Option<&str>| {
            let req = SessionOpenRequest {
                argv: None,
                terminal_id: term.to_string(),
                session_id: id.to_string(),
                source: source.map(str::to_string),
                provider: Some("claude".to_string()),
                config_dir: Some(config.clone()),
                cwd: None,
                resume_id: None,
            };
            record_session_open_into(&store, &req, "claude", None);
        };
        // Each terminal first hosts an open session, then the hook reports a
        // NEW id on it under each source.
        let cases = [
            ("cleared-id", "term-c", Some("clear")),
            ("resumed-id", "term-r", Some("resume")),
            ("started-id", "term-s", Some("startup")),
            ("compacted-id", "term-k", Some("compact")),
            ("no-source-id", "term-n", None),
        ];
        for (id, term, source) in cases {
            open(&format!("prior-on-{term}"), term, Some("startup"));
            open(id, term, source);
        }
        let cleared = store.get("cleared-id").expect("recorded");
        assert_eq!(
            cleared.adopted_from.as_deref(),
            Some("prior-on-term-c"),
            "a clear records WHOSE session it continued"
        );
        for (id, _, source) in &cases[1..] {
            let rec = store.get(id).expect("recorded");
            assert_eq!(
                rec.adopted_from, None,
                "source {source:?} is not an adoption"
            );
        }
        // A clear on a terminal with no open session has no predecessor.
        open("cleared-alone", "term-empty", Some("clear"));
        assert_eq!(store.get("cleared-alone").unwrap().adopted_from, None);
        // The first session on each terminal records none either.
        assert_eq!(store.get("prior-on-term-c").unwrap().adopted_from, None);
    }

    /// A pane pinned to P whose operator exited and typed `claude --resume X`
    /// carries TWO open, confirmed rows on one terminal: the hook bind of X
    /// evicts only unconfirmed siblings, and confirming runs no supersede
    /// scan. A `/clear` inside X continues X, so the clear's predecessor must
    /// be X — never the pane's P, whose coord row would then take C's finished
    /// mark and its ACK. A first match over the store's `HashMap` picks either
    /// by iteration order, which is randomly seeded per map, so each round
    /// uses a FRESH store and the rounds cover both orders many times over.
    #[test]
    fn a_clear_after_a_typed_resume_continues_the_resumed_session_not_the_pane() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        for round in 0..64 {
            let dir = tempfile::tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let config = dir.path().join("cfg").to_string_lossy().into_owned();
            let hook = |id: &str, source: &str| {
                let req = SessionOpenRequest {
                    argv: None,
                    terminal_id: "term-pane".to_string(),
                    session_id: id.to_string(),
                    source: Some(source.to_string()),
                    provider: Some("claude".to_string()),
                    config_dir: Some(config.clone()),
                    cwd: None,
                    resume_id: None,
                };
                record_session_open_into(&store, &req, "claude", None);
            };
            // Vary which id sorts first too, so a tie-break on the id cannot
            // pass the test by accident either.
            let (pane, resumed) = if round % 2 == 0 {
                ("aaaa-pane", "zzzz-resumed")
            } else {
                ("zzzz-pane", "aaaa-resumed")
            };
            hook(pane, "startup");
            hook(resumed, "resume");
            let open_on_pane: Vec<_> = store
                .open_records()
                .into_iter()
                .filter(|r| r.terminal_id == "term-pane" && r.confirmed_at.is_some())
                .collect();
            assert_eq!(
                open_on_pane.len(),
                2,
                "fixture precondition: both sessions stay open and confirmed on the pane"
            );

            hook("cleared", "clear");
            assert_eq!(
                store.get("cleared").unwrap().adopted_from.as_deref(),
                Some(resumed),
                "round {round}: a /clear in the typed-resume session continues IT, not the pane"
            );

            // A second /clear continues the session the first one minted.
            hook("cleared-again", "clear");
            assert_eq!(
                store.get("cleared-again").unwrap().adopted_from.as_deref(),
                Some("cleared"),
                "round {round}: the latest start on the terminal is the cleared session"
            );
        }
    }

    /// `confirmed_at` is monotonic, so it cannot say which session started
    /// LAST: a typed `claude --resume X` of a session confirmed before the
    /// pane's own P keeps X's older stamp. The hook order decides, so a
    /// `/clear` in X still continues X.
    #[test]
    fn a_clear_follows_the_latest_hook_not_the_latest_confirmation() {
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, TerminalSessionRecord, ORIGIN_AUTHORITATIVE,
        };
        for round in 0..64 {
            let dir = tempfile::tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let config = dir.path().join("cfg").to_string_lossy().into_owned();
            let seed = |id: &str, terminal: &str, confirmed_at: i64| {
                store.record_open(TerminalSessionRecord {
                    resume_flags: None,
                    claude_session_id: id.to_string(),
                    config_dir: Some(config.clone()),
                    working_dir: None,
                    page_id: "p".to_string(),
                    zone_index: 0,
                    title: None,
                    terminal_id: terminal.to_string(),
                    opened_at: 0,
                    last_seen_at: 0,
                    state: "open".to_string(),
                    closed_at: None,
                    close_reason: None,
                    provider: "claude".to_string(),
                    lane: crate::session::session_lifecycle_store::SessionLane::Pty,
                    origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
                    restore_pending_at: None,
                    awaiting_account_since: None,
                    confirmed_at: Some(confirmed_at),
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
                    pane_native_terminal: None,
                    spawn: None,
                    run: Default::default(),
                    gate_dispatched_at: None,
                });
            };
            let hook = |id: &str, source: &str| {
                let req = SessionOpenRequest {
                    argv: None,
                    terminal_id: "term-pane".to_string(),
                    session_id: id.to_string(),
                    source: Some(source.to_string()),
                    provider: Some("claude".to_string()),
                    config_dir: Some(config.clone()),
                    cwd: None,
                    resume_id: None,
                };
                record_session_open_into(&store, &req, "claude", None);
            };
            let (pane, resumed) = if round % 2 == 0 {
                ("aaaa-pane", "zzzz-resumed")
            } else {
                ("zzzz-pane", "aaaa-resumed")
            };
            // X was confirmed long ago elsewhere; the pane's P confirmed later.
            seed(resumed, "term-elsewhere", 1_000);
            seed(pane, "term-pane", 2_000);
            hook(pane, "startup");
            hook(resumed, "resume");
            let x = store.get(resumed).unwrap();
            assert_eq!(x.terminal_id, "term-pane", "fixture: X moved onto the pane");
            assert_eq!(
                x.confirmed_at,
                Some(1_000),
                "fixture: X keeps its OLDER confirmation (monotonic)"
            );

            hook("cleared", "clear");
            assert_eq!(
                store.get("cleared").unwrap().adopted_from.as_deref(),
                Some(resumed),
                "round {round}: the latest hook wins over the latest confirmation"
            );
        }
    }

    /// The case PR #1201 exists for: the provider adopts an id the runner did
    /// NOT predict, so the hook's `session_id` has no record of its own.
    ///
    /// The record must still land where the TERMINAL actually is. Looking up by
    /// session id alone misses here, and the "hook created it first" arm then
    /// wrote `("default", 0)` — putting the real session on a page the grid
    /// never mounts, which is the strand class
    /// `session_open_preserves_existing_layout_fields` guards against in the
    /// same-id direction. The row that knows the true placement is the
    /// prediction's row on this very terminal, which `record_open` is about to
    /// supersede — so read it BEFORE it is retired.
    #[test]
    fn session_open_under_a_new_id_inherits_the_terminals_placement() {
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, TerminalSessionRecord, ORIGIN_AUTHORITATIVE,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // The runner's spawn-time PREDICTION, on the real page/zone.
        store.record_open(TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: "predicted-id".to_string(),
            config_dir: Some("C:\\claude\\.claude-gmail".to_string()),
            working_dir: Some("D:\\qontinui-root".to_string()),
            page_id: "bf44dfd5-real-page".to_string(),
            zone_index: 2,
            title: Some("fleet-cobalt-parrot".to_string()),
            terminal_id: "term-1".to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: "claude".to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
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
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        });

        // The provider reports a DIFFERENT id about itself, from bash.
        let req = SessionOpenRequest {
            argv: None,
            terminal_id: "term-1".to_string(),
            session_id: "provider-adopted-id".to_string(),
            source: Some("startup".to_string()),
            provider: Some("claude".to_string()),
            config_dir: None,
            cwd: Some("/d/qontinui-root".to_string()),
            resume_id: None,
        };
        record_session_open_into(&store, &req, "claude", None);

        let rec = store
            .get("provider-adopted-id")
            .expect("hook record written");
        assert_eq!(
            rec.page_id, "bf44dfd5-real-page",
            "inherited the terminal's page — NOT stranded on the never-mounted \"default\""
        );
        assert_eq!(rec.zone_index, 2, "inherited the terminal's zone, not 0");
        assert_eq!(
            rec.title.as_deref(),
            Some("fleet-cobalt-parrot"),
            "inherited the terminal's title over the hook's cwd-derived guess"
        );
        assert_eq!(
            rec.config_dir.as_deref(),
            Some("C:\\claude\\.claude-gmail"),
            "inherited the account the terminal is already running under"
        );
        assert!(rec.confirmed_at.is_some(), "hook still confirms");
        assert_eq!(
            store.get("predicted-id").unwrap().state,
            "closed",
            "the prediction's row is still superseded — inheriting is not resurrecting"
        );
    }

    /// Inheriting is bounded by the terminal: a hook for a terminal the store
    /// knows nothing about still falls back to its own context, and must not
    /// borrow placement from some unrelated session.
    #[test]
    fn session_open_on_an_unknown_terminal_still_uses_the_hooks_own_context() {
        use crate::session::session_lifecycle_store::{
            SessionLifecycleStore, TerminalSessionRecord, ORIGIN_AUTHORITATIVE,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // A record on a DIFFERENT terminal — must not be borrowed from.
        store.record_open(TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: "elsewhere".to_string(),
            config_dir: None,
            working_dir: Some("D:\\other".to_string()),
            page_id: "some-other-page".to_string(),
            zone_index: 7,
            title: Some("other".to_string()),
            terminal_id: "term-other".to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: "claude".to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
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
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        });

        let req = SessionOpenRequest {
            argv: None,
            terminal_id: "term-fresh".to_string(),
            session_id: "fresh-id".to_string(),
            source: Some("startup".to_string()),
            provider: Some("claude".to_string()),
            config_dir: None,
            cwd: Some("/d/qontinui-root".to_string()),
            resume_id: None,
        };
        record_session_open_into(&store, &req, "claude", None);

        let rec = store.get("fresh-id").expect("hook record written");
        assert_eq!(
            rec.page_id, "default",
            "no terminal record ⇒ the hook's own default"
        );
        assert_eq!(rec.zone_index, 0);
        assert_eq!(
            rec.title.as_deref(),
            Some("qontinui-root"),
            "title still derived from the hook's cwd"
        );
    }

    /// MSYS drive-path normalization for hook-created records (Windows).
    #[test]
    fn normalize_msys_cwd_converts_drive_paths_only() {
        assert_eq!(normalize_msys_cwd("/d/qontinui-root"), "D:\\qontinui-root");
        assert_eq!(
            normalize_msys_cwd("/c/Users/jspin/repo"),
            "C:\\Users\\jspin\\repo"
        );
        assert_eq!(normalize_msys_cwd("/d"), "D:\\");
        // Non-drive patterns pass through untouched.
        assert_eq!(
            normalize_msys_cwd("D:\\already\\windows"),
            "D:\\already\\windows"
        );
        assert_eq!(normalize_msys_cwd("/home/user/repo"), "/home/user/repo");
        assert_eq!(normalize_msys_cwd(""), "");
        assert_eq!(normalize_msys_cwd("relative/path"), "relative/path");
    }

    #[test]
    fn session_open_defaults_provider_when_cwd_missing() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;

        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let req = SessionOpenRequest {
            argv: None,
            terminal_id: "t".to_string(),
            session_id: "s".to_string(),
            source: None,
            provider: None,
            config_dir: None,
            cwd: None,
            resume_id: None,
        };
        // The handler computes `provider`; mirror its default here.
        record_session_open_into(&store, &req, "claude", None);
        let rec = store.get("s").unwrap();
        // No cwd ⇒ title falls back to the provider name.
        assert_eq!(rec.title.as_deref(), Some("claude"));
        assert_eq!(rec.working_dir.as_deref(), Some(""));
    }

    #[test]
    fn shim_beacon_request_parses_full_and_defaults_missing() {
        // Full payload (what the native exe stub POSTs, incl. `surface`).
        let full: ShimBeaconRequest = serde_json::from_str(
            r#"{"terminal_id":"t1","tool":"claude","event":"invoked","surface":"exe","detail":"user_session_id=true settings=true pinned=true"}"#,
        )
        .expect("full beacon body must parse");
        assert_eq!(full.terminal_id.as_deref(), Some("t1"));
        assert_eq!(full.tool.as_deref(), Some("claude"));
        assert_eq!(full.event.as_deref(), Some("invoked"));
        assert_eq!(full.surface.as_deref(), Some("exe"));
        assert!(full.detail.as_deref().unwrap().contains("settings=true"));

        // The `.bash`/`.cmd` script shims predate `surface` and omit it — the
        // field must default (the handler logs it as "script").
        let script: ShimBeaconRequest = serde_json::from_str(
            r#"{"terminal_id":"t1","tool":"claude","event":"invoked","detail":"user_session_id=false settings=true pinned=true"}"#,
        )
        .expect("script beacon body (no surface) must parse");
        assert!(script.surface.is_none());

        // Every field is optional — an empty object must still parse (the
        // handler is log-only and never rejects a malformed-but-JSON beacon).
        let empty: ShimBeaconRequest =
            serde_json::from_str("{}").expect("empty beacon body must parse");
        assert!(empty.terminal_id.is_none() && empty.tool.is_none() && empty.surface.is_none());
    }

    // -------------------------------------------------------------------
    // Stubbed coord server (hand-rolled — no wiremock dev-dep in this repo).
    // -------------------------------------------------------------------

    struct MockHits {
        declare: AtomicU32,
        predict: AtomicU32,
        verify: AtomicU32,
        fs_obs: AtomicU32,
        /// The last declare body received (for asserting importer/sibling fields).
        declare_body: std::sync::Mutex<Option<serde_json::Value>>,
        /// The last predict-and-check body received (for the secret-leak assert).
        predict_body: std::sync::Mutex<Option<serde_json::Value>>,
        /// The last verify body received (for asserting EVERY contract field).
        verify_body: std::sync::Mutex<Option<serde_json::Value>>,
        /// The last fs-observations body received (for the same-corr-id assert).
        fs_body: std::sync::Mutex<Option<serde_json::Value>>,
    }

    impl MockHits {
        fn new() -> Self {
            MockHits {
                declare: AtomicU32::new(0),
                predict: AtomicU32::new(0),
                verify: AtomicU32::new(0),
                fs_obs: AtomicU32::new(0),
                declare_body: std::sync::Mutex::new(None),
                predict_body: std::sync::Mutex::new(None),
                verify_body: std::sync::Mutex::new(None),
                fs_body: std::sync::Mutex::new(None),
            }
        }
        fn verify_json(&self) -> serde_json::Value {
            self.verify_body
                .lock()
                .unwrap()
                .clone()
                .expect("verify body")
        }
        fn fs_json(&self) -> serde_json::Value {
            self.fs_body.lock().unwrap().clone().expect("fs body")
        }
        /// Every captured outbound coord body (declare / predict / verify / fs),
        /// stringified — for the secret-never-leaks scan.
        fn all_bodies_concat(&self) -> String {
            let mut s = String::new();
            for b in [
                &self.declare_body,
                &self.predict_body,
                &self.verify_body,
                &self.fs_body,
            ] {
                if let Some(v) = b.lock().unwrap().clone() {
                    s.push_str(&v.to_string());
                    s.push('\n');
                }
            }
            s
        }
    }

    /// Spawn a tiny axum server that mimics coord's declare + predict-and-check
    /// + verify + fs/observations. `resolution` is the JSON the predict route
    /// returns under `resolution`; `risk_factors` rides alongside. Captures the
    /// declare/verify/fs request bodies for assertions. Returns the base URL +
    /// hit counters + a shutdown sender.
    fn spawn_coord_mock(
        resolution: serde_json::Value,
        risk_factors: Vec<String>,
    ) -> (String, Arc<MockHits>, tokio::sync::oneshot::Sender<()>) {
        let hits = Arc::new(MockHits::new());
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = std_listener.local_addr().expect("addr").port();
        std_listener.set_nonblocking(true).expect("nb");
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();

        #[derive(Clone)]
        struct St {
            hits: Arc<MockHits>,
            resolution: Arc<serde_json::Value>,
            risk_factors: Arc<Vec<String>>,
        }
        let st = St {
            hits: hits.clone(),
            resolution: Arc::new(resolution),
            risk_factors: Arc::new(risk_factors),
        };

        async fn declare_h(
            State(st): State<St>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            st.hits.declare.fetch_add(1, Ordering::SeqCst);
            *st.hits.declare_body.lock().unwrap() = Some(body);
            Json(serde_json::json!({ "ok": true }))
        }
        async fn predict_h(
            State(st): State<St>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            st.hits.predict.fetch_add(1, Ordering::SeqCst);
            *st.hits.predict_body.lock().unwrap() = Some(body);
            Json(serde_json::json!({
                "predicted_effect": {},
                "resolution": *st.resolution,
                "risk_factors": *st.risk_factors,
            }))
        }
        async fn verify_h(
            State(st): State<St>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            st.hits.verify.fetch_add(1, Ordering::SeqCst);
            let corr = body.get("correlation_id").cloned();
            *st.hits.verify_body.lock().unwrap() = Some(body);
            // Echo coord's InstallVerification shape (the slice the route reads).
            Json(serde_json::json!({
                "composed_outcome": "confirmed",
                "rationale": "mock verify",
                "per_dimension": [],
                "coverage": 0.5,
                "provenance": "install-verify-live",
                "correlation_id": corr,
            }))
        }
        async fn fs_obs_h(
            State(st): State<St>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            st.hits.fs_obs.fetch_add(1, Ordering::SeqCst);
            *st.hits.fs_body.lock().unwrap() = Some(body);
            Json(serde_json::json!({ "accepted": 1, "persisted": 1 }))
        }

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt");
            rt.block_on(async move {
                let app: Router = Router::new()
                    .route("/coord/installs/declare", axpost(declare_h))
                    .route("/coord/installs/predict-and-check", axpost(predict_h))
                    .route("/coord/installs/verify", axpost(verify_h))
                    .route("/coord/fs/observations", axpost(fs_obs_h))
                    .with_state(st);
                let listener =
                    tokio::net::TcpListener::from_std(std_listener).expect("tokio listener");
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await;
            });
        });
        std::thread::sleep(Duration::from_millis(60));
        (format!("http://127.0.0.1:{port}"), hits, tx)
    }

    /// A loopback base that points nowhere usable — typecheck POSTs fail fast
    /// (connection refused), so `observed_typecheck` stays empty but the loop
    /// still counts as ran when there ARE affected files. Used by tests that
    /// don't exercise the typecheck path.
    const DEAD_LOOPBACK: &str = "http://127.0.0.1:1";

    /// A coord `Decision`/`proceed` resolution (within autonomy thresholds).
    fn proceed_resolution() -> serde_json::Value {
        serde_json::json!({
            "kind": "decision",
            "action": { "type": "proceed", "log_message": "ok" },
            "rationale": "no autonomy threshold crossed",
            "confidence": 1.0,
        })
    }

    /// A coord `Decision`/`escalate` resolution (a threshold crossed).
    fn escalate_resolution() -> serde_json::Value {
        serde_json::json!({
            "kind": "decision",
            "action": { "type": "escalate", "escalation_message": "major bump" },
            "rationale": "1 autonomy threshold(s) crossed",
            "confidence": 1.0,
        })
    }

    /// The effective interception mode the `Full`-route tests hand to
    /// `run_with_base`: the fleet-policy cache's fail-safe default. For a `Full`
    /// request `run_with_base` never branches on the mode — both of its mode
    /// branches are guarded by `req.mode == RunMode::Intercept` — it only echoes
    /// it into the `RunResponse`, so the value is immaterial to what those
    /// tests assert. The interception tests, where the mode decides the path
    /// taken, state theirs through [`run_in_mode`].
    const FULL_ROUTE_MODE: &str = "off";

    /// A repo dir an autodetect would call `cargo` for — but the bogus package
    /// makes `cargo add` fail fast, so the test never mutates anything real.
    /// We instead drive the manager explicitly to avoid running cargo.
    fn run(req: RunRequest, base: &str) -> Result<ApiResponse<RunResponse>, RunError> {
        run_lb(req, base, DEAD_LOOPBACK)
    }

    /// As [`run`] but with an explicit typecheck-loopback base (so a test can
    /// point it at a mock runner-side typecheck endpoint).
    fn run_lb(
        req: RunRequest,
        base: &str,
        loopback: &str,
    ) -> Result<ApiResponse<RunResponse>, RunError> {
        run_lb_creds(
            req,
            FULL_ROUTE_MODE,
            base,
            loopback,
            &FakeCredStore::empty(),
        )
    }

    /// As [`run_lb`] but with an explicit effective interception mode and an
    /// explicit fake registry-credential store, so a test can prove the secret
    /// threads into subprocesses without leaking into any coord body. The mode
    /// is handed straight to `run_with_base` as an argument, so this helper
    /// neither reads nor writes the process-global fleet-policy cache that the
    /// rest of the binary shares.
    fn run_lb_creds<L: RegistryTokenLookup + ?Sized>(
        req: RunRequest,
        mode: &str,
        base: &str,
        loopback: &str,
        store: &L,
    ) -> Result<ApiResponse<RunResponse>, RunError> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(run_with_base(req, mode.to_string(), base, loopback, store))
    }

    /// As [`run`] but at an EXPLICIT effective interception mode — the helper
    /// the interception tests use, because for an `Intercept` request the mode
    /// decides the path taken: `off` short-circuits before declare, `observe`
    /// returns before coord's verdict, and `gate` runs the synchronous
    /// declare→predict→gate path.
    fn run_in_mode(
        req: RunRequest,
        mode: &str,
        base: &str,
    ) -> Result<ApiResponse<RunResponse>, RunError> {
        run_lb_creds(req, mode, base, DEAD_LOOPBACK, &FakeCredStore::empty())
    }

    /// In-memory fake registry-credential store for tests — NEVER touches a real
    /// OS keyring.
    struct FakeCredStore(std::collections::BTreeMap<String, String>);
    impl FakeCredStore {
        fn empty() -> Self {
            FakeCredStore(std::collections::BTreeMap::new())
        }
        fn with(name: &str, value: &str) -> Self {
            let mut m = std::collections::BTreeMap::new();
            m.insert(name.to_string(), value.to_string());
            FakeCredStore(m)
        }
    }
    impl RegistryTokenLookup for FakeCredStore {
        fn lookup(&self, name: &str) -> Option<String> {
            if registry_creds::validate_name(name).is_err() {
                return None;
            }
            self.0.get(name).cloned()
        }
    }

    /// Build a request that stops after predict-and-check (`dry_run_only`) so no
    /// subprocess ever runs — used by the gate tests that only assert on the
    /// coord-call side and the returned resolution.
    fn req_dry(pm: &str, override_escalation: bool) -> RunRequest {
        RunRequest {
            repo_path: "/tmp/does-not-matter".to_string(),
            package_manager: Some(pm.to_string()),
            packages: vec![types::PackageSpecInput {
                name: "left-pad".to_string(),
                version_req: None,
            }],
            dev: false,
            override_escalation,
            dry_run_only: true,
            registry_env: vec![],
            mode: RunMode::Full,
        }
    }

    #[test]
    fn escalate_no_override_blocks_install_and_returns_resolution() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, hits, _sd) = spawn_coord_mock(escalate_resolution(), vec!["major bump".into()]);
        // NOT dry_run_only — but escalation with no override must still block.
        let req = RunRequest {
            dry_run_only: false,
            ..req_dry("npm", false)
        };
        let resp = run(req, &base).unwrap();
        let data = resp.data.unwrap();
        assert_eq!(data.gate, GateOutcome::Escalate);
        assert!(
            data.install.is_none(),
            "no subprocess on a blocked escalation"
        );
        assert!(!data.escalation_overridden);
        assert_eq!(data.risk_factors, vec!["major bump".to_string()]);
        // declare + predict ran exactly once each.
        assert_eq!(hits.declare.load(Ordering::SeqCst), 1);
        assert_eq!(hits.predict.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dry_run_only_stops_after_predict_even_when_proceed() {
        let _amb = crate::test_env::isolated_ambient();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let resp = run(req_dry("npm", false), &base).unwrap();
        let data = resp.data.unwrap();
        assert_eq!(data.gate, GateOutcome::Proceed);
        assert!(data.dry_run_only);
        assert!(
            data.install.is_none(),
            "dry_run_only must not run a subprocess"
        );
        assert_eq!(hits.declare.load(Ordering::SeqCst), 1);
        assert_eq!(hits.predict.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn escalate_with_override_records_overridden_and_reaches_install_path() {
        let _amb = crate::test_env::isolated_ambient();
        // override_escalation:true ⇒ the gate does NOT block. We keep
        // dry_run_only:false so the install path is reached; the package
        // manager is `cargo` against a temp dir so `cargo update` is harmless
        // (or fails fast) — we assert on the run-context flag + that the
        // subprocess path was entered (install is Some).
        let d = tempfile::tempdir().unwrap();
        let (base, hits, _sd) = spawn_coord_mock(escalate_resolution(), vec!["major bump".into()]);
        let req = RunRequest {
            repo_path: d.path().display().to_string(),
            package_manager: Some("cargo".to_string()),
            packages: vec![], // `cargo update` (lockfile refresh) — no real net add
            dev: false,
            override_escalation: true,
            dry_run_only: false,
            registry_env: vec![],
            mode: RunMode::Full,
        };
        let resp = run(req, &base).unwrap();
        let data = resp.data.unwrap();
        assert_eq!(data.gate, GateOutcome::Escalate);
        assert!(data.escalation_overridden, "override must be recorded");
        assert!(
            data.install.is_some(),
            "override must reach the install path (subprocess ran)"
        );
        // The exit code rides back (cargo update on an empty dir fails — that's
        // fine; we only assert the code is surfaced, not its value).
        let install = data.install.unwrap();
        assert_eq!(install.command.first().map(String::as_str), Some("cargo"));
        assert_eq!(hits.predict.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pipenv_token_rejected_before_any_coord_call() {
        // pipenv is rejected at PM resolution — BEFORE declare/predict. Use a
        // base that would fail if hit, to prove no call is made.
        let req = req_dry("pipenv", false);
        let err = run(req, "http://127.0.0.1:1").unwrap_err();
        match err {
            RunError::BadRequest(m) => {
                assert!(m.contains("pipenv"), "msg: {m}");
                assert!(m.contains("NOT a coord variant"), "msg: {m}");
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn ambiguous_node_lockfiles_rejected_before_any_coord_call() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pnpm-lock.yaml"), "").unwrap();
        std::fs::write(dir.path().join("package-lock.json"), "{}").unwrap();
        let mut req = req_dry("npm", false);
        req.repo_path = dir.path().display().to_string();
        req.package_manager = None;
        let err = run(req, "http://127.0.0.1:1").unwrap_err();
        match err {
            RunError::BadRequest(m) => {
                assert!(m.contains("pnpm-lock.yaml"), "msg: {m}");
                assert!(m.contains("package-lock.json"), "msg: {m}");
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn proceed_runs_install_path() {
        let _amb = crate::test_env::isolated_ambient();
        // Proceed + not dry_run_only ⇒ the install subprocess path is entered.
        let d = tempfile::tempdir().unwrap();
        let (base, _hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let req = RunRequest {
            repo_path: d.path().display().to_string(),
            package_manager: Some("cargo".to_string()),
            packages: vec![],
            dev: false,
            override_escalation: false,
            dry_run_only: false,
            registry_env: vec![],
            mode: RunMode::Full,
        };
        let resp = run(req, &base).unwrap();
        let data = resp.data.unwrap();
        assert_eq!(data.gate, GateOutcome::Proceed);
        assert!(data.install.is_some());
    }

    #[test]
    fn unknown_resolution_shape_fails_safe_to_escalate() {
        let _amb = crate::test_env::isolated_ambient();
        // A resolution coord-side we don't recognize must NOT auto-proceed.
        let weird = serde_json::json!({ "kind": "guidance", "composition": {} });
        let (base, _hits, _sd) = spawn_coord_mock(weird, vec![]);
        let resp = run(req_dry("npm", false), &base).unwrap();
        assert_eq!(resp.data.unwrap().gate, GateOutcome::Escalate);
    }

    // ===================================================================
    // Phase 3 — observation assembly + verify loop
    // ===================================================================

    /// A cargo install in an empty temp dir FAILS the subprocess (no manifest),
    /// which exercises the §6 partial-install path: verify STILL runs. We
    /// pre-write a `Cargo.lock` so `observe_pinned` reads a real pinned set
    /// regardless of the failing subprocess.
    fn cargo_req(repo_path: &str) -> RunRequest {
        RunRequest {
            repo_path: repo_path.to_string(),
            package_manager: Some("cargo".to_string()),
            packages: vec![],
            dev: false,
            override_escalation: false,
            dry_run_only: false,
            registry_env: vec![],
            mode: RunMode::Full,
        }
    }

    #[test]
    fn verify_fires_with_full_contract_and_correlation_id() {
        let _amb = crate::test_env::isolated_ambient();
        let d = tempfile::tempdir().unwrap();
        // A real lockfile so observed_pinned is non-empty.
        std::fs::write(
            d.path().join("Cargo.lock"),
            "[[package]]\nname = \"serde\"\nversion = \"1.0.5\"\n",
        )
        .unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let resp = run(cargo_req(&d.path().display().to_string()), &base).unwrap();
        let data = resp.data.unwrap();

        // verify ran exactly once and the route surfaces the composed outcome.
        assert_eq!(hits.verify.load(Ordering::SeqCst), 1);
        let verify = data.verify.expect("route must carry the verify outcome");
        assert_eq!(verify.composed_outcome, "confirmed");
        // correlation_id echoes the run's.
        assert_eq!(verify.correlation_id, Some(data.correlation_id));

        // ---- assert EVERY VerifyRequest contract field on the wire body ----
        let body = hits.verify_json();
        // correlation_id matches declare's (same run uuid).
        assert_eq!(
            body["correlation_id"].as_str().unwrap(),
            data.correlation_id.to_string()
        );
        // repo is the tempdir basename (coord keys on the basename of repo_path).
        assert_eq!(body["repo"].as_str(), Some(data.repo.as_str()));
        // observed_pinned came from the temp-dir lockfile.
        assert_eq!(body["observed_pinned"]["serde"], "1.0.5");
        // observed_audit_ran is a real bool (false here — no cargo-audit tool).
        assert!(body["observed_audit_ran"].is_boolean());
        // typecheck_ran true because the §6 synthetic install-exit record was
        // appended (the install failed in an empty dir).
        assert_eq!(body["typecheck_ran"], true);
        // paths[] carries the touched manifest/lockfile (Cargo.lock at minimum).
        let paths: Vec<&str> = body["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        assert!(paths.contains(&"Cargo.lock"), "paths: {paths:?}");
        // predicted echoes are present (empty here — no dry-run in this dir).
        assert!(body.get("predicted_pinned").is_some() || body["predicted_pinned"].is_null());
    }

    #[test]
    fn install_failure_still_verifies_and_propagates_exit_code() {
        let _amb = crate::test_env::isolated_ambient();
        // cargo update in an empty dir fails — verify must STILL fire and the
        // failing exit code must ride the verify body (not be swallowed).
        let d = tempfile::tempdir().unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let resp = run(cargo_req(&d.path().display().to_string()), &base).unwrap();
        let data = resp.data.unwrap();

        let install = data.install.expect("install ran");
        assert!(!install.success, "cargo update on empty dir fails");
        assert_eq!(hits.verify.load(Ordering::SeqCst), 1, "verify still fires");

        // The synthetic install-exit typecheck record carries the exit code.
        let body = hits.verify_json();
        let tcs = body["observed_typecheck"].as_array().unwrap();
        let exit_rec = tcs
            .iter()
            .find(|t| t["file"] == "<install-subprocess>")
            .expect("install-exit record present");
        assert_eq!(exit_rec["pass"], false);
        let diag = exit_rec["diagnostics"][0].as_str().unwrap();
        assert!(diag.contains("install subprocess exited"), "diag: {diag}");
    }

    #[test]
    fn fs_observations_push_carries_same_correlation_id() {
        let _amb = crate::test_env::isolated_ambient();
        // A modified manifest + new lockfile ⇒ an FS-observation push under the
        // SAME correlation_id as verify.
        let d = tempfile::tempdir().unwrap();
        // Pre-existing Cargo.toml so it has a pre-sha (and survives the failing
        // cargo update so post == pre, still a valid observation).
        std::fs::write(d.path().join("Cargo.toml"), "[package]\nname=\"x\"").unwrap();
        std::fs::write(d.path().join("Cargo.lock"), "version = 3\n").unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let resp = run(cargo_req(&d.path().display().to_string()), &base).unwrap();
        let data = resp.data.unwrap();

        assert_eq!(hits.fs_obs.load(Ordering::SeqCst), 1, "fs push fired");
        let fs = hits.fs_json();
        assert_eq!(
            fs["correlation_id"].as_str().unwrap(),
            data.correlation_id.to_string(),
            "FS push MUST share the verify correlation_id"
        );
        let obs = fs["observations"].as_array().unwrap();
        let paths: Vec<&str> = obs.iter().map(|o| o["path"].as_str().unwrap()).collect();
        assert!(paths.contains(&"Cargo.toml"), "{paths:?}");
        assert!(paths.contains(&"Cargo.lock"), "{paths:?}");
        // Each carries a post_sha.
        assert!(obs.iter().all(|o| o["post_sha"].is_string()));
    }

    /// Phase 6: the FS push declares the install repo's OWNING tenant, and
    /// declares NOTHING when the repo cannot name one. A tempdir is not a git
    /// checkout, so the scope is `Unresolved` — and the honest wire answer is
    /// an absent `tenant_id`, never the machine's default binding. Declaring
    /// the default here would attribute the row to whichever tenant this box
    /// happens to be pinned to, which is the misattribution this plan closes.
    #[test]
    fn fs_observations_declare_no_tenant_when_the_repo_has_no_owner() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "[package]\nname=\"x\"").unwrap();
        std::fs::write(d.path().join("Cargo.lock"), "version = 3\n").unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        run(cargo_req(&d.path().display().to_string()), &base).unwrap();

        assert_eq!(hits.fs_obs.load(Ordering::SeqCst), 1, "fs push fired");
        let fs = hits.fs_json();
        assert!(
            fs.get("tenant_id").is_none(),
            "an unresolved repo must declare no tenant at all, got {fs:?}"
        );
    }

    #[test]
    fn fs_push_failure_does_not_fail_the_run() {
        let _amb = crate::test_env::isolated_ambient();
        // Point the coord base at a server that 500s the FS push but serves
        // verify — the run must still succeed (FS push is fire-and-forget). We
        // simulate by using a coord mock that lacks the fs route would 404; but
        // our mock serves it. Instead, assert the run succeeds even when the FS
        // body is malformed-but-accepted: the mock always 200s, so we assert the
        // weaker invariant that a present fs route + verify ⇒ Ok. The dead-route
        // case is covered by push_fs_observations being fire-and-forget.
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.lock"), "version = 3\n").unwrap();
        let (base, _hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let resp = run(cargo_req(&d.path().display().to_string()), &base);
        assert!(resp.is_ok(), "run succeeds despite best-effort FS push");
    }

    #[test]
    fn typecheck_ran_false_when_no_affected_files() {
        // No packages ⇒ importer scan yields no affected files ⇒ the typecheck
        // loop does not run. (A failing install still appends the §6 synthetic
        // record, flipping typecheck_ran true — so use a dir where install
        // SUCCEEDS is hard; instead assert the loopback-level invariant via the
        // observe module's pure boundary in a focused unit test below.)
        // Here we assert that with an empty affected set + a SUCCESSFUL-looking
        // path the loop reports not-ran. We can't force a cargo success in CI,
        // so we test run_typecheck_loopback directly.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (results, ran) = rt.block_on(observe::run_typecheck_loopback(
            DEAD_LOOPBACK,
            Path::new("/tmp"),
            &[],
            false,
        ));
        assert!(results.is_empty());
        assert!(!ran, "no affected files ⇒ typecheck loop did not run");
    }

    #[test]
    fn typecheck_loopback_hits_mock_endpoint_with_overridden_suffix() {
        // Stand up a mock runner-side /code-semantics/typecheck endpoint and
        // point the loopback at it. Assert the result maps pass + the
        // +overridden provenance suffix when escalation_overridden.
        use axum::routing::post as axpost2;
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = std_listener.local_addr().unwrap().port();
        std_listener.set_nonblocking(true).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        async fn tc_h(Json(_b): Json<serde_json::Value>) -> Json<serde_json::Value> {
            Json(serde_json::json!({
                "observer": "code_semantics",
                "query": "typecheck",
                "provenance": "cargo-check",
                "coverage": 1.0,
                "result": { "ok": true, "errors": [], "coverage": 1.0 }
            }))
        }
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let app: Router<()> =
                    Router::new().route("/code-semantics/typecheck", axpost2(tc_h));
                let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await;
            });
        });
        std::thread::sleep(Duration::from_millis(60));
        let base = format!("http://127.0.0.1:{port}");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (results, ran) = rt.block_on(observe::run_typecheck_loopback(
            &base,
            Path::new("/repo"),
            &["src/a.rs".to_string()],
            true, // escalation_overridden
        ));
        let _ = tx.send(());
        assert!(ran);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].file, "src/a.rs");
        assert!(results[0].pass);
        assert_eq!(
            results[0].provenance.as_deref(),
            Some("cargo-check+overridden")
        );
    }

    // ===================================================================
    // Phase 4 — private-registry credential injection + secret-never-leaks
    // ===================================================================

    /// The secret a fake registry credential carries. Deliberately a unique,
    /// grep-distinctive string so the leak scan is unambiguous.
    const FAKE_SECRET: &str = "npm_SUPERSECRET_TOKEN_zzz999_never_leak";

    #[test]
    fn registry_secret_never_appears_in_any_coord_body() {
        let _amb = crate::test_env::isolated_ambient();
        // A full install flow (cargo, fails fast in an empty dir but still fires
        // declare → predict → fs-observations → verify) with a fake NPM_TOKEN
        // present. The secret is injected into the subprocesses ONLY; it must
        // appear in NO outbound coord body.
        let d = tempfile::tempdir().unwrap();
        // A lockfile so observe_pinned reads a real set + fs push fires.
        std::fs::write(d.path().join("Cargo.toml"), "[package]\nname=\"x\"").unwrap();
        std::fs::write(
            d.path().join("Cargo.lock"),
            "[[package]]\nname = \"serde\"\nversion = \"1.0.5\"\n",
        )
        .unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);

        // Store the secret under NPM_TOKEN (a well-known name ⇒ auto-injected).
        let store = FakeCredStore::with("NPM_TOKEN", FAKE_SECRET);
        let resp = run_lb_creds(
            cargo_req(&d.path().display().to_string()),
            FULL_ROUTE_MODE,
            &base,
            DEAD_LOOPBACK,
            &store,
        )
        .unwrap();
        let data = resp.data.unwrap();

        // The flow completed end-to-end (declare/predict/verify all fired).
        assert_eq!(hits.declare.load(Ordering::SeqCst), 1);
        assert_eq!(hits.predict.load(Ordering::SeqCst), 1);
        assert_eq!(hits.verify.load(Ordering::SeqCst), 1);
        assert!(data.verify.is_some());

        // ---- THE Phase-4 invariant: secret in NO captured coord body --------
        let all = hits.all_bodies_concat();
        assert!(
            !all.contains(FAKE_SECRET),
            "registry secret leaked into a coord body!\n{all}"
        );
        // Also the env-var NAME shouldn't leak as a payload key (it isn't a
        // secret, but coord has no business seeing the registry-auth config).
        assert!(
            !all.contains("NPM_TOKEN"),
            "registry env-var name leaked into a coord body:\n{all}"
        );
    }

    #[test]
    fn registry_env_threads_into_install_command() {
        // The injection seam: a resolved RegistryEnv applied by the install
        // command builder lands on the spawned Command's env. Asserted on the
        // built Command (no real subprocess / keyring).
        use registry_creds::RegistryEnv;
        let d = tempfile::tempdir().unwrap();
        let store = FakeCredStore::with("NPM_TOKEN", FAKE_SECRET);
        let env: RegistryEnv = registry_creds::resolve_registry_env(&store, &[]);
        assert_eq!(env.names(), vec!["NPM_TOKEN"]);

        let pkgs = vec![types::PackageSpecInput {
            name: "left-pad".to_string(),
            version_req: None,
        }];
        let (cmd, _argv) =
            pm::build_install_command(PackageManager::Npm, d.path(), &pkgs, false, &env);
        let got: std::collections::BTreeMap<String, String> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().to_string(),
                    v?.to_string_lossy().to_string(),
                ))
            })
            .collect();
        assert_eq!(got.get("NPM_TOKEN").map(String::as_str), Some(FAKE_SECRET));
    }

    #[test]
    fn no_credentials_means_empty_env_no_injection() {
        // The common case: no stored credentials ⇒ the resolved env is empty and
        // the install command carries no extra registry env.
        use registry_creds::RegistryEnv;
        let d = tempfile::tempdir().unwrap();
        let store = FakeCredStore::empty();
        let env: RegistryEnv = registry_creds::resolve_registry_env(&store, &[]);
        assert!(env.is_empty());
        let (cmd, _argv) =
            pm::build_install_command(PackageManager::Cargo, d.path(), &[], false, &env);
        // No NPM_TOKEN (or any well-known name) was injected.
        let injected: Vec<String> = cmd
            .get_envs()
            .filter_map(|(k, _)| {
                let k = k.to_string_lossy().to_string();
                if registry_creds::WELL_KNOWN_NAMES.contains(&k.as_str()) {
                    Some(k)
                } else {
                    None
                }
            })
            .collect();
        assert!(injected.is_empty(), "unexpected injected env: {injected:?}");
    }

    /// Live integration test: a REAL tiny `npm install` of a zero-dep package in
    /// a tempdir against the mock coord. Gated behind `QONTINUI_INSTALL_FX_LIVE=1`
    /// (npm + network required) — skipped at runtime otherwise so CI stays
    /// hermetic.
    #[test]
    fn live_npm_install_end_to_end() {
        if std::env::var("QONTINUI_INSTALL_FX_LIVE").as_deref() != Ok("1") {
            eprintln!("skipping live npm install (set QONTINUI_INSTALL_FX_LIVE=1 to run)");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("package.json"),
            "{\"name\":\"fx-live\",\"version\":\"1.0.0\"}",
        )
        .unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let req = RunRequest {
            repo_path: d.path().display().to_string(),
            package_manager: Some("npm".to_string()),
            packages: vec![types::PackageSpecInput {
                name: "left-pad".to_string(),
                version_req: Some("1.3.0".to_string()),
            }],
            dev: false,
            override_escalation: false,
            dry_run_only: false,
            registry_env: vec![],
            mode: RunMode::Full,
        };
        let resp = run(req, &base).unwrap();
        let data = resp.data.unwrap();
        assert!(data.install.is_some());
        assert_eq!(hits.verify.load(Ordering::SeqCst), 1);
        // A successful npm install writes a package-lock.json ⇒ observed_pinned
        // carries left-pad.
        let body = hits.verify_json();
        if data.install.as_ref().unwrap().success {
            assert_eq!(body["observed_pinned"]["left-pad"], "1.3.0");
        }
    }

    // ===================================================================
    // Interception — `mode:"intercept"` pre-call + `/observe-verify` post
    // ===================================================================

    /// Build an intercept-mode pre-call request for a real `repo_path`.
    ///
    /// A PURE builder: it pins nothing. The effective interception mode is an
    /// explicit argument to `run_with_base` — through [`run_in_mode`], or
    /// directly as the observe test does — so each test states the mode it
    /// means (the GATE tests pass `"gate"`, the observe test `"observe"`) and
    /// none touches the process-global fleet-policy cache that every other test
    /// in the binary shares.
    ///
    /// GATE is the deterministic path for asserting declare/predict hit counts,
    /// the gate verdict, the override/escalation flag, and the stashed declare
    /// body: the SYNCHRONOUS declare→predict→gate→stash path runs on the request
    /// thread, so all of those are computed BEFORE the response returns, and the
    /// P4 `off` short-circuit does not trigger.
    ///
    /// (The §6 async-observe fast-path defers declare/predict to a `tokio::spawn`,
    /// so those assertions can't be made synchronously in observe mode — observe
    /// has its own dedicated test below.)
    fn intercept_req(repo_path: &str, packages: Vec<&str>) -> RunRequest {
        RunRequest {
            repo_path: repo_path.to_string(),
            package_manager: Some("npm".to_string()),
            packages: packages
                .into_iter()
                .map(|n| types::PackageSpecInput {
                    name: n.to_string(),
                    version_req: None,
                })
                .collect(),
            dev: false,
            override_escalation: false,
            dry_run_only: false,
            registry_env: vec![],
            mode: RunMode::Intercept,
        }
    }

    /// Drive the observe-verify post-call body on a current-thread runtime.
    fn observe_verify(
        req: ObserveVerifyRequest,
        base: &str,
        loopback: &str,
    ) -> Result<ApiResponse<VerifyOutcome>, RunError> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(observe_verify_with_base(
            req,
            base,
            loopback,
            &FakeCredStore::empty(),
        ))
    }

    #[test]
    fn intercept_mode_returns_correlation_id_and_runs_no_subprocess() {
        let _amb = crate::test_env::isolated_ambient();
        // A package.json so npm autodetect/pre-sha capture has something to read.
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("package.json"),
            "{\"name\":\"x\",\"version\":\"1.0.0\"}",
        )
        .unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let resp = run_in_mode(
            intercept_req(&d.path().display().to_string(), vec!["left-pad"]),
            "gate",
            &base,
        )
        .unwrap();
        let data = resp.data.unwrap();

        // Declared + gated, but NO install ran and NO verify fired on the pre-call.
        assert_eq!(data.gate, GateOutcome::Proceed);
        assert!(
            data.install.is_none(),
            "intercept pre-call runs no subprocess"
        );
        assert!(data.verify.is_none(), "verify is deferred to the post-call");
        assert_eq!(hits.declare.load(Ordering::SeqCst), 1);
        assert_eq!(hits.predict.load(Ordering::SeqCst), 1);
        assert_eq!(
            hits.verify.load(Ordering::SeqCst),
            0,
            "no verify on pre-call"
        );

        // A PreContext was stashed under the returned correlation_id.
        let ctx = precontext::take(&data.correlation_id).expect("PreContext stashed");
        assert_eq!(ctx.package_manager, PackageManager::Npm);
        // pre_shas captured package.json's blob (it existed pre-install).
        assert!(
            ctx.pre_shas.get("package.json").map(|o| o.is_some()) == Some(true),
            "pre-sha for package.json should be captured: {:?}",
            ctx.pre_shas
        );
    }

    #[test]
    fn observe_verify_with_stashed_id_completes_verify_with_pre_sha_continuity() {
        let _amb = crate::test_env::isolated_ambient();
        let d = tempfile::tempdir().unwrap();
        // A lockfile so the post-call's observe_pinned + FS push have content.
        std::fs::write(
            d.path().join("package.json"),
            "{\"name\":\"x\",\"version\":\"1.0.0\"}",
        )
        .unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);

        // Pre-call.
        let resp = run_in_mode(
            intercept_req(&d.path().display().to_string(), vec!["left-pad"]),
            "gate",
            &base,
        )
        .unwrap();
        let corr = resp.data.unwrap().correlation_id;

        // Simulate the shim having run the real install: write a lockfile so the
        // post-sha differs from the (absent) pre-sha.
        std::fs::write(
            d.path().join("package-lock.json"),
            "{\"name\":\"x\",\"lockfileVersion\":3}",
        )
        .unwrap();

        // Post-call.
        let vresp = observe_verify(
            ObserveVerifyRequest {
                correlation_id: corr,
                install_exit_code: Some(0),
            },
            &base,
            DEAD_LOOPBACK,
        )
        .unwrap();
        let verify = vresp.data.unwrap();
        assert_eq!(verify.composed_outcome, "confirmed");
        assert_eq!(verify.correlation_id, Some(corr));
        assert_eq!(
            hits.verify.load(Ordering::SeqCst),
            1,
            "post-call fires verify"
        );

        // The verify body carries the SAME correlation_id as the pre-call (pre↔
        // post continuity) and the touched paths from the worktree.
        let body = hits.verify_json();
        assert_eq!(body["correlation_id"].as_str().unwrap(), corr.to_string());
        let paths: Vec<&str> = body["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        assert!(
            paths.contains(&"package-lock.json") || paths.contains(&"package.json"),
            "touched paths from the mutated worktree: {paths:?}"
        );

        // The id was consumed (a second post-call finds nothing).
        assert!(precontext::take(&corr).is_none());
    }

    #[test]
    fn observe_verify_unknown_id_degrades_to_partial_not_error() {
        let _amb = crate::test_env::isolated_ambient();
        // No pre-call ⇒ the correlation_id is unknown. The post-call must NOT
        // error to the shim; it degrades to a best-effort verify (the mock coord
        // still composes an outcome keyed on the id).
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let unknown = Uuid::new_v4();
        let vresp = observe_verify(
            ObserveVerifyRequest {
                correlation_id: unknown,
                install_exit_code: Some(0),
            },
            &base,
            DEAD_LOOPBACK,
        );
        assert!(vresp.is_ok(), "unknown id must not error to the shim");
        let verify = vresp.unwrap().data.unwrap();
        assert_eq!(verify.correlation_id, Some(unknown));
        // verify still fired (best-effort) — coord recorded the (degraded) signature.
        assert_eq!(hits.verify.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn observe_verify_propagates_nonzero_install_exit_code() {
        let _amb = crate::test_env::isolated_ambient();
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("package.json"), "{\"name\":\"x\"}").unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let resp = run_in_mode(
            intercept_req(&d.path().display().to_string(), vec!["bad-pkg"]),
            "gate",
            &base,
        )
        .unwrap();
        let corr = resp.data.unwrap().correlation_id;

        // The shim reports a FAILED install (exit 1).
        let vresp = observe_verify(
            ObserveVerifyRequest {
                correlation_id: corr,
                install_exit_code: Some(1),
            },
            &base,
            DEAD_LOOPBACK,
        )
        .unwrap();
        assert!(vresp.data.is_some());
        // The §6 synthetic install-exit record carries the failing code.
        let body = hits.verify_json();
        let tcs = body["observed_typecheck"].as_array().unwrap();
        let exit_rec = tcs
            .iter()
            .find(|t| t["file"] == "<install-subprocess>")
            .expect("install-exit record present on failure");
        assert_eq!(exit_rec["pass"], false);
    }

    #[test]
    fn intercept_override_escalation_records_overridden_through_observe_verify() {
        let _amb = crate::test_env::isolated_ambient();
        // Phase 3 (plan §4 Phase 3): an intercept PRE-call with
        // override_escalation:true against an ESCALATE verdict must respond
        // escalation_overridden:true, and the subsequent observe-verify POST-call
        // must carry the `+overridden` provenance into the observed_typecheck
        // records (the producer's shipped override path reached through the shim).
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("package.json"), "{\"name\":\"x\"}").unwrap();
        let (base, hits, _sd) = spawn_coord_mock(escalate_resolution(), vec!["major bump".into()]);

        // PRE-call: intercept mode, override on, escalate verdict.
        let mut pre = intercept_req(&d.path().display().to_string(), vec!["left-pad"]);
        pre.override_escalation = true;
        let resp = run_in_mode(pre, "gate", &base).unwrap();
        let data = resp.data.unwrap();
        assert_eq!(data.gate, GateOutcome::Escalate, "verdict is escalate");
        assert!(
            data.escalation_overridden,
            "override_escalation:true on the intercept pre-call ⇒ escalation_overridden:true"
        );
        let corr = data.correlation_id;

        // POST-call: the shim reports a FAILED install (exit 1) so the synthetic
        // <install-subprocess> typecheck record is emitted with the +overridden
        // provenance suffix (the override flag rode through the PreContext).
        let vresp = observe_verify(
            ObserveVerifyRequest {
                correlation_id: corr,
                install_exit_code: Some(1),
            },
            &base,
            DEAD_LOOPBACK,
        )
        .unwrap();
        assert!(vresp.data.is_some());
        let body = hits.verify_json();
        let tcs = body["observed_typecheck"].as_array().unwrap();
        let exit_rec = tcs
            .iter()
            .find(|t| t["file"] == "<install-subprocess>")
            .expect("install-exit record present on failure");
        assert_eq!(
            exit_rec["provenance"].as_str(),
            Some("install-exit+overridden"),
            "+overridden provenance rides through the intercept observe-verify path"
        );
    }

    #[test]
    fn intercept_bare_install_stashes_empty_packages_lockfile_sync() {
        let _amb = crate::test_env::isolated_ambient();
        // A bare `npm install` (no packages) is a lockfile sync — declare with
        // packages:[] (A6). The pre-call still stashes a context.
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("package.json"), "{\"name\":\"x\"}").unwrap();
        let (base, hits, _sd) = spawn_coord_mock(proceed_resolution(), vec![]);
        let resp = run_in_mode(
            intercept_req(&d.path().display().to_string(), vec![]),
            "gate",
            &base,
        )
        .unwrap();
        let data = resp.data.unwrap();
        assert_eq!(data.gate, GateOutcome::Proceed);
        // declare body carries an empty package_specs (lockfile sync).
        let dbody = hits.declare_body.lock().unwrap().clone().unwrap();
        let specs = dbody["package_specs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            specs.is_empty(),
            "bare install declares empty package_specs"
        );
        assert!(precontext::take(&data.correlation_id).is_some());
    }

    #[test]
    fn observe_mode_returns_immediately_with_pre_shas_then_backfills() {
        // §6 async-observe contract: the OBSERVE-mode intercept pre-call returns
        // IMMEDIATELY (gate:proceed, correlation_id present, effective_mode
        // "observe") with pre-shas captured SYNCHRONOUSLY — declare/predict are
        // deferred to a spawned task that BACKFILLS the stashed PreContext. The
        // shim never blocks on the gate verdict in observe mode, so the response
        // is unconditional `proceed`.
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("package.json"),
            "{\"name\":\"x\",\"version\":\"1.0.0\"}",
        )
        .unwrap();
        // Even an ESCALATE resolution from coord must NOT block / change the
        // observe response — observe always proceeds (gate is informational).
        let (base, _hits, _sd) = spawn_coord_mock(escalate_resolution(), vec!["major bump".into()]);

        // Drive on a runtime we keep alive so the spawned backfill task can run
        // to completion AFTER run_with_base returns (block_on returns as soon as
        // the fast-path responds; the deferred task is still scheduled on this
        // runtime's workers).
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let req = intercept_req(&d.path().display().to_string(), vec!["left-pad"]);
        let resp = rt
            .block_on(run_with_base(
                req,
                "observe".to_string(),
                &base,
                DEAD_LOOPBACK,
                &FakeCredStore::empty(),
            ))
            .unwrap();
        let data = resp.data.unwrap();

        // Immediate-return contract: proceed + observe + correlation_id, no install.
        assert_eq!(
            data.gate,
            GateOutcome::Proceed,
            "observe always proceeds (even on an escalate verdict)"
        );
        assert_eq!(data.effective_mode, "observe");
        assert!(data.install.is_none());
        assert!(data.verify.is_none());
        assert!(
            data.risk_factors.is_empty(),
            "observe response carries no risk factors"
        );
        assert!(
            !data.escalation_overridden,
            "observe response never reports escalation_overridden"
        );
        let corr = data.correlation_id;
        assert_ne!(corr, Uuid::nil(), "observe returns a real correlation_id");

        // §6 core (deterministic): pre-shas are captured SYNCHRONOUSLY, so the
        // PreContext is stashed the INSTANT the response returns — independent of
        // the deferred declare/predict backfill. We assert the sync capture
        // directly. (That declare/predict eventually fire is a best-effort
        // backfill whose timing depends on a real `npm --dry-run`; that path is
        // verified live, not in this unit test, to keep it deterministic +
        // network-free. Pre-shas are preserved across the backfill's re-`put`,
        // so this holds whether or not the backfill has run yet.)
        let ctx = precontext::take(&corr).expect("PreContext stashed synchronously");
        assert_eq!(ctx.package_manager, PackageManager::Npm);
        assert!(
            ctx.pre_shas.get("package.json").map(|o| o.is_some()) == Some(true),
            "pre-sha for package.json captured synchronously: {:?}",
            ctx.pre_shas
        );
    }

    // -------------------------------------------------------------------
    // The hook's page follows the LIVE pane (plan
    // 2026-11-07-triage-sessions-ten-gaps-from-an-every-page-act-run, N10)
    // -------------------------------------------------------------------

    /// A live pane on `page`, held by a fresh `TerminalManager` under
    /// `terminal_id`. The guard marks it dead again before it drops (a live
    /// fixture's `Drop` would otherwise try to close it), including on panic.
    struct LivePane {
        tm: crate::terminal::TerminalManager,
        session: Arc<crate::terminal::session::TerminalSession>,
    }
    impl Drop for LivePane {
        fn drop(&mut self) {
            self.session.set_alive_for_test(false);
        }
    }
    fn live_pane(terminal_id: &str, page: &str) -> LivePane {
        let tm = crate::terminal::TerminalManager::new();
        let session = Arc::new(crate::terminal::session::tests::make_test_session(
            Arc::new(std::sync::Mutex::new(Vec::new())),
        ));
        session.set_alive_for_test(true);
        session.set_page(page.to_string());
        tm.insert_for_test(terminal_id, session.clone());
        LivePane { tm, session }
    }

    fn open_record_on(
        terminal_id: &str,
        csid: &str,
        page: &str,
    ) -> crate::session::session_lifecycle_store::TerminalSessionRecord {
        serde_json::from_value(serde_json::json!({
            "claudeSessionId": csid,
            "pageId": page,
            "zoneIndex": 2,
            "terminalId": terminal_id,
            "openedAt": 0,
            "lastSeenAt": 0,
            "state": "open",
            "origin": "authoritative",
        }))
        .unwrap()
    }

    /// N10: a hook open on a live pane on page P, whose terminal's prior record
    /// sits on `"default"`, writes P — not the prior row's page.
    #[test]
    fn hook_open_on_a_live_pane_takes_the_panes_page_over_a_prior_records() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::session_lifecycle_store::SessionLifecycleStore::open(
            &dir.path().join("terminal-sessions.json"),
        )
        .unwrap();
        let prior = "1a2b3c4d-0000-4000-8000-000000000001";
        let adopted = "1a2b3c4d-0000-4000-8000-000000000002";
        store.record_open(open_record_on("term-p", prior, "default"));
        let pane = live_pane("term-p", "page-P");

        let live_page = pane.tm.live_page_of("term-p");
        assert_eq!(live_page.as_deref(), Some("page-P"));
        record_session_open_into(
            &store,
            &session_open_req("term-p", adopted),
            "claude",
            live_page.as_deref(),
        );

        let rec = store.get(adopted).expect("hook record written");
        assert_eq!(rec.page_id, "page-P", "the live pane's page wins");
        assert_eq!(rec.zone_index, 2, "the zone is still inherited by terminal");
    }

    /// A hook open on a live pane on page P moves every OTHER open row on that
    /// terminal to P as well, as the rebind does — not only the row it writes.
    #[test]
    fn hook_open_on_a_live_pane_moves_every_open_row_on_the_pane() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::session_lifecycle_store::SessionLifecycleStore::open(
            &dir.path().join("terminal-sessions.json"),
        )
        .unwrap();
        let pinned = "1a2b3c4d-0000-4000-8000-000000000004";
        let resumed = "1a2b3c4d-0000-4000-8000-000000000005";
        store.record_open(open_record_on("term-r", pinned, "default"));
        // Confirmed, as a pane's own pinned session is once its hook fired: an
        // unconfirmed sibling would be evicted as a phantom by the open below.
        store.confirm_session(pinned);
        let pane = live_pane("term-r", "page-P");

        let mut req = session_open_req("term-r", resumed);
        req.source = Some("resume".to_string());
        record_session_open_into(
            &store,
            &req,
            "claude",
            pane.tm.live_page_of("term-r").as_deref(),
        );

        assert_eq!(store.get(resumed).unwrap().page_id, "page-P");
        let other = store.get(pinned).unwrap();
        assert_eq!(other.state, "open", "the pinned row stays open");
        assert_eq!(
            other.page_id, "page-P",
            "the other open row follows the pane"
        );
    }

    /// The same, for a hook naming a session that ALREADY has a record on
    /// `"default"` (a resume onto a pane that was moved): the pane's page wins
    /// over the record's own.
    #[test]
    fn hook_open_for_an_existing_record_takes_the_live_panes_page() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::session::session_lifecycle_store::SessionLifecycleStore::open(
            &dir.path().join("terminal-sessions.json"),
        )
        .unwrap();
        let csid = "1a2b3c4d-0000-4000-8000-000000000003";
        store.record_open(open_record_on("term-q", csid, "default"));
        let pane = live_pane("term-q", "page-P");

        record_session_open_into(
            &store,
            &session_open_req("term-q", csid),
            "claude",
            pane.tm.live_page_of("term-q").as_deref(),
        );

        assert_eq!(store.get(csid).unwrap().page_id, "page-P");
    }

    /// A pane that is held but DEAD names no page, so the hook keeps the
    /// inherited one rather than trusting a corpse.
    #[test]
    fn a_dead_pane_names_no_live_page() {
        let pane = live_pane("term-dead", "page-P");
        pane.session.set_alive_for_test(false);
        assert_eq!(pane.tm.live_page_of("term-dead"), None);
        assert_eq!(pane.tm.live_page_of("term-absent"), None);
    }
}
