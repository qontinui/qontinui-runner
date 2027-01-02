//! Heartbeat service for fleet registration.
//!
//! Periodically sends heartbeat to the web backend so the dev dashboard
//! can track all runner instances across machines.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::time::{interval, Duration};
use tracing::{debug, info, warn};

use serde::Serialize;

use crate::commands::AppState;
use crate::ui_error::UiError;

#[derive(Debug, Serialize)]
struct HeartbeatPayload {
    hostname: String,
    ip: String,
    port: u16,
    /// Reachability honesty (plan
    /// 2026-06-12-mobile-account-usage-error-recovery, runner P1): whether
    /// the advertised `ip:port` is actually served on a LAN-reachable
    /// (non-loopback) interface. Derived at bind time from the API
    /// listener's REAL local address (`AppState.api_lan_bound`, set in
    /// `mcp_api::start_server`) — currently always `false` because the
    /// runner API intentionally binds `127.0.0.1` only
    /// (`mcp_api::serve::api_addr`) while `ip` reports the machine's LAN IP.
    /// Consumers (backend fleet registry → mobile) should treat `false` as
    /// "do not dial `ip:port` directly; use a loopback path (adb reverse)
    /// or a proxy". Additive field — backends that don't know it ignore it.
    lan_reachable: bool,
    instance_name: Option<String>,
    os: String,
    os_version: Option<String>,
    running_task_count: u32,
    running_task_ids: Vec<String>,
    /// Phase 3J.2 — `"healthy"` if no UI error is tracked, `"errored"`
    /// when the React error boundary has reported an unhandled error that
    /// has not yet been cleared OR a fresh Rust crash dump is present
    /// (post-3J follow-up).
    derived_status: String,
    /// Phase 3J.2 — latest UI error snapshot. Serialized as `null` when no
    /// error is tracked (always present as a key so consumers can assume
    /// the shape).
    ui_error: Option<UiError>,
    /// Post-3J follow-up — most recent Rust crash dump surfaced by the
    /// startup scanner. `null` when no fresh dump is present. Independent
    /// of `ui_error`: non-unwinding panics abort the process before the
    /// React boundary can report them.
    recent_crash: Option<HeartbeatRecentCrash>,
    /// Phase 5 of the blocked-UI-thread plan — native message-loop liveness.
    /// See [`HeartbeatUiThread`]; `wedged: true` is the 2026-08-19 failure
    /// (window frozen, X button dead) that every other field reports as
    /// healthy.
    ui_thread: HeartbeatUiThread,
    /// RT6 of plan
    /// `2026-08-30-mobile-account-usage-relay-503-runner-runtime-starvation` —
    /// relay state rich enough to tell a FLAPPING relay from one that never
    /// connected. See [`HeartbeatRelay`].
    relay: HeartbeatRelay,
    /// `app-rt` starvation HISTORY (plan
    /// `2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns`,
    /// Phase 3): `episodes`, `longestEpisodeMs`, `lastEpisodeStartedAt`.
    ///
    /// Post-hoc BY CONSTRUCTION: this heartbeat is sent from `app-rt`, so it
    /// cannot run — and so can never say `starved: true` — while `app-rt` is
    /// starved. The live value rides the fleet heartbeat on `fleet-hb-rt`.
    /// `null` = the probe is not registered (UNKNOWN), never zero episodes;
    /// each inner field is `null` (UNKNOWN) while the probe's watch thread is
    /// not keeping the episode bookkeeping.
    app_runtime: Option<qontinui_runner_lib::runtime_lag::AppRuntimeEpisodes>,
}

/// Snake-case projection of [`crate::crash_dumps::RecentCrash`] for the
/// heartbeat wire format. The `/health` endpoint emits the source struct as
/// camelCase to stay in sync with that endpoint's casing; qontinui-web's
/// heartbeat schema uses snake_case (matching `UiErrorPayload`) so we emit
/// a dedicated shape here.
#[derive(Debug, Clone, Serialize)]
struct HeartbeatRecentCrash {
    file_path: String,
    reported_at: chrono::DateTime<chrono::Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    panic_location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    panic_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread: Option<String>,
    /// Pid of the process that crashed (from the dump's `Pid:` header).
    /// Omitted — never guessed — for a dump predating that header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
}

impl From<crate::crash_dumps::RecentCrash> for HeartbeatRecentCrash {
    fn from(c: crate::crash_dumps::RecentCrash) -> Self {
        Self {
            file_path: c.file_path,
            reported_at: c.reported_at,
            panic_location: c.panic_location,
            panic_message: c.panic_message,
            thread: c.thread,
            pid: c.pid,
        }
    }
}

/// Native message-loop liveness on the heartbeat wire (plan
/// `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`, Phase 5).
///
/// Emitted so a wedged UI thread is legible OFF-BOX — the operator's window
/// is frozen, so no in-window surface can reach them. It is deliberately a
/// *report*, never a dependency: detection happens in-process
/// (`health_monitor`'s dedicated OS thread and the pong-provenance split), and
/// a runner whose heartbeat cannot reach the backend is still detected,
/// escalated and breadcrumbed locally.
///
/// Additive field — backends that don't know it ignore it, the same contract
/// `lan_reachable` above documents. Every key is always present (null rather
/// than absent) so consumers can assume the shape.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HeartbeatUiThread {
    /// The verdict that fed `derived_status`. **Tri-state**: `null` = UNKNOWN
    /// (nothing was established — non-Windows, no cached HWND yet, monitor
    /// stopped), which is NOT the same claim as `false` ("a round trip came
    /// back"). See `ui_error::NativeUiLiveness::wedged`.
    wedged: Option<bool>,
    /// `"pumping" | "unknown" | "ping_not_emitted" | "native_probe_wedged" |
    /// "window_getter_unresponsive" | "events_undelivered"`. `ping_not_emitted`
    /// (additive, 2026-10-24) is a non-wedged UNKNOWN: the event pong is stale
    /// but pings were not sent and left unanswered for the whole window.
    /// `app_runtime_starved` (additive, 2026-10-30) is the same staleness read
    /// while `app-rt` was starved — see `ui_error::apply_app_runtime_starvation`.
    reason: &'static str,
    /// The Win32 `SendMessageTimeoutW` rung. `null` = could not ask
    /// (non-Windows, or no main-window handle cached yet) — UNKNOWN, not fine.
    probe_wedged: Option<bool>,
    /// The renderer is alive but the loop has stopped delivering events to it.
    /// Cross-platform, unlike `probe_wedged`.
    events_undelivered: bool,
    /// Age of the last event-provenance pong; `null` if none has ever landed.
    event_pong_age_ms: Option<u64>,
    /// PING DELIVERABILITY (plan `2026-09-01-postmessage-storm-drives-false-ui-
    /// death-and-a-webview-recreate-loop`). `"ping_delivered" |
    /// "ping_undeliverable" | "fd_starved" | "unknown"` — see
    /// `ui_error::PingDelivery`. `"fd_starved"` (plan 2026-09-09 pong receive
    /// path) means the runner had no descriptor to RECEIVE the pong on.
    ///
    /// These five fields landed on `/health` only, and `/health` is bound to
    /// loopback — so on an end user's machine nobody could read them, which is
    /// the exact condition this whole block exists for. `derived_status` still
    /// publishes `errored` off `ui_dead` alone, and without these an off-box
    /// observer cannot tell a UI that is dead from one the runner merely could
    /// not reach: the distinction the plan was written to create.
    ping_delivery: &'static str,
    /// Monotonic count of `ui-bridge-ping` emits that returned `Err`. The
    /// instrument the 119,012-failure storm had none of.
    ping_emit_failures: u64,
    /// Age of the last SUCCESSFUL ping emit; `null` = none ever recorded
    /// (booting, server mode) — UNKNOWN, never "no successes".
    last_ping_emit_ok_age_ms: Option<u64>,
    /// Age of the last FAILED ping emit; `null` = none ever recorded.
    last_ping_emit_fail_age_ms: Option<u64>,
    /// Recreates NOT performed because the ping was undeliverable. A
    /// suppression that can persist for hours, so a rising counter beside an
    /// `errored` status is what tells an off-box reader the runner is
    /// deliberately declining to recover rather than failing to.
    false_death_suppressed: u64,
    /// RECEIVE-SIDE descriptor pressure (plan `2026-09-09-the-pong-receive-
    /// path-has-no-liveness-signal-so-fd-exhaustion-still-reads-as-ui-death`):
    /// `"starved" | "ample" | "unknown"` — see `ui_error::FdPressure`.
    fd_pressure: &'static str,
    /// Open descriptors; `null` = not measured (non-Linux, or the census could
    /// not open `/proc/self/fd`) — UNKNOWN, never 0.
    fd_open: Option<u64>,
    /// Soft `RLIMIT_NOFILE`; `null` = unreadable, unlimited, or none here.
    fd_soft_limit: Option<u64>,
    /// `fd_soft_limit - fd_open`; `null` unless both were measured.
    fd_headroom: Option<u64>,
    /// Monotonic count of EMFILE/ENFILE errors observed by wired sites.
    fd_exhausted_errors: u64,
    /// Age of the last EMFILE/ENFILE; `null` = none ever observed.
    last_fd_exhausted_age_ms: Option<u64>,
    /// Recreates NOT performed because the runner was out of descriptors — the
    /// receive-side twin of `false_death_suppressed`.
    fd_starved_suppressed: u64,
    /// The input to `derived_status` that no field above shows: one of the
    /// threads the window's commands run on has been held for several probes
    /// (`command_lane`). `null` = not watched.
    commands_wedged: Option<bool>,
    /// The command that has been running longest, and for how long. `null` = none.
    running_command: Option<String>,
    running_command_ms: Option<u64>,
    /// `window_paint_state`, `window_frame_wait_ms`, `window_answer_wait_ms`:
    /// whether the main window paints and its commands are answered.
    #[serde(flatten)]
    window_paint: crate::window_paint::HeartbeatWindowPaint,
}

/// Relay state on the heartbeat wire (RT6 of plan
/// `2026-08-30-mobile-account-usage-relay-503-runner-runtime-starvation`).
///
/// `connected` alone already travelled off-box (`0a8f06579`, 2026-08-25) and it
/// closed the "silent for days" half of the problem. It does NOT close the
/// half RT6 was actually written for: a mobile relay 503 is
/// `coord.devices.ws_session_id IS NULL`, and a runner that never registered
/// and a runner that registers and drops every few seconds produce the same
/// 503 with the same remedy text — while needing different remedies. A
/// tri-state boolean cannot separate them, because a flapping relay reads
/// `true` in whichever poll lands inside a connection.
///
/// These fields separate them:
/// * `consecutive_quick_disconnects > 0` ⇒ churning, whatever `connected` says.
/// * `last_connected_at_ms == null` ⇒ never registered in this process.
/// * `last_connected_at_ms` set with `connected == Some(false)` ⇒ registered,
///   then dropped — the fault actually observed on 2026-08-30.
///
/// **This is a REPORT, never a dependency.** Detection stays in-process, and a
/// runner whose heartbeat cannot reach the backend is still detected locally —
/// the same contract [`HeartbeatUiThread`] documents. It also means this field
/// cannot cover the case of a runner whose heartbeat has STOPPED: preserving a
/// last-known relay state for a silent runner is the consumer's job, and no
/// payload can do it from this side.
///
/// Additive; every key is always present (null rather than absent) so consumers
/// can assume the shape.
#[derive(Debug, Clone, Serialize)]
struct HeartbeatRelay {
    /// **Tri-state.** `null` = the relay is legitimately parked (wrong tier,
    /// switched off, or unpaired) — unconfigured, NOT broken. `false` = gated
    /// on and not connected. See `backend_relay::relay_health_from`.
    connected: Option<bool>,
    /// The most recent connection/handshake error, or `null`.
    last_error: Option<String>,
    /// Consecutive sub-10s connections. `0` is "not flapping"; `>= 5` is the
    /// threshold at which the relay itself extends its backoff to 120s.
    consecutive_quick_disconnects: u32,
    /// Epoch-ms of the last backend-ACKed registration. `null` = never in this
    /// process's lifetime — UNKNOWN-shaped, and true of a freshly started
    /// runner too, so never render it as "never paired".
    last_connected_at_ms: Option<u64>,
}

impl From<&crate::mcp::backend_relay::WebIntegrationStatus> for HeartbeatRelay {
    fn from(s: &crate::mcp::backend_relay::WebIntegrationStatus) -> Self {
        Self {
            connected: crate::mcp::backend_relay::relay_health_from(s),
            last_error: s.last_error.clone(),
            consecutive_quick_disconnects: s.consecutive_quick_disconnects,
            last_connected_at_ms: s.last_connected_at_ms,
        }
    }
}

impl HeartbeatUiThread {
    /// Build the block from BOTH halves of the liveness report.
    ///
    /// Deliberately a two-argument constructor rather than the
    /// `From<NativeUiLiveness>` it replaces: the ping-deliverability half has
    /// no way into a `From` over the native half, and a `From` that produced a
    /// half-filled block for callers to remember to augment is how the first
    /// half came to be published on one surface only.
    ///
    /// `pub(crate)` because there are THREE sinks, not two, and the third is
    /// the one that matters most: `mcp::backend_relay`'s devices-WebSocket
    /// heartbeat — the path whose `derived_status` actually reaches the
    /// database — used to hand-roll this block as a `serde_json::json!`
    /// literal. A literal cannot be asked for a new field, and duly was not:
    /// it carried the native half and none of the ping half. One serializer
    /// for all three sinks is the only arrangement in which "the compiler asks
    /// every construction site" is a true sentence.
    pub(crate) fn new(
        native: crate::ui_error::NativeUiLiveness,
        ping: crate::ui_error::PingDeliveryReport,
    ) -> Self {
        let lanes = qontinui_runner_lib::command_lane::started();
        let running = lanes.and_then(|lanes| lanes.running());
        Self {
            wedged: native.wedged,
            reason: native.reason,
            probe_wedged: native.probe_wedged,
            events_undelivered: native.events_undelivered,
            event_pong_age_ms: native.event_pong_age_ms,
            ping_delivery: ping.delivery.as_str(),
            ping_emit_failures: ping.emit_failures,
            last_ping_emit_ok_age_ms: ping.last_emit_ok_age_ms,
            last_ping_emit_fail_age_ms: ping.last_emit_fail_age_ms,
            false_death_suppressed: ping.false_death_suppressed,
            fd_pressure: ping.fd_pressure.as_str(),
            fd_open: ping.fd_open,
            fd_soft_limit: ping.fd_soft_limit,
            fd_headroom: ping.fd_headroom,
            fd_exhausted_errors: ping.fd_exhausted_errors,
            last_fd_exhausted_age_ms: ping.last_fd_exhausted_age_ms,
            fd_starved_suppressed: ping.fd_starved_suppressed,
            commands_wedged: crate::ui_error::command_thread_wedged_now(),
            running_command_ms: running.as_ref().map(|running| running.running_ms),
            running_command: running.map(|running| running.command),
            window_paint: crate::window_paint::now().into(),
        }
    }
}

/// Start the heartbeat background task.
///
/// Spawns a tokio task that sends a heartbeat POST to the web backend
/// every 30 seconds. If this is a secondary instance (`QONTINUI_PRIMARY_PORT`
/// is set), also sends a heartbeat to the primary runner every 15 seconds.
pub fn start_heartbeat(app_state: Arc<AppState>) {
    // `get_api_base_url()` is the single resolver: it already honors
    // `QONTINUI_WEB_BACKEND_URL` → `QONTINUI_API_URL` → default, so heartbeat
    // and workflow-sync can no longer resolve to different hosts.
    let backend_url = crate::api_config::get_api_base_url();

    // Backend renamed the route from `/api/v1/dev-dashboard/heartbeat` to
    // `/api/v1/operations/heartbeat` as part of the operations-rename refactor
    // (see `qontinui-web/backend/app/api/v1/endpoints/operations.py` — the
    // file was renamed from `dev_dashboard.py` and re-mounted at the new
    // prefix in `api.py`). The `/heartbeat` endpoint itself stays unauth +
    // LAN-only as the cross-machine beacon path.
    let heartbeat_url = format!("{}/api/v1/operations/heartbeat", backend_url);

    // If this is a secondary, also heartbeat to the primary runner
    let primary_port = crate::instance::primary_port();
    let registration_id: Arc<tokio::sync::Mutex<Option<String>>> =
        Arc::new(tokio::sync::Mutex::new(None));

    if let Some(pp) = primary_port {
        info!(
            "Starting heartbeat service -> {} + primary runner on port {}",
            heartbeat_url, pp
        );
    } else {
        info!("Starting heartbeat service -> {}", heartbeat_url);
    }

    tauri::async_runtime::spawn(async move {
        // Wait 5 seconds for the API to be ready before the first heartbeat
        tokio::time::sleep(Duration::from_secs(5)).await;

        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                debug!("Failed to create heartbeat HTTP client: {}", e);
                return;
            }
        };

        let hostname = crate::fleet::canonical_hostname().unwrap_or_else(|| "unknown".to_string());

        let instance_name = crate::instance::instance_name();

        let os = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        }
        .to_string();

        // Backend heartbeat: every 30s. Primary heartbeat: every 15s.
        // We tick every 15s and send the backend heartbeat every other tick.
        let mut ticker = interval(Duration::from_secs(15));
        let mut tick_count: u64 = 0;
        // One `warn!` per suppression EPISODE, not per tick. The gate below
        // re-evaluates every 15s, and an undeliverable ping can persist for
        // hours — logging each tick would rebuild, in the recovery path, the
        // same log storm this plan exists to remove.
        //
        // One flag PER ARM, not one bool: an episode whose cause changes
        // (undeliverable → fd starved) is a new fact and gets its own `warn!`
        // rather than being folded into the first one. But each arm warns at
        // most ONCE per episode — a mixed storm that flips cause every 15s
        // tick must not rebuild the per-tick log storm this gate exists to
        // remove, so later flips back to an already-announced arm are `debug!`.
        let mut announced_undeliverable = false;
        let mut announced_starved = false;

        loop {
            ticker.tick().await;
            tick_count += 1;

            let port = app_state.api_port.load(Ordering::Relaxed);
            if port == 0 {
                debug!("API port not yet assigned, skipping heartbeat");
                continue;
            }

            // Get running task count from PostgreSQL
            let (task_count, task_ids) = match app_state.pg_db.get_running_task_runs(None).await {
                Ok(runs) => {
                    let count = runs.len() as u32;
                    let ids = runs.into_iter().map(|r| r.id).collect();
                    (count, ids)
                }
                Err(_) => get_running_tasks_fallback(),
            };

            // Phase 3J.2 — snapshot the latest UI error (if any) once per
            // tick; used by both the backend and primary-runner heartbeats.
            // Post-3J follow-up also surfaces the most recent Rust crash
            // dump so a runner that just restarted after a non-unwinding
            // panic still reports errored until the dump is dismissed.
            let ui_error_snapshot = app_state.ui_error.get().await;
            let recent_crash_snapshot = app_state
                .crash_dumps
                .get()
                .await
                .map(HeartbeatRecentCrash::from);
            // Read the /health-driven embedding probe cache. `None` (probe
            // hasn't run yet) collapses to "healthy" so a pre-probe heartbeat
            // doesn't flap to "degraded" on boot.
            // `pg_reachable` / `pg_schema_ok` come from the CACHED PG health
            // snapshot (`database::pg::health`): no DB round-trip per tick,
            // age-bounded (stale or never observed is `None`), and a breaker
            // that is open reads `Some(false)` — so a down database reaches
            // this off-box heartbeat's `derived_status`.
            //
            // `ui_dead` is a REAL value here, not `None`. A dead WebView2 host
            // is invisible to `ui_error` (the React error boundary cannot run)
            // and to `recent_crash` (the dump scan is startup-only), and
            // nothing polls `/health` on an end user's machine — this
            // heartbeat is one of only two paths by which the failure is ever
            // visible off-box. That is why `ui_bridge_last_pong` lives on
            // `AppState`: this loop only ever holds an `Arc<AppState>`.
            let ui_dead = crate::ui_error::ui_dead_now(&app_state.ui_bridge_last_pong);
            // The native message loop, as a DISTINCT input. `ui_dead` cannot
            // see a wedged UI thread: the frontend's unconditional 3s HTTP
            // pong is serviced by WebView2's browser process, so the pong
            // stamp stays fresh for the whole hang.
            //
            // ⚠️ This block USED to claim the 90s pong rung "really does cover
            // it" off Windows. Measured 2026-09-05 on the Linux operator box,
            // that is false: 349 `heartbeat_stale` verdicts, 42 recoveries and
            // 240 `UI recovery EXHAUSTED — terminally broken` in one day, with
            // ZERO `PostMessage` failures — the pong writers were starved by fd
            // exhaustion (8,267 x `os error 24`) instead. Off Windows this
            // reads UNKNOWN and there is no second native detector; the ping
            // deliverability gate below is the cross-platform half.
            let native_ui = crate::ui_error::native_ui_liveness_now(&app_state.ui_bridge_last_pong);
            // Relay health travels on the heartbeat for the same reason
            // `ui_dead` does: nothing polls `/health` on an end user's
            // machine, so this is the only path by which a relay that is
            // gated ON but not connected becomes visible off-box.
            // ONE snapshot serves both consumers. The previous
            // `relay_health(&app_state)` wrapper took its own, and two reads of
            // a FLAPPING relay taken microseconds apart can legitimately
            // disagree — which would put a `connected` in the payload that the
            // `derived_status` beside it was not computed from. That wrapper had
            // no other caller and was deleted rather than left dead.
            let relay_status =
                crate::mcp::backend_relay::web_integration_status_for(&app_state).await;
            let relay = HeartbeatRelay::from(&relay_status);
            let relay_connected = relay.connected;
            let (pg_reachable, pg_schema_ok) = crate::database::pg::health::status_pg_inputs();
            let base_status =
                crate::ui_error::compute_derived_status(&crate::ui_error::HealthInputs {
                    has_ui_error: ui_error_snapshot.is_some(),
                    has_recent_crash: recent_crash_snapshot.is_some(),
                    ui_dead: Some(ui_dead),
                    native_ui_wedged: native_ui.wedged,
                    embedding_reachable: crate::mcp_api::embedding_reachable_cached(),
                    pg_reachable,
                    pg_schema_ok,
                    relay_connected,
                    app_runtime_starved: crate::ui_error::app_runtime_starved_now(),
                    command_thread_wedged: crate::ui_error::command_thread_wedged_now(),
                    ..Default::default()
                });

            // Phase 1b backstop → Phase 2 recovery. The `ProcessFailed` event
            // is the precise, immediate detector, but it only fires where a
            // WebView2 process actually died and the handler actually
            // attached: not on macOS/Linux, and not if the subscription
            // failed. This tick is the cross-platform net that catches a UI
            // which stopped answering for any other reason (wedged renderer,
            // hung main thread) — the failure the event cannot see.
            //
            // Spawned rather than awaited: `trigger_ui_recovery` sleeps
            // through its backoff, and the heartbeat must keep publishing
            // `derived_status: "errored"` to the fleet WHILE recovery is being
            // attempted. Re-entry is safe and cheap — the single-flight
            // `RECOVERY_LATCH` makes a second call a no-op, and the loop guard
            // owns the attempt budget — so firing this on every stale tick
            // costs nothing.
            //
            // It is also the surface that MAKES a wedge visible: because this
            // fires on every stale tick, a run that never returns is refused
            // over and over, and the latch's recorded age turns the second and
            // later refusals into `RecoveryOutcome::Wedged` (one breadcrumb per
            // wedge, not per tick). Before that age existed every one of those
            // refusals was an indistinguishable `already_in_progress`.
            //
            // CORROBORATION (plan 2026-09-01). `ui_dead` is stale-pong and
            // NOTHING ELSE, and a pong only exists if the 3s `ui-bridge-ping`
            // was DELIVERED. So the verdict cannot tell "the UI is dead" from
            // "I could not reach the UI" — and those need opposite responses:
            // recreate the webview, versus fix the transport. Measured
            // 2026-09-01: 119,012 failed `PostMessage` emits against 49
            // recoveries of a UI that was rendering the whole time.
            //
            // Recreating on an undeliverable ping is actively harmful: the
            // recreate changes the window-handle set, which produces MORE
            // invalid-handle emits, which keeps the pong stale. That is the
            // loop this gate breaks.
            //
            // `Unknown` deliberately recovers. This gate may only ever make the
            // runner recover LESS when it has positive evidence the ping was
            // undeliverable — never on an absence. Anything weaker would
            // regress `2026-08-01-runner-dead-webview-is-invisible-to-health`,
            // which exists to make a dead webview visible at all.
            //
            // NOTE this gates the RESPONSE, not the SIGNAL: `base_status` above
            // still publishes `errored` off `ui_dead` alone, off-box, exactly
            // as before. Detection is unchanged; only the destructive reaction
            // is conditioned.
            //
            // ONE snapshot serves the gate and the wire, for the reason the
            // relay read above states: two reads of the same flapping atomics
            // microseconds apart can legitimately disagree, and that would put
            // a `ping_delivery` on the heartbeat that the `recover` decision
            // beside it was not computed from.
            //
            // RECEIVE SIDE (plan 2026-09-09 pong receive path). The same gate
            // also suppresses on `Starved`: the ping may have been delivered,
            // but the runner had no file descriptor to accept the pong's
            // socket on (EMFILE inside the death window, or measured headroom
            // under the threshold). Recreating a webview returns no
            // descriptors — on `merytshost` that ladder ran to EXHAUSTED 240
            // times and raised 7 native dialogs. Same rule: positive evidence
            // only; an unmeasured headroom is `Unknown` and RECOVERS.
            let mut ping_report = crate::ui_error::ping_delivery_report_now();
            let recover = ui_dead && !ping_report.delivery.suppresses_recovery();
            if ui_dead && !recover {
                crate::ui_error::record_suppression(ping_report.delivery);
                // Re-read only the counters we may just have moved, so this
                // tick's heartbeat carries THIS tick's suppression rather than
                // the count as it stood one suppression ago.
                ping_report.false_death_suppressed =
                    crate::ui_error::false_death_suppressed_count();
                ping_report.fd_starved_suppressed = crate::ui_error::fd_starved_suppressed_count();
                let emit_failures = ping_report.emit_failures;
                let starved = ping_report.delivery == crate::ui_error::PingDelivery::Starved;
                let announced = if starved {
                    &mut announced_starved
                } else {
                    &mut announced_undeliverable
                };
                if !*announced {
                    *announced = true;
                    if starved {
                        warn!(
                            ping_delivery = ping_report.delivery.as_str(),
                            fd_pressure = ping_report.fd_pressure.as_str(),
                            fd_open = ?ping_report.fd_open,
                            fd_soft_limit = ?ping_report.fd_soft_limit,
                            fd_headroom = ?ping_report.fd_headroom,
                            fd_exhausted_errors = ping_report.fd_exhausted_errors,
                            last_fd_exhausted_age_ms = ?ping_report.last_fd_exhausted_age_ms,
                            suppressed_total = ping_report.fd_starved_suppressed,
                            "UI recovery SUPPRESSED — the pong is stale because this runner is \
                             out of file descriptors and could not have RECEIVED it, not because \
                             the UI is dead. Recreating the webview returns no descriptors. \
                             Status still publishes `errored`; see /health \
                             uiThread.pingDelivery = fd_starved. Logged once per episode; the \
                             counter keeps rising"
                        );
                    } else {
                        warn!(
                            ping_delivery = ping_report.delivery.as_str(),
                            emit_failures,
                            suppressed_total = ping_report.false_death_suppressed,
                            "UI recovery SUPPRESSED — the pong is stale because the \
                             ui-bridge-ping could not be delivered, not because the UI is \
                             dead. Recreating the webview would change the window-handle set \
                             and make the emit failures worse. Status still publishes \
                             `errored`; see /health uiThread.pingDelivery. Logged once per \
                             episode; the counter keeps rising"
                        );
                    }
                } else if starved {
                    debug!(
                        fd_headroom = ?ping_report.fd_headroom,
                        suppressed_total = ping_report.fd_starved_suppressed,
                        "UI recovery still suppressed (fd starved)"
                    );
                } else {
                    debug!(
                        emit_failures,
                        suppressed_total = ping_report.false_death_suppressed,
                        "UI recovery still suppressed (ping undeliverable)"
                    );
                }
            } else {
                // Episode over — the next undeliverable stretch gets its own
                // `warn!` rather than being silently folded into this one.
                //
                // The reset is on NOT-SUPPRESSING, not on `!ui_dead`. Gating it
                // on `!ui_dead` left a hole its own comment did not describe: a
                // still-dead UI whose ping recovers (so a recreate is attempted)
                // and then fails again is a NEW episode by any reading, but the
                // flag was never cleared, so that episode announced itself at
                // `debug!` and the operator saw nothing.
                announced_undeliverable = false;
                announced_starved = false;
            }
            if recover {
                if let Some(handle) = crate::tauri_app_handle::current() {
                    tokio::spawn(async move {
                        let outcome = crate::webview_recovery::trigger_ui_recovery(
                            &handle,
                            crate::webview_recovery::RecoveryReason::HeartbeatStale,
                        )
                        .await;
                        debug!(
                            outcome = outcome.as_str(),
                            "heartbeat staleness backstop: UI recovery attempt finished"
                        );
                    });
                }
                // No `AppHandle` yet means no Tauri runtime (still starting, or
                // a unit-test context). Nothing to recover, so drop it silently
                // — the same contract `tauri_app_handle::current()` documents.
            }

            // Phase 5 — provisioning completeness gate. A runner is
            // provisioning-complete only once it holds a live coord device JWT
            // (doctor check 5). ADVISORY by default: surface + log loudly but
            // never withhold ready (a hard block could brick a runner
            // mid-provision). `QONTINUI_PROVISIONING_GATE_ENFORCE` flips it to
            // ENFORCING, where readiness is withheld until check 5 passes. The
            // device-JWT predicate is REUSED from `coord_doctor` (not
            // re-implemented); the credential-gap is ALSO surfaced to the fleet
            // by `device_jwt_refresher`'s Phase-1b coord_credential status, so
            // the same `runner_coord_credentials_missing` alert lights up — we
            // do not invent a second signal here.
            let check5 = qontinui_runner_lib::coord_doctor::device_jwt_live_check();
            let readiness = qontinui_runner_lib::coord_doctor::provisioning_readiness(
                check5.ok,
                qontinui_runner_lib::coord_doctor::provisioning_gate_enforce_enabled(),
            );
            let derived_status =
                provisioning_gated_status(base_status, readiness, &check5.detail).to_string();

            // Send to web backend every 30s (every other tick)
            if tick_count.is_multiple_of(2) {
                let ip = get_local_ip().unwrap_or_else(|| "127.0.0.1".to_string());
                let payload = HeartbeatPayload {
                    hostname: hostname.clone(),
                    ip,
                    port,
                    lan_reachable: app_state.api_lan_bound.load(Ordering::Relaxed),
                    instance_name: instance_name.clone(),
                    os: os.clone(),
                    os_version: None,
                    running_task_count: task_count,
                    running_task_ids: task_ids.clone(),
                    derived_status: derived_status.clone(),
                    ui_error: ui_error_snapshot.clone(),
                    recent_crash: recent_crash_snapshot.clone(),
                    ui_thread: HeartbeatUiThread::new(native_ui, ping_report),
                    relay: relay.clone(),
                    app_runtime: qontinui_runner_lib::runtime_lag::app_runtime_episodes(),
                };

                match client.post(&heartbeat_url).json(&payload).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        debug!("Heartbeat sent to backend");
                    }
                    Ok(resp) => {
                        debug!("Backend heartbeat response: {}", resp.status());
                    }
                    Err(e) => {
                        debug!("Backend heartbeat failed: {}", e);
                    }
                }
            }

            // Send to primary runner every 15s (every tick) if we're a secondary
            if let Some(pp) = primary_port {
                // Resolve our registration ID (cached after first successful registration)
                let reg_id = {
                    let guard = registration_id.lock().await;
                    guard.clone()
                };

                let id = match reg_id {
                    Some(id) => id,
                    None => {
                        // Try to register first
                        if let Some(id) = crate::instance::register_with_primary().await {
                            let mut guard = registration_id.lock().await;
                            *guard = Some(id.clone());
                            id
                        } else {
                            continue;
                        }
                    }
                };

                let url = format!("http://127.0.0.1:{}/instances/{}/heartbeat", pp, id);
                let body = serde_json::json!({
                    "running_task_count": task_count,
                    "running_task_ids": task_ids,
                    // Phase 3J.2 — include UI error status for supervisor
                    // aggregation. `ui_error` is null when healthy.
                    // Post-3J follow-up also includes `recent_crash` so a
                    // runner restarted after a Rust panic is visible to the
                    // primary's aggregation view.
                    "derived_status": derived_status,
                    "ui_error": ui_error_snapshot,
                    "recent_crash": recent_crash_snapshot,
                    // Same native-hang report as the backend heartbeat, so the
                    // primary's /instances aggregation (and the supervisor
                    // reading it) can see a wedged secondary.
                    "ui_thread": HeartbeatUiThread::new(native_ui, ping_report),
                    // Same relay report as the backend heartbeat, so the
                    // primary's /instances aggregation sees a flapping
                    // secondary and not just a boolean.
                    "relay": relay,
                    "app_runtime": qontinui_runner_lib::runtime_lag::app_runtime_episodes(),
                });

                match client.post(&url).json(&body).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        debug!("Heartbeat sent to primary runner");
                    }
                    Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                        // Primary doesn't know us — clear cached ID so we re-register
                        debug!("Primary returned 404 for heartbeat — will re-register");
                        let mut guard = registration_id.lock().await;
                        *guard = None;
                    }
                    Ok(_) | Err(_) => {
                        debug!("Primary runner heartbeat failed (primary may be down)");
                    }
                }
            }
        }
    });
}

/// The heartbeat `derived_status` value a runner reports when it is
/// provisioning-incomplete under the ENFORCING gate: it has not yet met the
/// completeness bar (a live coord device JWT) so it withholds a "ready"
/// (healthy) status. Distinct from `errored`/`degraded` so consumers can tell
/// "still provisioning" apart from "broke at runtime".
pub(crate) const PROVISIONING_INCOMPLETE_STATUS: &str = "provisioning_incomplete";

/// Apply the Phase-5 provisioning gate to the base derived status.
///
/// Pure over its inputs (the side-effecting log is the one exception, and is
/// the loud-surface the plan asks for) so the status decision is unit-testable.
///
/// - [`ProvisioningReadiness::Ready`] ⇒ pass the base status through unchanged.
/// - [`ProvisioningReadiness::IncompleteAdvisory`] ⇒ log loudly, but DO NOT
///   change the status (advisory never withholds ready / never bricks a runner
///   mid-provision).
/// - [`ProvisioningReadiness::IncompleteEnforced`] ⇒ withhold ready by
///   overriding to [`PROVISIONING_INCOMPLETE_STATUS`] — UNLESS the base status
///   is already a worse signal (`errored`/`degraded`), which must win so a real
///   runtime fault is never masked by the provisioning state.
fn provisioning_gated_status(
    base_status: &'static str,
    readiness: qontinui_runner_lib::coord_doctor::ProvisioningReadiness,
    check_detail: &str,
) -> &'static str {
    use qontinui_runner_lib::coord_doctor::ProvisioningReadiness;
    match readiness {
        ProvisioningReadiness::Ready => base_status,
        ProvisioningReadiness::IncompleteAdvisory => {
            tracing::warn!(
                "provisioning gate (advisory): runner has NO live coord device JWT \
                 (doctor check device_jwt_live: {check_detail}). Reporting ready anyway; \
                 set {} to withhold ready until a device JWT is live. \
                 Run `coord doctor` for the failing link + fix.",
                qontinui_runner_lib::coord_doctor::PROVISIONING_GATE_ENFORCE_ENV,
            );
            base_status
        }
        ProvisioningReadiness::IncompleteEnforced => {
            // A real runtime fault must still win over "still provisioning".
            if base_status == "errored" || base_status == "degraded" {
                tracing::warn!(
                    "provisioning gate (enforcing): runner has NO live coord device JWT \
                     ({check_detail}), but a worse status ({base_status}) wins."
                );
                base_status
            } else {
                tracing::warn!(
                    "provisioning gate (enforcing): WITHHOLDING ready — runner has no live \
                     coord device JWT ({check_detail}). Reporting {PROVISIONING_INCOMPLETE_STATUS}. \
                     Run `coord doctor` for the fix."
                );
                PROVISIONING_INCOMPLETE_STATUS
            }
        }
    }
}

/// Get the local IP address (non-loopback).
fn get_local_ip() -> Option<String> {
    // Use a UDP socket trick to find the local IP without actually sending data
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    let addr = socket.local_addr().ok()?;
    Some(addr.ip().to_string())
}

/// Fallback when PG query fails — returns empty.
fn get_running_tasks_fallback() -> (u32, Vec<String>) {
    (0, vec![])
}

#[cfg(test)]
mod tests {

    /// A parked-relay [`HeartbeatRelay`] for payload fixtures that are not
    /// about the relay. Deliberately the UNKNOWN shape (`connected: None`), so
    /// a fixture never asserts a relay state it did not set up.
    fn parked_relay() -> HeartbeatRelay {
        HeartbeatRelay {
            connected: None,
            last_error: None,
            consecutive_quick_disconnects: 0,
            last_connected_at_ms: None,
        }
    }
    use super::*;
    use crate::mcp_api::test_support::lan_reachable_for_bound_addr;

    /// Loopback bind ⇒ heartbeat advertises `lan_reachable: false`, with the
    /// flag DERIVED from a listener's real bound address through the same
    /// seam `mcp_api::start_server` uses (`lan_reachable_for_bound_addr`),
    /// not hardcoded. Also asserts the payload stays backward compatible:
    /// the pre-existing keys are still emitted alongside the new field.
    #[test]
    fn payload_serializes_lan_reachable_false_when_bound_to_loopback() {
        // Bind exactly like the runner API does today: loopback only.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let lan_reachable = lan_reachable_for_bound_addr(&addr);

        let payload = HeartbeatPayload {
            hostname: "test-host".to_string(),
            // The advertised LAN IP — the half that made the old payload
            // dishonest when paired with a loopback-only bind.
            ip: "192.168.8.192".to_string(),
            port: addr.port(),
            lan_reachable,
            instance_name: None,
            os: "windows".to_string(),
            os_version: None,
            running_task_count: 0,
            running_task_ids: vec![],
            derived_status: "healthy".to_string(),
            ui_error: None,
            recent_crash: None,
            ui_thread: HeartbeatUiThread::new(
                crate::ui_error::classify_native_ui(crate::ui_error::NativeUiInputs {
                    probe_wedged: Some(false),
                    window_getter_unresponsive: false,
                    last_pong: 1,
                    pong_age_ms: 0,
                    last_event_pong: 1,
                    event_pong_age_ms: 0,
                    ping: crate::ui_error::PingAsk::NONE,
                }),
                no_ping_evidence(),
            ),
            relay: parked_relay(),
            app_runtime: None,
        };

        let json = serde_json::to_value(&payload).expect("payload serializes");
        assert_eq!(json["lan_reachable"], serde_json::Value::Bool(false));
        // Backward compatibility: existing wire keys unchanged.
        assert_eq!(json["ip"], "192.168.8.192");
        assert_eq!(json["port"], addr.port());
        assert_eq!(json["hostname"], "test-host");
        assert_eq!(json["derived_status"], "healthy");
        assert!(json.as_object().unwrap().contains_key("ui_error"));
    }

    /// The derivation must flip to `true` for a non-loopback bind (all-
    /// interfaces or a concrete LAN address) so a future bind-strategy
    /// change is advertised honestly without touching the heartbeat.
    #[test]
    fn lan_reachable_derivation_flips_true_for_non_loopback_bind() {
        let unspecified: std::net::SocketAddr = "0.0.0.0:9876".parse().unwrap();
        assert!(lan_reachable_for_bound_addr(&unspecified));

        let lan: std::net::SocketAddr = "192.168.8.192:9876".parse().unwrap();
        assert!(lan_reachable_for_bound_addr(&lan));

        let loopback: std::net::SocketAddr = "127.0.0.1:9876".parse().unwrap();
        assert!(!lan_reachable_for_bound_addr(&loopback));

        let v6_loopback: std::net::SocketAddr = "[::1]:9876".parse().unwrap();
        assert!(!lan_reachable_for_bound_addr(&v6_loopback));
    }

    // ---- Phase 5 — provisioning gate applied to derived_status ----

    use qontinui_runner_lib::coord_doctor::ProvisioningReadiness;

    #[test]
    fn provisioning_gate_ready_passes_base_status_through() {
        // A live device JWT ⇒ no change to whatever the base status was.
        assert_eq!(
            provisioning_gated_status("healthy", ProvisioningReadiness::Ready, "ok"),
            "healthy"
        );
        assert_eq!(
            provisioning_gated_status("degraded", ProvisioningReadiness::Ready, "ok"),
            "degraded"
        );
    }

    #[test]
    fn provisioning_gate_advisory_does_not_change_status() {
        // Advisory surfaces (logs) but never withholds ready — base passes through.
        assert_eq!(
            provisioning_gated_status(
                "healthy",
                ProvisioningReadiness::IncompleteAdvisory,
                "no device JWT in the access-token slot",
            ),
            "healthy",
            "advisory must NOT withhold ready"
        );
    }

    #[test]
    fn provisioning_gate_enforced_withholds_ready() {
        // Enforcing + incomplete + otherwise-healthy ⇒ provisioning_incomplete.
        assert_eq!(
            provisioning_gated_status(
                "healthy",
                ProvisioningReadiness::IncompleteEnforced,
                "no device JWT in the access-token slot",
            ),
            PROVISIONING_INCOMPLETE_STATUS
        );
    }

    #[test]
    fn provisioning_gate_enforced_lets_worse_status_win() {
        // A real runtime fault (errored/degraded) must NOT be masked by the
        // provisioning-incomplete override.
        assert_eq!(
            provisioning_gated_status("errored", ProvisioningReadiness::IncompleteEnforced, "x"),
            "errored"
        );
        assert_eq!(
            provisioning_gated_status("degraded", ProvisioningReadiness::IncompleteEnforced, "x"),
            "degraded"
        );
    }
    /// A ping half with nothing established — the shape a runner that has not
    /// emitted a ping yet reports. Tests that are about the NATIVE half use
    /// this so the ping half cannot silently carry their assertions.
    fn no_ping_evidence() -> crate::ui_error::PingDeliveryReport {
        crate::ui_error::classify_ping_delivery_report(
            crate::ui_error::PingDeliveryInputs {
                last_emit_ok_ms: 0,
                last_emit_fail_ms: 0,
                now_ms: 1_800_000_000_000,
                fd: crate::ui_error::FdPressureInputs::UNMEASURED,
            },
            crate::ui_error::PingCounters::default(),
        )
    }

    // ---- Native UI-thread liveness on the wire (2026-08-19 plan, Phase 5) ----

    /// The heartbeat is one of only two paths by which a wedged UI thread is
    /// visible off-box — and the operator's window is frozen, so the in-window
    /// surface cannot reach them. Lock the wire shape.
    #[test]
    fn payload_carries_the_native_ui_thread_block() {
        let native = crate::ui_error::classify_native_ui(crate::ui_error::NativeUiInputs {
            probe_wedged: Some(true),
            window_getter_unresponsive: false,
            last_pong: 1_700_000_000_000,
            pong_age_ms: 2_000,
            last_event_pong: 1_700_000_000_000,
            event_pong_age_ms: 400_000,
            // Pings sent and unanswered for longer than the window, still
            // being sent — the "asked and nobody answered" reading
            // `events_undelivered` requires since the 2026-10-19 ui-wedge plan.
            ping: crate::ui_error::PingAsk {
                last_ok: 1_700_000_398_000,
                last_ok_age_ms: 2_000,
                first_unanswered: 1_700_000_001_000,
                first_unanswered_age_ms: 399_000,
            },
        });
        let payload = HeartbeatPayload {
            hostname: "test-host".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 9876,
            lan_reachable: false,
            instance_name: None,
            os: "windows".to_string(),
            os_version: None,
            running_task_count: 0,
            running_task_ids: vec![],
            derived_status: "errored".to_string(),
            ui_error: None,
            recent_crash: None,
            ui_thread: HeartbeatUiThread::new(native, no_ping_evidence()),
            relay: parked_relay(),
            app_runtime: None,
        };
        let json = serde_json::to_value(&payload).expect("payload serializes");
        let ui_thread = json["ui_thread"]
            .as_object()
            .expect("ui_thread is an object");
        assert_eq!(ui_thread["wedged"], serde_json::Value::Bool(true));
        assert_eq!(ui_thread["reason"], "native_probe_wedged");
        assert_eq!(ui_thread["probe_wedged"], serde_json::Value::Bool(true));
        assert_eq!(
            ui_thread["events_undelivered"],
            serde_json::Value::Bool(true),
            "a 400s-old event pong behind a 2s-old HTTP pong is the provenance signature"
        );
        assert_eq!(ui_thread["event_pong_age_ms"], 400_000);
        // Every key present even when unknown, so consumers can assume shape.
        for key in [
            "wedged",
            "reason",
            "probe_wedged",
            "events_undelivered",
            "event_pong_age_ms",
            "ping_delivery",
            "ping_emit_failures",
            "last_ping_emit_ok_age_ms",
            "last_ping_emit_fail_age_ms",
            "false_death_suppressed",
            "fd_pressure",
            "fd_open",
            "fd_soft_limit",
            "fd_headroom",
            "fd_exhausted_errors",
            "last_fd_exhausted_age_ms",
            "fd_starved_suppressed",
            "commands_wedged",
            "running_command",
            "running_command_ms",
            "window_paint_state",
            "window_frame_wait_ms",
            "window_answer_wait_ms",
        ] {
            assert!(ui_thread.contains_key(key), "missing key {key}");
        }
    }

    /// The 2026-09-01 plan requires the suppressed case to be "counted and
    /// named ... not silent". It shipped counted and named on `/health` — which
    /// binds loopback, so on an end user's machine it was reachable and not
    /// published. This block is the path that makes it published; lock its
    /// shape.
    #[test]
    fn payload_carries_the_ping_deliverability_half_off_box() {
        let native = crate::ui_error::classify_native_ui(crate::ui_error::NativeUiInputs {
            probe_wedged: None,
            window_getter_unresponsive: false,
            last_pong: 1_700_000_000_000,
            pong_age_ms: 600_000,
            last_event_pong: 1_700_000_000_000,
            event_pong_age_ms: 600_000,
            ping: crate::ui_error::PingAsk::NONE,
        });
        // The 2026-09-01 storm, as it stands on the wire: emits failing right
        // now, a death verdict suppressed 49 times.
        const NOW: u64 = 1_800_000_000_000;
        let ping = crate::ui_error::classify_ping_delivery_report(
            crate::ui_error::PingDeliveryInputs {
                last_emit_ok_ms: NOW - 600_000,
                last_emit_fail_ms: NOW - 3_000,
                now_ms: NOW,
                fd: crate::ui_error::FdPressureInputs::UNMEASURED,
            },
            crate::ui_error::PingCounters {
                emit_failures: 119_012,
                false_death_suppressed: 49,
                ..Default::default()
            },
        );
        let json = serde_json::to_value(HeartbeatUiThread::new(native, ping)).expect("serializes");
        assert_eq!(json["ping_delivery"], "ping_undeliverable");
        assert_eq!(json["ping_emit_failures"], 119_012);
        assert_eq!(json["false_death_suppressed"], 49);
        assert_eq!(json["last_ping_emit_fail_age_ms"], 3_000);
        assert_eq!(json["last_ping_emit_ok_age_ms"], 600_000);
    }

    /// A runner that has never emitted a ping must publish UNKNOWN, not a
    /// fabricated zero-age or a `ping_delivered` claim nobody established.
    #[test]
    fn payload_ping_half_publishes_never_recorded_as_null() {
        let native = crate::ui_error::classify_native_ui(crate::ui_error::NativeUiInputs {
            probe_wedged: None,
            window_getter_unresponsive: false,
            last_pong: 0,
            pong_age_ms: 0,
            last_event_pong: 0,
            event_pong_age_ms: 0,
            ping: crate::ui_error::PingAsk::NONE,
        });
        let json = serde_json::to_value(HeartbeatUiThread::new(native, no_ping_evidence()))
            .expect("serializes");
        assert_eq!(json["ping_delivery"], "unknown");
        assert_eq!(
            json["last_ping_emit_ok_age_ms"],
            serde_json::Value::Null,
            "never recorded is UNKNOWN, not an age of now"
        );
        assert_eq!(json["last_ping_emit_fail_age_ms"], serde_json::Value::Null);
        assert_eq!(json["ping_emit_failures"], 0);
        assert_eq!(json["false_death_suppressed"], 0);
        // The fd half: unmeasured is null / "unknown", never a 0 that would
        // read as "no descriptors open" or "no headroom".
        assert_eq!(json["fd_pressure"], "unknown");
        assert_eq!(json["fd_open"], serde_json::Value::Null);
        assert_eq!(json["fd_soft_limit"], serde_json::Value::Null);
        assert_eq!(json["fd_headroom"], serde_json::Value::Null);
        assert_eq!(json["last_fd_exhausted_age_ms"], serde_json::Value::Null);
        assert_eq!(json["fd_starved_suppressed"], 0);
    }

    /// The `merytshost` 2026-09-02 shape on the wire (plan 2026-09-09 pong
    /// receive path): pings delivered fine, the runner out of descriptors, a
    /// death verdict suppressed as `fd_starved`. An off-box reader must be able
    /// to see all of it — the loopback-only mistake this block exists to
    /// prevent.
    #[test]
    fn payload_carries_the_fd_starvation_half_off_box() {
        let native = crate::ui_error::classify_native_ui(crate::ui_error::NativeUiInputs {
            probe_wedged: None,
            window_getter_unresponsive: false,
            last_pong: 1_700_000_000_000,
            pong_age_ms: 600_000,
            last_event_pong: 1_700_000_000_000,
            event_pong_age_ms: 600_000,
            ping: crate::ui_error::PingAsk::NONE,
        });
        const NOW: u64 = 1_800_000_000_000;
        let ping = crate::ui_error::classify_ping_delivery_report(
            crate::ui_error::PingDeliveryInputs {
                last_emit_ok_ms: NOW - 3_000,
                last_emit_fail_ms: 0,
                now_ms: NOW,
                fd: crate::ui_error::FdPressureInputs {
                    open: Some(1_020),
                    soft_limit: Some(1_024),
                    last_exhausted_ms: NOW - 11_000,
                },
            },
            crate::ui_error::PingCounters {
                fd_exhausted_errors: 8_267,
                fd_starved_suppressed: 42,
                ..Default::default()
            },
        );
        let json = serde_json::to_value(HeartbeatUiThread::new(native, ping)).expect("serializes");
        assert_eq!(json["ping_delivery"], "fd_starved");
        assert_eq!(json["fd_pressure"], "starved");
        assert_eq!(json["fd_open"], 1_020);
        assert_eq!(json["fd_soft_limit"], 1_024);
        assert_eq!(json["fd_headroom"], 4);
        assert_eq!(json["fd_exhausted_errors"], 8_267);
        assert_eq!(json["last_fd_exhausted_age_ms"], 11_000);
        assert_eq!(json["fd_starved_suppressed"], 42);
        // The send-side counter keeps its undeliverable-only meaning.
        assert_eq!(json["false_death_suppressed"], 0);
    }

    /// UNKNOWN must serialize as an explicit null, not vanish: absence would
    /// read as "no problem" on a platform where the probe cannot run at all.
    #[test]
    fn payload_ui_thread_unknown_probe_serializes_as_null() {
        let native = crate::ui_error::classify_native_ui(crate::ui_error::NativeUiInputs {
            probe_wedged: None,
            window_getter_unresponsive: false,
            last_pong: 0,
            pong_age_ms: 0,
            last_event_pong: 0,
            event_pong_age_ms: 0,
            ping: crate::ui_error::PingAsk::NONE,
        });
        let json = serde_json::to_value(HeartbeatUiThread::new(native, no_ping_evidence()))
            .expect("serializes");
        assert_eq!(json["probe_wedged"], serde_json::Value::Null);
        assert_eq!(json["event_pong_age_ms"], serde_json::Value::Null);
        // FINDING 7: `wedged` is tri-state on the wire too. This used to
        // assert `false` — the runner asserting "not wedged" about a fact it
        // never established, on the one path by which a wedged UI thread is
        // visible off-box.
        assert_eq!(
            json["wedged"],
            serde_json::Value::Null,
            "UNKNOWN must publish as null, not as a not-wedged claim"
        );
        assert_eq!(json["reason"], "unknown");
    }

    // ---- RT6 — the relay block on the heartbeat wire ----

    #[test]
    fn payload_carries_the_relay_block_with_every_key_present() {
        let payload = HeartbeatPayload {
            hostname: "h".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 9876,
            lan_reachable: false,
            instance_name: None,
            os: "linux".to_string(),
            os_version: None,
            running_task_count: 0,
            running_task_ids: vec![],
            derived_status: "healthy".to_string(),
            ui_error: None,
            recent_crash: None,
            ui_thread: HeartbeatUiThread::new(
                crate::ui_error::classify_native_ui(crate::ui_error::NativeUiInputs {
                    probe_wedged: Some(false),
                    window_getter_unresponsive: false,
                    last_pong: 1,
                    pong_age_ms: 0,
                    last_event_pong: 1,
                    event_pong_age_ms: 0,
                    ping: crate::ui_error::PingAsk::NONE,
                }),
                no_ping_evidence(),
            ),
            relay: parked_relay(),
            app_runtime: None,
        };

        let json = serde_json::to_value(&payload).expect("payload serializes");
        let relay = json["relay"].as_object().expect("relay is an object");
        // Every key present even when null — the contract `ui_thread` sets and
        // the reason a consumer can assume the shape.
        for key in [
            "connected",
            "last_error",
            "consecutive_quick_disconnects",
            "last_connected_at_ms",
        ] {
            assert!(relay.contains_key(key), "relay is missing `{key}`");
        }
        assert_eq!(relay["connected"], serde_json::Value::Null);
        assert_eq!(relay["consecutive_quick_disconnects"], 0);
    }

    /// The whole point of RT6's residual: three relay states that a bare
    /// `connected` boolean renders identically, and that this block separates.
    #[test]
    fn the_relay_block_separates_never_connected_from_flapping() {
        let never = HeartbeatRelay {
            connected: Some(false),
            last_error: Some("401 Unauthorized".to_string()),
            consecutive_quick_disconnects: 0,
            last_connected_at_ms: None,
        };
        let flapping = HeartbeatRelay {
            connected: Some(true),
            last_error: None,
            consecutive_quick_disconnects: 4,
            last_connected_at_ms: Some(1_756_000_000_000),
        };
        let steady = HeartbeatRelay {
            connected: Some(true),
            last_error: None,
            consecutive_quick_disconnects: 0,
            last_connected_at_ms: Some(1_756_000_000_000),
        };

        // Never registered: no ACK has ever been stamped.
        assert!(never.last_connected_at_ms.is_none());
        // Flapping is the case a boolean CANNOT see — `connected` is true in
        // both `flapping` and `steady`, and only the streak tells them apart.
        assert_eq!(flapping.connected, steady.connected);
        assert_ne!(
            flapping.consecutive_quick_disconnects, steady.consecutive_quick_disconnects,
            "the streak is the only field that separates flapping from steady"
        );
    }

    fn recent_crash_with_pid(pid: Option<u32>) -> crate::crash_dumps::RecentCrash {
        crate::crash_dumps::RecentCrash {
            file_path: "/tmp/crash_1.txt".to_string(),
            reported_at: chrono::DateTime::parse_from_rfc3339("2026-11-07T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            panic_location: None,
            panic_message: None,
            thread: None,
            pid,
        }
    }

    /// The heartbeat projection carries the crashed process's pid (coord
    /// finding 9215a649) and omits the key when the dump had none.
    #[test]
    fn heartbeat_recent_crash_serialises_pid_and_omits_it_when_absent() {
        let with = serde_json::to_value(HeartbeatRecentCrash::from(recent_crash_with_pid(Some(
            4242,
        ))))
        .unwrap();
        assert_eq!(with["pid"], serde_json::json!(4242));

        let without =
            serde_json::to_value(HeartbeatRecentCrash::from(recent_crash_with_pid(None))).unwrap();
        assert!(
            without.as_object().unwrap().get("pid").is_none(),
            "pid key must be omitted, not null: {without}"
        );
    }
}
