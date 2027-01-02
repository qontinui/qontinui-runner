//! Remote session tabs â€” the operator-facing commands (plan
//! `2026-08-31-remote-session-tabs-in-runner-terminal`, Phase 3c).
//!
//! - `remote_attach_preference_get` / `remote_attach_preference_set` â€” the
//!   `accept_remote_attach` preference (`same_user` | `tenant` | `off`),
//!   persisted in runner settings and mirrored to coord's device row with
//!   `PUT /coord/devices/me/attach-preference` on every change and once per
//!   relay connect (best-effort, logged). The preference is the OFF switch;
//!   the per-attach grant is the safeguard â€” they are separate mechanisms.
//! - `terminal_attach_remote {device_id, session_id}` â€” the SOURCE-role attach
//!   flow: mint a grant from coord with the device JWT, present it through the
//!   backend socket, wait for the target's ring, and open an ordinary
//!   `TerminalSession` around a [`RemotePaneIo`]. The returned `TerminalInfo`
//!   is what the frontend opens as a tab â€” no new terminal backend.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{Emitter, Manager};
use tracing::{info, warn};

use super::CommandResponse;
use crate::mcp::remote_terminal::{
    client, schedule_grant_renewal, AttachError, AttachRefusal, AttachedReply, GrantRenewer,
    RenewedGrant, ATTACH_TIMEOUT,
};
use crate::session::SessionRegistry;
use crate::settings::AcceptRemoteAttach;
use crate::terminal::pane_io::PaneIo;
use crate::terminal::remote_pane_io::{
    parse_grant_expiry, DetachOutcome, RemotePaneIo, ERROR_EXIT_CODE,
};
use crate::terminal::types::{RemoteTabIdentity, RemoteTerminalInfo};
use crate::terminal::TerminalManager;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// The coord HTTP base this runner talks to: the session registry's resolved
/// one when the registry is up, else the profile policy's.
pub fn coord_base_for(app: &tauri::AppHandle) -> String {
    app.try_state::<Arc<SessionRegistry>>()
        .map(|r| r.coord_sync().coord_url().trim_end_matches('/').to_string())
        .unwrap_or_else(|| {
            qontinui_runner_lib::profiles::coord_base_with_source()
                .0
                .trim_end_matches('/')
                .to_string()
        })
}

/// `PUT /coord/devices/me/attach-preference`. `Err` carries the reason; the
/// local setting is already saved by the time this runs, so a failure here
/// means coord's mint may read a stale value until the next mirror.
pub async fn mirror_attach_preference_to_coord(
    coord_base: &str,
    pref: AcceptRemoteAttach,
) -> Result<(), String> {
    let Some(http) = crate::coord_http::coord_client() else {
        return Err("coord HTTP client unavailable".to_string());
    };
    let url = format!(
        "{}/coord/devices/me/attach-preference",
        coord_base.trim_end_matches('/')
    );
    let resp = crate::coord_http::coord_put(http, &url)
        .timeout(Duration::from_secs(10))
        .json(&json!({ "accept_remote_attach": pref.as_str() }))
        .send()
        .await
        .map_err(|e| format!("PUT {url}: {e}"))?;
    let status = resp.status();
    if status.is_success() {
        info!(
            preference = pref.as_str(),
            "remote attach: preference mirrored to coord"
        );
        return Ok(());
    }
    let body = resp.text().await.unwrap_or_default();
    Err(format!(
        "PUT {url} answered {}: {}",
        status.as_u16(),
        body.chars().take(300).collect::<String>()
    ))
}

/// The connect-time mirror: read the saved preference and push it, logging
/// rather than raising. Called by the backend relay on its `connected` ack.
pub async fn mirror_attach_preference_logged(coord_base: String) {
    let loaded = crate::settings::read_settings_from_disk();
    if !loaded.is_authoritative() {
        warn!("remote attach: settings.json cannot be read, so coord keeps the preference it has");
        return;
    }
    let pref = loaded.settings.remote_attach.accept_remote_attach;
    if let Err(e) = mirror_attach_preference_to_coord(&coord_base, pref).await {
        warn!(
            error = %e,
            "remote attach: preference mirror to coord failed (best-effort; retried on the next relay connect)"
        );
    }
}

/// Read the `accept_remote_attach` preference.
#[tauri::command]
pub fn remote_attach_preference_get() -> Result<CommandResponse, String> {
    let pref = crate::settings::get_remote_attach_preference();
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(json!({ "accept_remote_attach": pref.as_str() })),
    })
}

/// Save the `accept_remote_attach` preference and mirror it to coord.
#[tauri::command]
pub async fn remote_attach_preference_set(
    app_handle: tauri::AppHandle,
    accept_remote_attach: String,
) -> Result<CommandResponse, String> {
    let pref = AcceptRemoteAttach::from_wire(&accept_remote_attach).ok_or_else(|| {
        format!(
            "remote_attach:invalid_preference: {accept_remote_attach:?} is not one of \
             same_user | tenant | off"
        )
    })?;
    crate::settings::save_remote_attach_preference(pref)?;
    info!(
        preference = pref.as_str(),
        "remote attach: preference saved"
    );
    let base = coord_base_for(&app_handle);
    let mirrored = mirror_attach_preference_to_coord(&base, pref).await;
    if let Err(e) = &mirrored {
        warn!(error = %e, "remote attach: preference mirror to coord failed after save");
    }
    Ok(CommandResponse {
        success: true,
        message: Some(
            match &mirrored {
                Ok(()) => "Remote-attach preference saved and mirrored to coord",
                Err(_) => {
                    "Remote-attach preference saved locally; the coord mirror failed and is \
                     retried on the next relay connect"
                }
            }
            .to_string(),
        ),
        data: Some(json!({
            "accept_remote_attach": pref.as_str(),
            "mirrored": mirrored.is_ok(),
            "mirror_error": mirrored.err(),
        })),
    })
}

/// Coord's `201` from `POST /coord/sessions/{id}/attach-grants`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AttachGrantResponse {
    pub grant: String,
    pub grant_jti: String,
    /// The device coord minted this grant TO â€” the principal it verified, i.e.
    /// this device as coord knows it. The interactivity reporter files it as
    /// `source_device_id`, so a source report agrees with the grant row coord
    /// checks it against. Absent from a coord that predates the field; the
    /// reporter then falls back to `machine.json`.
    #[serde(default)]
    pub source_device_id: Option<String>,
    #[serde(default)]
    pub target_device_id: Option<String>,
    #[serde(default)]
    pub expires_at: Option<Value>,
    /// What coord could establish about the TARGET's runner build (plan
    /// `2026-09-17-remote-attach-to-a-pre-feature-target-times-out-silently`).
    /// Absent from a coord that predates it.
    #[serde(default)]
    pub target_runner: Option<TargetRunner>,
}

/// Coord's `target_runner` block on a grant mint: `state` is `supports` or
/// `unknown` (a positive `predates` is a 409, never a 201).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct TargetRunner {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub required_sha: Option<String>,
    /// The runner build coord observed the target serving. Always present on
    /// `supports` and present on `unknown` whenever the target reported one;
    /// absent from a coord that predates the field (plan
    /// `2026-09-20-fleet-tab-attach-loses-the-grant-push-race`, item 3).
    #[serde(default)]
    pub served_sha: Option<String>,
    /// Whether the target is known to ACKNOWLEDGE remote input (plan
    /// `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`,
    /// the `RemoteCapability::InputAck` floor). Coord does not serve this yet â€”
    /// the floor is a deferred coord follow-up â€” so it is absent today, which
    /// reads as UNKNOWN: the probe sweep then sends no write probe. Same
    /// `{state, reason}` shape as the block it sits in.
    #[serde(default)]
    pub input_ack: Option<CapabilityReadiness>,
}

/// One capability's readiness on the target, as coord would state it:
/// `supports`, `predates` or `unknown`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct CapabilityReadiness {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// THIS runner's own backend relay, sampled when a relay request times out.
///
/// A request made while this runner's relay is down just waits out its window
/// (`RemoteTerminalHub::send` only enqueues), so without this input a timeout
/// blames the PEER for a failure that never left this machine â€” the incident
/// in plan `2026-09-25-runner-loses-its-relay-and-announces-it-under-a-false-cause-or-not-at-all`
/// (S6). Sampled at TIMEOUT, never used to refuse at send time: a relay that
/// reconnects inside the window drains the queue and must still succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceRelay {
    /// The relay reports its websocket connected.
    Connected,
    /// The relay reports its websocket NOT connected; `last_error` is its
    /// latest registration / connection error when it recorded one.
    Down { last_error: Option<String> },
    /// No `AppState` to read â€” nothing is established about this runner's
    /// relay either way. (A readable `AppState` with NO server mode is `Down`:
    /// web integration is not running, so there is no relay at all.)
    Unknown,
}

/// `SourceRelay::Down`'s error when no server mode is installed at all.
const NO_SERVER_MODE: &str = "web integration is not running on this runner";

impl SourceRelay {
    /// Read this runner's relay state off the live `AppState`.
    pub(crate) async fn sample(app: &tauri::AppHandle) -> Self {
        let Some(app_state) = app.try_state::<Arc<super::AppState>>() else {
            return Self::Unknown;
        };
        let server_mode = app_state.current_server_mode().await;
        Self::of(server_mode.as_ref()).await
    }

    /// [`Self::sample`] over the `ServerModeState` it reads â€” the same pair
    /// `backend_relay::web_integration_status_for` reports, which also reads
    /// an absent server mode as `ws_connected: false`.
    pub(crate) async fn of(server_mode: Option<&crate::server_mode::ServerModeState>) -> Self {
        match server_mode {
            None => Self::Down {
                last_error: Some(NO_SERVER_MODE.to_string()),
            },
            Some(sm) if sm.is_ws_connected() => Self::Connected,
            Some(sm) => Self::Down {
                last_error: sm
                    .registration_error()
                    .await
                    .map(|e| e.trim().to_string())
                    .filter(|e| !e.is_empty()),
            },
        }
    }
}

/// Explain a relay timeout â€” the target never answered â€” with what is actually
/// known, instead of guessing "relay disconnected or target offline".
///
/// The SOURCE's own relay is consulted first: when it is down the request may
/// never have reached the relay at all, so the message names THIS runner's
/// relay (and its last error) and says nothing about the target. Otherwise a
/// runner built before the target-side handler IGNORES the frame without a
/// reply, which is indistinguishable from a wedged target on the wire; coord's
/// `target_runner` block is the only evidence that separates them. `what` is
/// the reply that never came (`remote_terminal_attached` /
/// `remote_terminal_created`; a history request has its own
/// [`explain_history_timeout`]). Pure, so every arm is a unit test.
pub(crate) fn explain_relay_timeout(
    what: &str,
    target_device_id: &str,
    target_runner: Option<&TargetRunner>,
    source_relay: &SourceRelay,
    timeout_secs: u64,
) -> String {
    let head = format!("no {what} from target device {target_device_id} within {timeout_secs}s");
    with_source_relay(&head, source_relay, || match target_runner {
        Some(tr) if tr.state == "supports" => format!(
            "{head}. Coord observed that device serving a runner build{} that carries the \
             handler, so the target runner is wedged or offline, or the relay lost the frame â€” \
             its own runner log says which.",
            tr.served_sha
                .as_deref()
                .map(|sha| format!(" ({sha})"))
                .unwrap_or_default(),
        ),
        Some(tr) if tr.state == "unknown" => format!(
            "{head}. Coord could not establish the target's runner build ({}){}. A runner older \
             than {} ignores this request without answering, which looks exactly like this.",
            tr.reason.as_deref().unwrap_or("no reason given"),
            tr.served_sha
                .as_deref()
                .map(|sha| format!("; it last reported serving {sha}"))
                .unwrap_or_default(),
            tr.required_sha
                .as_deref()
                .unwrap_or("the remote-terminal handler"),
        ),
        _ => format!(
            "{head}. Coord did not report the target's runner build. The target may be offline, \
             or running a runner too old to answer â€” such a runner ignores the request silently."
        ),
    })
}

/// [`explain_relay_timeout`] for a HISTORY request, which mints no grant and so
/// never asks coord about the target's runner build â€” its target text must not
/// claim coord was silent about something it was never asked.
pub(crate) fn explain_history_timeout(
    target_device_id: &str,
    source_relay: &SourceRelay,
    timeout_secs: u64,
) -> String {
    let head = format!(
        "no remote_terminal_buffer from target device {target_device_id} within {timeout_secs}s"
    );
    with_source_relay(&head, source_relay, || {
        format!(
            "{head}. The target did not answer the history request; it may be offline, wedged, \
             or running a runner that does not serve history."
        )
    })
}

/// The SOURCE-relay framing both explainers share: a down local relay replaces
/// the target text entirely, an unreadable one is appended to it.
fn with_source_relay(
    head: &str,
    source_relay: &SourceRelay,
    target_text: impl FnOnce() -> String,
) -> String {
    match source_relay {
        SourceRelay::Down { last_error } => format!(
            "{head}. THIS runner's own backend relay is down{}, so the request may never have \
             reached the relay â€” this failure says nothing about the target device. Restore \
             this runner's relay first (its web-integration status says why it is down).",
            last_error
                .as_deref()
                .map(|e| format!(" (last error: {e})"))
                .unwrap_or_default(),
        ),
        SourceRelay::Unknown => format!(
            "{} This runner's own relay state could not be read, so a local relay outage is not \
             ruled out.",
            target_text()
        ),
        SourceRelay::Connected => target_text(),
    }
}

/// Coord learns about a session through the registry's OUTBOX, not through the
/// call that registered it, so a session registered microseconds ago is not yet
/// a row coord's mint can resolve. A remote create hits exactly that window:
/// the target registers, answers `terminal_created`, and the source mints
/// against an id coord has not drained yet â€” a `404 session_not_found` that is
/// a RACE, not an absence. Retried for this long before it is reported.
const SESSION_VISIBILITY_RETRY: Duration = Duration::from_millis(750);
const SESSION_VISIBILITY_ATTEMPTS: u32 = 10;

/// [`mint_attach_grant`], retrying ONLY a `session_not_found` â€” the one
/// refusal that can become an admission by waiting. Every other refusal
/// (`attach_forbidden`, a credential answer, a transport failure) is returned
/// on the first attempt: retrying those would turn one honest refusal into a
/// long silence ending in the same refusal.
///
/// **The grant flow races coord's outbox TWICE, and this helper covers only
/// the first race.** The second one is on the TARGET's side and is served by
/// [`present_grant_until_target_records_it`], under the very same rule: retry
/// exactly the refusal that waiting can turn into an admission
/// (`attach_grant_unknown`), return every settled one at once. The two stages
/// are separate functions because the remedies are opposites â€” the mint race
/// is fixed by asking AGAIN, the presentation race by presenting the SAME
/// grant again. Minting a second grant to cure an `attach_grant_unknown` is
/// the defect, not the fix: it is what made the failure permanent.
pub(crate) async fn mint_attach_grant_awaiting_session(
    coord_base: &str,
    session_id: uuid::Uuid,
    scope: crate::auth::TenantScope,
) -> Result<AttachGrantResponse, String> {
    let mut last = String::new();
    for attempt in 0..SESSION_VISIBILITY_ATTEMPTS {
        match mint_attach_grant(coord_base, session_id, scope).await {
            Ok(minted) => return Ok(minted),
            Err(e) if e.starts_with("remote_attach:session_not_found") => {
                last = e;
                if attempt + 1 < SESSION_VISIBILITY_ATTEMPTS {
                    tokio::time::sleep(SESSION_VISIBILITY_RETRY).await;
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(format!(
        "{last} (retried for {}s while coord's outbox caught up)",
        (SESSION_VISIBILITY_RETRY * SESSION_VISIBILITY_ATTEMPTS).as_secs_f32()
    ))
}

/// `POST /coord/sessions/{id}/attach-grants`, presenting `scope`'s credential.
///
/// coord resolves the session WITHIN the presented principal's tenant â€” a
/// session in another tenant is `404 session_not_found` â€” so the scope must be
/// the tenant the row was LISTED under. Callers resolve it with
/// [`super::fleet_sessions::fleet_scope`], the same rule the Fleet read uses.
pub(crate) async fn mint_attach_grant(
    coord_base: &str,
    session_id: uuid::Uuid,
    scope: crate::auth::TenantScope,
) -> Result<AttachGrantResponse, String> {
    let Some(http) = crate::coord_http::coord_client() else {
        return Err(
            "remote_attach:coord_client_unavailable: shared coord HTTP client failed to build"
                .to_string(),
        );
    };
    let url = format!(
        "{}/coord/sessions/{}/attach-grants",
        coord_base.trim_end_matches('/'),
        session_id
    );
    let resp = crate::coord_http::coord_post_for(http, &url, scope)
        .timeout(Duration::from_secs(15))
        .json(&json!({ "terminal_id": null }))
        .send()
        .await
        .map_err(|e| format!("remote_attach:coord_unreachable: POST {url}: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format_mint_refusal(status.as_u16(), &body, &url));
    }
    serde_json::from_str(&body)
        .map_err(|e| format!("remote_attach:coord_parse: could not decode the grant response: {e}"))
}

/// Pure: the typed error string for a non-2xx attach-grant mint.
///
/// Shape `remote_attach:<error>[:<reason>]: [<hint> ](coord answered <status>
/// for POST <url>)` â€” the picker's `attachErrorMessage` lifts the code out of
/// it. Coord's `hint` (e.g. which runner build the target serves and which it
/// needs) leads the detail when present. `reason` is only folded into the code
/// when it is a bare `[a-z_]+` token, because the picker's pattern admits
/// nothing else there and a non-matching string would be shown raw.
pub(crate) fn format_mint_refusal(status: u16, body: &str, url: &str) -> String {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = parsed
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("coord_error");
    let raw_reason = parsed
        .get("reason")
        .and_then(|v| v.as_str())
        .filter(|r| !r.is_empty());
    let liftable = |r: &str| r.chars().all(|c| c.is_ascii_lowercase() || c == '_');
    let reason = raw_reason
        .filter(|r| liftable(r))
        .map(|r| format!(":{r}"))
        .unwrap_or_default();
    // A reason the picker cannot lift into the code still reaches the detail.
    let unliftable = raw_reason
        .filter(|r| !liftable(r))
        .map(|r| format!("reason: {r}; "))
        .unwrap_or_default();
    let hint = parsed
        .get("hint")
        .and_then(|v| v.as_str())
        .map(|h| format!("{h} "))
        .unwrap_or_default();
    format!(
        "remote_attach:{code}{reason}: {hint}({unliftable}coord answered {status} for POST {url})"
    )
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn non_blank(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Tauri event carrying a remote tab's identity, emitted right after the
/// `terminal-created` event for the same terminal id (Phase 4). The frontend
/// buffers it when it lands first, exactly as it does the bypass mark.
pub const REMOTE_IDENTITY_EVENT: &str = "terminal-remote-identity";

/// Open a tab onto a session running on another device in the tenant.
///
/// `device_id` / `session_id` are the picker row (`fleet_sessions_list`);
/// `device_label`, `session_label` and `working_dir` are the row's display
/// values, used only for the tab title and the info's working dir â€” the
/// authority for WHERE the session lives is coord's answer to the mint, and
/// a disagreement with `device_id` is refused rather than followed.
///
/// Returns the ordinary `TerminalInfo` (flattened) plus the `remote`
/// identity the tab is keyed on. Re-running it for the same
/// `(device_id, session_id)` IS the reattach path: a fresh grant is minted
/// (the old one may have expired) and a fresh local terminal opens; the
/// frontend replaces the dead tab with it.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn terminal_attach_remote(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    app_handle: tauri::AppHandle,
    device_id: String,
    session_id: String,
    cols: Option<u16>,
    rows: Option<u16>,
    page_id: Option<String>,
    device_label: Option<String>,
    session_label: Option<String>,
    working_dir: Option<String>,
    tenant: Option<String>,
) -> Result<RemoteTerminalInfo, String> {
    let session_uuid = uuid::Uuid::parse_str(session_id.trim()).map_err(|e| {
        format!("remote_attach:invalid_session_id: {session_id:?} is not a session uuid: {e}")
    })?;
    let scope = grant_scope(tenant).await?;
    let cols = cols.unwrap_or(120);
    let rows = rows.unwrap_or(30);

    let base = coord_base_for(&app_handle);
    crate::mcp::remote_interactivity::set_coord_base(&base);
    let minted = mint_attach_grant(&base, session_uuid, scope).await?;
    if !coord_places_session_on(&device_id, minted.target_device_id.as_deref()) {
        let target = minted.target_device_id.as_deref().unwrap_or("<unreported>");
        let asked = device_id.trim();
        return Err(format!(
            "remote_attach:target_mismatch: coord places session {session_uuid} on device \
             {target}, not {asked} â€” refresh the fleet list"
        ));
    }
    info!(
        session = %session_uuid,
        grant_jti = %minted.grant_jti,
        target = ?minted.target_device_id,
        expires_at = ?minted.expires_at,
        "remote attach: grant minted; presenting through the relay"
    );

    open_remote_tab(
        terminal_manager.inner(),
        &app_handle,
        OpenRemoteTab {
            minted,
            device_id,
            session_uuid,
            cols,
            rows,
            page_id,
            device_label,
            session_label,
            working_dir,
            tenant: super::fleet_sessions::scope_tenant(scope),
        },
    )
    .await
}

/// The tenant a grant mint presents, decided by
/// [`super::fleet_sessions::fleet_scope`] â€” the rule the Fleet read that listed
/// the row used â€” off the async runtime (it reads machine.json and the
/// credential store). Refusals keep `fleet_scope`'s `<code>: <detail>` shape
/// with the `fleet_sessions:` prefix stripped, so each caller re-prefixes them
/// in its own voice.
pub(crate) async fn grant_scope_or_refusal(
    tenant: Option<String>,
) -> Result<crate::auth::TenantScope, String> {
    spawn_blocking_tracked(move || super::fleet_sessions::fleet_scope(tenant.as_deref()))
        .await
        .map_err(|e| format!("tenant_resolution_failed: {e}"))?
        .map_err(|e| {
            e.strip_prefix("fleet_sessions:")
                .map(str::to_string)
                .unwrap_or(e)
        })
}

/// [`grant_scope_or_refusal`] in this module's `remote_attach:<code>:` voice,
/// so the picker's `attachErrorMessage` can lift the code.
pub(crate) async fn grant_scope(
    tenant: Option<String>,
) -> Result<crate::auth::TenantScope, String> {
    grant_scope_or_refusal(tenant)
        .await
        .map_err(|e| format!("remote_attach:{e}"))
}

// ---------------------------------------------------------------------------
// The target-side grant race â€” re-presenting the SAME grant
// ---------------------------------------------------------------------------

/// How long the source keeps re-presenting the SAME grant while the target has
/// not recorded it yet. Defined beside the reattach supervisor, which uses the
/// same window after a grant renewal, so the two cannot drift; see its doc.
pub(crate) use crate::mcp::remote_terminal::GRANT_LEARN_WINDOW;

/// Gap between two presentations of the same grant. Short enough that a 15 s
/// poll is caught within a tick of recording the row, long enough that the
/// window is a handful of relay round-trips rather than a busy loop: one frame
/// per 4 s for at most ~20 frames, against a relay that carries every
/// keystroke of every live tab.
pub(crate) const GRANT_REPRESENT_INTERVAL: Duration = Duration::from_secs(4);

/// Tauri event emitted while a grant is being re-presented, so the operator
/// sees a WAITING state with a clock on it rather than a frozen button. A
/// silent 80 s hang would be a worse defect than the one this closes.
///
/// The payload deliberately carries no `grant_jti`: the frontend has no use
/// for a capability id, exactly as [`crate::terminal::types::RemoteTabIdentity`]
/// withholds it.
pub const REMOTE_ATTACH_WAITING_EVENT: &str = "terminal-remote-attach-waiting";

/// One presentation of a grant through the relay. A trait so the retry policy
/// below is unit-testable without a relay, a target, or a coord.
pub(crate) trait GrantPresenter: Sync {
    fn present<'a>(
        &'a self,
        grant: &'a str,
        cols: u16,
        rows: u16,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AttachedReply, AttachError>> + Send + 'a>,
    >;
}

/// The production presenter: one `remote_terminal_attach` frame through the
/// relay, bounded by [`ATTACH_TIMEOUT`].
pub(crate) struct RelayPresenter;

impl GrantPresenter for RelayPresenter {
    fn present<'a>(
        &'a self,
        grant: &'a str,
        cols: u16,
        rows: u16,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AttachedReply, AttachError>> + Send + 'a>,
    > {
        Box::pin(async move { client().attach(grant, cols, rows, ATTACH_TIMEOUT).await })
    }
}

/// Told, per attempt, that the target has not recorded the grant yet.
pub(crate) trait AttachWaitObserver: Sync {
    fn waiting(&self, attempt: u32, elapsed: Duration, window: Duration);
}

/// Emits [`REMOTE_ATTACH_WAITING_EVENT`] on the app handle, and remembers
/// whether it ever did so the wait can be closed out exactly when it was
/// opened â€” a `waiting: false` for a wait the frontend never saw would leave a
/// stale key behind, and a missing one would leave a spinner forever.
pub(crate) struct TauriWaitObserver {
    app: tauri::AppHandle,
    device_id: String,
    session_id: String,
    announced: std::sync::atomic::AtomicU32,
}

impl TauriWaitObserver {
    pub(crate) fn new(app: &tauri::AppHandle, device_id: &str, session_id: &str) -> Self {
        Self {
            app: app.clone(),
            device_id: device_id.to_string(),
            session_id: session_id.to_string(),
            announced: std::sync::atomic::AtomicU32::new(0),
        }
    }

    fn emit(&self, waiting: bool, attempt: u32, elapsed: Duration, window: Duration) {
        if let Err(e) = self.app.emit(
            REMOTE_ATTACH_WAITING_EVENT,
            json!({
                "deviceId": self.device_id,
                "sessionId": self.session_id,
                "waiting": waiting,
                "attempt": attempt,
                "elapsedMs": elapsed.as_millis() as u64,
                "windowMs": window.as_millis() as u64,
            }),
        ) {
            warn!(error = %e, "remote attach: attach-waiting emit failed");
        }
    }

    /// Close the waiting state out â€” called however the attach settled.
    pub(crate) fn settle(&self, elapsed: Duration, window: Duration) {
        let attempts = self.announced.load(std::sync::atomic::Ordering::Relaxed);
        if attempts > 0 {
            self.emit(false, attempts, elapsed, window);
        }
    }
}

impl AttachWaitObserver for TauriWaitObserver {
    fn waiting(&self, attempt: u32, elapsed: Duration, window: Duration) {
        self.announced
            .store(attempt, std::sync::atomic::Ordering::Relaxed);
        info!(
            device = %self.device_id,
            session = %self.session_id,
            attempt,
            elapsed_ms = elapsed.as_millis() as u64,
            "remote attach: target has not recorded the grant yet â€” re-presenting the same grant"
        );
        self.emit(true, attempt, elapsed, window);
    }
}

/// Present `grant` until the target records it, the window runs out, or a
/// SETTLED refusal comes back.
///
/// **The same grant, every time.** Coord gives a grant 900 s and the target's
/// table is keyed on the jti, so re-presenting one is a supported property, not
/// a trick: `RemoteAttachGrants::unbind` documents same-grant re-presentation
/// as the intended path for exactly this reason (the backend tears the
/// attachment down on every source-socket drop and the source re-presents on
/// reconnect). Minting a FRESH grant per attempt â€” what the picker's retry
/// button did â€” is what made the failure permanent instead of flaky: the
/// target's catch-up poll can only ever record the jtis coord published before
/// the tick, never the one the next frame is about to present.
///
/// **Exactly one refusal is retried.** `attach_grant_unknown` is the one a
/// target can turn into an admission merely by learning the row it has not
/// read yet. Every other answer is a settled no and returns at once, so the
/// operator is never made to wait out the window for a verdict that is already
/// final: `attach_grant_expired`, `attach_grant_wrong_source`,
/// `attach_terminal_mismatch` (the grant is bound to another terminal),
/// `remote_attach_disabled`, `session_not_local`, `relay_unavailable`,
/// `relay_disconnected` â€” and `timeout`, which means the target answered
/// nothing at all. A timeout is not the race this covers: it is a wedged,
/// offline or pre-feature target, which [`explain_relay_timeout`] already
/// diagnoses, and re-presenting into it would spend the window 20 s at a time
/// to reach the same conclusion.
///
/// **Bounds this respects, stated because they are easy to trip:**
/// - `MAX_GRANTS` (256) capacity eviction â€” re-presenting inserts nothing into
///   the target's table (only coord's push and the target's own catch-up do),
///   so this adds no capacity pressure. A target whose table is full of live
///   bindings refuses the insert, which looks like the race and is not one;
///   the window runs out and the error says so.
/// - `admit`'s `TerminalMismatch` on an already-bound grant â€” a re-present
///   names no terminal, so it goes through `lookup` + `bind` rather than
///   `admit`'s binding check, and re-binds to the SAME terminal. A grant bound
///   elsewhere answers `attach_terminal_mismatch`, which is settled and stops
///   the loop at once.
/// - [`ATTACH_TIMEOUT`] â€” it bounds each PRESENTATION, not this window. The
///   window schedules attempts; a presentation that times out ends the loop.
///
/// **How this composes with the RELAY's own one-shot re-present.** The relay
/// re-presents a frame once, ~3 s after an `attach_grant_unknown`, inside a
/// single request/reply exchange. The two cannot compound, for three reasons
/// worth stating rather than trusting:
/// 1. **One reply per request.** Each attempt here carries a fresh
///    `request_id` and the client's pending slot is consumed by the FIRST
///    reply (`take_pending`); a second reply for the same id is stray and
///    logged. So the relay's extra frame can settle an attempt but never
///    produce a second `AttachedReply`.
/// 2. **One `Ok` ends the loop.** This function returns on the first success,
///    so exactly one pane is ever registered â€” the duplicate-tab shape needs
///    two successes, which cannot happen.
/// 3. **Re-binding is idempotent.** If a presentation succeeded on the target
///    while its reply was lost, the grant is already bound to that terminal;
///    the next re-present names no terminal, so `bind` matches the SAME
///    terminal id and returns true rather than double-binding. A grant bound
///    to a DIFFERENT terminal answers `attach_terminal_mismatch`, which is
///    settled here.
///
/// Their coverage simply adds: the relay's 3 s shot catches the sliver of poll
/// phases falling inside it, and this window catches a whole tick. Removing
/// either leaves the other correct.
pub(crate) async fn present_grant_until_target_records_it(
    presenter: &dyn GrantPresenter,
    grant: &str,
    cols: u16,
    rows: u16,
    window: Duration,
    interval: Duration,
    observer: &dyn AttachWaitObserver,
) -> Result<AttachedReply, AttachError> {
    let started = tokio::time::Instant::now();
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        match presenter.present(grant, cols, rows).await {
            Ok(reply) => return Ok(reply),
            Err(e) if e.code == AttachRefusal::GrantUnknown.code() => {
                let elapsed = started.elapsed();
                if elapsed.saturating_add(interval) >= window {
                    return Err(grant_never_recorded(e, attempt, elapsed, window));
                }
                observer.waiting(attempt, elapsed, window);
                tokio::time::sleep(interval).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The exhausted-window error: the same typed code, with what was actually
/// tried and the three things that look like this, so the operator is not left
/// to guess which one they hit.
fn grant_never_recorded(
    mut e: AttachError,
    attempts: u32,
    elapsed: Duration,
    window: Duration,
) -> AttachError {
    e.message = format!(
        "{} â€” the SAME grant was presented {attempts} times over {:.0}s (bounded at {:.0}s) and \
         the target never recorded it. A target whose runner predates the on-demand grant \
         re-read learns a grant only from coord's push or its own catch-up poll, so this is \
         either a lost push against a poll slower than that window, a grant table already full \
         of live bindings, or a directive coord never published â€” the TARGET's runner log says \
         which.",
        e.message,
        elapsed.as_secs_f32(),
        window.as_secs_f32(),
    );
    e
}

/// Everything [`open_remote_tab`] needs that is not the manager or the app
/// handle. A struct rather than eleven positional arguments, because two
/// callers now build it: the attach command above, and the remote CREATE
/// command, which mints its attach grant for a session the target had to
/// register first.
pub(crate) struct OpenRemoteTab {
    pub minted: AttachGrantResponse,
    pub device_id: String,
    pub session_uuid: uuid::Uuid,
    pub cols: u16,
    pub rows: u16,
    pub page_id: Option<String>,
    pub device_label: Option<String>,
    pub session_label: Option<String>,
    pub working_dir: Option<String>,
    /// The tenant the grant was minted under, when one was STATED (`None` â‡’
    /// the authority order chose). Carried on the tab's identity so a reattach
    /// mints under the same tenant rather than the device default.
    pub tenant: Option<String>,
}

/// Present a minted ATTACH grant through the relay and open the tab around the
/// resulting [`RemotePaneIo`]. The single implementation of "a remote tab is
/// opened this way" â€” the create path composes over it rather than growing a
/// second one.
pub(crate) async fn open_remote_tab(
    terminal_manager: &Arc<TerminalManager>,
    app_handle: &tauri::AppHandle,
    req: OpenRemoteTab,
) -> Result<RemoteTerminalInfo, String> {
    let OpenRemoteTab {
        minted,
        device_id,
        session_uuid,
        cols,
        rows,
        page_id,
        device_label,
        session_label,
        working_dir,
        tenant,
    } = req;
    let session_id = session_uuid.to_string();
    // The target learns this grant from coord's push or its own catch-up poll,
    // and a lost push leaves only the poll â€” so the FIRST presentation of a
    // freshly minted grant loses that race whenever the tick has not come
    // round yet. Re-present the SAME grant across a whole tick rather than
    // abandoning it; a fresh mint per attempt is what made this permanent.
    let waiting = TauriWaitObserver::new(app_handle, device_id.trim(), &session_id);
    let started = tokio::time::Instant::now();
    let presented = present_grant_until_target_records_it(
        &RelayPresenter,
        &minted.grant,
        cols,
        rows,
        GRANT_LEARN_WINDOW,
        GRANT_REPRESENT_INTERVAL,
        &waiting,
    )
    .await;
    waiting.settle(started.elapsed(), GRANT_LEARN_WINDOW);
    // What this SOURCE measures about the session (plan
    // `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`,
    // A2). `None` when an id is not a UUID â€” coord would refuse the report.
    let report_ctx = crate::mcp::remote_interactivity::SourceReportContext::parse(
        &session_id,
        &minted.grant_jti,
        minted.source_device_id.as_deref(),
        crate::mcp::remote_interactivity::Via::Traffic,
    );
    if let (Err(e), Some(ctx)) = (&presented, report_ctx.as_ref()) {
        // A refused attach means neither half works from here under this
        // grant: filed on both, classified (a busy terminal or an unreachable
        // target is `unknown`, a local code files nothing).
        for obs in ctx.refusal(
            &e.code,
            &crate::mcp::remote_interactivity::Half::BOTH,
            chrono::Utc::now(),
        ) {
            crate::mcp::remote_interactivity::reporter().observe(obs);
        }
    }
    let attached = match presented {
        Ok(attached) => attached,
        Err(mut e) => {
            if e.code == "timeout" {
                // Sampled NOW, when the timeout fired â€” not at send time.
                let source_relay = SourceRelay::sample(app_handle).await;
                e.message = explain_relay_timeout(
                    "remote_terminal_attached",
                    minted
                        .target_device_id
                        .as_deref()
                        .unwrap_or(device_id.trim()),
                    minted.target_runner.as_ref(),
                    &source_relay,
                    ATTACH_TIMEOUT.as_secs(),
                );
            }
            return Err(e.to_string());
        }
    };
    if attached.grant_jti != minted.grant_jti {
        client().discard_pending_output(&attached.grant_jti);
        return Err(format!(
            "remote_attach:grant_mismatch: the target answered for grant {} but {} was presented",
            attached.grant_jti, minted.grant_jti
        ));
    }

    let target_id = minted
        .target_device_id
        .clone()
        .unwrap_or_else(|| device_id.clone());
    let pane = Arc::new(
        RemotePaneIo::new(
            minted.grant_jti.clone(),
            attached.terminal_id.clone(),
            minted.grant.clone(),
            client().sink(),
            cols,
            rows,
            attached.ring,
        )
        .with_session_id(session_uuid.to_string())
        .with_target_device_id(target_id.clone())
        .with_grant_expires_at(parse_grant_expiry(minted.expires_at.as_ref())),
    );
    // The report context goes on BEFORE the pane is routable, so no frame
    // routed to it (buffered output flushed by `register_pane`, or the first
    // live chunk) can be spliced before the read half is being measured.
    if let Some(ctx) = report_ctx {
        pane.attach_report_context(ctx);
    }
    // So a reattach that finds this grant expired can mint the next one, under
    // the tenant this grant was minted in.
    renewal_tenants()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.clone(), tenant.clone());
    client().set_grant_renewer(Arc::new(CoordGrantRenewer {
        app: app_handle.clone(),
    }));
    client().register_pane(pane.clone());
    // Renewed ahead of each expiry: the relay evicts an expired grant's
    // attachment whether or not the tab is in use.
    schedule_grant_renewal(client(), &pane);

    let device_label = non_blank(device_label).unwrap_or_else(|| short_id(&target_id));
    let title = format!(
        "{}: {}",
        device_label,
        non_blank(session_label).unwrap_or_else(|| short_id(&session_id)),
    );
    let display_dir = non_blank(working_dir).unwrap_or_default();
    let identity = RemoteTabIdentity {
        device_id: target_id.clone(),
        device_label,
        session_id: session_uuid.to_string(),
        remote_terminal_id: attached.terminal_id.clone(),
        grant_jti: minted.grant_jti.clone(),
        history_available: pane.history_range().is_some(),
        tenant,
        last_reattach: None,
    };

    let io: Arc<dyn PaneIo> = pane.clone();
    let tm = terminal_manager.clone();
    let pinned = session_uuid.to_string();
    let spawn_title = title.clone();
    let spawn_app = app_handle.clone();
    let created = spawn_blocking_tracked(move || {
        tm.create_with_io(
            spawn_title,
            display_dir,
            page_id,
            cols,
            rows,
            spawn_app,
            io,
            pinned,
            // An operator attaching to (or creating) a remote session.
            crate::coord_drain_state::SpawnOrigin::OperatorTerminal,
        )
    })
    .await
    .map_err(|e| format!("remote attach spawn task failed: {e}"))
    .and_then(|r| r);

    match created {
        Ok(info) => {
            info!(
                terminal_id = %info.id,
                remote_terminal_id = %attached.terminal_id,
                grant_jti = %minted.grant_jti,
                title = %title,
                history_available = identity.history_available,
                "remote attach: tab open"
            );
            terminal_manager.set_remote_identity(&info.id, identity.clone());
            terminal_manager.set_remote_pane(&info.id, pane.clone());
            // `create_with_io` already emitted `terminal-created`, which is
            // what opens the tab on its page; this decorates it. Emitted
            // AFTER the identity is recorded so a reconnecting webview that
            // misses the event reads it from `terminal_remote_identities`.
            if let Err(e) = app_handle.emit(
                REMOTE_IDENTITY_EVENT,
                json!({ "id": info.id, "remote": identity }),
            ) {
                warn!(error = %e, "remote attach: terminal-remote-identity emit failed");
            }
            Ok(RemoteTerminalInfo {
                info,
                remote: identity,
            })
        }
        Err(e) => {
            // Tell the target this viewer is gone and let the client sweep
            // the pane; otherwise the grant stays bound to a pane nobody owns.
            let _ = pane.release(Duration::from_millis(200));
            pane.mark_exit(ERROR_EXIT_CODE);
            client().discard_pending_output(&minted.grant_jti);
            Err(format!("remote_attach:session_spawn_failed: {e}"))
        }
    }
}

/// Renews an expired attach grant for a live remote tab â€” plan
/// `2026-10-02-remote-tab-that-loses-its-relay-never-reattaches` (D2).
///
/// The same mint the picker uses, so the same issuance policy applies: a
/// session coord no longer places in this tenant, or a device that stopped
/// accepting remote attach, is refused here exactly as a fresh attach would
/// be, and the reattach supervisor closes the tab with that refusal. The
/// placement check a fresh attach makes (`coord_places_session_on`) is made
/// here too: a session coord now places on a different device is refused with
/// that reason, rather than surfacing later as a terminal mismatch.
struct CoordGrantRenewer {
    app: tauri::AppHandle,
}

/// The tenant each open remote tab's grant was minted under, by session id, so
/// a renewal presents the SAME tenant's credential rather than the device
/// default (a session in another tenant is `404 session_not_found`). One
/// process-wide renewer serves every tab, so the tenant cannot live on it.
fn renewal_tenants() -> &'static std::sync::Mutex<std::collections::HashMap<String, Option<String>>>
{
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Option<String>>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(Default::default)
}

impl GrantRenewer for CoordGrantRenewer {
    fn renew<'a>(
        &'a self,
        session_id: &'a str,
        target_device_id: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<RenewedGrant, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            let session = uuid::Uuid::parse_str(session_id)
                .map_err(|e| format!("remote_attach:invalid_session_id: {session_id:?}: {e}"))?;
            let tenant = renewal_tenants()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(session_id)
                .cloned()
                .flatten();
            let scope = grant_scope(tenant).await?;
            let minted = mint_attach_grant(&coord_base_for(&self.app), session, scope).await?;
            if let Some(refusal) = renewal_placement_refusal(
                &session.to_string(),
                target_device_id,
                minted.target_device_id.as_deref(),
            ) {
                return Err(refusal);
            }
            info!(
                session = %session,
                grant_jti = %minted.grant_jti,
                expires_at = ?minted.expires_at,
                "remote attach: grant renewed for a reattach"
            );
            Ok(RenewedGrant {
                expires_at: parse_grant_expiry(minted.expires_at.as_ref()),
                grant: minted.grant,
                grant_jti: minted.grant_jti,
            })
        })
    }
}

/// Why a renewed grant must be refused, or `None` when it may be used: the
/// pane was attached to `attached_to`, and coord now places the session on
/// `minted_target`. The same `coord_places_session_on` rule a fresh attach
/// applies — an unreported placement is refused too. A pane that recorded no
/// device (`None`) is not checked.
pub(crate) fn renewal_placement_refusal(
    session: &str,
    attached_to: Option<&str>,
    minted_target: Option<&str>,
) -> Option<String> {
    let attached_to = attached_to?;
    if coord_places_session_on(attached_to, minted_target) {
        return None;
    }
    let now_on = minted_target.unwrap_or("<unreported>");
    Some(format!(
        "remote_attach:target_mismatch: coord now places session {session} on device \
         {now_on}, not {attached_to} — the session moved"
    ))
}

/// What closing a remote tab did about the relay's `(target, terminal)`
/// binding â€” plan
/// `2026-09-16-remote-tab-cannot-be-released-so-the-target-terminal-stays-claimed`,
/// Phase 1.
///
/// `terminal_close` used to answer a bare `success: true` for a remote tab
/// whether or not its `remote_terminal_detach` was ever queued, so an
/// operator (or a headless harness) could not tell "detach sent" from
/// "closed locally, binding still held until the grant expires". Capture the
/// probe BEFORE the close â€” the close removes the identity and the pane â€” and
/// render it after.
pub(crate) struct RemoteCloseProbe {
    identity: RemoteTabIdentity,
    pane: Option<Arc<RemotePaneIo>>,
    /// The relay pump as it stood before the close; compared after it.
    pump_before: (bool, u64),
}

/// `None` for a local tab: its close response is unchanged.
pub(crate) fn probe_remote_close(
    tm: &TerminalManager,
    terminal_id: &str,
) -> Option<RemoteCloseProbe> {
    let identity = tm.remote_identity(terminal_id)?;
    // The manager keeps the pane for the tab's whole life; the client's
    // routing table drops it when the remote side exits, which is exactly
    // the DEAD tab an operator closes later.
    let pane = tm
        .remote_pane(terminal_id)
        .or_else(|| client().pane(&identity.grant_jti));
    Some(RemoteCloseProbe {
        identity,
        pane,
        pump_before: client().outbound_pump_state(),
    })
}

/// The rendered outcome: a one-line `message` and the `remoteDetach` object.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RemoteCloseReport {
    pub message: String,
    pub remote_detach: Value,
}

impl RemoteCloseProbe {
    /// Read the pane's detach outcome now (after the close ran).
    pub(crate) fn report(&self) -> RemoteCloseReport {
        let pump_after = client().outbound_pump_state();
        render_remote_close(
            &self.identity,
            self.pane.as_ref().map(|p| p.detach_outcome()),
            stable_pump(self.pump_before, pump_after),
        )
    }
}

/// Whether a relay connection held the outbound pump across the whole close:
/// `Some(attached)` when the before/after readings agree, `None` when the
/// connection changed in between â€” a frame queued in that window may have
/// been drained by the old connection, the new one, or discarded.
pub(crate) fn stable_pump(before: (bool, u64), after: (bool, u64)) -> Option<bool> {
    (before == after).then_some(before.0)
}

/// Pure rendering, unit-tested per outcome Ã— pump state. `outcome` is `None`
/// when no pane could be found for the tab, which is UNKNOWN. Nothing here is
/// ever reported as released: the relay's handling of the frame is not
/// observable from this runner, and only a re-attach of the same terminal
/// proves the binding is gone.
pub(crate) fn render_remote_close(
    identity: &RemoteTabIdentity,
    outcome: Option<DetachOutcome>,
    pump: Option<bool>,
) -> RemoteCloseReport {
    const NO_DRAIN_TAIL: &str = "The relay drops a source's bindings when it sees that \
         connection close (not observed from here); either way the binding lasts no longer \
         than its grant.";
    let what = format!(
        "remote terminal {} on {}",
        short_id(&identity.remote_terminal_id),
        identity.device_label
    );
    let (code, error, message) = match (outcome, pump) {
        (Some(DetachOutcome::Queued), Some(true)) => (
            "queued",
            None,
            format!(
                "Closed; detach for {what} queued on the live relay connection. The relay \
                 drops the binding if it receives it."
            ),
        ),
        (Some(DetachOutcome::Queued), Some(false)) => (
            "queued",
            None,
            format!(
                "Closed; detach for {what} queued, but no relay connection is draining the \
                 queue, so the frame will be discarded on reconnect. {NO_DRAIN_TAIL}"
            ),
        ),
        (Some(DetachOutcome::Queued), None) => (
            "queued",
            None,
            format!(
                "Closed; detach for {what} queued while the relay connection changed, so \
                 whether it was delivered is unknown. {NO_DRAIN_TAIL}"
            ),
        ),
        (Some(DetachOutcome::Failed(e)), Some(true)) => (
            "failed",
            Some(e.clone()),
            format!(
                "Closed locally, but the detach for {what} could not be queued ({e}). The \
                 relay keeps the binding until this runner's relay connection drops or the \
                 grant expires."
            ),
        ),
        (Some(DetachOutcome::Failed(e)), _) => (
            "failed",
            Some(e.clone()),
            format!(
                "Closed locally, but the detach for {what} could not be queued ({e}), and \
                 no relay connection was steadily draining the queue. {NO_DRAIN_TAIL}"
            ),
        ),
        (Some(DetachOutcome::NotAttempted), _) => (
            "not_attempted",
            None,
            format!(
                "Closed locally, but no detach was attempted for {what}. The binding lasts \
                 until this runner's relay connection drops or the grant expires."
            ),
        ),
        (None, _) => (
            "unknown",
            None,
            format!(
                "Closed; no pane was found for {what}, so whether a detach was queued is \
                 unknown. The binding lasts no longer than its grant."
            ),
        ),
    };
    RemoteCloseReport {
        message,
        remote_detach: json!({
            "outcome": code,
            "error": error,
            "relayPumpAttached": pump,
            "targetDeviceId": identity.device_id,
            "remoteTerminalId": identity.remote_terminal_id,
        }),
    }
}

/// Every live remote tab's identity keyed by LOCAL terminal id â€” what a
/// reconnecting webview reads after `terminal_list`, whose shared-schema
/// `TerminalInfo` cannot carry the remote identity.
#[tauri::command]
pub fn terminal_remote_identities(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
) -> Result<CommandResponse, String> {
    let map = terminal_manager.remote_identities();
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::to_value(map).map_err(|e| e.to_string())?),
    })
}

/// What the remote tab `terminal_id` has observed about its session's
/// interactivity â€” the read receipt (`lastFrameReceived`), the last input
/// queued (`lastInputSent`) and the target's last answer to one
/// (`lastInputAcked`, `acksReceived`). Plan
/// `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`,
/// A1; the tab footer (`RemoteTabControls`) polls it.
///
/// Every timestamp is epoch ms on THIS machine's clock, so "Ns ago" never
/// compares clocks across devices. A tab whose pane has ended answers
/// `success: false` rather than a stale snapshot dressed as live.
#[tauri::command]
pub fn terminal_remote_interactivity(
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    remote_interactivity_response(terminal_manager.inner(), &terminal_id, |jti| {
        client().pane(jti)
    })
}

/// The grant jti a remote tab's pane presents RIGHT NOW.
///
/// The tab identity records the jti the tab was opened with, but the reattach
/// supervisor renews an expired grant and re-keys the client's routing table
/// under the new jti (plan
/// `2026-10-02-remote-tab-that-loses-its-relay-never-reattaches`, D2). The
/// manager-held pane carries the current one, so resolve through it and fall
/// back to the identity's only when the manager holds no pane.
fn current_grant_jti(
    terminal_manager: &TerminalManager,
    terminal_id: &str,
    identity: &RemoteTabIdentity,
) -> String {
    terminal_manager
        .remote_pane(terminal_id)
        .map(|pane| pane.grant_jti())
        .unwrap_or_else(|| identity.grant_jti.clone())
}

/// The body of [`terminal_remote_interactivity`], with the live-pane lookup
/// injected so it is testable without the process-wide client.
pub(crate) fn remote_interactivity_response(
    terminal_manager: &TerminalManager,
    terminal_id: &str,
    live_pane: impl Fn(&str) -> Option<Arc<crate::terminal::remote_pane_io::RemotePaneIo>>,
) -> Result<CommandResponse, String> {
    let Some(identity) = terminal_manager.remote_identity(terminal_id) else {
        return Err(format!(
            "remote_attach:not_remote: terminal {terminal_id} is not a remote tab"
        ));
    };
    let Some(pane) = live_pane(&current_grant_jti(terminal_manager, terminal_id, &identity)) else {
        return Ok(CommandResponse {
            success: false,
            message: Some("the remote pane behind this tab is closed".to_string()),
            data: None,
        });
    };
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(serde_json::to_value(pane.interactivity()).map_err(|e| e.to_string())?),
    })
}

/// Probe the interactivity of every not-fresh remote session on `device_id`
/// and report what was measured to coord (plan
/// `2026-09-20-remote-session-interactivity-is-a-query-and-both-halves-hold`,
/// A3). Mint â†’ probe-only attach (no tab) â†’ empty-range read probe â†’ a
/// zero-byte write probe only against a target known to acknowledge input â†’
/// honest detach â†’ report, one row at a time.
///
/// `trigger` is `fleet_view` (the Fleet view loading that device â€” also
/// stamps the device so the runner's scheduler keeps sweeping it for seven
/// days), `scheduler`, `manual` (an explicit request: bypasses the per-session
/// attempt memory), or absent (`unspecified`, which does not). Returns the per-row outcome
/// list plus the fleet flags the sweep read; `Err` names the door that failed
/// (`remote_interactivity_probe:<door>: â€¦`). Proxied for headless agents
/// (`mcp/tauri_proxy.rs`).
#[tauri::command]
pub async fn remote_interactivity_probe(
    app_handle: tauri::AppHandle,
    device_id: String,
    trigger: Option<String>,
) -> Result<Value, String> {
    super::remote_interactivity_probe::run_probe_command(
        &app_handle,
        &device_id,
        trigger.as_deref(),
    )
    .await
}

/// How long a history request waits for the target's ring range.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(15);

/// Phase 5 lazy scrollback: fetch the target ring bytes OLDER than what the
/// attach reply shipped, for the remote tab `terminal_id`.
///
/// The bytes are returned to the caller (`data` base64, `startOffset` /
/// `endOffset` in the TARGET's stream) and deliberately NOT spliced into the
/// local session's ring: that ring is offset-anchored to the bytes it has
/// already tee'd, and prepending would shift every live chunk's offset under
/// the frontend's gap detection. The pane instead resets and re-renders
/// history + its own ring in one pass. A tab without earlier history answers
/// `success: false` with the reason rather than an empty payload.
#[tauri::command]
pub async fn terminal_remote_history_load(
    app: tauri::AppHandle,
    terminal_manager: tauri::State<'_, Arc<TerminalManager>>,
    terminal_id: String,
) -> Result<CommandResponse, String> {
    let Some(identity) = terminal_manager.remote_identity(&terminal_id) else {
        return Err(format!(
            "remote_attach:not_remote: terminal {terminal_id} is not a remote tab"
        ));
    };
    let grant_jti = current_grant_jti(&terminal_manager, &terminal_id, &identity);
    let Some(pane) = client().pane(&grant_jti) else {
        return Err(format!(
            "remote_attach:pane_gone: the remote pane behind terminal {terminal_id} is closed"
        ));
    };
    let Some((from, to)) = pane.history_range() else {
        return Ok(CommandResponse {
            success: false,
            message: Some(
                "The attach already delivered everything the remote ring holds â€” there is no \
                 earlier output to load"
                    .to_string(),
            ),
            data: None,
        });
    };
    let reply = match client()
        .request_history(&pane, from, to, HISTORY_TIMEOUT)
        .await
    {
        Ok(reply) => reply,
        Err(mut e) => {
            if e.code == "timeout" {
                let source_relay = SourceRelay::sample(&app).await;
                e.message = explain_history_timeout(
                    &identity.device_id,
                    &source_relay,
                    HISTORY_TIMEOUT.as_secs(),
                );
            }
            return Err(e.to_string());
        }
    };
    let start = reply.ring.start_offset;
    let end = start.saturating_add(reply.ring.buffer.len() as u64);
    info!(
        terminal_id = %terminal_id,
        grant_jti = %grant_jti,
        requested_from = from,
        requested_to = to,
        got_from = start,
        got_to = end,
        "remote attach: earlier output loaded"
    );
    Ok(CommandResponse {
        success: true,
        message: None,
        data: Some(json!({
            "data": base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &reply.ring.buffer
            ),
            "startOffset": start,
            "endOffset": end,
            "requestedFrom": from,
            "requestedTo": to,
        })),
    })
}

/// Does coord place this session on the device the operator addressed?
///
/// **The authority for WHERE a session lives is coord's answer to the mint, not
/// the device id the caller carried.** `terminal_attach_remote` has always
/// refused a disagreement; the create-then-attach path called the same mint,
/// read the same field, and DISCARDED it â€” on the path where the session id
/// arrived over the untrusted relay (review finding 3). One predicate now, so
/// the two cannot drift again.
///
/// **Every arm fails CLOSED.** An unreported placement is not an agreement: the
/// question this predicate asks is *which session may this caller address*, and
/// device authentication answers *who is asking* â€” a different question, so it
/// is no justification for taking silence as a yes. Against a coord that omits
/// `target_device_id`, create-then-attach is exactly as unbound as it was
/// before the check existed, which is the whole defect (review round 2, finding
/// 5). Coord's `AttachGrantResponse.target_device_id` is a non-`Option` `Uuid`
/// today, so nothing reaches the permissive arm â€” and the field being
/// `Option<String>` here is only wire tolerance, not a supported coord that
/// omits it. An `asked` this device could not name is refused for the same
/// reason: nothing was claimed, so nothing is confirmed.
///
/// Both refusals surface as the caller's existing `target_mismatch`, which
/// names `<unreported>` when coord said nothing â€” so the operator sees the
/// unanswered question rather than a silent bind.
pub(crate) fn coord_places_session_on(asked: &str, coord_placed: Option<&str>) -> bool {
    let asked = asked.trim();
    if asked.is_empty() {
        return false;
    }
    match coord_placed.map(str::trim).filter(|p| !p.is_empty()) {
        None => false,
        Some(placed) => placed.eq_ignore_ascii_case(asked),
    }
}

#[cfg(test)]
mod relay_timeout_tests {
    use super::{explain_relay_timeout, AttachGrantResponse, SourceRelay, TargetRunner};

    const DEV: &str = "84c02292-32cb-4983-be85-d00f868b7003";

    /// A relay that is not connected refuses the attach at once as
    /// `relay_unavailable`, and a relay drop mid-wait settles it as
    /// `relay_disconnected` (`RemoteAttachClient::attach` /
    /// `on_relay_disconnected`), so with THIS runner's relay connected no
    /// timeout arm guesses a relay disconnect. (A relay whose outbound pump is
    /// held but whose registration keeps failing is the `SourceRelay::Down`
    /// case, covered by the tests below.)
    #[test]
    fn every_arm_names_the_target_device_and_never_guesses_a_relay_disconnect() {
        let supports = TargetRunner {
            state: "supports".into(),
            ..Default::default()
        };
        let unknown = TargetRunner {
            state: "unknown".into(),
            reason: Some("served-sha heartbeat is STALE".into()),
            required_sha: Some("f521e1012e1e".into()),
            served_sha: None,
            input_ack: None,
        };
        for tr in [None, Some(&supports), Some(&unknown)] {
            let m = explain_relay_timeout(
                "remote_terminal_attached",
                DEV,
                tr,
                &SourceRelay::Connected,
                20,
            );
            assert!(m.contains(DEV), "{m}");
            assert!(m.contains("20s"), "{m}");
            assert!(!m.contains("relay may be disconnected"), "{m}");
        }
    }

    /// The two replies whose timeout [`explain_relay_timeout`] explains â€”
    /// attach and create. History has its own explainer and its own test.
    const WHATS: [&str; 2] = ["remote_terminal_attached", "remote_terminal_created"];

    const REJECTED: &str = "registration rejected: code=1008, reason=Device token has expired";

    fn target_evidence() -> [Option<TargetRunner>; 3] {
        [
            None,
            Some(TargetRunner {
                state: "supports".into(),
                served_sha: Some("b74a09312aaa".into()),
                ..Default::default()
            }),
            Some(TargetRunner {
                state: "unknown".into(),
                reason: Some("served-sha heartbeat is STALE".into()),
                required_sha: Some("f521e1012e1e".into()),
                served_sha: None,
                input_ack: None,
            }),
        ]
    }

    /// S6 (plan `2026-09-25-runner-loses-its-relay-and-announces-it-under-a-false-cause-or-not-at-all`):
    /// when THIS runner's relay is down, the timeout names the local relay and
    /// its last error, and says nothing about the target being offline or
    /// wedged â€” whatever coord reported about the target.
    #[test]
    fn a_down_source_relay_names_the_local_relay_and_never_blames_the_target() {
        for what in WHATS {
            for tr in target_evidence() {
                let down = SourceRelay::Down {
                    last_error: Some(REJECTED.into()),
                };
                let m = explain_relay_timeout(what, DEV, tr.as_ref(), &down, 20);
                assert!(m.contains(what), "{m}");
                assert!(m.contains("20s"), "{m}");
                assert!(m.contains("THIS runner's own backend relay is down"), "{m}");
                assert!(m.contains(REJECTED), "{m}");
                assert!(!m.contains("offline"), "{m}");
                assert!(!m.contains("wedged"), "{m}");
                assert!(!m.contains("too old"), "{m}");
                assert!(!m.contains("older than"), "{m}");
            }
        }
    }

    #[test]
    fn a_down_source_relay_without_a_recorded_error_still_names_the_local_relay() {
        for what in WHATS {
            let down = SourceRelay::Down { last_error: None };
            let m = explain_relay_timeout(what, DEV, None, &down, 45);
            assert!(
                m.contains("THIS runner's own backend relay is down,"),
                "{m}"
            );
            assert!(!m.contains("last error"), "{m}");
            assert!(!m.contains("offline"), "{m}");
        }
    }

    /// The false-alarm twin: a CONNECTED source relay keeps today's
    /// target-based text and never claims the local relay is down.
    #[test]
    fn a_connected_source_relay_keeps_the_target_text_and_never_claims_a_local_outage() {
        for what in WHATS {
            for tr in target_evidence() {
                let m = explain_relay_timeout(what, DEV, tr.as_ref(), &SourceRelay::Connected, 20);
                assert!(m.contains(DEV), "{m}");
                assert!(!m.contains("relay is down"), "{m}");
                assert!(!m.contains("THIS runner"), "{m}");
                assert!(!m.contains("This runner's own relay"), "{m}");
                assert!(!m.contains("relay may be disconnected"), "{m}");
            }
        }
    }

    /// UNKNOWN keeps the target-based text but does not assert the local
    /// relay is fine â€” nor that it is down.
    #[test]
    fn an_unknown_source_relay_keeps_the_target_text_and_leaves_the_local_relay_open() {
        for what in WHATS {
            for tr in target_evidence() {
                let connected =
                    explain_relay_timeout(what, DEV, tr.as_ref(), &SourceRelay::Connected, 20);
                let m = explain_relay_timeout(what, DEV, tr.as_ref(), &SourceRelay::Unknown, 20);
                assert!(m.starts_with(&connected), "{m}");
                assert!(m.contains("could not be read"), "{m}");
                assert!(m.contains("not ruled out"), "{m}");
                assert!(!m.contains("relay is down"), "{m}");
            }
        }
    }

    /// No server mode installed means web integration is not running, so there
    /// is no relay at all: DOWN, as `web_integration_status_for` reads it.
    #[tokio::test]
    async fn no_server_mode_samples_as_down_integration_not_running() {
        assert_eq!(
            SourceRelay::of(None).await,
            SourceRelay::Down {
                last_error: Some(super::NO_SERVER_MODE.into())
            }
        );
    }

    /// The history explainer never claims coord was asked about the target â€”
    /// history mints no grant â€” and shares the source-relay framing.
    #[test]
    fn a_history_timeout_never_claims_coord_reported_on_the_target() {
        for relay in [
            SourceRelay::Connected,
            SourceRelay::Unknown,
            SourceRelay::Down {
                last_error: Some(REJECTED.into()),
            },
        ] {
            let m = super::explain_history_timeout(DEV, &relay, 15);
            assert!(m.contains("remote_terminal_buffer"), "{m}");
            assert!(m.contains(DEV) && m.contains("15s"), "{m}");
            assert!(!m.contains("Coord"), "{m}");
            match relay {
                SourceRelay::Down { .. } => {
                    assert!(m.contains("THIS runner's own backend relay is down"), "{m}");
                    assert!(!m.contains("offline"), "{m}");
                }
                SourceRelay::Unknown => assert!(m.contains("not ruled out"), "{m}"),
                SourceRelay::Connected => assert!(!m.contains("relay is down"), "{m}"),
            }
        }
    }

    /// The sample reads the same pair `web_integration_status_for` reports:
    /// `is_ws_connected()` and `registration_error()`.
    #[tokio::test]
    async fn a_server_mode_samples_connected_or_down_with_its_last_error() {
        use crate::server_mode::{ServerModeConfig, ServerModeState};
        let sm = ServerModeState::new(ServerModeConfig {
            web_backend_url: "https://example.invalid".into(),
            runner_token: String::new(),
        });
        sm.set_ws_connected(false);
        sm.set_registration_error(Some(REJECTED.into())).await;
        assert_eq!(
            SourceRelay::of(Some(&sm)).await,
            SourceRelay::Down {
                last_error: Some(REJECTED.into())
            }
        );
        sm.set_registration_error(Some("   ".into())).await;
        assert_eq!(
            SourceRelay::of(Some(&sm)).await,
            SourceRelay::Down { last_error: None }
        );
        sm.set_ws_connected(true);
        assert_eq!(SourceRelay::of(Some(&sm)).await, SourceRelay::Connected);
    }

    #[test]
    fn unknown_carries_coords_reason_and_the_required_build() {
        let tr = TargetRunner {
            state: "unknown".into(),
            reason: Some("served-sha heartbeat is STALE".into()),
            required_sha: Some("f521e1012e1e".into()),
            served_sha: None,
            input_ack: None,
        };
        let m = explain_relay_timeout(
            "remote_terminal_attached",
            DEV,
            Some(&tr),
            &SourceRelay::Connected,
            20,
        );
        assert!(m.contains("served-sha heartbeat is STALE"), "{m}");
        assert!(m.contains("f521e1012e1e"), "{m}");
        assert!(!m.contains("last reported serving"), "{m}");
    }

    /// Coord's structured `served_sha` reaches the message on both arms, so
    /// the operator can name the target's build without asking coord again.
    #[test]
    fn the_observed_served_sha_is_named_when_coord_carries_it() {
        let unknown = TargetRunner {
            state: "unknown".into(),
            reason: Some("served-sha heartbeat is STALE".into()),
            required_sha: Some("f521e1012e1e".into()),
            served_sha: Some("3472fc6a1c58".into()),
            input_ack: None,
        };
        let m = explain_relay_timeout(
            "remote_terminal_attached",
            DEV,
            Some(&unknown),
            &SourceRelay::Connected,
            20,
        );
        assert!(m.contains("last reported serving 3472fc6a1c58"), "{m}");
        let supports = TargetRunner {
            state: "supports".into(),
            served_sha: Some("b74a09312aaa".into()),
            ..Default::default()
        };
        let m = explain_relay_timeout(
            "remote_terminal_created",
            DEV,
            Some(&supports),
            &SourceRelay::Connected,
            45,
        );
        assert!(m.contains("build (b74a09312aaa) that carries"), "{m}");
        assert!(m.contains("wedged or offline"), "{m}");
    }

    #[test]
    fn supports_points_away_from_the_build() {
        let tr = TargetRunner {
            state: "supports".into(),
            ..Default::default()
        };
        let m = explain_relay_timeout(
            "remote_terminal_created",
            DEV,
            Some(&tr),
            &SourceRelay::Connected,
            45,
        );
        assert!(m.contains("wedged or offline"), "{m}");
        assert!(!m.contains("older"), "{m}");
    }

    #[test]
    fn a_mint_refusal_leads_with_coords_hint_and_keeps_the_picker_shape() {
        let body = r#"{"error":"target_runner_predates_remote_attach","target_device_id":"84c02292-32cb-4983-be85-d00f868b7003","served_sha":"3472fc6a1c58","required_sha":"f521e1012e1e3f84e1dd62ec90dbc3d274f322b0","hint":"The target device 84c02292 is serving qontinui-runner 3472fc6a1c58, which predates remote attach."}"#;
        let m = super::format_mint_refusal(409, body, "https://coord/x");
        assert_eq!(
            m,
            "remote_attach:target_runner_predates_remote_attach: The target device 84c02292 is \
             serving qontinui-runner 3472fc6a1c58, which predates remote attach. (coord answered \
             409 for POST https://coord/x)"
        );
        // The existing reason arm is unchanged.
        assert_eq!(
            super::format_mint_refusal(
                403,
                r#"{"error":"attach_forbidden","reason":"preference_off"}"#,
                "u"
            ),
            "remote_attach:attach_forbidden:preference_off: (coord answered 403 for POST u)"
        );
        // A reason the picker's `[a-z_]+` cannot lift is not folded into the code.
        assert_eq!(
            super::format_mint_refusal(409, r#"{"error":"x","reason":"sha-3472fc6a"}"#, "u"),
            "remote_attach:x: (reason: sha-3472fc6a; coord answered 409 for POST u)"
        );
        // A non-JSON body still yields a typed code.
        assert!(super::format_mint_refusal(502, "<html>", "u")
            .starts_with("remote_attach:coord_error: "));
    }

    #[test]
    fn the_mint_response_tolerates_a_coord_without_the_block_and_reads_it_when_present() {
        let old: AttachGrantResponse =
            serde_json::from_str(r#"{"grant":"g","grant_jti":"j"}"#).unwrap();
        assert!(old.target_runner.is_none());
        let new: AttachGrantResponse = serde_json::from_str(
            r#"{"grant":"g","grant_jti":"j","target_runner":{"state":"unknown","required_sha":"abc","reason":"why"}}"#,
        )
        .unwrap();
        let tr = new.target_runner.unwrap();
        assert_eq!(tr.state, "unknown");
        assert_eq!(tr.reason.as_deref(), Some("why"));
        assert!(tr.served_sha.is_none());
        let with_sha: AttachGrantResponse = serde_json::from_str(
            r#"{"grant":"g","grant_jti":"j","target_runner":{"state":"supports","served_sha":"def","required_sha":"abc"}}"#,
        )
        .unwrap();
        assert_eq!(
            with_sha.target_runner.unwrap().served_sha.as_deref(),
            Some("def")
        );
    }
}

#[cfg(test)]
mod preference_mirror_tests {
    use super::{json, mirror_attach_preference_logged, Value};

    /// Coord keeps the preference it has while `settings.json` cannot be read,
    /// and gets the saved one once it can.
    #[tokio::test]
    async fn coord_is_sent_no_preference_while_settings_are_unreadable() {
        let amb = crate::test_env::isolated_ambient();
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let app = axum::Router::new().route(
            "/coord/devices/me/attach-preference",
            axum::routing::put(move |axum::Json(body): axum::Json<Value>| async move {
                sent.send(body).unwrap();
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let cut = r#"{"remote_attach":{"accept_remote_attach":"off"}"#;
        amb.write_settings_json(cut);
        mirror_attach_preference_logged(base.clone()).await;
        assert!(received.try_recv().is_err(), "nothing is sent");

        amb.write_settings_json(&format!("{cut}}}"));
        mirror_attach_preference_logged(base).await;
        assert_eq!(
            received.try_recv().unwrap(),
            json!({"accept_remote_attach": "off"})
        );
    }
}

#[cfg(test)]
mod placement_tests {
    use super::coord_places_session_on;

    /// Review finding 3. The scenario: the operator clicks New terminal on B, a
    /// relay rewrites `coord_session_id` on `remote_terminal_created` to a
    /// session living on C, and the source mints an attach grant for C's
    /// session while labelling the tab B â€” so the operator types into C's live
    /// agent session. Coord's placement is the only thing that catches it, and
    /// the create path was throwing it away.
    #[test]
    fn a_session_coord_places_elsewhere_is_refused() {
        assert!(!coord_places_session_on("device-b", Some("device-c")));
        assert!(!coord_places_session_on("  device-b  ", Some("device-c")));
    }

    /// Hex case is not identity.
    #[test]
    fn the_matching_case_is_case_insensitive_and_trimmed() {
        assert!(coord_places_session_on("DEVICE-B", Some("device-b")));
        assert!(coord_places_session_on("device-b", Some("  DEVICE-B ")));
    }

    /// Review round 2, finding 5. An unanswered question is not a yes.
    ///
    /// The permissive arm was justified as "safe because the mint is
    /// device-authenticated" â€” but device auth establishes WHO is asking, not
    /// WHICH session they may address. Against a coord that omits the field,
    /// create-then-attach was exactly as unbound as before the check.
    #[test]
    fn an_unreported_placement_is_refused() {
        assert!(!coord_places_session_on("device-b", None));
        assert!(!coord_places_session_on("device-b", Some("")));
        assert!(!coord_places_session_on("device-b", Some("   ")));
        // â€¦and a caller that named no device confirms nothing either.
        assert!(!coord_places_session_on("", Some("device-c")));
        assert!(!coord_places_session_on("   ", Some("device-c")));
        assert!(!coord_places_session_on("", None));
    }
}

#[cfg(test)]
mod remote_close_tests {
    use super::{
        probe_remote_close, render_remote_close, stable_pump, DetachOutcome, RemoteTabIdentity,
    };
    use crate::terminal::TerminalManager;
    use serde_json::Value;

    fn identity() -> RemoteTabIdentity {
        RemoteTabIdentity {
            device_id: "c79a07d5-0000-0000-0000-000000000000".into(),
            device_label: "spaceship".into(),
            session_id: "11111111-2222-3333-4444-555555555555".into(),
            remote_terminal_id: "490212f5-aaaa-bbbb-cccc-dddddddddddd".into(),
            grant_jti: "01a0905e".into(),
            history_available: false,
            tenant: None,
            last_reattach: None,
        }
    }

    fn every_case() -> Vec<(Option<DetachOutcome>, Option<bool>)> {
        let outcomes = [
            Some(DetachOutcome::Queued),
            Some(DetachOutcome::Failed("backlog is full".into())),
            Some(DetachOutcome::NotAttempted),
            None,
        ];
        let pumps = [Some(true), Some(false), None];
        outcomes
            .iter()
            .flat_map(|o| pumps.iter().map(move |p| (o.clone(), *p)))
            .collect()
    }

    /// Plan 2026-09-16 Phase 1, R2/R3: every outcome Ã— pump state names the
    /// outcome it actually got, never claims a release, and never leaks the
    /// grant jti (`RemoteTabIdentity` withholds it from the frontend too).
    #[test]
    fn no_remote_close_message_claims_a_release_or_leaks_the_grant() {
        for (outcome, pump) in every_case() {
            let r = render_remote_close(&identity(), outcome.clone(), pump);
            let text = r.remote_detach.to_string() + &r.message;
            assert!(
                !r.message.to_lowercase().contains("released"),
                "{outcome:?}/{pump:?} reads as released: {}",
                r.message
            );
            assert!(!text.contains("01a0905e"), "grant jti leaked: {text}");
            assert!(r.message.contains("spaceship"), "{}", r.message);
            assert_eq!(
                r.remote_detach["targetDeviceId"],
                "c79a07d5-0000-0000-0000-000000000000"
            );
            assert_eq!(
                r.remote_detach["remoteTerminalId"],
                "490212f5-aaaa-bbbb-cccc-dddddddddddd"
            );
            match pump {
                Some(b) => assert_eq!(r.remote_detach["relayPumpAttached"], b),
                None => assert_eq!(r.remote_detach["relayPumpAttached"], Value::Null),
            }
        }
    }

    #[test]
    fn remote_close_reports_each_detach_outcome() {
        let id = identity();

        let r = render_remote_close(&id, Some(DetachOutcome::Queued), Some(true));
        assert_eq!(r.remote_detach["outcome"], "queued");
        assert!(r.message.contains("live relay connection"), "{}", r.message);

        let r = render_remote_close(&id, Some(DetachOutcome::Queued), Some(false));
        assert_eq!(r.remote_detach["outcome"], "queued");
        assert!(
            r.message.contains("discarded on reconnect"),
            "{}",
            r.message
        );

        let r = render_remote_close(&id, Some(DetachOutcome::Queued), None);
        assert_eq!(r.remote_detach["outcome"], "queued");
        assert!(r.message.contains("connection changed"), "{}", r.message);

        let failed = Some(DetachOutcome::Failed("backlog is full".into()));
        let r = render_remote_close(&id, failed.clone(), Some(true));
        assert_eq!(r.remote_detach["outcome"], "failed");
        assert_eq!(r.remote_detach["error"], "backlog is full");
        assert!(r.message.contains("could not be queued (backlog is full)"));
        assert!(r.message.contains("keeps the binding"), "{}", r.message);

        // With no connection draining the queue, a failed queue must not
        // claim the relay still holds the binding "until the connection
        // drops" â€” that connection is already gone.
        let r = render_remote_close(&id, failed, Some(false));
        assert_eq!(r.remote_detach["outcome"], "failed");
        assert!(!r.message.contains("keeps the binding"), "{}", r.message);
        assert!(
            r.message.contains("not observed from here"),
            "{}",
            r.message
        );

        let r = render_remote_close(&id, Some(DetachOutcome::NotAttempted), Some(true));
        assert_eq!(r.remote_detach["outcome"], "not_attempted");
        assert_eq!(r.remote_detach["error"], Value::Null);

        let r = render_remote_close(&id, None, Some(true));
        assert_eq!(r.remote_detach["outcome"], "unknown");
        assert!(r.message.contains("unknown"), "{}", r.message);
    }

    /// A reconnect during the close â€” either half of the pump reading moving
    /// â€” makes the pump state unknown rather than whichever end was read.
    #[test]
    fn a_pump_that_changed_during_the_close_is_unknown() {
        assert_eq!(stable_pump((true, 3), (true, 3)), Some(true));
        assert_eq!(stable_pump((false, 3), (false, 3)), Some(false));
        assert_eq!(stable_pump((false, 3), (true, 4)), None);
        assert_eq!(stable_pump((true, 3), (true, 4)), None);
        assert_eq!(stable_pump((true, 3), (false, 3)), None);
    }

    /// Review round 2, nit B: a DEAD tab's pane is gone from the attach
    /// client's routing table (it is dropped on `remote_terminal_exit`), but
    /// the manager still holds it â€” the probe must read the manager's copy
    /// and report the detach the close queued, not "unknown".
    #[test]
    fn a_dead_tab_still_reports_the_detach_its_close_queued() {
        use crate::terminal::pane_io::PaneIo;
        use crate::terminal::remote_pane_io::tests::RecordingSink;
        use crate::terminal::remote_pane_io::{AttachedRing, RemoteFrameSink, RemotePaneIo};
        use std::sync::Arc;
        use std::time::Duration;

        let tm = TerminalManager::new();
        let mut id = identity();
        id.grant_jti = "jti-never-registered-with-the-client".into();
        tm.set_remote_identity("local-tab-1", id);
        let sink = Arc::new(RecordingSink::default());
        let dyn_sink: Arc<dyn RemoteFrameSink> = sink.clone();
        let pane = Arc::new(RemotePaneIo::new(
            "jti-never-registered-with-the-client",
            "490212f5-aaaa-bbbb-cccc-dddddddddddd",
            "grant.jwt",
            dyn_sink,
            80,
            24,
            AttachedRing::default(),
        ));
        tm.set_remote_pane("local-tab-1", pane.clone());

        let probe = probe_remote_close(&tm, "local-tab-1").expect("a remote tab");
        pane.kill(Duration::from_millis(10)).unwrap();
        let report = probe.report();
        assert_eq!(
            report.remote_detach["outcome"], "queued",
            "{}",
            report.message
        );
        assert_eq!(sink.frames().len(), 1);
    }

    /// A local tab has no remote identity, so both close doors keep their
    /// unchanged response.
    #[test]
    fn a_local_tab_yields_no_remote_close_probe() {
        let tm = TerminalManager::new();
        assert!(probe_remote_close(&tm, "not-a-remote-tab").is_none());
    }
}

#[cfg(test)]
mod represent_tests {
    use super::{
        present_grant_until_target_records_it, AttachError, AttachWaitObserver, AttachedReply,
        GrantPresenter, GRANT_LEARN_WINDOW, GRANT_REPRESENT_INTERVAL,
    };
    use crate::mcp::remote_terminal::ATTACH_TIMEOUT;
    use crate::terminal::remote_pane_io::AttachedRing;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;

    fn unknown() -> AttachError {
        AttachError {
            code: "attach_grant_unknown".into(),
            message: "no live attach grant with that jti on this device".into(),
        }
    }

    fn reply(jti: &str) -> AttachedReply {
        AttachedReply {
            grant_jti: jti.into(),
            terminal_id: "remote-term".into(),
            ring: AttachedRing::default(),
        }
    }

    /// A presenter that answers from a script and records every grant string it
    /// was handed â€” which is what proves the SAME grant is re-presented.
    struct Scripted {
        replies: Mutex<VecDeque<Result<AttachedReply, AttachError>>>,
        presented: Mutex<Vec<String>>,
    }

    impl Scripted {
        fn new(replies: Vec<Result<AttachedReply, AttachError>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                presented: Mutex::new(Vec::new()),
            }
        }
        fn presented(&self) -> Vec<String> {
            self.presented.lock().unwrap().clone()
        }
    }

    impl GrantPresenter for Scripted {
        fn present<'a>(
            &'a self,
            grant: &'a str,
            _cols: u16,
            _rows: u16,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AttachedReply, AttachError>> + Send + 'a>,
        > {
            self.presented.lock().unwrap().push(grant.to_string());
            let next = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(unknown()));
            Box::pin(async move { next })
        }
    }

    #[derive(Default)]
    struct Recorder {
        waits: Mutex<Vec<u32>>,
    }

    impl AttachWaitObserver for Recorder {
        fn waiting(&self, attempt: u32, _elapsed: Duration, _window: Duration) {
            self.waits.lock().unwrap().push(attempt);
        }
    }

    /// **The regression the picker's retry button could not fix.** A target
    /// that has not read coord's list yet answers `attach_grant_unknown`; the
    /// source must present the VERY SAME grant again rather than mint a fresh
    /// jti, because the target's catch-up poll can only ever record jtis coord
    /// published before the tick. Without the re-present this returns the first
    /// refusal and the attach fails permanently.
    #[tokio::test(start_paused = true)]
    async fn the_same_grant_is_re_presented_until_the_target_records_it() {
        let presenter = Scripted::new(vec![
            Err(unknown()),
            Err(unknown()),
            Err(unknown()),
            Ok(reply("jti-1")),
        ]);
        let recorder = Recorder::default();
        let started = tokio::time::Instant::now();
        let got = present_grant_until_target_records_it(
            &presenter,
            "grant.jwt.SAME",
            120,
            40,
            GRANT_LEARN_WINDOW,
            GRANT_REPRESENT_INTERVAL,
            &recorder,
        )
        .await
        .expect("the target recorded the grant on its next poll");

        assert_eq!(got.grant_jti, "jti-1");
        let presented = presenter.presented();
        assert_eq!(presented.len(), 4, "every refusal must be re-presented");
        assert!(
            presented.iter().all(|g| g == "grant.jwt.SAME"),
            "a fresh grant per attempt is the defect, not the fix: {presented:?}"
        );
        // The operator saw a waiting state for each wait, not a frozen button.
        assert_eq!(*recorder.waits.lock().unwrap(), vec![1, 2, 3]);
        assert_eq!(
            tokio::time::Instant::now() - started,
            GRANT_REPRESENT_INTERVAL * 3
        );
    }

    /// A settled no is answered at once. Making the operator wait out the whole
    /// window for a verdict that is already final would be its own defect, so
    /// every refusal but `attach_grant_unknown` returns on the first attempt â€”
    /// including the `timeout` that means the target said nothing at all.
    #[tokio::test(start_paused = true)]
    async fn a_settled_refusal_aborts_without_waiting_out_the_window() {
        for code in [
            "attach_grant_expired",
            "attach_grant_wrong_source",
            "attach_terminal_mismatch",
            "remote_attach_disabled",
            "session_not_local",
            "relay_unavailable",
            "relay_disconnected",
            "timeout",
        ] {
            let presenter = Scripted::new(vec![Err(AttachError {
                code: code.into(),
                message: "settled".into(),
            })]);
            let recorder = Recorder::default();
            let started = tokio::time::Instant::now();
            let err = present_grant_until_target_records_it(
                &presenter,
                "grant.jwt.SAME",
                120,
                40,
                GRANT_LEARN_WINDOW,
                GRANT_REPRESENT_INTERVAL,
                &recorder,
            )
            .await
            .expect_err("a settled refusal");

            assert_eq!(err.code, code);
            assert_eq!(err.message, "settled", "{code} must be returned verbatim");
            assert_eq!(presenter.presented().len(), 1, "{code} was re-presented");
            assert!(
                recorder.waits.lock().unwrap().is_empty(),
                "{code} must not raise a waiting state"
            );
            assert_eq!(
                tokio::time::Instant::now() - started,
                Duration::ZERO,
                "{code} must not spend the window"
            );
        }
    }

    /// The window bounds the wait, and the failure says what was tried instead
    /// of repeating the bare refusal a single attempt would have given.
    #[tokio::test(start_paused = true)]
    async fn the_window_bounds_the_wait_and_the_failure_names_what_was_tried() {
        let presenter = Scripted::new(Vec::new()); // every attempt: grant unknown
        let recorder = Recorder::default();
        let started = tokio::time::Instant::now();
        let err = present_grant_until_target_records_it(
            &presenter,
            "grant.jwt.SAME",
            120,
            40,
            GRANT_LEARN_WINDOW,
            GRANT_REPRESENT_INTERVAL,
            &recorder,
        )
        .await
        .expect_err("the target never recorded it");

        assert_eq!(err.code, "attach_grant_unknown");
        assert!(err.message.contains("SAME grant"), "{}", err.message);
        assert!(err.message.contains("80s"), "{}", err.message);
        let waited = tokio::time::Instant::now() - started;
        assert!(
            waited < GRANT_LEARN_WINDOW && waited >= GRANT_LEARN_WINDOW - GRANT_REPRESENT_INTERVAL,
            "the schedule must fill the window without overrunning it: {waited:?}"
        );
        assert!(presenter.presented().len() >= 2);
    }

    /// The window has to cover a whole catch-up tick of a target whose build
    /// predates the shortened poll (60 s), plus margin â€” and stay inside the
    /// ~70â€“90 s band a human will sit through. Each presentation carries its
    /// own `ATTACH_TIMEOUT`, which is a per-attempt bound, not this one.
    #[test]
    fn the_window_covers_a_pre_change_targets_whole_poll_tick() {
        assert!(GRANT_LEARN_WINDOW >= Duration::from_secs(70));
        assert!(GRANT_LEARN_WINDOW <= Duration::from_secs(90));
        assert!(GRANT_LEARN_WINDOW > Duration::from_secs(60));
        assert!(GRANT_REPRESENT_INTERVAL < ATTACH_TIMEOUT);
        assert!(
            GRANT_LEARN_WINDOW > crate::session::attach::POLL_INTERVAL,
            "the window must cover at least one tick of a target that polls as this one does"
        );
    }
}

#[cfg(test)]
mod interactivity_command_tests {
    use super::remote_interactivity_response;
    use crate::terminal::remote_pane_io::tests::RecordingSink;
    use crate::terminal::remote_pane_io::{AttachedRing, RemoteFrameSink, RemotePaneIo};
    use crate::terminal::types::RemoteTabIdentity;
    use crate::terminal::TerminalManager;
    use std::sync::Arc;

    fn identity() -> RemoteTabIdentity {
        RemoteTabIdentity {
            device_id: "device-1".into(),
            device_label: "spaceship".into(),
            session_id: "session-1".into(),
            remote_terminal_id: "rt-1".into(),
            grant_jti: "jti-1".into(),
            history_available: false,
            tenant: None,
            last_reattach: None,
        }
    }

    #[test]
    fn a_local_tab_is_refused_as_not_remote() {
        let tm = TerminalManager::new();
        let err = remote_interactivity_response(&tm, "local-1", |_| None).unwrap_err();
        assert!(err.starts_with("remote_attach:not_remote"), "{err}");
    }

    #[test]
    fn a_closed_pane_answers_success_false_not_a_stale_snapshot() {
        let tm = TerminalManager::new();
        tm.set_remote_identity("tab-1", identity());
        let r = remote_interactivity_response(&tm, "tab-1", |_| None).unwrap();
        assert!(!r.success);
        assert!(r.data.is_none());
    }

    #[test]
    fn a_live_pane_serves_its_camel_case_snapshot() {
        let tm = TerminalManager::new();
        tm.set_remote_identity("tab-1", identity());
        let sink: Arc<dyn RemoteFrameSink> = Arc::new(RecordingSink::default());
        let pane = Arc::new(RemotePaneIo::new(
            "jti-1",
            "rt-1",
            "g",
            sink,
            80,
            24,
            AttachedRing::default(),
        ));
        let r = remote_interactivity_response(&tm, "tab-1", |jti| {
            (jti == "jti-1").then(|| pane.clone())
        })
        .unwrap();
        assert!(r.success);
        let d = r.data.unwrap();
        for key in [
            "attachedAtMs",
            "lastInputSent",
            "lastInputAcked",
            "lastProbeAcked",
            "acksReceived",
            "acksSinceAttach",
            "lastProbeSent",
            "lastFrameReceived",
        ] {
            assert!(d.get(key).is_some(), "missing {key} in {d}");
        }
    }

    /// Plan 2026-10-02, review round 2: a renewal coord now places on another
    /// device (or does not place at all) is refused; the same device passes.
    #[test]
    fn a_renewal_placed_on_another_device_is_refused() {
        use super::renewal_placement_refusal;
        assert_eq!(
            renewal_placement_refusal("s", Some("dev-a"), Some("DEV-A")),
            None
        );
        let moved = renewal_placement_refusal("s", Some("dev-a"), Some("dev-b")).unwrap();
        assert!(
            moved.starts_with("remote_attach:target_mismatch"),
            "{moved}"
        );
        assert!(
            moved.contains("dev-b") && moved.contains("dev-a"),
            "{moved}"
        );
        assert!(renewal_placement_refusal("s", Some("dev-a"), None).is_some());
        assert_eq!(renewal_placement_refusal("s", None, Some("dev-b")), None);
    }

    /// Plan 2026-10-02 (vet): after the reattach supervisor renews the grant,
    /// the routing table knows the pane only by the NEW jti while the tab
    /// identity still names the old one. The lookup must follow the pane, or a
    /// live, renewed tab reports itself closed.
    #[test]
    fn a_renewed_pane_is_found_by_its_current_jti() {
        let tm = TerminalManager::new();
        tm.set_remote_identity("tab-1", identity());
        let sink: Arc<dyn RemoteFrameSink> = Arc::new(RecordingSink::default());
        let pane = Arc::new(RemotePaneIo::new(
            "jti-1",
            "rt-1",
            "g",
            sink,
            80,
            24,
            AttachedRing::default(),
        ));
        tm.set_remote_pane("tab-1", pane.clone());
        pane.set_grant("jti-2", "g2", None);
        let r = remote_interactivity_response(&tm, "tab-1", |jti| {
            (jti == "jti-2").then(|| pane.clone())
        })
        .unwrap();
        assert!(r.success, "a renewed pane was reported closed");
    }
}
