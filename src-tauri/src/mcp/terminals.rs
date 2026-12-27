//! Terminal session HTTP + WebSocket handlers for MCP API
//!
//! Provides HTTP handlers for terminal CRUD and a WebSocket endpoint
//! for bidirectional terminal I/O (output streaming + input/resize).

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Json},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tauri::Manager;
use tracing::{debug, error, info, warn};

use crate::mcp::types::{api_error, api_error_detailed, ApiResponse, ApiState};
use crate::session::session_lifecycle_store::{SessionLifecycleStore, TerminalSessionRecord};
use crate::terminal::types::TerminalInfo;
use crate::terminal::{strip_ansi, TerminalManager};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ============================================================================
// Request Types
// ============================================================================

/// Request body for creating a new terminal session.
///
/// **Every multi-word field accepts BOTH `camelCase` and `snake_case`.** The
/// struct is `rename_all = "camelCase"`, so before the aliases below a body of
/// `{"working_dir": "C:/qontinui-root"}` deserialized to `None` — the field was
/// dropped in silence and the PTY landed in the default project directory, with
/// a 200 and a `workingDir` the caller never asked for (D6 of
/// `plans/2026-08-19-session-info-dropdown-mount-gaps-remediation.md`,
/// reproduced against a live runner: `workingDir` honoured, `working_dir`
/// ignored). Serde's default for an unknown field is to skip it, so the only
/// two honest options were "reject it" or "understand it"; scripts and MCP
/// callers reach for the snake_case spelling because that is what the Rust
/// field and every log line are called, so the aliases make them right rather
/// than making them fail.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTerminalRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, alias = "working_dir")]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub rows: Option<u16>,
    /// Which terminal page this session belongs to. Absent means AUTOMATIC
    /// placement, not `"default"`: the page-capacity rule
    /// (`terminal::page_placement::pick_page_for_new_session`) picks `default`
    /// while it has room, then the emptiest page under the ceiling, else a
    /// freshly minted page. Send `"default"` to pin the session there. The
    /// response's `pageId` is the page actually chosen.
    #[serde(default, alias = "page_id")]
    pub page_id: Option<String>,
    /// Optional command to execute immediately after shell initialization.
    #[serde(default, alias = "initial_command")]
    pub initial_command: Option<String>,
    /// Phase 2 round 2 of `plans/2026-05-28-isolate-session-edit-work-in-worktrees.md`.
    /// When `Some(repo_slug)` AND `QONTINUI_AGENT_WORKTREE_MODE` is on,
    /// allocate an isolated worktree for that repo and use it as the
    /// PTY cwd instead of `working_dir`. Mirrors the `intent_repo`
    /// argument on the `terminal_create` Tauri command + HTTP-SDK proxy.
    #[serde(default, alias = "intent_repo")]
    pub intent_repo: Option<String>,
    /// Stable session id of the agent creating this terminal. Folded into
    /// the isolated-worktree claim's owner token so two different agent
    /// sessions on one machine are distinct holders. None for
    /// interactive/UI-created terminals (no session to attribute).
    #[serde(default, alias = "agent_session_id")]
    pub agent_session_id: Option<uuid::Uuid>,
    /// Optional per-request Claude account override — a friendly name
    /// (`"hotmail"`, matching `derive_account_name`) OR a full roster
    /// `config_dir` path. When set, `CLAUDE_CONFIG_DIR` is pre-seeded into
    /// the PTY env so a bare `claude` in the terminal is pinned to that
    /// (validated) account without a shell launcher. Omitting it leaves the
    /// PTY env untouched (existing behaviour).
    #[serde(default)]
    pub account: Option<String>,
    /// Optional tenant to spawn this session for — the same contract as the
    /// `terminal_create` Tauri command's `tenant_id`: absent/blank keeps the
    /// machine default, a malformed uuid is a 400, and a tenant this runner
    /// holds no coord credential for is refused (plan
    /// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`).
    /// `tenant` is `POST /coord-mcp/provision-session`'s spelling of the same
    /// selector; this struct drops unknown keys, so without the alias it would
    /// silently spawn on the machine default.
    #[serde(default, alias = "tenant_id", alias = "tenant")]
    pub tenant_id: Option<String>,
    /// Repos the session will EDIT beside `intentRepo` (bare or `owner/name`),
    /// taken off the sibling-store cargo override so its edits reach its build
    /// (plan
    /// `2026-10-10-a-session-cannot-declare-the-sibling-it-will-edit-so-the-store-override-hides-its-edits`).
    /// Each is validated before any allocate — a bad name, one with no checkout
    /// on this device, or a non-empty list with no `intentRepo` is a 400
    /// `invalid_edit_sibling`.
    #[serde(default, alias = "edit_siblings")]
    pub edit_siblings: Vec<String>,
}

/// Request body for writing data to a terminal.
#[derive(Debug, Deserialize)]
pub struct WriteTerminalRequest {
    /// Base64-encoded bytes to write to terminal stdin.
    pub data: String,
}

/// Request body for resizing a terminal.
#[derive(Debug, Deserialize)]
pub struct ResizeTerminalRequest {
    pub cols: u16,
    pub rows: u16,
}

/// Request body for moving a terminal onto a different page
/// (`POST /terminals/{id}/move`). The wire field is `pageId` (camelCase).
/// `page_id` is required in practice — a missing/empty value returns 400.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveTerminalRequest {
    /// Aliased for the same reason as `CreateTerminalRequest` — see its doc
    /// comment. Same struct-level `camelCase` rename, same silent drop.
    #[serde(default, alias = "page_id")]
    pub page_id: Option<String>,
}

// ============================================================================
// Response Types — GET /terminal-pages
// ============================================================================

/// One terminal's membership entry within a page group.
///
/// `title` is the session's display (spawn-time) title. The conversation's
/// identity rides beside it (plan
/// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`,
/// Phase 4 / D3): `conversationLabel` is the pane's primary label
/// (`<name> · <id8>`, `(unnamed) · <id8>`, or `no conversation bound` for a
/// pane with no bound conversation), composed by
/// [`crate::session::pane_label::conversation_label`]. `activityTitle` is the
/// child's OSC-0/2 current-activity title, a secondary line that never
/// replaces the identity.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TerminalPageEntry {
    pub id: String,
    pub title: String,
    pub is_alive: bool,
    /// The conversation id bound to this pane's CONFIRMED open lifecycle
    /// record (the ranked one, as `sessionIdsByTerminal` binds it). Omitted
    /// when no conversation is bound (a plain shell, whose only row is the
    /// spawn-time provisional one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_session_id: Option<String>,
    /// The conversation's name (the record's live-registry name, else its
    /// title). Omitted when unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_name: Option<String>,
    /// The pane's primary label. Always present.
    pub conversation_label: String,
    /// The child's current-activity (OSC-0/2) title. Omitted until one is
    /// emitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_title: Option<String>,
}

impl TerminalPageEntry {
    /// Build one entry from a live terminal, its open lifecycle record (if
    /// any) and its activity title (if any).
    pub fn from_parts(
        info: &TerminalInfo,
        record: Option<&TerminalSessionRecord>,
        activity_title: Option<&str>,
    ) -> Self {
        let identity = crate::session::pane_label::identity_of_record(record);
        Self {
            id: info.id.clone(),
            title: info.title.clone(),
            is_alive: info.is_alive,
            claude_session_id: identity.claude_session_id,
            conversation_name: identity.conversation_name,
            conversation_label: identity.conversation_label,
            activity_title: crate::session::pane_label::clean_activity_title(activity_title),
        }
    }
}

/// Pure: group live terminals into pages, each entry carrying its
/// conversation identity and activity title, then lay the pages out by the
/// webview's registered labels ([`terminal_pages_response`]).
/// `records_by_terminal` holds each terminal's CONFIRMED open lifecycle
/// record ([`confirmed_records_by_terminal`]); `activity_by_terminal` holds
/// [`TerminalManager::activity_titles`].
pub fn group_terminal_pages(
    terminals: Vec<TerminalInfo>,
    records_by_terminal: &HashMap<String, TerminalSessionRecord>,
    activity_by_terminal: &HashMap<String, String>,
    labels: &crate::terminal::layout::PageLabels,
) -> TerminalPagesResponse {
    let mut grouped: BTreeMap<String, Vec<TerminalPageEntry>> = BTreeMap::new();
    for info in terminals {
        let entry = TerminalPageEntry::from_parts(
            &info,
            records_by_terminal.get(&info.id),
            activity_by_terminal.get(&info.id).map(String::as_str),
        );
        grouped.entry(info.page_id.clone()).or_default().push(entry);
    }
    terminal_pages_response(grouped, labels)
}

/// Each terminal's CONFIRMED open lifecycle record, keyed by terminal id —
/// the row [`SessionLifecycleStore::find_confirmed_open_by_terminal`] returns,
/// which is the row `terminal_list`'s `sessionIdsByTerminal` binds to the tab
/// (through [`crate::terminal::layout::join_terminals`]). So the HTTP surface
/// and the webview name the same conversation for a pane:
///
/// - a terminal carrying several open rows (a pane whose operator ran
///   `/resume` keeps its original confirmed row open beside the resumed one)
///   maps to the RANKED row, never to whichever one a `HashMap` collection
///   happened to keep last;
/// - a terminal whose only open row is the spawn-time identity seam's
///   provisional one (every plain shell has one) maps to nothing, so its entry
///   omits `claudeSessionId` and reads `no conversation bound`.
///
/// Empty when the store is not managed (`store` is `None`).
fn confirmed_records_by_terminal(
    store: Option<&SessionLifecycleStore>,
    terminals: &[TerminalInfo],
) -> HashMap<String, TerminalSessionRecord> {
    store
        .map(|s| s.confirmed_open_by_terminals(terminals.iter().map(|t| t.id.as_str())))
        .unwrap_or_default()
}

/// A page and the live terminals parked on it, with the tab label and
/// left-to-right position the runner's webview registered for it.
///
/// Labels and order are webview state. The webview registers its whole page
/// list with this backend through the `terminal_pages_register` Tauri command
/// (`commands::terminal_pages`, plan
/// `2026-11-08-save-per-tab-runner-session-lists-on-sessions-page-kept-14-days`)
/// whenever the list changes; both fields are read from that registration
/// (`terminal::layout::page_labels`). Neither is ever guessed: a page the
/// webview did not register serves `label: null, order: null`, and so does
/// every page until the webview's first registration of this process
/// (`labelsRegistered: false` on [`TerminalPagesResponse`]). There is no HTTP
/// route that writes labels.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalPageGroup {
    pub page_id: String,
    /// The registered tab label; `null` when none is registered.
    pub label: Option<String>,
    /// The registered left-to-right position (0 = leftmost); `null` when
    /// unregistered.
    pub order: Option<u32>,
    pub terminal_count: usize,
    pub terminals: Vec<TerminalPageEntry>,
}

/// Response for `GET /terminal-pages` — page-centric grouping of live terminals.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalPagesResponse {
    /// Whether the webview has registered its tab list since this runner
    /// process started. `false` means every `label`/`order` is `null` because
    /// nothing was registered yet, not because the tabs are unnamed.
    pub labels_registered: bool,
    /// When it last registered (RFC 3339); `null` before the first time.
    pub labels_registered_at: Option<String>,
    /// Pages with at least one terminal: registered pages first, in
    /// registered order, then the rest by page id.
    pub pages: Vec<TerminalPageGroup>,
}

/// The `GET /terminal-pages` body for `grouped` live terminals and the
/// current label registration. Pure, so the label/order rules are testable
/// without a `TerminalManager`.
fn terminal_pages_response(
    grouped: BTreeMap<String, Vec<TerminalPageEntry>>,
    labels: &crate::terminal::layout::PageLabels,
) -> TerminalPagesResponse {
    let pages = crate::terminal::layout::arrange_pages(grouped, labels, false)
        .into_iter()
        .map(|page| TerminalPageGroup {
            page_id: page.page_id,
            label: page.label,
            order: page.order,
            terminal_count: page.items.len(),
            terminals: page.items,
        })
        .collect();
    TerminalPagesResponse {
        labels_registered: labels.registered(),
        labels_registered_at: labels.registered_at().map(crate::terminal::layout::rfc3339),
        pages,
    }
}

/// Query params for `GET /terminals/{id}/buffer` (and its `/output` alias).
///
/// Three equivalent ways to ask for decoded text instead of the default
/// base64 envelope:
///
/// - `format=text` (canonical, since main's b318ae5ae): UTF-8 lossy decode
///   + ANSI/OSC stripped. Single-flag ergonomic.
/// - `decoded=true`: UTF-8 lossy decode, ANSI codes intact.
/// - `strip_ansi=true`: implies `decoded=true`; strips CSI/OSC + control
///   bytes via `crate::terminal::strip_ansi`.
///
/// Default (no flags): `data` is base64-encoded raw PTY bytes — preserves
/// the original byte stream for the WS scrollback path and reproducible
/// terminal replays.
#[derive(Debug, Default, Deserialize)]
pub struct BufferQuery {
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub decoded: Option<bool>,
    #[serde(default)]
    pub strip_ansi: Option<bool>,
    /// Whether the read acks the pane's flow control
    /// (`TerminalSession::reset_flow_control`). Default `true`: the
    /// relay-allowed route and a reconnecting pane rely on the reset.
    /// `?ack=false` is the side-effect-free read a witness takes (plan
    /// `2026-10-28-one-session-lifecycle-authority` Phase 81). Every response
    /// echoes what happened as `flow_control_reset`; a reader that sees no echo
    /// is talking to an older build, which ignores this and acks.
    #[serde(default)]
    pub ack: Option<bool>,
}

/// Request body for submitting a prompt to an interactive TUI in the terminal.
#[derive(Debug, Deserialize)]
pub struct SubmitPromptRequest {
    /// The text to submit. It will be wrapped in bracketed-paste markers
    /// and followed by a bare CR by `TerminalSession::submit_prompt`.
    ///
    /// The body is **neutralized** on the way to the PTY — bracketed-paste
    /// markers and control bytes other than `\n` / `\r` / `\t` are removed,
    /// while real escape sequences (colour, diffs) survive intact. See
    /// `terminal::session::sanitize_submit_body`. The response says whether
    /// this message was altered.
    pub message: String,
}

// ============================================================================
// Helpers
// ============================================================================

/// Get the TerminalManager from Tauri managed state.
pub(crate) fn get_terminal_manager(state: &ApiState) -> Arc<TerminalManager> {
    state
        .app_handle
        .state::<Arc<TerminalManager>>()
        .inner()
        .clone()
}

// ============================================================================
// Handlers
// ============================================================================

/// One row of `GET /terminals`: the shared-schema [`TerminalInfo`] flattened,
/// plus the runner-local `permissionRequestHook` (`"registered"` | `"absent"`,
/// plan `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`
/// D7). The extra key rides BESIDE the schema type, exactly as
/// `RemoteTerminalInfo` does, because `TerminalInfo` is the cross-repo wire
/// schema; every reader of the old keys keeps working unchanged.
///
/// The field NAME is a contract: `qontinui-claude-config`'s
/// `/triage-sessions` reads it to decide whether a non-bypass session can be
/// typed into without answering a dialog.
///
/// A LOCAL pane also carries its holder state flattened in — `holder`,
/// `upgradeSafe` and `notUpgradeSafe` (plan
/// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
/// D7): `holder: false` names, machine-readably, why the pane runs inside the
/// runner (`holder_disabled`, `holder_spawn_failed` with its `kind`),
/// `unprotected_cgroup` a holder that dies with the runner's unit, and
/// `cgroup_unknown` an adopted holder whose cgroup could not be read. A remote
/// mirror carries none of the three keys, and neither does a local pane whose
/// process has exited (its waiter recorded an exit code), so a missing key does
/// not by itself mean the pane is remote.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TerminalListEntry {
    #[serde(flatten)]
    pub info: crate::terminal::types::TerminalInfo,
    pub permission_request_hook: &'static str,
    #[serde(flatten)]
    pub holder: Option<crate::terminal::daemon_pane_io::HolderState>,
}

/// Build the listing rows. PURE.
pub(crate) fn terminal_list_entries(
    rows: Vec<(
        crate::terminal::types::TerminalInfo,
        crate::session::claude_hook::PermissionRequestHook,
    )>,
    holder_states: &std::collections::HashMap<
        String,
        Option<crate::terminal::daemon_pane_io::HolderState>,
    >,
) -> Vec<TerminalListEntry> {
    rows.into_iter()
        .map(|(info, hook)| TerminalListEntry {
            holder: holder_states.get(&info.id).cloned().flatten(),
            info,
            permission_request_hook: hook.as_str(),
        })
        .collect()
}

/// `GET /terminals` rows as JSON: the hook-aware entries, plus the pane's
/// current `activityTitle` (omitted when blank). Plan
/// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`.
pub(crate) fn list_entries_with_activity(
    entries: Vec<TerminalListEntry>,
    activity_by_terminal: &HashMap<String, String>,
) -> Vec<serde_json::Value> {
    entries
        .into_iter()
        .map(|entry| {
            let activity = activity_by_terminal
                .get(&entry.info.id)
                .and_then(|t| crate::session::pane_label::clean_activity_title(Some(t)));
            let mut value = serde_json::to_value(&entry).unwrap_or(serde_json::Value::Null);
            if let (Some(obj), Some(activity)) = (value.as_object_mut(), activity) {
                obj.insert(
                    "activityTitle".to_string(),
                    serde_json::Value::String(activity),
                );
            }
            value
        })
        .collect()
}

/// List all terminal sessions.
pub async fn list_terminals_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);
    let (rows, holder_states) = terminal_manager
        .list_with_permission_request_hooks_and_holder_states()
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error_detailed(
                    e.clone(),
                    crate::mcp::ui_bridge::UiBridgeError {
                        code: crate::mcp::ui_bridge::types::UiBridgeErrorCode::InternalError,
                        message: e,
                        recovery: Some(crate::mcp::ui_bridge::next_action_for(
                            &crate::mcp::ui_bridge::types::UiBridgeErrorCode::InternalError,
                        )),
                        context: Some(serde_json::json!({
                            "reason": "terminal_registry_unreadable",
                        })),
                    },
                )),
            )
        })?;
    let terminals = list_entries_with_activity(
        terminal_list_entries(rows, &holder_states),
        &terminal_manager.activity_titles(),
    );

    Ok(Json(ApiResponse::success(serde_json::json!({
        "terminals": terminals
    }))))
}

/// `POST /terminals`' answer to a refused spawn tenant. A refusal comes from
/// one of two places, and both texts open with the same stable
/// `terminal:tenant_<kind>:` prefix: the shared
/// [`crate::commands::terminal::admit_spawn_tenant`] precheck, and the identity
/// seam in [`crate::terminal::session::TerminalSession::spawn`], which is the
/// only one that can judge a cwd declaring another tenant — see
/// [`terminal_spawn_failed`].
///
/// That prefix is lifted into the envelope's top-level `code`
/// (`TERMINAL_TENANT_<KIND>`) so a client can branch on it. Without one, the
/// envelope derived the code from the status and a live refusal read
/// `"code": "INVALID_JSON"` (coord finding `9f2a0a0d`), which is a lie about
/// what failed. The code and status rule are shared with the proxied
/// `terminal_create` and the backend-relay create —
/// [`crate::terminal::spawn_refusal::spawn_tenant_refusal_code`].
fn spawn_tenant_refused(refusal: String) -> (StatusCode, Json<ApiResponse<()>>) {
    warn!("HTTP: rejecting terminal create — {refusal}");
    let Some((status, code)) = crate::terminal::spawn_refusal::spawn_tenant_refusal_code(&refusal)
    else {
        // Not a spawn-tenant refusal text; keep the untyped 400 rather than
        // inventing a code for it.
        return (StatusCode::BAD_REQUEST, Json(api_error(refusal)));
    };
    (status, Json(ApiResponse::error_with_code(refusal, code)))
}

/// `POST /terminals`' answer to a refused spawn — the resource-guard precheck
/// before the allocation, and a failed `terminal_manager.create` after it.
///
/// The spawn-tenant precheck runs before the worktree allocation and cannot see
/// the final cwd, so `WorkdirDeclaresOtherTenant` is only ever decided inside the spawn,
/// and it comes back through here as plain `Err` text. Taking every `Err` for a
/// runner fault answered that refusal `500 INTERNAL_ERROR`, telling the caller
/// to retry a request that cannot succeed until it changes its cwd or tenant.
/// The resource guard's CRITICAL verdict and the trust gate's block reach here
/// the same way; every recognised family is classified by
/// [`crate::terminal::spawn_refusal::spawn_refusal_code`], the one rule this
/// door shares with the proxy and the relay. Anything else stays the runner's
/// fault, an untyped 500.
///
/// The tests cover this function, not the handler's `Err` arm that calls it:
/// driving `create_terminal` needs an `AppHandle`. Putting that arm back to an
/// inline 500 would still pass every test here, and would show up only as a
/// dead-code warning on this function in a non-test build.
fn terminal_spawn_failed(error: String) -> (StatusCode, Json<ApiResponse<()>>) {
    if crate::terminal::spawn_refusal::spawn_tenant_refusal_kind(&error).is_some() {
        return spawn_tenant_refused(error);
    }
    if let Some((status, code)) = crate::terminal::spawn_refusal::spawn_refusal_code(&error) {
        warn!("HTTP: terminal create refused — {error}");
        return (status, Json(ApiResponse::error_with_code(error, code)));
    }
    error!("HTTP: Failed to create terminal session: {}", error);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(api_error(format!("Failed to create terminal: {}", error))),
    )
}

/// A refused `editSiblings` input → the typed 400 `invalid_edit_sibling`,
/// answered before any allocation (vet V9).
pub(crate) fn edit_sibling_bad_request(
    refusal: crate::agent_worktree::edit_sibling::EditSiblingRefusal,
) -> (StatusCode, Json<ApiResponse<()>>) {
    warn!("HTTP: rejecting terminal create — {refusal}");
    let mut body = api_error(refusal.message.clone());
    body.code = Some(refusal.code().to_string());
    (StatusCode::BAD_REQUEST, Json(body))
}

/// Resolve `POST /terminals`' optional account pin into the PTY trust arm and
/// the `CLAUDE_CONFIG_DIR` to seed — or the typed refusal (400 not in the
/// roster, 409 logged out). Pure of the allocation, so the handler runs it
/// before `acquire_for_terminal`: a refusal must never strand a fresh tree.
// The refusal is this module's standard handler error, kept as-is so `?`
// returns it from the handler unchanged.
#[allow(clippy::result_large_err)]
fn resolve_account_pin(
    account: Option<&str>,
) -> Result<(crate::terminal::TrustArm, Option<String>), (StatusCode, Json<ApiResponse<()>>)> {
    let Some(account) = account.filter(|a| !a.is_empty()) else {
        return Ok((crate::terminal::TrustArm::AccountChosenLater, None));
    };
    match crate::ai_provider::resolve_requested_account(account) {
        Ok(resolved) => Ok((
            crate::terminal::TrustArm::Pinned(Some(resolved.config_dir.clone())),
            Some(resolved.config_dir),
        )),
        Err(e @ crate::ai_provider::AccountSelectError::NotInRoster { .. }) => {
            Err((StatusCode::BAD_REQUEST, Json(api_error(e.message()))))
        }
        Err(e @ crate::ai_provider::AccountSelectError::NotLoggedIn { .. }) => {
            Err((StatusCode::CONFLICT, Json(api_error(e.message()))))
        }
    }
}

/// Create a new terminal session.
pub async fn create_terminal_detached(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<CreateTerminalRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    // Detached, so a client that disconnects while the create runs off-worker
    // cannot drop this request after the PTY opened: its isolated context would
    // release its claims under the new terminal, and its initial command would
    // never be typed.
    crate::spawn_off_worker::run_detached(create_terminal_handler(state, request)).await
}

async fn create_terminal_handler(
    state: Arc<ApiState>,
    request: CreateTerminalRequest,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);
    let app_handle = state.app_handle.clone();

    info!(
        "HTTP: Creating terminal session (title={:?}, working_dir={:?}, intent_repo={:?})",
        request.title, request.working_dir, request.intent_repo
    );

    // Coord device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
    // D3): an HTTP caller is autonomous — a script, an MCP tool, a peer — so
    // while the device is drained (or its drain state is unknown) the door
    // answers 409 before allocating anything. The runner UI's own "new
    // terminal" is the `terminal_create` Tauri command, which is never deferred.
    // Caller-supplied title — BOUNDED (review N4).
    let work_key = crate::coord_drain_state::bounded_work_key(
        "http_terminal",
        request.title.as_deref().unwrap_or("untitled"),
    );
    if let crate::coord_drain_state::DrainGate::Defer { reason, class } =
        crate::coord_drain_state::drain_gate_for_work(
            crate::coord_drain_state::SpawnOrigin::Unknown,
            &work_key,
        )
    {
        warn!("HTTP: refusing terminal create — {reason}");
        return Err((
            StatusCode::CONFLICT,
            Json(crate::coord_drain_state::api_refusal(&reason, class)),
        ));
    }

    // Unattended spawn gate (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box,
    // D1). A request door: decided ONCE, never held — a held HTTP request is a
    // timed-out request — and answered as the drain arm above answers, 409 with
    // the code `machine_loaded` and `hint.retry_after_ms`. Beside the drain arm,
    // before the worktree allocation below, which a refusal would otherwise leak
    // (`IsolatedEditContext::Drop` releases the claim but leaves the directory).
    // The slot is committed immediately before the PTY create; every refusal in
    // between (workingDir, tenant, edit siblings, account) drops it, which
    // refunds it.
    let unattended_slot = match crate::unattended_spawn_gate::check_request(
        crate::coord_drain_state::SpawnOrigin::Unknown,
        "HTTP terminal",
        &work_key,
    ) {
        Ok(slot) => slot,
        Err(loaded) => {
            warn!("HTTP: refusing terminal create — {}", loaded.reason);
            return Err((StatusCode::CONFLICT, Json(loaded.api_refusal())));
        }
    };

    // The other half of D6: a `workingDir` the runner cannot use must come
    // back as a refusal naming the path, not as a 200 whose `workingDir` is
    // somewhere the caller never named. Checked here, on the REQUEST value,
    // because that is the only point where the caller's own intent is still
    // distinguishable from the defaults and worktree substitutions applied
    // below.
    if let Some(dir) = request.working_dir.as_deref().filter(|d| !d.is_empty()) {
        if !std::path::Path::new(dir).is_dir() {
            warn!("HTTP: rejecting terminal create — workingDir is not a directory: {dir}");
            return Err((
                StatusCode::BAD_REQUEST,
                Json(api_error(format!(
                    "workingDir is not an existing directory: {dir}"
                ))),
            ));
        }
    }

    // The spawn tenant is judged BEFORE the worktree allocation below, which a
    // refusal would otherwise leak. A malformed or unpaired tenant is the
    // caller's to fix (a typed 400 naming the heal); an unreadable credential
    // store is UNKNOWN, so a 503 — see `spawn_tenant_refused`.
    let spawn_tenant = crate::commands::terminal::admit_spawn_tenant(request.tenant_id.as_deref())
        .map_err(spawn_tenant_refused)?;

    // The declared edit siblings are judged here too, before the allocation a
    // refusal would otherwise leak — and before `acquire_for_terminal`'s
    // fail-open policy could turn a typo into a pane in the shared checkout.
    let edit_siblings = crate::agent_worktree::edit_sibling::validate_spawn_edit_siblings(
        request.intent_repo.as_deref(),
        &request.edit_siblings,
    )
    .map_err(edit_sibling_bad_request)?;

    // The resource guard's CRITICAL verdict, judged before the allocation for
    // the same reason as `commands::terminal::terminal_create` judges it: the
    // seam's `admit_spawn` decides it only after `acquire_for_terminal` has run
    // a `git worktree add`, and a refusal there leaves that worktree on disk.
    // This door answers that refusal with a retryable 503, so without this
    // check every retry against a box at CRITICAL would leave one more tree.
    // `false`: this door never overrides the floor (see the create call below).
    crate::resource_guard::precheck_spawn("terminal session", false)
        .map_err(terminal_spawn_failed)?;

    // Per-request account pin: resolve → validate, BEFORE the allocation below —
    // a refusal here used to come after `acquire_for_terminal` and drop its
    // context, leaving a fresh tree on disk with no spawn-failed report.
    // Bogus name → 400, logged-out → 409 — same contract as /sessions/spawn.
    // The trust arm follows the pin: a resolved account means workspace trust is
    // DERIVED for that one account at the PTY seam (and the dial is warmed here,
    // the async side, so the seam's sync gate does not decide on a cold cache);
    // no account means it is chosen by whatever the caller types.
    let (trust_arm, pinned_config_dir) = resolve_account_pin(request.account.as_deref())?;
    if pinned_config_dir.is_some() {
        crate::claude_session::trust_gate::warm_dial().await;
    }

    // Phase 2 round 2 — route through the shared `acquire_for_terminal`
    // helper so this entry point matches the other five
    // terminal_manager.create call sites. `intent_repo == None` is a
    // no-op (helper returns the original working_dir, no allocation).
    let (working_dir, isolated_ctx) = crate::agent_worktree::isolated_edit::acquire_for_terminal(
        request.intent_repo.as_deref(),
        request
            .title
            .as_deref()
            .unwrap_or("HTTP terminal edit session"),
        request.working_dir,
        request.agent_session_id,
        spawn_tenant,
        &edit_siblings,
    )
    .await;

    // The shared session-env contribution (`QONTINUI_SESSION_WORKTREES` + the
    // configured plan directories), derived from the live context before it is
    // parked on the session; each var is omitted when it does not resolve.
    // See `agent_worktree::session_env`. The admitted spawn tenant selects that
    // tenant's plan/prompt directories where the device keys them — a lookup
    // key, never an attribution claim.
    let spawn_tenant_key = spawn_tenant.map(|t| t.to_string());
    let mut extra_env_vec: Vec<(String, String)> =
        crate::agent_worktree::session_env::session_extra_env(
            isolated_ctx.as_ref(),
            spawn_tenant_key.as_deref(),
        )
        .unwrap_or_default();

    // The account pin resolved BEFORE the allocation (above); its config dir
    // joins the session env here, merged rather than replacing it.
    if let Some(dir) = pinned_config_dir {
        extra_env_vec.push(("CLAUDE_CONFIG_DIR".to_string(), dir));
    }

    let extra_env = if extra_env_vec.is_empty() {
        None
    } else {
        Some(extra_env_vec)
    };

    // `create` consumes both; the post-create coord wiring reads them after.
    let title_for_intent = request.title.clone();
    let working_dir_for_wiring = working_dir.clone();

    // The PTY opens next: keep the unattended gate's slot (paced to this moment).
    unattended_slot.commit().await;

    let spawn_since = crate::session::run_record_emitter::spawn_clock_ms();
    let facts_app = app_handle.clone();
    // Off the API runtime's workers: this create can block for seconds to
    // minutes (see `spawn_off_worker`).
    let created = {
        let terminal_manager = terminal_manager.clone();
        crate::spawn_off_worker::run_terminal_create_off_worker(move || {
            // door-scan: spawn — the door's real spawn; the context is in hand until here.
            terminal_manager.create(
                request.title,
                working_dir,
                request.page_id,
                request.cols,
                request.rows,
                app_handle,
                None,
                extra_env,
                // UNATTENDED spawn — respect the critical floor. This is the runner's
                // HTTP `POST /terminals` door: the caller is a script, an MCP tool or a
                // peer runner, and there is no dialog to show it. The refusal is not
                // silent — it comes back as the request's error body with the lane, the
                // live headroom and the floor in it, so the caller can retry when the
                // box has room. A door that quietly overrode the floor would let any
                // remote caller undo the machine owner's own protection.
                false,
                // With `account` the caller resolved the account and pinned it above, so
                // trust is derived for that one account; without it the account is chosen
                // by whatever the caller types into the shell.
                trust_arm,
                spawn_tenant,
                // The HTTP `POST /terminals` door cannot name its caller's reason.
                crate::coord_drain_state::SpawnOrigin::Unknown,
            )
        })
        .await
    };
    match created {
        Ok(info) => {
            // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-per-device-
            // session-load, Phase 4). An HTTP / relay door: the caller's reason is not
            // this runner's to name, so the origin is `unknown` — the kind says which door.
            crate::session::run_record_emitter::stamp_spawn_facts(
                &facts_app,
                &info.id,
                crate::session::run_record_emitter::SpawnFacts::new(
                    crate::coord_drain_state::SpawnOrigin::Unknown,
                )
                .spawn_kind("http_terminals"),
                spawn_since,
            );
            info!("HTTP: Created terminal session: {}", info.id);

            // The same post-create coord wiring the `terminal_create` Tauri
            // command runs (`coord_wiring`): without it this pane had no
            // `terminal_shell` coord row, `GET /terminals/{id}/coord-session`
            // read `null`, and a remote end of it answered `not_found` (plan
            // 2026-11-05-remote-session-end-reaches-the-target-but-cannot-end-a-real-session,
            // Phase 4). Fresh, not pane-keyed: this door has no restore
            // round-trip to key a pane by.
            let intent = crate::commands::terminal::coord_wiring::terminal_shell_intent(
                title_for_intent.as_deref(),
                "HTTP terminal session",
                request.intent_repo,
                None,
                None,
                working_dir_for_wiring.as_deref(),
                spawn_tenant,
            );
            let registry = state
                .app_handle
                .try_state::<Arc<crate::session::SessionRegistry>>()
                .map(|r| r.inner().clone());
            crate::commands::terminal::coord_wiring::finish_terminal_create(
                &terminal_manager,
                registry.as_ref(),
                Some(&state.app_handle),
                &info.id,
                isolated_ctx,
                intent,
                crate::commands::terminal::coord_wiring::CoordRegistration::FreshPinned,
                working_dir_for_wiring,
                "http_post_terminals",
            )
            .await;

            // Send initial command after a short delay for shell initialization
            if let Some(cmd) = request.initial_command {
                let mgr = terminal_manager.clone();
                let tid = info.id.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    if let Some(session) = mgr.get(&tid) {
                        let cmd = format!("{}\r\n", cmd);
                        let _ = session.write(
                            cmd.as_bytes(),
                            crate::terminal::session::PtyWriteCaller::HttpCreateInitialCommand,
                        );
                    }
                });
            }

            Ok(Json(ApiResponse::success(serde_json::json!(info))))
        }
        Err(e) => {
            // A context exists only when this call allocated (the reuse arm of
            // `acquire_for_terminal` returns none). `remove_unspawned` removes
            // the fresh tree from disk when no child started and it holds
            // nothing, then reports the allocation spawn-failed once, which moves
            // it out of `allocated` in coord's ledger; the context's Drop
            // releases the claims. See `IsolatedEditContext::remove_unspawned`.
            if let Some(ctx) = isolated_ctx {
                ctx.remove_unspawned("HTTP POST /terminals", e.child_started, &e.message);
            }
            Err(terminal_spawn_failed(e.message))
        }
    }
}

/// Build the `ACTION_FAILED` / `TERMINAL_EXITED` body for a write refused
/// because the PTY behind the terminal is gone.
///
/// `bytes_dropped` is reported deliberately: the previous behaviour returned
/// `{"written": N}` for exactly these bytes, so a caller that trusted the old
/// shape can see the same number and read that NONE of it landed.
fn terminal_exited_response(id: &str, message: &str, bytes_dropped: usize) -> ApiResponse<()> {
    let mut body = api_error_detailed(
        message.to_string(),
        crate::mcp::ui_bridge::UiBridgeError {
            code: crate::mcp::ui_bridge::types::UiBridgeErrorCode::ActionFailed,
            message: message.to_string(),
            recovery: Some(qontinui_types::refusal::NextAction::new(
                qontinui_types::refusal::NextActionKind::NoneTerminal,
            )),
            context: Some(serde_json::json!({
                "terminal_id": id,
                "reason": crate::terminal::session::TERMINAL_EXITED,
                "bytes_dropped": bytes_dropped,
                "hint": "Restart the session before writing to it (zone hover -> Restart, \
                         or the `/restart [<zone>]` terminal command). Reading scrollback \
                         still works on an exited pane.",
            })),
        },
    );
    body.code = Some("ACTION_FAILED".to_string());
    body
}

/// Write data to a terminal's PTY stdin.
pub async fn write_terminal_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Json(request): Json<WriteTerminalRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);

    let session = terminal_manager.get(&id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(api_error(format!("Terminal not found: {}", id))),
        )
    })?;

    let bytes = STANDARD.decode(&request.data).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(api_error(format!("Invalid base64 data: {}", e))),
        )
    })?;

    session
        .write(&bytes, crate::terminal::session::PtyWriteCaller::HttpWrite)
        .map_err(|e| {
            // A dead PTY is not a runner fault -- it is an ACTION failure whose
            // whole diagnosis is the typed `TERMINAL_EXITED: ...` envelope. 500
            // would tell the caller to retry against a runner that is perfectly
            // healthy; 400 + `ACTION_FAILED` tells it the request is unsatisfiable
            // until the session is restarted, which is what the frontend's
            // `buildWriteFailure` already reports for the same condition.
            if e.starts_with(crate::terminal::session::TERMINAL_EXITED) {
                warn!("HTTP: refused write to exited terminal {}: {}", id, e);
                return (
                    StatusCode::BAD_REQUEST,
                    Json(terminal_exited_response(&id, &e, bytes.len())),
                );
            }
            error!("HTTP: Failed to write to terminal {}: {}", id, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to write to terminal: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(
        serde_json::json!({ "written": bytes.len() }),
    )))
}

/// Get the scrollback buffer for a terminal session.
///
/// Routes:
/// - `GET /terminals/{id}/buffer` (canonical)
/// - `GET /terminals/{id}/output` (alias — same handler)
///
/// Query forms (all equivalent at the consumer level):
/// - `?format=text` — main-canonical, returns `{ data: { text: "..." } }`
///   with ANSI stripped.
/// - `?decoded=true` — UTF-8 lossy decode, ANSI codes intact.
/// - `?strip_ansi=true` — implies decoded, ANSI/control bytes stripped.
///
/// Default (no query): base64-encoded raw PTY bytes for byte-fidelity callers
/// (WS scrollback, reproducible replays).
///
/// `?ack=false` (any shape) skips the flow-control reset a read otherwise
/// does; every shape carries `"flow_control_reset": <bool>` saying which.
pub async fn get_buffer_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Query(query): Query<BufferQuery>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);

    let session = terminal_manager.get(&id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(api_error(format!("Terminal not found: {}", id))),
        )
    })?;

    let (data, start_offset) = session.get_scrollback_buffer();
    let total_bytes_produced = session.info().total_bytes_produced;
    let flow_control_reset = ack_buffer_read(&session, query.ack.unwrap_or(true));

    // Main-canonical short-circuit: `?format=text` returns the nested
    // `{ data: { text } }` shape for ergonomic consumers (b318ae5ae).
    if matches!(query.format.as_deref(), Some("text")) {
        let lossy = String::from_utf8_lossy(&data);
        let text = strip_ansi(&lossy);
        return Ok(Json(ApiResponse::success(serde_json::json!({
            "data": { "text": text },
            "start_offset": start_offset,
            "total_bytes_produced": total_bytes_produced,
            "flow_control_reset": flow_control_reset,
        }))));
    }

    // Fallthrough: `?decoded=true` / `?strip_ansi=true` use the original
    // top-level `data` shape (string instead of base64-string). Byte-fidelity
    // callers with no flags fall through to the default base64 path.
    let strip = query.strip_ansi.unwrap_or(false);
    // strip_ansi implies decoded=true.
    let decoded = strip || query.decoded.unwrap_or(false);

    let data_value: serde_json::Value = if decoded {
        let text = String::from_utf8_lossy(&data);
        if strip {
            serde_json::Value::String(strip_ansi(&text))
        } else {
            serde_json::Value::String(text.into_owned())
        }
    } else {
        serde_json::Value::String(STANDARD.encode(&data))
    };

    Ok(Json(ApiResponse::success(serde_json::json!({
        "data": data_value,
        "start_offset": start_offset,
        "total_bytes_produced": total_bytes_produced,
        "flow_control_reset": flow_control_reset,
    }))))
}

/// A buffer read's flow-control side effect: reset it when `ack`, leave it
/// untouched otherwise. Returns whether it reset, which the response echoes.
fn ack_buffer_read(session: &crate::terminal::session::TerminalSession, ack: bool) -> bool {
    if ack {
        session.reset_flow_control();
    }
    ack
}

/// Submit a prompt to an interactive TUI running in the terminal (e.g.
/// Claude Code). Wraps the message in ANSI bracketed-paste markers and
/// follows it with a bare CR; see [`crate::terminal::session::TerminalSession::submit_prompt`].
///
/// This route is the most exposed of the four inbound prompt producers — its
/// body is arbitrary caller-supplied text — so the response reports what
/// actually reached the PTY: `bytes` is the real wire length and `sanitized`
/// says whether the neutralizer changed the body.
///
/// A rewrite is also logged at the choke point itself
/// ([`crate::terminal::session::TerminalSession::submit_prompt`]), which is
/// how the *other* producers — none of which sees this response — find out
/// that a body of theirs was altered.
pub async fn submit_prompt_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Json(request): Json<SubmitPromptRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);

    let session = terminal_manager.get(&id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(api_error(format!("Terminal not found: {}", id))),
        )
    })?;

    // Let the choke point say what it wrote. `message.len() + framing` is
    // NOT the answer: the body is neutralized before it is framed, so a
    // message carrying a paste marker or control bytes reaches the PTY
    // shorter than it arrived. Taking the numbers from `submit_prompt`'s
    // return rather than recomputing them here also stops this route from
    // running the neutralizer over the same untrusted body twice.
    let payload = session
        .submit_prompt(
            &request.message,
            crate::terminal::session::PtyWriteCaller::HttpSubmitPrompt,
        )
        .map_err(|e| {
            error!("HTTP: Failed to submit prompt to terminal {}: {}", id, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to submit prompt: {}", e))),
            )
        })?;

    Ok(Json(ApiResponse::success(serde_json::json!({
        "submitted": true,
        "bytes": payload.bytes,
        "sanitized": payload.sanitized,
    }))))
}

/// Resize a terminal's PTY dimensions.
pub async fn resize_terminal_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Json(request): Json<ResizeTerminalRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);

    let session = terminal_manager.get(&id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(api_error(format!("Terminal not found: {}", id))),
        )
    })?;

    session.resize(request.cols, request.rows).map_err(|e| {
        error!("HTTP: Failed to resize terminal {}: {}", id, e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(api_error(format!("Failed to resize terminal: {}", e))),
        )
    })?;

    Ok(Json(ApiResponse::success(serde_json::json!({
        "cols": request.cols,
        "rows": request.rows,
    }))))
}

/// Move a terminal onto a different page (`POST /terminals/{id}/move`).
///
/// Body: `{ "pageId": "<id>" }`. Delegates to
/// [`TerminalManager::set_page`], which mutates the in-memory session,
/// mirrors the move into the durable lifecycle registry, and emits a
/// `terminal-page-changed` event so the grid re-mounts the tab. Mirrors the
/// error mapping of the sibling handlers (400 on missing/empty `pageId`, 404
/// on unknown terminal).
pub async fn move_terminal_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
    Json(request): Json<MoveTerminalRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);
    let app_handle = state.app_handle.clone();

    let page_id = request.page_id.filter(|p| !p.is_empty()).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(api_error("pageId is required and must be non-empty")),
        )
    })?;

    info!("HTTP: Moving terminal {} to page {}", id, page_id);

    terminal_manager
        .set_page(&id, page_id.clone(), &app_handle)
        .map_err(|e| {
            error!("HTTP: Failed to move terminal {}: {}", id, e);
            (
                StatusCode::NOT_FOUND,
                Json(api_error(format!("Terminal not found: {}", id))),
            )
        })?;

    Ok(Json(ApiResponse::success(serde_json::json!({
        "moved": true,
        "id": id,
        "pageId": page_id,
    }))))
}

/// List live terminals grouped by page (`GET /terminal-pages`).
///
/// Reuses the exact data source as [`list_terminals_handler`] —
/// `terminal_manager.list()` — and groups the entries by their `page_id`.
/// Includes the literal `"default"` page group when any terminal is parked
/// there (the orphaned-tab case that motivated this endpoint). Each page
/// carries the tab label and order the webview registered (see
/// [`TerminalPageGroup`]); pages are served in registered order, then the
/// unregistered ones by page id, so the order is deterministic across calls.
pub async fn list_terminal_pages_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);
    let labels = crate::terminal::layout::page_labels().snapshot();
    let terminals = terminal_manager.list();
    let store = state.app_handle.try_state::<Arc<SessionLifecycleStore>>();
    let records = confirmed_records_by_terminal(store.as_deref().map(Arc::as_ref), &terminals);
    let response = group_terminal_pages(
        terminals,
        &records,
        &terminal_manager.activity_titles(),
        &labels,
    );

    Ok(Json(ApiResponse::success(serde_json::json!(response))))
}

/// Close a terminal session.
pub async fn close_terminal_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);
    let manager = terminal_manager.clone();
    let terminal_id = id.clone();

    info!("HTTP: Closing terminal session: {}", id);

    // The same honest remote-close OUTCOME as the two `terminal_close` doors
    // (plan 2026-09-16-remote-tab-cannot-be-released-so-the-target-terminal-stays-claimed,
    // Phase 1), though not in the same SHAPE: `ApiResponse` has no `message`
    // field (`mcp/types.rs`), so both keys ride inside `data` here, while the
    // Tauri command puts `message` on `CommandResponse` and the proxy puts it
    // at the top of its body. A reader takes `remoteDetach` from `data` at
    // this door.
    //
    // Probed BEFORE the close, which removes the identity and the pane.
    // `None` for a local tab, whose response is unchanged.
    let remote_probe = crate::commands::remote_attach::probe_remote_close(&terminal_manager, &id);

    spawn_blocking_tracked(move || manager.close(&terminal_id))
        .await
        .map_err(|e| {
            error!("HTTP: spawn_blocking error for close terminal: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Internal error: {}", e))),
            )
        })?
        .map_err(|e| {
            error!("HTTP: Failed to close terminal {}: {}", id, e);
            (
                StatusCode::NOT_FOUND,
                Json(api_error(format!("Terminal not found: {}", id))),
            )
        })?;

    let mut body = serde_json::json!({
        "closed": true,
        "id": id
    });
    if let Some(report) = remote_probe.map(|probe| probe.report()) {
        body["message"] = serde_json::Value::String(report.message);
        body["remoteDetach"] = report.remote_detach;
    }
    Ok(Json(ApiResponse::success(body)))
}

/// WebSocket endpoint for bidirectional terminal I/O.
///
/// Upgrades to WebSocket, then:
/// - Sends scrollback buffer as initial `buffer` frame
/// - Streams live output as `output` frames
/// - Accepts `input` frames (keystrokes) and `resize` frames from the client
/// - Sends `exit` frame when the terminal process dies
pub async fn ws_terminal_handler(
    ws: WebSocketUpgrade,
    Path(id): Path<String>,
    State(state): State<Arc<ApiState>>,
) -> Result<impl IntoResponse, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);

    // Validate terminal exists before upgrading the connection
    let session = terminal_manager.get(&id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(api_error(format!("Terminal not found: {}", id))),
        )
    })?;

    // Subscribe before reading scrollback to avoid missing data in between
    let output_rx = session.subscribe_output();
    // An external reader of the output broadcast: while it lives, no SSE-leg
    // encode is counted as waste (`terminal::transport_stats`).
    let external = crate::terminal::transport_stats::ExternalOutputSubscriber::acquire();
    let (scrollback_data, _) = session.get_scrollback_buffer();
    let is_alive = session.is_alive();

    info!("WebSocket client connecting for terminal {}", id);

    Ok(ws.on_upgrade(move |socket| async move {
        let _external = external;
        handle_ws_terminal(socket, id, session, output_rx, scrollback_data, is_alive).await
    }))
}

/// Handle a WebSocket connection for a terminal session.
async fn handle_ws_terminal(
    socket: WebSocket,
    terminal_id: String,
    session: Arc<crate::terminal::session::TerminalSession>,
    mut output_rx: tokio::sync::broadcast::Receiver<String>,
    scrollback_data: Vec<u8>,
    is_alive: bool,
) {
    let (mut sender, mut receiver) = socket.split();

    info!("WebSocket connected for terminal {}", terminal_id);

    // Send scrollback buffer as initial frame
    if !scrollback_data.is_empty() {
        let encoded = STANDARD.encode(&scrollback_data);
        let msg = serde_json::json!({"type": "buffer", "data": encoded}).to_string();
        if sender.send(Message::Text(msg.into())).await.is_err() {
            debug!(
                "WebSocket disconnected during scrollback send for terminal {}",
                terminal_id
            );
            return;
        }
    }

    // If terminal is already dead, send exit and close
    if !is_alive {
        let exit_code = session.info().exit_code;
        let msg = serde_json::json!({"type": "exit", "exitCode": exit_code}).to_string();
        let _ = sender.send(Message::Text(msg.into())).await;
        return;
    }

    // Spawn output forwarding task: broadcast → WebSocket sender
    let tid_out = terminal_id.clone();
    let session_out = session.clone();
    let output_task = tokio::spawn(async move {
        loop {
            match output_rx.recv().await {
                Ok(data) => {
                    let msg = serde_json::json!({"type": "output", "data": data}).to_string();
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        debug!("WebSocket sender closed for terminal {}", tid_out);
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!(
                        "WebSocket client lagged for terminal {}, skipped {} chunks",
                        tid_out, n
                    );
                    let msg = serde_json::json!({
                        "type": "warning",
                        "message": format!("Skipped {} output chunks due to lag", n)
                    })
                    .to_string();
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    // Broadcast channel closed — terminal exited
                    let exit_code = session_out.info().exit_code;
                    let msg =
                        serde_json::json!({"type": "exit", "exitCode": exit_code}).to_string();
                    let _ = sender.send(Message::Text(msg.into())).await;
                    break;
                }
            }
        }
    });

    // Inbound loop: receive client frames → dispatch to terminal session
    while let Some(result) = receiver.next().await {
        match result {
            Ok(Message::Text(text)) => {
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(&text) {
                    match msg.get("type").and_then(|t| t.as_str()) {
                        Some("input") => {
                            if let Some(data) = msg.get("data").and_then(|d| d.as_str()) {
                                if let Ok(bytes) = STANDARD.decode(data) {
                                    if let Err(e) = session.write(
                                        &bytes,
                                        crate::terminal::session::PtyWriteCaller::WebSocketInput,
                                    ) {
                                        warn!("Failed to write to terminal {}: {}", terminal_id, e);
                                    }
                                }
                            }
                        }
                        Some("resize") => {
                            if let (Some(cols), Some(rows)) = (
                                msg.get("cols").and_then(|c| c.as_u64()),
                                msg.get("rows").and_then(|r| r.as_u64()),
                            ) {
                                if let Err(e) = session.resize(cols as u16, rows as u16) {
                                    warn!("Failed to resize terminal {}: {}", terminal_id, e);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {} // Ping/Pong handled automatically by axum
            Err(e) => {
                debug!(
                    "WebSocket receive error for terminal {}: {}",
                    terminal_id, e
                );
                break;
            }
        }
    }

    // Clean up
    output_task.abort();
    info!("WebSocket disconnected for terminal {}", terminal_id);
}

// ============================================================================
// GET /terminals/{id}/coord-session
// ============================================================================

/// Build the response for `GET /terminals/{id}/coord-session` from an already
/// performed lookup.
///
/// `lookup` is the two-level answer the caller owes this function, and the two
/// levels mean different things:
///
/// | `lookup` | Meaning | Result |
/// |---|---|---|
/// | `None` | no such terminal on this runner | `404` |
/// | `Some(None)` | the terminal exists, no coord session id is bound to it *yet* | `200`, `coord_session_id: null` |
/// | `Some(Some(id))` | the terminal exists and carries a coord session id | `200`, `coord_session_id: "<uuid>"` |
///
/// ⚠️ `Some(None)` is deliberately NOT a 404. A terminal with no coord mirror
/// is a normal, transient state (the mirror is registered just after the pane
/// is created, by the post-create wiring every create door shares —
/// `commands::terminal::coord_wiring` — or never, when that registration
/// failed and was logged), and the caller — the `session-id-stamp.sh` SessionStart hook —
/// shape-gates the answer against a strict UUID regex and SKIPS the bind when
/// it does not match. A `null` is therefore a correct, honest answer that the
/// client already handles; collapsing it into "terminal not found" would tell
/// the caller something false about the terminal.
///
/// Split out from the handler purely so the three arms are testable: the
/// handler half needs an `ApiState`, which needs a live Tauri `AppHandle` a
/// unit test in this crate cannot build. [`coord_session_for`] is the lookup
/// half, against a bare manager.
fn coord_session_response(
    id: &str,
    lookup: Option<Option<uuid::Uuid>>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let Some(coord_session_id) = lookup else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(api_error(format!("Terminal not found: {}", id))),
        ));
    };

    Ok(Json(ApiResponse::success(serde_json::json!({
        "terminal_id": id,
        // `null` when unbound — an explicit field, never an omitted one, so a
        // reader can tell "not bound yet" from "this route does not report it".
        "coord_session_id": coord_session_id.map(|u| u.to_string()),
    }))))
}

/// `GET /terminals/{id}/coord-session` — the coord session id mirrored onto a
/// terminal, or `null` when none is bound yet.
///
/// **Phase 2 (runner half) of plan
/// `2026-08-30-agent-status-hook-reports-into-a-void`.** The client half ships
/// in `qontinui-claude-config#603` as `scripts/session-id-stamp.sh`
/// (`resolve_coord_session_id`), which probes exactly this path.
///
/// WHY IT EXISTS. Coord resolves a hook's tool-activity report with
/// `WHERE claude_code_session_id = $1 AND device_id = $2 AND tenant_id = $3
/// AND state = 'active'`, and `coord.sessions.claude_code_session_id` is NULL
/// for every `terminal_shell` row — so every report was a no-op behind a
/// fail-open 200. The cause is an ORDERING one, not a missing gate: the runner
/// fills that column from its own process environment
/// (`crate::session::ambient_claude_code_session_id`, called unconditionally at
/// all three creation sites), while the `claude` CLI inside a spawned terminal
/// mints its session id only AFTER the spawn. The id is unknowable at
/// registration time, so the bind has to be LATE, driven by the agent's own
/// `SessionStart` hook — and the hook needs a way to learn which coord session
/// its terminal belongs to. This route is that way, and nothing else on this
/// API answered it: `GET /control/sessions/info` reports `terminalId`,
/// `claudeSessionId`, `fleetSessionHandle`, `tenantId` and `taskRunId` but not
/// the coord session id, `QONTINUI_PINNED_SESSION_ID` is the PROVIDER session
/// id, and `x-coord-caller-session` carries `coord.agent_sessions.id` — three
/// different id spaces, none of them `coord.sessions.id`.
///
/// READ-ONLY, and O(1): the lookup is the same in-process closure already
/// installed for the restore-record emitter at `src-tauri/src/main.rs:3527` —
/// `tm.get(terminal_id).and_then(|s| s.coord_session_id())`. It mutates
/// nothing, registers nothing and cannot create a binding; it only reports one
/// the runner already holds.
///
/// AUTH POSTURE: identical to every other `/terminals/*` route — the API binds
/// the IPv4 loopback only and these routes carry no further gate. This one is
/// strictly less sensitive than its neighbours (`POST /terminals/{id}/write`
/// reaches a PTY's stdin; this returns one opaque uuid), so it deliberately
/// does not invent an auth path the family does not have.
pub async fn get_coord_session_handler(
    State(state): State<Arc<ApiState>>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    coord_session_for(&get_terminal_manager(&state), &id)
}

/// The lookup + response of `GET /terminals/{id}/coord-session` against a
/// bare [`TerminalManager`] — the handler's whole body, callable from a test
/// that has no `ApiState`.
pub(crate) fn coord_session_for(
    terminal_manager: &TerminalManager,
    id: &str,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    // `map` (not `and_then`) on purpose: it keeps "no such terminal" and "no
    // coord session id on that terminal" distinguishable, which is the whole
    // difference between the 404 and the `null` arm.
    let lookup = terminal_manager.get(id).map(|s| s.coord_session_id());
    coord_session_response(id, lookup)
}

/// GET /terminals/transport-stats — the terminal output transport counters
/// (plan `2026-09-20-terminal-output-transport-is-unmeasured-encoded-broadcast`
/// Phase 1). What each counter measures is documented on
/// [`crate::terminal::transport_stats`]. Read-only; process-global.
pub async fn get_transport_stats_handler(
) -> Json<ApiResponse<crate::terminal::transport_stats::TransportSnapshot>> {
    Json(ApiResponse::success(
        crate::terminal::transport_stats::snapshot(),
    ))
}

/// POST /terminals/transport-stats — zero the counters and return the
/// snapshot they held just before, so a harness gets one clean measurement
/// window per reset without a separate read.
pub async fn reset_transport_stats_handler(
) -> Json<ApiResponse<crate::terminal::transport_stats::TransportSnapshot>> {
    Json(ApiResponse::success(
        crate::terminal::transport_stats::reset(),
    ))
}

/// `GET /terminals/agent-state` — what the agent in each live terminal is
/// doing, how the runner knows, and whether its hooks arrive
/// ([`crate::terminal::agent_state`]). The same rows the Tauri command
/// `get_terminal_agent_states` returns.
pub async fn list_agent_states_handler(
    State(state): State<Arc<ApiState>>,
) -> Json<ApiResponse<Vec<crate::terminal::agent_state::TerminalAgentState>>> {
    let tm = get_terminal_manager(&state);
    Json(ApiResponse::success(
        crate::terminal::agent_state::read_all(&tm),
    ))
}

/// `GET /terminals/cli-profiles` — every AI-CLI profile the runner knows
/// (plan
/// `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
/// Phase 4). The same data the Tauri command `terminal_cli_profiles` returns,
/// so a headless runner or a remote webview reads the manifest the local
/// frontend does. Static, read-only, and carries no session or account data.
pub async fn list_cli_profiles_handler(
) -> Json<ApiResponse<&'static [qontinui_types::cli_session::CliProfile]>> {
    Json(ApiResponse::success(qontinui_runner_lib::cli_profile::all()))
}

/// `GET /terminals/{id}/failures` — the session failures currently active for
/// terminal `id` (plan
/// `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
/// Phase 7), so a headless consumer does not depend on having been subscribed
/// to the `session-failure` event. An empty list means none is active — the
/// store holds every failure the runner has recorded and not yet seen cleared
/// by evidence. Read-only; carries the same data the event does.
pub async fn get_failures_handler(
    Path(id): Path<String>,
) -> Json<ApiResponse<Vec<qontinui_types::cli_session::SessionFailure>>> {
    Json(ApiResponse::success(
        crate::session::failure_recovery::active(&id),
    ))
}

// ============================================================================
// Routes
// ============================================================================

/// Create routes for this module.
pub fn routes() -> axum::Router<Arc<ApiState>> {
    use axum::routing::{delete, get, post};

    axum::Router::new()
        .route(
            "/terminals",
            get(list_terminals_handler).post(create_terminal_detached),
        )
        // Page-centric grouping of live terminals (which sessions on which page).
        .route("/terminal-pages", get(list_terminal_pages_handler))
        // Transport counters. A literal segment, registered before the
        // `/terminals/{id}/…` family; axum's router prefers a static segment
        // over a `{id}` capture regardless of order, and
        // `transport_stats_route_is_not_captured_by_the_id_routes` pins it.
        .route(
            "/terminals/transport-stats",
            get(get_transport_stats_handler).post(reset_transport_stats_handler),
        )
        // The per-CLI profile manifest. A static segment, so axum matches it
        // ahead of `/terminals/{id}` (which registers DELETE only).
        .route("/terminals/cli-profiles", get(list_cli_profiles_handler))
        .route("/terminals/agent-state", get(list_agent_states_handler))
        .route("/terminals/{id}/write", post(write_terminal_handler))
        .route("/terminals/{id}/buffer", get(get_buffer_handler))
        // Alias — the cheatsheet and intuition both reach for `/output`.
        // Same handler, no behavior difference.
        .route("/terminals/{id}/output", get(get_buffer_handler))
        // Late-bind lookup for the agent's own SessionStart hook — the coord
        // session id mirrored onto this terminal, or `null` when none is bound
        // yet. Read-only. Phase 2 of
        // `2026-08-30-agent-status-hook-reports-into-a-void`; the client half
        // (`qontinui-claude-config#603`, `scripts/session-id-stamp.sh`) probes
        // this literal path, so DO NOT rename it without changing that hook.
        .route(
            "/terminals/{id}/coord-session",
            get(get_coord_session_handler),
        )
        .route("/terminals/{id}/submit-prompt", post(submit_prompt_handler))
        // Active session failures (Phase 7 of the CLI-profile plan).
        .route("/terminals/{id}/failures", get(get_failures_handler))
        .route("/terminals/{id}/resize", post(resize_terminal_handler))
        // Move a terminal onto a different page (axum 0.8 `{id}` brace syntax).
        .route("/terminals/{id}/move", post(move_terminal_handler))
        .route("/terminals/{id}/ws", get(ws_terminal_handler))
        .route("/terminals/{id}", delete(close_terminal_handler))
}

/// Static `(method, path)` tuples for every route [`routes`] registers.
///
/// Exists so `mcp::relay_path_policy` can be asserted against the REAL route
/// table rather than against a list somebody remembered to keep in step: the
/// tests below pin that every entry here is refused over the `http_request`
/// relay arm, and that the distinct paths here match the number of route
/// registrations in this file — so a terminal route added later is closed by
/// default AND cannot slip past the enumeration silently (review round 2,
/// finding 1).
pub fn route_entries() -> &'static [(&'static str, &'static str)] {
    &[
        ("GET", "/terminals"),
        ("POST", "/terminals"),
        ("GET", "/terminal-pages"),
        ("GET", "/terminals/transport-stats"),
        ("POST", "/terminals/transport-stats"),
        ("GET", "/terminals/cli-profiles"),
        ("GET", "/terminals/agent-state"),
        ("POST", "/terminals/{id}/write"),
        ("GET", "/terminals/{id}/buffer"),
        ("GET", "/terminals/{id}/output"),
        ("GET", "/terminals/{id}/coord-session"),
        ("POST", "/terminals/{id}/submit-prompt"),
        ("GET", "/terminals/{id}/failures"),
        ("POST", "/terminals/{id}/resize"),
        ("POST", "/terminals/{id}/move"),
        ("GET", "/terminals/{id}/ws"),
        ("DELETE", "/terminals/{id}"),
    ]
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// `GET /terminal-pages` serves the registered labels and order (plan
    /// `2026-11-08-save-per-tab-runner-session-lists-on-sessions-page-kept-14-days`,
    /// Phase 1 step 5): registered pages first, in registered order, then an
    /// unregistered page with `label`/`order` null; a registered page with no
    /// live terminal is not listed. Before any registration every page is
    /// unlabelled and `labelsRegistered` is false.
    #[test]
    fn terminal_pages_serve_registered_labels_in_registered_order() {
        use crate::terminal::layout::{PageLabels, RegisteredPage};
        let entry = |id: &str| TerminalPageEntry {
            id: id.to_string(),
            title: format!("title {id}"),
            is_alive: true,
            claude_session_id: None,
            conversation_name: None,
            conversation_label: "no conversation bound".to_string(),
            activity_title: None,
        };
        let grouped = || -> BTreeMap<String, Vec<TerminalPageEntry>> {
            [
                ("p-a".to_string(), vec![entry("t1")]),
                ("p-b".to_string(), vec![entry("t2"), entry("t3")]),
                ("p-stray".to_string(), vec![entry("t4")]),
            ]
            .into()
        };
        let at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(1_794_128_400_000).unwrap();
        let page = |id: &str, label: &str, order: u32| RegisteredPage {
            page_id: id.to_string(),
            label: Some(label.to_string()),
            order,
            window: None,
        };
        let labels = PageLabels::new(
            vec![
                page("p-b", "Bravo", 0),
                page("p-empty", "Empty", 1),
                page("p-a", "Alpha", 2),
            ],
            at,
        );

        let body = serde_json::to_value(terminal_pages_response(grouped(), &labels)).unwrap();
        assert_eq!(body["labelsRegistered"], true);
        assert_eq!(body["labelsRegisteredAt"], "2026-11-08T09:00:00.000Z");
        let pages: Vec<(String, serde_json::Value, serde_json::Value, u64)> = body["pages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["pageId"].as_str().unwrap().to_string(),
                    p["label"].clone(),
                    p["order"].clone(),
                    p["terminalCount"].as_u64().unwrap(),
                )
            })
            .collect();
        let expected: Vec<(String, serde_json::Value, serde_json::Value, u64)> = vec![
            ("p-b".to_string(), "Bravo".into(), 0.into(), 2),
            ("p-a".to_string(), "Alpha".into(), 2.into(), 1),
            (
                "p-stray".to_string(),
                serde_json::Value::Null,
                serde_json::Value::Null,
                1,
            ),
        ];
        assert_eq!(pages, expected);

        let before =
            serde_json::to_value(terminal_pages_response(grouped(), &PageLabels::default()))
                .unwrap();
        assert_eq!(before["labelsRegistered"], false);
        assert!(before["labelsRegisteredAt"].is_null());
        let ids: Vec<&str> = before["pages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                assert!(p["label"].is_null() && p["order"].is_null(), "{p}");
                p["pageId"].as_str().unwrap()
            })
            .collect();
        assert_eq!(ids, vec!["p-a", "p-b", "p-stray"]);
    }

    /// `GET /terminals` rows: every `TerminalInfo` key unchanged, plus the
    /// camelCase `permissionRequestHook` — the contract
    /// `qontinui-claude-config` reads.
    #[test]
    fn terminal_list_rows_carry_permission_request_hook_beside_the_schema_keys() {
        use crate::session::claude_hook::PermissionRequestHook;
        let info = |id: &str, created_at: u64| crate::terminal::types::TerminalInfo {
            id: id.to_string(),
            title: "Terminal 1".to_string(),
            pid: Some(42),
            cols: 80,
            rows: 24,
            working_dir: "/w".to_string(),
            is_alive: true,
            exit_code: None,
            created_at,
            total_bytes_produced: 7,
            page_id: "default".to_string(),
        };
        let rows = terminal_list_entries(
            vec![
                (info("t-reg", 1), PermissionRequestHook::Registered),
                (info("t-abs", 2), PermissionRequestHook::Absent),
            ],
            &std::collections::HashMap::new(),
        );
        let v = serde_json::to_value(&rows).unwrap();
        assert_eq!(v[0]["permissionRequestHook"], "registered");
        assert_eq!(v[1]["permissionRequestHook"], "absent");
        // The shared schema's own keys are flattened in, unchanged.
        let plain = serde_json::to_value(info("t-reg", 1)).unwrap();
        for (key, value) in plain.as_object().unwrap() {
            assert_eq!(&v[0][key], value, "{key}");
        }
        assert_eq!(
            v[0].as_object().unwrap().len(),
            plain.as_object().unwrap().len() + 1,
            "exactly one key added"
        );
    }

    /// Plan 2026-11-24 D7: a fallback pane's row carries `holder: false` and
    /// the machine-readable reason; a holder pane `holder: true`; a remote
    /// mirror (no state) none of the keys.
    #[test]
    fn terminal_rows_carry_the_structured_holder_state() {
        use crate::session::claude_hook::PermissionRequestHook;
        use crate::terminal::daemon_pane_io::{HolderState, NotUpgradeSafe};
        let info = |id: &str| crate::terminal::types::TerminalInfo {
            id: id.to_string(),
            title: "T".to_string(),
            pid: None,
            cols: 80,
            rows: 24,
            working_dir: "/w".to_string(),
            is_alive: true,
            exit_code: None,
            created_at: 1,
            total_bytes_produced: 0,
            page_id: "default".to_string(),
        };
        let states = std::collections::HashMap::from([
            (
                "t-fallback".to_string(),
                Some(HolderState::in_process(NotUpgradeSafe::HolderSpawnFailed {
                    kind: "child_enoent".into(),
                    detail: "PTY holder spawn failed: …".into(),
                })),
            ),
            ("t-holder".to_string(), Some(HolderState::holder(None))),
            ("t-remote".to_string(), None),
        ]);
        let rows = terminal_list_entries(
            vec![
                (info("t-fallback"), PermissionRequestHook::Absent),
                (info("t-holder"), PermissionRequestHook::Absent),
                (info("t-remote"), PermissionRequestHook::Absent),
            ],
            &states,
        );
        let v = serde_json::to_value(&rows).unwrap();
        assert_eq!(v[0]["holder"], false);
        assert_eq!(v[0]["upgradeSafe"], false);
        assert_eq!(v[0]["notUpgradeSafe"]["reason"], "holder_spawn_failed");
        assert_eq!(v[0]["notUpgradeSafe"]["kind"], "child_enoent");
        assert_eq!(v[1]["holder"], true);
        assert_eq!(v[1]["upgradeSafe"], true);
        assert!(v[1]["notUpgradeSafe"].is_null());
        assert!(v[2].get("holder").is_none(), "{}", v[2]);
    }

    /// The handler serves the rows from the hook-aware listing, not the bare
    /// `list()` (which a rename could silently revert to).
    #[test]
    fn the_list_handler_serves_the_hook_aware_rows() {
        let src = include_str!("terminals.rs");
        let body = src
            .split_once("pub async fn list_terminals_handler(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(
            body.contains("list_with_permission_request_hooks_and_holder_states()"),
            "{body}"
        );
    }

    // ── Phase 4 (plan 2026-10-27-click-resume-forks-a-live-conversation-
    //    and-pane-titles-hide-its-identity): the conversation label ──────

    fn info(id: &str, page: &str, title: &str) -> TerminalInfo {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": title,
            "pid": null,
            "cols": 80,
            "rows": 24,
            "workingDir": "C:/repo",
            "isAlive": true,
            "exitCode": null,
            "createdAt": 0,
            "totalBytesProduced": 0,
            "pageId": page,
        }))
        .expect("a TerminalInfo deserializes")
    }

    fn open_record(id: &str, terminal: &str, title: Option<&str>) -> TerminalSessionRecord {
        serde_json::from_value(serde_json::json!({
            "claudeSessionId": id,
            "pageId": "p1",
            "zoneIndex": 0,
            "title": title,
            "terminalId": terminal,
            "openedAt": 0,
            "lastSeenAt": 0,
            "state": "open",
        }))
        .expect("a minimal record deserializes")
    }

    #[test]
    fn terminal_pages_entries_lead_with_the_conversation_label() {
        let records: HashMap<String, TerminalSessionRecord> = [(
            "t-lead".to_string(),
            open_record(
                "9b40e22d-deec-415c-9379-5f85ae994ad8",
                "t-lead",
                Some("maxim"),
            ),
        )]
        .into_iter()
        .collect();
        let activity: HashMap<String, String> =
            [("t-lead".to_string(), "Fix Phase 5b round 11".to_string())]
                .into_iter()
                .collect();
        let resp = group_terminal_pages(
            vec![
                info("t-lead", "p1", "claude 9b40e22d"),
                info("t-shell", "p1", "Terminal 2"),
            ],
            &records,
            &activity,
            &crate::terminal::layout::PageLabels::default(),
        );
        let wire = serde_json::to_value(&resp).unwrap();
        let rows = wire["pages"][0]["terminals"].as_array().unwrap();
        assert_eq!(rows.len(), 2);

        let lead = &rows[0];
        assert_eq!(lead["id"], "t-lead");
        assert_eq!(
            lead["claudeSessionId"],
            "9b40e22d-deec-415c-9379-5f85ae994ad8"
        );
        assert_eq!(lead["conversationName"], "maxim");
        assert_eq!(lead["conversationLabel"], "maxim · 9b40e22d");
        assert_eq!(lead["activityTitle"], "Fix Phase 5b round 11");
        assert_eq!(
            lead["title"], "claude 9b40e22d",
            "the display title is unchanged"
        );

        let shell = &rows[1];
        assert_eq!(shell["conversationLabel"], "no conversation bound");
        for absent in ["claudeSessionId", "conversationName", "activityTitle"] {
            assert!(
                shell.get(absent).is_none(),
                "{absent} is omitted for a plain shell"
            );
        }
    }

    /// An authoritative open row, as the spawn-time identity seam and the
    /// session-open hook write it.
    fn seam_record(id: &str, terminal: &str) -> TerminalSessionRecord {
        let mut rec = open_record(id, terminal, Some(id));
        rec.origin =
            Some(crate::session::session_lifecycle_store::ORIGIN_AUTHORITATIVE.to_string());
        rec
    }

    /// A pane whose operator ran `/resume` keeps its own confirmed row open
    /// beside the resumed one, and `/terminal-pages` must name the RANKED row
    /// — the one `find_confirmed_open_by_terminal` (and so the webview's
    /// `sessionIdsByTerminal`) returns — on every pane. Without the fix the
    /// map was `open_records()` collected by terminal id, which keeps
    /// whichever of the two rows the store's `HashMap` iterates last: an
    /// independent coin flip per pane, so across 32 panes it names the
    /// resumed row everywhere with probability 2^-32.
    #[test]
    fn terminal_pages_bind_each_pane_to_its_ranked_confirmed_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let mut terminals = Vec::new();
        for n in 0..32 {
            let term = format!("t-{n:02}");
            // The pane's own session first, then the resumed one: both
            // confirmed, the resumed one's SessionStart hook the later.
            for id in [format!("pane-{n:02}"), format!("resumed-{n:02}")] {
                store.record_open(seam_record(&id, &term));
                store.confirm_session(&id);
                store.note_session_start_hook(&id);
            }
            assert_eq!(
                store.get(&format!("pane-{n:02}")).unwrap().state,
                "open",
                "precondition: the pane's own row stays open beside the resumed one"
            );
            terminals.push(info(&term, "p1", "claude"));
        }

        let records = confirmed_records_by_terminal(Some(&store), &terminals);
        assert_eq!(records.len(), 32);
        for n in 0..32 {
            let term = format!("t-{n:02}");
            assert_eq!(records[&term].claude_session_id, format!("resumed-{n:02}"));
            assert_eq!(
                Some(records[&term].claude_session_id.clone()),
                store
                    .find_confirmed_open_by_terminal(&term)
                    .map(|r| r.claude_session_id),
                "the HTTP surface agrees with the webview's lookup on {term}"
            );
        }

        let resp = group_terminal_pages(
            terminals,
            &records,
            &HashMap::new(),
            &crate::terminal::layout::PageLabels::default(),
        );
        let wire = serde_json::to_value(&resp).unwrap();
        assert_eq!(wire["pages"][0]["terminals"].as_array().unwrap().len(), 32);
        for row in wire["pages"][0]["terminals"].as_array().unwrap() {
            let n = row["id"].as_str().unwrap().trim_start_matches("t-");
            assert_eq!(row["claudeSessionId"], format!("resumed-{n}"));
            assert_eq!(row["conversationName"], format!("resumed-{n}"));
        }
    }

    /// The spawn-time identity seam writes a provisional open row for EVERY
    /// terminal, a plain shell included. That row must not bind a
    /// conversation: the entry omits `claudeSessionId` and `conversationName`
    /// and reads `no conversation bound`, as the field docs say and as the
    /// webview's confirmed `sessionIdsByTerminal` has it. Without the fix the
    /// map admitted every open row, so this entry carried the seam's minted id
    /// and a `Terminal 2 · seam-she` label — deterministically.
    #[test]
    fn a_plain_shells_provisional_seam_row_binds_no_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let mut seam = seam_record("seam-shell-0001", "t-shell");
        seam.title = Some("Terminal 2".to_string());
        store.record_open(seam);
        assert!(
            store
                .open_records()
                .iter()
                .any(|r| r.terminal_id == "t-shell" && r.confirmed_at.is_none()),
            "precondition: the provisional row is open on the shell's terminal"
        );

        let terminals = vec![info("t-shell", "p1", "Terminal 2")];
        let records = confirmed_records_by_terminal(Some(&store), &terminals);
        assert!(records.is_empty(), "{records:?}");

        let resp = group_terminal_pages(
            terminals,
            &records,
            &HashMap::new(),
            &crate::terminal::layout::PageLabels::default(),
        );
        let wire = serde_json::to_value(&resp).unwrap();
        let shell = &wire["pages"][0]["terminals"][0];
        assert_eq!(shell["id"], "t-shell");
        assert_eq!(shell["conversationLabel"], "no conversation bound");
        for absent in ["claudeSessionId", "conversationName"] {
            assert!(
                shell.get(absent).is_none(),
                "{absent} is omitted for a plain shell: {shell}"
            );
        }
    }

    /// The pages handler builds its map with the confirmed, ranked selector —
    /// not the bare `open_records()` collection a later edit could restore.
    #[test]
    fn the_pages_handler_binds_confirmed_ranked_rows() {
        let src = include_str!("terminals.rs");
        let body = src
            .split_once("pub async fn list_terminal_pages_handler(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(body.contains("confirmed_records_by_terminal("), "{body}");
        assert!(!body.contains("open_records()"), "{body}");
    }

    #[test]
    fn get_terminals_rows_carry_activity_title_beside_title() {
        let activity: HashMap<String, String> = [
            ("t-1".to_string(), "Review the diff".to_string()),
            ("t-blank".to_string(), "   ".to_string()),
        ]
        .into_iter()
        .collect();
        use crate::session::claude_hook::PermissionRequestHook;
        // The handler's own row builder, over the handler's own entry type.
        let rows = list_entries_with_activity(
            terminal_list_entries(
                vec![
                    (info("t-1", "p", "maxim"), PermissionRequestHook::Registered),
                    (info("t-blank", "p", "x"), PermissionRequestHook::Absent),
                    (info("t-2", "p", "y"), PermissionRequestHook::Absent),
                ],
                &HashMap::new(),
            ),
            &activity,
        );
        assert_eq!(rows[0]["title"], "maxim");
        assert_eq!(rows[0]["activityTitle"], "Review the diff");
        assert!(
            rows[1].get("activityTitle").is_none(),
            "a blank activity is not a title"
        );
        assert!(rows[2].get("activityTitle").is_none());
        assert_eq!(rows[2]["id"], "t-2", "the TerminalInfo fields are kept");
        assert_eq!(
            rows[0]["permissionRequestHook"],
            PermissionRequestHook::Registered.as_str(),
            "the hook field is kept"
        );
    }

    /// N4 (review of plan 2026-09-10). `POST /terminals` answers a tenant this
    /// runner holds no credential for with a 400 naming the pairing command —
    /// before any allocation — and a malformed one with a 400 too.
    #[test]
    fn post_terminals_refuses_an_unpaired_spawn_tenant_with_a_400() {
        let amb = crate::test_env::isolated_ambient();
        let (a, b) = (uuid::Uuid::from_u128(0xA1), uuid::Uuid::from_u128(0xB2));
        amb.write_active_tenant_id(a);
        crate::auth::AuthManager::new()
            .store_tenant_device_jwt(&a, "header.payload.signature")
            .unwrap();

        let admit = |raw: Option<&str>| {
            crate::commands::terminal::admit_spawn_tenant(raw).map_err(spawn_tenant_refused)
        };
        let (status, Json(body)) = admit(Some(&b.to_string())).expect_err("unpaired → refused");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Finding 9f2a0a0d: the code is the refusal's own, not status-derived.
        assert_eq!(body.code.as_deref(), Some("TERMINAL_TENANT_NOT_PAIRED"));
        let text = serde_json::to_string(&body).unwrap();
        assert!(text.contains("terminal:tenant_not_paired"), "{text}");
        assert!(
            text.contains("qontinui_profile device pair --tenant-id"),
            "{text}"
        );

        let (status, Json(body)) = admit(Some("not-a-uuid")).unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body.code.as_deref(), Some("TERMINAL_TENANT_INVALID"));
        assert_eq!(admit(Some(&a.to_string())).ok(), Some(Some(a)));
        assert_eq!(admit(None).ok(), Some(None));
    }

    /// Plan 2026-10-10 Phase 2: `editSiblings` and `edit_siblings` both reach
    /// the field, and an absent one is empty.
    #[test]
    fn create_terminal_request_accepts_edit_siblings_both_spellings() {
        let camel: CreateTerminalRequest = serde_json::from_value(serde_json::json!({
            "intentRepo": "qontinui-coord",
            "editSiblings": ["qontinui-schemas"]
        }))
        .unwrap();
        assert_eq!(camel.edit_siblings, vec!["qontinui-schemas".to_string()]);
        let snake: CreateTerminalRequest = serde_json::from_value(serde_json::json!({
            "intent_repo": "qontinui-coord",
            "edit_siblings": ["qontinui/qontinui-schemas"]
        }))
        .unwrap();
        assert_eq!(
            snake.edit_siblings,
            vec!["qontinui/qontinui-schemas".to_string()]
        );
        let none: CreateTerminalRequest =
            serde_json::from_value(serde_json::json!({ "intentRepo": "qontinui-coord" })).unwrap();
        assert!(none.edit_siblings.is_empty());
    }

    /// Vet V8/V9: a bad element is a typed 400 `invalid_edit_sibling`, decided
    /// before any allocation.
    #[test]
    fn create_terminal_refuses_a_bad_edit_sibling_with_a_typed_400() {
        let refusal = crate::agent_worktree::edit_sibling::validate_spawn_edit_siblings(
            Some("qontinui-coord"),
            &["..".to_string()],
        )
        .unwrap_err();
        let (status, Json(body)) = edit_sibling_bad_request(refusal);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body.code.as_deref(), Some("invalid_edit_sibling"));
        assert!(!body.success);
        let refusal = crate::agent_worktree::edit_sibling::validate_spawn_edit_siblings(
            None,
            &["qontinui-schemas".to_string()],
        )
        .unwrap_err();
        let (status, Json(body)) = edit_sibling_bad_request(refusal);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body.code.as_deref(), Some("invalid_edit_sibling"));
    }

    /// Finding 9f2a0a0d, the other arms: an unreadable credential store is
    /// UNKNOWN, so 503 with its own code, and a text outside the
    /// `terminal:tenant_` family keeps the untyped 400 rather than a made-up code.
    #[test]
    fn spawn_tenant_refusal_code_and_status_follow_the_refusal_kind() {
        let (status, Json(body)) = spawn_tenant_refused(
            "terminal:tenant_credential_store_unreadable: tenant x: io error".to_string(),
        );
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body.code.as_deref(),
            Some("TERMINAL_TENANT_CREDENTIAL_STORE_UNREADABLE")
        );

        let (status, Json(body)) = spawn_tenant_refused(
            "terminal:tenant_workdir_declares_other_tenant: /w/.mcp.json".to_string(),
        );
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body.code.as_deref(),
            Some("TERMINAL_TENANT_WORKDIR_DECLARES_OTHER_TENANT")
        );

        let (status, Json(body)) = spawn_tenant_refused("something else".to_string());
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body.code, None);
    }

    /// The precheck cannot judge a cwd, so `WorkdirDeclaresOtherTenant` only
    /// ever reaches this door as a failed `terminal_manager.create`. Every text
    /// here is the real refusal's `Display`, the same string the identity seam
    /// returns, so the typed answer cannot drift from what the seam says.
    #[test]
    fn a_refusal_from_the_spawn_keeps_its_typed_answer() {
        use crate::coord_mcp::{DeclaredWorkdirKey, SpawnTenantRefusal};
        let tenant = uuid::Uuid::from_u128(0xE7E7_0000_0000_4000_8000_0000_0000_00E7);

        let refusal = SpawnTenantRefusal::WorkdirDeclaresOtherTenant {
            tenant,
            declared_file: std::path::PathBuf::from("/w/.mcp.json"),
            declared: DeclaredWorkdirKey::NotLive,
        };
        let text = refusal.to_string();
        let (status, Json(body)) = terminal_spawn_failed(text.clone());
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body.code.as_deref(),
            Some("TERMINAL_TENANT_WORKDIR_DECLARES_OTHER_TENANT")
        );
        assert_eq!(
            body.error.as_deref(),
            Some(text.as_str()),
            "the refusal names its own heal, unwrapped"
        );

        let refusal = SpawnTenantRefusal::NotPaired { tenant };
        let (status, Json(body)) = terminal_spawn_failed(refusal.to_string());
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body.code.as_deref(), Some("TERMINAL_TENANT_NOT_PAIRED"));

        let refusal = SpawnTenantRefusal::CredentialStoreUnreadable {
            tenant,
            error: "io error".to_string(),
        };
        let (status, Json(body)) = terminal_spawn_failed(refusal.to_string());
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body.code.as_deref(),
            Some("TERMINAL_TENANT_CREDENTIAL_STORE_UNREADABLE")
        );
    }

    /// The resource guard's and the trust gate's refusals reach this door as
    /// plain text too. Each case below is built by its real producer's format
    /// (the guard's prefix, the gate's own `refusal()`), so a reworded producer
    /// cannot drift away from the answer silently.
    #[test]
    fn a_resource_guard_or_trust_gate_refusal_keeps_a_typed_answer() {
        use crate::claude_session::trust_gate::{
            annotate_unread_dial, DialResolution, TrustGateDecision,
        };
        let blocked = || TrustGateDecision::SpawnBlocked {
            rule: "ask-first",
            failed: vec!["coord_worktree_row=failed".to_string()],
        };
        let guard = format!(
            "{}thread_count: Not starting a new terminal session: over the ceiling.",
            crate::resource_guard::CRITICAL_REFUSAL_PREFIX
        );
        let standing = blocked().refusal().expect("a block renders a refusal");
        let unread = annotate_unread_dial(
            blocked(),
            &DialResolution::Unresolved {
                error: "coord timed out".to_string(),
            },
        )
        .refusal()
        .expect("a block renders a refusal");

        for (text, status, code) in [
            (
                guard,
                StatusCode::SERVICE_UNAVAILABLE,
                "RESOURCE_GUARD_CRITICAL",
            ),
            (standing, StatusCode::CONFLICT, "SPAWN_BLOCKED"),
            (
                unread,
                StatusCode::SERVICE_UNAVAILABLE,
                "SPAWN_BLOCKED_DIAL_UNREAD",
            ),
        ] {
            let (got, Json(body)) = terminal_spawn_failed(text.clone());
            assert_eq!(got, status, "{text}");
            assert_eq!(body.code.as_deref(), Some(code), "{text}");
            assert_eq!(body.error.as_deref(), Some(text.as_str()));
        }
    }

    /// A create failure outside the refusal family is still the runner's fault,
    /// and a text merely mentioning the family mid-string is not a refusal.
    #[test]
    fn any_other_spawn_failure_stays_an_untyped_500() {
        for text in [
            "Failed to open PTY: out of ptys",
            "wrapped: terminal:tenant_not_paired: elsewhere",
            "wrapped: resource_guard:critical:thread_count: elsewhere",
            "wrapped: spawn_blocked (ask-first): elsewhere",
        ] {
            let (status, Json(body)) = terminal_spawn_failed(text.to_string());
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body.code, None);
            assert_eq!(
                body.error,
                Some(format!("Failed to create terminal: {text}"))
            );
        }
    }

    /// Finding 659b574a's defect class on this door: a `tenant` key the struct
    /// did not know was dropped, spawning on the machine default.
    /// provision-session takes the same spelling, so a caller moving between
    /// the two doors selects the tenant on both.
    #[test]
    fn create_terminal_request_selects_the_tenant_under_every_spelling() {
        for key in ["tenantId", "tenant_id", "tenant"] {
            let req: CreateTerminalRequest =
                serde_json::from_value(serde_json::json!({ key: "t-1" })).unwrap();
            assert_eq!(req.tenant_id.as_deref(), Some("t-1"), "{key}");
        }
        assert!(
            serde_json::from_value::<CreateTerminalRequest>(serde_json::json!({
                "tenantId": "t-1",
                "tenant": "t-2",
            }))
            .is_err(),
            "two spellings at once is a duplicate field, never a silent pick"
        );
    }

    #[test]
    fn strip_ansi_removes_sgr_color_codes() {
        // Red foreground + reset around "hi".
        let input = "\x1b[31mhi\x1b[0m";
        assert_eq!(strip_ansi(input), "hi");
    }

    #[test]
    fn strip_ansi_removes_cursor_movement() {
        // Cursor up + clear-line, common in TUI redraws.
        let input = "before\x1b[2A\x1b[2Kafter";
        assert_eq!(strip_ansi(input), "beforeafter");
    }

    #[test]
    fn strip_ansi_removes_osc_title() {
        // OSC 0; — set window title — terminated by BEL.
        let input = "\x1b]0;My Title\x07hello";
        assert_eq!(strip_ansi(input), "hello");
    }

    // The bracketed-paste / OSC-ST / DCS / unterminated-sequence assertions
    // this NOTE used to defer now live on the canonical function itself, in
    // `crate::terminal` (plan
    // 2026-08-28-text-framing-escapes-outside-the-pty-choke-point, Phase 2).

    #[test]
    fn strip_ansi_preserves_newlines_tabs_cr() {
        let input = "line1\nline2\tcol\rback";
        assert_eq!(strip_ansi(input), "line1\nline2\tcol\rback");
    }

    #[test]
    fn strip_ansi_drops_other_control_bytes() {
        // BEL and NUL should be dropped; \n preserved.
        let input = "a\x07b\x00c\nd";
        assert_eq!(strip_ansi(input), "abc\nd");
    }

    #[test]
    fn strip_ansi_handles_empty_and_plain() {
        assert_eq!(strip_ansi(""), "");
        assert_eq!(strip_ansi("plain text"), "plain text");
    }

    #[test]
    fn strip_ansi_handles_realistic_prompt_redraw() {
        // Roughly what Claude Code emits while redrawing a prompt:
        // hide cursor, move, clear line, set color, text, reset, show cursor.
        let input = "\x1b[?25l\x1b[1;1H\x1b[2K\x1b[36m> \x1b[0mready\x1b[?25h";
        assert_eq!(strip_ansi(input), "> ready");
    }
    // -----------------------------------------------------------------
    // D6: `POST /terminals` must not drop a snake_case `working_dir`.
    // -----------------------------------------------------------------

    #[test]
    fn create_request_accepts_snake_case_working_dir() {
        let req: CreateTerminalRequest =
            serde_json::from_str(r#"{"working_dir":"C:/qontinui-root"}"#).unwrap();
        assert_eq!(req.working_dir.as_deref(), Some("C:/qontinui-root"));
    }

    #[test]
    fn create_request_still_accepts_camel_case_working_dir() {
        let req: CreateTerminalRequest =
            serde_json::from_str(r#"{"workingDir":"C:/qontinui-root"}"#).unwrap();
        assert_eq!(req.working_dir.as_deref(), Some("C:/qontinui-root"));
    }

    #[test]
    fn create_request_accepts_both_spellings_of_every_multiword_field() {
        let snake: CreateTerminalRequest = serde_json::from_str(
            r#"{"page_id":"p1","initial_command":"echo hi","intent_repo":"qontinui-runner"}"#,
        )
        .unwrap();
        assert_eq!(snake.page_id.as_deref(), Some("p1"));
        assert_eq!(snake.initial_command.as_deref(), Some("echo hi"));
        assert_eq!(snake.intent_repo.as_deref(), Some("qontinui-runner"));

        let camel: CreateTerminalRequest = serde_json::from_str(
            r#"{"pageId":"p1","initialCommand":"echo hi","intentRepo":"qontinui-runner"}"#,
        )
        .unwrap();
        assert_eq!(camel.page_id.as_deref(), Some("p1"));
        assert_eq!(camel.initial_command.as_deref(), Some("echo hi"));
        assert_eq!(camel.intent_repo.as_deref(), Some("qontinui-runner"));
    }

    #[test]
    fn move_request_accepts_both_spellings_of_page_id() {
        let snake: MoveTerminalRequest = serde_json::from_str(r#"{"page_id":"p2"}"#).unwrap();
        assert_eq!(snake.page_id.as_deref(), Some("p2"));
        let camel: MoveTerminalRequest = serde_json::from_str(r#"{"pageId":"p2"}"#).unwrap();
        assert_eq!(camel.page_id.as_deref(), Some("p2"));
    }

    // -----------------------------------------------------------------
    // GET /terminals/{id}/coord-session — plan
    // 2026-08-30-agent-status-hook-reports-into-a-void, Phase 2.
    // -----------------------------------------------------------------

    /// The success body, as the wire sees it.
    fn body_of(
        r: Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)>,
    ) -> serde_json::Value {
        serde_json::to_value(r.expect("expected a 200 arm").0).unwrap()
    }

    #[test]
    fn coord_session_reports_a_bound_id_as_a_uuid_string() {
        let id = uuid::Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let body = body_of(coord_session_response("term-1", Some(Some(id))));
        assert_eq!(body["success"], serde_json::json!(true));
        assert_eq!(body["data"]["terminal_id"], serde_json::json!("term-1"));
        assert_eq!(
            body["data"]["coord_session_id"],
            serde_json::json!("11111111-2222-3333-4444-555555555555"),
            "the id must be a plain uuid string — the client shape-gates on a \
             strict uuid regex and skips the bind on anything else"
        );
    }

    #[test]
    fn coord_session_reports_an_unbound_terminal_as_an_explicit_null_not_a_404() {
        // A terminal with no coord mirror yet is a normal state, and the hook
        // treats a null as "skip the bind". A 404 here would tell the caller
        // the terminal does not exist, which is false.
        let body = body_of(coord_session_response("term-2", Some(None)));
        assert_eq!(body["success"], serde_json::json!(true));
        assert_eq!(body["data"]["terminal_id"], serde_json::json!("term-2"));
        assert!(
            body["data"]["coord_session_id"].is_null(),
            "unbound must serialize as an explicit null, not an omitted field: {body}"
        );
        assert!(
            body["data"]
                .as_object()
                .unwrap()
                .contains_key("coord_session_id"),
            "the key must be present so a reader can tell 'not bound yet' from \
             'this route does not report it'"
        );
    }

    #[test]
    fn coord_session_404s_an_unknown_terminal() {
        let err = coord_session_response("nope", None)
            .err()
            .expect("unknown terminal must be an error arm");
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        let body = serde_json::to_value(err.1 .0).unwrap();
        assert_eq!(body["success"], serde_json::json!(false));
        assert_eq!(
            body["error"],
            serde_json::json!("Terminal not found: nope"),
            "same message shape as every other /terminals/{{id}}/* route"
        );
    }

    #[test]
    fn an_absent_terminal_produces_the_404_lookup_the_handler_passes_down() {
        // The handler's own lookup (`tm.get(&id).map(...)`) — an empty manager
        // yields `None`, which is the 404 arm above. Guards the `map` vs
        // `and_then` distinction the two 200 arms depend on.
        let tm = TerminalManager::new();
        let lookup = tm.get("no-such-terminal").map(|s| s.coord_session_id());
        assert!(lookup.is_none());
        assert!(coord_session_response("no-such-terminal", lookup).is_err());
    }

    #[test]
    fn create_request_omitting_working_dir_still_defaults_to_none() {
        // The alias must not manufacture a value — absence stays absence, so
        // the manager's project-root fallback keeps working.
        let req: CreateTerminalRequest = serde_json::from_str(r#"{"title":"t"}"#).unwrap();
        assert!(req.working_dir.is_none());
    }
    // ------------------------------------------------------------------
    // The relay path policy, against THIS module's real route table.
    //
    // Review round 2, finding 1: the typed `terminal_create` gate is defeated
    // by `backend_relay`'s `http_request` arm, which self-calls these routes
    // over loopback with a caller-chosen method, path and body. The policy
    // lives in `mcp::relay_path_policy` — since round 4 a TOTAL allowlist, so
    // these routes are refused by being unlisted rather than by being named.
    // What is pinned HERE is that the policy covers every route this module
    // actually registers, now and after the next one is added.
    // ------------------------------------------------------------------

    /// Not one route in this module is reachable over the `http_request` arm.
    #[test]
    fn no_terminal_route_is_reachable_over_the_http_relay() {
        use crate::mcp::relay_path_policy::{relay_path_verdict, RelayPathVerdict};
        for (method, path) in route_entries() {
            // The pattern as registered, and a concrete instance of it.
            let concrete = path.replace("{id}", "11111111-2222-3333-4444-555555555555");
            for candidate in [path.to_string(), concrete] {
                assert_eq!(
                    relay_path_verdict(method, &candidate),
                    RelayPathVerdict::NotAllowed,
                    "{method} {candidate} must not be reachable over the http_request relay"
                );
            }
        }
    }

    /// `/terminals/transport-stats` must reach its own handlers, not the
    /// `{id}` family (a terminal literally named `transport-stats` is not a
    /// thing this route should ever address). Built on the REAL path strings
    /// and the REAL GET handler; the `{id}` routes are stand-ins because
    /// `routes()` needs a full `ApiState`. POST is a stand-in too so this test
    /// does not zero the process-global counters other tests read.
    #[tokio::test]
    async fn transport_stats_route_is_not_captured_by_the_id_routes() {
        use axum::body::Body;
        use axum::http::{Method, Request};
        use axum::routing::{delete, get, post};
        use tower::ServiceExt;

        let app = axum::Router::new()
            .route(
                "/terminals/transport-stats",
                get(get_transport_stats_handler).post(|| async { "reset-handler" }),
            )
            .route("/terminals/{id}/write", post(|| async { "id-route" }))
            .route("/terminals/{id}/ws", get(|| async { "id-route" }))
            .route("/terminals/{id}", delete(|| async { "id-route" }));

        let call = |method: Method| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri("/terminals/transport-stats")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (status, String::from_utf8(bytes.to_vec()).unwrap())
            }
        };

        let (status, body) = call(Method::GET).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["success"], true);
        assert!(
            v.pointer("/data/frame_size_hist/counts").is_some(),
            "{body}"
        );

        let (status, body) = call(Method::POST).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "reset-handler"));

        // A method the literal route does not serve is a 405 on IT, not a
        // fall-through to `DELETE /terminals/{id}` closing a terminal.
        let (status, body) = call(Method::DELETE).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{body}");
    }

    /// `route_entries()` is the policy's view of this module, so it must not
    /// drift from `routes()`. Counted off the source of the `routes()` FUNCTION
    /// BODY rather than trusted: a registration added there without an entry
    /// here would leave a terminal route unclassified, which is exactly the
    /// fail-open the policy exists to prevent.
    ///
    /// Scoped to the function body deliberately — a first cut counted the whole
    /// file and was defeated by prose in a doc comment (including this one),
    /// which is a test that fails for a reason unrelated to what it claims.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn route_entries_covers_every_route_registration_in_this_file() {
        // Both built at runtime so this test's own source cannot match itself.
        let needle = format!(".{}(", "route");
        let fn_header = format!("pub fn {}() -> axum::Router<Arc<ApiState>> {{", "routes");
        let src = include_str!("terminals.rs");

        let start = src
            .find(fn_header.as_str())
            .expect("routes() signature — update this test if it changes");
        let body = &src[start..];
        // The function's own closing brace is the first one at column 0.
        let end = body
            .find("\n}")
            .expect("routes() must be closed by a brace at column 0");
        let registered = body[..end].matches(needle.as_str()).count();

        let mut paths: Vec<&str> = route_entries().iter().map(|(_, p)| *p).collect();
        paths.sort_unstable();
        paths.dedup();

        assert_eq!(
            paths.len(),
            registered,
            "route_entries() lists {} distinct paths but routes() registers {} — a new terminal \
             route must be added to route_entries() so the relay path policy classifies it",
            paths.len(),
            registered
        );
    }

    // ---- `?ack=false` buffer read (lifecycle plan Phase 81) ----------------

    /// A side-effect-free read leaves the acked counter where it was; a
    /// default read raises it to sent — the mutation partner: the same session
    /// and gap, the only difference the flag.
    #[test]
    fn an_ack_false_buffer_read_leaves_flow_control_untouched() {
        let session = crate::terminal::session::tests::make_test_session(std::sync::Arc::new(
            std::sync::Mutex::new(Vec::new()),
        ));
        session.count_sent_for_test(50_000);
        session.ack(10_000);
        assert_eq!(session.flow_counters_for_test(), (50_000, 10_000));

        assert!(!ack_buffer_read(&session, false));
        assert_eq!(
            session.flow_counters_for_test(),
            (50_000, 10_000),
            "an ack=false read moved the acked counter"
        );

        assert!(ack_buffer_read(&session, true));
        assert_eq!(
            session.flow_counters_for_test(),
            (50_000, 50_000),
            "a default read did not reset flow control"
        );
    }

    /// `ack` is absent (so a default read acks) unless the query names it.
    #[test]
    fn buffer_query_ack_defaults_to_absent() {
        let q: BufferQuery = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(q.ack, None);
        let q: BufferQuery = serde_json::from_value(serde_json::json!({"ack": false})).unwrap();
        assert_eq!(q.ack, Some(false));
    }
}
