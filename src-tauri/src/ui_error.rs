//! UI error reporting surface for the runner frontend.
//!
//! Tracks the latest unhandled error observed by the React `ErrorBoundary`
//! at the top of the component tree (see `src/ErrorBoundary.tsx`). The
//! state is exposed to ops via two sinks:
//!
//! 1. The existing [`/health`](crate::mcp_api) endpoint, which now carries
//!    a `derived_status: "healthy" | "degraded" | "errored"` field alongside
//!    a nullable `ui_error` object. Supervisors and the qontinui-web fleet
//!    view poll this to flag runners whose Rust backend is up but whose UI
//!    is broken (errored) or whose embedding subsystem is unreachable
//!    (degraded).
//! 2. The runner's heartbeats (both the operations heartbeat in
//!    [`crate::heartbeat`] and the runner-fleet heartbeat in
//!    [`crate::server_mode`]). Each heartbeat payload includes the
//!    `derived_status` and `ui_error` fields so receivers can react
//!    without polling `/health` separately.
//!
//! Storage is in-memory only (no persistence). A single [`UiErrorState`]
//! lives on [`crate::commands::AppState`]. Reads go through a `RwLock`;
//! writes coalesce repeat occurrences of the same `message`/`digest` into
//! a single record with an incrementing `count` and a sliding
//! `reported_at` timestamp while preserving `first_seen`.
//!
//! # There is deliberately NO backend writer into this state
//!
//! **Decision recorded 2026-08-19**, plan
//! `2026-08-10-popout-webview2-creation-failure` Phase 3, after review of a
//! first cut that added one (`report_from_backend`, since deleted). The
//! function is gone; this is why, so nobody re-adds it as an obvious
//! convenience. `ui_error_has_exactly_one_writer` pins it as a test.
//!
//! `ui_error` is not a general "something went wrong in the UI" channel. It
//! means one specific thing — *the React error boundary at the top of the main
//! window's component tree caught an unhandled error* — and three properties
//! follow from that meaning, all of which a backend writer breaks:
//!
//! 1. **It is a latch with exactly one clear path, and that path is the
//!    frontend's.** The only clearer is [`clear_ui_error`], invoked from
//!    `src/ErrorBoundary.tsx`'s `componentDidUpdate` behind
//!    `prevState.hasError && !this.state.hasError`. A fresh mount starts
//!    `hasError === false`, so that transition can *never* fire for an error
//!    the boundary did not itself raise. Anything the backend writes here is
//!    therefore latched for the **lifetime of the process**.
//! 2. **Every consumer reads it as "the main window's tree is dead."**
//!    `mcp_api.rs`'s `/health` maps any `ui_error` to
//!    `derived_status: "errored"` (via [`compute_derived_status`]) and
//!    `mcp::ui_bridge::request` maps it to `FrontendState::TreeCrashed`, i.e.
//!    `frontendReady: false`. Downstream of that, qontinui-web's dispatcher
//!    refuses to auto-select the runner (503 `runner_unhealthy`), the runner
//!    disappears from every picker, and the supervisor attributes later dev
//!    actions as `D3Category::Contradiction`.
//! 3. **So a non-main webview failure written here is both a permanent latch
//!    and a lie** — it takes an otherwise-healthy runner out of the fleet's
//!    dispatch pool, forever, because one pop-out window failed. On the pop-out
//!    defect this plan is about, that would have broken the very UI-Bridge
//!    readiness the plan exists to restore.
//!
//! What the backend uses instead, per failure class:
//!
//! * **A window that was built without a webview** — the builder returns `Err`
//!   (`webview_recovery::verify_window_has_a_webview`), which is loud where it
//!   belongs: the interactive pop-out path logs `tracing::error!` and fails the
//!   `open_terminal_window` invoke back to the caller that asked for the
//!   window; boot-restore logs and skips; the *main* window's builder makes it
//!   fatal to startup and to the recovery ladder's terminal rung. D4's
//!   "loud, never silently successful" is satisfied by the `Err` + the log, not
//!   by a health latch.
//! * **A non-main webview that later dies** — an `error!` log line naming the
//!   window (`webview_recovery::attach_non_main_process_failed_handler`).
//! * **The MAIN window's UI dying** — already covered, and by a signal with the
//!   properties a health signal needs: [`ui_dead_now`] over
//!   `ui_bridge_last_pong`. It is **self-clearing** (the next pong retracts it)
//!   and it is **attributed to the right window** (only a pong labeled with
//!   the main window's label stamps it — see [`ingest_window_pong`]). That is
//!   the shape a backend-observed health signal has to
//!   have; `ui_error` is not it.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Runtime;
use tokio::sync::RwLock;

/// A single unhandled frontend error.
///
/// Serialized as part of the `/health` response and every heartbeat payload
/// when `UiErrorState::get()` returns `Some`. `first_seen` is pinned to the
/// first report; `reported_at` slides forward on coalesced repeats. `count`
/// counts the number of `report()` calls that collapsed into this record.
#[derive(Debug, Clone, Serialize)]
pub struct UiError {
    /// `error.message` from the React error boundary. Always present.
    pub message: String,
    /// `error.stack` if available. Minified builds may omit this.
    pub stack: Option<String>,
    /// React's `ErrorInfo.componentStack`, if available.
    pub component_stack: Option<String>,
    /// React 18+ production error digest (when the render error was from a
    /// minified bundle). Used as the coalescing key when both sides have one.
    pub digest: Option<String>,
    /// When the error first fired (pinned — not updated by repeat reports).
    pub first_seen: DateTime<Utc>,
    /// When the most recent matching report fired. Updated each coalesce.
    pub reported_at: DateTime<Utc>,
    /// Number of reports that collapsed into this record (>= 1).
    pub count: u32,
}

/// Shared in-memory holder for the current UI error, if any.
///
/// Wraps a single-slot `Option<UiError>`. Concurrent reads are cheap
/// (`RwLock::read`); writes serialize through `RwLock::write`. Construct
/// exactly one instance on [`crate::commands::AppState`].
#[derive(Debug, Default)]
pub struct UiErrorState {
    inner: Arc<RwLock<Option<UiError>>>,
}

impl UiErrorState {
    /// Create an empty state. Equivalent to `Default::default()`; provided
    /// so callers can be explicit at the AppState construction site.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(None)),
        }
    }

    /// Record a UI error.
    ///
    /// If an existing record matches (same `digest` when both records have
    /// one, otherwise same `message`), increments `count` and updates
    /// `reported_at` + the latest `stack`/`component_stack` snapshot, but
    /// keeps `first_seen`. Otherwise replaces the slot with a fresh
    /// record whose `first_seen = reported_at = now` and `count = 1`.
    pub async fn report(
        &self,
        message: String,
        stack: Option<String>,
        component_stack: Option<String>,
        digest: Option<String>,
    ) {
        let now = Utc::now();
        let mut guard = self.inner.write().await;

        let matches = guard
            .as_ref()
            .map(|existing| matches_existing(existing, &message, digest.as_deref()))
            .unwrap_or(false);

        if matches {
            if let Some(existing) = guard.as_mut() {
                existing.count = existing.count.saturating_add(1);
                existing.reported_at = now;
                // Keep first_seen pinned. Refresh the freshest snapshot of
                // optional fields in case the new report carries more
                // context than the first one did.
                if stack.is_some() {
                    existing.stack = stack;
                }
                if component_stack.is_some() {
                    existing.component_stack = component_stack;
                }
                if digest.is_some() {
                    existing.digest = digest;
                }
                // message intentionally not overwritten — matching key.
            }
        } else {
            *guard = Some(UiError {
                message,
                stack,
                component_stack,
                digest,
                first_seen: now,
                reported_at: now,
                count: 1,
            });
        }
    }

    /// Wipe the current record. Called by the frontend error boundary when
    /// it recovers from an error state.
    pub async fn clear(&self) {
        let mut guard = self.inner.write().await;
        *guard = None;
    }

    /// Read a clone of the current record, if any. Cheap for hot paths
    /// like `/health` and heartbeats (clone is a few small fields).
    pub async fn get(&self) -> Option<UiError> {
        self.inner.read().await.clone()
    }
}

/// Determine whether an incoming report should coalesce into `existing`.
///
/// Priority: if both sides carry a non-empty `digest`, match on that
/// (React 18+ production builds). Otherwise fall back to `message`
/// equality. An empty digest on either side falls back to message match.
fn matches_existing(existing: &UiError, message: &str, digest: Option<&str>) -> bool {
    match (existing.digest.as_deref(), digest) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a == b,
        _ => existing.message == message,
    }
}

// ---------------------------------------------------------------------------
// UI liveness predicate
// ---------------------------------------------------------------------------

/// Diagnostics rung: how long since the last frontend pong before the
/// UI-Bridge diagnostics surfaces call the frontend `Stale`.
///
/// This is the pre-existing 30s threshold that
/// `crate::mcp::ui_bridge::request::classify_frontend_state` has always
/// applied — extracted here so there is exactly one definition of it.
pub const UI_STALE_AFTER_MS: u64 = 30_000;

/// Status rung: how long since the last frontend pong before
/// [`compute_derived_status`] calls the UI dead and reports `errored`.
///
/// Deliberately slacker than [`UI_STALE_AFTER_MS`] because this rung can
/// trigger recovery, and a status that flaps would drive a recovery loop.
/// Rust emits `ui-bridge-ping` unconditionally every 3s (the `ui-bridge-ping`
/// OS thread in `ui_ping.rs`) and the frontend answers `ui-bridge-pong`, so `last_pong`
/// advances on its own whenever the MAIN window's UI is alive (pop-out pongs
/// do not advance it — [`ingest_window_pong`]). 90s is therefore **30
/// consecutive missed pings** — far outside anything a GC pause or a busy
/// main thread can produce.
///
/// The ordering `UI_STALE_AFTER_MS < UI_DEAD_AFTER_MS` is load-bearing: the
/// two calibrations may only ever escalate in one direction, so diagnostics
/// say `Stale` well before status says dead. A drift-guard test locks it in.
pub const UI_DEAD_AFTER_MS: u64 = 90_000;

/// Was a UI alive, and has it stopped checking in?
///
/// The single shared staleness predicate over the `ui_bridge_last_pong`
/// atomic. Both the diagnostics ladder (`classify_frontend_state`, at
/// [`UI_STALE_AFTER_MS`]) and the status ladder ([`compute_derived_status`],
/// at [`UI_DEAD_AFTER_MS`]) call it, so the two surfaces cannot drift into
/// disagreeing about whether the same frontend is alive.
///
/// # The `last_pong == 0` guard
///
/// `last_pong == 0` means **no UI has ever checked in**, which is not the
/// same thing as a UI that died — so it returns `false` (not stale). Three
/// real cases live in that window:
///
/// 1. **Server mode.** `QONTINUI_SERVER_MODE` (`launch_env.rs`,
///    `LaunchEnv::server_mode`) makes `main.rs:3319` log "Skipping main
///    window creation (server mode)" and skip the `WebviewWindowBuilder`
///    branch entirely. Such a runner never mounts a webview, never pongs,
///    and holds `last_pong == 0` for its whole process lifetime. This is the
///    primary real-world reason the guard exists: without it every
///    server-mode instance would report `errored` forever.
/// 2. **Boot.** Every windowed runner spends its first seconds here, before
///    React mounts and the SDK answers the first ping.
/// 3. **Failed window creation.** If the window never came up there is
///    nothing to declare dead; the `WindowMissing` / `NeverPonged` rungs of
///    `classify_frontend_state` describe that case far better than a
///    staleness verdict would.
///
/// `after_ms` picks the calibration; pass one of the two constants above
/// rather than a literal.
pub fn ui_stale(last_pong: u64, pong_age_ms: u64, after_ms: u64) -> bool {
    last_pong > 0 && pong_age_ms > after_ms
}

/// [`ui_stale`] at [`UI_DEAD_AFTER_MS`], reading the pong stamp straight off
/// `AppState::ui_bridge_last_pong` and the age off the wall clock.
///
/// For the status sinks (the heartbeat loops) that do not already have a
/// `pong_age_ms` in scope, so the NTP-safe age arithmetic is written once.
/// `last_pong` is a wall-clock stamp, so a backwards clock step (NTP
/// correction, sleep/resume) can leave it AHEAD of now; `saturating_sub` reads
/// a pong from the "future" as age 0 — maximally fresh, the honest answer —
/// where a plain subtraction would underflow and panic.
pub fn ui_dead_now(last_pong: &std::sync::atomic::AtomicU64) -> bool {
    let last_pong = last_pong.load(std::sync::atomic::Ordering::Relaxed);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let pong_age_ms = if last_pong > 0 {
        now_ms.saturating_sub(last_pong)
    } else {
        0
    };
    ui_stale(last_pong, pong_age_ms, UI_DEAD_AFTER_MS)
}

// ---------------------------------------------------------------------------
// Pong provenance + native UI-thread liveness
// ---------------------------------------------------------------------------

/// How long since the last **event-provenance** pong (see
/// [`record_event_pong`]) before the native event loop is judged to have
/// stopped delivering events to a renderer that is still demonstrably alive.
///
/// Deliberately the same number as [`UI_DEAD_AFTER_MS`], and deliberately a
/// separate constant: it measures a *different fact* (the loop stopped
/// delivering) off a *different stamp*, and the two calibrations must be free
/// to move apart without one silently dragging the other. The 3s
/// `ui-bridge-ping` cadence makes this 30 consecutive pings SENT and
/// unanswered — [`classify_native_ui`] fires only when pings were emitted,
/// unanswered, for this whole window (the run began after the last event pong
/// and is at least this old) and are still being emitted
/// ([`PING_EMIT_FRESH_MS`]). A ping that was never sent (a dead ping thread,
/// or the old runtime-starved ping task) reads `ping_not_emitted`, not
/// undelivered.
pub const UI_EVENT_DEAD_AFTER_MS: u64 = UI_DEAD_AFTER_MS;

/// Wall-clock ms of the last pong whose arrival PROVES the native event loop
/// pumped — 0 until the first one.
///
/// # Why this atom exists (the 2026-08-19 finding)
///
/// `AppState::ui_bridge_last_pong` serves **two independent liveness facts
/// through one slot**, and that is the defect. The frontend answers
/// `ui-bridge-ping` (over HTTP first since the 2026-10-19 ui-wedge plan, the
/// Tauri event as fallback), but it ALSO runs an unconditional 3s HTTP pong as
/// a safety net (`src/hooks/useUIBridgeEventHandler.ts`). WebView2 services `fetch` in the
/// browser/network process, **not** on the host's UI thread — so during a
/// native message-loop hang with a live renderer the HTTP pong keeps landing,
/// `ui_bridge_last_pong` stays fresh, [`ui_stale`] never fires and
/// `derived_status` stays `healthy` forever. There was no detection floor at
/// all for that failure, not a 90s one.
///
/// This stamp advances **only** on evidence that the loop delivered something
/// to the renderer:
///
/// * `POST /ui-bridge/pong?source=event` — the PRIMARY answer to a
///   delivered ping: reaching the ping listener at all proves the loop
///   delivered it, and the return leg goes over HTTP (served on `mcp-api-rt`)
///   because a JS `emit` is an async Tauri command that runs on `app-rt` and
///   never settles while `app-rt` is starved (`answerPing` in
///   `src/hooks/ui-bridge-events/utils.ts`);
/// * the `ui-bridge-pong` Tauri event listener — the fallback leg, used when
///   the HTTP answer fails or does not settle in time;
/// * `ui-bridge-response` / `POST /ui-bridge/ipc-response` — a
///   `ui-bridge-request` emitted through the loop reached the renderer and
///   was answered.
///
/// The unconditional safety-net pong (`?source=safety-net`, and any unlabeled
/// `POST /ui-bridge/pong` from an older frontend or an external caller) does
/// **not** advance it: arriving over HTTP proves the renderer is alive and
/// nothing at all about the native loop.
///
/// # Reading the two stamps together
///
/// * native loop wedged, renderer alive → **event pong stale, any-pong
///   fresh** → this bug (2026-08-19). Only the split can express it — and
///   only when the runner ASKED: a stale event pong proves loop non-delivery
///   only if pings were emitted, unanswered, for the whole
///   [`UI_EVENT_DEAD_AFTER_MS`] window and are still being emitted (the rule
///   in [`classify_native_ui`]). Otherwise the stamp may be stale because
///   nobody asked, and the verdict is UNKNOWN (`ping_not_emitted`) — measured
///   on spaceship 2026-10-18/19, when the ping task starved on `app-rt` for
///   minutes while the loop pumped.
/// * renderer / browser process dead (the 2026-08-01 mode) → **both stale** →
///   [`ui_stale`] fires exactly as it already did; provenance changes nothing.
/// * loop healthy → both fresh.
///
/// A process-global rather than an `AppState` field on purpose: the one
/// detector proved to keep running through a wedge is
/// [`crate::health_monitor`]'s dedicated OS thread, which holds no
/// `AppState` and no runtime. A liveness fact only an `AppState` holder can
/// read is unreadable exactly when it matters.
static LAST_EVENT_PONG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Stamp an **event-provenance** pong. See [`LAST_EVENT_PONG_MS`] for which
/// call sites qualify — and, more importantly, which do not.
///
/// `fetch_max`, not `store`: this is a "last pong" clock, so it must only ever
/// move FORWARD. Two pongs racing here each sample their own instant before
/// writing, so a thread preempted between its sample and its store would
/// otherwise publish the older of the two and make the loop look staler than
/// it is. [`record_event_pong_at`] is the other writer and takes the same
/// care.
pub fn record_event_pong() {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    record_event_pong_at(now_ms);
}

/// [`record_event_pong`] with the instant passed in — the one place the
/// forward-only rule is spelled, so no call site can forget it.
fn record_event_pong_at(now_ms: u64) {
    let prev = LAST_EVENT_PONG_MS.fetch_max(now_ms, std::sync::atomic::Ordering::Relaxed);
    if now_ms >= prev {
        // The stamp (fetch_max above) and this snapshot are separate writes, so
        // racing pongs can pair the newest stamp with another pong's snapshot,
        // in EITHER direction (a preempted older pong can store a later total
        // after a newer pong stored its own). The error is bounded by the
        // starvation accrued during that preemption window (normally small
        // against the 90 s dead window, though OS descheduling on a thrashing
        // box is not bounded by anything here), and it can shift
        // starved-since either way.
        // This pong is the newest: pair it with `app-rt`'s cumulative starved
        // time, so a later reader can tell how much of the pong's age was
        // starvation ([`app_runtime_starved_since_last_event_pong_ms`]).
        let snapshot = qontinui_runner_lib::runtime_lag::app_runtime_starved_total_ms()
            .map_or(0, |t| t.saturating_add(1));
        LAST_EVENT_PONG_STARVED_TOTAL_MS.store(snapshot, std::sync::atomic::Ordering::Relaxed);
    }
}

/// `app-rt`'s cumulative starved ms (`runtime_lag::app_runtime_starved_total_ms`)
/// as read when the newest event pong was recorded, PLUS 1; 0 = UNKNOWN (no
/// pong yet, or the probe could not answer then).
static LAST_EVENT_PONG_STARVED_TOTAL_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// How many ms `app-rt` has spent starved since the newest event pong was
/// recorded. `None` = UNKNOWN: no snapshot beside that pong, or the probe
/// cannot answer now. Approximate, not exact (see the stamp/snapshot race in
/// [`record_event_pong_at`]); apart from that race it is an upper bound: an
/// episode's start is
/// backdated to its last tick, so a pong landing in the up-to-~5.25 s before
/// the watcher notices that episode has the episode's pre-pong part counted
/// here too (at most once per pong; small against the 90 s dead window).
pub fn app_runtime_starved_since_last_event_pong_ms() -> Option<u64> {
    let at = LAST_EVENT_PONG_STARVED_TOTAL_MS.load(std::sync::atomic::Ordering::Relaxed);
    if at == 0 {
        return None;
    }
    let now = qontinui_runner_lib::runtime_lag::app_runtime_starved_total_ms()?;
    Some(now.saturating_sub(at - 1))
}

/// The last event-provenance pong stamp (ms since epoch), or 0 if none has
/// ever arrived. 0 is UNKNOWN — never "the loop is dead"; see [`ui_stale`]'s
/// `last_pong == 0` guard, which this reuses verbatim.
pub fn last_event_pong() -> u64 {
    LAST_EVENT_PONG_MS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Age in ms of the last event-provenance pong, read off the wall clock.
///
/// `0` when none has ever landed — the caller pairs it with
/// [`last_event_pong`] so [`ui_stale`]'s never-seen guard can distinguish
/// UNKNOWN from fresh. `saturating_sub` for the same NTP reason as
/// [`ui_dead_now`].
pub fn last_event_pong_age_ms() -> u64 {
    let stamp = last_event_pong();
    if stamp == 0 {
        return 0;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    now_ms.saturating_sub(stamp)
}

// ───────────── renderer-alive pongs are scoped to the MAIN window ─────────────
//
// Plan 2026-09-19-runner-render-process-crash-recovery-is-a-no-op-and-popout-pongs-mask-it,
// Phase 1.
//
// `ui-bridge-ping` is an unfiltered broadcast, and every webview built from the
// embedded bundle — the main window AND every pop-out terminal window — mounts
// `useUIBridgeEventHandler` and answers it. Until the pongs carried the
// sender's window label, all of them landed in the one
// `AppState::ui_bridge_last_pong` atom, so a single live pop-out kept a crashed
// main renderer reading alive to every reader of that atom: `ui_dead`, the
// heartbeat recovery backstop, the relay verdict, the UI-Bridge readiness gate,
// `/health`, and the recovery ladder's own pong verification.
//
// The two stamps are scoped differently ON PURPOSE:
//
// * `ui_bridge_last_pong` means "the MAIN window's renderer is alive". Only a
//   pong labeled with `qontinui_runner_lib::get_main_window_label()` stamps it.
//   An UNLABELED pong is not main evidence either — every runner embeds its
//   own frontend, so there is no older bundle to protect, and the only
//   unlabeled sender left is an external caller, which is itself a masking
//   source. Unknown provenance is the weaker claim, as for `?source=`.
// * [`LAST_EVENT_PONG_MS`] means "the native event loop delivered our ping".
//   There is ONE tao event loop per process, shared by every window, so a
//   pop-out's event pong is genuine evidence it pumps. It stays process-wide;
//   scoping it to main would make an occluded or crashed main read as a wedged
//   loop, which is a different failure with a different remedy.
//
// Every pong, main or not, also lands in a small per-window map so `/health`
// can show WHICH windows are answering — the one question the old single atom
// made unanswerable during the 2026-09-18 incident.

/// Key under which an unlabeled pong is recorded in the per-window map. Angle
/// brackets make it impossible to collide with a real Tauri window label.
pub const UNLABELED_PONG_KEY: &str = "<unlabeled>";

/// Upper bound on the per-window pong map. Pop-out labels are unique per
/// window and a closed window never retracts its entry, so without a bound a
/// long-lived runner would accumulate one row per pop-out ever opened. The
/// stalest row is evicted first — it is the one least likely to be alive.
const WINDOW_PONG_MAP_CAP: usize = 32;

/// `label → wall-clock ms of its last pong`, for diagnostics only. Nothing
/// decides liveness from it; see [`window_pong_report`].
static WINDOW_PONGS: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Is a pong from `label` evidence that the MAIN window's renderer is alive?
///
/// Pure. `None` (unlabeled) is never main evidence — see the section comment.
pub fn is_main_window_pong(label: Option<&str>, main_label: &str) -> bool {
    label == Some(main_label)
}

/// The document nonce the MAIN window's most recent identified pong carried,
/// or `None` if no main-window pong has ever carried one in this process.
///
/// # Why a window label is not enough
///
/// A reload REPLACES the document behind one window label, and
/// `ICoreWebView2::Reload()` only *accepts* the navigation — the pre-reload
/// document keeps answering pings, and keeps sending its unconditional 3 s
/// safety-net pong, until the new one takes over. So "a pong on the main label,
/// stamped after the reload was dispatched" is satisfied by the very page the
/// reload was supposed to replace. The frontend mints one nonce per bundle load
/// (`src/hooks/ui-bridge-events/utils.ts` `DOCUMENT_NONCE`), which is one per
/// document, and every pong carries it; a rung is credited only when the nonce
/// CHANGED (see [`document_identity_changed`]).
///
/// Only a MAIN-window pong carrying a nonce writes this — a pop-out has its own
/// document and its own nonce, and an unlabeled or nonce-less pong leaves the
/// last known value alone rather than erasing it.
static MAIN_DOCUMENT_NONCE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The main window's current document nonce. `None` = no main-window pong has
/// ever identified its document — UNKNOWN, never "a new document".
pub fn main_document_nonce() -> Option<String> {
    MAIN_DOCUMENT_NONCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Does the main window's document nonce prove a DIFFERENT document is ponging
/// now than the one that was ponging when a recovery rung was dispatched?
///
/// Pure, and deliberately fail-closed on every absence — "an absent nonce is
/// not evidence of a new document":
///
/// * `(Some(before), Some(after))` → the honest comparison. Equal means the
///   page that answered is the same one the rung was meant to replace, which is
///   exactly the false credit this check exists to refuse.
/// * `(None, Some(_))` → nothing was ponging an identified document before the
///   rung, and something identified is ponging now. There is no predecessor
///   whose pong could be miscredited, so the strictly-after timestamp is sound
///   evidence on its own. This is also what keeps the check from WEAKENING the
///   recreate rung on a runner whose main window never came up at all.
/// * `(None, None)` → nothing was identified before the rung and nothing is
///   identified now. An unidentified pong after an unidentified void is no
///   evidence of anything, least of all of a NEW document, so it is refused
///   like every other absence. It cannot deadlock a rung: every pong the
///   frontend sends carries `DOCUMENT_NONCE` on both legs
///   (`src/hooks/ui-bridge-events/utils.ts`), so a rebuilt or reloaded window
///   always identifies itself within the rung's deadline — the only
///   nonce-less ingests in this crate are the IPC-response paths, which are
///   deliberately fail-closed for exactly this reason.
/// * `(Some(_), None)` → an identity vanished. Unreachable while this store
///   only ever moves forward to `Some`, and refused rather than assumed.
pub fn document_identity_changed(at_rung: Option<&str>, now: Option<&str>) -> bool {
    match (at_rung, now) {
        (Some(before), Some(after)) => before != after,
        (None, Some(_)) => true,
        // Both absences: nothing to compare, so nothing is proved.
        (None, None) | (Some(_), None) => false,
    }
}

fn record_main_document_nonce(document: Option<&str>) {
    record_main_document_nonce_into(&MAIN_DOCUMENT_NONCE, document);
}

/// [`record_main_document_nonce`] against a caller-supplied slot, so the
/// value semantics (an empty or absent nonce leaves the last known identity
/// alone; a new one replaces it) are testable on a LOCAL mutex rather than on
/// the process-global [`MAIN_DOCUMENT_NONCE`] that sibling tests write
/// concurrently. Same split, and the same reason, as [`insert_bounded`].
fn record_main_document_nonce_into(
    slot: &std::sync::Mutex<Option<String>>,
    document: Option<&str>,
) {
    let Some(document) = document.filter(|d| !d.is_empty()) else {
        return;
    };
    let mut slot = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.as_deref() != Some(document) {
        *slot = Some(document.to_string());
    }
}

/// Ingest one liveness pong (or IPC response) from the window `label`.
///
/// * stamps `last_pong` (`AppState::ui_bridge_last_pong`) **only** when the
///   label is the main window's;
/// * records `document` as the main window's current document nonce, again
///   only for a main-labeled pong ([`MAIN_DOCUMENT_NONCE`]);
/// * stamps the process-wide event-loop clock ([`record_event_pong`]) when
///   `event_provenance` is set, whatever window sent it;
/// * records the pong in the per-window diagnostic map.
///
/// Returns whether the pong was main-window evidence, so a caller that also
/// wakes the UI-Bridge readiness gate does so for the main window only — a
/// pop-out mounting must not open a gate whose requests the main window
/// serves.
///
/// This is the ONE writer of `ui_bridge_last_pong`; every pong and IPC-response
/// path goes through it so the scoping rule cannot be applied at some sites
/// and forgotten at others.
pub fn ingest_window_pong(
    last_pong: &std::sync::atomic::AtomicU64,
    label: Option<&str>,
    document: Option<&str>,
    event_provenance: bool,
) -> bool {
    ingest_window_pong_at(
        last_pong,
        label,
        document,
        event_provenance,
        qontinui_runner_lib::get_main_window_label(),
        now_ms_epoch(),
    )
}

/// [`ingest_window_pong`] with the main label and the clock passed in, so the
/// scoping rule is testable without a Tauri app or a real clock.
pub fn ingest_window_pong_at(
    last_pong: &std::sync::atomic::AtomicU64,
    label: Option<&str>,
    document: Option<&str>,
    event_provenance: bool,
    main_label: &str,
    now_ms: u64,
) -> bool {
    let is_main = is_main_window_pong(label, main_label);
    if is_main {
        // The nonce is published BEFORE the stamp, so a watcher that reads the
        // stamp first (`webview_recovery::watch_for_main_pong`) and the nonce
        // second can never see a fresh pong paired with the identity of the
        // document that preceded it.
        record_main_document_nonce(document);
        last_pong.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    }
    if event_provenance {
        record_event_pong_at(now_ms);
    }
    record_window_pong_diagnostic(label.unwrap_or(UNLABELED_PONG_KEY), now_ms);
    is_main
}

fn record_window_pong_diagnostic(key: &str, now_ms: u64) {
    // A poisoned lock only means a panic elsewhere mid-insert; the map is
    // diagnostic, so recover it rather than dropping every later pong.
    let mut map = WINDOW_PONGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    insert_bounded(&mut map, key, now_ms, WINDOW_PONG_MAP_CAP);
}

/// Insert `key → now_ms`, then evict the stalest rows until at most `cap`
/// remain. Split out so the bound is testable on a local map rather than on
/// the process-global one sibling tests write concurrently.
fn insert_bounded(
    map: &mut std::collections::BTreeMap<String, u64>,
    key: &str,
    now_ms: u64,
    cap: usize,
) {
    map.insert(key.to_string(), now_ms);
    while map.len() > cap {
        let Some(stalest) = map
            .iter()
            .min_by_key(|(_, stamp)| **stamp)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.remove(&stalest);
    }
}

/// Who sent a Tauri `ui-bridge-pong`, parsed out of its payload
/// (`{ timestamp, label, doc }`).
///
/// Both halves are `Option` because both are absent from a payload this
/// process did not write — and both absences read the same way: not evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PongEventSender {
    /// The sending window's Tauri label. `None` ⇒ not main-window evidence.
    pub label: Option<String>,
    /// The sending document's nonce. `None` ⇒ the document is unidentified,
    /// which [`document_identity_changed`] never reads as a new one.
    pub document: Option<String>,
}

/// Parse a Tauri `ui-bridge-pong` payload into its [`PongEventSender`].
///
/// Tolerates the Tauri 2.x double-serialization the `ui-bridge-response`
/// listener documents (the payload arriving as a JSON string that itself
/// contains the object). Anything unparseable is an empty sender — an
/// unlabeled, unidentified pong.
pub fn pong_event_sender(payload: &str) -> PongEventSender {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
        return PongEventSender::default();
    };
    let value = match value {
        serde_json::Value::String(inner) => match serde_json::from_str(&inner) {
            Ok(v) => v,
            Err(_) => return PongEventSender::default(),
        },
        other => other,
    };
    let field = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    PongEventSender {
        label: field("label"),
        document: field("doc"),
    }
}

/// One row of the per-window pong report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPongRow {
    /// The window label the pong carried, or [`UNLABELED_PONG_KEY`].
    pub label: String,
    /// Whether this window's pongs count as main-window evidence.
    pub main: bool,
    /// Wall-clock ms of this window's last pong.
    pub last_pong: u64,
    /// Age of `last_pong` at report time (saturating, for the NTP reason
    /// [`ui_dead_now`] documents).
    pub age_ms: u64,
}

/// The per-window pong map as report rows, ordered by label. Diagnostic only:
/// liveness is decided from `ui_bridge_last_pong`, never from this.
pub fn window_pong_report(now_ms: u64) -> Vec<WindowPongRow> {
    let main_label = qontinui_runner_lib::get_main_window_label();
    let map = WINDOW_PONGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.iter()
        .map(|(label, stamp)| WindowPongRow {
            label: label.clone(),
            main: is_main_window_pong(Some(label), main_label),
            last_pong: *stamp,
            age_ms: now_ms.saturating_sub(*stamp),
        })
        .collect()
}

// ─────────────────── ping deliverability (2026-09-01 plan) ───────────────────
//
// `ui_dead` accepts pong-freshness as its ONLY evidence, and a pong is produced
// only if a `ui-bridge-ping` was DELIVERED. So a ping that never left the
// runner is indistinguishable, to that verdict, from a UI that refused to
// answer one — and those need opposite responses: recreate the webview, versus
// fix the transport.
//
// Measured 2026-09-01 on Windows: 119,012 `PostMessage failed … Invalid window
// handle (0x80070578)` while `/health` reported `frontendReady: true` and
// `page-summary` rendered every window — against 49 `heartbeat_stale`
// recoveries. The emit that produced them was
// `let _ = handle.emit("ui-bridge-ping", …)`: an unfiltered broadcast whose
// `Result` was DISCARDED, so nothing anywhere could see the ping failing.
//
// These stamps are the missing half of the verdict. They are module-level
// atomics for the same reason `LAST_EVENT_PONG_MS` is: the heartbeat holds an
// `Arc<AppState>` and no runtime, and a liveness fact only an `AppState` holder
// can read is unreadable exactly when it matters.

/// Wall-clock ms of the last ping emit that SUCCEEDED. 0 = none ever.
static PING_EMIT_OK_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Wall-clock ms of the last ping emit that FAILED. 0 = none ever.
static PING_EMIT_FAIL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Monotonically increasing count of failed ping emits, for `/health`.
static PING_EMIT_FAIL_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// How many times a stale-pong death verdict was SUPPRESSED because the ping
/// could not be delivered. A suppression nobody can see is the same defect in
/// the other direction, so this is published on `/health`.
static FALSE_DEATH_SUPPRESSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Stamp a ping emit that returned `Ok`. The ping reached the window layer, so
/// a pong that does not come back is evidence about the UI.
pub fn record_ping_emit_ok() {
    let now = now_ms_epoch();
    PING_EMIT_OK_MS.store(now, std::sync::atomic::Ordering::Relaxed);
    let pong = LAST_EVENT_PONG_MS.load(std::sync::atomic::Ordering::Relaxed);
    let first = FIRST_UNANSWERED_PING_OK_MS.load(std::sync::atomic::Ordering::Relaxed);
    FIRST_UNANSWERED_PING_OK_MS.store(
        next_first_unanswered(first, pong, now),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The start of the current unanswered run after a successful emit at `now`.
///
/// A new run OPENS at `now` when the previous one was answered — an event pong
/// landed at or after its start (`first <= last_event_pong`), which includes
/// "no run yet" (`first == 0`). Otherwise the run is still open and KEEPS its
/// start: the runner has been asking since `first` and nobody has answered.
fn next_first_unanswered(first: u64, last_event_pong: u64, now: u64) -> u64 {
    if first <= last_event_pong {
        now
    } else {
        first
    }
}

/// Wall-clock ms of the first successful ping emit after the last event
/// pong — the start of the current run of pings sent and not yet answered.
/// 0 = none ever. Reset by the next emit once an event pong lands after it.
static FIRST_UNANSWERED_PING_OK_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Stamp a ping emit that returned `Err`. Nothing asked the UI anything, so a
/// missing pong is evidence about the TRANSPORT.
pub fn record_ping_emit_failure() {
    PING_EMIT_FAIL_MS.store(now_ms_epoch(), std::sync::atomic::Ordering::Relaxed);
    PING_EMIT_FAIL_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// `(failed_emits, last_ok_ms, last_fail_ms)` for the `/health` `uiThread` block.
pub fn ping_emit_report() -> (u64, u64, u64) {
    (
        PING_EMIT_FAIL_COUNT.load(std::sync::atomic::Ordering::Relaxed),
        PING_EMIT_OK_MS.load(std::sync::atomic::Ordering::Relaxed),
        PING_EMIT_FAIL_MS.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Count one suppressed false-death verdict.
pub fn record_false_death_suppressed() {
    FALSE_DEATH_SUPPRESSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// How many death verdicts have been suppressed as undeliverable-ping.
pub fn false_death_suppressed_count() -> u64 {
    FALSE_DEATH_SUPPRESSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// How many stale-pong death verdicts were SUPPRESSED because the runner was
/// out of file descriptors ([`PingDelivery::Starved`]). Kept apart from
/// [`FALSE_DEATH_SUPPRESSED`] so that counter keeps the undeliverable-only
/// meaning fleet consumers already read it with.
static FD_STARVED_SUPPRESSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Count one death verdict suppressed as fd starvation.
pub fn record_fd_starved_suppressed() {
    FD_STARVED_SUPPRESSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// How many death verdicts have been suppressed as fd starvation.
pub fn fd_starved_suppressed_count() -> u64 {
    FD_STARVED_SUPPRESSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Count one suppression against the counter for the arm that caused it.
/// A no-op for a verdict that does not suppress.
pub fn record_suppression(delivery: PingDelivery) {
    match delivery {
        PingDelivery::Undeliverable => record_false_death_suppressed(),
        PingDelivery::Starved => record_fd_starved_suppressed(),
        PingDelivery::Corroborated | PingDelivery::Unknown => {}
    }
}

/// Read the live descriptor-pressure inputs — headroom from the census plus
/// the exhaustion stamp — together with the exhaustion COUNT, from ONE read of
/// the stamp atomics so the published count and the stamp the verdict was
/// decided from cannot disagree. Every unreadable side stays `None` —
/// UNKNOWN, never 0.
pub fn fd_pressure_snapshot_now() -> (FdPressureInputs, u64) {
    let headroom = crate::util::egress_context::fd_headroom();
    let (fd_exhausted_errors, last_exhausted_ms) =
        qontinui_runner_lib::util::resource_exhaustion::fd_exhaustion_report();
    (
        FdPressureInputs {
            open: headroom.open.counted(),
            soft_limit: headroom.soft_limit.counted(),
            last_exhausted_ms,
        },
        fd_exhausted_errors,
    )
}

/// [`now_ms_epoch`] for callers outside this module that must pin the SAME
/// instant across several derived values (the `/health` handler does).
pub fn now_ms_epoch_pub() -> u64 {
    now_ms_epoch()
}

fn now_ms_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Everything [`classify_ping_delivery`] decides from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingDeliveryInputs {
    /// `PING_EMIT_OK_MS`. 0 = no successful emit has ever been recorded.
    pub last_emit_ok_ms: u64,
    /// `PING_EMIT_FAIL_MS`. 0 = no failed emit has ever been recorded.
    pub last_emit_fail_ms: u64,
    /// Wall clock, passed in so the classifier stays pure.
    pub now_ms: u64,
    /// The RECEIVE side (plan 2026-09-09 pong receive path). A delivered ping
    /// whose pong cannot be received — because the runner has no descriptor
    /// to accept the `/ui-bridge/pong` socket on — is as silent as a dead UI.
    /// See [`classify_fd_pressure`].
    pub fd: FdPressureInputs,
}

// ───────────── descriptor pressure (plan 2026-09-09 pong receive path) ─────────────
//
// #1384 closed the SEND side: a ping that could not be emitted is not evidence
// about the UI. The RECEIVE side had no equivalent, because a pong that never
// arrives produces nothing — and nothing is also what a quiet healthy second
// looks like. Measured 2026-09-02 on `merytshost` (Linux): 0 failed emits,
// 8,267 `Too many open files (os error 24)`, 240 recovery ladders run to
// EXHAUSTED and 7 native dialogs raised at a user, with `could not spawn: Too
// many open files` 11 s before `UI recovery starting reason="heartbeat_stale"`.
// Recreating a webview returns no descriptors, so every one of those recreates
// was futile.
//
// The property tested is "could this runner have RECEIVED a pong during the
// window it is calling the UI dead for?" — answered from two independent
// authorities: measured headroom (soft RLIMIT_NOFILE − open count) and the
// EMFILE/ENFILE stamp (`qontinui_runner_lib::util::resource_exhaustion`).

/// Everything [`classify_fd_pressure`] decides from. Every field is either a
/// measurement or an explicit absence — never a `0` standing in for "did not
/// look".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FdPressureInputs {
    /// Open descriptors. `None` = the census could not run (non-Linux, or
    /// `/proc/self/fd` unreadable — which at total exhaustion it is).
    pub open: Option<u64>,
    /// Soft `RLIMIT_NOFILE`. `None` = unreadable, unlimited, or no such limit
    /// on this platform (Windows).
    pub soft_limit: Option<u64>,
    /// Wall-clock ms of the last EMFILE/ENFILE any wired site observed.
    /// 0 = none ever.
    pub last_exhausted_ms: u64,
}

impl FdPressureInputs {
    /// Nothing measured and nothing observed. Classifies [`FdPressure::Unknown`].
    pub const UNMEASURED: FdPressureInputs = FdPressureInputs {
        open: None,
        soft_limit: None,
        last_exhausted_ms: 0,
    };

    /// `soft_limit - open`, saturating; `None` unless BOTH were measured.
    pub fn headroom(&self) -> Option<u64> {
        match (self.open, self.soft_limit) {
            (Some(open), Some(limit)) => Some(limit.saturating_sub(open)),
            _ => None,
        }
    }
}

/// Absolute floor of the starvation threshold, in descriptors.
///
/// Why 32: a single pong needs ONE descriptor, but it competes with everything
/// else the process opens concurrently — the 3 s ping loop, the 30 s heartbeat,
/// git spawns (each spawn transiently costs 3 pipe pairs = 6 descriptors plus
/// the exec), coord egress and every live session's pipes. At the `merytshost`
/// incident rate (8,267 EMFILEs in hours) the pool was being drained to zero
/// repeatedly, so "a handful left" at the instant of the read is not evidence
/// that an accept 3 s earlier succeeded. 32 is a few spawns' worth of slack.
pub const FD_STARVED_FLOOR: u64 = 32;

/// The headroom below which the receive path is treated as starved:
/// `max(FD_STARVED_FLOOR, soft_limit / 20)`, capped at `soft_limit / 4`,
/// minimum 1.
///
/// Why 5 %: the floor alone is meaningless against a 1,048,576 limit (a
/// process that has leaked a million descriptors has 32 left for a
/// nanosecond), and against a 1,024 limit 5 % is 51 — the same order as the
/// floor. Deliberately generous in ONE direction only: a false `Starved`
/// costs one suppressed recreate (the verdict and the `errored` status are
/// both still published, and the moment headroom recovers the next tick
/// recovers), while a false `Ample` costs the 240-ladder, 7-dialog incident.
///
/// Capped at a QUARTER of the limit (and never below 1). Without the cap a
/// small soft limit turns the floor into a permanent verdict: at a limit of
/// 32 or less headroom can never reach 32, so every measured state would read
/// `Starved`, and unlike the stamp arm the headroom arm has no window to lapse
/// — a genuinely dead webview would never recover. With the cap, a process
/// must hold three quarters of a small limit before its headroom is evidence.
pub fn fd_starvation_threshold(soft_limit: u64) -> u64 {
    FD_STARVED_FLOOR
        .max(soft_limit / 20)
        .min(soft_limit / 4)
        .max(1)
}

/// Whether the runner's RECEIVE path was starved of descriptors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdPressure {
    /// Positive evidence: an EMFILE/ENFILE inside the death window, or
    /// measured headroom below [`fd_starvation_threshold`].
    Starved,
    /// Headroom was measured and is comfortably above the threshold, and no
    /// exhaustion error landed inside the window.
    Ample,
    /// Nothing established: headroom unmeasured AND no recent exhaustion
    /// stamp. UNKNOWN is not "ample" and not "starved"; it must never
    /// suppress a recovery.
    Unknown,
}

impl FdPressure {
    /// Stable machine-readable form for `/health` and the heartbeat. Fleet
    /// consumers match on these; do not reword them.
    pub fn as_str(self) -> &'static str {
        match self {
            FdPressure::Starved => "starved",
            FdPressure::Ample => "ample",
            FdPressure::Unknown => "unknown",
        }
    }
}

/// Classify descriptor pressure. Pure — no clock, no atomics, no syscalls.
///
/// Precedence:
/// 1. An exhaustion stamp inside [`UI_DEAD_AFTER_MS`] is `Starved` whatever the
///    headroom reads NOW. The window is the death verdict's own span, so this
///    asks exactly "did the receive path fail during the period we are calling
///    the UI dead for?" — and under intermittent exhaustion the count hovers at
///    the limit, so an instantaneous read that happens to land on a freed
///    descriptor does not refute an EMFILE seconds earlier. The suppression
///    this produces is self-limiting: it lapses `UI_DEAD_AFTER_MS` after the
///    last stamp.
/// 2. Measured headroom below the threshold is `Starved`; at or above it is
///    `Ample`.
/// 3. Otherwise `Unknown`. A stamp OLDER than the window is history and does
///    not make an unmeasured headroom starved.
pub fn classify_fd_pressure(fd: FdPressureInputs, now_ms: u64) -> FdPressure {
    if fd.last_exhausted_ms > 0 && now_ms.saturating_sub(fd.last_exhausted_ms) <= UI_DEAD_AFTER_MS {
        return FdPressure::Starved;
    }
    match (fd.headroom(), fd.soft_limit) {
        (Some(headroom), Some(limit)) if headroom < fd_starvation_threshold(limit) => {
            FdPressure::Starved
        }
        (Some(_), Some(_)) => FdPressure::Ample,
        _ => FdPressure::Unknown,
    }
}

/// Whether a stale pong is CORROBORATED as evidence the UI is dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PingDelivery {
    /// The ping was delivered and went unanswered. The pong staleness is
    /// evidence about the UI — recover.
    Corroborated,
    /// The ping could not be delivered. Nothing asked the UI anything, so the
    /// pong staleness is evidence about the TRANSPORT — do NOT recreate the
    /// webview on top of a live UI.
    Undeliverable,
    /// The ping may well have been delivered, but the PONG could not have been
    /// received: the runner was out of file descriptors (see [`FdPressure`]),
    /// and the `/ui-bridge/pong` it arrives on needs an accepted socket. The
    /// staleness is evidence about the runner's own receive path — do NOT
    /// recreate the webview, which returns no descriptors.
    Starved,
    /// Nobody has established anything: no emit, success or failure, has ever
    /// been recorded. UNKNOWN is NOT "deliverable" and NOT "undeliverable" —
    /// the caller preserves its pre-existing behaviour on this arm, so a
    /// runner whose ping loop has not started yet is never made LESS able to
    /// detect a dead webview than it was before this gate existed.
    Unknown,
}

impl PingDelivery {
    /// Stable machine-readable reason for `/health` and the recovery log.
    /// Fleet consumers match on these; do not reword them.
    pub fn as_str(self) -> &'static str {
        match self {
            PingDelivery::Corroborated => "ping_delivered",
            PingDelivery::Undeliverable => "ping_undeliverable",
            PingDelivery::Starved => "fd_starved",
            PingDelivery::Unknown => "unknown",
        }
    }

    /// Whether this verdict suppresses the webview recreate. TRUE only for the
    /// two arms that carry POSITIVE evidence the stale pong is about the
    /// runner rather than the UI. An exhaustive match, so a future variant has
    /// to decide here instead of silently inheriting either behaviour.
    pub fn suppresses_recovery(self) -> bool {
        match self {
            PingDelivery::Undeliverable | PingDelivery::Starved => true,
            PingDelivery::Corroborated | PingDelivery::Unknown => false,
        }
    }
}

/// Classify ping deliverability. Pure — no clock, no atomics, no runtime, the
/// same contract as [`classify_native_ui`].
///
/// The window is [`UI_DEAD_AFTER_MS`] on purpose: it is the same span the death
/// verdict itself measures, so "the ping was failing during the period we are
/// calling the UI dead for" is exactly the question being asked. A failure
/// older than that window is history and does not excuse a current silence.
///
/// Precedence: `Undeliverable` (the send side failed) first, unchanged from
/// #1384; then `Starved` (the receive side had no descriptor) on positive fd
/// evidence only; then the emit record decides `Corroborated` vs `Unknown`
/// exactly as before. `Starved` outranks an emit record of `Unknown` because
/// the fd evidence stands on its own: with no descriptor to accept a pong on,
/// no pong could have landed whether or not a ping was ever sent.
pub fn classify_ping_delivery(i: PingDeliveryInputs) -> PingDelivery {
    // A failure that is both MORE RECENT than the last success and still
    // inside the death window means the transport is down right now.
    // (`last_emit_fail_ms > last_emit_ok_ms` already implies a non-zero
    // failure stamp, so the both-zero record never reaches this arm.)
    if i.last_emit_fail_ms > i.last_emit_ok_ms
        && i.now_ms.saturating_sub(i.last_emit_fail_ms) <= UI_DEAD_AFTER_MS
    {
        return PingDelivery::Undeliverable;
    }
    if classify_fd_pressure(i.fd, i.now_ms) == FdPressure::Starved {
        return PingDelivery::Starved;
    }
    if i.last_emit_ok_ms == 0 && i.last_emit_fail_ms == 0 {
        return PingDelivery::Unknown;
    }
    // `Corroborated` is a POSITIVE claim — "the ping was delivered and went
    // unanswered" — so it may not be made from a record containing no
    // successful delivery at all. With no success ever recorded, an aged-out
    // failure leaves nothing established either way: UNKNOWN.
    //
    // The case is reachable and it is the plan's own: emits fail continuously
    // (so `PING_EMIT_OK_MS` stays 0), then the 3s ping task stalls for longer
    // than the window under runtime starvation, so no fresh failure stamp
    // lands either. Falling through to `Corroborated` there published
    // `ping_delivered` beside a null `last_ping_emit_ok_age_ms` — an
    // internally contradictory pair, and a confident default for a fact
    // nobody established. (The detection-side twin of this case — a stale
    // event pong with no ping sent — is `classify_native_ui`'s `ping_asked`
    // conjunct, which renders it `ping_not_emitted` instead of wedged; and the
    // ping itself no longer runs on a runtime that can starve: `ui_ping.rs`.)
    //
    // This does NOT change the recovery decision: the gate suppresses only on
    // `Undeliverable` / `Starved` (see `PingDelivery::suppresses_recovery`),
    // and `Unknown` recovers exactly as `Corroborated` does.
    // It changes only what the runner SAYS.
    if i.last_emit_ok_ms == 0 {
        return PingDelivery::Unknown;
    }
    // The same rule for an OLD success: an emit that last succeeded longer
    // ago than the death window says nothing about whether the ping is being
    // delivered now — the ping may simply have stopped (the 2026-10-19
    // starved-runtime reading: no successful emit for 421 s, published as
    // `ping_delivered`). UNKNOWN, which recovers exactly as `Corroborated`
    // does; only what the runner SAYS changes.
    if i.now_ms.saturating_sub(i.last_emit_ok_ms) > UI_DEAD_AFTER_MS {
        return PingDelivery::Unknown;
    }
    PingDelivery::Corroborated
}

/// [`classify_ping_delivery`] against the live atomics and the wall clock.
pub fn ping_delivery_now() -> PingDelivery {
    let (_, last_emit_ok_ms, last_emit_fail_ms) = ping_emit_report();
    classify_ping_delivery(PingDeliveryInputs {
        last_emit_ok_ms,
        last_emit_fail_ms,
        now_ms: now_ms_epoch(),
        fd: fd_pressure_snapshot_now().0,
    })
}

/// The whole ping-deliverability half of the liveness report, as ONE `Copy`
/// snapshot.
///
/// It exists because the fields it carries were, when they landed with the
/// 2026-09-01 plan, published on `/health` and NOWHERE ELSE — and `/health` is
/// bound to loopback. On an end user's machine nothing polls it, which is the
/// same reason [`crate::heartbeat`]'s `HeartbeatUiThread` exists for the native
/// half. A suppression nobody can see is the defect the plan names in its own
/// Phase A ("counted and named ... not silent"), so the counter has to travel
/// off-box or it is not published at all — only reachable.
///
/// Ages rather than epoch stamps: the heartbeat block's neighbouring
/// `event_pong_age_ms` is an age, and an age is the only form a consumer can
/// read without trusting the two machines' clocks to agree. `/health` keeps its
/// own epoch-ms spelling — the same deliberate two-shape split
/// `HeartbeatRecentCrash` documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingDeliveryReport {
    /// The verdict the recovery trigger consults. See [`PingDelivery`].
    pub delivery: PingDelivery,
    /// Monotonic count of ping emits that returned `Err`.
    pub emit_failures: u64,
    /// Age of the last SUCCESSFUL emit. `None` = none has ever been recorded —
    /// UNKNOWN, and true of a runner still booting, never "no successes".
    pub last_emit_ok_age_ms: Option<u64>,
    /// Age of the last FAILED emit. `None` = none has ever been recorded.
    pub last_emit_fail_age_ms: Option<u64>,
    /// How many recreates were NOT performed because the ping was
    /// undeliverable. Monotonic, and the number that makes an hours-long
    /// suppression legible instead of silent.
    pub false_death_suppressed: u64,
    /// The receive-side verdict [`PingDelivery::Starved`] was decided from.
    pub fd_pressure: FdPressure,
    /// Open descriptors; `None` = not measured (UNKNOWN, never 0).
    pub fd_open: Option<u64>,
    /// Soft `RLIMIT_NOFILE`; `None` = unreadable / unlimited / no such limit.
    pub fd_soft_limit: Option<u64>,
    /// `fd_soft_limit - fd_open`; `None` unless both were measured.
    pub fd_headroom: Option<u64>,
    /// Monotonic count of EMFILE/ENFILE errors any wired site observed.
    pub fd_exhausted_errors: u64,
    /// Age of the last EMFILE/ENFILE; `None` = none ever observed.
    pub last_fd_exhausted_age_ms: Option<u64>,
    /// Recreates NOT performed because the runner was out of descriptors —
    /// the receive-side twin of `false_death_suppressed`.
    pub fd_starved_suppressed: u64,
}

/// The monotonic counters a [`PingDeliveryReport`] carries. A struct rather
/// than four positional `u64`s, which could be transposed silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PingCounters {
    pub emit_failures: u64,
    pub false_death_suppressed: u64,
    pub fd_exhausted_errors: u64,
    pub fd_starved_suppressed: u64,
}

/// Build a [`PingDeliveryReport`]. Pure — no clock, no atomics — the same
/// contract as [`classify_ping_delivery`] and [`classify_native_ui`], so the
/// age arithmetic and the 0-means-never guard are testable without a runtime.
pub fn classify_ping_delivery_report(
    i: PingDeliveryInputs,
    counters: PingCounters,
) -> PingDeliveryReport {
    PingDeliveryReport {
        delivery: classify_ping_delivery(i),
        emit_failures: counters.emit_failures,
        // `0` is the "never recorded" sentinel of the atomics these come from,
        // so it must publish as UNKNOWN rather than as an age of `now`.
        last_emit_ok_age_ms: (i.last_emit_ok_ms > 0)
            .then(|| i.now_ms.saturating_sub(i.last_emit_ok_ms)),
        last_emit_fail_age_ms: (i.last_emit_fail_ms > 0)
            .then(|| i.now_ms.saturating_sub(i.last_emit_fail_ms)),
        false_death_suppressed: counters.false_death_suppressed,
        fd_pressure: classify_fd_pressure(i.fd, i.now_ms),
        fd_open: i.fd.open,
        fd_soft_limit: i.fd.soft_limit,
        fd_headroom: i.fd.headroom(),
        fd_exhausted_errors: counters.fd_exhausted_errors,
        last_fd_exhausted_age_ms: (i.fd.last_exhausted_ms > 0)
            .then(|| i.now_ms.saturating_sub(i.fd.last_exhausted_ms)),
        fd_starved_suppressed: counters.fd_starved_suppressed,
    }
}

/// [`classify_ping_delivery_report`] against the live atomics and the wall
/// clock.
pub fn ping_delivery_report_now() -> PingDeliveryReport {
    let (emit_failures, last_emit_ok_ms, last_emit_fail_ms) = ping_emit_report();
    let (fd, fd_exhausted_errors) = fd_pressure_snapshot_now();
    classify_ping_delivery_report(
        PingDeliveryInputs {
            last_emit_ok_ms,
            last_emit_fail_ms,
            now_ms: now_ms_epoch(),
            fd,
        },
        PingCounters {
            emit_failures,
            false_death_suppressed: false_death_suppressed_count(),
            fd_exhausted_errors,
            fd_starved_suppressed: fd_starved_suppressed_count(),
        },
    )
}

/// Everything the native-UI-thread verdict is computed from. A struct, like
/// `crate::mcp::ui_bridge::request::FrontendStateInputs`, so four sinks
/// cannot transpose same-typed positional arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeUiInputs {
    /// The health monitor's probe of the window thread (`SendMessageTimeoutW`
    /// on Windows, a queued job on Linux), read from
    /// [`crate::health_monitor::ui_thread_wedged`] — a plain cached atomic,
    /// safe from an async handler. `None` = the probe cannot run here
    /// (macOS, no main window, or no answer yet) and is UNKNOWN, never
    /// "fine". Use [`native_ui_probe_verdict`] to read it.
    pub probe_wedged: Option<bool>,
    /// This caller's OWN bounded window-getter round-trip timed out just now
    /// (`window_probe::WINDOW_GETTER_TIMEOUT`). Only `/health` sets it: having
    /// just watched its own liveness getter time out, reporting `healthy`
    /// would be a fresh lie of exactly the kind this change removes.
    pub window_getter_unresponsive: bool,
    /// `AppState::ui_bridge_last_pong` — a MAIN-window pong of ANY provenance.
    /// Proves the main renderer is alive; proves nothing about the native
    /// loop. (The loop stamp below is process-wide on purpose — one tao loop
    /// serves every window.)
    pub last_pong: u64,
    /// Age of `last_pong`. Meaningless when `last_pong == 0`.
    pub pong_age_ms: u64,
    /// [`last_event_pong`] — the provenance-bearing stamp.
    pub last_event_pong: u64,
    /// Age of `last_event_pong`. Meaningless when it is 0.
    pub event_pong_age_ms: u64,
    /// Whether the runner actually ASKED: a stale event pong is evidence about
    /// the native loop only when pings were sent and went unanswered for the
    /// whole window — see [`classify_native_ui`]'s `ping_asked` rule.
    pub ping: PingAsk,
}

/// The "did we ask?" half of [`NativeUiInputs`]. A struct so the four
/// same-typed numbers cannot be transposed at a call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PingAsk {
    /// The last `ui-bridge-ping` emit that SUCCEEDED; 0 = none ever.
    pub last_ok: u64,
    /// Age of `last_ok`. Meaningless when it is 0.
    pub last_ok_age_ms: u64,
    /// The first successful emit after the last event pong — when the current
    /// run of unanswered pings began; 0 = none ever.
    pub first_unanswered: u64,
    /// Age of `first_unanswered`. Meaningless when it is 0.
    pub first_unanswered_age_ms: u64,
}

impl PingAsk {
    /// Nothing was ever emitted.
    pub const NONE: PingAsk = PingAsk {
        last_ok: 0,
        last_ok_age_ms: 0,
        first_unanswered: 0,
        first_unanswered_age_ms: 0,
    };
}

/// A successful emit this recent means the ping is still being sent. Two
/// cadences plus slack: one missed tick is noise, a stopped thread is not.
pub const PING_EMIT_FRESH_MS: u64 = 10_000;

/// [`PingAsk`] against the live atomics and `now_ms` — the ONE place every
/// sink fills [`NativeUiInputs::ping`] from, so `/health`, the heartbeat, the
/// relay and the diagnostics verdict cannot disagree about whether a ping was
/// sent.
pub fn ping_ask_at(now_ms: u64) -> PingAsk {
    ping_ask_from(
        PING_EMIT_OK_MS.load(std::sync::atomic::Ordering::Relaxed),
        now_ms,
    )
}

/// [`ping_ask_at`] for a caller that already read `PING_EMIT_OK_MS` (the
/// `/health` handler takes ONE snapshot of the ping atomics and publishes it
/// beside this verdict), so the verdict and the published `lastPingEmitOk`
/// cannot come from two different reads.
pub fn ping_ask_from(last_ok: u64, now_ms: u64) -> PingAsk {
    let first_unanswered = FIRST_UNANSWERED_PING_OK_MS.load(std::sync::atomic::Ordering::Relaxed);
    PingAsk {
        last_ok,
        last_ok_age_ms: now_ms.saturating_sub(last_ok),
        first_unanswered,
        first_unanswered_age_ms: now_ms.saturating_sub(first_unanswered),
    }
}

/// [`ping_ask_at`] against the wall clock.
pub fn ping_ask_now() -> PingAsk {
    ping_ask_at(now_ms_epoch())
}

/// One verdict on the native message loop, with every component preserved so
/// the surfaces can report *why* rather than just *that*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeUiLiveness {
    /// [`NativeUiInputs::probe_wedged`], passed through for reporting.
    pub probe_wedged: Option<bool>,
    /// [`NativeUiInputs::window_getter_unresponsive`], passed through.
    pub window_getter_unresponsive: bool,
    /// The renderer is demonstrably alive AND no event-provenance pong has
    /// landed inside [`UI_EVENT_DEAD_AFTER_MS`]. This is the pong-provenance
    /// reading of the 2026-08-19 failure, and it is cross-platform — the
    /// Win32 probe is not.
    pub events_undelivered: bool,
    /// Age of the last event-provenance pong; `None` = none ever seen
    /// (boot, server mode, or a frontend that has never been pinged).
    pub event_pong_age_ms: Option<u64>,
    /// The verdict fed to [`compute_derived_status`] as its `native_ui_wedged`
    /// input — and a genuine THREE-state answer, not a boolean.
    ///
    /// `None` = UNKNOWN: nobody established anything. That is the state of a
    /// macOS build (no probe), of a runner before its main window exists, and
    /// of a runner whose
    /// health monitor is not running — none of which is evidence that the loop
    /// is fine. Collapsing it into `false` published `uiThread.wedged: false`
    /// on `/health`, the heartbeat and the relay: a positive "not wedged"
    /// assertion about a fact nobody checked.
    ///
    /// `Some(false)` is the stronger claim and is reserved for it: a round
    /// trip actually came back. `compute_derived_status` treats the two alike
    /// (both are non-`errored`), so this is about what the runner SAYS, not
    /// about what it does — which is exactly the point.
    pub wedged: Option<bool>,
    /// Stable machine-readable reason. `"pumping"`, `"unknown"` and
    /// `"ping_not_emitted"` are the non-wedged values; do not reword them,
    /// fleet consumers match on them. `"ping_not_emitted"` (additive,
    /// 2026-10-24) means the event pong is stale while the renderer is alive,
    /// but pings were not sent and left unanswered for the whole window — the
    /// input the `events_undelivered` reading depends on was never measured,
    /// so the verdict is UNKNOWN, not wedged. A Win32 probe that answered
    /// outranks it (`"pumping"`). `"app_runtime_starved"` (additive,
    /// 2026-10-30) means the same staleness was read while the runtime-lag
    /// probe reported `app-rt` starved — see [`apply_app_runtime_starvation`].
    pub reason: &'static str,
}

/// Correct a [`classify_native_ui`] verdict for a starved APP runtime.
///
/// While `app-rt` is starved (`runtime_lag::app_runtime_starved()`), an event
/// pong that could only have arrived over the Tauri-event fallback — a JS
/// `emit`, which is an async Tauri command served on `app-rt` — cannot land.
/// Its staleness is then a fact about the RUNTIME, not about the native loop,
/// so `events_undelivered` is an input that was not measured and must not fire
/// the wedge [policy: an-unknown-input-must-not-fire-a-detector]. Plan
/// `2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns`,
/// Phase 3.
///
/// The same holds AFTER an episode ends: the pings sent and unanswered during
/// it are not evidence about the loop. So only UN-starved time counts: with
/// `starved_since_pong_ms` = how long `app-rt` was starved since the last
/// event pong, the pong's un-starved age is `pong_age - starved_since_pong`,
/// and the rung is withdrawn while that is under [`UI_EVENT_DEAD_AFTER_MS`]
/// plus one ping interval ([`crate::ui_ping::UI_PING_CADENCE`]). Recurring
/// episodes therefore delay a real wedge only by the time they actually
/// starved, never forever — and as a hard cap NEITHER arm (starved-now or
/// post-episode) applies once the pong is older than 3 ×
/// [`UI_EVENT_DEAD_AFTER_MS`] ([`STARVATION_WITHDRAW_CAP_MS`]), so a hung main
/// thread that also starves `app-rt` cannot hide the wedge forever — UNLESS a
/// Win32 probe answered `Some(false)` (see the guard in the body, the one place
/// that exemption is stated). No starvation since the
/// pong (`Some(0)`), `starved_since_pong_ms` of `None` (UNKNOWN) and an
/// unknown pong age change nothing on this arm.
///
/// Pure. Only the `events_undelivered` rung is withdrawn: a Win32 probe that
/// timed out, or the caller's own unresponsive getter, measured the loop
/// directly and still fires. When nothing else fired, `wedged` is the probe's
/// answer, as in [`classify_native_ui`] — `Some(false)` with reason
/// `"pumping"` when it came back, otherwise `None` with reason
/// `"app_runtime_starved"`. This corrects what is PUBLISHED and nothing else:
/// the recovery gate (`heartbeat.rs`) reads neither `wedged` nor the starved
/// state, only the age of the main window's pong and whether the ping could be
/// delivered ([`PingDelivery::suppresses_recovery`]). So a starvation that also
/// holds that pong back does not prevent a recovery, though recreating a
/// webview cannot fix it. `app_runtime_starved` of `None` (UNKNOWN) or
/// `Some(false)` with no recent episode changes nothing.
pub fn apply_app_runtime_starvation(
    mut v: NativeUiLiveness,
    app_runtime_starved: Option<bool>,
    starved_since_pong_ms: Option<u64>,
) -> NativeUiLiveness {
    if !v.events_undelivered {
        return v;
    }
    // The hard cap, the ONE place it is applied to both arms: a hung native
    // main thread can starve `app-rt` too (blocked sync window calls), and
    // without a probe (macOS) nothing would ever measure it — so starvation
    // never hides a pong this old. The single exemption: a probe that answered
    // `Some(false)` measured the loop pumping, and an unmeasured stale pong
    // must not override that measurement, on either arm. Known hole: that
    // answer is a cached atom with no freshness bound, so a stalled probe-loop
    // thread under persistent starvation keeps reading `pumping` (the wedge
    // watchdog reports the monitor stall separately).
    if v.probe_wedged != Some(false) && pong_past_starvation_cap(&v) {
        return v;
    }
    let starved_now = app_runtime_starved == Some(true);
    if !starved_now && !stale_pong_is_from_a_starvation_episode(&v, starved_since_pong_ms) {
        return v;
    }
    v.events_undelivered = false;
    let measured_fire = v.probe_wedged == Some(true) || v.window_getter_unresponsive;
    if !measured_fire {
        v.wedged = v.probe_wedged;
        v.reason = if v.probe_wedged == Some(false) {
            "pumping"
        } else {
            "app_runtime_starved"
        };
    }
    v
}

/// The hard cap on [`apply_app_runtime_starvation`], shared by its starved-now
/// and post-episode arms: an event pong older than 3 × [`UI_EVENT_DEAD_AFTER_MS`]
/// is not withdrawn, whatever the runtime-lag probe says, unless a Win32 probe
/// measured the loop pumping (the exemption in that function's body).
const STARVATION_WITHDRAW_CAP_MS: u64 = UI_EVENT_DEAD_AFTER_MS.saturating_mul(3);

/// Is the verdict's event pong past [`STARVATION_WITHDRAW_CAP_MS`]? An unknown
/// pong age is not past it.
fn pong_past_starvation_cap(v: &NativeUiLiveness) -> bool {
    v.event_pong_age_ms
        .is_some_and(|age| age > STARVATION_WITHDRAW_CAP_MS)
}

/// The post-episode arm of [`apply_app_runtime_starvation`]: some starvation
/// since the pong, and its un-starved age (`pong_age - starved_since_pong`)
/// under dead + one ping interval. The hard cap is applied by the caller, not
/// here, so its probe exemption covers this arm too.
fn stale_pong_is_from_a_starvation_episode(
    v: &NativeUiLiveness,
    starved_since_pong_ms: Option<u64>,
) -> bool {
    let (Some(starved), Some(pong_age)) = (starved_since_pong_ms, v.event_pong_age_ms) else {
        return false;
    };
    if starved == 0 {
        return false;
    }
    let cadence = crate::ui_ping::UI_PING_CADENCE.as_millis() as u64;
    pong_age.saturating_sub(starved) < UI_EVENT_DEAD_AFTER_MS.saturating_add(cadence)
}

/// Is `app-rt` starved right now, per the runtime-lag probe? `None` = not
/// registered or never ticked (UNKNOWN).
pub fn app_runtime_starved_now() -> Option<bool> {
    qontinui_runner_lib::runtime_lag::app_runtime_starved()
}

/// Does one command hold a command thread, per the health monitor? `None`: the
/// monitor does not run, so nobody looks.
pub fn command_thread_wedged_now() -> Option<bool> {
    crate::health_monitor::is_running().then(crate::health_monitor::command_thread_wedged)
}

/// Classify the native message loop. Pure — no clock, no atomics, no runtime.
///
/// Ordering of the wedged reasons is by directness of evidence: the Win32
/// round-trip asks the loop itself, the caller's own timed-out getter is a
/// single sample of the same thing, and event-pong staleness is the
/// downstream, cross-platform inference.
pub fn classify_native_ui(i: NativeUiInputs) -> NativeUiLiveness {
    // The renderer answered recently over SOME path, so it is alive. Only
    // then is a missing event-pong evidence about the LOOP rather than about
    // the frontend being gone (which `ui_dead` already covers, and which must
    // keep reporting as the 2026-08-01 mode, not as this one).
    let renderer_alive = i.last_pong > 0 && !ui_stale(i.last_pong, i.pong_age_ms, UI_DEAD_AFTER_MS);
    // `ui_stale`'s `> 0` guard is doing real work here: a frontend that has
    // never produced an event-provenance pong is UNKNOWN (booting, server
    // mode, no ping loop), never wedged.
    let events_stale = ui_stale(
        i.last_event_pong,
        i.event_pong_age_ms,
        UI_EVENT_DEAD_AFTER_MS,
    );
    // "We asked and nobody answered." A stale event pong is evidence about the
    // LOOP only when pings have been successfully emitted, unanswered, for the
    // whole event-dead window (the run began after the last event pong and is
    // at least that old) AND are still being emitted now. Without that rule
    // the verdict fired whenever the PING stopped — measured on spaceship 2026-10-18/19,
    // when the old ping task sat on a starved `app-rt` for 421–526 s while the
    // UI pumped — which is a detector reaching its firing condition through an
    // input it did not measure [policy: an-unknown-input-must-not-fire-a-detector].
    // The ping now runs on its own OS thread (`ui_ping.rs`), but that thread
    // can still die and its emits can still fail, so the rule stands on its own.
    // One emit after a gap is not "unanswered": its answer is not due yet, so
    // the run must have lasted the whole window.
    let ping_asked = i.ping.last_ok > 0
        && i.ping.last_ok_age_ms <= PING_EMIT_FRESH_MS
        && i.ping.first_unanswered > i.last_event_pong
        && i.ping.first_unanswered_age_ms >= UI_EVENT_DEAD_AFTER_MS;
    let events_undelivered = renderer_alive && events_stale && ping_asked;
    let ping_not_emitted = renderer_alive && events_stale && !ping_asked;

    let reason = if i.probe_wedged == Some(true) {
        "native_probe_wedged"
    } else if i.window_getter_unresponsive {
        "window_getter_unresponsive"
    } else if events_undelivered {
        "events_undelivered"
    } else if i.probe_wedged == Some(false) {
        // A round trip came back: the measured answer outranks the inference
        // that could not be made.
        "pumping"
    } else if ping_not_emitted {
        "ping_not_emitted"
    } else {
        "unknown"
    };

    let fired = i.probe_wedged == Some(true) || i.window_getter_unresponsive || events_undelivered;

    NativeUiLiveness {
        probe_wedged: i.probe_wedged,
        window_getter_unresponsive: i.window_getter_unresponsive,
        events_undelivered,
        event_pong_age_ms: (i.last_event_pong > 0).then_some(i.event_pong_age_ms),
        // UNKNOWN travels as UNKNOWN. When nothing fired, the only rung that
        // can say "not wedged" is the Win32 probe, so `wedged` IS the probe's
        // answer: `Some(false)` when it came back (`"pumping"`), `None` when
        // it could not be asked (`"unknown"`, `"ping_not_emitted"`).
        // Publishing `false` without the probe would be a claim nobody made.
        wedged: if fired { Some(true) } else { i.probe_wedged },
        reason,
    }
}

/// Read the probe's rung without blocking: the cached
/// [`crate::health_monitor::ui_thread_wedged`] atomic, gated on the probe
/// being able to run at all.
///
/// **Never** call `health_monitor::ui_thread_pumping()` from an async sink —
/// it is a blocking round trip with a 3s ceiling, so an `async fn`
/// calling it parks a tokio worker for 3s during exactly the hang it is
/// reporting. That is the bug this phase removes from `/health`, not one to
/// re-introduce. The 3-consecutive-sample escalation behind the atom also
/// keeps a single long repaint from flapping the fleet's status.
pub fn native_ui_probe_verdict() -> Option<bool> {
    let answered = !cfg!(target_os = "linux") || crate::window_thread::has_answered();
    probe_verdict(
        crate::ui_thread_probe::main_window_exists(),
        answered,
        crate::health_monitor::is_running(),
        crate::health_monitor::ui_thread_wedged(),
    )
}

/// The atom `wedged` is an answer only if somebody asked and was answered. Each
/// of the three is UNKNOWN, not healthy, when it is missing:
///
/// * the window: nothing to ask about (macOS stub, server mode, startup);
/// * a first answer of the window thread, on Linux. The atom starts as `false`,
///   and that would pass for a loop that was measured pumping;
/// * the monitor: a stopped one never clears the atom either.
fn probe_verdict(
    window_exists: bool,
    answered: bool,
    monitor_running: bool,
    wedged: bool,
) -> Option<bool> {
    (window_exists && answered && monitor_running).then_some(wedged)
}

/// [`classify_native_ui`] against the live atomics and the wall clock, for the
/// sinks that do not already hold a `last_pong` / `pong_age_ms` pair.
///
/// `saturating_sub` for the same reason [`ui_dead_now`] uses it: a backwards
/// clock step can leave a stamp ahead of `now`, and age 0 (maximally fresh) is
/// the honest reading where a plain subtraction would panic.
pub fn native_ui_liveness_now(last_pong: &std::sync::atomic::AtomicU64) -> NativeUiLiveness {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let last_pong = last_pong.load(std::sync::atomic::Ordering::Relaxed);
    let last_event_pong = last_event_pong();
    let ping = ping_ask_at(now_ms);
    apply_app_runtime_starvation(
        classify_native_ui(NativeUiInputs {
            probe_wedged: native_ui_probe_verdict(),
            window_getter_unresponsive: false,
            last_pong,
            pong_age_ms: now_ms.saturating_sub(last_pong),
            last_event_pong,
            event_pong_age_ms: now_ms.saturating_sub(last_event_pong),
            ping,
        }),
        app_runtime_starved_now(),
        app_runtime_starved_since_last_event_pong_ms(),
    )
}

// ---------------------------------------------------------------------------
// Derived-status helper
// ---------------------------------------------------------------------------

/// Compute the runner's overall `derived_status` from its sub-signals.
///
/// Priority (highest wins): any `errored` signal → "errored"; otherwise any
/// `degraded` signal → "degraded"; otherwise "healthy".
///
/// Inputs:
/// * `has_ui_error` — true when a React `ErrorBoundary` report is outstanding.
/// * `has_recent_crash` — true when a fresh Rust crash dump was surfaced at
///   startup (non-unwinding panics abort before React sees them).
/// * `ui_dead` — the frontend was alive and has stopped checking in, i.e.
///   [`ui_stale`] at [`UI_DEAD_AFTER_MS`]. `None` = this sink cannot tell
///   (treated as unknown, never as dead). `Some(true)` = errored.
///
///   This is `errored`, not `degraded`, on purpose. `degraded` is already the
///   occupied meaning for "a subsystem is out but the app still works"
///   (embedding service, PG) — a desktop app whose window is dead is not that
///   case, and overloading the class would make `degraded` mean two unrelated
///   things. `errored` is also the only class that routes to a
///   recovery-eligible state, so it is what makes an automated response
///   expressible at all. Consumers that care whether the automation paths
///   survived can still read `ui_error` / `recent_crash` / `responsive`,
///   which are all published alongside this field.
///
///   The failure this input exists for: a WebView2 browser-process crash
///   kills the UI host while the Rust backend keeps serving, so `ui_error`
///   (set by the React error boundary) is structurally unavailable and
///   `/health` reported `healthy` with a dead window for 19 hours.
/// * `native_ui_wedged` — the native message loop has stopped pumping, from
///   [`native_ui_liveness_now`] / [`classify_native_ui`]. `None` = this sink
///   cannot tell; `Some(true)` = errored.
///
///   **A DISTINCT input from `ui_dead`, and it must stay distinct.** `ui_dead`
///   reads `ui_bridge_last_pong`, which the frontend keeps fresh over an
///   unconditional 3s HTTP `fetch` that WebView2 services in its browser
///   process — off the host's UI thread entirely. So during the 2026-08-19
///   failure (native loop hung, renderer alive, `Responding: False`, `/health`
///   still `200`) `ui_dead` is `false` for as long as the hang lasts, and was
///   the ONLY UI-liveness input this function had. Folding the native signal
///   into `ui_dead` would have made a wedged loop indistinguishable from a
///   dead webview and left it hostage to the same pong; as its own input,
///   `derived_status` can go `errored` on the native evidence **without
///   depending on the pong at all**.
/// * `embedding_reachable` — `None` until the first probe has run (treated as
///   unknown, not degraded — avoids false positives during boot). `Some(true)`
///   = healthy. `Some(false)` = degraded.
/// * `relay_connected` — whether the backend WS relay currently holds an
///   open, post-handshake connection to qontinui-web. `None` when the relay
///   is legitimately idle (tier below `qontinui_account`, or
///   `web_integration.enabled = false`, or settings unreadable): a runner
///   deliberately configured local-only must NOT read as degraded, and an
///   UNKNOWN must not be reported as a fault. `Some(false)` = the relay is
///   gated ON but not connected → degraded, never `errored`: local
///   execution is unaffected, so this is a subsystem out while the app still
///   works — exactly the class `degraded` already means.
///
///   The failure this input exists for: a relay rejected at registration
///   reconnects forever on its backoff without ever changing any published
///   status, so `/health` reported `healthy` for THREE DAYS while the runner
///   was unreachable from every cloud client and its workflow events were
///   being dropped. `ws_connected` existed the whole time — on
///   `/web-integration/status`, which nothing polls. Plan
///   `2026-08-25-coord-jwt-kid-collides-across-environments`.
/// * `pg_reachable` — bounded PG liveness (a `SELECT 1` with the deadpool
///   `get()` timeout). `None` when not probed (e.g. the heartbeat sinks that
///   don't run a DB round-trip, or a runner with no PG configured) — treated
///   as unknown, not degraded. `Some(false)` = the data layer is unreachable →
///   degraded, so `/health` stops reporting "healthy" while every PG-backed
///   panel is dead (iter4 B-5).
/// * `pg_schema_ok` — the connect succeeded but a relation the runner needs is
///   absent (`/health` `database.schema_ok`). `Some(false)` → degraded; `None`
///   (not probed, connect failed, probe errored) is unknown, not degraded.
///
/// All four sinks (`/health`, the operations heartbeat, the web-backend
/// heartbeat relay, and the UI-Bridge diagnostics surfaces) call this so their
/// `derived_status` stays in lockstep. All four read `pg_reachable` and
/// `pg_schema_ok` from the same cached PG health snapshot
/// (`database::pg::health`), so a down or unmigrated database degrades every
/// sink, not `/health` alone. All four DO pass a real
/// `ui_dead` — the heartbeat sinks especially, since nothing polls `/health`
/// on an end user's machine and the heartbeats are the only path by which a
/// dead UI is ever visible off-box. All four also pass a real
/// `native_ui_wedged`, for the same reason and with more force: that failure
/// has no pong-based floor under it at all.
/// The sub-signals [`compute_derived_status`] weighs.
///
/// A struct rather than a positional argument list because the inputs are
/// several consecutive, mutually interchangeable `Option<bool>`s:
/// transposing two of them compiles silently and yields a wrong health
/// verdict, on the one function every fleet probe trusts. Named fields make
/// that a compile error instead.
///
/// `Default` is all-`None`/`false` — "this sink cannot tell" — which is also
/// the correct value for any signal a caller does not probe, so a sink adds
/// only the fields it actually measures and a new signal does not touch
/// every existing call site.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HealthInputs {
    /// The React error boundary reported an error.
    pub has_ui_error: bool,
    /// A crash dump was found at startup.
    pub has_recent_crash: bool,
    /// UI liveness from `last_pong`. See [`ui_stale`].
    pub ui_dead: Option<bool>,
    /// The native message loop stopped pumping. A DISTINCT input from
    /// `ui_dead`: the frontend's unconditional 3s HTTP pong is serviced by
    /// WebView2's browser process, so `ui_dead` stays `Some(false)` for the
    /// whole hang. `None` where the sink cannot probe it.
    pub native_ui_wedged: Option<bool>,
    /// Embedding-service reachability; `None` until the first probe.
    pub embedding_reachable: Option<bool>,
    /// Bounded PG liveness; `None` when not probed.
    pub pg_reachable: Option<bool>,
    /// Does the schema the runner needs exist, not merely "can we connect"
    /// (`/health` `database.schema_ok`, plan
    /// `2026-09-07-health-database-reachable-is-a-connect-probe-not-a-schema-probe`).
    /// `Some(false)` only when the connect succeeded AND a required relation
    /// is provably absent; `None` (not probed, connect failed, probe errored)
    /// is UNKNOWN and never degrades — a connect failure already degrades via
    /// `pg_reachable`.
    ///
    /// Without this input a reachable-but-unmigrated database left
    /// `derived_status: "healthy"` while every alembic-owned query failed —
    /// the green signal two independent sessions read as "the DB is fine".
    pub pg_schema_ok: Option<bool>,
    /// Backend WS relay liveness; `None` when no relay is expected.
    pub relay_connected: Option<bool>,
    /// M7 — can this runner's own coord credential answer RIGHT NOW?
    /// `Some(false)` for every non-answering posture (`expired`, `absent`,
    /// `unrefreshable`, `dark`). `None` is UNKNOWN — no refresher pass has
    /// concluded, or this sink does not measure it — and is NEVER health.
    ///
    /// Without this input `/health` reported `derived_status: "healthy"` for a
    /// runner whose every spawned session has no coord access, which is the
    /// defect the coord-credential posture exists to make visible.
    pub coord_credential_can_answer: Option<bool>,
    /// The runtime-lag probe reports `app-rt` starved
    /// (`runtime_lag::app_runtime_starved()`). `Some(true)` contributes
    /// `degraded`, never `errored`: recreating a webview cannot fix a starved
    /// runtime, so this signal triggers no recovery. `None` is UNKNOWN (not
    /// registered, never ticked, or a sink that does not read it) and never
    /// degrades. Plan
    /// `2026-10-19-runner-ui-wedge-signal-fires-when-the-app-runtime-is-starved-by-process-spawns`,
    /// Phase 3.
    pub app_runtime_starved: Option<bool>,
    /// One command holds a command thread ([`command_thread_wedged_now`]), so
    /// what was typed or clicked after it waits. `degraded`, never `errored`:
    /// the window is alive, and recreating the webview would not end the
    /// command.
    pub command_thread_wedged: Option<bool>,
}

pub fn compute_derived_status(i: &HealthInputs) -> &'static str {
    if i.has_ui_error
        || i.has_recent_crash
        || matches!(i.ui_dead, Some(true))
        || matches!(i.native_ui_wedged, Some(true))
    {
        "errored"
    } else if matches!(i.embedding_reachable, Some(false))
        || matches!(i.pg_reachable, Some(false))
        || matches!(i.pg_schema_ok, Some(false))
        || matches!(i.relay_connected, Some(false))
        || matches!(i.coord_credential_can_answer, Some(false))
        || matches!(i.app_runtime_starved, Some(true))
        || matches!(i.command_thread_wedged, Some(true))
    {
        "degraded"
    } else {
        "healthy"
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// Report a UI error observed by the React error boundary.
///
/// JS call shape (Tauri converts camelCase at the top-arg level):
/// `invoke("report_ui_error", { message, stack, componentStack, digest })`
#[tauri::command]
pub async fn report_ui_error(
    app_state: tauri::State<'_, Arc<crate::commands::AppState>>,
    message: String,
    stack: Option<String>,
    component_stack: Option<String>,
    digest: Option<String>,
) -> Result<(), String> {
    app_state
        .ui_error
        .report(message, stack, component_stack, digest)
        .await;
    Ok(())
}

/// Clear the current UI error state (called when the boundary recovers).
#[tauri::command]
pub async fn clear_ui_error(
    app_state: tauri::State<'_, Arc<crate::commands::AppState>>,
) -> Result<(), String> {
    app_state.ui_error.clear().await;
    Ok(())
}

/// Read the current UI error state. Useful for debugging and as an
/// allowlisted target for the Phase 3I UI Bridge invoke proxy.
#[tauri::command]
pub async fn get_ui_error(
    app_state: tauri::State<'_, Arc<crate::commands::AppState>>,
) -> Result<Option<UiError>, String> {
    Ok(app_state.ui_error.get().await)
}

/// Build the Tauri plugin that registers this module's command handlers.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("qontinui_ui_error")
        .invoke_handler(tauri::generate_handler![
            report_ui_error,
            clear_ui_error,
            get_ui_error,
        ])
        .build()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ── app-rt starvation (plan 2026-10-19-runner-ui-wedge-signal-…, Phase 3) ──

    fn fired_by_events(probe_wedged: Option<bool>) -> NativeUiLiveness {
        NativeUiLiveness {
            probe_wedged,
            window_getter_unresponsive: false,
            events_undelivered: true,
            event_pong_age_ms: Some(UI_EVENT_DEAD_AFTER_MS + 1),
            wedged: Some(true),
            reason: "events_undelivered",
        }
    }

    #[test]
    fn a_starved_app_runtime_withdraws_the_events_undelivered_wedge() {
        let v = apply_app_runtime_starvation(fired_by_events(None), Some(true), None);
        assert!(!v.events_undelivered);
        assert_eq!(v.wedged, None, "UNKNOWN, never wedged and never `false`");
        assert_eq!(v.reason, "app_runtime_starved");
    }

    /// The 3 × dead cap binds the starved-now arm too: a hung main thread
    /// that also starves `app-rt` must not hide the wedge forever.
    #[test]
    fn starvation_never_withdraws_a_pong_past_the_hard_cap() {
        let cap = UI_EVENT_DEAD_AFTER_MS * 3;
        let mut past = fired_by_events(None);
        past.event_pong_age_ms = Some(cap + 1);
        let v = apply_app_runtime_starvation(past, Some(true), None);
        assert_eq!(v, past, "past the cap the wedge fires even while starved");
        assert!(v.events_undelivered);
        assert_eq!(v.wedged, Some(true));

        let mut under = fired_by_events(None);
        under.event_pong_age_ms = Some(cap);
        let v = apply_app_runtime_starvation(under, Some(true), None);
        assert!(
            !v.events_undelivered,
            "at/under the cap starvation withdraws"
        );
        assert_eq!(v.reason, "app_runtime_starved");
    }

    /// The cap does not override a measurement: a Win32 probe that answered
    /// `Some(false)` keeps a stale, starved pong withdrawn past the cap.
    #[test]
    fn past_the_cap_a_probe_that_answered_pumping_still_withdraws() {
        let cap = UI_EVENT_DEAD_AFTER_MS * 3;
        let mut past = fired_by_events(Some(false));
        past.event_pong_age_ms = Some(cap + 1);
        let v = apply_app_runtime_starvation(past, Some(true), None);
        assert!(!v.events_undelivered);
        assert_eq!(v.wedged, Some(false));
        assert_eq!(v.reason, "pumping");
    }

    /// The exemption covers the post-episode arm too: once the episode has
    /// ended, a probe that answered `Some(false)` still keeps a recently
    /// starved pong past the cap withdrawn.
    #[test]
    fn post_episode_past_the_cap_a_probe_that_answered_pumping_still_withdraws() {
        let cap = UI_EVENT_DEAD_AFTER_MS * 3;
        let mut past = fired_by_events(Some(false));
        past.event_pong_age_ms = Some(cap + 1);
        // Starved for all but 10 s of the pong's age: the un-starved age is small.
        let v = apply_app_runtime_starvation(past, Some(false), Some(cap + 1 - 10_000));
        assert!(!v.events_undelivered);
        assert_eq!(v.wedged, Some(false));
        assert_eq!(v.reason, "pumping");

        // Without the measurement the cap still binds on this arm.
        let mut unmeasured = fired_by_events(None);
        unmeasured.event_pong_age_ms = Some(cap + 1);
        let v = apply_app_runtime_starvation(unmeasured, Some(false), Some(cap + 1 - 10_000));
        assert!(
            v.events_undelivered,
            "past the cap an unmeasured loop still fires"
        );
    }

    /// Above all the thread that has not answered yet: `Some(false)` would be
    /// read as "pumping" and would lift the cap that the next test is about.
    #[test]
    fn the_probe_says_nothing_until_it_was_answered() {
        for wedged in [false, true] {
            assert_eq!(probe_verdict(true, true, true, wedged), Some(wedged));
            assert_eq!(probe_verdict(true, false, true, wedged), None, "no answer");
            assert_eq!(probe_verdict(false, true, true, wedged), None, "no window");
            assert_eq!(probe_verdict(true, true, false, wedged), None, "no monitor");
        }
    }

    /// The same over the whole chain, for the probe's three answers. Linux had
    /// none until `window_thread`, so there a stale event pong past the cap read
    /// as a wedge although the window thread answered.
    #[test]
    fn past_the_cap_the_probe_decides_what_a_starved_runtime_hides() {
        let verdict = |probe_wedged| {
            let now = 10_000_000;
            let pong_age = UI_EVENT_DEAD_AFTER_MS * 3 + 1;
            let v = classify_native_ui(NativeUiInputs {
                probe_wedged,
                window_getter_unresponsive: false,
                last_pong: now - 1_000,
                pong_age_ms: 1_000,
                last_event_pong: now - pong_age,
                event_pong_age_ms: pong_age,
                ping: PingAsk {
                    last_ok: now - 1_000,
                    last_ok_age_ms: 1_000,
                    first_unanswered: now - pong_age + 1,
                    first_unanswered_age_ms: pong_age - 1,
                },
            });
            assert!(v.events_undelivered, "precondition: {v:?}");
            let v = apply_app_runtime_starvation(v, Some(true), None);
            (v.wedged, v.reason)
        };
        assert_eq!(verdict(Some(false)), (Some(false), "pumping"));
        assert_eq!(verdict(None), (Some(true), "events_undelivered"));
        assert_eq!(verdict(Some(true)), (Some(true), "native_probe_wedged"));
    }

    /// A probe that measured the loop WEDGED past the cap keeps the rung.
    #[test]
    fn past_the_cap_a_probe_that_answered_wedged_keeps_the_rung() {
        let cap = UI_EVENT_DEAD_AFTER_MS * 3;
        let mut past = fired_by_events(Some(true));
        past.event_pong_age_ms = Some(cap + 1);
        let v = apply_app_runtime_starvation(past, Some(true), None);
        assert!(v.events_undelivered);
        assert_eq!(v.wedged, Some(true));
    }

    #[test]
    fn under_starvation_a_probe_that_answered_still_reads_pumping() {
        let v = apply_app_runtime_starvation(fired_by_events(Some(false)), Some(true), None);
        assert!(!v.events_undelivered);
        assert_eq!(v.wedged, Some(false));
        assert_eq!(v.reason, "pumping");
    }

    #[test]
    fn under_starvation_a_measured_wedge_still_fires() {
        let mut probe = fired_by_events(Some(true));
        probe.reason = "native_probe_wedged";
        let v = apply_app_runtime_starvation(probe, Some(true), None);
        assert_eq!(
            v.wedged,
            Some(true),
            "the Win32 probe measured the loop directly"
        );
        assert_eq!(v.reason, "native_probe_wedged");
        assert!(
            !v.events_undelivered,
            "the unmeasured rung is still withdrawn"
        );

        let mut getter = fired_by_events(None);
        getter.window_getter_unresponsive = true;
        getter.reason = "window_getter_unresponsive";
        let v = apply_app_runtime_starvation(getter, Some(true), None);
        assert_eq!(v.wedged, Some(true));
        assert_eq!(v.reason, "window_getter_unresponsive");
    }

    #[test]
    fn starvation_unknown_or_false_changes_nothing() {
        for starved in [None, Some(false)] {
            assert_eq!(
                apply_app_runtime_starvation(fired_by_events(None), starved, None),
                fired_by_events(None),
                "starved={starved:?}"
            );
        }
    }

    #[test]
    fn the_post_episode_window_withdraws_a_pong_stale_from_the_episode() {
        let cadence = crate::ui_ping::UI_PING_CADENCE.as_millis() as u64;
        let dead = UI_EVENT_DEAD_AFTER_MS;
        // `fired_by_events` has a pong `dead + 1` old.
        // Inside: 5 s of that age was starvation — un-starved age 85 s.
        let v = apply_app_runtime_starvation(fired_by_events(None), Some(false), Some(5_000));
        assert!(!v.events_undelivered, "inside the post-episode window");
        assert_eq!(v.wedged, None);
        assert_eq!(v.reason, "app_runtime_starved");
        // Just inside the edge: un-starved age dead + cadence - 1.
        let mut edge = fired_by_events(None);
        edge.event_pong_age_ms = Some(dead + cadence + 9_999);
        let v = apply_app_runtime_starvation(edge, None, Some(10_000));
        assert!(!v.events_undelivered, "still inside the window");

        // After: un-starved age reached dead + cadence — evidence again.
        let v = apply_app_runtime_starvation(edge, Some(false), Some(9_999));
        assert!(v.events_undelivered, "after the window the verdict stands");
        assert_eq!(v.wedged, Some(true));
        assert_eq!(v.reason, "events_undelivered");

        // No starvation since the pong: not the episode's doing.
        let v = apply_app_runtime_starvation(fired_by_events(None), Some(false), Some(0));
        assert!(
            v.events_undelivered,
            "a pong with no starvation since stands"
        );

        // Hard cap: past 3 × dead the arm never applies, however much of the
        // age was starvation.
        let mut ancient = fired_by_events(None);
        ancient.event_pong_age_ms = Some(dead * 3 + 1);
        let v = apply_app_runtime_starvation(ancient, Some(false), Some(dead * 3));
        assert!(v.events_undelivered, "the 3 × dead cap");

        // UNKNOWN starvation since the pong, or no pong age: nothing changes.
        assert_eq!(
            apply_app_runtime_starvation(fired_by_events(None), Some(false), None),
            fired_by_events(None)
        );
        let mut no_age = fired_by_events(None);
        no_age.event_pong_age_ms = None;
        assert_eq!(
            apply_app_runtime_starvation(no_age, Some(false), Some(1_000)),
            no_age
        );
    }

    /// Recurring episodes must not mask a real wedge forever: only un-starved
    /// time is discounted. A pong at t = 0, then two 30 s episodes 60 s apart
    /// (t = 10..40 s and t = 100..130 s) with no pong since. The rung stays
    /// withdrawn until the un-starved age reaches dead + one ping interval
    /// (t = 153 s here), and fires from then on.
    #[test]
    fn recurring_episodes_delay_the_wedge_only_by_their_starved_time() {
        let cadence = crate::ui_ping::UI_PING_CADENCE.as_millis() as u64;
        let dead = UI_EVENT_DEAD_AFTER_MS;
        let episodes = [(10_000u64, 40_000u64), (100_000, 130_000)];
        let starved_by = |t: u64| -> u64 { episodes.iter().map(|&(s, e)| t.clamp(s, e) - s).sum() };
        let total_starved = starved_by(u64::MAX / 2);
        assert_eq!(total_starved, 60_000);
        let fires_at = dead + cadence + total_starved;
        // Only ages past `dead` matter: below it `events_undelivered` never
        // fires in the first place.
        let mut t = dead + 1;
        while t <= 200_000 {
            let mut v = fired_by_events(None);
            v.event_pong_age_ms = Some(t);
            let out = apply_app_runtime_starvation(v, None, Some(starved_by(t)));
            if t < fires_at {
                assert!(
                    !out.events_undelivered,
                    "t={t} ms: un-starved age {} < dead + cadence — withdrawn",
                    t - starved_by(t)
                );
            } else {
                assert!(
                    out.events_undelivered,
                    "t={t} ms: {} ms of un-starved time accumulated — the rung fires",
                    t - starved_by(t)
                );
            }
            t += 500;
        }
    }

    #[test]
    fn a_starved_app_runtime_degrades_and_never_errors() {
        let starved = HealthInputs {
            app_runtime_starved: Some(true),
            ..Default::default()
        };
        assert_eq!(compute_derived_status(&starved), "degraded");
        for unknown in [None, Some(false)] {
            assert_eq!(
                compute_derived_status(&HealthInputs {
                    app_runtime_starved: unknown,
                    ..Default::default()
                }),
                "healthy",
                "starved={unknown:?} must not degrade"
            );
        }
        // A real error still outranks it.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                app_runtime_starved: Some(true),
                native_ui_wedged: Some(true),
                ..Default::default()
            }),
            "errored"
        );
    }

    #[test]
    fn a_held_up_command_thread_degrades_and_never_errors() {
        let status = |command_thread_wedged| {
            compute_derived_status(&HealthInputs {
                command_thread_wedged,
                ..Default::default()
            })
        };
        assert_eq!(status(Some(true)), "degraded");
        assert_eq!(status(Some(false)), "healthy");
        assert_eq!(status(None), "healthy", "nobody looked");
    }

    #[tokio::test]
    async fn first_report_sets_count_and_timestamps() {
        let state = UiErrorState::new();
        state.report("boom".to_string(), None, None, None).await;
        let got = state.get().await.expect("state should be populated");
        assert_eq!(got.message, "boom");
        assert_eq!(got.count, 1);
        assert_eq!(got.first_seen, got.reported_at);
    }

    #[tokio::test]
    async fn repeat_same_message_coalesces() {
        let state = UiErrorState::new();
        state.report("boom".to_string(), None, None, None).await;
        let first_seen = state.get().await.unwrap().first_seen;

        // Small gap so reported_at moves forward measurably.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        state
            .report("boom".to_string(), Some("stack".into()), None, None)
            .await;

        let got = state.get().await.unwrap();
        assert_eq!(got.count, 2);
        assert_eq!(got.first_seen, first_seen);
        assert!(got.reported_at >= first_seen);
        assert_eq!(got.stack.as_deref(), Some("stack"));
    }

    #[tokio::test]
    async fn different_message_replaces_record() {
        let state = UiErrorState::new();
        state.report("boom".to_string(), None, None, None).await;
        state.report("other".to_string(), None, None, None).await;
        let got = state.get().await.unwrap();
        assert_eq!(got.message, "other");
        assert_eq!(got.count, 1);
    }

    #[tokio::test]
    async fn digest_is_preferred_coalescing_key() {
        let state = UiErrorState::new();
        state
            .report(
                "minified error #185".to_string(),
                None,
                None,
                Some("185".into()),
            )
            .await;
        // Different message but same digest -> coalesce.
        state
            .report(
                "different minified message".to_string(),
                None,
                None,
                Some("185".into()),
            )
            .await;
        let got = state.get().await.unwrap();
        assert_eq!(got.count, 2);
        // Original message is kept (matching key).
        assert_eq!(got.message, "minified error #185");
    }

    #[tokio::test]
    async fn clear_wipes_state() {
        let state = UiErrorState::new();
        state.report("boom".to_string(), None, None, None).await;
        state.clear().await;
        assert!(state.get().await.is_none());
    }

    #[test]
    fn derived_status_errored_wins_over_everything() {
        assert_eq!(
            compute_derived_status(&HealthInputs {
                has_ui_error: true,
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "errored"
        );
        assert_eq!(
            compute_derived_status(&HealthInputs {
                has_ui_error: true,
                has_recent_crash: true,
                ui_dead: Some(false),
                embedding_reachable: Some(false),
                pg_reachable: Some(false),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "errored"
        );
        assert_eq!(
            compute_derived_status(&HealthInputs {
                has_recent_crash: true,
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "errored"
        );
    }

    #[test]
    fn derived_status_degraded_when_embedding_unreachable() {
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(false),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "degraded"
        );
    }

    #[test]
    fn derived_status_degraded_when_pg_unreachable() {
        // iter4 B-5: PG down while everything else is fine → degraded, so
        // /health can no longer report "healthy" over a dead data layer.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(false),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "degraded"
        );
    }

    #[test]
    fn derived_status_degraded_when_pg_schema_missing() {
        // Reachable-but-unmigrated: the connect succeeds, a required relation
        // is absent → degraded, not the green that hid it.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                pg_schema_ok: Some(false),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "degraded"
        );
    }

    #[test]
    fn derived_status_unknown_pg_schema_is_healthy_not_degraded() {
        // A schema probe that could not run is UNKNOWN, never a degrade.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                pg_schema_ok: None,
                relay_connected: Some(true),
                ..Default::default()
            }),
            "healthy"
        );
    }

    #[test]
    fn derived_status_healthy_when_embedding_reachable() {
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "healthy"
        );
    }

    #[test]
    fn derived_status_unknown_embedding_is_healthy_not_degraded() {
        // Boot-time: probe hasn't run yet. Avoid false-positive degraded.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                relay_connected: Some(true),
                ..Default::default()
            }),
            "healthy"
        );
    }

    #[test]
    fn derived_status_unknown_pg_is_healthy_not_degraded() {
        // No PG probe (heartbeat sinks, or no PG configured) must not
        // false-positive to degraded.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "healthy"
        );
    }

    // -----------------------------------------------------------------------
    // UI liveness (`ui_stale` + the `ui_dead` input)
    // -----------------------------------------------------------------------

    /// Wall-clock stamp standing in for a frontend that has ponged at least
    /// once. Only its non-zero-ness matters to [`ui_stale`].
    const SOME_PONG: u64 = 1_700_000_000_000;

    #[test]
    fn ui_stale_never_seen_is_not_stale_headless_server_mode_guard() {
        // `last_pong == 0` means no UI has EVER checked in. The highest-
        // consequence case is `QONTINUI_SERVER_MODE`: `main.rs:3319` skips
        // main-window creation entirely, so such a runner never mounts a
        // webview and holds `last_pong == 0` for its whole process lifetime.
        // Without this guard EVERY server-mode instance would be classified
        // `errored` forever — the worst regression this change could cause.
        // Boot (pre-first-pong) and failed window creation land here too.
        for age in [0, 1, UI_STALE_AFTER_MS + 1, UI_DEAD_AFTER_MS + 1, u64::MAX] {
            assert!(
                !ui_stale(0, age, UI_STALE_AFTER_MS),
                "last_pong == 0 must never read as stale (age {age})"
            );
            assert!(
                !ui_stale(0, age, UI_DEAD_AFTER_MS),
                "last_pong == 0 must never read as dead (age {age})"
            );
        }
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "healthy",
            "a runner that never mounted a webview is healthy, not errored"
        );
    }

    #[test]
    fn derived_status_healthy_when_ui_alive_and_fresh() {
        assert!(!ui_stale(SOME_PONG, 500, UI_DEAD_AFTER_MS));
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "healthy"
        );
    }

    #[test]
    fn derived_status_errored_when_ui_was_alive_then_went_stale() {
        assert!(ui_stale(SOME_PONG, UI_DEAD_AFTER_MS + 1, UI_DEAD_AFTER_MS));
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(true),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "errored"
        );
    }

    #[test]
    fn derived_status_dead_ui_outranks_degraded_pg() {
        // A dead window is not "a subsystem is out but the app works".
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(true),
                embedding_reachable: Some(true),
                pg_reachable: Some(false),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "errored"
        );
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(true),
                embedding_reachable: Some(false),
                pg_reachable: Some(false),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "errored"
        );
    }

    #[test]
    fn derived_status_unknown_ui_liveness_is_unchanged_from_before() {
        // `None` = this sink cannot tell. Guards the pre-change behavior for
        // any non-probing caller: identical verdicts to `Some(false)`.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "healthy"
        );
        assert_eq!(
            compute_derived_status(&HealthInputs {
                embedding_reachable: Some(false),
                ..Default::default()
            }),
            "degraded"
        );
        assert_eq!(
            compute_derived_status(&HealthInputs {
                has_ui_error: true,
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "errored"
        );
    }

    /// The 2026-08-01 incident payload, replayed verbatim. This case reads
    /// `healthy` on `origin/main` — that is the whole defect.
    ///
    /// WebView2's browser process died (`msedgewebview2.exe`, `msedge.dll`
    /// `STATUS_BREAKPOINT`). The window went blank while the Rust backend kept
    /// serving, so `ui_error` was null (a crashed browser process cannot run
    /// the React error boundary) and `recent_crash` was null (the startup-only
    /// Rust dump scanner cannot see a mid-run WebView2 Crashpad dump). The one
    /// signal that stayed correct was `last_pong`: set, then ~16 minutes stale.
    #[test]
    fn derived_status_regression_2026_08_01_dead_webview_read_healthy() {
        let pong_age_ms = 16 * 60 * 1_000; // ~16 min, as observed
        let ui_dead = ui_stale(SOME_PONG, pong_age_ms, UI_DEAD_AFTER_MS);
        assert!(ui_dead, "a 16-minute-old pong is well past the dead rung");
        assert_eq!(
            compute_derived_status(&HealthInputs {
                // ui_error and recent_crash were both null -- a crashed
                // browser process cannot run the React error boundary, and the
                // startup-only dump scanner cannot see a mid-run WebView2
                // Crashpad dump. Left at their `false` defaults.
                ui_dead: Some(ui_dead), // the only signal that stayed correct
                // The native probe is UNKNOWN in this replay, and that is the
                // point: the 2026-08-01 mode is caught by the pong rung alone,
                // exactly as it already was. Provenance changes nothing here —
                // a dead browser process pongs on NEITHER path. Left at its
                // `None` default.
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "errored",
            "the dead-webview incident must no longer report healthy"
        );
    }

    /// The 2026-08-25 incident, replayed. This case reads `healthy` on
    /// `origin/main` -- that is the whole defect.
    ///
    /// The backend relay was rejected at registration and reconnected on its
    /// backoff for THREE DAYS. Nothing else was wrong: the UI was alive, the
    /// embedding service and PG were reachable, no crash, no boundary error.
    /// So `/health` said `healthy` while the runner was unreachable from
    /// every cloud client and was silently dropping its workflow events.
    #[test]
    fn derived_status_regression_2026_08_25_dead_relay_read_healthy() {
        assert_eq!(
            compute_derived_status(&HealthInputs {
                // Nothing else was wrong: no boundary error, no crash, UI
                // alive, embedding and PG reachable.
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(false), // the only signal that was wrong
                ..Default::default()
            }),
            "degraded",
            "a relay gated ON but not connected must not report healthy"
        );
    }

    #[test]
    fn a_relay_that_is_off_by_configuration_is_not_a_fault() {
        // `None` = no relay expected (tier below qontinui_account, or
        // web_integration disabled, or the runner simply not paired yet). A
        // runner deliberately configured local-only must never read degraded
        // for a relay it was never meant to have -- which matters because
        // qontinui-web gates dispatch on `derived_status == "healthy"`, so a
        // false `degraded` silently removes it from the auto-dispatch pool.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: None,
                ..Default::default()
            }),
            "healthy"
        );
    }
    #[test]
    fn a_dead_relay_degrades_but_never_errors() {
        // `degraded` is the right class, but NOT because it keeps the runner
        // dispatchable -- it does not. qontinui-web gates dispatch on
        // `derived_status == "healthy"` (workflow_dispatcher `_pick_auto_runner`
        // and `RunOnRunnerButton`), so `degraded` already removes it from the
        // auto-dispatch pool and the picker. That is CORRECT here: dispatch
        // rides the very relay that is down.
        //
        // The distinction `degraded` buys is against `errored`, which is the
        // recovery-eligible class -- it routes to automated recovery and reads
        // as "this runner is broken". A runner whose relay is down still
        // executes local work correctly, so it is a subsystem out while the app
        // works: exactly what `degraded` already means for the embedding
        // service and PG.
        let with_relay_down = compute_derived_status(&HealthInputs {
            ui_dead: Some(false),
            embedding_reachable: Some(true),
            pg_reachable: Some(true),
            relay_connected: Some(false),
            ..Default::default()
        });
        assert_ne!(with_relay_down, "errored");
        assert_eq!(with_relay_down, "degraded");

        // ...and it must not MASK a real error either.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                has_ui_error: true,
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(false),
                ..Default::default()
            }),
            "errored",
            "a genuine UI error still wins over relay degradation"
        );
    }

    #[test]
    fn ui_stale_thresholds_cannot_drift_past_each_other() {
        // The invariant the single-predicate refactor exists to protect: the
        // diagnostics rung must always fire BEFORE the status rung, so the two
        // surfaces can only escalate in one direction. The paired
        // `FrontendState::Stale`-vs-`derived_status`-healthy half of this
        // guard lives in `mcp::ui_bridge::request`'s tests, where
        // `classify_frontend_state` is in scope.
        assert!(
            UI_STALE_AFTER_MS < UI_DEAD_AFTER_MS,
            "diagnostics must escalate before status"
        );
        let between = (UI_STALE_AFTER_MS + UI_DEAD_AFTER_MS) / 2;
        assert!(ui_stale(SOME_PONG, between, UI_STALE_AFTER_MS));
        assert!(!ui_stale(SOME_PONG, between, UI_DEAD_AFTER_MS));
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                relay_connected: Some(true),
                ..Default::default()
            }),
            "healthy",
            "an age between the two rungs is stale for diagnostics, not dead"
        );
    }

    /// Wire-contract snapshot: serialized `UiError` must carry the exact
    /// snake_case field names the supervisor (`qontinui-supervisor::health_cache::UiErrorSummary`)
    /// and the web backend (`app/schemas/runner_fleet.py::UiErrorPayload`)
    /// deserialize. Drift here silently breaks fleet-level aggregation.
    #[test]
    fn ui_error_json_shape_matches_consumer_contract() {
        let now = Utc::now();
        let err = UiError {
            message: "boom".to_string(),
            stack: Some("stack-trace".to_string()),
            component_stack: Some("component-stack".to_string()),
            digest: Some("185".to_string()),
            first_seen: now,
            reported_at: now,
            count: 3,
        };
        let v = serde_json::to_value(&err).expect("serialize UiError");
        let obj = v.as_object().expect("UiError serializes to a JSON object");
        let keys: std::collections::BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        let expected: std::collections::BTreeSet<&str> = [
            "message",
            "stack",
            "component_stack",
            "digest",
            "first_seen",
            "reported_at",
            "count",
        ]
        .into_iter()
        .collect();
        assert_eq!(
            keys, expected,
            "UiError wire keys drifted; consumers will silently fail to parse"
        );
        // Sanity-check types the supervisor's serde structs rely on.
        assert!(obj["message"].is_string());
        assert!(obj["count"].is_u64());
        assert!(
            obj["first_seen"].is_string(),
            "DateTime serializes as ISO8601 string"
        );
    }

    /// **`ui_error` has exactly one writer, and it is the frontend.**
    ///
    /// A tripwire for the decision recorded in this module's "There is
    /// deliberately NO backend writer" section. The convenience of routing a
    /// Rust-side UI failure into this state is obvious and the cost is not —
    /// it is a permanent, mis-attributed latch that takes a healthy runner out
    /// of the fleet's dispatch pool — so the ban is asserted rather than
    /// commented.
    ///
    /// Scope, stated honestly. [`ui_error_writer_hits`] matches on the
    /// **verb prefix** (`report…` / `clear…`) after any of the three ways this
    /// state is reachable — `x.ui_error.…`, `x.ui_error().…` (the accessor at
    /// `commands::compartments`) and `crate::ui_error::…` — so every *named*
    /// wrapper is caught, not just the bare call. That matters: the writer
    /// this guard was written to keep out was called `report_from_backend`,
    /// and the first cut of this test banned the literal `"ui_error.report("`,
    /// whose mandatory `(` let `report_from_backend` through under two of its
    /// three spellings. Symmetry matters for the same reason — a backend
    /// *clear* silently un-latches a genuine ErrorBoundary crash, which is
    /// worse than a spurious report, so `clear` is banned exactly as hard.
    ///
    /// What it still does NOT catch, so nobody mistakes it for a proof: a
    /// writer that first binds the `Arc` to a differently-named local
    /// (`let s = st.ui_error(); s.report(…)`), or one that reaches
    /// `UiErrorState` through a re-export under another module path. It is a
    /// tripwire; the module doc is the real authority.
    #[test]
    fn ui_error_has_exactly_one_writer() {
        fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).expect("read_dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push((
                        path.display().to_string(),
                        std::fs::read_to_string(&path).expect("read source"),
                    ));
                }
            }
        }

        // From CARGO_MANIFEST_DIR, never the CWD: a test binary run from the
        // wrong directory would otherwise scan nothing and pass vacuously.
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&src, &mut files);
        assert!(
            files.len() > 20,
            "source walk found only {} files — the walk is broken, not the crate",
            files.len()
        );

        let mut scanned = 0usize;
        // Collected, not asserted per-line: a run that fails must name EVERY
        // writer it found, so one mutation replay answers "which spellings are
        // caught?" in a single run instead of one recompile per spelling.
        let mut writers: Vec<String> = Vec::new();
        for (name, body) in &files {
            if name.ends_with("ui_error.rs") {
                continue;
            }
            scanned += 1;
            for (i, line) in body.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                for hit in ui_error_writer_hits(code) {
                    writers.push(format!("{name}:{}: {hit}", i + 1));
                }
            }
        }
        assert!(
            writers.is_empty(),
            "backend writers of ui_error found:\n  {}\n\n`ui_error` means \"the React error \
             boundary caught an unhandled error in the MAIN window's tree\": it is a \
             process-lifetime latch whose only clear path is the frontend's own \
             `clear_ui_error`, and every consumer turns it into `derived_status: errored` + \
             `frontendReady: false`, which removes the runner from qontinui-web's dispatch \
             pool. A backend *clear* is worse still — it silently un-latches a real crash. A \
             backend-observed failure needs a self-clearing, correctly-attributed signal \
             instead — see this module's \"There is deliberately NO backend writer\" section.",
            writers.join("\n  ")
        );
        assert!(
            scanned > 20,
            "scanned only {scanned} files besides ui_error.rs"
        );
    }

    /// Every `ui_error` **writer** spelling on one line of source.
    ///
    /// Matches `…ui_error.<fn>`, `…ui_error().<fn>` and `…ui_error::<fn>`
    /// (including a `use …::{a, b}` group) and reports a hit when `<fn>`
    /// starts with `report` or `clear` — the two mutating verbs on
    /// [`UiErrorState`]. **Prefix, never a trailing `(`**: see
    /// `ui_error_has_exactly_one_writer`'s doc for why.
    ///
    /// The anchor must be a whole identifier, so `has_ui_error`,
    /// `ui_error_snapshot` and `gather_ui_error_signals` are not matches. The
    /// only exemption is `ui_error::report_ui_error` / `ui_error::clear_ui_error`
    /// — the FRONTEND's own `#[tauri::command]`s, named once in `main.rs`'s
    /// `invoke_handler` list. Those are the sanctioned writer, not a bypass.
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn ui_error_writer_hits(code: &str) -> Vec<String> {
        const ANCHOR: &str = "ui_error";
        const WRITE_VERBS: [&str; 2] = ["report", "clear"];
        const FRONTEND_COMMANDS: [&str; 2] = ["report_ui_error", "clear_ui_error"];

        fn is_ident(c: char) -> bool {
            c.is_ascii_alphanumeric() || c == '_'
        }

        let mut hits = Vec::new();
        let mut from = 0usize;
        while let Some(rel) = code[from..].find(ANCHOR) {
            let start = from + rel;
            let after = start + ANCHOR.len();
            from = after;

            if code[..start].chars().next_back().is_some_and(is_ident) {
                continue;
            }
            let rest = &code[after..];
            if rest.starts_with(is_ident) {
                continue;
            }

            let (rest, accessor) = match rest.strip_prefix("()") {
                Some(r) => (r, "()"),
                None => (rest, ""),
            };
            let (rest, sep) = if let Some(r) = rest.strip_prefix("::") {
                (r, "::")
            } else if let Some(r) = rest.strip_prefix('.') {
                (r, ".")
            } else {
                continue;
            };

            // `use crate::ui_error::{report_from_backend, UiError};`
            let names: Vec<&str> = match rest.strip_prefix('{') {
                Some(group) => group.split([',', '}']).map(str::trim).collect(),
                None => vec![rest],
            };
            for name in names {
                let ident: String = name.chars().take_while(|c| is_ident(*c)).collect();
                if ident.is_empty() || !WRITE_VERBS.iter().any(|v| ident.starts_with(v)) {
                    continue;
                }
                if sep == "::" && FRONTEND_COMMANDS.contains(&ident.as_str()) {
                    continue;
                }
                hits.push(format!("{ANCHOR}{accessor}{sep}{ident}"));
            }
        }
        hits
    }

    /// The matcher's own truth table — the replay that
    /// `ui_error_has_exactly_one_writer` is only as good as.
    ///
    /// The first four rows are the exact spellings a pre-PR review replayed
    /// against the `"ui_error.report("` version of the guard, where rows 2-4
    /// were **missed**; rows 2 and 3 name `report_from_backend`, the very
    /// function the guard exists to keep out. Row 5 is the backend *clear*,
    /// which is worse than a backend report and which the old guard also
    /// missed. Do not delete a row to make a change pass.
    #[test]
    fn the_writer_guard_catches_every_known_bypass() {
        for banned in [
            "        app_state.ui_error.report(m).await;",
            "        app_state.ui_error.report_from_backend(m).await;",
            "        crate::ui_error::report_from_backend(&app, m).await;",
            "        app_state.ui_error().clear().await;",
            "        app_state.ui_error.clear_from_backend().await;",
            "        state.app_state.ui_error().report_from_backend(m).await;",
            "    use crate::ui_error::{report_from_backend, UiError};",
        ] {
            assert!(
                !ui_error_writer_hits(banned.trim_start()).is_empty(),
                "writer slipped past the guard: {banned}"
            );
        }

        // Reads, unrelated identifiers and the frontend's own commands are NOT
        // writers. A guard that fires on these gets deleted by the next person
        // who trips it, which is how a real guard dies.
        for allowed in [
            "let ui_error_snapshot = app_state.ui_error.get().await;",
            "let has_ui_error = state.app_state.ui_error.get().await.is_some();",
            "let ui_error = gather_ui_error_signals(&state, last_pong, age).await;",
            "ui_error::clear_ui_error,",
            "ui_error::report_ui_error,",
            "ui_error::get_ui_error,",
            "use crate::ui_error::UiError;",
            "use crate::ui_error::{compute_derived_status, ui_stale};",
            "let expression = \"invoke(\\\"report_ui_error\\\", {stack: \\\"at A\\\"})\";",
            "pub ui_error: Arc<crate::ui_error::UiErrorState>,",
            "\"ui_error\": ui_error_json,",
        ] {
            assert!(
                ui_error_writer_hits(allowed).is_empty(),
                "false positive — this is not a writer: {allowed} => {:?}",
                ui_error_writer_hits(allowed)
            );
        }
    }

    // -----------------------------------------------------------------------
    // Pong provenance + the native UI-thread input (plan
    // 2026-08-19-runner-blocked-ui-thread-cannot-be-closed, Phase 5)
    // -----------------------------------------------------------------------

    /// Build inputs for the healthy case; each test perturbs one field.
    fn native_inputs() -> NativeUiInputs {
        NativeUiInputs {
            probe_wedged: Some(false),
            window_getter_unresponsive: false,
            last_pong: SOME_PONG,
            pong_age_ms: 1_000,
            last_event_pong: SOME_PONG,
            event_pong_age_ms: 1_000,
            // Pings still being sent, and a run of them unanswered for longer
            // than the window began after the last event pong: the "we asked"
            // half of the rule, so a test that stales the event pong alone
            // still exercises `events_undelivered`.
            ping: ASKED,
        }
    }

    #[test]
    fn native_ui_healthy_when_loop_pumps_and_both_pongs_are_fresh() {
        let v = classify_native_ui(native_inputs());
        assert_eq!(
            v.wedged,
            Some(false),
            "a round trip came back — this is the STRONG not-wedged claim, not UNKNOWN"
        );
        assert!(!v.events_undelivered);
        assert_eq!(v.reason, "pumping");
        assert_eq!(v.event_pong_age_ms, Some(1_000));
    }

    /// **The 2026-08-19 bug, in one assertion.**
    ///
    /// Native loop wedged, renderer alive: the frontend's unconditional 3s
    /// HTTP pong is serviced by WebView2's browser process, so
    /// `ui_bridge_last_pong` stays fresh and `ui_stale` reads `false` forever.
    /// Only the event-provenance stamp goes stale, and only because the loop
    /// stopped delivering `ui-bridge-ping`. Before the split, the two facts
    /// shared one slot and this state was inexpressible.
    #[test]
    fn native_ui_event_pong_stale_while_http_pong_fresh_is_this_bug() {
        let v = classify_native_ui(NativeUiInputs {
            // The Win32 rung is deliberately UNKNOWN here so the assertion
            // rests on provenance ALONE — this is the cross-platform arm.
            probe_wedged: None,
            last_event_pong: SOME_PONG,
            event_pong_age_ms: UI_EVENT_DEAD_AFTER_MS + 1,
            ..native_inputs()
        });
        assert!(v.events_undelivered, "renderer alive + events undelivered");
        assert_eq!(v.wedged, Some(true));
        assert_eq!(v.reason, "events_undelivered");

        // And the shipped pong predicate still reads the runner as fine —
        // which is precisely why a distinct input was needed.
        assert!(!ui_stale(SOME_PONG, 1_000, UI_DEAD_AFTER_MS));
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                native_ui_wedged: v.wedged,
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                ..Default::default()
            }),
            "errored",
            "a wedged native loop must not report healthy just because the renderer pongs"
        );
    }

    // ---- 2026-10-19 ui-wedge plan, Phase 2: the verdict refuses an input it
    // did not measure. A stale event pong is evidence about the loop only when
    // pings were sent, unanswered, for the whole window and are still being
    // sent. Enumerated: never emitted / last emit before the window / emits
    // resumed after a gap (answer not due) / a run that began before the last
    // event pong / asked for the whole window (fires) / the window boundary /
    // the freshness boundary / probe answered / renderer gone / emit failures
    // only.

    /// `now` for the stale-event-pong fixtures.
    const STALE_NOW: u64 = SOME_PONG + UI_EVENT_DEAD_AFTER_MS + 1;

    fn ask(last_ok: u64, first_unanswered: u64, now: u64) -> PingAsk {
        PingAsk {
            last_ok,
            last_ok_age_ms: now.saturating_sub(last_ok),
            first_unanswered,
            first_unanswered_age_ms: now.saturating_sub(first_unanswered),
        }
    }

    /// Asked and unanswered for the whole window, still asking: fires. Built
    /// against ONE instant, `ASKED_NOW`, so its four numbers agree.
    const ASKED_NOW: u64 = SOME_PONG + 1 + UI_EVENT_DEAD_AFTER_MS;
    const ASKED: PingAsk = PingAsk {
        last_ok: ASKED_NOW - 100,
        last_ok_age_ms: 100,
        first_unanswered: SOME_PONG + 1,
        first_unanswered_age_ms: ASKED_NOW - (SOME_PONG + 1),
    };

    /// Inputs for "renderer alive, event pong stale" with the ping half
    /// supplied by the caller, at [`STALE_NOW`].
    fn stale_event_pong(probe: Option<bool>, ping: PingAsk) -> NativeUiInputs {
        NativeUiInputs {
            probe_wedged: probe,
            window_getter_unresponsive: false,
            last_pong: STALE_NOW - 1,
            pong_age_ms: 1,
            last_event_pong: SOME_PONG,
            event_pong_age_ms: UI_EVENT_DEAD_AFTER_MS + 1,
            ping,
        }
    }

    fn assert_not_fired(v: NativeUiLiveness, why: &str) {
        assert!(!v.events_undelivered, "{why}");
        assert_eq!(v.reason, "ping_not_emitted", "{why}");
        assert_eq!(v.wedged, None, "{why}: UNKNOWN, never a claim");
    }

    #[test]
    fn a_stale_event_pong_with_no_ping_ever_emitted_is_ping_not_emitted_not_wedged() {
        let v = classify_native_ui(stale_event_pong(None, PingAsk::NONE));
        assert_not_fired(v, "nobody asked");
        assert_ne!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                native_ui_wedged: v.wedged,
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                ..Default::default()
            }),
            "errored",
            "an unmeasured input must not drive `errored`"
        );
    }

    #[test]
    fn a_ping_last_emitted_before_the_window_does_not_fire() {
        // The 2026-10-19 spaceship reading: no successful emit for 421 s.
        let v = classify_native_ui(stale_event_pong(
            None,
            ask(SOME_PONG + 1, SOME_PONG + 1, STALE_NOW + 330_000),
        ));
        assert_not_fired(v, "the ping stopped long ago");
    }

    #[test]
    fn emits_resumed_after_a_gap_do_not_fire_before_their_answer_is_due() {
        // The ping thread came back 5 ms ago after a long silence.
        let v = classify_native_ui(stale_event_pong(
            None,
            ask(STALE_NOW - 5, STALE_NOW - 5, STALE_NOW),
        ));
        assert_not_fired(v, "one emit 5 ms ago has not had time to be answered");
        // And 89 s into the new run it still has not.
        let v = classify_native_ui(stale_event_pong(
            None,
            ask(
                STALE_NOW - 1_000,
                STALE_NOW - (UI_EVENT_DEAD_AFTER_MS - 1_000),
                STALE_NOW,
            ),
        ));
        assert_not_fired(v, "a run shorter than the window");
    }

    #[test]
    fn a_run_that_began_before_the_last_event_pong_does_not_fire() {
        // The run's first emit was answered (the pong came after it).
        for first in [SOME_PONG - 1, SOME_PONG] {
            let v = classify_native_ui(stale_event_pong(
                None,
                ask(STALE_NOW - 100, first, STALE_NOW),
            ));
            assert_not_fired(v, "that run was answered by the last event pong");
        }
    }

    #[test]
    fn pings_sent_and_unanswered_for_the_whole_window_fire() {
        let v = classify_native_ui(stale_event_pong(None, ASKED));
        assert!(v.events_undelivered, "we asked and nobody answered");
        assert_eq!(v.reason, "events_undelivered");
        assert_eq!(v.wedged, Some(true));
    }

    #[test]
    fn the_unanswered_run_boundary_is_inclusive_at_the_event_dead_window() {
        let at = PingAsk {
            first_unanswered_age_ms: UI_EVENT_DEAD_AFTER_MS,
            ..ASKED
        };
        assert_eq!(
            classify_native_ui(stale_event_pong(None, at)).reason,
            "events_undelivered"
        );
        let short = PingAsk {
            first_unanswered_age_ms: UI_EVENT_DEAD_AFTER_MS - 1,
            ..ASKED
        };
        assert_eq!(
            classify_native_ui(stale_event_pong(None, short)).reason,
            "ping_not_emitted"
        );
    }

    #[test]
    fn the_ping_must_still_be_sent_now() {
        let fresh = PingAsk {
            last_ok_age_ms: PING_EMIT_FRESH_MS,
            ..ASKED
        };
        assert_eq!(
            classify_native_ui(stale_event_pong(None, fresh)).reason,
            "events_undelivered"
        );
        let stopped = PingAsk {
            last_ok_age_ms: PING_EMIT_FRESH_MS + 1,
            ..ASKED
        };
        assert_not_fired(
            classify_native_ui(stale_event_pong(None, stopped)),
            "the ping thread stopped after a long unanswered run",
        );
    }

    #[test]
    fn a_probe_that_answered_outranks_ping_not_emitted() {
        let v = classify_native_ui(stale_event_pong(Some(false), PingAsk::NONE));
        assert_eq!(
            v.reason, "pumping",
            "the measured round trip wins over the unmade inference"
        );
        assert_eq!(v.wedged, Some(false));
    }

    #[test]
    fn a_gone_renderer_stays_the_dead_webview_mode_whatever_the_ping_says() {
        for ping in [PingAsk::NONE, ASKED] {
            let v = classify_native_ui(NativeUiInputs {
                pong_age_ms: UI_DEAD_AFTER_MS + 1,
                last_pong: SOME_PONG,
                ..stale_event_pong(None, ping)
            });
            assert!(!v.events_undelivered);
            assert_eq!(
                v.reason, "unknown",
                "the renderer is gone — `ui_dead` owns this"
            );
            assert_eq!(v.wedged, None);
        }
    }

    #[test]
    fn emit_failures_only_never_fire_the_native_verdict() {
        // Every emit failed: `PING_EMIT_OK_MS` stays 0. The delivery verdict
        // says `Undeliverable`; the native verdict must not say wedged.
        let delivery = classify_ping_delivery(PingDeliveryInputs {
            last_emit_ok_ms: 0,
            last_emit_fail_ms: STALE_NOW - 1,
            now_ms: STALE_NOW,
            fd: FdPressureInputs::UNMEASURED,
        });
        assert_eq!(delivery, PingDelivery::Undeliverable);
        assert_not_fired(
            classify_native_ui(stale_event_pong(None, PingAsk::NONE)),
            "nothing was delivered to answer",
        );
    }

    #[test]
    fn an_emit_opens_an_unanswered_run_only_after_an_answer() {
        // (first, last_event_pong, now) -> the run's start after an emit at `now`.
        let cases: &[(&str, u64, u64, u64, u64)] = &[
            ("no run yet, never answered: opens", 0, 0, 1_000, 1_000),
            ("no run yet, answered before: opens", 0, 500, 1_000, 1_000),
            (
                "open run, no pong since: keeps its start",
                400,
                300,
                1_000,
                400,
            ),
            (
                "open run, pong at its start: closed, a new one opens",
                400,
                400,
                1_000,
                1_000,
            ),
            (
                "open run, pong after its start: closed, a new one opens",
                400,
                900,
                1_000,
                1_000,
            ),
        ];
        for &(why, first, pong, now, want) in cases {
            assert_eq!(next_first_unanswered(first, pong, now), want, "{why}");
        }
        // A run kept open across many emits still reports its FIRST emit, so
        // its age grows with the whole unanswered stretch.
        let mut first = 0;
        for now in [10_000, 13_000, 16_000, 19_000] {
            first = next_first_unanswered(first, 5_000, now);
        }
        assert_eq!(first, 10_000);
    }

    /// The mirror-image mode must NOT be reclassified. When the browser
    /// process dies (2026-08-01) neither path pongs, so `ui_dead` fires as it
    /// always did and the native verdict stays out of it — the two incidents
    /// keep distinct reasons.
    #[test]
    fn native_ui_both_pongs_stale_is_the_dead_webview_mode_not_a_native_hang() {
        let stale = UI_DEAD_AFTER_MS + 1;
        let v = classify_native_ui(NativeUiInputs {
            probe_wedged: None,
            pong_age_ms: stale,
            event_pong_age_ms: stale,
            ..native_inputs()
        });
        assert!(
            !v.events_undelivered,
            "the renderer is gone, so a missing event pong says nothing about the loop"
        );
        assert_eq!(
            v.wedged, None,
            "nothing was established about the loop — UNKNOWN, not a not-wedged claim"
        );
        assert_eq!(v.reason, "unknown");
        assert!(ui_stale(SOME_PONG, stale, UI_DEAD_AFTER_MS));
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(true),
                native_ui_wedged: v.wedged,
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                ..Default::default()
            }),
            "errored",
            "the 2026-08-01 arm still fires, through `ui_dead`"
        );
    }

    /// Never-ponged is UNKNOWN on the event stamp too. Server mode
    /// (`QONTINUI_SERVER_MODE` mounts no webview) would otherwise report a
    /// permanent native hang — the same regression `ui_stale`'s `> 0` guard
    /// exists to prevent, which is why this reuses it rather than re-deriving.
    #[test]
    fn native_ui_never_event_ponged_is_unknown_not_wedged() {
        for age in [0, 1, UI_EVENT_DEAD_AFTER_MS + 1, u64::MAX] {
            let v = classify_native_ui(NativeUiInputs {
                probe_wedged: None,
                last_event_pong: 0,
                event_pong_age_ms: age,
                ..native_inputs()
            });
            assert_eq!(
                v.wedged, None,
                "never-event-ponged is UNKNOWN, never a not-wedged claim (age {age})"
            );
            assert_eq!(v.event_pong_age_ms, None, "no stamp ⇒ no age (age {age})");
            assert_eq!(v.reason, "unknown");
        }
    }

    #[test]
    fn native_ui_probe_outranks_the_inferred_reasons() {
        let v = classify_native_ui(NativeUiInputs {
            probe_wedged: Some(true),
            window_getter_unresponsive: true,
            event_pong_age_ms: UI_EVENT_DEAD_AFTER_MS + 1,
            ..native_inputs()
        });
        assert_eq!(v.wedged, Some(true));
        assert_eq!(
            v.reason, "native_probe_wedged",
            "the Win32 round-trip asks the loop itself; it wins the reason"
        );
    }

    /// `/health`'s own bounded getter timing out is direct evidence about the
    /// loop. Reporting `healthy` right after watching it time out would be a
    /// new lie in place of the one this phase removes.
    #[test]
    fn native_ui_own_window_getter_timeout_is_a_wedged_verdict() {
        let v = classify_native_ui(NativeUiInputs {
            probe_wedged: None,
            window_getter_unresponsive: true,
            ..native_inputs()
        });
        assert_eq!(v.wedged, Some(true));
        assert_eq!(v.reason, "window_getter_unresponsive");
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                native_ui_wedged: v.wedged,
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                ..Default::default()
            }),
            "errored"
        );
    }

    /// The native input must be able to carry the verdict on its own — no
    /// pong help, no crash dump, no error boundary. That is the whole point of
    /// making it a distinct parameter.
    #[test]
    fn derived_status_errored_on_the_native_signal_alone() {
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                native_ui_wedged: Some(true),
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                ..Default::default()
            }),
            "errored"
        );
        // …and it outranks a merely-degraded subsystem, like every other
        // `errored` input.
        assert_eq!(
            compute_derived_status(&HealthInputs {
                ui_dead: Some(false),
                native_ui_wedged: Some(true),
                embedding_reachable: Some(false),
                pg_reachable: Some(false),
                ..Default::default()
            }),
            "errored"
        );
    }

    #[test]
    fn derived_status_unknown_native_signal_is_unchanged_from_before() {
        // `None` = this sink cannot tell (non-Windows, no HWND yet). Identical
        // verdicts to `Some(false)`, so no sink is downgraded by adding the
        // input before it can answer.
        for native in [None, Some(false)] {
            assert_eq!(
                compute_derived_status(&HealthInputs {
                    ui_dead: Some(false),
                    native_ui_wedged: native,
                    embedding_reachable: Some(true),
                    pg_reachable: Some(true),
                    ..Default::default()
                }),
                "healthy"
            );
            assert_eq!(
                compute_derived_status(&HealthInputs {
                    ui_dead: Some(false),
                    native_ui_wedged: native,
                    embedding_reachable: Some(false),
                    ..Default::default()
                }),
                "degraded"
            );
            assert_eq!(
                compute_derived_status(&HealthInputs {
                    has_ui_error: true,
                    ui_dead: Some(false),
                    native_ui_wedged: native,
                    embedding_reachable: Some(true),
                    pg_reachable: Some(true),
                    ..Default::default()
                }),
                "errored"
            );
        }
    }

    /// The 2026-08-19 incident payload, replayed. On `origin/main` this reads
    /// `healthy` — `Responding: False` on the process while `/health` answered
    /// `200` and the pong loop never missed a beat.
    #[test]
    fn derived_status_regression_2026_08_19_wedged_ui_thread_read_healthy() {
        let pong_age_ms = 2_000; // HTTP pong, serviced off the UI thread
        let ui_dead = ui_stale(SOME_PONG, pong_age_ms, UI_DEAD_AFTER_MS);
        assert!(!ui_dead, "the shipped pong rung is blind to this failure");
        let native = classify_native_ui(NativeUiInputs {
            probe_wedged: Some(true),         // SendMessageTimeoutW(WM_NULL) timed out
            window_getter_unresponsive: true, // /health's own getter timed out
            pong_age_ms,
            event_pong_age_ms: 25 * 60 * 1_000, // no ping delivered in 25 min
            ..native_inputs()
        });
        assert_eq!(native.wedged, Some(true));
        assert_eq!(
            compute_derived_status(&HealthInputs {
                // ui_error: null — the React tree is fine
                // recent_crash: null — nothing died
                ui_dead: Some(ui_dead),
                // false: the pong keeps arriving over HTTP
                native_ui_wedged: native.wedged,
                // the only signal that can see this
                embedding_reachable: Some(true),
                pg_reachable: Some(true),
                ..Default::default()
            }),
            "errored",
            "a runner whose window cannot be closed must not report healthy"
        );
    }

    /// FINDING 7 — UNKNOWN must not be published as `wedged: false`.
    ///
    /// `NativeUiLiveness.wedged` used to be a plain `bool`, so every UNKNOWN
    /// state — non-Windows (no `SendMessageTimeoutW` to ask with), a Windows
    /// runner before its main-window HWND is cached, a runner whose health
    /// monitor is not running — was published on `/health`, on the heartbeat
    /// and on the relay as `uiThread.wedged: false`: a positive "not wedged"
    /// assertion about a fact nobody established.
    ///
    /// It is behaviourally a no-op (`compute_derived_status` treats `None` and
    /// `Some(false)` alike, pinned just below), which is exactly why it needs
    /// a test of its own — nothing else in the suite can fail if it regresses.
    #[test]
    fn unknown_native_liveness_is_published_as_unknown_not_as_not_wedged() {
        // Every input UNKNOWN or silent: no probe verdict, no getter timeout,
        // no event-pong evidence either way.
        let v = classify_native_ui(NativeUiInputs {
            probe_wedged: None,
            window_getter_unresponsive: false,
            last_pong: 0,
            pong_age_ms: 0,
            last_event_pong: 0,
            event_pong_age_ms: 0,
            ping: PingAsk::NONE,
        });
        assert_eq!(v.reason, "unknown", "precondition: nothing was established");
        assert_eq!(
            v.wedged, None,
            "UNKNOWN must travel as UNKNOWN — `Some(false)` is a claim that a round trip \
             came back, which is not what happened"
        );

        // The wire shape follows the type: `null`, not `false`.
        let json = serde_json::json!({ "wedged": v.wedged });
        assert!(
            json["wedged"].is_null(),
            "the published field must be null for UNKNOWN, got {}",
            json["wedged"]
        );

        // `reason == "unknown"` is the exact discriminator, in both directions.
        assert_eq!(classify_native_ui(native_inputs()).wedged, Some(false));
        assert_eq!(classify_native_ui(native_inputs()).reason, "pumping");

        // …and the behaviour is unchanged: this is a honesty fix, not a
        // status change. UNKNOWN and not-wedged still both mean "not errored".
        for w in [None, Some(false)] {
            assert_eq!(
                compute_derived_status(&HealthInputs {
                    ui_dead: Some(false),
                    native_ui_wedged: w,
                    embedding_reachable: Some(true),
                    pg_reachable: Some(true),
                    ..Default::default()
                }),
                "healthy"
            );
        }
    }

    #[test]
    fn event_pong_stamp_advances_only_when_recorded() {
        // Process-global, so this test asserts the transition it causes rather
        // than any starting value — a sibling test may have stamped it first.
        record_event_pong();
        let stamped = last_event_pong();
        assert!(stamped > 0, "recording must leave a non-zero stamp");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(
            now_ms.saturating_sub(stamped) < 60_000,
            "the stamp must be a wall-clock ms epoch, not a monotonic tick"
        );
    }

    /// It is a "LAST pong" clock, so it may only ever move FORWARD — and that
    /// has to be a property of the writer, not of the instants its callers
    /// happen to pass. Two pongs racing each sample their own instant before
    /// writing; with an unconditional `store` the one preempted in between
    /// publishes the OLDER stamp and the loop reads staler than it is.
    #[test]
    fn the_event_clock_only_ever_moves_forward() {
        let now = wall_now_ms();
        record_event_pong_at(now);
        // The preempted sibling: an older sample, written later.
        record_event_pong_at(now.saturating_sub(30_000));
        assert!(
            last_event_pong() >= now,
            "an older sample must not drag the last-pong clock backwards (read {})",
            last_event_pong()
        );
    }

    #[test]
    fn event_dead_rung_tracks_the_pong_dead_rung() {
        // They are equal today and free to diverge; what may never happen is
        // the event rung firing BEFORE the diagnostics rung, which would make
        // a booting frontend look like a wedged loop.
        assert!(UI_STALE_AFTER_MS <= UI_EVENT_DEAD_AFTER_MS);
        assert_eq!(UI_EVENT_DEAD_AFTER_MS, UI_DEAD_AFTER_MS);
    }

    // ── ping deliverability (plan 2026-09-01) ───────────────────────────────

    use super::{
        classify_fd_pressure, classify_ping_delivery, fd_starvation_threshold, FdPressure,
        FdPressureInputs, PingCounters, PingDelivery, PingDeliveryInputs, FD_STARVED_FLOOR,
    };

    const NOW: u64 = 1_800_000_000_000;

    fn pd(ok: u64, fail: u64) -> PingDelivery {
        pd_fd(ok, fail, FdPressureInputs::UNMEASURED)
    }

    fn pd_fd(ok: u64, fail: u64, fd: FdPressureInputs) -> PingDelivery {
        classify_ping_delivery(PingDeliveryInputs {
            last_emit_ok_ms: ok,
            last_emit_fail_ms: fail,
            now_ms: NOW,
            fd,
        })
    }

    #[test]
    fn no_emit_ever_recorded_is_unknown_not_deliverable() {
        // The gate must not fire on an absence. A runner whose ping loop has
        // not started yet has to stay exactly as able to detect a dead webview
        // as it was before this gate existed.
        assert_eq!(pd(0, 0), PingDelivery::Unknown);
    }

    #[test]
    fn a_recent_failure_after_the_last_success_is_undeliverable() {
        // The 2026-09-01 storm: emits are failing right now, so a stale pong
        // is evidence about the transport, not about the UI.
        assert_eq!(pd(NOW - 60_000, NOW - 1_000), PingDelivery::Undeliverable);
    }

    #[test]
    fn a_successful_emit_after_the_last_failure_is_corroborated() {
        // The transport recovered; silence since then is the UI's silence.
        assert_eq!(pd(NOW - 1_000, NOW - 60_000), PingDelivery::Corroborated);
    }

    #[test]
    fn a_stale_failure_outside_the_death_window_does_not_excuse_silence() {
        // A failure older than UI_DEAD_AFTER_MS is history. It must not
        // suppress recovery forever — that would be the blindness regression
        // 2026-08-01 exists to prevent. The PROPERTY is "does not suppress",
        // and that is what is asserted; the label is asserted separately
        // below, because the two are different claims.
        assert_ne!(
            pd(0, NOW - (UI_DEAD_AFTER_MS + 1)),
            PingDelivery::Undeliverable
        );
        // With a success on record, an aged-out failure IS corroboration.
        assert_eq!(
            pd(NOW - 30_000, NOW - (UI_DEAD_AFTER_MS + 1)),
            PingDelivery::Corroborated
        );
    }

    #[test]
    fn a_success_older_than_the_death_window_is_unknown_not_delivered() {
        // 2026-10-19, spaceship: the ping task starved on `app-rt` and no
        // emit succeeded for 421 s, yet `pingDelivery` read `ping_delivered`.
        // An old success says nothing about delivery now.
        assert_eq!(pd(NOW - (UI_DEAD_AFTER_MS + 1), 0), PingDelivery::Unknown);
        assert_eq!(
            pd(NOW - UI_DEAD_AFTER_MS, 0),
            PingDelivery::Corroborated,
            "boundary inclusive"
        );
        assert!(
            !pd(NOW - (UI_DEAD_AFTER_MS + 1), 0).suppresses_recovery(),
            "UNKNOWN still recovers"
        );
    }

    #[test]
    fn no_success_ever_recorded_never_reads_as_delivered() {
        // `Corroborated` asserts the ping WAS delivered. A record with zero
        // successful emits cannot support that, however old its failures are.
        // Reachable case: emits fail continuously (so ok stays 0), then the
        // ping task stalls past the window under runtime starvation, so no
        // fresh failure lands either.
        assert_eq!(
            pd(0, NOW - (UI_DEAD_AFTER_MS + 1)),
            PingDelivery::Unknown,
            "no success ever recorded is UNKNOWN, never a delivery claim"
        );
        // And the recovery decision is unchanged by that honesty fix.
        assert_ne!(
            pd(0, NOW - (UI_DEAD_AFTER_MS + 1)),
            PingDelivery::Undeliverable
        );
    }

    #[test]
    fn a_failure_exactly_at_the_window_edge_still_suppresses() {
        assert_eq!(pd(0, NOW - UI_DEAD_AFTER_MS), PingDelivery::Undeliverable);
    }

    #[test]
    fn a_dead_renderer_still_recovers() {
        // THE 2026-08-01 NON-REGRESSION, stated as a test rather than a
        // promise. A killed WebView2 renderer does not break the emit — the
        // ping is posted to a live window handle and returns Ok — so the only
        // thing missing is the pong. That must still recover.
        assert_eq!(pd(NOW - 500, 0), PingDelivery::Corroborated);
        // …and the gate the heartbeat computes from it:
        assert_ne!(pd(NOW - 500, 0), PingDelivery::Undeliverable);
    }

    #[test]
    fn reason_strings_are_stable() {
        // Fleet consumers match on these.
        assert_eq!(PingDelivery::Corroborated.as_str(), "ping_delivered");
        assert_eq!(PingDelivery::Undeliverable.as_str(), "ping_undeliverable");
        assert_eq!(PingDelivery::Starved.as_str(), "fd_starved");
        assert_eq!(PingDelivery::Unknown.as_str(), "unknown");
        assert_eq!(FdPressure::Starved.as_str(), "starved");
        assert_eq!(FdPressure::Ample.as_str(), "ample");
        assert_eq!(FdPressure::Unknown.as_str(), "unknown");
    }

    #[test]
    fn the_report_publishes_ages_and_keeps_never_as_unknown() {
        // The 0 sentinel of the atomics must publish as UNKNOWN, not as an age
        // of `now` — a freshly booted runner has recorded no emit either way,
        // and "0 ms since the last failure" would be a fabricated fault.
        let r = super::classify_ping_delivery_report(
            PingDeliveryInputs {
                last_emit_ok_ms: NOW - 3_000,
                last_emit_fail_ms: 0,
                now_ms: NOW,
                fd: FdPressureInputs::UNMEASURED,
            },
            PingCounters::default(),
        );
        assert_eq!(r.delivery, PingDelivery::Corroborated);
        assert_eq!(r.last_emit_ok_age_ms, Some(3_000));
        assert_eq!(r.last_emit_fail_age_ms, None);

        let never = super::classify_ping_delivery_report(
            PingDeliveryInputs {
                last_emit_ok_ms: 0,
                last_emit_fail_ms: 0,
                now_ms: NOW,
                fd: FdPressureInputs::UNMEASURED,
            },
            PingCounters::default(),
        );
        assert_eq!(never.delivery, PingDelivery::Unknown);
        assert_eq!(never.last_emit_ok_age_ms, None);
        assert_eq!(never.last_emit_fail_age_ms, None);
        // The fd half follows the same rule: unmeasured is `None`, never 0.
        assert_eq!(never.fd_pressure, FdPressure::Unknown);
        assert_eq!(never.fd_open, None);
        assert_eq!(never.fd_soft_limit, None);
        assert_eq!(never.fd_headroom, None);
        assert_eq!(never.last_fd_exhausted_age_ms, None);
    }

    #[test]
    fn the_report_carries_the_counters_the_gate_moves() {
        let r = super::classify_ping_delivery_report(
            PingDeliveryInputs {
                last_emit_ok_ms: NOW - 60_000,
                last_emit_fail_ms: NOW - 1_000,
                now_ms: NOW,
                fd: FdPressureInputs::UNMEASURED,
            },
            PingCounters {
                emit_failures: 119_012,
                false_death_suppressed: 49,
                fd_exhausted_errors: 8_267,
                fd_starved_suppressed: 42,
            },
        );
        assert_eq!(r.delivery, PingDelivery::Undeliverable);
        assert_eq!(r.emit_failures, 119_012);
        assert_eq!(r.false_death_suppressed, 49);
        assert_eq!(r.fd_exhausted_errors, 8_267);
        assert_eq!(r.fd_starved_suppressed, 42);
    }

    #[test]
    fn the_report_publishes_the_fd_half_it_was_classified_from() {
        let r = super::classify_ping_delivery_report(
            PingDeliveryInputs {
                last_emit_ok_ms: NOW - 3_000,
                last_emit_fail_ms: 0,
                now_ms: NOW,
                fd: FdPressureInputs {
                    open: Some(1_000),
                    soft_limit: Some(1_024),
                    last_exhausted_ms: NOW - 11_000,
                },
            },
            PingCounters::default(),
        );
        assert_eq!(r.delivery, PingDelivery::Starved);
        assert_eq!(r.fd_pressure, FdPressure::Starved);
        assert_eq!(r.fd_open, Some(1_000));
        assert_eq!(r.fd_soft_limit, Some(1_024));
        assert_eq!(r.fd_headroom, Some(24));
        assert_eq!(r.last_fd_exhausted_age_ms, Some(11_000));
    }

    #[test]
    fn events_undelivered_can_never_corroborate_a_death_verdict() {
        // STRUCTURAL INVARIANT, and it is the reason the recovery gate is
        // built on ping deliverability rather than on the corroboration table
        // the 2026-09-01 plan's Phase A specified.
        //
        // `classify_native_ui` computes
        //   `events_undelivered = renderer_alive && events_stale && ping_asked`
        // and `renderer_alive` is `last_pong > 0 && !ui_stale(.., UI_DEAD_AFTER_MS)`,
        // which is exactly `!ui_dead`. So `events_undelivered` is FALSE at
        // every instant `ui_dead` is TRUE: the two are mutually exclusive by
        // construction, and a gate of the form
        // `recover = ui_dead && events_undelivered` would never recover at all.
        //
        // Off Windows that would have been total blindness — `probe_wedged` is
        // `None` there and `window_getter_unresponsive` is set only by
        // `/health`, never by the heartbeat — i.e. precisely the regression
        // `2026-08-01-runner-dead-webview-is-invisible-to-health` exists to
        // prevent. Pinned as a test so the table is not re-proposed from the
        // plan text.
        for pong_age_ms in [
            UI_DEAD_AFTER_MS + 1,
            UI_DEAD_AFTER_MS + 60_000,
            u64::MAX / 2,
        ] {
            for event_pong_age_ms in [0, UI_EVENT_DEAD_AFTER_MS + 1] {
                let v = classify_native_ui(NativeUiInputs {
                    probe_wedged: None,
                    window_getter_unresponsive: false,
                    last_pong: 1,
                    pong_age_ms,
                    last_event_pong: 1,
                    event_pong_age_ms,
                    // Pings sent and unanswered for the whole window: the
                    // "we asked" half holds, so only `renderer_alive` can
                    // keep `events_undelivered` false on these rows.
                    ping: ASKED,
                });
                assert!(
                    ui_stale(1, pong_age_ms, UI_DEAD_AFTER_MS),
                    "this row is supposed to be a death verdict"
                );
                assert!(
                    !v.events_undelivered,
                    "events_undelivered must be false whenever ui_dead is true \
                     (pong_age_ms={pong_age_ms}, event_pong_age_ms={event_pong_age_ms})"
                );
            }
        }
    }

    #[test]
    fn only_positive_evidence_suppresses_recovery() {
        // The heartbeat's gate is `!suppresses_recovery()`. Pin EVERY arm:
        // exactly the two that carry positive evidence the stale pong is about
        // the runner (send side failed / receive side starved) suppress, and
        // both evidence-free arms recover — so a future edit cannot quietly
        // add a silent arm. The array is checked for exhaustiveness by the
        // match below.
        for v in [
            PingDelivery::Corroborated,
            PingDelivery::Undeliverable,
            PingDelivery::Starved,
            PingDelivery::Unknown,
        ] {
            let expected = match v {
                PingDelivery::Undeliverable | PingDelivery::Starved => true,
                PingDelivery::Corroborated | PingDelivery::Unknown => false,
            };
            assert_eq!(
                v.suppresses_recovery(),
                expected,
                "{v:?} suppression must be {expected}"
            );
        }
    }

    // ── descriptor pressure (plan 2026-09-09 pong receive path) ────────────

    fn fd(open: Option<u64>, soft_limit: Option<u64>, last_exhausted_ms: u64) -> FdPressureInputs {
        FdPressureInputs {
            open,
            soft_limit,
            last_exhausted_ms,
        }
    }

    const IN_WINDOW: u64 = NOW - 11_000; // the merytshost 11 s spawn→recovery gap
    const OUT_OF_WINDOW: u64 = NOW - (UI_DEAD_AFTER_MS + 1);

    #[test]
    fn threshold_is_the_floor_or_five_percent_capped_at_a_quarter_of_the_limit() {
        assert_eq!(fd_starvation_threshold(0), 1);
        assert_eq!(fd_starvation_threshold(16), 4);
        assert_eq!(fd_starvation_threshold(64), 16);
        assert_eq!(fd_starvation_threshold(128), FD_STARVED_FLOOR);
        assert_eq!(fd_starvation_threshold(256), FD_STARVED_FLOOR);
        assert_eq!(fd_starvation_threshold(1_024), 51);
        assert_eq!(fd_starvation_threshold(65_536), 3_276);
    }

    /// A small soft limit must not make the headroom arm a permanent
    /// suppression: a process using well under its limit reads `Ample`, so a
    /// dead webview there still recovers.
    #[test]
    fn a_small_soft_limit_is_not_permanent_starvation() {
        for (open, limit) in [(8, 16), (20, 32), (33, 64), (60, 128)] {
            assert_eq!(
                classify_fd_pressure(fd(Some(open), Some(limit), 0), NOW),
                FdPressure::Ample,
                "open={open} limit={limit}"
            );
        }
        // …while a small limit that is genuinely nearly full still starves.
        assert_eq!(
            classify_fd_pressure(fd(Some(62), Some(64), 0), NOW),
            FdPressure::Starved
        );
    }

    /// The whole fd-pressure matrix, every UNKNOWN row included. Columns:
    /// open, soft_limit, last_exhausted_ms → expected.
    #[test]
    fn fd_pressure_classification_matrix() {
        let rows: &[(FdPressureInputs, FdPressure, &str)] = &[
            // Nothing measured, nothing observed.
            (
                FdPressureInputs::UNMEASURED,
                FdPressure::Unknown,
                "all unknown",
            ),
            // Only one side of the headroom measured → UNKNOWN, never Starved.
            (
                fd(Some(1_020), None, 0),
                FdPressure::Unknown,
                "limit unread",
            ),
            (
                fd(None, Some(1_024), 0),
                FdPressure::Unknown,
                "census unread",
            ),
            // An aged-out stamp is history; with no headroom it proves nothing.
            (
                fd(None, None, OUT_OF_WINDOW),
                FdPressure::Unknown,
                "stale stamp only",
            ),
            (
                fd(Some(1_020), None, OUT_OF_WINDOW),
                FdPressure::Unknown,
                "stale stamp + limit unread",
            ),
            // Measured headroom decides when no recent stamp.
            (
                fd(Some(100), Some(1_024), 0),
                FdPressure::Ample,
                "ample headroom",
            ),
            (
                fd(Some(100), Some(1_024), OUT_OF_WINDOW),
                FdPressure::Ample,
                "ample + stale stamp",
            ),
            (
                fd(Some(1_024 - 51), Some(1_024), 0),
                FdPressure::Ample,
                "exactly at threshold",
            ),
            (
                fd(Some(1_024 - 50), Some(1_024), 0),
                FdPressure::Starved,
                "one under threshold",
            ),
            (
                fd(Some(1_024), Some(1_024), 0),
                FdPressure::Starved,
                "at the limit",
            ),
            (
                fd(Some(2_000), Some(1_024), 0),
                FdPressure::Starved,
                "over a lowered limit",
            ),
            // A recent stamp is positive evidence on its own — including at
            // TOTAL exhaustion, where the census itself cannot run.
            (
                fd(None, None, IN_WINDOW),
                FdPressure::Starved,
                "stamp, census blind",
            ),
            (
                fd(Some(100), Some(1_024), IN_WINDOW),
                FdPressure::Starved,
                "stamp beats an instantaneous ample read",
            ),
            (
                fd(None, None, NOW - UI_DEAD_AFTER_MS),
                FdPressure::Starved,
                "stamp at the window edge",
            ),
            (
                fd(None, None, NOW),
                FdPressure::Starved,
                "stamp this instant",
            ),
        ];
        for (inputs, expected, label) in rows {
            assert_eq!(
                classify_fd_pressure(*inputs, NOW),
                *expected,
                "row `{label}`: {inputs:?}"
            );
        }
    }

    /// The composed verdict, every fd row crossed with every emit-record row.
    /// Asserts the property (does it suppress?) AND the label.
    #[test]
    fn ping_delivery_matrix_with_fd_pressure() {
        let starved = fd(None, None, IN_WINDOW);
        let ample = fd(Some(100), Some(1_024), 0);
        let unknown = FdPressureInputs::UNMEASURED;
        // (ok, fail) emit records: never / delivered / undeliverable now /
        // aged-out failure with no success.
        let never = (0, 0);
        let delivered = (NOW - 500, 0);
        let undeliverable = (NOW - 60_000, NOW - 1_000);
        let aged_no_success = (0, OUT_OF_WINDOW);

        let rows: &[((u64, u64), FdPressureInputs, PingDelivery)] = &[
            // Send side failed: Undeliverable keeps its meaning AND its
            // precedence, whatever the receive side reads.
            (undeliverable, starved, PingDelivery::Undeliverable),
            (undeliverable, ample, PingDelivery::Undeliverable),
            (undeliverable, unknown, PingDelivery::Undeliverable),
            // Ping delivered: the receive side decides.
            (delivered, starved, PingDelivery::Starved),
            (delivered, ample, PingDelivery::Corroborated),
            (delivered, unknown, PingDelivery::Corroborated),
            // No emit ever: positive fd evidence still stands on its own.
            (never, starved, PingDelivery::Starved),
            (never, ample, PingDelivery::Unknown),
            (never, unknown, PingDelivery::Unknown),
            // Aged-out failure with no success: unchanged from #1384 unless
            // the receive side is positively starved.
            (aged_no_success, starved, PingDelivery::Starved),
            (aged_no_success, ample, PingDelivery::Unknown),
            (aged_no_success, unknown, PingDelivery::Unknown),
        ];
        for ((ok, fail), fd_in, expected) in rows {
            let got = pd_fd(*ok, *fail, *fd_in);
            assert_eq!(got, *expected, "ok={ok} fail={fail} fd={fd_in:?}");
        }
    }

    #[test]
    fn unknown_fd_pressure_never_suppresses() {
        // `an-unknown-input-must-not-fire-a-detector`: every row in which the
        // fd side establishes nothing must behave exactly as it did before
        // this plan — suppress only if the SEND side is undeliverable.
        let unknown_rows = [
            FdPressureInputs::UNMEASURED,
            fd(Some(1_020), None, 0),
            fd(None, Some(1_024), 0),
            fd(None, None, OUT_OF_WINDOW),
        ];
        for fd_in in unknown_rows {
            assert_eq!(classify_fd_pressure(fd_in, NOW), FdPressure::Unknown);
            for (ok, fail) in [(0, 0), (NOW - 500, 0), (0, OUT_OF_WINDOW)] {
                let v = pd_fd(ok, fail, fd_in);
                assert!(
                    !v.suppresses_recovery(),
                    "UNKNOWN fd pressure suppressed recovery: ok={ok} fail={fail} fd={fd_in:?} → {v:?}"
                );
                // And the verdict is exactly the pre-plan one.
                assert_eq!(v, pd(ok, fail));
            }
        }
    }

    #[test]
    fn a_dead_webview_with_no_fd_pressure_still_recovers() {
        // THE 2026-08-01 NON-REGRESSION for the receive side, asserted
        // directly: a genuinely dead webview (ping emitted fine, no pong)
        // must recover whenever the fd side is AMPLE or UNKNOWN. Only
        // positive starvation evidence may withhold the recreate.
        for fd_in in [
            fd(Some(100), Some(1_024), 0),             // ample
            fd(Some(100), Some(1_024), OUT_OF_WINDOW), // ample, old stamp
            FdPressureInputs::UNMEASURED,              // Windows / no census
            fd(Some(1_020), None, 0),                  // unlimited / unread limit
            fd(None, None, OUT_OF_WINDOW),             // old stamp, census blind
        ] {
            let v = pd_fd(NOW - 500, 0, fd_in);
            assert_eq!(v, PingDelivery::Corroborated, "fd={fd_in:?}");
            assert!(!v.suppresses_recovery(), "fd={fd_in:?} must still recover");
        }
    }

    #[test]
    fn fd_starvation_suppresses_the_merytshost_shape() {
        // 2026-09-02, merytshost: zero failed emits (so #1384 read
        // `ping_delivered`), `Too many open files` 11 s before the recovery.
        let v = pd_fd(NOW - 3_000, 0, fd(None, None, IN_WINDOW));
        assert_eq!(v, PingDelivery::Starved);
        assert!(v.suppresses_recovery());
        // And by headroom alone, with no stamp at all.
        let v = pd_fd(NOW - 3_000, 0, fd(Some(1_020), Some(1_024), 0));
        assert_eq!(v, PingDelivery::Starved);
        assert!(v.suppresses_recovery());
    }

    #[test]
    fn fd_starvation_suppression_lapses_with_the_window() {
        // Self-limiting: once the last EMFILE ages out of the death window and
        // headroom is not measured low, the dead-UI verdict recovers again.
        let v = pd_fd(NOW - 500, 0, fd(None, None, OUT_OF_WINDOW));
        assert_eq!(v, PingDelivery::Corroborated);
        assert!(!v.suppresses_recovery());
    }

    // ── Phase 1 of plan 2026-09-19-runner-render-process-crash-recovery-is-a-
    //    no-op-and-popout-pongs-mask-it: renderer-alive pongs are MAIN-scoped ──

    fn wall_now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// The 2026-09-18 incident shape: the main renderer died, a pop-out kept
    /// answering every ping. The main stamp must age out to `ui_dead` exactly
    /// as if the pop-out did not exist.
    #[test]
    fn main_dead_while_a_popout_pongs_reads_ui_dead() {
        let now = wall_now_ms();
        let main_last = now - UI_DEAD_AFTER_MS - 1_000;
        let last_pong = std::sync::atomic::AtomicU64::new(main_last);
        for label in ["terminal-1", "terminal-2"] {
            let was_main = ingest_window_pong_at(&last_pong, Some(label), None, true, "main", now);
            assert!(!was_main, "a pop-out's pong is not main-window evidence");
        }
        assert_eq!(
            last_pong.load(std::sync::atomic::Ordering::Relaxed),
            main_last,
            "a pop-out pong must not advance the main renderer-alive stamp"
        );
        assert!(
            ui_dead_now(&last_pong),
            "main silent past UI_DEAD_AFTER_MS must read dead even with pop-outs ponging"
        );
    }

    /// Unlabeled pongs (an external `curl`, anything without `label`) are not
    /// main evidence either — the only sender left without a label is itself
    /// a masking source.
    #[test]
    fn unlabeled_pongs_only_do_not_keep_main_alive() {
        let now = wall_now_ms();
        let main_last = now - UI_DEAD_AFTER_MS - 5_000;
        let last_pong = std::sync::atomic::AtomicU64::new(main_last);
        for event in [false, true] {
            assert!(!ingest_window_pong_at(
                &last_pong, None, None, event, "main", now
            ));
        }
        assert_eq!(
            last_pong.load(std::sync::atomic::Ordering::Relaxed),
            main_last
        );
        assert!(ui_dead_now(&last_pong));

        // And from boot: an unlabeled pong never makes a runner "ready".
        let fresh = std::sync::atomic::AtomicU64::new(0);
        assert!(!ingest_window_pong_at(
            &fresh, None, None, false, "main", now
        ));
        assert_eq!(fresh.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// A main-labeled pong, of either provenance, is main evidence.
    #[test]
    fn main_labeled_pong_keeps_main_alive() {
        let now = wall_now_ms();
        for event in [false, true] {
            let last_pong = std::sync::atomic::AtomicU64::new(now - UI_DEAD_AFTER_MS - 1_000);
            assert!(ingest_window_pong_at(
                &last_pong,
                Some("main"),
                None,
                event,
                "main",
                now
            ));
            assert_eq!(last_pong.load(std::sync::atomic::Ordering::Relaxed), now);
            assert!(!ui_dead_now(&last_pong));
        }
        // The comparison is against the CONFIGURED main label, not the literal.
        let last_pong = std::sync::atomic::AtomicU64::new(0);
        assert!(!ingest_window_pong_at(
            &last_pong,
            Some("main"),
            None,
            false,
            "primary",
            now
        ));
        assert!(ingest_window_pong_at(
            &last_pong,
            Some("primary"),
            None,
            false,
            "primary",
            now
        ));
    }

    /// The event-loop clock stays PROCESS-WIDE: one tao loop serves every
    /// window, so a pop-out's event pong proves it pumps. With main dead and a
    /// pop-out alive the two verdicts must split — `ui_dead` true, the loop
    /// NOT wedged — which is the correct pairing, not a contradiction.
    #[test]
    fn popout_event_pong_keeps_the_loop_clock_fresh_while_main_is_dead() {
        let now = wall_now_ms();
        let main_last = now - UI_DEAD_AFTER_MS - 1_000;
        let last_pong = std::sync::atomic::AtomicU64::new(main_last);
        ingest_window_pong_at(&last_pong, Some("terminal-9"), None, true, "main", now);

        // The clock is process-global, so a sibling test may stamp it
        // concurrently — but only ever FORWARD, and that is a property of the
        // WRITER (`record_event_pong_at`'s `fetch_max`), not merely of the
        // instants its callers happen to pass. An unconditional `store` gave
        // this assertion no such guarantee: a sibling preempted between
        // sampling its instant and writing it would publish a stamp older
        // than this test's own ingest and fail here for no defect at all.
        // `>= now` is therefore the strongest assertion that cannot flake,
        // and unlike an age window it cannot be satisfied by a stamp that
        // predates this test's ingest: delete the event-clock stamp from
        // `ingest_window_pong_at` and this fails, which a "younger than 60s"
        // bound did not.
        assert!(
            last_event_pong() >= now,
            "a pop-out event pong stamps the loop clock (read {}, ingested at {now})",
            last_event_pong()
        );
        assert!(ui_dead_now(&last_pong), "main renderer is still dead");

        let v = classify_native_ui(NativeUiInputs {
            probe_wedged: None,
            window_getter_unresponsive: false,
            last_pong: main_last,
            pong_age_ms: now - main_last,
            last_event_pong: now,
            event_pong_age_ms: 0,
            ping: PingAsk::NONE,
        });
        assert_ne!(v.wedged, Some(true), "a pumping loop must not read wedged");
        assert!(!v.events_undelivered);
    }

    /// A safety-net (non-event) pop-out pong stamps NEITHER clock's main half
    /// and never the loop clock — it only lands in the diagnostic map.
    #[test]
    fn popout_safety_net_pong_is_diagnostic_only() {
        let now = wall_now_ms();
        let last_pong = std::sync::atomic::AtomicU64::new(7);
        let label = "terminal-diag-only-test";
        assert!(!ingest_window_pong_at(
            &last_pong,
            Some(label),
            None,
            false,
            "main",
            now
        ));
        assert_eq!(last_pong.load(std::sync::atomic::Ordering::Relaxed), 7);
        let row = window_pong_report(now)
            .into_iter()
            .find(|r| r.label == label)
            .expect("every pong lands in the per-window map");
        assert_eq!(row.last_pong, now);
        assert_eq!(row.age_ms, 0);
        assert!(!row.main);
    }

    #[test]
    fn unlabeled_pongs_are_reported_under_a_key_no_window_can_have() {
        let last_pong = std::sync::atomic::AtomicU64::new(0);
        let now = wall_now_ms();
        ingest_window_pong_at(&last_pong, None, None, false, "main", now);
        assert!(window_pong_report(now + 5)
            .iter()
            .any(|r| r.label == UNLABELED_PONG_KEY && !r.main));
    }

    #[test]
    fn window_pong_map_is_bounded_and_evicts_the_stalest() {
        let mut map = std::collections::BTreeMap::new();
        for i in 0..40u64 {
            insert_bounded(&mut map, &format!("w-{i:03}"), 1_000 + i, 32);
        }
        assert_eq!(map.len(), 32);
        assert!(map.contains_key("w-039"), "the newest row survives");
        assert!(
            !map.contains_key("w-000"),
            "the stalest row is the one evicted"
        );
        assert!(!map.contains_key("w-007"));
        assert!(map.contains_key("w-008"));
        // Re-stamping an existing window does not grow the map.
        insert_bounded(&mut map, "w-010", 5_000, 32);
        assert_eq!(map.len(), 32);
        assert_eq!(map["w-010"], 5_000);
    }

    #[test]
    fn pong_event_sender_reads_the_payload_in_both_serializations() {
        assert_eq!(
            pong_event_sender(r#"{"timestamp":1,"label":"main","doc":"n1"}"#),
            PongEventSender {
                label: Some("main".to_string()),
                document: Some("n1".to_string()),
            }
        );
        // Tauri 2.x double-serialization.
        assert_eq!(
            pong_event_sender(r#""{\"timestamp\":1,\"label\":\"terminal-3\",\"doc\":\"n2\"}""#),
            PongEventSender {
                label: Some("terminal-3".to_string()),
                document: Some("n2".to_string()),
            }
        );
        // The two halves are independent: a label without a nonce is a
        // labeled pong from an unidentified document.
        assert_eq!(
            pong_event_sender(r#"{"timestamp":1,"label":"main"}"#),
            PongEventSender {
                label: Some("main".to_string()),
                document: None,
            }
        );
        // The legacy payload shape, garbage, and non-string fields: nothing.
        for payload in [
            r#"{"timestamp":1}"#,
            "not json",
            r#"{"label":5,"doc":5}"#,
            "",
            r#""not json either""#,
        ] {
            assert_eq!(
                pong_event_sender(payload),
                PongEventSender::default(),
                "payload {payload:?}"
            );
        }
    }

    /// The document nonce is the evidence a rung's pong came from a NEW page
    /// rather than the one the rung was meant to replace. Every absence is
    /// refused rather than guessed — except "nothing was ponging before", the
    /// one case with no predecessor to be fooled by.
    #[test]
    fn document_identity_is_evidence_only_when_it_actually_changed() {
        assert!(document_identity_changed(Some("before"), Some("after")));
        assert!(
            !document_identity_changed(Some("same"), Some("same")),
            "the page the reload was meant to replace must not credit it"
        );
        assert!(
            !document_identity_changed(Some("before"), None),
            "an absent nonce is not evidence of a new document"
        );
        // Nothing was ponging an identified document before the rung, so there
        // is no predecessor to miscredit: the timestamp stands on its own.
        assert!(document_identity_changed(None, Some("after")));
        // …but an UNIDENTIFIED pong after an unidentified void proves nothing
        // at all — least of all that a NEW document exists. Both absences are
        // refused, like every other absence here.
        assert!(
            !document_identity_changed(None, None),
            "an unidentified pong after an unidentified void is not evidence"
        );
    }

    /// The `(None, None)` refusal above must not be able to deadlock a rung.
    /// Every pong the frontend sends carries `DOCUMENT_NONCE` on both legs, so
    /// a reloaded or rebuilt main window identifies itself the first time it
    /// pongs — which flips the pair to `(None, Some(_))` (or `(Some, Some)`)
    /// and lets the rung settle. Only the IPC-response paths ingest without a
    /// nonce, and those are fail-closed by design.
    #[test]
    fn a_rebuilt_window_always_identifies_itself_so_the_refusal_cannot_deadlock() {
        let slot = std::sync::Mutex::new(None);

        // Before the rung: nothing identified (a runner whose main window
        // never came up), and the nonce-less IPC-response path keeps it so.
        record_main_document_nonce_into(&slot, None);
        let before = slot.lock().unwrap().clone();
        assert_eq!(before, None);
        assert!(!document_identity_changed(
            before.as_deref(),
            slot.lock().unwrap().as_deref()
        ));

        // The rebuilt window's first pong carries its document.
        record_main_document_nonce_into(&slot, Some("fresh-bundle-load"));
        assert!(
            document_identity_changed(before.as_deref(), slot.lock().unwrap().as_deref()),
            "a rebuilt window's identified pong must settle the rung"
        );
    }

    /// The value semantics of the main-document store, on a LOCAL slot: an
    /// absent or empty nonce leaves the last known identity alone rather than
    /// erasing it, and a new one replaces it. Split out of the global test
    /// below for the same reason `insert_bounded` was — the process-global
    /// `MAIN_DOCUMENT_NONCE` is written by sibling tests concurrently, so
    /// exact-value assertions on it rest on an unwritten invariant.
    #[test]
    fn recording_a_document_nonce_refuses_every_absence() {
        let slot = std::sync::Mutex::new(None);
        let read = || slot.lock().unwrap().clone();

        record_main_document_nonce_into(&slot, None);
        assert_eq!(read(), None, "an absent nonce records nothing");
        record_main_document_nonce_into(&slot, Some(""));
        assert_eq!(read(), None, "an empty nonce records nothing");

        record_main_document_nonce_into(&slot, Some("doc-a"));
        assert_eq!(read().as_deref(), Some("doc-a"));

        // Neither absence may ERASE what is already known.
        record_main_document_nonce_into(&slot, None);
        record_main_document_nonce_into(&slot, Some(""));
        assert_eq!(read().as_deref(), Some("doc-a"));

        // Re-recording the same identity is a no-op, and a new one replaces.
        record_main_document_nonce_into(&slot, Some("doc-a"));
        assert_eq!(read().as_deref(), Some("doc-a"));
        record_main_document_nonce_into(&slot, Some("doc-d"));
        assert_eq!(read().as_deref(), Some("doc-d"));
    }

    /// Only a MAIN-window pong that CARRIES a nonce moves the main document
    /// identity: a pop-out has its own document, and an unidentified pong must
    /// not erase what is known.
    ///
    /// This is the SMOKE assertion — that `ingest_window_pong_at` is actually
    /// wired to the process-global store, and that the label scoping holds.
    /// The value semantics live on a local slot in
    /// `recording_a_document_nonce_refuses_every_absence`, because
    /// `MAIN_DOCUMENT_NONCE` is process-global and any exact-value assertion
    /// on it would otherwise rest on an unwritten "no sibling test ingests a
    /// main pong carrying a document" invariant. The nonces here are unique to
    /// this test so the wiring assertion says what it means even if that
    /// invariant is broken later.
    #[test]
    fn only_a_main_labeled_pong_records_the_main_document_nonce() {
        let now = wall_now_ms();
        let last_pong = std::sync::atomic::AtomicU64::new(0);
        let mine = "doc-main-label-scoping-test";

        ingest_window_pong_at(&last_pong, Some("m"), Some(mine), false, "m", now);
        assert_eq!(
            main_document_nonce().as_deref(),
            Some(mine),
            "a main-labeled pong carrying a nonce reaches the global store"
        );

        // A pop-out's document, and an unlabeled caller's: neither is main,
        // so neither may displace the main window's identity.
        ingest_window_pong_at(
            &last_pong,
            Some("t-1"),
            Some("doc-popout-never-main"),
            true,
            "m",
            now,
        );
        ingest_window_pong_at(
            &last_pong,
            None,
            Some("doc-unlabeled-never-main"),
            false,
            "m",
            now,
        );
        // A main pong with no nonce (a curl, or an IPC response) leaves the
        // last known identity alone rather than blanking it.
        ingest_window_pong_at(&last_pong, Some("m"), None, false, "m", now);
        ingest_window_pong_at(&last_pong, Some("m"), Some(""), false, "m", now);
        assert_eq!(main_document_nonce().as_deref(), Some(mine));
    }
}
