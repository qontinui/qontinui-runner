//! Debug-gated session-injection HTTP endpoints for manual UI testing.
//!
//! Phase 5.1 of the UI Bridge discoverability/effectiveness plan
//! (`qontinui-dev-notes/ui-bridge/docs/2026-05-03-ui-bridge-discoverability-effectiveness-plan.md`).
//!
//! ## What this is for
//!
//! `SessionCard` and the surrounding "Promote to Worktree" / "Commit Progress"
//! buttons only render for sessions live in this runner (location `on-screen`
//! or `hidden-here`, activity not exited). Producing such a session via the
//! real path requires spawning a Claude CLI child process — slow, environment-
//! dependent, and impractical for snapshot-driven UI tests that just want to
//! verify the buttons register.
//!
//! These endpoints let a test harness inject a fake session (no PID, no
//! threads, no PG row) so the UI can render the card. Verification is
//! "does the button register in the UI Bridge snapshot?" — clicking it
//! through to actual promotion is out of scope (and would 404 anyway because
//! there is no live `ClaudeSession` in the manager).
//!
//! ## Why a parallel `TestSession` instead of a fake `ClaudeSession`
//!
//! `ClaudeSession::spawn` runs the full CLI handshake (spawn process, init
//! request, wait for `Ready` state). Every field on the struct
//! (`Child` PID, mpsc channels, JoinHandles, atomic state tracker) assumes a
//! real subprocess. A constructor that bypasses all of that would be larger
//! and more invasive than the standalone struct here. The plan's caveat
//! ("If `ClaudeSession` is too coupled to a real PID, define a parallel
//! 'test session' type") applies — this is the parallel type.
//!
//! ## Cfg gating
//!
//! The entire module compiles only when `debug_assertions` is true OR the
//! explicit `test-fixtures` feature is set. Production release builds with
//! the feature off see no module, no routes, no extra compilation cost.
//! Wiring in `mcp_api.rs` and `mcp/mod.rs` mirrors the same gate. A CI step
//! (`seam-gate` in `.github/workflows/ci.yml`) plus in-module canary tests
//! (`module_cfg_gate_is_first_non_comment_line` &c.) assert all three cfg
//! anchors stay intact so this seam can never leak into a release binary.
//!
//! ============================================================================
//! ## CONSUMER CONTRACT — read this before writing an acceptance gate
//! ============================================================================
//!
//! This seam exists so a verification-loop agent can place a fake Claude
//! session into any of the Terminal-page StatusStrip's FIVE buckets through
//! the REAL production render path, then assert the strip renders correctly.
//! The mechanics below are load-bearing for a gate that must not flake.
//!
//! ### The five buckets and how each is reached
//!
//! A session's status is two axes (plan
//! `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
//! D2): `location` — where its process is — and `activity` — what it is doing.
//! The inject body names both, in the frontend's kebab-case vocabulary
//! (`sessionStatusModel.ts`).
//!
//! Every body below is COMPLETE and POSTs as-is. `task_run_id`, `name`,
//! `location` and `activity` are REQUIRED by [`InjectSessionRequest`] (no
//! `#[serde(default)]`), so an abbreviated body is not a body at all — it
//! fails to deserialize before any fixture logic runs, naming a missing field
//! rather than the doc that omitted it. Give each fake a distinct
//! `task_run_id`; the runner uses it as the session id too.
//!
//! | StatusStrip bucket | `activity` | mechanism | inject body |
//! |--------------------|------------|-----------|-------------|
//! | working            | `working`        | short-circuit (`injected_location` + `injected_activity`) | `{"task_run_id":"fx-working","name":"fx working","location":"hidden-here","activity":"working"}` |
//! | needs-input        | `needs-you`      | short-circuit | `{"task_run_id":"fx-needs-input","name":"fx needs input","location":"hidden-here","activity":"needs-you"}` |
//! | idle               | `idle-at-prompt` | short-circuit | `{"task_run_id":"fx-idle","name":"fx idle","location":"hidden-here","activity":"idle-at-prompt"}` |
//! | error              | `exited-error`   | **tab-backed**: a dead synthetic tab, exit_code != 0 | `{"task_run_id":"fx-error","name":"fx error","location":"hidden-here","activity":"exited-error","tab_backed":true}` |
//! | completed          | `exited`         | **tab-backed**: a dead synthetic tab, exit_code 0 | `{"task_run_id":"fx-completed","name":"fx completed","location":"hidden-here","activity":"exited","tab_backed":true}` |
//!
//! Two projection modes back these (see `project_test_session`):
//!   - **short-circuit** — the fake carries `injected_location` /
//!     `injected_activity` strings that `useSessionManager` uses INSTEAD of
//!     classifying. Any location × activity cell is reachable. No synthetic
//!     tab is emitted.
//!   - **tab-backed** — `exited` / `exited-error` / `unknown`: NO override;
//!     instead an `injected_tab` spec is emitted, from which the frontend
//!     (`syntheticTabs.ts`) derives a synthetic `TerminalTab` that flows through
//!     the SAME classifier the real PTY tabs use. `exited` / `exited-error` are
//!     a dead tab whose exit code the classifier reads; `unknown` is a live tab
//!     pre-aged past the 60s staleness sweep whose fake transcript has no
//!     digest — the production "no source could classify it" arm.
//!
//! Validation guards (enforced by `insert_session`):
//!   - `tab_backed:true` is ONLY valid for `exited` / `exited-error` /
//!     `unknown` (else 400) — no other activity has a tab-backed mechanism.
//!   - `tab_backed:true` REQUIRES `location:"hidden-here"` (else 400): a
//!     synthetic tab is in no zone, so the classifier computes `hidden-here`
//!     for it, and a body claiming otherwise would describe a card it cannot
//!     produce.
//!
//! ### Seed-then-POLL contract (do NOT single-read)
//!
//! After a seed call returns 200, the strip does NOT update synchronously.
//! Two async latencies stack before the rendered counts converge:
//!   1. The frontend must refetch `transcript_list_sessions`; only then does
//!      the seeded fake (and any derived synthetic tab) enter
//!      `useSessionManager`. Every mutating route here emits a
//!      `test-fixtures-injected-changed` Tauri event that
//!      `useTranscriptSessions` listens for and refetches on immediately —
//!      this is what makes seeding/clearing deterministic even when the
//!      runner window is hidden (its 30s auto-refresh poll is
//!      visibility-gated and never ticks in a backgrounded window).
//!   2. For a tab-backed `unknown` fake, the 60s **staleness sweep tick** must
//!      fire once more after the synthetic tab's pre-aged `lastOutput` seed is
//!      installed before the silent tab reads `Unknown`. The pre-age guarantees the
//!      tab is ALREADY past threshold, so this is one sweep tick (≤ ~2s in the
//!      test cadence), not a 60s wait — but it is NOT zero.
//!
//! Therefore an acceptance gate MUST POLL the rendered StatusStrip with a
//! ~5s budget (re-read every ~500ms until the expected counts appear), never
//! assert on a single read immediately after the seed POST. A single-read gate
//! will false-negative on the very first tick.
//!
//! ### `isMultiZone = sessionCount > 1` render gate
//!
//! The session-count pill AND the working/done/idle breakdown pill only render
//! when `sessionCount > 1` (`StatusStrip.tsx`: `const isMultiZone = sessionCount
//! > 1`). A scenario that seeds exactly ONE session shows NO count pill and NO
//! breakdown — the attention pills (needs-input / error / stuck-lock) still
//! render, but the ambient counts do not. To exercise the count/breakdown
//! surface, seed **≥ 2** sessions (e.g. `{working:1, idle:1}` → sessionCount 2).
//!
//! ### Teardown contract — TTL + clear-injected
//!
//! Two independent cleanup paths, so a gate can't leak fakes into a later run:
//!   - **Explicit**: `POST /ui-bridge/test/clear-injected` (or the alias
//!     `/clear-sessions`) drops EVERY injected fake immediately and returns the
//!     count cleared. `/seed-terminal-scenario` is itself clear-then-seed, so a
//!     fresh seed implicitly resets prior fakes. The derived synthetic tabs
//!     disappear automatically on the next `transcript_list_sessions` poll
//!     (they exist only as long as their session carries an `injected_tab`).
//!   - **TTL backstop**: any fake older than `SESSION_TTL` (10 min) is evicted
//!     lazily on the next registry read (`evict_expired`), so an abandoned
//!     test's leftover fakes can't pollute a later poll even if `clear-injected`
//!     is never called.
//!
//! A gate should still call `clear-injected` in teardown (don't rely on the TTL
//! backstop) and re-poll the strip to confirm the counts returned to baseline.
//!
//! ### Frontend inertness (Phase 3 / F1)
//!
//! Synthetic tabs never render a terminal pane (excluded structurally from the
//! rendering / zone / file-lock consumers — see `TerminalSessionContext.tsx`).
//! Additionally, session-level process-control ops (resume / promote / commit,
//! incl. Ctrl+Shift+J jump-to-frozen and bulk-resume) early-return a no-op with
//! a `[test-fixtures] ignoring <op> on synthetic tab <id>` warning when the
//! target is an injected fake (`isInjectedSession` in `syntheticTabs.ts`). So a
//! gate that clicks Promote/Commit/Resume on a seeded card observes a console
//! warn and NO backend call — that is the designed behavior, not a bug.
//!
//! ## History
//!
//! Phases 1+2 wired the merge: `transcript_list_sessions` now appends
//! `merge_with_injected(real, injected_test_sessions())`, and the frontend
//! derives synthetic tabs from the projected `injected_tab` spec. The earlier
//! "follow-up patch still needed" caveat is resolved.

#![cfg(any(debug_assertions, feature = "test-fixtures"))]

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::info;
use uuid::Uuid;

use super::types::ApiState;

pub mod pending_message_seam;
use pending_message_seam::{open_bound_terminal_handler, seed_pending_message_handler};

// =============================================================================
// Test session storage
// =============================================================================

/// The location axis accepted by `/test/inject-session` — where the session's
/// process is. Mirrors `SessionLocation` in
/// `qontinui-runner/src/components/terminal/sessionStatusModel.ts`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TestLocation {
    OnScreen,
    HiddenHere,
    OutsideRunner,
    OtherDevice,
    NotRunning,
    Unknown,
}

impl TestLocation {
    /// The frontend `SessionLocation` literal (`injected_location`).
    pub fn as_frontend_str(&self) -> &'static str {
        match self {
            Self::OnScreen => "on-screen",
            Self::HiddenHere => "hidden-here",
            Self::OutsideRunner => "outside-runner",
            Self::OtherDevice => "other-device",
            Self::NotRunning => "not-running",
            Self::Unknown => "unknown",
        }
    }
}

/// The activity axis accepted by `/test/inject-session` — what the session is
/// doing. Mirrors `SessionActivity` in `sessionStatusModel.ts`. Every value is
/// reachable on the short-circuit path; `Unknown`, `Exited` and `ExitedError`
/// are additionally reachable tab-backed, through the production classifier —
/// see `project_test_session`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TestActivity {
    NeedsYou,
    WaitingOnLock,
    Working,
    IdleAtPrompt,
    NoOutputMidTool,
    Finished,
    Exited,
    ExitedError,
    Unknown,
}

impl TestActivity {
    /// The frontend `SessionActivity` literal (`injected_activity`).
    pub fn as_frontend_str(&self) -> &'static str {
        match self {
            Self::NeedsYou => "needs-you",
            Self::WaitingOnLock => "waiting-on-lock",
            Self::Working => "working",
            Self::IdleAtPrompt => "idle-at-prompt",
            Self::NoOutputMidTool => "no-output-mid-tool",
            Self::Finished => "finished",
            Self::Exited => "exited",
            Self::ExitedError => "exited-error",
            Self::Unknown => "unknown",
        }
    }

    /// Whether this activity has a tab-backed mechanism (a synthetic tab the
    /// real classifier reads) — see `project_test_session`.
    pub fn has_tab_backed_mechanism(&self) -> bool {
        matches!(self, Self::Unknown | Self::Exited | Self::ExitedError)
    }
}

/// Worktree metadata payload accepted on the inject body. Matches the shape
/// of `claude_session::session::WorktreeInfo` for downstream callers that
/// want to mirror a promoted session — but the fields are independent so
/// the test never has to stand up a real worktree on disk.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TestWorktreeInfo {
    pub id: String,
    pub path: String,
    pub branch: String,
}

/// Fake-session record. Stored in the in-process registry under
/// `task_run_id` (which equals `session_id` for live PTY sessions in this
/// runner — see the `tabSessionMap` lookup in `useSessionManager.ts`).
///
/// The fields are a flat superset of what `UnifiedSession` consumes plus
/// the bare-minimum metadata the Promote/Commit handlers would receive on a
/// real call. No `Arc`, no threads, no PID — that is the point.
#[derive(Debug, Clone, Serialize)]
pub struct TestSession {
    pub task_run_id: String,
    pub session_id: String,
    pub name: String,
    pub location: TestLocation,
    pub activity: TestActivity,
    pub worktree: Option<TestWorktreeInfo>,
    /// ISO 8601 timestamp written at injection time. Drives the
    /// `lastModified` / `startedAt` columns that `SessionCard` formats via
    /// `formatTimeAgo`.
    pub injected_at: String,
    /// Synthetic project path the fake should masquerade as living under.
    /// Defaults to `"<test-fixture>"` so the frontend's project-label
    /// extractor produces a stable, recognizable string. Tests that care
    /// about per-project grouping can pass a real workspace path.
    pub project_path: String,
    /// Synthetic config dir for the fake. Defaults to
    /// `"C:\\claude\\.claude-test-fixture"` so `extractAccountLabel` in
    /// `useSessionManager.ts` produces the obvious label `test-fixture`.
    pub config_dir: String,
    /// When true the fake is projected WITHOUT the `injected_location` /
    /// `injected_activity` overrides so the frontend classifies it for real;
    /// the projection instead emits an `injected_tab` spec from which the
    /// frontend derives a synthetic `TerminalTab`. This is how `exited` /
    /// `exited-error` (dead-tab exit code) and `unknown` (a pre-aged silent
    /// tab with no digest) are reached through production code.
    pub tab_backed: bool,
    /// Pre-age, in milliseconds, for the synthetic tab's `lastOutput`. Only
    /// meaningful for a tab-backed `unknown` fake — the frontend seeds
    /// `lastOutputTimeRef[tabId] = now - quiet_ms` so the existing 60s
    /// staleness sweep marks the tab silent.
    pub quiet_ms: Option<u64>,
}

/// Default pre-age (ms) for a tab-backed `unknown` fake's synthetic tab. The
/// staleness sweep marks a tab stale at `> 60000`ms of quiet, so the default
/// (and the floor enforced in `project_test_session`) is just over 60s.
const SILENT_TAB_DEFAULT_QUIET_MS: u64 = 61_000;

/// Synthetic-tab spec emitted on the wire when a fake is `tab_backed`.
///
/// Re-exported from `crate::terminal::transcript` (defined there because the
/// `TranscriptSession.injected_tab` field type must resolve in release builds
/// without the cfg-gated `test-fixtures` feature). The frontend
/// (`syntheticTabs.ts`) turns this into a minimal `TerminalTab` that flows
/// through the REAL `useSessionManager` tab-correlation path:
///
/// - `is_alive: true` + `quiet_ms` → the staleness sweep marks the synthetic
///   tab silent; with no transcript digest the classifier reads `unknown`.
/// - `is_alive: false` + `exit_code` → the classifier reads `exited` (exit 0)
///   or `exited-error` (exit != 0).
pub use crate::terminal::transcript::InjectedTabSpec;

/// Project a `TestSession` into the on-the-wire `TranscriptSession` shape
/// that `transcript_list_sessions` returns to the frontend.
///
/// The frontend filters out transcripts with `message_count == 0` (the
/// `message_count > 0` filter in `useSessionManager.ts`), so we hand back `1`
/// to ensure the fake renders.
///
/// Two projection modes:
///
/// - **non-tab-backed** (`tab_backed == false`): set `injected_location` /
///   `injected_activity` to the kebab strings. `useSessionManager` uses them
///   instead of classifying, so any location × activity cell is reachable.
/// - **tab-backed** (`tab_backed == true`): leave both overrides `None` so the
///   frontend classifies for real, and emit an `injected_tab` spec from which
///   it derives a synthetic tab: dead with an exit code for `exited` /
///   `exited-error`, live and pre-aged silent for `unknown`.
pub fn project_test_session(
    session: &TestSession,
) -> crate::terminal::transcript::TranscriptSession {
    let (injected_location, injected_activity, injected_tab) = if session.tab_backed {
        let spec = match session.activity {
            TestActivity::ExitedError => InjectedTabSpec {
                is_alive: false,
                exit_code: Some(1),
                quiet_ms: None,
            },
            TestActivity::Exited => InjectedTabSpec {
                is_alive: false,
                exit_code: Some(0),
                quiet_ms: None,
            },
            // `unknown`, and — unreachable, the handler rejects them first —
            // every activity without a tab-backed mechanism: a live silent
            // tab, kept total without an unreachable!() panic on the wire path.
            _ => InjectedTabSpec {
                is_alive: true,
                exit_code: None,
                quiet_ms: Some(
                    session
                        .quiet_ms
                        .unwrap_or(SILENT_TAB_DEFAULT_QUIET_MS)
                        .max(SILENT_TAB_DEFAULT_QUIET_MS),
                ),
            },
        };
        (None, None, Some(spec))
    } else {
        (
            Some(session.location.as_frontend_str().to_string()),
            Some(session.activity.as_frontend_str().to_string()),
            None,
        )
    };

    crate::terminal::transcript::TranscriptSession {
        session_id: session.session_id.clone(),
        project_path: session.project_path.clone(),
        config_dir: session.config_dir.clone(),
        // `> 0` so the frontend's `message_count > 0` filter doesn't drop the
        // fake.
        message_count: 1,
        last_modified: session.injected_at.clone(),
        started_at: Some(session.injected_at.clone()),
        first_message_preview: Some(session.name.clone()),
        has_plans: false,
        display_name: session.name.clone(),
        injected_location,
        injected_activity,
        injected_tab,
        resume_name: None,
    }
}

/// Merge real and injected sessions for the transcript list response.
///
/// Real sessions stay first (preserving the existing recency sort done
/// upstream by `collect_all_sessions`). Fakes are appended in registry
/// iteration order — they're a debug affordance, not real data, so giving
/// them a deterministic but boring position keeps the UI predictable.
///
/// Extracted as a standalone function so the projection can be unit-tested
/// without standing up the full Tauri command + filesystem scan.
pub fn merge_with_injected(
    mut real_sessions: Vec<crate::terminal::transcript::TranscriptSession>,
    injected: Vec<TestSession>,
) -> Vec<crate::terminal::transcript::TranscriptSession> {
    real_sessions.reserve(injected.len());
    for fake in &injected {
        real_sessions.push(project_test_session(fake));
    }
    real_sessions
}

/// Process-wide registry of injected test sessions, keyed by `task_run_id`.
///
/// `OnceLock` for lazy init; the inner `Mutex<HashMap>` is fine — write
/// volume is bounded by manual test runs, and there is no real-time path
/// reading this. Real `ClaudeSession`s live in `SessionManager` and are
/// untouched by this store.
fn registry() -> &'static Mutex<HashMap<String, TestSession>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, TestSession>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// TTL for an injected fake before lazy eviction removes it. Manual UI test
/// runs are short-lived; a 10-minute ceiling means a forgotten injection from
/// an abandoned test can't linger and pollute a later poll, while still being
/// generous enough that a human poking at the UI by hand never races it.
const SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Evict entries older than `SESSION_TTL` from an already-locked registry map.
///
/// Lazy eviction on access (called from every public read/write) instead of a
/// background sweep thread: this is a debug-only module, and spawning a tokio
/// task (or std thread) purely to GC a handful of manual-test fakes would add
/// a long-lived runtime fixture to a cfg-gated test seam for no real benefit.
/// Bounded write volume means the linear scan here is trivially cheap, and
/// "evict on touch" guarantees a stale entry is gone before anyone observes it
/// (the only observers are the same read/write paths that run this first).
///
/// An entry whose `injected_at` fails to parse as RFC3339 is treated as
/// non-expirable (kept) rather than silently dropped — every insert path here
/// stamps a valid RFC3339 string, so an unparseable value would signal a bug
/// we'd rather surface as a lingering entry than mask via eviction.
fn evict_expired(map: &mut HashMap<String, TestSession>) {
    let now = chrono::Utc::now();
    map.retain(
        |_, session| match chrono::DateTime::parse_from_rfc3339(&session.injected_at) {
            Ok(injected) => {
                let age = now.signed_duration_since(injected.with_timezone(&chrono::Utc));
                match age.to_std() {
                    // Positive age within TTL → keep.
                    Ok(elapsed) => elapsed < SESSION_TTL,
                    // Negative age (clock skew / future timestamp) → keep; it's
                    // not stale yet by any reasonable reading.
                    Err(_) => true,
                }
            }
            Err(_) => true,
        },
    );
}

/// Read-only snapshot of every currently-injected fake.
///
/// Public so a future patch can merge these into `transcript_list_sessions`
/// (or surface them through a parallel command) without re-importing the
/// internal `Mutex`. Returns an empty `Vec` when the registry hasn't been
/// touched yet.
///
/// Evicts TTL-expired entries first so a stale fake can never appear in the
/// merged transcript list.
pub fn injected_test_sessions() -> Vec<TestSession> {
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    evict_expired(&mut guard);
    guard.values().cloned().collect()
}

/// AppHandle captured at router-merge time (`mcp_api::create_router`) so the
/// mutating endpoints can emit `test-fixtures-injected-changed`.
///
/// `useTranscriptSessions` listens for that event and refetches immediately —
/// its 30s auto-refresh poll is visibility-gated (a hidden/backgrounded
/// window never ticks), so without the event a seeded or cleared scenario
/// would stay invisible to an acceptance driver until the window regains
/// focus. Unit tests never call `set_app_handle`, so the emit is a no-op
/// there by construction.
fn app_handle_slot() -> &'static OnceLock<tauri::AppHandle> {
    static APP_HANDLE: OnceLock<tauri::AppHandle> = OnceLock::new();
    &APP_HANDLE
}

/// Capture the AppHandle for change-event emission. Idempotent — only the
/// first call wins (create_router runs once per process).
pub fn set_app_handle(handle: tauri::AppHandle) {
    let _ = app_handle_slot().set(handle);
}

/// Best-effort `test-fixtures-injected-changed` emit after a registry
/// mutation. Never fails the request — the event is a freshness hint, not
/// part of the route contract.
fn emit_injected_changed(action: &str, count: usize) {
    if let Some(handle) = app_handle_slot().get() {
        use tauri::Emitter;
        let _ = handle.emit(
            "test-fixtures-injected-changed",
            serde_json::json!({ "action": action, "count": count }),
        );
    }
}

// =============================================================================
// Injected ERROR EVENTS  (/ui-bridge/test/inject-errors, /seed-error-scenario)
// =============================================================================
//
// ## Why this seam exists
//
// The Error Monitor surface was UNOBSERVABLE to a manual test. Three separate
// iterations failed to verify a defect on `/error-monitor` because there was no
// honest way to put a row in front of it:
//
//   * nothing in `src-tauri/src/` inserted into `error_events` at all, so no
//     runner action could produce one;
//   * the store is a SHARED PostgreSQL instance, so writing to it directly
//     would corrupt every other agent's and the operator's view of the same
//     table — correctly refused;
//   * the only other lever was mutating the GLOBAL log-source settings, which
//     is shared machine state — also correctly refused.
//
// So the seam injects an in-process overlay instead. It touches no database and
// no shared settings: the rows live in this process's memory, are merged into
// the two read commands the page uses, and vanish with `clear-injected` or with
// the process.
//
// ## Contract
//
//   POST /ui-bridge/test/inject-errors
//        { "errors": [ { ...ErrorSpec... }, ... ] }
//        -> { success, injected, ids }
//        ADDITIVE. Appends to whatever is already injected.
//
//   POST /ui-bridge/test/seed-error-scenario
//        { "new": 2, "recurring": 1, "acknowledged": 0, "resolved": 0, "critical": 0 }
//     or { "errors": [ ... ] }                       (mutually exclusive; 400 on both)
//        -> { success, cleared_count, seeded, ids }
//        CLEAR-THEN-SEED, exactly like `seed-terminal-scenario`.
//
//   POST /ui-bridge/test/clear-injected     (the EXISTING route — not a new one)
//        also drops every injected error.
//
// ## Merge points
//
// `error_monitor::commands::query_error_events` and `::get_error_summary`, via
// the same cfg-gated shadowing rebind `transcript_list_sessions` uses for
// injected sessions. Injected rows are APPENDED to the real ones and are
// filtered by the caller's `ErrorQuery` exactly as a real row would be, so a
// filter that excludes them is honest rather than special-cased.
//
// Ids are negative (`-1`, `-2`, …). Real `error_events.id` values come from a
// positive-only `bigserial`, so an injected row can never be confused for a
// stored one, and a caller that tries to `update_error_status` an injected id
// gets a clean PG miss instead of mutating an unrelated real row.

use crate::error_monitor::types::{
    ErrorLocation, ErrorSeverity, ErrorStatus, ErrorSummary, StoredErrorEvent,
};

/// Process-wide overlay of injected error events.
///
/// Same shape as [`registry`]: function-local `OnceLock<Mutex<..>>`, accessed
/// poison-tolerantly. A `Vec` rather than a map — errors have no caller-supplied
/// stable key, and ordering is part of what the page renders.
fn error_registry() -> &'static Mutex<Vec<StoredErrorEvent>> {
    static ERRORS: OnceLock<Mutex<Vec<StoredErrorEvent>>> = OnceLock::new();
    ERRORS.get_or_init(|| Mutex::new(Vec::new()))
}

/// One injected error. Every field is optional except `message`, so the
/// smallest useful body is `{"errors":[{"message":"boom"}]}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InjectErrorRequest {
    pub message: String,
    /// `"critical"` | `"error"` | `"warning"` | `"info"`. Defaults to `error`.
    #[serde(default)]
    pub severity: Option<String>,
    /// `"new"` | `"recurring"` | `"acknowledged"` | `"in_progress"` |
    /// `"resolved"` | `"ignored"` | `"promoted"`. Defaults to `new`.
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub log_source_name: Option<String>,
    #[serde(default)]
    pub error_type: Option<String>,
    #[serde(default)]
    pub stack_trace: Option<String>,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub line_number: Option<u32>,
    #[serde(default)]
    pub task_run_id: Option<String>,
    /// Occurrences. A `recurring` fake defaults to 3 so the page's
    /// occurrence-count column has something to render.
    #[serde(default)]
    pub occurrence_count: Option<u32>,
    /// Group two or more injects into ONE error the way the real pipeline
    /// does (manual-test-loop iteration 23, item 3).
    ///
    /// THE GAP this closes: the seam forced `signature_hash =
    /// "injected-<id>"`, and ids are unique by construction, so two injected
    /// errors could never share a signature. Occurrence-bump and the
    /// `new -> recurring` promotion — the two behaviours the Error Monitor's
    /// dedup is FOR — were therefore unreachable through the fixture, and
    /// iteration 22 had to fall back to driving the real log-ingest path to
    /// exercise them. A seam that cannot express the state under test is not
    /// a seam.
    ///
    /// Supplying the same value twice bumps the FIRST row's
    /// `occurrence_count` and promotes `new -> recurring` instead of
    /// appending a second row. Omit it and the historical
    /// one-row-per-inject behaviour is unchanged.
    #[serde(default)]
    pub signature_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InjectErrorsResponse {
    pub success: bool,
    /// Rows CREATED. Without a `signatureHash` this equals the request count,
    /// as it always has.
    pub injected: usize,
    /// Requests that bumped an existing row's occurrence count instead of
    /// creating one (iteration 23, item 3). Always 0 for un-keyed injects, so
    /// no existing caller sees a change.
    pub bumped: usize,
    /// One id per REQUEST, in order — a bumped request yields the id of the
    /// row it bumped.
    pub ids: Vec<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ErrorScenarioCounts {
    #[serde(default)]
    pub new: u32,
    #[serde(default)]
    pub recurring: u32,
    #[serde(default)]
    pub acknowledged: u32,
    #[serde(default)]
    pub resolved: u32,
    #[serde(default)]
    pub critical: u32,
}

impl ErrorScenarioCounts {
    fn is_empty(&self) -> bool {
        self.new == 0
            && self.recurring == 0
            && self.acknowledged == 0
            && self.resolved == 0
            && self.critical == 0
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SeedErrorScenarioRequest {
    #[serde(default, flatten)]
    pub counts: ErrorScenarioCounts,
    #[serde(default)]
    pub errors: Option<Vec<InjectErrorRequest>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SeedErrorScenarioResponse {
    pub success: bool,
    pub cleared_count: usize,
    pub seeded: usize,
    pub ids: Vec<i64>,
}

/// Build the request list for a counts-based error scenario. Deterministic
/// messages (`Scenario <bucket> <n>`) so a test can assert exact membership.
fn error_requests_from_counts(counts: &ErrorScenarioCounts) -> Vec<InjectErrorRequest> {
    let mut reqs = Vec::new();
    let mut push = |bucket: &str, n: u32, severity: &str, status: &str, occurrences: u32| {
        for i in 1..=n {
            reqs.push(InjectErrorRequest {
                message: format!("Scenario {bucket} {i}"),
                severity: Some(severity.to_string()),
                status: Some(status.to_string()),
                log_source_name: Some("scenario".to_string()),
                error_type: Some(format!("Scenario{}Error", bucket.to_uppercase())),
                stack_trace: None,
                file_path: Some(format!("src/scenario/{bucket}.rs")),
                line_number: Some(i),
                task_run_id: None,
                occurrence_count: Some(occurrences),
                signature_hash: None,
            });
        }
    };
    push("new", counts.new, "error", "new", 1);
    push("recurring", counts.recurring, "error", "recurring", 3);
    push(
        "acknowledged",
        counts.acknowledged,
        "warning",
        "acknowledged",
        1,
    );
    push("resolved", counts.resolved, "error", "resolved", 1);
    push("critical", counts.critical, "critical", "new", 1);
    reqs
}

/// Project one request into a full `StoredErrorEvent`.
///
/// `id` is caller-supplied and NEGATIVE (see the module note above).
fn project_injected_error(req: &InjectErrorRequest, id: i64, now: &str) -> StoredErrorEvent {
    let severity = req
        .severity
        .as_deref()
        .and_then(ErrorSeverity::from_str)
        .unwrap_or(ErrorSeverity::Error);
    let status = match req.status.as_deref() {
        Some("recurring") => ErrorStatus::Recurring,
        Some("acknowledged") => ErrorStatus::Acknowledged,
        Some("in_progress") => ErrorStatus::InProgress,
        Some("resolved") => ErrorStatus::Resolved,
        Some("ignored") => ErrorStatus::Ignored,
        Some("promoted") => ErrorStatus::Promoted,
        _ => ErrorStatus::New,
    };
    StoredErrorEvent {
        id,
        log_source_id: None,
        log_source_name: req
            .log_source_name
            .clone()
            .unwrap_or_else(|| "injected".to_string()),
        task_run_id: req.task_run_id.clone(),
        workflow_name: None,
        workflow_step_id: None,
        log_timestamp: Some(now.to_string()),
        captured_at: now.to_string(),
        severity,
        error_type: req.error_type.clone(),
        error_code: None,
        message: req.message.clone(),
        stack_trace: req.stack_trace.clone(),
        context_lines: None,
        raw_entry: Some(req.message.clone()),
        location: req.file_path.as_ref().map(|fp| ErrorLocation {
            file_path: fp.clone(),
            line_number: req.line_number,
            column_number: None,
            function_name: None,
        }),
        // Caller-supplied when present — that is the whole point of the
        // field. The synthetic per-id fallback keeps every un-keyed inject
        // distinct, exactly as before.
        signature_hash: req
            .signature_hash
            .clone()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or_else(|| format!("injected-{}", id.unsigned_abs())),
        occurrence_count: req.occurrence_count.unwrap_or(1),
        first_seen_at: now.to_string(),
        last_seen_at: now.to_string(),
        status,
        finding_id: None,
        resolved_by_task_run_id: None,
        resolution_notes: None,
        trace_id: None,
        acknowledged_at: None,
        resolved_at: None,
    }
}

/// Outcome of one `insert_errors` call.
///
/// `ids` stays 1:1 with the requests — a request that BUMPED an existing row
/// yields that row's id, so a caller can always address what its request
/// affected. `bumped` is what distinguishes "two rows" from "one row seen
/// twice"; without it `injected: 2` would be a lie about a single-row
/// registry.
struct InsertOutcome {
    ids: Vec<i64>,
    created: usize,
    bumped: usize,
}

/// Core insert path shared by both error routes.
///
/// Appends, EXCEPT when a request carries a `signatureHash` already present in
/// the overlay: then it bumps that row the way the real ingest pipeline does
/// (iteration 23, item 3) — occurrence count up, `last_seen_at` forward, and
/// `new -> recurring`. `first_seen_at` is deliberately left alone: it is when
/// the error was FIRST seen, and moving it would erase the very interval a
/// recurrence report is about.
fn insert_errors_detailed(reqs: &[InjectErrorRequest]) -> InsertOutcome {
    let now = chrono::Utc::now().to_rfc3339();
    let mut guard = error_registry().lock().unwrap_or_else(|p| p.into_inner());
    let mut ids = Vec::with_capacity(reqs.len());
    let mut created = 0usize;
    let mut bumped = 0usize;
    for req in reqs {
        let signature = req
            .signature_hash
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty());
        // The INDEX, not an `Option<&mut _>`: holding a mutable borrow of
        // `guard` across the `guard.push` below is NLL problem case 3 and does
        // not compile.
        let existing = signature.and_then(|sig| guard.iter().position(|e| e.signature_hash == sig));
        if let Some(idx) = existing {
            let row = &mut guard[idx];
            // Matches `error_monitor`'s dedup: another sighting of a known
            // signature is an OCCURRENCE, not a new error.
            row.occurrence_count = row
                .occurrence_count
                .saturating_add(req.occurrence_count.unwrap_or(1));
            row.last_seen_at = now.clone();
            row.log_timestamp = Some(now.clone());
            // Promotion is one-way and only out of `new`. An acknowledged or
            // resolved row that recurs keeps its human-set status — silently
            // reverting it would undo an operator's decision.
            if row.status == ErrorStatus::New {
                row.status = ErrorStatus::Recurring;
            }
            ids.push(row.id);
            bumped += 1;
            continue;
        }
        // Ids continue DOWNWARD from the current length, so ids are unique
        // among the CURRENTLY injected set. They restart at -1 after a
        // `clear-injected`, which is intended: the cleared rows no longer
        // exist, and nothing persists an injected id.
        let id = -((guard.len() + 1) as i64);
        guard.push(project_injected_error(req, id, &now));
        ids.push(id);
        created += 1;
    }
    InsertOutcome {
        ids,
        created,
        bumped,
    }
}

/// Id-only form, for callers that do not care how the rows got there.
fn insert_errors(reqs: &[InjectErrorRequest]) -> Vec<i64> {
    insert_errors_detailed(reqs).ids
}

/// Drop every injected error. Shared by `/clear-injected` and the seeder.
fn clear_all_errors() -> usize {
    let mut guard = error_registry().lock().unwrap_or_else(|p| p.into_inner());
    let n = guard.len();
    guard.clear();
    info!(
        "test_fixtures: cleared {} injected error event(s); the error_events table untouched",
        n,
    );
    n
}

/// Read-only snapshot of the injected errors, for the merge points.
pub fn injected_error_events() -> Vec<StoredErrorEvent> {
    error_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// Append injected errors to a real result set, applying the caller's own
/// filters so an injected row is never MORE visible than a real one would be.
///
/// Appended, never substituted: a fixture that hid real rows would make the
/// page lie about the machine's actual state.
pub fn merge_with_injected_errors(
    mut real: Vec<StoredErrorEvent>,
    query: &crate::error_monitor::types::ErrorQuery,
) -> Vec<StoredErrorEvent> {
    let injected = injected_error_events();
    real.reserve(injected.len());
    for e in injected {
        if let Some(ref tid) = query.task_run_id {
            if e.task_run_id.as_deref() != Some(tid.as_str()) {
                continue;
            }
        }
        if let Some(ref src) = query.log_source_name {
            if &e.log_source_name != src {
                continue;
            }
        }
        if let Some(ref statuses) = query.status {
            if !statuses.is_empty() && !statuses.contains(&e.status) {
                continue;
            }
        }
        if let Some(ref severities) = query.severity {
            if !severities.is_empty() && !severities.contains(&e.severity) {
                continue;
            }
        }
        if let Some(ref et) = query.error_type {
            if e.error_type.as_deref() != Some(et.as_str()) {
                continue;
            }
        }
        real.push(e);
    }
    // Honour `limit` too. The contract above says an injected row is filtered
    // "exactly as a real row would be"; without this a `limit: 50` call could
    // return 53 and a driver asserting on page size would see the seam, not the
    // page.
    if let Some(limit) = query.limit {
        real.truncate(limit as usize);
    }
    real
}

/// Fold the injected errors into a real summary so the page's counters agree
/// with its list. A summary that ignored them would show "0 errors" above a
/// list of three.
pub fn merge_with_injected_summary(mut summary: ErrorSummary) -> ErrorSummary {
    for e in injected_error_events() {
        summary.total += 1;
        let unresolved = matches!(
            e.status,
            ErrorStatus::New
                | ErrorStatus::Recurring
                | ErrorStatus::Acknowledged
                | ErrorStatus::InProgress
                | ErrorStatus::Promoted
        );
        if unresolved {
            summary.unresolved_count += 1;
        }
        // The severity counters are UNRESOLVED-scoped in the real summary
        // (`COUNT(*) FILTER (WHERE severity = ... AND status IN (...))`), so the
        // overlay has to scope them the same way or an injected resolved row
        // would inflate a counter the page reads as "still broken".
        if unresolved {
            match e.severity {
                ErrorSeverity::Critical => summary.critical_count += 1,
                ErrorSeverity::Error => summary.error_count += 1,
                ErrorSeverity::Warning => summary.warning_count += 1,
                ErrorSeverity::Info => {}
            }
        }
        if matches!(e.status, ErrorStatus::New) {
            summary.new_count += 1;
        }
        *summary
            .by_source
            .entry(e.log_source_name.clone())
            .or_insert(0) += 1;
        if let Some(ref et) = e.error_type {
            *summary.by_error_type.entry(et.clone()).or_insert(0) += 1;
        }
        *summary
            .by_status
            .entry(e.status.as_str().to_string())
            .or_insert(0) += 1;
    }
    summary.has_actionable_errors =
        summary.has_actionable_errors || summary.critical_count > 0 || summary.error_count > 0;
    summary
}

async fn inject_errors_handler(
    Json(req): Json<InjectErrorsRequestBody>,
) -> Result<Json<InjectErrorsResponse>, (StatusCode, Json<InjectSessionError>)> {
    if req.errors.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(InjectSessionError {
                success: false,
                error: "inject-errors body must contain at least one error".to_string(),
            }),
        ));
    }
    for e in &req.errors {
        if e.message.trim().is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(InjectSessionError {
                    success: false,
                    error: "each error needs a non-empty message".to_string(),
                }),
            ));
        }
    }
    let outcome = insert_errors_detailed(&req.errors);
    info!(
        "test_fixtures: injected {} error event(s), bumped {} existing signature(s)",
        outcome.created, outcome.bumped
    );
    emit_injected_changed("inject-errors", outcome.ids.len());
    Ok(Json(InjectErrorsResponse {
        success: true,
        injected: outcome.created,
        bumped: outcome.bumped,
        ids: outcome.ids,
    }))
}

#[derive(Debug, Clone, Deserialize)]
pub struct InjectErrorsRequestBody {
    pub errors: Vec<InjectErrorRequest>,
}

async fn seed_error_scenario_handler(
    Json(req): Json<SeedErrorScenarioRequest>,
) -> Result<Json<SeedErrorScenarioResponse>, (StatusCode, Json<InjectSessionError>)> {
    let has_counts = !req.counts.is_empty();
    let has_errors = req.errors.as_ref().is_some_and(|e| !e.is_empty());

    if has_counts && has_errors {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(InjectSessionError {
                success: false,
                error: "supply either per-bucket counts OR an explicit `errors` list, not both"
                    .to_string(),
            }),
        ));
    }

    let requests = if has_errors {
        req.errors.unwrap_or_default()
    } else {
        error_requests_from_counts(&req.counts)
    };

    // Clear-then-seed by contract, mirroring `seed-terminal-scenario`.
    let cleared_count = clear_all_errors();
    let ids = insert_errors(&requests);

    info!(
        "test_fixtures: seeded error scenario cleared={} seeded={}",
        cleared_count,
        ids.len(),
    );
    emit_injected_changed("seed-errors", ids.len());

    Ok(Json(SeedErrorScenarioResponse {
        success: true,
        cleared_count,
        seeded: ids.len(),
        ids,
    }))
}

/// Core insert path shared by `inject_session_handler` and the
/// scenario-seeder. Validates the request, builds the `TestSession`, runs TTL
/// eviction, and inserts under `task_run_id`. Returns the stored
/// `(task_run_id, session_id)` on success.
///
/// Factored out so there is exactly ONE place that validates + builds + stamps
/// + inserts a fake — the seed-scenario route reuses this rather than
/// duplicating the build/insert logic.
fn insert_session(
    req: InjectSessionRequest,
) -> Result<(String, String), (StatusCode, InjectSessionError)> {
    if req.task_run_id.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            InjectSessionError {
                success: false,
                error: "task_run_id must not be empty".to_string(),
            },
        ));
    }
    if req.name.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            InjectSessionError {
                success: false,
                error: "name must not be empty".to_string(),
            },
        ));
    }

    // tab-backed only has a defined mechanism for exited / exited-error (a
    // dead synthetic tab) and unknown (a silent one with no digest).
    if req.tab_backed && !req.activity.has_tab_backed_mechanism() {
        return Err((
            StatusCode::BAD_REQUEST,
            InjectSessionError {
                success: false,
                error: format!(
                    "tab_backed=true is only valid for activity in {{exited, exited-error, \
                     unknown}}; {} has no tab-backed mechanism and stays on the \
                     short-circuit path",
                    req.activity.as_frontend_str()
                ),
            },
        ));
    }

    // A synthetic tab is in no zone, so the real classifier computes
    // `hidden-here` for it; any other location would describe a card the
    // tab-backed path cannot produce.
    if req.tab_backed && req.location != TestLocation::HiddenHere {
        return Err((
            StatusCode::BAD_REQUEST,
            InjectSessionError {
                success: false,
                error: format!(
                    "tab_backed=true requires location=hidden-here (a synthetic tab sits in \
                     no zone); got {}",
                    req.location.as_frontend_str()
                ),
            },
        ));
    }

    let session = TestSession {
        task_run_id: req.task_run_id.clone(),
        // For interactive PTY sessions in this runner the Claude session id
        // and the task_run_id are the same value (see `claudeSessionId`
        // wiring in `useTerminalManager.ts`). Mirror that here so any
        // downstream consumer that looks up by either key finds the fake.
        session_id: req.task_run_id.clone(),
        name: req.name.clone(),
        location: req.location,
        activity: req.activity,
        worktree: req.worktree.clone(),
        injected_at: chrono::Utc::now().to_rfc3339(),
        project_path: req
            .project_path
            .clone()
            .unwrap_or_else(|| DEFAULT_TEST_PROJECT_PATH.to_string()),
        config_dir: req
            .config_dir
            .clone()
            .unwrap_or_else(|| DEFAULT_TEST_CONFIG_DIR.to_string()),
        tab_backed: req.tab_backed,
        quiet_ms: req.quiet_ms,
    };

    let task_run_id = session.task_run_id.clone();
    let session_id = session.session_id.clone();

    {
        let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
        evict_expired(&mut guard);
        guard.insert(task_run_id.clone(), session);
    }

    info!(
        "test_fixtures: injected session task_run_id={} location={} activity={} name=\"{}\"",
        task_run_id,
        req.location.as_frontend_str(),
        req.activity.as_frontend_str(),
        req.name,
    );

    Ok((task_run_id, session_id))
}

/// Drop ALL injected fakes. Shared core for `/clear-sessions` and
/// `/clear-injected` (the latter is a superset alias). Returns the number of
/// entries removed.
fn clear_all_sessions() -> usize {
    let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
    let n = guard.len();
    guard.clear();
    info!(
        "test_fixtures: cleared {} injected session(s); real SessionManager untouched",
        n,
    );
    n
}

// =============================================================================
// /ui-bridge/test/inject-session
// =============================================================================

#[derive(Debug, Clone, Deserialize)]
pub struct InjectSessionRequest {
    pub task_run_id: String,
    pub name: String,
    pub location: TestLocation,
    pub activity: TestActivity,
    #[serde(default)]
    pub worktree: Option<TestWorktreeInfo>,
    /// Optional masquerade-as project path. Falls back to `"<test-fixture>"`
    /// if omitted; the frontend's `extractProjectLabel` handles either.
    #[serde(default)]
    pub project_path: Option<String>,
    /// Optional masquerade-as config dir. Falls back to
    /// `"C:\\claude\\.claude-test-fixture"`; the label `test-fixture` is
    /// what `extractAccountLabel` will produce in the UI.
    #[serde(default)]
    pub config_dir: Option<String>,
    /// When true, project the fake WITHOUT the location/activity overrides so
    /// the frontend classifies it for real against a derived synthetic tab.
    /// Valid for `exited` / `exited-error` / `unknown` with
    /// `location: hidden-here`; rejected otherwise.
    #[serde(default)]
    pub tab_backed: bool,
    /// Pre-age (ms) for a tab-backed `unknown` fake's synthetic tab. Ignored
    /// otherwise. Defaults to (and is floored at) 61s so the existing 60s
    /// staleness sweep marks the synthetic tab silent.
    #[serde(default)]
    pub quiet_ms: Option<u64>,
}

/// Default project path used when an inject body omits `project_path`. A
/// recognizably synthetic value keeps fakes visually distinct in the
/// session manager.
const DEFAULT_TEST_PROJECT_PATH: &str = "<test-fixture>";

/// Default config dir used when an inject body omits `config_dir`. The
/// trailing path component drives `extractAccountLabel` → `test-fixture`.
const DEFAULT_TEST_CONFIG_DIR: &str = "C:\\claude\\.claude-test-fixture";

#[derive(Debug, Clone, Serialize)]
pub struct InjectSessionResponse {
    pub success: bool,
    pub task_run_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InjectSessionError {
    pub success: bool,
    pub error: String,
}

async fn inject_session_handler(
    Json(req): Json<InjectSessionRequest>,
) -> Result<Json<InjectSessionResponse>, (StatusCode, Json<InjectSessionError>)> {
    match insert_session(req) {
        Ok((task_run_id, session_id)) => {
            emit_injected_changed("inject", 1);
            Ok(Json(InjectSessionResponse {
                success: true,
                task_run_id,
                session_id,
            }))
        }
        Err((code, err)) => Err((code, Json(err))),
    }
}

// =============================================================================
// /ui-bridge/test/clear-sessions
// =============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct ClearSessionsResponse {
    pub success: bool,
    pub cleared_count: usize,
}

async fn clear_sessions_handler() -> Json<ClearSessionsResponse> {
    let cleared_count = clear_all_sessions();
    emit_injected_changed("clear", cleared_count);
    Json(ClearSessionsResponse {
        success: true,
        cleared_count,
    })
}

// =============================================================================
// /ui-bridge/test/clear-injected
// =============================================================================

/// Drop ALL injected fakes. A superset alias of `/clear-sessions` named to
/// match the scenario-seeder's clear-then-seed vocabulary. The derived
/// synthetic tabs disappear automatically on the next `transcript_list_sessions`
/// poll: `deriveSyntheticTabs` (syntheticTabs.ts) iterates the transcript list
/// and only emits a tab when a session carries an `injected_tab`, so once the
/// fakes are gone from the registry, `merge_with_injected` stops projecting
/// them and the synthetic tabs cease to exist with no separate teardown.
async fn clear_injected_handler() -> Json<ClearSessionsResponse> {
    let cleared_count = clear_all_sessions();
    // Injected ERROR events are torn down by the SAME one call, per the
    // existing teardown contract: `/clear-injected` is the superset that drops
    // every fixture this module owns. Adding a separate clear-errors route
    // would let a gate tear down its sessions and silently leave error rows
    // overlaying the next test's `/error-monitor` page.
    let cleared_errors = clear_all_errors();
    // Stub transcripts a `seed-lifecycle-store` `writeTranscript` wrote. The
    // lifecycle ROWS themselves go with `/clear-lifecycle-store`.
    let cleared_transcripts = clear_seed_transcripts();
    // The `identityEvidence` override is a fixture too, and it is PROCESS-GLOBAL
    // and sticky — a gate that forgot to clear it would otherwise leave every
    // later session-info read lying about its provenance. Teardown clears it
    // with the same one call that drops the injected fakes.
    crate::commands::session_info::set_forced_identity_evidence(None);
    // The seam panes (`/open-bound-terminal`) and the injected coord messages
    // (`/seed-pending-message`): each pane is closed with its record.
    let (cleared_panes, cleared_messages) = pending_message_seam::clear_all();
    // `cleared_count` is everything this one teardown removed — the seam
    // panes and seeded messages included (it used to report the injected
    // sessions alone, so a seam-only teardown read `0`).
    let cleared_count =
        cleared_count + cleared_errors + cleared_transcripts + cleared_panes + cleared_messages;
    emit_injected_changed("clear", cleared_count);
    Json(ClearSessionsResponse {
        success: true,
        cleared_count,
    })
}

// =============================================================================
// /ui-bridge/test/force-identity-evidence
// =============================================================================

/// Body for `POST /ui-bridge/test/force-identity-evidence`.
///
/// `{"evidence":"provisional"}` forces every `session_info_get` /
/// `GET /control/sessions/info` projection to report that classification;
/// `{"evidence":null}` (or `{}`) clears the override and restores the real
/// classifier.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ForceIdentityEvidenceRequest {
    #[serde(default)]
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForceIdentityEvidenceResponse {
    pub success: bool,
    /// The override now in force (`null` = cleared, real classifier restored).
    pub evidence: Option<String>,
    /// What it replaced, so a gate can restore the prior state in teardown.
    pub previous: Option<String>,
}

/// Force (or clear) the `identityEvidence` a session-info projection reports.
///
/// WHY this seam exists: the `provisional` treatment — the amber panel note
/// plus the `— provisional` suffix on the account and Claude-id rows — had
/// never been observed rendered. A bare terminal has no `claudeSessionId`, so
/// no dropdown mounts for it at all; and a session that DOES bind is
/// hook-confirmed within seconds, so the classifier never lingers on
/// `provisional` long enough to look at. Forcing the classification drives the
/// treatment through the REAL projection, the REAL command and the REAL
/// component — no frontend fixture, no mocked hook, and nothing to keep in
/// sync with production rendering.
///
/// Process-global and sticky: it stays in force until cleared explicitly, by
/// `/ui-bridge/test/clear-injected`, or by the runner exiting. Rejects any
/// value that is not one of the three real classifications with a 400 naming
/// the accepted set, so a typo can never install an evidence string the
/// frontend has no branch for.
async fn force_identity_evidence_handler(
    body: Option<Json<ForceIdentityEvidenceRequest>>,
) -> Result<Json<ForceIdentityEvidenceResponse>, (StatusCode, Json<InjectSessionError>)> {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let next = match req.evidence.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(v) if crate::commands::session_info::is_identity_evidence(v) => Some(v.to_string()),
        Some(v) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(InjectSessionError {
                    success: false,
                    error: format!(
                        "unknown identityEvidence '{v}' — expected one of: confirmed, transcript, provisional (or null to clear)"
                    ),
                }),
            ));
        }
    };
    let previous = crate::commands::session_info::set_forced_identity_evidence(next.clone());
    info!(
        "test_fixtures: identityEvidence override {:?} -> {:?}",
        previous, next
    );
    Ok(Json(ForceIdentityEvidenceResponse {
        success: true,
        evidence: next,
        previous,
    }))
}

// =============================================================================
// /ui-bridge/test/seed-terminal-scenario
// =============================================================================

/// Per-bucket counts for the declarative scenario seeder. Every field is
/// optional and defaults to 0, so a body of `{ "working": 3 }` seeds exactly
/// three working fakes and nothing else.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ScenarioCounts {
    #[serde(default)]
    pub working: u32,
    #[serde(default)]
    pub idle: u32,
    #[serde(default)]
    pub needs_input: u32,
    #[serde(default)]
    pub error: u32,
    #[serde(default)]
    pub completed: u32,
}

impl ScenarioCounts {
    fn is_empty(&self) -> bool {
        self.working == 0
            && self.idle == 0
            && self.needs_input == 0
            && self.error == 0
            && self.completed == 0
    }
}

/// Seed-scenario request body. Either declarative `counts` OR an explicit
/// `sessions` list (`InjectSessionRequest`-shaped), never both.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SeedScenarioRequest {
    /// Per-bucket counts. Mutually exclusive with `sessions`.
    #[serde(default, flatten)]
    pub counts: ScenarioCounts,
    /// Explicit session list. Mutually exclusive with `counts`.
    #[serde(default)]
    pub sessions: Option<Vec<InjectSessionRequest>>,
}

/// Per-bucket seeded tally echoed back in the response.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SeededCounts {
    pub working: u32,
    pub idle: u32,
    pub needs_input: u32,
    pub error: u32,
    pub completed: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct SeedScenarioResponse {
    pub success: bool,
    pub cleared_count: usize,
    pub seeded: SeededCounts,
    pub session_ids: Vec<String>,
}

/// Build the `InjectSessionRequest` list for a counts-based scenario. Ids and
/// names are deterministic (`scenario-<bucket>-<n>`) so a test can assert exact
/// membership.
fn requests_from_counts(counts: &ScenarioCounts) -> Vec<InjectSessionRequest> {
    let mut reqs = Vec::new();

    let mut push = |bucket: &str, n: u32, activity: TestActivity, tab_backed: bool| {
        for i in 1..=n {
            let id = format!("scenario-{bucket}-{i}");
            reqs.push(InjectSessionRequest {
                task_run_id: id.clone(),
                name: format!("Scenario {bucket} {i}"),
                // A scenario fake is a session of this runner that is not the
                // one on screen — the location a tab-backed fake is computed
                // to have, so both mechanisms agree.
                location: TestLocation::HiddenHere,
                activity,
                worktree: None,
                project_path: None,
                config_dir: None,
                tab_backed,
                quiet_ms: None,
            });
        }
    };

    push("working", counts.working, TestActivity::Working, false);
    push(
        "needs-input",
        counts.needs_input,
        TestActivity::NeedsYou,
        false,
    );
    push("idle", counts.idle, TestActivity::IdleAtPrompt, false);
    // error / completed → tab-backed dead tabs, so the strip's exit-code
    // buckets are fed by the production classifier.
    push("error", counts.error, TestActivity::ExitedError, true);
    push("completed", counts.completed, TestActivity::Exited, true);

    reqs
}

async fn seed_scenario_handler(
    Json(req): Json<SeedScenarioRequest>,
) -> Result<Json<SeedScenarioResponse>, (StatusCode, Json<InjectSessionError>)> {
    let has_counts = !req.counts.is_empty();
    let has_sessions = req.sessions.as_ref().is_some_and(|s| !s.is_empty());

    if has_counts && has_sessions {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(InjectSessionError {
                success: false,
                error: "supply either per-bucket counts OR an explicit `sessions` list, \
                        not both"
                    .to_string(),
            }),
        ));
    }

    // Track the per-bucket tally for the counts path so the response echoes
    // what was requested.
    let seeded = SeededCounts {
        working: req.counts.working,
        idle: req.counts.idle,
        needs_input: req.counts.needs_input,
        error: req.counts.error,
        completed: req.counts.completed,
    };

    let requests = if has_sessions {
        req.sessions.unwrap_or_default()
    } else {
        // Empty body or counts body both flow here; an all-zero counts body
        // is a valid "clear to empty" scenario.
        requests_from_counts(&req.counts)
    };

    // Clear-then-seed by contract: drop EVERY injected fake first, then seed
    // exactly the requested scenario. The clear count is the pre-existing
    // population so callers can confirm the reset happened.
    let cleared_count = clear_all_sessions();

    let mut session_ids = Vec::with_capacity(requests.len());
    for r in requests {
        // Reuse the Phase-1 insert primitive — one validate/build/insert path.
        match insert_session(r) {
            Ok((task_run_id, _session_id)) => session_ids.push(task_run_id),
            Err((code, err)) => return Err((code, Json(err))),
        }
    }

    info!(
        "test_fixtures: seeded scenario cleared={} seeded={} ids={:?}",
        cleared_count,
        session_ids.len(),
        session_ids,
    );

    emit_injected_changed("seed", session_ids.len());

    Ok(Json(SeedScenarioResponse {
        success: true,
        cleared_count,
        seeded: if has_sessions {
            // For the explicit-sessions path we don't classify per bucket;
            // report zeros and rely on `session_ids` for the actual set.
            SeededCounts::default()
        } else {
            seeded
        },
        session_ids,
    }))
}

// =============================================================================
// /ui-bridge/test/seed-lifecycle-store  (+ clear, + list-open read-back)
// =============================================================================
//
// The StatusStrip seam above seeds the *transcript-list* render path. It has no
// way to exercise the session-RESTORE path, which reads the durable
// `SessionLifecycleStore` at boot and resurrects every restorable row. Restore
// tests otherwise have to hand-write the store's JSON with exact camelCase keys
// and compute the anchor/last-seen offset math by hand. These routes give them
// a seam:
//
//   - POST /ui-bridge/test/seed-lifecycle-store  — write this instance's store
//     from a JSON body of `{ records: [ {sessionId, state, lastSeenOffsetMs,
//     closeReason?, ...} ] }`. `lastSeenOffsetMs` is relative to "now" (negative
//     = the past), so a body can place open/ghost/closed rows at precise ages
//     without the caller knowing the wall clock. 400 on a malformed body.
//   - POST /ui-bridge/test/clear-lifecycle-store — empty this instance's store:
//     delete the snapshot AND its sibling WAL, then make the RUNNING store
//     adopt the emptiness (same `reload_from_disk` handshake as the seed).
//     Returns whether a file was removed and whether the live store reloaded.
//   - POST /ui-bridge/test/list-lifecycle-open — read this instance's store back
//     and return the `state == "open"` session ids (the StatusStrip restore
//     consumer's input), so a test can assert the seed round-tripped without
//     reaching into the filesystem. Reads the RUNNING store when one is
//     registered — see "The read-back must read the same store" below. It also
//     returns `open_records`, the same rows carrying `terminal_id`,
//     `config_dir` and `confirmed` — the three fields
//     `find_confirmed_open_by_terminal` gates on, and so the only way to assert
//     that a seeded BINDING (not merely a seeded row) took. Without them a
//     caller could set `terminalId`/`configDir` and had to open the store file
//     to find out whether they landed, which is the one thing this door exists
//     to spare it.
//
// ## The path is INSTANCE-namespaced, not port-namespaced
//
// This block used to say the file was namespaced by the runner's bound API
// port (`terminal-sessions[-<port>].json`). It is not, and has not been since
// `2026-08-10-temp-runner-session-restore-isolation`: all three routes resolve
// `session_lifecycle_store::store_path()`, which is
// `instance::scope_path(<runner dir>)/terminal-sessions.json` — the primary at
// `~/.qontinui/runner/`, every secondary under
// `~/.qontinui/runner/instance-<name>/`. The distinction is load-bearing for a
// caller reaching for the file directly: a recycled temp-runner PORT no longer
// aliases a previous temp's store, but two runners sharing an INSTANCE NAME
// would share one. Either way a temp runner seeds/reads its OWN file and never
// the primary's live sessions.
//
// ## The seed is applied to the RUNNING store, not just the file
//
// Writing the file is not enough inside a live runner: the running
// `SessionLifecycleStore` holds the authoritative map in memory and rewrites
// the whole file on its next persist, so a poll tick / close / compaction after
// the seed silently restored the pre-seed state while this route had already
// answered `success: true`. The handler therefore drops the sibling WAL (whose
// deltas describe the state being replaced and would otherwise replay over the
// seed on the next `open()`) and calls `reload_from_disk()` on the registered
// store. If a store IS registered and the reload FAILS, the route answers
// HTTP 409 rather than claiming a seed that will be overwritten.
//
// ## `clear` must clear the same store the seed writes to
//
// Manual-test-loop iteration 21: `clear-lifecycle-store` did only half of that
// handshake. It deleted the snapshot file and answered
// `{"success":true,"removed":true}` — while the RUNNING store still held every
// row in memory, so `restore-health?include=all` kept serving all of them and
// the store's next persist rewrote the file it had just deleted. Calling
// `clear` twice returned `removed: true` twice, which is only possible because
// something was re-creating the file behind it.
//
// `clear` therefore now does exactly what `seed` does, minus the records:
// remove the snapshot AND the sibling WAL (a surviving WAL replays its deltas
// over the empty snapshot on the next `open()` and resurrects the cleared
// rows), then `reload_from_disk()` so the live store adopts the empty map. A
// registered store whose reload FAILS is a 409, never a `success: true`.
//
// ## The read-back must read the same store
//
// `list-lifecycle-open` used to `SessionLifecycleStore::open(path)` a SECOND
// store over the file. Inside a live runner that reads whatever is on disk
// rather than what the runner is actually using — and after the old `clear`
// deleted the file it dutifully answered `open_session_ids: []` while the
// running store still held eight rows. A seam whose own read-back confirms a
// clear that did not happen is a FALSE-PASS SOURCE: every
// clear-then-assert-empty test passed unconditionally.
//
// The read-back now prefers the registered store and says which source it
// used (`source: "running-store" | "snapshot-file"`), so a caller can tell an
// in-process answer from an out-of-process one instead of guessing.
//
// ## Why `{"records": []}` is still a 400
//
// The natural "clear" spelling would be `seed-lifecycle-store {"records":[]}`,
// and it is deliberately NOT accepted. An empty `records` array is far more
// often a body that lost its rows (a mis-serialized fixture, a filtered list
// that came back empty) than a deliberate request to wipe the store — and a
// wipe is destructive and silent. There is a dedicated route whose NAME says
// what it does, and as of this iteration it actually does it, so the 400
// costs a caller nothing but a redirect to the right route. Two spellings for
// one destructive operation would only widen the surface this iteration just
// narrowed.

use crate::session::session_lifecycle_store::{SessionLifecycleStore, TerminalSessionRecord};
use std::path::Path;

/// One record in a seed-lifecycle-store body. Timestamps are expressed as an
/// offset from "now" in millis (`last_seen_offset_ms`, negative = the past) so
/// a caller can place a row at a precise age without knowing the wall clock;
/// the handler resolves them against `Utc::now()` at write time.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeedLifecycleRecord {
    pub session_id: String,
    /// `"open"` | `"closed"`.
    pub state: String,
    /// Offset from now (millis); negative places the touch/close in the past.
    #[serde(default)]
    pub last_seen_offset_ms: i64,
    /// Offset from now (millis) for `closed_at`; only meaningful when
    /// `state == "closed"`. Defaults to `last_seen_offset_ms`.
    #[serde(default)]
    pub closed_at_offset_ms: Option<i64>,
    /// Close reason (`"pty-exit"` / `"poll-dead"` / `"explicit"` / …). Only
    /// meaningful when `state == "closed"`.
    #[serde(default)]
    pub close_reason: Option<String>,
    /// Optional grid placement; defaults keep the row renderable.
    #[serde(default)]
    pub page_id: Option<String>,
    #[serde(default)]
    pub zone_index: Option<i32>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    /// Offset from now (millis) for `confirmed_at`. `None` leaves the row
    /// UNCONFIRMED, which was the only thing this seam could express — and
    /// `confirmed` is one of the two gates in
    /// [`crate::session::snapshot_history::is_restorable_identity`], so every
    /// seeded row reported `restorable: false` and the frontend's
    /// `decideColdResume` / drain-skip path could never be reached from a
    /// seeded store. Negative places the confirmation in the past, matching
    /// the other offsets on this struct.
    #[serde(default)]
    pub confirmed_at: Option<i64>,
    /// Offset from now (millis) for `restore_pending_at` — the durable
    /// in-flight-restore marker. `Some` puts the row in the `pending` bucket
    /// of `GET /control/sessions/restore-health`.
    #[serde(default)]
    pub restore_pending_at: Option<i64>,
    /// Verbatim restore tier — `"resumed"` / `"terminal-only"` / `"failed"`
    /// (see `session_lifecycle_store::RESTORE_TIER_*`). NOT an offset: it is
    /// stored as-is, and drives both the `failed` bucket and the rendered
    /// `restoreStatus` verdict.
    #[serde(default)]
    pub restore_tier: Option<String>,
    /// Verbatim id provenance — `"authoritative"` / `"observed"` /
    /// `"reconciled"`. `None` (the old hardcoded value) reads as
    /// `"reconciled"`, and the frontend's `classifyRestoreAction` returns
    /// `"terminal-only"` for anything that is not `authoritative`/`observed`.
    /// `confirmedAt` alone is therefore NOT enough to reach the drain's
    /// `decideColdResume` call site (`useTerminalInitialization.ts` ~1201):
    /// `isClaudeSession` is `restoreAction === "auto-resume"`, which needs
    /// BOTH a confirmation and a strong origin. Expressing only the timestamps
    /// would have moved `restorable` in the restore-health report while
    /// leaving the drain path exactly as unreachable as before.
    #[serde(default)]
    pub origin: Option<String>,
    /// Terminal id the row binds to. `None` keeps the historical synthetic
    /// `term-<sessionId>`, which no live terminal can ever carry — and
    /// `terminal_list` keys its `sessionIdsByTerminal` map by the LIVE
    /// `TerminalInfo::id` (`commands::terminal::terminal_list`, via
    /// [`SessionLifecycleStore::find_confirmed_open_by_terminal`]). So a seed
    /// that cannot name a real terminal id could never bind a seeded session
    /// onto an on-screen tab, and every session-scoped surface that gates on
    /// `tab.claudeSessionId` stayed unreachable from a fixture.
    #[serde(default)]
    pub terminal_id: Option<String>,
    /// Config dir the row carries. `None` (the old hardcoded value) is the
    /// other half of the same blockage: `sessionIdsByTerminal` emits
    /// `{ claudeSessionId, configDir }` per bound terminal, and the
    /// account-scoped frontend surfaces read the `configDir` off that entry —
    /// so a bound-but-dirless row reaches the tab and still cannot drive them.
    #[serde(default)]
    pub config_dir: Option<String>,
    /// Also write a minimal stub transcript for the row at
    /// `<configDir>/projects/<encoded workingDir>/<sessionId>.jsonl` (when none
    /// exists), so a seeded CLOSED row passes `POST /control/sessions/resume`'s
    /// transcript precondition. Requires BOTH `configDir` and `workingDir`
    /// (an existing directory) — the defaults would name a path that cannot
    /// resolve. A file this call writes is removed by
    /// `POST /ui-bridge/test/clear-injected`; a pre-existing one is never
    /// touched or removed.
    #[serde(default)]
    pub write_transcript: bool,
}

/// Transcript files this module wrote (and so may remove on teardown).
static SEEDED_TRANSCRIPTS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Write the stub transcripts a seed asked for. A pre-existing file is left
/// alone and not tracked. Returns the paths written. Validation happens BEFORE
/// any write, so a bad record writes nothing.
fn write_seed_transcripts(req: &SeedLifecycleRequest) -> Result<Vec<std::path::PathBuf>, String> {
    let mut planned = Vec::new();
    for r in req.records.iter().filter(|r| r.write_transcript) {
        // The id becomes a file name: only a well-formed session id (the same
        // predicate the resume door applies) may.
        if !crate::session::session_id::is_valid_session_id(&r.session_id) {
            return Err(format!(
                "record {:?}: writeTranscript needs a well-formed UUID sessionId",
                r.session_id
            ));
        }
        let (Some(cfg), Some(cwd)) = (r.config_dir.as_deref(), r.working_dir.as_deref()) else {
            return Err(format!(
                "record {} sets writeTranscript but not both configDir and workingDir",
                r.session_id
            ));
        };
        if !Path::new(cwd).is_dir() {
            return Err(format!(
                "record {}: workingDir {cwd:?} is not an existing directory",
                r.session_id
            ));
        }
        let path = crate::terminal::transcript::session_transcript_path(
            Path::new(cfg),
            cwd,
            &r.session_id,
        );
        planned.push((path, r.session_id.clone(), cwd.to_string()));
    }
    let mut written: Vec<std::path::PathBuf> = Vec::new();
    // Track as each file lands, so a failure part-way leaves nothing untracked.
    let track = |paths: &[std::path::PathBuf]| {
        SEEDED_TRANSCRIPTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(paths.iter().cloned());
    };
    for (path, id, cwd) in planned {
        if path.exists() {
            continue;
        }
        if let Some(dir) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                track(&written);
                return Err(format!("create {}: {e}", dir.display()));
            }
        }
        let ts = chrono::Utc::now().to_rfc3339();
        let line = serde_json::json!({
            "type": "user",
            "uuid": uuid::Uuid::new_v4().to_string(),
            "sessionId": id,
            "cwd": cwd,
            "timestamp": ts,
            "message": { "role": "user", "content": "test-fixture seed" },
        });
        if let Err(e) = std::fs::write(&path, format!("{line}\n")) {
            track(&written);
            return Err(format!("write {}: {e}", path.display()));
        }
        written.push(path);
    }
    track(&written);
    Ok(written)
}

/// Remove exactly `paths` (a seed call's own writes) and forget them.
fn rollback_seed_transcripts(paths: &[std::path::PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
    SEEDED_TRANSCRIPTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|t| !paths.contains(t));
}

/// Remove every transcript [`write_seed_transcripts`] wrote. Returns the count.
fn clear_seed_transcripts() -> usize {
    let paths = std::mem::take(
        &mut *SEEDED_TRANSCRIPTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    paths
        .iter()
        .filter(|p| std::fs::remove_file(p).is_ok())
        .count()
}

#[derive(Debug, Clone, Deserialize)]
pub struct SeedLifecycleRequest {
    pub records: Vec<SeedLifecycleRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SeedLifecycleResponse {
    pub success: bool,
    pub seeded: usize,
    pub path: String,
    /// Whether the RUNNING store adopted the seed (`reload_from_disk`). `false`
    /// means no store was registered in this process — the file is the whole
    /// state, which is the case for out-of-process callers and unit tests. A
    /// registered store that failed to reload is a 409, never a `false` here.
    pub reloaded: bool,
    /// Records the running store holds after the reload. Absent when
    /// `reloaded` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_memory_records: Option<usize>,
}

/// One `state == "open"` row as the read-back door reports it.
///
/// `open_session_ids` answers WHICH sessions are open. This answers whether
/// each one is BOUND — the question R2(b2) of
/// `2026-08-26-prompts-panel-manual-test-remediation` made *seedable* and left
/// *unobservable*: a body may now name `terminalId` and `configDir`, but the
/// only read-back door emitted neither, so a driver could seed a binding and
/// had no way short of reading the store file to learn whether it took.
///
/// The three fields are exactly the predicate
/// [`SessionLifecycleStore::find_confirmed_open_by_terminal`] applies — the
/// lookup behind `terminal_list`'s `sessionIdsByTerminal` map — so asserting
/// over them is asserting the real binding, not a proxy for it.
#[derive(Debug, Clone, Serialize)]
pub struct OpenLifecycleRecord {
    pub session_id: String,
    /// The row's terminal id: the LIVE `TerminalInfo::id` for a seed that named
    /// one, or the synthetic `term-<sessionId>` for a seed that did not — which
    /// is a row that binds to no tab.
    pub terminal_id: String,
    /// The config dir the bound `sessionIdsByTerminal` entry carries. `None` is
    /// a bound-but-dirless row: it reaches the tab and still cannot drive the
    /// account-scoped surfaces that read `configDir` off that entry.
    pub config_dir: Option<String>,
    /// `confirmed_at.is_some()`. An open row that is NOT confirmed is WRITTEN
    /// but not BOUND — `terminal_list` deliberately refuses to surface it, and
    /// `terminal_session_record_open` reports the same bit back to its own
    /// caller. Confirmation comes from `POST /control/session-open`.
    pub confirmed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListLifecycleOpenResponse {
    pub success: bool,
    pub open_session_ids: Vec<String>,
    /// The same rows as `open_session_ids`, in the same order, carrying the
    /// binding fields a seed can now set. Additive: `open_session_ids` keeps
    /// its exact shape for every existing caller.
    pub open_records: Vec<OpenLifecycleRecord>,
    pub path: String,
    /// WHERE the ids were read from: `"running-store"` when this process has a
    /// live `SessionLifecycleStore` registered (the authoritative answer inside
    /// a runner), `"snapshot-file"` when it does not and the file is the whole
    /// state. Never guess — a file read inside a live runner answers about a
    /// store nothing is using.
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClearLifecycleResponse {
    pub success: bool,
    /// Whether the snapshot file existed and was deleted.
    pub removed: bool,
    /// Whether the sibling WAL existed and was deleted. A WAL left behind
    /// replays its deltas over the empty snapshot on the next `open()` and
    /// resurrects the very rows the clear discarded.
    pub removed_wal: bool,
    /// Whether a degraded-load marker existed beside the snapshot and was
    /// deleted. Left behind, the next store opened at this path would start
    /// DEGRADED and answer every session it does not hold UNKNOWN.
    pub marker_removed: bool,
    pub path: String,
    /// Whether the RUNNING store adopted the clear (`reload_from_disk`).
    /// `false` means no store was registered in this process — the file was
    /// the whole state, which is the case for out-of-process callers and unit
    /// tests. A registered store that failed to reload is a 409, never a
    /// `false` here.
    pub reloaded: bool,
    /// Records the running store holds after the clear — `Some(0)` is the
    /// whole point of this route. Absent when `reloaded` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_memory_records: Option<usize>,
}

/// Build a full `TerminalSessionRecord` from a seed spec resolved against
/// `now_ms`. Returns an error string on an invalid `state`.
fn record_from_seed(
    seed: &SeedLifecycleRecord,
    now_ms: i64,
) -> Result<TerminalSessionRecord, String> {
    if seed.session_id.trim().is_empty() {
        return Err("each record needs a non-empty sessionId".to_string());
    }
    // A PRESENT-but-blank `terminalId` is not the same as an omitted one, and
    // only one of the two is a coherent request. Omitted means "keep the
    // synthetic `term-<sessionId>`"; blank means "bind to the empty string",
    // which no live `TerminalInfo::id` can ever equal — so the row is written,
    // reports open, and binds to nothing, exactly the silent-blockage shape
    // making `terminalId` seedable was meant to end. Same 400 the empty
    // `sessionId` already earns.
    if let Some(terminal_id) = &seed.terminal_id {
        if terminal_id.trim().is_empty() {
            return Err(
                "terminalId must be non-empty when present; omit it for the default".to_string(),
            );
        }
    }
    if let Some(config_dir) = &seed.config_dir {
        if config_dir.trim().is_empty() {
            return Err(
                "configDir must be non-empty when present; omit it to leave the row dirless"
                    .to_string(),
            );
        }
    }
    let state = match seed.state.as_str() {
        "open" | "closed" => seed.state.clone(),
        other => {
            return Err(format!(
                "record state must be \"open\" or \"closed\", got {other:?}"
            ))
        }
    };
    let last_seen_at = now_ms + seed.last_seen_offset_ms;
    let (closed_at, close_reason) = if state == "closed" {
        let closed_at = now_ms + seed.closed_at_offset_ms.unwrap_or(seed.last_seen_offset_ms);
        (Some(closed_at), seed.close_reason.clone())
    } else {
        (None, None)
    };
    Ok(TerminalSessionRecord {
        resume_flags: None,
        claude_session_id: seed.session_id.clone(),
        // Absent means absent — the old hardcoded `None`, kept as the default
        // so every pre-existing caller's rows are byte-for-byte unchanged.
        config_dir: seed.config_dir.clone(),
        working_dir: seed.working_dir.clone().or(Some("C:/repo".to_string())),
        page_id: seed
            .page_id
            .clone()
            .unwrap_or_else(|| "default".to_string()),
        zone_index: seed.zone_index.unwrap_or(0),
        title: seed.title.clone().or_else(|| Some(seed.session_id.clone())),
        // A caller that knows the live terminal id names it and the row binds
        // to that tab; omitting it keeps the historical synthetic id.
        terminal_id: seed
            .terminal_id
            .clone()
            .unwrap_or_else(|| format!("term-{}", seed.session_id)),
        opened_at: last_seen_at - 1_000,
        last_seen_at,
        state,
        closed_at,
        close_reason,
        provider: crate::session::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
        lane: crate::session::session_lifecycle_store::SessionLane::Pty,
        origin: seed.origin.clone(),
        // Resolved against `now_ms` exactly like `last_seen_at` — so a caller
        // can place a confirmation or an in-flight restore marker at a precise
        // age without knowing the wall clock. Absent means absent; these are
        // no longer hardcoded to `None`.
        restore_pending_at: seed.restore_pending_at.map(|off| now_ms + off),
        awaiting_account_since: None,
        confirmed_at: seed.confirmed_at.map(|off| now_ms + off),
        handle: None,
        account_label: None,
        account_wrapper: None,
        session_name: None,
        name_source: None,
        tenant_id: None,
        task_run_id: None,
        bypass_permissions: None,
        restored_from_boot_at: None,
        restore_tier: seed.restore_tier.clone(),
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
    })
}

/// Core seed logic, path-injectable so it's unit-testable without an
/// `ApiState`. Writes the port-namespaced map file the store reads on
/// `open()` directly (clear-then-seed: the whole file is overwritten) so the
/// caller's precise now-relative ages survive — `record_open` would re-stamp
/// them. Returns the number of records written, or a `(status, message)` error.
fn seed_lifecycle_store_at(
    path: &Path,
    req: &SeedLifecycleRequest,
    now_ms: i64,
) -> Result<usize, (StatusCode, String)> {
    if req.records.is_empty() {
        // Deliberately NOT treated as "clear" — see this section's
        // "Why `{\"records\": []}` is still a 400" note. An empty array is far
        // more often a body that lost its rows than a deliberate wipe, and the
        // wipe has its own route which (since iteration 21) actually empties
        // the running store rather than just deleting a file.
        return Err((
            StatusCode::BAD_REQUEST,
            "seed body must contain at least one record; to empty the store use \
             POST /ui-bridge/test/clear-lifecycle-store"
                .to_string(),
        ));
    }
    let mut records = Vec::with_capacity(req.records.len());
    for seed in &req.records {
        match record_from_seed(seed, now_ms) {
            Ok(rec) => records.push(rec),
            Err(e) => return Err((StatusCode::BAD_REQUEST, e)),
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to create lifecycle store dir: {e}"),
            )
        })?;
    }
    let map: HashMap<String, TerminalSessionRecord> = records
        .into_iter()
        .map(|r| (r.claude_session_id.clone(), r))
        .collect();
    let seeded = map.len();
    let bytes = serde_json::to_vec_pretty(&map).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to serialize seeded store: {e}"),
        )
    })?;
    std::fs::write(path, &bytes).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to write lifecycle store: {e}"),
        )
    })?;
    // Drop the sibling write-ahead log. `SessionLifecycleStore::open` replays it
    // OVER the snapshot, so a WAL left behind by whatever wrote the store before
    // this seed would resurrect those records on the next open — the
    // clear-then-seed contract silently violated, with no error anywhere.
    let wal = crate::session::session_lifecycle_store::wal_path_for(path);
    match std::fs::remove_file(&wal) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to clear lifecycle store WAL {}: {e}", wal.display()),
            ))
        }
    }
    Ok(seeded)
}

/// Core read-back: the `state == "open"` session ids in the store at `path`
/// (sorted). A missing/unreadable store reads as empty.
///
/// Only correct when NO store is registered in this process. Inside a live
/// runner this opens a second store over the file and answers about state
/// nothing is using — use [`list_lifecycle_open_in`] on the running store
/// instead. See the module section "The read-back must read the same store".
fn list_lifecycle_open_at(path: &Path) -> Vec<String> {
    list_lifecycle_open_records_at(path)
        .into_iter()
        .map(|r| r.session_id)
        .collect()
}

/// Core read-back against an ALREADY-OPEN store: the `state == "open"` session
/// ids it holds, sorted. This is the authoritative answer inside a live runner.
///
/// Derived from [`list_lifecycle_open_records_in`] rather than computed
/// separately, so the id list and the record list can never disagree about
/// which rows are open or in what order.
fn list_lifecycle_open_in(store: &SessionLifecycleStore) -> Vec<String> {
    list_lifecycle_open_records_in(store)
        .into_iter()
        .map(|r| r.session_id)
        .collect()
}

/// [`list_lifecycle_open_at`] with the binding fields — same
/// only-correct-when-no-store-is-registered caveat.
fn list_lifecycle_open_records_at(path: &Path) -> Vec<OpenLifecycleRecord> {
    match SessionLifecycleStore::open(path) {
        Ok(store) => list_lifecycle_open_records_in(&store),
        Err(_) => Vec::new(),
    }
}

/// Core read-back against an ALREADY-OPEN store: every `state == "open"` row it
/// holds as an [`OpenLifecycleRecord`], sorted by session id.
///
/// Sorted by the SAME key as the id list, because the two are emitted side by
/// side and a caller is entitled to read them positionally.
fn list_lifecycle_open_records_in(store: &SessionLifecycleStore) -> Vec<OpenLifecycleRecord> {
    let mut records: Vec<OpenLifecycleRecord> = store
        .open_records()
        .into_iter()
        .map(|r| OpenLifecycleRecord {
            session_id: r.claude_session_id,
            terminal_id: r.terminal_id,
            config_dir: r.config_dir,
            confirmed: r.confirmed_at.is_some(),
        })
        .collect();
    records.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    records
}

/// Core clear logic, path-injectable so it's unit-testable without an
/// `ApiState`. Removes the snapshot, its sibling WAL, and any degraded-load
/// marker beside it.
///
/// Dropping the WAL is not optional: `SessionLifecycleStore::open` replays it
/// OVER the snapshot, so a WAL surviving a "clear" resurrects every row the
/// clear was asked to discard on the very next open — the same silent-loss
/// shape [`seed_lifecycle_store_at`] already guards against, inverted.
///
/// Returns `(snapshot_removed, wal_removed, marker_removed)`; a file that was
/// already absent reports `false` rather than erroring, so a clear is
/// idempotent.
///
/// The marker goes LAST, so a clear that fails part-way leaves it in place
/// and the store keeps answering unheld sessions UNKNOWN — never a partly
/// cleared store with no marker reading as clean.
fn clear_lifecycle_store_at(path: &Path) -> Result<(bool, bool, bool), (StatusCode, String)> {
    let wal = crate::session::session_lifecycle_store::wal_path_for(path);
    // A degraded-load marker left by an earlier load would keep the cleared
    // store answering unheld sessions UNKNOWN; a clear starts from nothing.
    let marker = crate::session::session_lifecycle_store::degraded_marker_path(path);
    let mut removed = [false; 3];
    for (slot, target) in [
        (0usize, path),
        (1usize, wal.as_path()),
        (2usize, marker.as_path()),
    ] {
        match std::fs::remove_file(target) {
            Ok(()) => removed[slot] = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to clear {}: {e}", target.display()),
                ))
            }
        }
    }
    Ok((removed[0], removed[1], removed[2]))
}

async fn seed_lifecycle_store_handler(
    axum::extract::State(state): axum::extract::State<Arc<ApiState>>,
    Json(req): Json<SeedLifecycleRequest>,
) -> Result<Json<SeedLifecycleResponse>, (StatusCode, Json<InjectSessionError>)> {
    // This control route runs INSIDE the target runner, so its own instance
    // identity already selects the correct file — resolve the canonical
    // self-scoped path (no port arg needed once the port is no longer the key).
    let path = crate::session::session_lifecycle_store::store_path();
    let now_ms = chrono::Utc::now().timestamp_millis();
    // Transcripts first: a bad `writeTranscript` record must leave the store
    // untouched, so nothing is half-seeded.
    let written = match write_seed_transcripts(&req) {
        Ok(w) => w,
        Err(error) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(InjectSessionError {
                    success: false,
                    error,
                }),
            ))
        }
    };
    let seeded = match seed_lifecycle_store_at(&path, &req, now_ms) {
        Ok(seeded) => seeded,
        Err((code, error)) => {
            // Only THIS call's writes: earlier seeds' rows are still in the store.
            rollback_seed_transcripts(&written);
            return Err((
                code,
                Json(InjectSessionError {
                    success: false,
                    error,
                }),
            ));
        }
    };
    // Hand the seed to the RUNNING store. Without this the file is authoritative
    // only until the live store's next persist rewrites it from its own
    // in-memory map — see this module's header for the silent-loss defect.
    // `try_state` is a `Manager` method — imported locally so this module's
    // other handlers keep their existing (Manager-free) import surface.
    use tauri::Manager as _;
    let (reloaded, in_memory_records) = match state
        .app_handle
        .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
    {
        Some(store) => match store.reload_from_disk() {
            Ok(count) => (true, Some(count)),
            Err(e) => {
                return Err((
                    StatusCode::CONFLICT,
                    Json(InjectSessionError {
                        success: false,
                        error: format!(
                            "seed written to {} but the running lifecycle store could not adopt it ({e}); it would be overwritten by the store's next persist",
                            path.display()
                        ),
                    }),
                ))
            }
        },
        // No store registered in this process (out-of-process callers, tests):
        // the file IS the whole state, so the seed stands as written.
        None => (false, None),
    };
    info!(
        "test_fixtures: seeded lifecycle store path={} records={} reloaded={}",
        path.display(),
        seeded,
        reloaded,
    );
    Ok(Json(SeedLifecycleResponse {
        success: true,
        seeded,
        path: path.display().to_string(),
        reloaded,
        in_memory_records,
    }))
}

async fn list_lifecycle_open_handler(
    axum::extract::State(state): axum::extract::State<Arc<ApiState>>,
) -> Json<ListLifecycleOpenResponse> {
    // Runs inside the target runner — its own instance identity selects the
    // correct file (canonical self-scoped path).
    let path = crate::session::session_lifecycle_store::store_path();
    // Prefer the RUNNING store. Reading the file instead is what made this
    // read-back lie: after a clear deleted the snapshot it answered "empty"
    // while the live store still served every row to `restore-health`.
    use tauri::Manager as _;
    let (open_records, source) = match state
        .app_handle
        .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
    {
        Some(store) => (list_lifecycle_open_records_in(&store), "running-store"),
        // No store registered in this process (out-of-process callers, tests):
        // the file IS the whole state.
        None => (list_lifecycle_open_records_at(&path), "snapshot-file"),
    };
    // Projected from the records rather than read a second time: one store
    // read, one order, no way for the two lists to disagree.
    let open_session_ids = open_records
        .iter()
        .map(|r| r.session_id.clone())
        .collect::<Vec<String>>();
    Json(ListLifecycleOpenResponse {
        success: true,
        open_session_ids,
        open_records,
        path: path.display().to_string(),
        source,
    })
}

async fn clear_lifecycle_store_handler(
    axum::extract::State(state): axum::extract::State<Arc<ApiState>>,
) -> Result<Json<ClearLifecycleResponse>, (StatusCode, Json<InjectSessionError>)> {
    // A control route that clears "self". It runs INSIDE the target runner, so
    // its own instance identity selects the correct file; under instance
    // scoping the former `api_port` query param is redundant with self-identity
    // (a port-named file is no longer the key) — clear the current instance's
    // own store, the only coherent meaning here.
    let path = crate::session::session_lifecycle_store::store_path();
    let (removed, removed_wal, marker_removed) = match clear_lifecycle_store_at(&path) {
        Ok(pair) => pair,
        Err((code, error)) => {
            return Err((
                code,
                Json(InjectSessionError {
                    success: false,
                    error,
                }),
            ))
        }
    };
    // Hand the clear to the RUNNING store — the half this route used to skip.
    // Deleting the file alone left every row in memory, so `restore-health`
    // kept serving them and the store's next persist re-created the file.
    // Mirrors `seed_lifecycle_store_handler` exactly, minus the records.
    use tauri::Manager as _;
    let (reloaded, in_memory_records) = match state
        .app_handle
        .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
    {
        Some(store) => match store.reload_from_disk() {
            Ok(count) => (true, Some(count)),
            Err(e) => {
                return Err((
                    StatusCode::CONFLICT,
                    Json(InjectSessionError {
                        success: false,
                        error: format!(
                            "{} was deleted but the running lifecycle store could not adopt the clear ({e}); it still holds the rows and would rewrite them on its next persist",
                            path.display()
                        ),
                    }),
                ))
            }
        },
        // No store registered in this process: the file WAS the whole state,
        // so deleting it is the whole clear.
        None => (false, None),
    };
    info!(
        "test_fixtures: cleared lifecycle store path={} removed={} removed_wal={} reloaded={} in_memory={:?}",
        path.display(),
        removed,
        removed_wal,
        reloaded,
        in_memory_records,
    );
    Ok(Json(ClearLifecycleResponse {
        success: true,
        removed,
        removed_wal,
        marker_removed,
        path: path.display().to_string(),
        reloaded,
        in_memory_records,
    }))
}

// =============================================================================
// /ui-bridge/test/coord-mcp/seed-agent-token  (+ agent-token read-back)
// =============================================================================
//
// The agent-proxy refresh path (runner #592) holds each spawned agent's live JWT
// in a process-global `AGENT_TOKENS` slot (`coord_mcp.rs`), refreshed by
// `agent_token::maybe_refresh` off the slot's BOOKKEEPING `exp` (not the JWT's
// own exp claim). These seams let a test drive that path from OUTSIDE the spawn
// flow:
//   - seed-agent-token: build a `TokenSlot { token, jti: nil, exp }` from a real
//     (still-valid) JWT plus a deliberately-short bookkeeping `exp`, register it
//     under `agent_id`, and register an Agent-bound proxy nonce for `workdir`.
//     Returns the nonce. A short `exp` makes `maybe_refresh` fire immediately
//     while the real token still authenticates the refresh POST.
//   - agent-token (GET): observe the slot's `exp` / `jti` / `ttl_secs` so a test
//     can prove a refresh rotated the slot. NEVER returns the token string.

#[derive(Debug, Clone, Deserialize)]
pub struct SeedAgentTokenRequest {
    pub agent_id: Uuid,
    /// The real (still-valid) agent JWT to install in the slot. Untouched — only
    /// the bookkeeping `exp` below drives the refresh decision.
    pub jwt: String,
    /// Bookkeeping `exp` (unix seconds) to stamp into the slot. Pass a value near
    /// `now` to make the refresh boundary fire immediately even though `jwt` is
    /// still valid for hours.
    pub jwt_exp: i64,
    /// Session workdir the Agent-bound proxy nonce is provisioned for.
    pub workdir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SeedAgentTokenResponse {
    pub success: bool,
    pub nonce: String,
}

async fn seed_agent_token_handler(
    Json(req): Json<SeedAgentTokenRequest>,
) -> Result<Json<SeedAgentTokenResponse>, (StatusCode, Json<InjectSessionError>)> {
    if req.jwt.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(InjectSessionError {
                success: false,
                error: "jwt must not be empty".to_string(),
            }),
        ));
    }
    if req.workdir.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(InjectSessionError {
                success: false,
                error: "workdir must not be empty".to_string(),
            }),
        ));
    }

    let slot = Arc::new(tokio::sync::RwLock::new(crate::agent_token::TokenSlot {
        token: req.jwt.clone(),
        jti: Uuid::nil(),
        exp: req.jwt_exp,
        ..Default::default()
    }));
    crate::coord_mcp::register_agent_token(req.agent_id, slot);
    let nonce = crate::coord_mcp::register_agent_proxy_nonce(&req.workdir, req.agent_id);

    info!(
        "test_fixtures: seeded agent token agent_id={} exp={} workdir={} (agent-bound proxy nonce minted)",
        req.agent_id, req.jwt_exp, req.workdir,
    );

    Ok(Json(SeedAgentTokenResponse {
        success: true,
        nonce,
    }))
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentTokenView {
    pub present: bool,
    /// Bookkeeping expiry (unix seconds). `None` when the slot is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exp: Option<i64>,
    /// Slot `jti` as a string. `None` when the slot is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    /// Seconds until the bookkeeping `exp` from now (may be negative). `None`
    /// when the slot is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<i64>,
}

async fn agent_token_view_handler(
    axum::extract::Path(agent_id): axum::extract::Path<Uuid>,
) -> Json<AgentTokenView> {
    match crate::coord_mcp::lookup_agent_token(agent_id) {
        Some(slot) => {
            let guard = slot.read().await;
            let now = chrono::Utc::now().timestamp();
            Json(AgentTokenView {
                present: true,
                exp: Some(guard.exp),
                jti: Some(guard.jti.to_string()),
                ttl_secs: Some(guard.ttl_secs(now)),
            })
        }
        None => Json(AgentTokenView {
            present: false,
            exp: None,
            jti: None,
            ttl_secs: None,
        }),
    }
}

// =============================================================================
// /ui-bridge/test/append-transcript-record
// =============================================================================
//
// R1 of `2026-08-26-prompts-panel-manual-test-remediation`.
//
// The per-zone "my prompts" panel polls `transcript_read_user_prompts` every 5s
// and re-renders what changed. That LIVE-UPDATE arm was the one check the
// manual-test run could not make, because there is no cheap way to make Claude
// append to its own transcript on demand: a real prompt costs an API-billed
// turn, and a slash command only helps if it files a `user` record. `/status`
// was the obvious candidate and files NONE — measured, the terminal's byte
// count moved 5144 → 8247 while the panel's prompt count stayed at 4, so the
// input landed and the transcript genuinely did not change.
//
// This route makes the append deterministic instead: it writes ONE synthetic
// record into a named session's JSONL, so the poll has something to observe.
//
// ## It writes the path the reader OPENS — it does not re-derive it
//
// [`crate::terminal::transcript::read_user_prompts`] builds
// `<config_dir>/projects/<encoded(project_path)>/<session_id>.jsonl`, where the
// encoding is `encode_project_path` (crate-private). The public handle onto the
// same construction is [`crate::terminal::transcript::session_transcript_path`],
// which this route calls. Nothing here reimplements the encoding, so a change
// to it cannot silently split the writer from the reader.
//
// ## The record kinds are exactly the distinctions the RUST reader makes
//
// `read_user_prompts` keeps a record only if it is `type:"user"`, carries none
// of the three machine flags (`is_machine_authored_user_record`), and yields
// text through `parse_user_record`. So a fixture that can only write a clean
// prompt cannot exercise the filter at all. [`TranscriptRecordKind`] spans it:
//
// | kind | shape written | reader's verdict |
// |------|---------------|------------------|
// | `prompt` (default) | plain `user` record, string content | SURFACED |
// | `meta_expansion` | `user` + `"isMeta":true` | dropped |
// | `compact_summary` | `user` + `"isCompactSummary":true` | dropped |
// | `sidechain` | `user` + `"isSidechain":true` | dropped |
// | `tool_result` | `user`, content `[{"type":"tool_result",…}]` | dropped (no text block) |
// | `assistant` | `type:"assistant"` | dropped (wrong record type) |
//
// `<task-notification>` is deliberately ABSENT from that list. That filter is
// TypeScript-side (`src/components/terminal/sessionPrompts.ts`), applied to the
// text the Rust reader has already surfaced — so a Rust knob for it would be a
// knob for a filter this code does not own. To exercise it, write a `prompt`
// whose `text` IS a task notification; the Rust reader will surface it (that is
// correct) and the TS envelope normalizer is then the thing under test.
//
// ## The mtime is MOVED, not hoped for
//
// The reader short-circuits: `since_mtime_ms == mtime_ms` returns
// `{unchanged: true, prompts: []}` without parsing. An append that lands inside
// the same millisecond tick as the caller's last read is therefore INVISIBLE to
// the panel — the fixture would report success and the poll would show nothing,
// which is precisely the failure this route exists to rule out. So the write is
// followed by [`ensure_mtime_moved`], which re-stats and, if the mtime did not
// move, sets it forward explicitly (escalating deltas) and re-stats again to
// VERIFY. A file whose mtime refuses to move is a 500, never a success.
//
// The guarantee is *strictly greater than* the pre-call mtime, not merely
// *different from* it: a bump lands the mtime a hair ahead of the wall clock,
// so the next append's natural mtime can be BEHIND it, and "different" would be
// satisfied by moving BACKWARDS onto a value the poller had already seen.
//
// The post-write `mtime_ms` comes back in the response in the SAME unit and
// epoch as `UserPromptsResult::mtime_ms`, so a caller hands it straight back as
// `since_mtime_ms` and asserts on the change instead of sleeping on it.
//
// ## The response carries the READER's verdict, not the fixture's opinion
//
// `visible_to_reader` / `prompts_after` are produced by calling
// `read_user_prompts` on the file this route just wrote — not by restating the
// table above in code. A fixture that predicted visibility from its own `kind`
// mapping would keep passing after the reader's filter changed underneath it,
// which is the exact drift a test seam must not have.
//
// ## Wire convention
//
// Request and response are snake_case (no `rename_all`), deliberately: the
// request body IS `read_user_prompts`'s parameter list (`config_dir`,
// `project_path`, `session_id`), and `mtime_ms` matches `UserPromptsResult`'s
// field name byte-for-byte so the round-trip needs no mental translation.

/// Which record shape to append. See the table in this section's header for
/// what the reader does with each.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRecordKind {
    /// A plain operator-typed prompt — the only kind the reader surfaces.
    #[default]
    Prompt,
    /// A slash-command EXPANSION (`isMeta`). Claude Code files the entire skill
    /// body under the `user` role; the flag is the only marker.
    MetaExpansion,
    /// A post-`/compact` continuation summary (`isCompactSummary`).
    CompactSummary,
    /// A subagent turn (`isSidechain`).
    Sidechain,
    /// A tool result: a `user` record whose content array holds no `text`
    /// block, so `parse_user_record` yields nothing.
    ToolResult,
    /// An assistant turn — filtered on record TYPE rather than on a flag.
    Assistant,
}

impl TranscriptRecordKind {
    /// Placeholder text used when the caller supplies none, chosen so each
    /// record still LOOKS like the thing it is standing in for.
    fn default_text(self) -> &'static str {
        match self {
            Self::Prompt => "fixture prompt",
            Self::MetaExpansion => {
                "<command-name>/fixture</command-name>\n# Fixture skill body\n\nMachine-authored."
            }
            Self::CompactSummary => {
                "This session is being continued from a previous conversation that ran out of context."
            }
            Self::Sidechain => "fixture subagent turn",
            Self::ToolResult => "fixture tool output",
            Self::Assistant => "fixture assistant reply",
        }
    }
}

/// Body of `POST /ui-bridge/test/append-transcript-record`.
///
/// The first three fields are `read_user_prompts`'s own parameters — give it
/// the same triple the panel is polling and the append lands where the panel
/// will look.
#[derive(Debug, Clone, Deserialize)]
pub struct AppendTranscriptRecordRequest {
    /// Claude config dir root — the `<config_dir>` of
    /// `<config_dir>/projects/<encoded project>/<session_id>.jsonl`.
    pub config_dir: String,
    /// Unencoded project path (e.g. `D:\qontinui-root\qontinui-runner`). The
    /// encoding is applied by `session_transcript_path`, never here.
    pub project_path: String,
    /// Session id — becomes the JSONL's file stem.
    pub session_id: String,
    /// Which shape to write. Defaults to `prompt`.
    #[serde(default)]
    pub kind: TranscriptRecordKind,
    /// The record's text. Defaults to a per-kind placeholder, so the triple
    /// plus a `kind` is a complete body.
    #[serde(default)]
    pub text: Option<String>,
    /// Record uuid. Defaults to a fresh v4; the response echoes whichever was
    /// used so a caller can pin the exact record the reader returns.
    #[serde(default)]
    pub uuid: Option<String>,
    /// ISO 8601 timestamp. Defaults to now.
    #[serde(default)]
    pub timestamp: Option<String>,
    /// Truncate the transcript before appending. `false` (the default) appends.
    ///
    /// This is what lets repeated calls SEED a whole transcript from a known
    /// empty state — `reset` once, then append one record per kind — without a
    /// second route to clear the file.
    #[serde(default)]
    pub reset: bool,
}

/// Response of `POST /ui-bridge/test/append-transcript-record`.
#[derive(Debug, Clone, Serialize)]
pub struct AppendTranscriptRecordResponse {
    pub success: bool,
    /// Absolute path written — the path `read_user_prompts` opens for this
    /// triple, so a caller can assert the two agree without re-deriving the
    /// project-path encoding.
    pub path: String,
    /// Post-write mtime, in the same unit and epoch as
    /// `UserPromptsResult::mtime_ms`. Hand it back as `since_mtime_ms`.
    pub mtime_ms: u64,
    /// The file's mtime BEFORE this call, or `None` when it did not exist.
    /// Present so the caller can check the move itself rather than trusting
    /// that it happened.
    pub previous_mtime_ms: Option<u64>,
    /// Whether the mtime had to be pushed forward explicitly because the write
    /// landed inside the previous mtime's tick. Diagnostic only — either way a
    /// 200 guarantees `mtime_ms` is strictly greater than `previous_mtime_ms`.
    pub mtime_bumped: bool,
    /// The uuid of the appended record.
    pub uuid: String,
    /// The kind written, echoed back.
    pub kind: TranscriptRecordKind,
    /// Whether `read_user_prompts` actually surfaces this record — measured by
    /// re-reading the file through the real reader, not predicted from `kind`.
    pub visible_to_reader: bool,
    /// How many prompts the reader surfaces from the file after this append —
    /// i.e. how many cards the panel should render.
    pub prompts_after: usize,
    /// Total non-empty JSONL lines after this append. Confirms an append did
    /// not clobber the file.
    pub records_after: usize,
    /// Whether this call created the transcript file.
    pub created: bool,
}

/// Escalating deltas (millis) tried when the post-write mtime has not moved.
///
/// The first two cover a sub-millisecond-granularity filesystem writing twice
/// inside one tick; the rest cover coarse-granularity ones (some network and
/// FAT-derived filesystems quantize to 1s or 2s), so this does not silently
/// give up on the exact platforms where the collision is most likely.
const MTIME_BUMP_DELTAS_MS: [u64; 6] = [1, 2, 10, 100, 1_000, 2_000];

/// The file's mtime in millis since the Unix epoch, matching how
/// `read_user_prompts` computes the value it compares against.
fn transcript_mtime_ms(path: &Path) -> Result<u64, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("could not stat {}: {e}", path.display()))?;
    Ok(meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0))
}

/// Guarantee the transcript's mtime is strictly GREATER than `previous_ms`, so
/// the reader's `since_mtime_ms == mtime_ms` short-circuit cannot swallow this
/// append.
///
/// Returns `(mtime_ms, bumped)`. A write on a fast filesystem can land inside
/// the same millisecond as the caller's last read, so "we wrote, therefore it
/// changed" is not sound — this re-stats, and on a collision pushes the mtime
/// forward explicitly and re-stats to VERIFY rather than assuming the set took.
///
/// The contract is *strictly greater*, not merely *different*: a bump lands the
/// mtime slightly ahead of the wall clock, so the NEXT append's natural mtime
/// can be BEHIND it. "Different" would then be satisfied by going backwards
/// onto a value the caller had already seen — which is exactly a missed poll.
fn ensure_mtime_moved(path: &Path, previous_ms: Option<u64>) -> Result<(u64, bool), String> {
    let observed = transcript_mtime_ms(path)?;
    // A 0 mtime means the platform gave us no modification time at all. The
    // reader treats that as "always changed" (it refuses to let an unknown
    // masquerade as a match), so the short-circuit cannot bite and there is
    // nothing here to bump.
    if observed == 0 {
        return Ok((0, false));
    }
    let Some(previous) = previous_ms else {
        return Ok((observed, false));
    };
    if observed > previous {
        return Ok((observed, false));
    }
    for delta in MTIME_BUMP_DELTAS_MS {
        let target = std::time::UNIX_EPOCH
            + std::time::Duration::from_millis(previous.saturating_add(delta));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| format!("could not reopen {} to move its mtime: {e}", path.display()))?;
        file.set_modified(target)
            .map_err(|e| format!("could not set the mtime on {}: {e}", path.display()))?;
        drop(file);
        let after = transcript_mtime_ms(path)?;
        if after > previous {
            return Ok((after, true));
        }
    }
    Err(format!(
        "the mtime of {} would not move past {}ms after {} attempts — the reader's \
         since_mtime_ms short-circuit would swallow this append, so reporting success \
         here would be a lie",
        path.display(),
        previous,
        MTIME_BUMP_DELTAS_MS.len(),
    ))
}

/// Whether a newline must be written before the record so the file stays JSONL.
///
/// Reads the last byte rather than the whole file: a real transcript reaches
/// 10 MB, and this runs on every append.
fn transcript_needs_leading_newline(path: &Path) -> Result<bool, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("could not open {}: {e}", path.display())),
    };
    let len = file
        .metadata()
        .map_err(|e| format!("could not stat {}: {e}", path.display()))?
        .len();
    if len == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))
        .map_err(|e| format!("could not seek in {}: {e}", path.display()))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)
        .map_err(|e| format!("could not read the last byte of {}: {e}", path.display()))?;
    Ok(last[0] != b'\n')
}

/// Build the JSONL record for `kind`. Every shape here is one Claude Code
/// actually writes — the flags are its own, and the reader filters on exactly
/// these and nothing else.
fn build_transcript_record(
    kind: TranscriptRecordKind,
    uuid: &str,
    timestamp: &str,
    text: &str,
) -> serde_json::Value {
    // The flag key is chosen at runtime, so it is inserted rather than written
    // as a `json!` literal key.
    let flagged = |flag: &str| {
        let mut value = serde_json::json!({
            "type": "user",
            "uuid": uuid,
            "timestamp": timestamp,
            "message": {"role": "user", "content": text},
        });
        value
            .as_object_mut()
            .expect("json! built an object")
            .insert(flag.to_string(), serde_json::Value::Bool(true));
        value
    };
    match kind {
        TranscriptRecordKind::Prompt => serde_json::json!({
            "type": "user",
            "uuid": uuid,
            "timestamp": timestamp,
            "message": {"role": "user", "content": text},
        }),
        TranscriptRecordKind::MetaExpansion => flagged("isMeta"),
        TranscriptRecordKind::CompactSummary => flagged("isCompactSummary"),
        TranscriptRecordKind::Sidechain => flagged("isSidechain"),
        TranscriptRecordKind::ToolResult => serde_json::json!({
            "type": "user",
            "uuid": uuid,
            "timestamp": timestamp,
            "message": {"role": "user", "content": [{
                "type": "tool_result",
                "tool_use_id": format!("toolu_{uuid}"),
                "content": text,
            }]},
        }),
        TranscriptRecordKind::Assistant => serde_json::json!({
            "type": "assistant",
            "uuid": uuid,
            "timestamp": timestamp,
            "message": {
                "role": "assistant",
                "model": "claude-fixture",
                "content": [{"type": "text", "text": text}],
            },
        }),
    }
}

/// Core of the route, split out the way `seed_lifecycle_store_at` is: the
/// handler is a thin wrapper, and the unit tests drive THIS plus the real
/// reader so they pin the consequence rather than the write.
fn append_transcript_record_core(
    req: &AppendTranscriptRecordRequest,
) -> Result<AppendTranscriptRecordResponse, (StatusCode, String)> {
    let bad = |msg: String| (StatusCode::BAD_REQUEST, msg);

    let config_dir = req.config_dir.trim();
    let project_path = req.project_path.trim();
    let session_id = req.session_id.trim();
    if config_dir.is_empty() {
        return Err(bad("config_dir must not be empty".to_string()));
    }
    if project_path.is_empty() {
        return Err(bad("project_path must not be empty".to_string()));
    }
    if session_id.is_empty() {
        return Err(bad("session_id must not be empty".to_string()));
    }
    // `session_id` is interpolated straight into a FILENAME, so a separator or
    // a `..` in it writes outside the transcript dir. Cheap to reject, and the
    // reader could never have opened such a path anyway.
    if session_id.contains(['/', '\\', ':']) || session_id.contains("..") {
        return Err(bad(format!(
            "session_id {session_id:?} must be a bare file stem — it is interpolated \
             into <session_id>.jsonl, so path separators and `..` are refused"
        )));
    }

    let config_root = std::path::PathBuf::from(config_dir);
    // The ONE construction the reader uses. Do not re-derive it here.
    let path = crate::terminal::transcript::session_transcript_path(
        &config_root,
        project_path,
        session_id,
    );

    let existed = path.exists();
    let previous_mtime_ms = if existed {
        Some(transcript_mtime_ms(&path).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?)
    } else {
        None
    };

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not create {}: {e}", parent.display()),
            )
        })?;
    }
    if req.reset && existed {
        std::fs::write(&path, b"").map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not truncate {}: {e}", path.display()),
            )
        })?;
    }

    let uuid = req
        .uuid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let timestamp = req
        .timestamp
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
    let text = req
        .text
        .as_deref()
        .unwrap_or_else(|| req.kind.default_text());

    let record = build_transcript_record(req.kind, &uuid, &timestamp, text);
    // Compact, not pretty: JSONL is one record per LINE, and a pretty-printed
    // record would parse as several malformed ones (which the reader skips
    // silently — the append would vanish with no error anywhere).
    let line = serde_json::to_string(&record).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not serialize the record: {e}"),
        )
    })?;
    let lead = transcript_needs_leading_newline(&path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not open {} for append: {e}", path.display()),
            )
        })?;
    let payload = if lead {
        format!("\n{line}\n")
    } else {
        format!("{line}\n")
    };
    file.write_all(payload.as_bytes()).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not append to {}: {e}", path.display()),
        )
    })?;
    file.flush().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not flush {}: {e}", path.display()),
        )
    })?;
    drop(file);

    let (mtime_ms, mtime_bumped) = ensure_mtime_moved(&path, previous_mtime_ms)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    // Ask the REAL reader what it now sees. This is the route's honesty
    // guarantee: `visible_to_reader` is the reader's verdict on the bytes just
    // written, so the fixture cannot drift from the filter it exists to test.
    let seen = crate::terminal::transcript::read_user_prompts(
        &config_root,
        project_path,
        session_id,
        None,
    )
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "appended to {} but the reader could not read it back: {e}",
                path.display()
            ),
        )
    })?;
    let visible_to_reader = seen.prompts.iter().any(|p| p.uuid == uuid);

    let records_after = std::fs::read_to_string(&path)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not re-read {}: {e}", path.display()),
            )
        })?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count();

    Ok(AppendTranscriptRecordResponse {
        success: true,
        path: path.display().to_string(),
        mtime_ms,
        previous_mtime_ms,
        mtime_bumped,
        uuid,
        kind: req.kind,
        visible_to_reader,
        prompts_after: seen.prompts.len(),
        records_after,
        created: !existed,
    })
}

async fn append_transcript_record_handler(
    Json(req): Json<AppendTranscriptRecordRequest>,
) -> Result<Json<AppendTranscriptRecordResponse>, (StatusCode, Json<InjectSessionError>)> {
    match append_transcript_record_core(&req) {
        Ok(resp) => {
            info!(
                "test_fixtures: appended transcript record path={} kind={:?} uuid={} \
                 mtime_ms={} bumped={} visible={} prompts_after={}",
                resp.path,
                resp.kind,
                resp.uuid,
                resp.mtime_ms,
                resp.mtime_bumped,
                resp.visible_to_reader,
                resp.prompts_after,
            );
            Ok(Json(resp))
        }
        Err((code, error)) => Err((
            code,
            Json(InjectSessionError {
                success: false,
                error,
            }),
        )),
    }
}

// =============================================================================
// Routes
// =============================================================================

/// Mount `/ui-bridge/test/*` endpoints.
///
/// Caller (`mcp_api::create_router`) merges this router under the same
/// cfg-gate so the routes only exist on debug or `--features test-fixtures`
/// builds. The path prefix mirrors `/ui-bridge/sdk/*` and friends so it
/// stays clearly off the production `/control/*` surface.
pub fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        .route(
            "/ui-bridge/test/inject-session",
            post(inject_session_handler),
        )
        .route(
            "/ui-bridge/test/clear-sessions",
            post(clear_sessions_handler),
        )
        .route(
            "/ui-bridge/test/clear-injected",
            post(clear_injected_handler),
        )
        .route(
            "/ui-bridge/test/seed-terminal-scenario",
            post(seed_scenario_handler),
        )
        .route("/ui-bridge/test/inject-errors", post(inject_errors_handler))
        .route(
            "/ui-bridge/test/seed-error-scenario",
            post(seed_error_scenario_handler),
        )
        .route(
            "/ui-bridge/test/force-identity-evidence",
            post(force_identity_evidence_handler),
        )
        .route(
            "/ui-bridge/test/seed-lifecycle-store",
            post(seed_lifecycle_store_handler),
        )
        .route(
            "/ui-bridge/test/list-lifecycle-open",
            post(list_lifecycle_open_handler),
        )
        .route(
            "/ui-bridge/test/clear-lifecycle-store",
            post(clear_lifecycle_store_handler),
        )
        .route(
            "/ui-bridge/test/coord-mcp/seed-agent-token",
            post(seed_agent_token_handler),
        )
        .route(
            "/ui-bridge/test/coord-mcp/agent-token/{agent_id}",
            get(agent_token_view_handler),
        )
        .route(
            "/ui-bridge/test/append-transcript-record",
            post(append_transcript_record_handler),
        )
        .route(
            "/ui-bridge/test/open-bound-terminal",
            post(open_bound_terminal_handler),
        )
        .route(
            "/ui-bridge/test/seed-pending-message",
            post(seed_pending_message_handler),
        )
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// Tests in this module all touch the shared `registry()` singleton, so
    /// they must run serially to avoid stomping on each other's clear/insert
    /// sequences (cargo runs tests in parallel by default). A test-only
    /// mutex serializes them without forcing the suite-wide `--test-threads=1`.
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// F2: every inject body printed in this module's CONSUMER CONTRACT table
    /// must actually POST. The table once showed abbreviated bodies with no
    /// `task_run_id` and no `name`, both REQUIRED — so a
    /// verification agent copying a documented body got a deserialize failure
    /// before any fixture logic ran.
    ///
    /// The bodies are read back OUT of this file's own doc comment rather than
    /// restated here, so the test cannot pass while the documentation it is
    /// vouching for says something else.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn every_documented_inject_body_is_postable() {
        let src = include_str!("test_fixtures.rs");
        let bodies: Vec<&str> = src
            .lines()
            .filter(|l| l.starts_with("//! |") && l.contains("\"activity\":"))
            .filter_map(|l| {
                let start = l.find("`{")?;
                let end = l.rfind("}`")?;
                Some(&l[start + 1..end + 1])
            })
            .collect();
        assert_eq!(
            bodies.len(),
            5,
            "the contract table documents one body per StatusStrip bucket;              found {bodies:?}"
        );

        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        for body in bodies {
            let req: InjectSessionRequest = serde_json::from_str(body)
                .unwrap_or_else(|e| panic!("documented body does not deserialize: {body} — {e}"));
            // …and it must also survive the validation guards the same doc
            // describes, i.e. reach a 200 rather than a 400.
            insert_session(req).unwrap_or_else(|(code, err)| {
                panic!("documented body {body} → {code}: {}", err.error)
            });
        }
        clear_all_sessions();
    }

    // =========================================================================
    // Phase 3 / F2: release-build gate regression canaries.
    //
    // A full `cargo build --release` (no `test-fixtures`) that asserts the seam
    // is absent from the binary costs ~30 min and this repo's CI deliberately
    // ships NO release leg (ci.yml builds `--debug --no-bundle`). So instead of
    // a binary-string grep we anchor the gate at SOURCE level: these tests
    // `include_str!` the three files that carry the cfg gate and assert each
    // anchor is still present, in the right place. They FAIL the moment anyone
    // deletes the `#![cfg(...)]` from this module, the `#[cfg(...)]` from the
    // `pub mod test_fixtures` declaration in `mcp/mod.rs`, or the `#[cfg(...)]`
    // from the `routes()` merge in `mcp_api.rs` — which is exactly the
    // regression that would leak the debug seam into a release build.
    //
    // These compile only inside the already-cfg-gated module, so they vanish
    // from a release build alongside the seam they protect — but CI runs the
    // debug test leg, where they execute every PR. A complementary CI step
    // (ci.yml `seam-gate` job) greps the same anchors so the assertion holds
    // even if this whole module is ever removed.

    /// The cfg gate must be the FIRST non-comment, non-blank line of this
    /// module. An inner attribute (`#![cfg(...)]`) only gates the whole module
    /// when it precedes every item; if a refactor moves a `use` or item above
    /// it, the inner attribute becomes a hard compile error — but a subtler
    /// regression (someone replacing `#![cfg(...)]` with a narrower
    /// `#[cfg(test)]` on the tests only, leaving the module ungated) would
    /// silently ship the seam. Pin the exact line.
    #[test]
    fn module_cfg_gate_is_first_non_comment_line() {
        let src = include_str!("test_fixtures.rs");
        let first_significant = src
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("//"))
            .expect("module must have a non-comment line");
        assert_eq!(
            first_significant, r#"#![cfg(any(debug_assertions, feature = "test-fixtures"))]"#,
            "the module-level cfg gate must remain the first significant line of \
             test_fixtures.rs — without it the debug seam compiles into release builds",
        );
    }

    /// The `pub mod test_fixtures;` declaration in `mcp/mod.rs` must carry the
    /// matching cfg attribute on the line immediately above it.
    #[test]
    fn mod_declaration_is_cfg_gated() {
        let src = include_str!("mod.rs");
        let lines: Vec<&str> = src.lines().map(str::trim).collect();
        let decl_idx = lines
            .iter()
            .position(|l| *l == "pub mod test_fixtures;")
            .expect("mcp/mod.rs must declare `pub mod test_fixtures;`");
        assert!(
            decl_idx > 0
                && lines[decl_idx - 1]
                    == r#"#[cfg(any(debug_assertions, feature = "test-fixtures"))]"#,
            "`pub mod test_fixtures;` in mcp/mod.rs must be immediately preceded by the \
             cfg gate — without it the module ships in release builds",
        );
    }

    /// The `routes()` merge in the `mcp_api` module (whichever of its files
    /// holds it — [`crate::mcp_api::mcp_api_source_files`]) must carry the
    /// matching cfg attribute on the line immediately above it, IN THE SAME
    /// FILE: the line above a file's first line is not "above" it, so the
    /// files are searched one at a time and never as a concatenation.
    /// Production text only ([`crate::mcp_api::production_files`]), so a test
    /// quoting the call cannot stand in for it.
    #[test]
    fn mcp_api_routes_merge_is_cfg_gated() {
        let files = crate::mcp_api::production_files(&crate::mcp_api::mcp_api_source_files());
        // (file, whether the line above it in THAT file is the gate)
        let mut merges: Vec<(&str, bool)> = Vec::new();
        for (rel, text) in &files {
            let lines: Vec<&str> = text.lines().map(str::trim).collect();
            for (i, line) in lines.iter().enumerate() {
                if line.contains("crate::mcp::test_fixtures::routes()") {
                    let gated = i > 0
                        && lines[i - 1]
                            == r#"#[cfg(any(debug_assertions, feature = "test-fixtures"))]"#;
                    merges.push((rel.as_str(), gated));
                }
            }
        }
        assert!(
            merges.len() == 1,
            "the mcp_api module must merge the test-fixtures routes exactly once; found \
             {merges:?}"
        );
        let (rel, gated) = merges[0];
        assert!(
            gated,
            "the test_fixtures::routes() merge in {rel} must be immediately preceded \
             by the cfg gate — without it the debug routes mount in release builds",
        );
    }

    /// Regression canary: every `/ui-bridge/test/*` route this seam exposes
    /// must stay wired in `routes()`. Asserting the literal path strings appear
    /// in this module's source guards against a silent route deletion that
    /// would break the acceptance harness without any compile error.
    #[test]
    fn all_test_routes_remain_wired() {
        let src = include_str!("test_fixtures.rs");
        for route in [
            "/ui-bridge/test/inject-session",
            "/ui-bridge/test/clear-sessions",
            "/ui-bridge/test/clear-injected",
            "/ui-bridge/test/seed-terminal-scenario",
            "/ui-bridge/test/inject-errors",
            "/ui-bridge/test/seed-error-scenario",
            "/ui-bridge/test/force-identity-evidence",
            "/ui-bridge/test/seed-lifecycle-store",
            "/ui-bridge/test/list-lifecycle-open",
            "/ui-bridge/test/clear-lifecycle-store",
            "/ui-bridge/test/coord-mcp/seed-agent-token",
            "/ui-bridge/test/coord-mcp/agent-token/{agent_id}",
            "/ui-bridge/test/append-transcript-record",
            "/ui-bridge/test/open-bound-terminal",
            "/ui-bridge/test/seed-pending-message",
        ] {
            assert!(
                src.contains(&format!("\"{route}\"")),
                "route {route} must remain wired in test_fixtures::routes()",
            );
        }
    }

    // =======================================================================
    // Injected ERROR EVENTS seam (manual-test-loop iter 16)
    //
    // The surface these make observable: three iterations could not verify an
    // Error Monitor defect because nothing in the runner inserted into
    // `error_events`, and the two alternatives (writing the SHARED PostgreSQL
    // directly, mutating global log-source settings) were correctly refused.
    // =======================================================================

    fn err(message: &str, status: &str, severity: &str) -> InjectErrorRequest {
        InjectErrorRequest {
            message: message.to_string(),
            severity: Some(severity.to_string()),
            status: Some(status.to_string()),
            log_source_name: Some("unit".to_string()),
            error_type: Some("UnitError".to_string()),
            stack_trace: None,
            file_path: None,
            line_number: None,
            task_run_id: None,
            occurrence_count: None,
            signature_hash: None,
        }
    }

    /// The core round trip: a seeded `recurring` error reaches the merge point
    /// that `query_error_events` uses, and `clear-injected` removes it.
    #[test]
    fn a_seeded_recurring_error_merges_and_then_tears_down() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        let ids = insert_errors(&[err("boom", "recurring", "error")]);
        assert_eq!(ids.len(), 1);
        assert!(ids[0] < 0, "injected ids must be negative, got {}", ids[0]);

        let merged = merge_with_injected_errors(
            Vec::new(),
            &crate::error_monitor::types::ErrorQuery::default(),
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].message, "boom");
        assert_eq!(merged[0].status, ErrorStatus::Recurring);
        assert_eq!(merged[0].occurrence_count, 1);

        // TEARDOWN through the EXISTING clear route's shared core.
        let cleared = clear_all_errors();
        assert_eq!(cleared, 1);
        assert!(
            merge_with_injected_errors(
                Vec::new(),
                &crate::error_monitor::types::ErrorQuery::default()
            )
            .is_empty(),
            "clear-injected must remove every injected error"
        );
    }

    /// Real rows are APPENDED to, never replaced — a fixture that hid real
    /// rows would make the page lie about the machine's actual state.
    #[test]
    fn injected_errors_append_to_real_ones() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        let real = vec![project_injected_error(
            &err("real", "new", "error"),
            42,
            "t0",
        )];
        insert_errors(&[err("fake", "new", "error")]);

        let merged =
            merge_with_injected_errors(real, &crate::error_monitor::types::ErrorQuery::default());
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, 42, "the real row must come first and survive");
        assert!(merged[1].id < 0);

        clear_all_errors();
    }

    /// The filter arm is load-bearing: an injected row must never be MORE
    /// visible than a stored one. Without this the overlay would leak into
    /// every filtered view and make a filter look broken.
    #[test]
    fn an_injected_error_obeys_the_callers_query_filters() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        insert_errors(&[
            err("critical one", "new", "critical"),
            err("warning one", "new", "warning"),
        ]);

        let only_critical = crate::error_monitor::types::ErrorQuery {
            severity: Some(vec![ErrorSeverity::Critical]),
            ..Default::default()
        };
        let merged = merge_with_injected_errors(Vec::new(), &only_critical);
        assert_eq!(
            merged.len(),
            1,
            "the severity filter must exclude the warning"
        );
        assert_eq!(merged[0].message, "critical one");

        let wrong_source = crate::error_monitor::types::ErrorQuery {
            log_source_name: Some("not-unit".to_string()),
            ..Default::default()
        };
        assert!(
            merge_with_injected_errors(Vec::new(), &wrong_source).is_empty(),
            "the log-source filter must exclude injected rows too"
        );

        clear_all_errors();
    }

    /// The summary must agree with the list — otherwise the page renders
    /// "0 errors" above a list of three.
    #[test]
    fn the_summary_counts_the_injected_errors() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        insert_errors(&[
            err("a", "new", "critical"),
            err("b", "recurring", "error"),
            // A RESOLVED row must NOT inflate the unresolved-scoped counters —
            // the real summary scopes them with `AND status IN (...)`.
            err("c", "resolved", "error"),
        ]);

        let merged = merge_with_injected_summary(ErrorSummary::default());
        assert_eq!(merged.total, 3);
        assert_eq!(merged.unresolved_count, 2);
        assert_eq!(merged.critical_count, 1);
        assert_eq!(
            merged.error_count, 1,
            "the resolved error must not be counted"
        );
        assert_eq!(merged.new_count, 1);
        assert!(merged.has_actionable_errors);
        assert_eq!(merged.by_status.get("recurring"), Some(&1));

        clear_all_errors();
    }

    // =======================================================================
    // Manual-test-loop iteration 23, item 3 — the injection seam could not
    // express a REPEATED signature.
    //
    // `project_injected_error` forced `signature_hash = "injected-<id>"` and
    // ids are unique by construction, so two injected errors could never
    // share one. Occurrence-bump and the `new -> recurring` promotion are the
    // two behaviours the Error Monitor's dedup exists for, and neither was
    // reachable through the seam — iteration 22 had to drive the real
    // log-ingest path instead.
    // =======================================================================

    /// An error request keyed by an explicit signature.
    fn err_sig(message: &str, status: &str, signature: &str) -> InjectErrorRequest {
        InjectErrorRequest {
            signature_hash: Some(signature.to_string()),
            ..err(message, status, "error")
        }
    }

    /// The measured case: inject the SAME signature twice -> one row, occ 2,
    /// promoted to `recurring`.
    #[test]
    fn two_injects_sharing_a_signature_become_one_recurring_row() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        let first = insert_errors_detailed(&[err_sig("boom", "new", "sig-a")]);
        assert_eq!(first.created, 1);
        assert_eq!(first.bumped, 0);

        let second = insert_errors_detailed(&[err_sig("boom", "new", "sig-a")]);
        assert_eq!(second.created, 0, "the second inject must not create a row");
        assert_eq!(second.bumped, 1);
        // The id is stable across the bump, so a caller can address the row it
        // affected either time.
        assert_eq!(second.ids, first.ids);

        let rows = injected_error_events();
        assert_eq!(rows.len(), 1, "one signature is one row");
        assert_eq!(rows[0].occurrence_count, 2);
        assert_eq!(rows[0].status, ErrorStatus::Recurring);
        assert_eq!(rows[0].signature_hash, "sig-a");

        clear_all_errors();
    }

    /// NEGATIVE CONTROL: two DIFFERENT signatures must stay two rows, each at
    /// occurrence 1 and still `new`. Without this, an implementation that
    /// collapsed everything would pass the test above.
    #[test]
    fn two_different_signatures_stay_two_rows() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        let outcome = insert_errors_detailed(&[
            err_sig("boom", "new", "sig-a"),
            err_sig("boom", "new", "sig-b"),
        ]);
        assert_eq!(outcome.created, 2);
        assert_eq!(outcome.bumped, 0);

        let rows = injected_error_events();
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.occurrence_count, 1);
            assert_eq!(row.status, ErrorStatus::New);
        }
        assert_ne!(rows[0].signature_hash, rows[1].signature_hash);

        clear_all_errors();
    }

    /// SECOND NEGATIVE CONTROL: an inject with NO `signatureHash` keeps the
    /// historical behaviour — one row per request, distinct synthetic
    /// signatures, no promotion. This is what stops the fix regressing every
    /// existing fixture caller.
    #[test]
    fn un_keyed_injects_keep_the_one_row_per_inject_behaviour() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        let outcome =
            insert_errors_detailed(&[err("boom", "new", "error"), err("boom", "new", "error")]);
        assert_eq!(outcome.created, 2);
        assert_eq!(outcome.bumped, 0);

        let rows = injected_error_events();
        assert_eq!(rows.len(), 2, "identical messages are still two rows");
        assert_ne!(
            rows[0].signature_hash, rows[1].signature_hash,
            "the synthetic per-id signature must stay unique"
        );
        assert_eq!(rows[0].status, ErrorStatus::New);
        assert_eq!(rows[1].status, ErrorStatus::New);

        clear_all_errors();
    }

    /// A caller-supplied `occurrenceCount` is ADDED on a bump — the real
    /// pipeline folds in however many sightings the batch carried.
    #[test]
    fn a_bump_adds_the_requests_own_occurrence_count() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        insert_errors(&[InjectErrorRequest {
            occurrence_count: Some(4),
            ..err_sig("boom", "new", "sig-c")
        }]);
        insert_errors(&[InjectErrorRequest {
            occurrence_count: Some(3),
            ..err_sig("boom", "new", "sig-c")
        }]);

        let rows = injected_error_events();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].occurrence_count, 7);

        clear_all_errors();
    }

    /// Promotion is ONE-WAY and only out of `new`. A recurrence must not undo
    /// an operator's acknowledge/resolve — that would be the fixture lying
    /// about a decision a human made.
    #[test]
    fn a_recurrence_does_not_revert_a_human_set_status() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        for status in ["acknowledged", "resolved", "ignored"] {
            clear_all_errors();
            insert_errors(&[err_sig("boom", status, "sig-d")]);
            let before = injected_error_events()[0].status.clone();
            insert_errors(&[err_sig("boom", "new", "sig-d")]);
            let rows = injected_error_events();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].status, before,
                "a recurrence must not revert `{status}`"
            );
            assert_eq!(rows[0].occurrence_count, 2, "but it still counts");
        }

        clear_all_errors();
    }

    /// `last_seen_at` moves on a recurrence; `first_seen_at` does not — the
    /// interval between them IS the recurrence report.
    #[test]
    fn a_bump_moves_last_seen_but_not_first_seen() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        insert_errors(&[err_sig("boom", "new", "sig-e")]);
        let first_seen = injected_error_events()[0].first_seen_at.clone();
        std::thread::sleep(std::time::Duration::from_millis(5));
        insert_errors(&[err_sig("boom", "new", "sig-e")]);

        let row = injected_error_events().remove(0);
        assert_eq!(row.first_seen_at, first_seen, "first_seen_at is immutable");
        // PARSED, not string-compared: chrono's `to_rfc3339` uses AutoSi, so
        // the fractional-second width varies and lexicographic order is not
        // chronological order.
        let parse = |t: &str| {
            chrono::DateTime::parse_from_rfc3339(t)
                .unwrap_or_else(|e| panic!("unparseable timestamp {t}: {e}"))
        };
        assert!(
            parse(&row.last_seen_at) > parse(&first_seen),
            "last_seen_at must advance: {} !> {}",
            row.last_seen_at,
            first_seen
        );

        clear_all_errors();
    }

    /// A blank/whitespace `signatureHash` is treated as absent rather than as
    /// a shared key that would silently merge unrelated injects.
    #[test]
    fn a_blank_signature_hash_is_treated_as_absent() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        let outcome =
            insert_errors_detailed(&[err_sig("a", "new", "   "), err_sig("b", "new", "")]);
        assert_eq!(outcome.created, 2);
        assert_eq!(outcome.bumped, 0);
        let rows = injected_error_events();
        assert_ne!(rows[0].signature_hash, rows[1].signature_hash);

        clear_all_errors();
    }

    /// The bumped row reaches the merge point the page reads — the fix is
    /// worthless if the overlay updates but the rendered list does not.
    #[test]
    fn the_bumped_row_is_what_the_merge_point_serves() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        insert_errors(&[err_sig("boom", "new", "sig-f")]);
        insert_errors(&[err_sig("boom", "new", "sig-f")]);

        let merged = merge_with_injected_errors(
            Vec::new(),
            &crate::error_monitor::types::ErrorQuery::default(),
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].occurrence_count, 2);
        assert_eq!(merged[0].status, ErrorStatus::Recurring);

        let summary = merge_with_injected_summary(ErrorSummary::default());
        assert_eq!(summary.total, 1);
        assert_eq!(summary.by_status.get("recurring"), Some(&1));
        assert_eq!(summary.by_status.get("new"), None);

        clear_all_errors();
    }

    /// `seed-error-scenario` is clear-then-seed, exactly like its terminal
    /// sibling: a second seed must not stack on the first.
    #[test]
    fn the_error_scenario_seeder_clears_before_it_seeds() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_all_errors();

        let first = error_requests_from_counts(&ErrorScenarioCounts {
            new: 2,
            recurring: 1,
            ..Default::default()
        });
        insert_errors(&first);
        assert_eq!(injected_error_events().len(), 3);

        // Second scenario: clear, then seed one.
        let cleared = clear_all_errors();
        assert_eq!(cleared, 3);
        insert_errors(&error_requests_from_counts(&ErrorScenarioCounts {
            critical: 1,
            ..Default::default()
        }));

        let now = injected_error_events();
        assert_eq!(now.len(), 1, "the seeder must not stack scenarios");
        assert_eq!(now[0].severity, ErrorSeverity::Critical);

        clear_all_errors();
    }

    /// The counts vocabulary must actually produce the buckets it names.
    #[test]
    fn the_counts_vocabulary_produces_the_named_buckets() {
        let reqs = error_requests_from_counts(&ErrorScenarioCounts {
            new: 1,
            recurring: 2,
            acknowledged: 1,
            resolved: 1,
            critical: 1,
        });
        assert_eq!(reqs.len(), 6);
        let recurring: Vec<_> = reqs
            .iter()
            .filter(|r| r.status.as_deref() == Some("recurring"))
            .collect();
        assert_eq!(recurring.len(), 2);
        assert_eq!(
            recurring[0].occurrence_count,
            Some(3),
            "a recurring fake needs an occurrence count > 1 or the page's \
             recurrence column renders nothing"
        );
    }

    /// The `identityEvidence` override seam: only the three real
    /// classifications are installable, a blank/absent value clears, and the
    /// previous value is reported back so a gate can restore it.
    #[tokio::test]
    async fn force_identity_evidence_accepts_only_real_classifications() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Start from a known-clear state regardless of what ran before.
        crate::commands::session_info::set_forced_identity_evidence(None);

        let res = force_identity_evidence_handler(Some(Json(ForceIdentityEvidenceRequest {
            evidence: Some("provisional".into()),
        })))
        .await
        .expect("provisional is a real classification");
        assert_eq!(res.0.evidence.as_deref(), Some("provisional"));
        assert_eq!(res.0.previous, None);
        assert_eq!(
            crate::commands::session_info::forced_identity_evidence().as_deref(),
            Some("provisional"),
        );

        // A typo must not install an evidence string the frontend has no
        // branch for — and must not disturb the override already in force.
        let err = force_identity_evidence_handler(Some(Json(ForceIdentityEvidenceRequest {
            evidence: Some("probational".into()),
        })))
        .await
        .expect_err("an unknown classification is a 400");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert_eq!(
            crate::commands::session_info::forced_identity_evidence().as_deref(),
            Some("provisional"),
        );

        // Clearing reports what it replaced.
        let cleared = force_identity_evidence_handler(Some(Json(ForceIdentityEvidenceRequest {
            evidence: None,
        })))
        .await
        .expect("clearing always succeeds");
        assert_eq!(cleared.0.evidence, None);
        assert_eq!(cleared.0.previous.as_deref(), Some("provisional"));
        assert_eq!(
            crate::commands::session_info::forced_identity_evidence(),
            None
        );
    }

    /// Teardown parity: `clear-injected` is the documented one-call teardown,
    /// so it must drop the (process-global, sticky) evidence override too.
    #[tokio::test]
    async fn clear_injected_also_clears_the_evidence_override() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::commands::session_info::set_forced_identity_evidence(Some("provisional".into()));
        let _ = clear_injected_handler().await;
        assert_eq!(
            crate::commands::session_info::forced_identity_evidence(),
            None,
            "clear-injected must clear the identityEvidence override",
        );
    }

    /// Actually BUILD the router. `routes()` panics at construction on a bad
    /// path pattern (e.g. axum 0.8 rejects the legacy `:param` capture syntax
    /// and requires `{param}`) — a failure the source-string canary above and
    /// the direct handler-call tests both miss, because neither constructs the
    /// `Router`. Only a full boot does, which is why this regressed past unit
    /// tests and only surfaced in the runner boot smoke. This test makes the
    /// construction panic a cheap, local `cargo test` failure instead.
    #[test]
    fn routes_construct_without_panic() {
        let _ = routes();
    }

    /// Inject + clear roundtrip exercises every public path in this module
    /// without standing up a full axum server. Cleans up after itself so it
    /// can run alongside other tests that touch the global registry.
    #[tokio::test]
    async fn inject_then_clear_roundtrip() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());

        // Start from a known-empty state — earlier tests in the suite may
        // have inserted entries.
        let _ = clear_sessions_handler().await;

        let req = InjectSessionRequest {
            task_run_id: "fixture-roundtrip-1".to_string(),
            name: "Fixture roundtrip".to_string(),
            location: TestLocation::HiddenHere,
            activity: TestActivity::Working,
            worktree: Some(TestWorktreeInfo {
                id: "wt-roundtrip-1".to_string(),
                path: "C:/tmp/fixture-wt".to_string(),
                branch: "fixture-roundtrip-1-wt".to_string(),
            }),
            project_path: None,
            config_dir: None,
            tab_backed: false,
            quiet_ms: None,
        };

        let resp = inject_session_handler(Json(req))
            .await
            .expect("inject should succeed");
        assert!(resp.success);
        assert_eq!(resp.task_run_id, "fixture-roundtrip-1");
        assert_eq!(resp.session_id, "fixture-roundtrip-1");

        let listed = injected_test_sessions();
        let entry = listed
            .iter()
            .find(|s| s.task_run_id == "fixture-roundtrip-1")
            .expect("entry should be visible after inject");
        assert_eq!(entry.location, TestLocation::HiddenHere);
        assert_eq!(entry.activity, TestActivity::Working);
        assert!(entry.worktree.is_some());

        let cleared = clear_sessions_handler().await;
        assert!(cleared.success);
        assert!(cleared.cleared_count >= 1);
        assert!(injected_test_sessions().is_empty());
    }

    /// Empty / whitespace-only `task_run_id` is rejected with 400 so callers
    /// can't pollute the registry with anonymous entries that
    /// `clear-sessions` then has to enumerate.
    #[tokio::test]
    async fn inject_rejects_empty_task_run_id() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let req = InjectSessionRequest {
            task_run_id: "   ".to_string(),
            name: "still has a name".to_string(),
            location: TestLocation::HiddenHere,
            activity: TestActivity::NoOutputMidTool,
            worktree: None,
            project_path: None,
            config_dir: None,
            tab_backed: false,
            quiet_ms: None,
        };
        let err = inject_session_handler(Json(req))
            .await
            .expect_err("empty id should be rejected");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(!err.1.success);
    }

    /// `merge_with_injected` is the helper `transcript_list_sessions` calls
    /// to weave fakes into the real-session list. This test exercises it in
    /// isolation so we can verify projection without standing up the full
    /// Tauri command + filesystem scan.
    #[tokio::test]
    async fn merge_appends_injected_after_real_with_status_override() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());

        // Start clean so we know exactly what's in the registry.
        let _ = clear_sessions_handler().await;

        // Inject one fake.
        let req = InjectSessionRequest {
            task_run_id: "fixture-merge-1".to_string(),
            name: "Merge target".to_string(),
            location: TestLocation::HiddenHere,
            activity: TestActivity::NeedsYou,
            worktree: None,
            project_path: Some("D:/qontinui-root".to_string()),
            config_dir: None,
            tab_backed: false,
            quiet_ms: None,
        };
        let _ = inject_session_handler(Json(req))
            .await
            .expect("inject should succeed");

        // Pretend we have one real on-disk transcript already.
        let real = crate::terminal::transcript::TranscriptSession {
            session_id: "real-session-abc".to_string(),
            project_path: "D:/qontinui-root".to_string(),
            config_dir: "C:/claude/.claude".to_string(),
            message_count: 42,
            last_modified: "2026-05-03T12:00:00Z".to_string(),
            started_at: Some("2026-05-03T11:00:00Z".to_string()),
            first_message_preview: Some("hello".to_string()),
            has_plans: false,
            display_name: "Real one".to_string(),
            injected_location: None,
            injected_activity: None,
            injected_tab: None,
            resume_name: None,
        };

        let merged = merge_with_injected(vec![real], injected_test_sessions());

        // Real first.
        assert_eq!(merged[0].session_id, "real-session-abc");
        assert!(merged[0].injected_location.is_none());
        assert!(merged[0].injected_activity.is_none());

        // Find the injected fake.
        let fake = merged
            .iter()
            .find(|s| s.session_id == "fixture-merge-1")
            .expect("injected fake should be in merged list");

        // Frontend filter at useSessionManager.ts:498 drops message_count == 0;
        // make sure projection bumps it to a renderable value.
        assert!(
            fake.message_count > 0,
            "fake must pass message_count > 0 filter"
        );
        assert_eq!(
            fake.injected_location.as_deref(),
            Some("hidden-here"),
            "location override must reach the wire"
        );
        assert_eq!(
            fake.injected_activity.as_deref(),
            Some("needs-you"),
            "activity override must reach the wire"
        );
        assert_eq!(fake.display_name, "Merge target");
        assert_eq!(fake.project_path, "D:/qontinui-root");
        // Default config dir should produce the `test-fixture` account label.
        assert!(
            fake.config_dir.contains("test-fixture"),
            "default config_dir should encode the test-fixture account label, got {}",
            fake.config_dir
        );

        // Cleanup so we don't leak into the next test.
        let _ = clear_sessions_handler().await;
    }

    /// Build a `TestSession` directly (bypassing the HTTP handler) so the
    /// projection can be exercised per (activity, tab_backed) combination
    /// without touching the global registry.
    fn make_session(
        activity: TestActivity,
        tab_backed: bool,
        quiet_ms: Option<u64>,
    ) -> TestSession {
        TestSession {
            task_run_id: "proj-test".to_string(),
            session_id: "proj-test".to_string(),
            name: "Projection test".to_string(),
            location: TestLocation::HiddenHere,
            activity,
            worktree: None,
            injected_at: "2026-06-05T00:00:00Z".to_string(),
            project_path: DEFAULT_TEST_PROJECT_PATH.to_string(),
            config_dir: DEFAULT_TEST_CONFIG_DIR.to_string(),
            tab_backed,
            quiet_ms,
        }
    }

    /// Every non-tab-backed activity projects to BOTH short-circuit overrides
    /// (in the frontend's kebab vocabulary) with NO synthetic tab.
    #[test]
    fn project_short_circuit_carries_both_axes_no_tab() {
        for (activity, expected) in [
            (TestActivity::NeedsYou, "needs-you"),
            (TestActivity::WaitingOnLock, "waiting-on-lock"),
            (TestActivity::Working, "working"),
            (TestActivity::IdleAtPrompt, "idle-at-prompt"),
            (TestActivity::NoOutputMidTool, "no-output-mid-tool"),
            (TestActivity::Finished, "finished"),
            (TestActivity::Exited, "exited"),
            (TestActivity::ExitedError, "exited-error"),
            (TestActivity::Unknown, "unknown"),
        ] {
            let projected = project_test_session(&make_session(activity, false, None));
            assert_eq!(
                projected.injected_activity.as_deref(),
                Some(expected),
                "non-tab-backed {activity:?} must carry the activity override",
            );
            assert_eq!(projected.injected_location.as_deref(), Some("hidden-here"));
            assert!(
                projected.injected_tab.is_none(),
                "non-tab-backed {activity:?} must not emit a synthetic tab",
            );
            assert!(projected.message_count > 0);
        }
    }

    /// The location override carries every `TestLocation` verbatim.
    #[test]
    fn project_short_circuit_location_strings_match_frontend() {
        for (location, expected) in [
            (TestLocation::OnScreen, "on-screen"),
            (TestLocation::HiddenHere, "hidden-here"),
            (TestLocation::OutsideRunner, "outside-runner"),
            (TestLocation::OtherDevice, "other-device"),
            (TestLocation::NotRunning, "not-running"),
            (TestLocation::Unknown, "unknown"),
        ] {
            let mut session = make_session(TestActivity::Working, false, None);
            session.location = location;
            assert_eq!(
                project_test_session(&session).injected_location.as_deref(),
                Some(expected)
            );
        }
    }

    /// Tab-backed unknown projects to NO overrides + a live synthetic tab
    /// pre-aged past the 60s staleness floor.
    #[test]
    fn project_tab_backed_unknown_emits_live_pre_aged_tab() {
        let projected = project_test_session(&make_session(TestActivity::Unknown, true, None));
        assert!(
            projected.injected_location.is_none() && projected.injected_activity.is_none(),
            "tab-backed fake must take the real classification path (no override)",
        );
        let spec = projected
            .injected_tab
            .expect("tab-backed unknown must emit a synthetic tab");
        assert!(spec.is_alive, "the silent synthetic tab must be alive");
        assert_eq!(spec.exit_code, None);
        assert_eq!(
            spec.quiet_ms,
            Some(SILENT_TAB_DEFAULT_QUIET_MS),
            "default quiet must be the 61s floor",
        );
    }

    /// A caller-supplied quiet below the floor is clamped up to 61s so the
    /// sweep still marks the tab stale; above the floor is honored.
    #[test]
    fn project_tab_backed_unknown_clamps_quiet_to_floor() {
        let too_small =
            project_test_session(&make_session(TestActivity::Unknown, true, Some(5_000)));
        assert_eq!(
            too_small.injected_tab.unwrap().quiet_ms,
            Some(SILENT_TAB_DEFAULT_QUIET_MS),
            "quiet below the 61s floor must be clamped up",
        );
        let large = project_test_session(&make_session(TestActivity::Unknown, true, Some(120_000)));
        assert_eq!(
            large.injected_tab.unwrap().quiet_ms,
            Some(120_000),
            "quiet above the floor must be honored",
        );
    }

    /// Tab-backed exited / exited-error project to NO overrides + a DEAD
    /// synthetic tab carrying the exit code the classifier reads.
    #[test]
    fn project_tab_backed_exited_emit_dead_tab_with_exit_code() {
        let err = project_test_session(&make_session(TestActivity::ExitedError, true, None));
        assert!(err.injected_activity.is_none());
        let err_spec = err
            .injected_tab
            .expect("exited-error must emit a synthetic tab");
        assert!(
            !err_spec.is_alive,
            "exited-error synthetic tab must be dead"
        );
        assert_eq!(err_spec.exit_code, Some(1), "exit code must be non-zero");
        assert_eq!(err_spec.quiet_ms, None);

        let done = project_test_session(&make_session(TestActivity::Exited, true, None));
        assert!(done.injected_activity.is_none());
        let done_spec = done.injected_tab.expect("exited must emit a synthetic tab");
        assert!(!done_spec.is_alive, "exited synthetic tab must be dead");
        assert_eq!(done_spec.exit_code, Some(0), "exit code must be zero");
        assert_eq!(done_spec.quiet_ms, None);
    }

    fn tab_backed_request(location: TestLocation, activity: TestActivity) -> InjectSessionRequest {
        InjectSessionRequest {
            task_run_id: "tab-backed-bad".to_string(),
            name: "tab backed bad".to_string(),
            location,
            activity,
            worktree: None,
            project_path: None,
            config_dir: None,
            tab_backed: true,
            quiet_ms: None,
        }
    }

    /// `tab_backed` for an activity with no tab-backed mechanism is a 400.
    #[tokio::test]
    async fn inject_rejects_tab_backed_for_short_circuit_activity() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        for activity in [
            TestActivity::NeedsYou,
            TestActivity::WaitingOnLock,
            TestActivity::Working,
            TestActivity::IdleAtPrompt,
            TestActivity::NoOutputMidTool,
            TestActivity::Finished,
        ] {
            let err = inject_session_handler(Json(tab_backed_request(
                TestLocation::HiddenHere,
                activity,
            )))
            .await
            .expect_err(&format!("tab_backed {activity:?} should be rejected"));
            assert_eq!(err.0, StatusCode::BAD_REQUEST);
            assert!(!err.1.success);
            assert!(err.1.error.contains(activity.as_frontend_str()));
        }
    }

    /// `tab_backed` with a location the synthetic tab cannot have is a 400:
    /// the classifier computes `hidden-here` for a tab that sits in no zone.
    #[tokio::test]
    async fn inject_rejects_tab_backed_off_hidden_here() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        for location in [
            TestLocation::OnScreen,
            TestLocation::OutsideRunner,
            TestLocation::OtherDevice,
            TestLocation::NotRunning,
            TestLocation::Unknown,
        ] {
            let err =
                inject_session_handler(Json(tab_backed_request(location, TestActivity::Exited)))
                    .await
                    .expect_err(&format!("tab_backed at {location:?} should be rejected"));
            assert_eq!(err.0, StatusCode::BAD_REQUEST);
            assert!(err.1.error.contains("hidden-here"));
        }
    }

    /// Tab-backed unknown / exited-error / exited all round-trip through the
    /// handler + registry and project with no override.
    #[tokio::test]
    async fn tab_backed_fakes_round_trip_with_no_override() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = clear_sessions_handler().await;

        for (activity, run_id) in [
            (TestActivity::Unknown, "tb-unknown"),
            (TestActivity::ExitedError, "tb-exited-error"),
            (TestActivity::Exited, "tb-exited"),
        ] {
            let mut req = tab_backed_request(TestLocation::HiddenHere, activity);
            req.task_run_id = run_id.to_string();
            req.name = format!("tab-backed {run_id}");
            let _ = inject_session_handler(Json(req))
                .await
                .expect("tab-backed inject should succeed");
        }

        let merged = merge_with_injected(Vec::new(), injected_test_sessions());
        for run_id in ["tb-unknown", "tb-exited-error", "tb-exited"] {
            let fake = merged
                .iter()
                .find(|s| s.session_id == run_id)
                .unwrap_or_else(|| panic!("{run_id} should be in merged list"));
            assert!(
                fake.injected_location.is_none() && fake.injected_activity.is_none(),
                "tab-backed {run_id} must carry no short-circuit override",
            );
            assert!(
                fake.injected_tab.is_some(),
                "tab-backed {run_id} must carry a synthetic tab spec",
            );
        }

        let _ = clear_sessions_handler().await;
    }

    // =========================================================================
    // Phase 2: seed-scenario / clear-injected / TTL eviction
    // =========================================================================

    /// Counts-based scenario seeds exactly N per bucket with the correct
    /// tab_backed projection for each.
    #[tokio::test]
    async fn seed_scenario_counts_seed_exactly_n_per_bucket() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = clear_sessions_handler().await;

        let req = SeedScenarioRequest {
            counts: ScenarioCounts {
                working: 2,
                idle: 1,
                needs_input: 3,
                error: 1,
                completed: 2,
            },
            sessions: None,
        };

        let resp = seed_scenario_handler(Json(req))
            .await
            .expect("counts scenario should seed");
        assert!(resp.success);
        assert_eq!(resp.seeded.working, 2);
        assert_eq!(resp.seeded.idle, 1);
        assert_eq!(resp.seeded.needs_input, 3);
        assert_eq!(resp.seeded.error, 1);
        assert_eq!(resp.seeded.completed, 2);
        // 2 + 1 + 3 + 1 + 2 = 9 total session ids.
        assert_eq!(resp.session_ids.len(), 9);

        let sessions = injected_test_sessions();
        assert_eq!(sessions.len(), 9, "registry must hold exactly 9 fakes");

        // Deterministic ids exist.
        for expected in [
            "scenario-working-1",
            "scenario-working-2",
            "scenario-idle-1",
            "scenario-needs-input-1",
            "scenario-needs-input-2",
            "scenario-needs-input-3",
            "scenario-error-1",
            "scenario-completed-1",
            "scenario-completed-2",
        ] {
            assert!(
                sessions.iter().any(|s| s.task_run_id == expected),
                "{expected} must be seeded",
            );
        }

        // Bucket-correct tab_backed projection.
        let by_id = |id: &str| {
            sessions
                .iter()
                .find(|s| s.task_run_id == id)
                .cloned()
                .unwrap()
        };

        // working / needs-input / idle → short-circuit (not tab-backed).
        for (id, activity) in [
            ("scenario-working-1", TestActivity::Working),
            ("scenario-needs-input-1", TestActivity::NeedsYou),
            ("scenario-idle-1", TestActivity::IdleAtPrompt),
        ] {
            let fake = by_id(id);
            assert!(!fake.tab_backed, "{id} must be short-circuit");
            assert_eq!(fake.location, TestLocation::HiddenHere);
            assert_eq!(fake.activity, activity);
            let projected = project_test_session(&fake);
            assert_eq!(
                projected.injected_activity.as_deref(),
                Some(activity.as_frontend_str())
            );
            assert!(projected.injected_tab.is_none());
        }

        // error / completed → tab-backed dead tabs.
        let error = by_id("scenario-error-1");
        assert!(error.tab_backed);
        assert_eq!(error.activity, TestActivity::ExitedError);
        let err_spec = project_test_session(&error).injected_tab.unwrap();
        assert!(!err_spec.is_alive);
        assert_eq!(err_spec.exit_code, Some(1));

        let completed = by_id("scenario-completed-1");
        assert!(completed.tab_backed);
        assert_eq!(completed.activity, TestActivity::Exited);
        let done_spec = project_test_session(&completed).injected_tab.unwrap();
        assert!(!done_spec.is_alive);
        assert_eq!(done_spec.exit_code, Some(0));

        let _ = clear_sessions_handler().await;
    }

    /// Supplying BOTH counts and an explicit `sessions` list is a 400.
    #[tokio::test]
    async fn seed_scenario_both_forms_is_400() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = clear_sessions_handler().await;

        let req = SeedScenarioRequest {
            counts: ScenarioCounts {
                working: 1,
                ..Default::default()
            },
            sessions: Some(vec![InjectSessionRequest {
                task_run_id: "explicit-1".to_string(),
                name: "explicit".to_string(),
                location: TestLocation::HiddenHere,
                activity: TestActivity::Working,
                worktree: None,
                project_path: None,
                config_dir: None,
                tab_backed: false,
                quiet_ms: None,
            }]),
        };

        let err = seed_scenario_handler(Json(req))
            .await
            .expect_err("both forms must be rejected");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(!err.1.success);
        // Nothing should have been seeded.
        assert!(injected_test_sessions().is_empty());
    }

    /// Explicit `sessions` form seeds exactly that list (reusing the Phase-1
    /// validation primitive).
    #[tokio::test]
    async fn seed_scenario_explicit_sessions_seed_that_list() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = clear_sessions_handler().await;

        let req = SeedScenarioRequest {
            counts: ScenarioCounts::default(),
            sessions: Some(vec![
                InjectSessionRequest {
                    task_run_id: "explicit-a".to_string(),
                    name: "Explicit A".to_string(),
                    location: TestLocation::HiddenHere,
                    activity: TestActivity::NoOutputMidTool,
                    worktree: None,
                    project_path: None,
                    config_dir: None,
                    tab_backed: false,
                    quiet_ms: None,
                },
                InjectSessionRequest {
                    task_run_id: "explicit-b".to_string(),
                    name: "Explicit B".to_string(),
                    location: TestLocation::HiddenHere,
                    activity: TestActivity::Unknown,
                    worktree: None,
                    project_path: None,
                    config_dir: None,
                    tab_backed: true,
                    quiet_ms: None,
                },
            ]),
        };

        let resp = seed_scenario_handler(Json(req))
            .await
            .expect("explicit sessions should seed");
        assert_eq!(resp.session_ids.len(), 2);
        let sessions = injected_test_sessions();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().any(|s| s.task_run_id == "explicit-a"));
        assert!(sessions.iter().any(|s| s.task_run_id == "explicit-b"));

        let _ = clear_sessions_handler().await;
    }

    /// Clear-then-seed semantics: a pre-existing injected entry is gone after a
    /// seed of a disjoint scenario.
    #[tokio::test]
    async fn seed_scenario_clears_then_seeds() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = clear_sessions_handler().await;

        // Pre-existing entry from a prior inject.
        let _ = inject_session_handler(Json(InjectSessionRequest {
            task_run_id: "pre-existing-1".to_string(),
            name: "Pre-existing".to_string(),
            location: TestLocation::HiddenHere,
            activity: TestActivity::Working,
            worktree: None,
            project_path: None,
            config_dir: None,
            tab_backed: false,
            quiet_ms: None,
        }))
        .await
        .expect("pre-seed inject should succeed");
        assert!(injected_test_sessions()
            .iter()
            .any(|s| s.task_run_id == "pre-existing-1"));

        // Seed a disjoint scenario.
        let resp = seed_scenario_handler(Json(SeedScenarioRequest {
            counts: ScenarioCounts {
                working: 1,
                ..Default::default()
            },
            sessions: None,
        }))
        .await
        .expect("seed should succeed");
        // The pre-existing entry must be in the cleared tally.
        assert!(resp.cleared_count >= 1);

        let sessions = injected_test_sessions();
        assert!(
            !sessions.iter().any(|s| s.task_run_id == "pre-existing-1"),
            "pre-existing entry must be cleared by clear-then-seed",
        );
        assert!(sessions
            .iter()
            .any(|s| s.task_run_id == "scenario-working-1"));
        assert_eq!(sessions.len(), 1, "only the seeded scenario should remain");

        let _ = clear_sessions_handler().await;
    }

    /// `clear-injected` is a superset alias of `clear-sessions`: it drops every
    /// injected fake and reports the count.
    #[tokio::test]
    async fn clear_injected_roundtrip() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = clear_injected_handler().await;

        for id in ["ci-1", "ci-2"] {
            let _ = inject_session_handler(Json(InjectSessionRequest {
                task_run_id: id.to_string(),
                name: format!("clear-injected {id}"),
                location: TestLocation::HiddenHere,
                activity: TestActivity::Working,
                worktree: None,
                project_path: None,
                config_dir: None,
                tab_backed: false,
                quiet_ms: None,
            }))
            .await
            .expect("inject should succeed");
        }
        assert_eq!(injected_test_sessions().len(), 2);

        let resp = clear_injected_handler().await;
        assert!(resp.success);
        assert_eq!(resp.cleared_count, 2);
        assert!(injected_test_sessions().is_empty());
    }

    /// `clear-injected` counts the seam's panes and seeded messages in
    /// `cleared_count`: an open-bound pane plus a seeded message clear as 2.
    #[tokio::test]
    async fn clear_injected_counts_seam_panes_and_seeded_messages() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = clear_injected_handler().await;

        pending_message_seam::register_test_pane("term-seam-count", "seam-count-sid");
        let _ = pending_message_seam::seed_pending_message_handler(Json(
            pending_message_seam::SeedPendingMessageRequest {
                to_session: "seam-count-sid".to_string(),
                message_id: Some("seam-count-msg".to_string()),
                priority: None,
                body: None,
            },
        ))
        .await
        .expect("seed should succeed");

        let resp = clear_injected_handler().await;
        assert!(resp.success);
        assert!(resp.cleared_count >= 2, "got {}", resp.cleared_count);
        assert_eq!(pending_message_seam::clear_all(), (0, 0), "nothing left");
    }

    /// A session with a back-dated `injected_at` beyond the TTL is evicted on
    /// the next registry read.
    #[tokio::test]
    async fn ttl_evicts_stale_entry_on_next_read() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = clear_sessions_handler().await;

        // Insert a fresh entry the normal way.
        let _ = inject_session_handler(Json(InjectSessionRequest {
            task_run_id: "ttl-fresh".to_string(),
            name: "fresh".to_string(),
            location: TestLocation::HiddenHere,
            activity: TestActivity::Working,
            worktree: None,
            project_path: None,
            config_dir: None,
            tab_backed: false,
            quiet_ms: None,
        }))
        .await
        .expect("inject should succeed");

        // Inject a stale entry directly with a back-dated injected_at (well
        // beyond the 10-min TTL).
        let stale_at = (chrono::Utc::now() - chrono::Duration::minutes(30)).to_rfc3339();
        {
            let mut guard = registry().lock().unwrap_or_else(|p| p.into_inner());
            guard.insert(
                "ttl-stale".to_string(),
                TestSession {
                    task_run_id: "ttl-stale".to_string(),
                    session_id: "ttl-stale".to_string(),
                    name: "stale".to_string(),
                    location: TestLocation::HiddenHere,
                    activity: TestActivity::Working,
                    worktree: None,
                    injected_at: stale_at,
                    project_path: DEFAULT_TEST_PROJECT_PATH.to_string(),
                    config_dir: DEFAULT_TEST_CONFIG_DIR.to_string(),
                    tab_backed: false,
                    quiet_ms: None,
                },
            );
        }

        // The next read evicts the stale entry but keeps the fresh one.
        let sessions = injected_test_sessions();
        assert!(
            sessions.iter().any(|s| s.task_run_id == "ttl-fresh"),
            "fresh entry must survive eviction",
        );
        assert!(
            !sessions.iter().any(|s| s.task_run_id == "ttl-stale"),
            "stale entry must be evicted on read",
        );

        let _ = clear_sessions_handler().await;
    }

    // =========================================================================
    // Item 4: lifecycle-store restore seam (seed → list_open → clear)
    // =========================================================================

    /// Seeding 3 open + 1 ghost(open, far-past) + 1 closed via the path-level
    /// core, then reading back `list_lifecycle_open_at`, returns exactly the 3
    /// fresh open ids; clearing removes the file so the read-back is empty.
    #[test]
    fn seed_lifecycle_store_round_trip_list_open_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions-9999.json");
        let now = chrono::Utc::now().timestamp_millis();

        let req = SeedLifecycleRequest {
            records: vec![
                SeedLifecycleRecord {
                    session_id: "open-a".to_string(),
                    state: "open".to_string(),
                    last_seen_offset_ms: -5_000,
                    closed_at_offset_ms: None,
                    close_reason: None,
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at: None,
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: None,
                    terminal_id: None,
                    config_dir: None,
                    write_transcript: false,
                },
                SeedLifecycleRecord {
                    session_id: "open-b".to_string(),
                    state: "open".to_string(),
                    last_seen_offset_ms: -10_000,
                    closed_at_offset_ms: None,
                    close_reason: None,
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at: None,
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: None,
                    terminal_id: None,
                    config_dir: None,
                    write_transcript: false,
                },
                SeedLifecycleRecord {
                    session_id: "open-c".to_string(),
                    state: "open".to_string(),
                    last_seen_offset_ms: -1_000,
                    closed_at_offset_ms: None,
                    close_reason: None,
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at: None,
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: None,
                    terminal_id: None,
                    config_dir: None,
                    write_transcript: false,
                },
                // A ghost open row aged far into the past — still `state==open`,
                // so list_open returns it (open_records is strict-open; the
                // anchor/restore math is the store's job, exercised elsewhere).
                SeedLifecycleRecord {
                    session_id: "ghost".to_string(),
                    state: "open".to_string(),
                    last_seen_offset_ms: -(72 * 3_600_000),
                    closed_at_offset_ms: None,
                    close_reason: None,
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at: None,
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: None,
                    terminal_id: None,
                    config_dir: None,
                    write_transcript: false,
                },
                // A closed row — must NOT appear in list_open.
                SeedLifecycleRecord {
                    session_id: "closed-1".to_string(),
                    state: "closed".to_string(),
                    last_seen_offset_ms: -2_000,
                    closed_at_offset_ms: Some(-2_000),
                    close_reason: Some("pty-exit".to_string()),
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at: None,
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: None,
                    terminal_id: None,
                    config_dir: None,
                    write_transcript: false,
                },
            ],
        };

        let seeded = seed_lifecycle_store_at(&path, &req, now).expect("seed should succeed");
        assert_eq!(seeded, 5, "all 5 records written");
        assert!(path.exists(), "store file written at the namespaced path");

        // list_open returns only the open rows (3 fresh + the ghost), never the
        // closed one.
        let open = list_lifecycle_open_at(&path);
        assert_eq!(
            open,
            vec![
                "ghost".to_string(),
                "open-a".to_string(),
                "open-b".to_string(),
                "open-c".to_string(),
            ],
            "list_open returns every open row (incl. ghost), excludes closed"
        );

        // The seeded ages survived exactly (record_open would have re-stamped
        // them); confirm via the store directly.
        let store = SessionLifecycleStore::open(&path).unwrap();
        let recs = store.open_records();
        let ghost = recs
            .iter()
            .find(|r| r.claude_session_id == "ghost")
            .unwrap();
        assert_eq!(
            ghost.last_seen_at,
            now - 72 * 3_600_000,
            "the seeded now-relative age is preserved verbatim"
        );

        // Closed row carries its reason for restore-grace tests.
        let store_path_raw: HashMap<String, TerminalSessionRecord> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            store_path_raw
                .get("closed-1")
                .unwrap()
                .close_reason
                .as_deref(),
            Some("pty-exit"),
        );

        // Clear: deleting the file makes the read-back empty.
        std::fs::remove_file(&path).unwrap();
        assert!(
            list_lifecycle_open_at(&path).is_empty(),
            "after clear the read-back is empty"
        );
    }

    /// `writeTranscript` writes a resolvable stub, never clobbers an existing
    /// transcript, refuses a record with no dirs, and leaves nothing on a bad
    /// request. (Teardown removes only files this module wrote.)
    #[test]
    fn write_transcript_seeds_a_resolvable_stub_and_tears_down() {
        const OK_ID: &str = "7e0b5d6a-9b8e-4f2c-a3d1-c1d9f0e7a2b5";
        const BAD_ID: &str = "7e0b5d6a-9b8e-4f2c-a3d1-c1d9f0e7a2b6";
        let cfg = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let rec = |id: &str, with_dirs: bool| SeedLifecycleRecord {
            session_id: id.to_string(),
            state: "closed".to_string(),
            last_seen_offset_ms: -1_000,
            closed_at_offset_ms: None,
            close_reason: Some("seed".into()),
            page_id: None,
            zone_index: None,
            title: None,
            working_dir: with_dirs.then(|| cwd.path().display().to_string()),
            confirmed_at: None,
            restore_pending_at: None,
            restore_tier: None,
            origin: None,
            terminal_id: None,
            config_dir: with_dirs.then(|| cfg.path().display().to_string()),
            write_transcript: true,
        };
        // Missing dirs: refused, nothing written.
        let bad = SeedLifecycleRequest {
            records: vec![rec(OK_ID, true), rec(BAD_ID, false)],
        };
        assert!(write_seed_transcripts(&bad).is_err());
        let path = |id: &str| {
            crate::terminal::transcript::session_transcript_path(
                cfg.path(),
                &cwd.path().display().to_string(),
                id,
            )
        };
        assert!(!path(OK_ID).exists(), "a bad request writes nothing");
        // A traversal-shaped id is refused before any write.
        let mut evil = rec(OK_ID, true);
        evil.session_id = "../../escape".to_string();
        assert!(write_seed_transcripts(&SeedLifecycleRequest {
            records: vec![evil]
        })
        .is_err());

        let good = SeedLifecycleRequest {
            records: vec![rec(OK_ID, true)],
        };
        let before = SEEDED_TRANSCRIPTS.lock().unwrap().len();
        let written = write_seed_transcripts(&good).unwrap();
        assert_eq!(written, vec![path(OK_ID)]);
        assert!(path(OK_ID).is_file());
        // A second seed leaves the existing file alone and does not track it.
        assert!(write_seed_transcripts(&good).unwrap().is_empty());
        assert_eq!(SEEDED_TRANSCRIPTS.lock().unwrap().len(), before + 1);
        assert!(clear_seed_transcripts() >= 1);
        assert!(!path(OK_ID).exists());
    }

    /// A malformed seed body (empty records / bad state) is a 400.
    #[test]
    fn seed_lifecycle_store_rejects_malformed_body() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions-9999.json");
        let now = chrono::Utc::now().timestamp_millis();

        // Empty records list → 400.
        let empty = SeedLifecycleRequest { records: vec![] };
        let err = seed_lifecycle_store_at(&path, &empty, now).expect_err("empty body rejected");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);

        // Bad `state` → 400, and nothing is written.
        let bad_state = SeedLifecycleRequest {
            records: vec![SeedLifecycleRecord {
                session_id: "x".to_string(),
                state: "bogus".to_string(),
                last_seen_offset_ms: 0,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: None,
                restore_pending_at: None,
                restore_tier: None,
                origin: None,
                terminal_id: None,
                config_dir: None,
                write_transcript: false,
            }],
        };
        let err = seed_lifecycle_store_at(&path, &bad_state, now).expect_err("bad state rejected");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(
            !path.exists(),
            "a rejected seed must not write the store file"
        );
    }

    // =========================================================================
    // Agent-proxy refresh test seam (coord-mcp/seed-agent-token + agent-token).
    //
    // These cover ONLY the new seams: seeding the AGENT_TOKENS slot + an
    // Agent-bound proxy nonce from outside the spawn path, and reading the slot
    // back. They do NOT re-cover `agent_token`/`coord_mcp` internals (those have
    // their own suites). The `AGENT_TOKENS` + proxy-nonce maps are process
    // globals, so each test uses a fresh random `agent_id` to stay isolated.
    // =========================================================================

    /// seed-agent-token registers a slot observable via `lookup_agent_token`
    /// with the seeded `exp`, and the returned nonce is AGENT-bound (proves the
    /// nonce→principal binding via `proxy_principal_for_nonce`).
    #[tokio::test]
    async fn seed_agent_token_registers_slot_and_agent_bound_nonce() {
        let _amb = crate::test_env::isolated_ambient();
        let agent_id = Uuid::new_v4();
        let seeded_exp = chrono::Utc::now().timestamp() + 5;
        let req = SeedAgentTokenRequest {
            agent_id,
            jwt: "header.payload.sig".to_string(),
            jwt_exp: seeded_exp,
            workdir: format!("C:/tmp/agent-seam-{agent_id}"),
        };

        let resp = seed_agent_token_handler(Json(req))
            .await
            .expect("seed should succeed");
        assert!(resp.success);
        assert!(!resp.nonce.is_empty(), "a nonce must be returned");

        // The slot is observable with the seeded exp.
        let slot = crate::coord_mcp::lookup_agent_token(agent_id)
            .expect("slot must be registered after seed");
        assert_eq!(slot.read().await.exp, seeded_exp);

        // The returned nonce is AGENT-bound to this agent_id.
        let principal = crate::coord_mcp::proxy_principal_for_nonce(&resp.nonce)
            .expect("nonce must resolve to a principal");
        assert_eq!(
            principal,
            crate::coord_mcp::ProxyPrincipal::Agent { agent_id },
            "the seeded nonce must be bound to ProxyPrincipal::Agent for this agent_id"
        );

        crate::coord_mcp::remove_agent_token(agent_id);
    }

    /// seed-agent-token rejects an empty jwt / workdir with 400.
    #[tokio::test]
    async fn seed_agent_token_rejects_empty_fields() {
        let agent_id = Uuid::new_v4();
        let empty_jwt = SeedAgentTokenRequest {
            agent_id,
            jwt: "   ".to_string(),
            jwt_exp: 0,
            workdir: "C:/tmp/x".to_string(),
        };
        let err = seed_agent_token_handler(Json(empty_jwt))
            .await
            .expect_err("empty jwt rejected");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);

        let empty_workdir = SeedAgentTokenRequest {
            agent_id,
            jwt: "a.b.c".to_string(),
            jwt_exp: 0,
            workdir: " ".to_string(),
        };
        let err = seed_agent_token_handler(Json(empty_workdir))
            .await
            .expect_err("empty workdir rejected");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
    }

    /// agent-token GET returns present:true with the seeded exp/jti for a seeded
    /// slot, and present:false for an unknown agent_id. NEVER leaks the token.
    #[tokio::test]
    async fn agent_token_view_present_and_absent() {
        let _amb = crate::test_env::isolated_ambient();
        // Unknown agent → present:false, no exp/jti/ttl.
        let unknown = Uuid::new_v4();
        let view = agent_token_view_handler(axum::extract::Path(unknown))
            .await
            .0;
        assert!(!view.present);
        assert!(view.exp.is_none());
        assert!(view.jti.is_none());
        assert!(view.ttl_secs.is_none());

        // Seed, then read back.
        let agent_id = Uuid::new_v4();
        let seeded_exp = chrono::Utc::now().timestamp() + 3;
        let seeded = seed_agent_token_handler(Json(SeedAgentTokenRequest {
            agent_id,
            jwt: "a.b.c".to_string(),
            jwt_exp: seeded_exp,
            workdir: format!("C:/tmp/view-{agent_id}"),
        }))
        .await
        .expect("seed should succeed");
        assert!(
            !seeded.0.nonce.is_empty(),
            "seed returns a non-empty agent-bound nonce"
        );

        let view = agent_token_view_handler(axum::extract::Path(agent_id))
            .await
            .0;
        assert!(view.present);
        assert_eq!(view.exp, Some(seeded_exp));
        // jti is Uuid::nil() per the seed path.
        assert_eq!(view.jti.as_deref(), Some(Uuid::nil().to_string().as_str()));
        // ttl is roughly the seeded delta (allow a couple seconds of slack).
        let ttl = view.ttl_secs.expect("ttl present for a seeded slot");
        assert!((0..=3).contains(&ttl), "ttl_secs ~= now+3, got {ttl}");

        crate::coord_mcp::remove_agent_token(agent_id);
    }

    /// A minimal live open record, built through the seam's own converter so
    /// the fixture cannot drift from the record shape the seam writes.
    fn open_row(id: &str) -> TerminalSessionRecord {
        record_from_seed(
            &SeedLifecycleRecord {
                session_id: id.to_string(),
                state: "open".to_string(),
                last_seen_offset_ms: 0,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: None,
                restore_pending_at: None,
                restore_tier: None,
                origin: None,
                terminal_id: None,
                config_dir: None,
                write_transcript: false,
            },
            chrono::Utc::now().timestamp_millis(),
        )
        .expect("valid seed row")
    }

    /// A seed body of N plain `open` rows, one per id.
    fn seed_of(ids: &[&str]) -> SeedLifecycleRequest {
        SeedLifecycleRequest {
            records: ids
                .iter()
                .map(|id| SeedLifecycleRecord {
                    session_id: (*id).to_string(),
                    state: "open".to_string(),
                    last_seen_offset_ms: -1_000,
                    closed_at_offset_ms: None,
                    close_reason: None,
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at: None,
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: None,
                    terminal_id: None,
                    config_dir: None,
                    write_transcript: false,
                })
                .collect(),
        }
    }

    // -----------------------------------------------------------------------
    // Manual-test-loop iteration 10, item 5 — the seed-lifecycle-store seam
    // silently lost the seed.
    //
    // Two ways it went missing, both answered `success: true`:
    //   (a) a stale sibling WAL replayed OVER the seeded snapshot on the next
    //       `SessionLifecycleStore::open`, resurrecting the very records the
    //       clear-then-seed contract had just discarded;
    //   (b) a RUNNING store kept the pre-seed map in memory and rewrote the
    //       whole file from it on its next persist.
    // -----------------------------------------------------------------------

    /// (a) — the seed must drop the WAL, or the file it wrote is not what the
    /// next reader sees.
    #[test]
    fn seed_lifecycle_store_drops_a_stale_wal_that_would_replay_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        // A pre-existing store with one row, persisted through the real write
        // path so a genuine WAL exists beside the snapshot.
        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            store.record_open(open_row("pre-seed"));
        }
        let wal = crate::session::session_lifecycle_store::wal_path_for(&path);
        assert!(wal.exists(), "precondition: the write path left a WAL");

        let req = SeedLifecycleRequest {
            records: vec![SeedLifecycleRecord {
                session_id: "seeded".to_string(),
                state: "open".to_string(),
                last_seen_offset_ms: -1_000,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: None,
                restore_pending_at: None,
                restore_tier: None,
                origin: None,
                terminal_id: None,
                config_dir: None,
                write_transcript: false,
            }],
        };
        seed_lifecycle_store_at(&path, &req, now).expect("seed should succeed");

        assert!(!wal.exists(), "the seed must clear the sibling WAL");
        assert_eq!(
            list_lifecycle_open_at(&path),
            vec!["seeded".to_string()],
            "the next reader sees the SEED, not the WAL-replayed pre-seed row"
        );
    }

    /// (b) — a live store adopts the seeded file, so its next persist writes
    /// the SEED back instead of clobbering it with the pre-seed map.
    #[test]
    fn a_running_store_adopts_the_seed_instead_of_overwriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        let store = SessionLifecycleStore::open(&path).unwrap();
        store.record_open(open_row("pre-seed"));

        let req = SeedLifecycleRequest {
            records: vec![SeedLifecycleRecord {
                session_id: "seeded".to_string(),
                state: "open".to_string(),
                last_seen_offset_ms: -1_000,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: None,
                restore_pending_at: None,
                restore_tier: None,
                origin: None,
                terminal_id: None,
                config_dir: None,
                write_transcript: false,
            }],
        };
        seed_lifecycle_store_at(&path, &req, now).expect("seed should succeed");

        // WITHOUT the reload this is where the seed dies: the live store still
        // holds `pre-seed` and knows nothing of `seeded`.
        let adopted = store.reload_from_disk().expect("reload");
        assert_eq!(adopted, 1);
        let ids: Vec<String> = store
            .open_records()
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(
            ids,
            vec!["seeded".to_string()],
            "the RUNNING store holds the seed"
        );

        // The next lifecycle write persists the seeded map — the pre-seed row
        // does not come back.
        store.touch("seeded");
        assert_eq!(
            list_lifecycle_open_at(&path),
            vec!["seeded".to_string()],
            "a persist after the seed writes the SEED back, not the pre-seed state"
        );
    }

    /// The reload is a whole-map REPLACE: a merge would resurrect exactly the
    /// rows the clear-then-seed contract discarded.
    #[test]
    fn reload_from_disk_replaces_rather_than_merges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");

        let store = SessionLifecycleStore::open(&path).unwrap();
        for id in ["a", "b"] {
            store.record_open(open_row(id));
        }

        let req = SeedLifecycleRequest {
            records: vec![SeedLifecycleRecord {
                session_id: "only".to_string(),
                state: "open".to_string(),
                last_seen_offset_ms: 0,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: None,
                restore_pending_at: None,
                restore_tier: None,
                origin: None,
                terminal_id: None,
                config_dir: None,
                write_transcript: false,
            }],
        };
        seed_lifecycle_store_at(&path, &req, chrono::Utc::now().timestamp_millis()).unwrap();
        assert_eq!(store.reload_from_disk().unwrap(), 1);
        assert!(
            store.get("a").is_none(),
            "a merge would have kept the pre-seed rows"
        );
        assert!(store.get("only").is_some());
    }

    // -----------------------------------------------------------------------
    // Manual-test-loop iteration 21, item 1 — `clear-lifecycle-store` did not
    // clear, and its own read-back confirmed the clear anyway.
    //
    // Measured on a live runner: `clear` answered
    // `{"success":true,"removed":true}` TWICE while
    // `restore-health?include=all` kept serving all 8 rows — the handler
    // deleted the snapshot file and left the RUNNING store's in-memory map
    // untouched, so the store re-created the file on its next persist. And
    // `list-lifecycle-open` read the DELETED FILE rather than the live store,
    // so it answered `open_session_ids: []`. A clear-then-assert-empty test
    // therefore passed unconditionally: a FALSE-PASS SOURCE.
    //
    // There was no test over this handler at all before these.
    // -----------------------------------------------------------------------

    /// Seed 4 → clear → BOTH the running store (what `restore-health` reads)
    /// and the read-back report 0, and a later persist does not resurrect the
    /// rows.
    #[test]
    fn clear_lifecycle_store_empties_the_running_store_not_just_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        let store = SessionLifecycleStore::open(&path).unwrap();
        seed_lifecycle_store_at(&path, &seed_of(&["s1", "s2", "s3", "s4"]), now).unwrap();
        assert_eq!(
            store.reload_from_disk().unwrap(),
            4,
            "precondition: 4 seeded"
        );
        assert_eq!(list_lifecycle_open_in(&store).len(), 4);

        let (removed, _removed_wal, _) = clear_lifecycle_store_at(&path).expect("clear");
        assert!(removed, "the snapshot existed and was deleted");
        // The half the handler used to skip. Without it the store still holds
        // all four and rewrites them on its next persist.
        assert_eq!(store.reload_from_disk().unwrap(), 0);

        assert!(
            list_lifecycle_open_in(&store).is_empty(),
            "the RUNNING store — the one `restore-health` reads — must be empty"
        );
        assert!(
            store.open_records().is_empty(),
            "restore-health's own input must be empty"
        );
        assert!(
            list_lifecycle_open_at(&path).is_empty(),
            "and the on-disk read-back agrees"
        );

        // A lifecycle write after the clear must not bring anything back.
        store.touch("s1");
        assert!(
            list_lifecycle_open_at(&path).is_empty(),
            "a persist after the clear must not resurrect the cleared rows"
        );
    }

    /// Negative control: seed 4 → clear → seed 2 must read back EXACTLY 2 —
    /// not 6 (clear did nothing) and not 0 (the read-back is reading a stale
    /// file). A test that only ever asserts "empty" cannot tell those apart.
    #[test]
    fn clear_then_reseed_reads_back_exactly_the_reseeded_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        let store = SessionLifecycleStore::open(&path).unwrap();
        seed_lifecycle_store_at(&path, &seed_of(&["a1", "a2", "a3", "a4"]), now).unwrap();
        store.reload_from_disk().unwrap();

        clear_lifecycle_store_at(&path).expect("clear");
        store.reload_from_disk().unwrap();

        seed_lifecycle_store_at(&path, &seed_of(&["b1", "b2"]), now).unwrap();
        store.reload_from_disk().unwrap();

        assert_eq!(
            list_lifecycle_open_in(&store),
            vec!["b1".to_string(), "b2".to_string()],
            "exactly the reseeded rows — 6 would mean the clear was a no-op, 0 \
             would mean the read-back is not reading the live store"
        );
        assert_eq!(
            list_lifecycle_open_at(&path),
            vec!["b1".to_string(), "b2".to_string()],
        );
    }

    /// The clear must drop the sibling WAL. A surviving WAL replays its deltas
    /// over the (now absent) snapshot on the next `open()` and resurrects
    /// exactly the rows the clear discarded — the seed's own hazard, inverted.
    #[test]
    fn clear_lifecycle_store_drops_the_wal_that_would_replay_the_cleared_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let wal = crate::session::session_lifecycle_store::wal_path_for(&path);

        {
            let store = SessionLifecycleStore::open(&path).unwrap();
            store.record_open(open_row("wal-row-1"));
            store.record_open(open_row("wal-row-2"));
        }
        assert!(wal.exists(), "precondition: the write path left a WAL");

        let (_removed, removed_wal, _) = clear_lifecycle_store_at(&path).expect("clear");
        assert!(removed_wal, "the clear must delete the WAL");
        assert!(!wal.exists());
        assert!(
            list_lifecycle_open_at(&path).is_empty(),
            "the next reader sees an empty store, not the WAL-replayed rows"
        );
    }

    /// The clear also drops a degraded-load marker: left behind, the next
    /// store opened at the cleared path would start DEGRADED and answer every
    /// session it does not hold UNKNOWN.
    #[test]
    fn clear_lifecycle_store_drops_the_degraded_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        std::fs::write(&path, b"[]").unwrap();
        let marker = crate::session::session_lifecycle_store::degraded_marker_path(&path);
        assert!(
            SessionLifecycleStore::open(&path)
                .unwrap()
                .is_load_degraded(),
            "precondition: a degraded load"
        );
        assert!(
            marker.exists(),
            "precondition: the degraded load left a marker"
        );

        let (_, _, marker_removed) = clear_lifecycle_store_at(&path).expect("clear");
        assert!(marker_removed, "the clear reports the marker it removed");
        assert!(!marker.exists(), "the clear must delete the marker");
        assert!(!SessionLifecycleStore::open(&path)
            .unwrap()
            .is_load_degraded());
    }

    /// The read-back must read the SAME store the runner is using. This is the
    /// lie in its raw form: delete only the snapshot (what the old `clear`
    /// did) and the file read answers "empty" while the live store still holds
    /// every row.
    #[test]
    fn a_file_read_back_lies_about_a_live_store_the_in_store_read_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        let store = SessionLifecycleStore::open(&path).unwrap();
        seed_lifecycle_store_at(&path, &seed_of(&["live1", "live2"]), now).unwrap();
        store.reload_from_disk().unwrap();

        // Exactly the old handler: remove the snapshot, tell the live store
        // nothing.
        std::fs::remove_file(&path).unwrap();

        assert!(
            list_lifecycle_open_at(&path).is_empty(),
            "the FILE read-back reports empty — this is the false PASS"
        );
        assert_eq!(
            list_lifecycle_open_in(&store),
            vec!["live1".to_string(), "live2".to_string()],
            "…while the running store still holds both rows"
        );
    }

    /// `seed-lifecycle-store {"records": []}` stays a 400, and says where to
    /// go instead. See the module note "Why `{\"records\": []}` is still a 400".
    #[test]
    fn an_empty_seed_body_is_rejected_and_names_the_clear_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let err = seed_lifecycle_store_at(
            &path,
            &SeedLifecycleRequest { records: vec![] },
            chrono::Utc::now().timestamp_millis(),
        )
        .expect_err("an empty body is not a clear");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(
            err.1.contains("clear-lifecycle-store"),
            "the rejection must name the route that DOES empty the store, got: {}",
            err.1
        );
    }

    // -----------------------------------------------------------------------
    // Manual-test-loop iteration 11, item 3 — the seam could not express the
    // fields the DRAIN path needs.
    //
    // `record_from_seed` hardcoded `confirmed_at` / `restore_pending_at` /
    // `restore_tier` — and `origin` — to `None`. `confirmed` is one of the two
    // gates in `is_restorable_identity`, so EVERY seeded row reported
    // `restorable: false` — which meant a seeded store could never produce a
    // pending restore, `decideColdResume` never ran, and iteration 10's
    // drain-skip fix had no end-to-end path to be exercised over.
    //
    // `origin` is the second half of the same blockage, found while verifying
    // the first: `restorable` is what `restore-health` REPORTS, but what the
    // drain actually gates on is `classifyRestoreAction === "auto-resume"`,
    // which needs `origin` to be `authoritative`/`observed` as well. Fixing
    // only the timestamps would have moved the report and left the drain path
    // exactly as unreachable.
    // -----------------------------------------------------------------------

    /// A seed carrying the four fields must resolve them onto the record —
    /// the two timestamps against `now_ms` like every other offset on the
    /// struct, the tier and the origin verbatim.
    #[test]
    fn a_seed_can_now_express_confirmation_pending_tier_and_origin() {
        let now = 1_700_000_000_000i64;
        let rec = record_from_seed(
            &SeedLifecycleRecord {
                session_id: "sess-1".to_string(),
                state: "open".to_string(),
                last_seen_offset_ms: -500,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: Some(-1_000),
                restore_pending_at: Some(-250),
                restore_tier: Some("failed".to_string()),
                origin: Some("authoritative".to_string()),
                terminal_id: None,
                config_dir: None,
                write_transcript: false,
            },
            now,
        )
        .expect("valid seed row");

        assert_eq!(rec.confirmed_at, Some(now - 1_000));
        assert_eq!(rec.restore_pending_at, Some(now - 250));
        assert_eq!(rec.restore_tier.as_deref(), Some("failed"));
        assert_eq!(rec.origin.as_deref(), Some("authoritative"));
    }

    /// Absent stays absent — the three fields are opt-in, so every existing
    /// caller's rows are unchanged.
    #[test]
    fn a_seed_that_omits_them_still_produces_an_unconfirmed_row() {
        let rec = open_row("sess-2");
        assert_eq!(rec.confirmed_at, None);
        assert_eq!(rec.restore_pending_at, None);
        assert_eq!(rec.restore_tier, None);
        assert_eq!(rec.origin, None);
    }

    /// THE CONSEQUENCE, pinned end-to-end through the real projection:
    /// `GET /control/sessions/restore-health` reports `restorable: true` for a
    /// seeded row that is confirmed AND transcript-backed. Before the fix the
    /// `confirmed` half was unreachable, so this could only ever be `false`.
    #[test]
    fn a_confirmed_seeded_row_projects_as_restorable() {
        use crate::install_effects_producer::{project_restore_health, RestoreHealthFilter};

        #[derive(Debug)]
        struct AlwaysPresent;
        impl crate::session::snapshot_history::TranscriptProbe for AlwaysPresent {
            fn transcript_exists(&self, _id: &str, _wd: Option<&str>) -> bool {
                true
            }
        }

        let now = chrono::Utc::now().timestamp_millis();
        let seed = |id: &str, confirmed_at: Option<i64>| {
            record_from_seed(
                &SeedLifecycleRecord {
                    session_id: id.to_string(),
                    state: "open".to_string(),
                    last_seen_offset_ms: -1_000,
                    closed_at_offset_ms: None,
                    close_reason: None,
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at,
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: None,
                    terminal_id: None,
                    config_dir: None,
                    write_transcript: false,
                },
                now,
            )
            .expect("valid seed row")
        };

        let report = project_restore_health(
            vec![seed("confirmed", Some(-1_000)), seed("unconfirmed", None)],
            &AlwaysPresent,
            RestoreHealthFilter::open_only(),
        );
        let row = |id: &str| {
            report
                .sessions
                .iter()
                .find(|s| s.claude_session_id == id)
                .unwrap_or_else(|| panic!("{id} must be reported"))
        };
        assert!(
            row("confirmed").restorable,
            "a confirmed, transcript-backed seeded row must be restorable"
        );
        assert!(row("confirmed").confirmed);
        assert!(
            !row("unconfirmed").restorable,
            "omitting confirmedAt must still yield the old, unrestorable row"
        );
        assert_eq!(report.unrestorable, 1);
    }

    /// The `pending` and `failed` buckets of the restore-health filter are now
    /// reachable from a seed too — they key off exactly these two fields.
    #[test]
    fn seeded_pending_and_failed_rows_reach_their_buckets() {
        use crate::install_effects_producer::RestoreHealthFilter;
        let now = chrono::Utc::now().timestamp_millis();

        let pending = record_from_seed(
            &SeedLifecycleRecord {
                session_id: "pending".to_string(),
                state: "closed".to_string(),
                last_seen_offset_ms: -1_000,
                closed_at_offset_ms: Some(-500),
                close_reason: Some("pty-exit".to_string()),
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: None,
                restore_pending_at: Some(-100),
                restore_tier: Some(
                    crate::session::session_lifecycle_store::RESTORE_TIER_FAILED.to_string(),
                ),
                origin: None,
                terminal_id: None,
                config_dir: None,
                write_transcript: false,
            },
            now,
        )
        .expect("valid seed row");

        // `pending` (marker set) and `failed` (tier) both select it; `open`
        // does not — it is a closed row.
        let report = crate::install_effects_producer::project_restore_health(
            vec![pending.clone()],
            &NoTranscripts,
            RestoreHealthFilter::open_only(),
        );
        assert!(report.sessions.is_empty(), "a closed row is not `open`");

        for spec in ["pending", "failed", "closed"] {
            let filter = crate::install_effects_producer::parse_restore_health_include(Some(spec))
                .expect("a valid include spec");
            let report = crate::install_effects_producer::project_restore_health(
                vec![pending.clone()],
                &NoTranscripts,
                filter,
            );
            assert_eq!(report.sessions.len(), 1, "include={spec}");
            assert_eq!(
                report.sessions[0].restore_status, "pending (not yet confirmed)",
                "include={spec}: the rendered verdict reads off the seeded tier + marker"
            );
        }
    }

    #[derive(Debug)]
    struct NoTranscripts;
    impl crate::session::snapshot_history::TranscriptProbe for NoTranscripts {
        fn transcript_exists(&self, _id: &str, _wd: Option<&str>) -> bool {
            false
        }
    }

    // =========================================================================
    // R1: append-transcript-record — the prompts panel's live-update seam
    //
    // These tests drive the REAL reader
    // (`crate::terminal::transcript::read_user_prompts`) after every write, not
    // just the filesystem: the thing R1 exists to make verifiable is what the
    // panel's poll SEES, and a test that only asserted "a file appeared" would
    // pass for a record the reader silently drops. None of them touch the
    // `registry()` singleton, so they need no `TEST_LOCK`.
    // =========================================================================

    use crate::terminal::transcript::{read_user_prompts, session_transcript_path};

    /// A complete body for `project`/`session`, defaulted the way an
    /// out-of-process caller's minimal JSON would be.
    fn append_req(
        config_dir: &Path,
        project_path: &str,
        session_id: &str,
        kind: TranscriptRecordKind,
    ) -> AppendTranscriptRecordRequest {
        AppendTranscriptRecordRequest {
            config_dir: config_dir.display().to_string(),
            project_path: project_path.to_string(),
            session_id: session_id.to_string(),
            kind,
            text: None,
            uuid: None,
            timestamp: None,
            reset: false,
        }
    }

    /// The file must land at EXACTLY the path `read_user_prompts` opens — that
    /// is the whole point of routing through `session_transcript_path` instead
    /// of re-deriving the project-path encoding. Asserted against the reader's
    /// own construction, and then against the reader actually returning it.
    #[test]
    fn append_transcript_record_lands_at_the_path_the_reader_opens() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project_with_underscore";

        let req = append_req(
            &config_dir,
            project_path,
            "sess",
            TranscriptRecordKind::Prompt,
        );
        let resp = append_transcript_record_core(&req).expect("append succeeds");

        let expected = session_transcript_path(&config_dir, project_path, "sess");
        assert_eq!(
            std::path::PathBuf::from(&resp.path),
            expected,
            "the fixture must write the path the reader opens, encoding included"
        );
        assert!(expected.exists(), "the transcript file was created");
        assert!(resp.created, "a first append reports it created the file");
        assert_eq!(
            resp.previous_mtime_ms, None,
            "there was no file to have an mtime"
        );
        assert_eq!(resp.records_after, 1);
    }

    /// Pin the CONSEQUENCE: the reader returns the appended record, with the
    /// uuid and text the fixture reported.
    #[test]
    fn append_transcript_record_is_returned_by_the_real_reader() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";

        let mut req = append_req(
            &config_dir,
            project_path,
            "sess",
            TranscriptRecordKind::Prompt,
        );
        req.text = Some("run the manual test again".to_string());
        let resp = append_transcript_record_core(&req).expect("append succeeds");
        assert!(resp.visible_to_reader, "a plain prompt is surfaced");
        assert_eq!(resp.prompts_after, 1);

        let out = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        assert!(!out.unchanged);
        assert_eq!(
            out.prompts.len(),
            1,
            "the reader sees exactly the appended record"
        );
        assert_eq!(out.prompts[0].uuid, resp.uuid);
        assert_eq!(out.prompts[0].text, "run the manual test again");
        assert_eq!(
            out.mtime_ms, resp.mtime_ms,
            "the response's mtime_ms is the reader's own value, handed back verbatim"
        );
    }

    /// The reason this route exists. A poll holds the mtime from its last read;
    /// if the append lands inside that same millisecond the reader
    /// short-circuits and the panel never updates. Assert the append is visible
    /// to a reader carrying the PRE-append mtime.
    #[test]
    fn append_moves_the_mtime_so_the_next_read_is_not_short_circuited() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";

        let seed = append_req(
            &config_dir,
            project_path,
            "sess",
            TranscriptRecordKind::Prompt,
        );
        append_transcript_record_core(&seed).expect("seed append succeeds");

        // What a polling caller holds after its last read.
        let first = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        assert_eq!(first.prompts.len(), 1);
        // Same mtime handed back short-circuits — the state the panel is in
        // between appends.
        let idle =
            read_user_prompts(&config_dir, project_path, "sess", Some(first.mtime_ms)).unwrap();
        assert!(
            idle.unchanged,
            "the reader short-circuits on an unchanged mtime"
        );

        let resp = append_transcript_record_core(&seed).expect("second append succeeds");
        assert_eq!(resp.previous_mtime_ms, Some(first.mtime_ms));
        assert_ne!(
            resp.mtime_ms, first.mtime_ms,
            "the fixture must guarantee the mtime moved, bumping it if the write \
             landed inside the previous tick"
        );

        let after =
            read_user_prompts(&config_dir, project_path, "sess", Some(first.mtime_ms)).unwrap();
        assert!(
            !after.unchanged,
            "the poll must see a change — this is the live-update path R1 covers"
        );
        assert_eq!(after.prompts.len(), 2, "and it must see the new record");
    }

    /// The collision hazard is back-to-back appends, which on a fast filesystem
    /// share one mtime tick. Every one of them must still move the mtime.
    #[test]
    fn back_to_back_appends_each_move_the_mtime() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";
        let req = append_req(
            &config_dir,
            project_path,
            "sess",
            TranscriptRecordKind::Prompt,
        );

        let mut last: Option<u64> = None;
        for i in 0..6 {
            let resp = append_transcript_record_core(&req).expect("append succeeds");
            assert_eq!(
                resp.previous_mtime_ms, last,
                "append #{i} must report the mtime it started from"
            );
            if let Some(previous) = last {
                assert!(
                    resp.mtime_ms > previous,
                    "append #{i} left the mtime at {} (was {previous}) — a poll holding \
                     the old value would miss it, or worse see it go backwards",
                    resp.mtime_ms
                );
            }
            last = Some(resp.mtime_ms);
        }
        let out = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        assert_eq!(
            out.prompts.len(),
            6,
            "all six appends are in the transcript"
        );
    }

    /// Every selectable kind must reach the verdict the section header claims —
    /// and the verdict is the READER's, measured, not the fixture's prediction.
    #[test]
    fn every_record_kind_reaches_the_readers_expected_verdict() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";

        let cases = [
            (TranscriptRecordKind::Prompt, true),
            (TranscriptRecordKind::MetaExpansion, false),
            (TranscriptRecordKind::CompactSummary, false),
            (TranscriptRecordKind::Sidechain, false),
            (TranscriptRecordKind::ToolResult, false),
            (TranscriptRecordKind::Assistant, false),
        ];

        let mut expected_prompts = 0usize;
        let mut expected_records = 0usize;
        let mut surviving_uuids = Vec::new();
        for (kind, should_surface) in cases {
            let req = append_req(&config_dir, project_path, "sess", kind);
            let resp = append_transcript_record_core(&req).expect("append succeeds");
            assert_eq!(
                resp.visible_to_reader, should_surface,
                "{kind:?}: the reader's verdict disagrees with the documented table"
            );
            expected_records += 1;
            if should_surface {
                expected_prompts += 1;
                surviving_uuids.push(resp.uuid.clone());
            }
            assert_eq!(
                resp.prompts_after, expected_prompts,
                "{kind:?}: prompt count"
            );
            assert_eq!(
                resp.records_after, expected_records,
                "{kind:?}: record count"
            );
        }

        // Every kind was written; only the prompt survives the filter.
        let out = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        let ids: Vec<&str> = out.prompts.iter().map(|p| p.uuid.as_str()).collect();
        assert_eq!(
            ids, surviving_uuids,
            "exactly the operator-authored prompt reaches the panel"
        );
    }

    /// `reset` gives a manual test a known empty starting state without needing
    /// a second route to clear the file; the default appends instead.
    #[test]
    fn reset_truncates_before_appending_and_the_default_appends() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";
        let req = append_req(
            &config_dir,
            project_path,
            "sess",
            TranscriptRecordKind::Prompt,
        );

        append_transcript_record_core(&req).unwrap();
        let second = append_transcript_record_core(&req).unwrap();
        assert_eq!(
            second.records_after, 2,
            "the default is append, not overwrite"
        );
        assert!(!second.created, "the file already existed");

        let mut reset = req.clone();
        reset.reset = true;
        let resp = append_transcript_record_core(&reset).unwrap();
        assert_eq!(resp.records_after, 1, "reset truncates first");
        assert_eq!(resp.prompts_after, 1);
        let out = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        assert_eq!(out.prompts.len(), 1);
        assert_eq!(out.prompts[0].uuid, resp.uuid);
    }

    /// A transcript whose last line has no trailing newline must not have the
    /// new record welded onto it — that would corrupt BOTH records, and the
    /// reader skips malformed lines silently, so the append would just vanish.
    #[test]
    fn an_append_onto_a_newline_less_transcript_stays_valid_jsonl() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";
        let path = session_transcript_path(&config_dir, project_path, "sess");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // No trailing newline, exactly as a truncated/hand-written file looks.
        std::fs::write(
            &path,
            r#"{"type":"user","uuid":"pre","timestamp":"t0","message":{"role":"user","content":"already here"}}"#,
        )
        .unwrap();

        let req = append_req(
            &config_dir,
            project_path,
            "sess",
            TranscriptRecordKind::Prompt,
        );
        let resp = append_transcript_record_core(&req).expect("append succeeds");
        assert_eq!(resp.records_after, 2);

        let out = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        let ids: Vec<&str> = out.prompts.iter().map(|p| p.uuid.as_str()).collect();
        assert_eq!(
            ids,
            vec!["pre", resp.uuid.as_str()],
            "both the pre-existing record and the appended one parse"
        );
    }

    /// A caller-supplied uuid/timestamp is used verbatim, so a gate can pin the
    /// exact card it expects the panel to render.
    #[test]
    fn a_caller_supplied_uuid_and_timestamp_are_used_verbatim() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";
        let mut req = append_req(
            &config_dir,
            project_path,
            "sess",
            TranscriptRecordKind::Prompt,
        );
        req.uuid = Some("pinned-uuid".to_string());
        req.timestamp = Some("2026-08-26T12:00:00Z".to_string());
        req.text = Some("pinned text".to_string());

        let resp = append_transcript_record_core(&req).unwrap();
        assert_eq!(resp.uuid, "pinned-uuid");

        let out = read_user_prompts(&config_dir, project_path, "sess", None).unwrap();
        assert_eq!(out.prompts[0].uuid, "pinned-uuid");
        assert_eq!(out.prompts[0].timestamp, "2026-08-26T12:00:00Z");
        assert_eq!(out.prompts[0].text, "pinned text");
    }

    /// Validation: the triple is required, and `session_id` is refused if it
    /// could escape the transcript directory — it is interpolated into a
    /// filename, and the reader could never open such a path anyway.
    #[test]
    fn append_rejects_an_empty_triple_or_an_escaping_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let config_dir = temp.path().join("cfg");
        let project_path = r"D:\some\project";

        for field in ["config_dir", "project_path", "session_id"] {
            let mut req = append_req(
                &config_dir,
                project_path,
                "sess",
                TranscriptRecordKind::Prompt,
            );
            match field {
                "config_dir" => req.config_dir = "   ".to_string(),
                "project_path" => req.project_path = String::new(),
                _ => req.session_id = " ".to_string(),
            }
            let err = append_transcript_record_core(&req)
                .err()
                .unwrap_or_else(|| panic!("an empty {field} must be rejected"));
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "{field}");
        }

        for bad in [
            "../escape",
            r"..\escape",
            "nested/sess",
            r"nested\sess",
            "C:sess",
        ] {
            let mut req = append_req(
                &config_dir,
                project_path,
                "sess",
                TranscriptRecordKind::Prompt,
            );
            req.session_id = bad.to_string();
            let err = append_transcript_record_core(&req)
                .err()
                .unwrap_or_else(|| panic!("session_id {bad:?} must be rejected"));
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "{bad:?}");
        }
    }

    /// The record shapes are the ones Claude Code actually writes, so the
    /// machine-flag predicate the reader uses must agree with what this fixture
    /// emits — checked against `is_machine_authored_user_record` directly so a
    /// renamed flag fails here rather than silently surfacing machine text.
    #[test]
    fn the_written_flags_are_the_ones_the_reader_filters_on() {
        for (kind, flag) in [
            (TranscriptRecordKind::MetaExpansion, "isMeta"),
            (TranscriptRecordKind::CompactSummary, "isCompactSummary"),
            (TranscriptRecordKind::Sidechain, "isSidechain"),
        ] {
            let record = build_transcript_record(kind, "u", "t", "body");
            assert_eq!(
                record.get(flag).and_then(|v| v.as_bool()),
                Some(true),
                "{kind:?} must carry {flag}"
            );
            assert!(
                crate::terminal::transcript::is_machine_authored_user_record(&record),
                "{kind:?} must read as machine-authored to the reader"
            );
        }
        let prompt = build_transcript_record(TranscriptRecordKind::Prompt, "u", "t", "body");
        assert!(
            !crate::terminal::transcript::is_machine_authored_user_record(&prompt),
            "a plain prompt must never read as machine-authored"
        );
    }

    /// The kind selector is part of the wire contract — a renamed variant
    /// silently breaks every stored body a manual test uses.
    #[test]
    fn record_kinds_serialize_with_their_documented_wire_names() {
        for (kind, wire) in [
            (TranscriptRecordKind::Prompt, "\"prompt\""),
            (TranscriptRecordKind::MetaExpansion, "\"meta_expansion\""),
            (TranscriptRecordKind::CompactSummary, "\"compact_summary\""),
            (TranscriptRecordKind::Sidechain, "\"sidechain\""),
            (TranscriptRecordKind::ToolResult, "\"tool_result\""),
            (TranscriptRecordKind::Assistant, "\"assistant\""),
        ] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), wire);
        }
        // And a body that omits `kind` defaults to a plain prompt.
        let req: AppendTranscriptRecordRequest = serde_json::from_str(
            r#"{"config_dir":"C:/cfg","project_path":"D:/p","session_id":"s"}"#,
        )
        .expect("the minimal documented body deserializes");
        assert_eq!(req.kind, TranscriptRecordKind::Prompt);
        assert!(!req.reset);
    }

    // -----------------------------------------------------------------------
    // Prompts-panel manual-test remediation, item 2 — a seeded row could never
    // BIND to a tab.
    //
    // `record_from_seed` hardcoded the two fields `terminal_list` reads back
    // through `sessionIdsByTerminal`: `terminal_id` to a synthetic
    // `term-<sessionId>` no live terminal can ever carry, and `config_dir` to
    // `None`. Between them, no seeded session could be attached to an on-screen
    // tab, and anything gating on `tab.claudeSessionId` — the per-session,
    // account-scoped panels, which also need the `configDir` that rides along —
    // was unreachable from a fixture. Both are now opt-in, defaulting to
    // exactly the old values.
    // -----------------------------------------------------------------------

    /// A seed carrying the two fields resolves them onto the record verbatim —
    /// they are ids/paths, not now-relative offsets.
    #[test]
    fn a_seed_can_now_bind_a_live_terminal_id_and_config_dir() {
        let rec = record_from_seed(
            &SeedLifecycleRecord {
                session_id: "sess-bind".to_string(),
                state: "open".to_string(),
                last_seen_offset_ms: 0,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: Some(-1_000),
                restore_pending_at: None,
                restore_tier: None,
                origin: Some("authoritative".to_string()),
                terminal_id: Some("terminal-live-7".to_string()),
                config_dir: Some("C:/claude/.claude-work".to_string()),
                write_transcript: false,
            },
            1_700_000_000_000,
        )
        .expect("valid seed row");

        assert_eq!(rec.terminal_id, "terminal-live-7");
        assert_eq!(rec.config_dir.as_deref(), Some("C:/claude/.claude-work"));
    }

    /// Absent stays absent: omitting them reproduces today's row byte-for-byte,
    /// so every pre-existing caller is unaffected.
    #[test]
    fn a_seed_that_omits_the_binding_fields_keeps_the_historical_row() {
        let rec = open_row("sess-3");
        assert_eq!(
            rec.terminal_id, "term-sess-3",
            "the synthetic default is unchanged"
        );
        assert_eq!(rec.config_dir, None);
    }

    /// THE CONSEQUENCE, pinned through the exact lookup `terminal_list` runs:
    /// a seeded row that names a live terminal id AND is confirmed resolves via
    /// [`SessionLifecycleStore::find_confirmed_open_by_terminal`] and carries
    /// the `config_dir` the `sessionIdsByTerminal` entry hands the frontend.
    /// Before the fix this could only ever be `None` — the synthetic
    /// `term-<sessionId>` matched no live terminal.
    #[test]
    fn a_seeded_row_binds_to_a_live_terminal_id_through_the_terminal_list_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        let bindable = |session_id: &str, terminal_id: Option<&str>| SeedLifecycleRecord {
            session_id: session_id.to_string(),
            state: "open".to_string(),
            last_seen_offset_ms: -1_000,
            closed_at_offset_ms: None,
            close_reason: None,
            page_id: None,
            zone_index: None,
            title: None,
            working_dir: None,
            confirmed_at: Some(-1_000),
            restore_pending_at: None,
            restore_tier: None,
            origin: Some("authoritative".to_string()),
            terminal_id: terminal_id.map(str::to_string),
            config_dir: Some("C:/claude/.claude-work".to_string()),
            write_transcript: false,
        };

        let req = SeedLifecycleRequest {
            records: vec![
                bindable("sess-bound", Some("terminal-live-7")),
                bindable("sess-unbound", None),
            ],
        };
        seed_lifecycle_store_at(&path, &req, now).expect("seed should succeed");

        let store = SessionLifecycleStore::open(&path).unwrap();
        let bound = store
            .find_confirmed_open_by_terminal("terminal-live-7")
            .expect("the seeded row resolves by the LIVE terminal id");
        assert_eq!(bound.claude_session_id, "sess-bound");
        assert_eq!(
            bound.config_dir.as_deref(),
            Some("C:/claude/.claude-work"),
            "the entry `sessionIdsByTerminal` emits carries the seeded configDir"
        );

        // The omitted-terminal-id row still lands on the synthetic default, so
        // it binds to nothing live — the pre-fix behaviour, unchanged.
        assert!(
            store
                .find_confirmed_open_by_terminal("sess-unbound")
                .is_none(),
            "a seed that names no terminal id binds to no live terminal"
        );
        assert!(
            store
                .find_confirmed_open_by_terminal("term-sess-unbound")
                .is_some(),
            "…it keeps the historical synthetic id instead"
        );
    }

    // -----------------------------------------------------------------------
    // The follow-up to the block above: a seeded binding must be OBSERVABLE.
    //
    // R2(b2) made `terminal_id` / `config_dir` seedable, and the read-back door
    // — whose whole point is "assert the seed round-tripped without reaching
    // into the filesystem" — emitted neither. A driver could set a binding and
    // could not learn whether it took. `open_records` closes that: the same
    // open rows, carrying the exact three fields
    // `find_confirmed_open_by_terminal` gates on.
    // -----------------------------------------------------------------------

    /// A seed body with a binding is now readable back THROUGH THE DOOR: the
    /// live terminal id, the config dir, and the confirmed bit that decides
    /// whether `terminal_list` will surface the row at all.
    #[test]
    fn the_read_back_door_reports_the_seeded_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        let req = SeedLifecycleRequest {
            records: vec![
                SeedLifecycleRecord {
                    session_id: "sess-bound".to_string(),
                    state: "open".to_string(),
                    last_seen_offset_ms: -1_000,
                    closed_at_offset_ms: None,
                    close_reason: None,
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at: Some(-1_000),
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: Some("authoritative".to_string()),
                    terminal_id: Some("terminal-live-7".to_string()),
                    config_dir: Some("C:/claude/.claude-work".to_string()),
                    write_transcript: false,
                },
                // The same row minus the confirmation: OPEN, so it is in the id
                // list, but NOT bound — the distinction the id list alone
                // cannot express.
                SeedLifecycleRecord {
                    session_id: "sess-provisional".to_string(),
                    state: "open".to_string(),
                    last_seen_offset_ms: -1_000,
                    closed_at_offset_ms: None,
                    close_reason: None,
                    page_id: None,
                    zone_index: None,
                    title: None,
                    working_dir: None,
                    confirmed_at: None,
                    restore_pending_at: None,
                    restore_tier: None,
                    origin: None,
                    terminal_id: Some("terminal-live-8".to_string()),
                    config_dir: None,
                    write_transcript: false,
                },
            ],
        };
        seed_lifecycle_store_at(&path, &req, now).expect("seed should succeed");

        let records = list_lifecycle_open_records_at(&path);
        assert_eq!(records.len(), 2, "both rows are open");

        let bound = &records[0];
        assert_eq!(bound.session_id, "sess-bound");
        assert_eq!(
            bound.terminal_id, "terminal-live-7",
            "the LIVE terminal id the seed named, not the synthetic default"
        );
        assert_eq!(
            bound.config_dir.as_deref(),
            Some("C:/claude/.claude-work"),
            "the configDir the sessionIdsByTerminal entry would carry"
        );
        assert!(bound.confirmed, "a confirmed row reads as bound");

        let provisional = &records[1];
        assert_eq!(provisional.session_id, "sess-provisional");
        assert_eq!(provisional.terminal_id, "terminal-live-8");
        assert_eq!(provisional.config_dir, None);
        assert!(
            !provisional.confirmed,
            "open is not bound: an unconfirmed row never reaches terminal_list"
        );

        // …and the read-back agrees with the lookup it stands in for.
        let store = SessionLifecycleStore::open(&path).unwrap();
        assert!(store
            .find_confirmed_open_by_terminal("terminal-live-7")
            .is_some());
        assert!(
            store
                .find_confirmed_open_by_terminal("terminal-live-8")
                .is_none(),
            "the door's `confirmed: false` and the real lookup must not disagree"
        );
    }

    /// A seed that names no terminal id reads back as the synthetic
    /// `term-<sessionId>` — visibly unbindable, rather than absent.
    #[test]
    fn the_read_back_door_shows_an_unbound_row_as_the_synthetic_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        let req = SeedLifecycleRequest {
            records: vec![SeedLifecycleRecord {
                session_id: "sess-nobind".to_string(),
                state: "open".to_string(),
                last_seen_offset_ms: -1_000,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: Some(-1_000),
                restore_pending_at: None,
                restore_tier: None,
                origin: None,
                terminal_id: None,
                config_dir: None,
                write_transcript: false,
            }],
        };
        seed_lifecycle_store_at(&path, &req, now).expect("seed should succeed");

        let records = list_lifecycle_open_records_at(&path);
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].terminal_id, "term-sess-nobind",
            "the historical synthetic id, which no live terminal carries"
        );
        assert!(
            records[0].confirmed,
            "confirmed and STILL unbindable — the two are independent"
        );
    }

    /// The id list is a projection of the record list, not a second read: same
    /// rows, same order. A caller reading them positionally must be right.
    #[test]
    fn the_open_id_list_is_exactly_the_record_lists_session_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let now = chrono::Utc::now().timestamp_millis();

        let row = |session_id: &str| SeedLifecycleRecord {
            session_id: session_id.to_string(),
            state: "open".to_string(),
            last_seen_offset_ms: -1_000,
            closed_at_offset_ms: None,
            close_reason: None,
            page_id: None,
            zone_index: None,
            title: None,
            working_dir: None,
            confirmed_at: None,
            restore_pending_at: None,
            restore_tier: None,
            origin: None,
            terminal_id: None,
            config_dir: None,
            write_transcript: false,
        };
        let req = SeedLifecycleRequest {
            records: vec![row("open-c"), row("open-a"), row("open-b")],
        };
        seed_lifecycle_store_at(&path, &req, now).expect("seed should succeed");

        let ids = list_lifecycle_open_at(&path);
        let records = list_lifecycle_open_records_at(&path);
        assert_eq!(ids, vec!["open-a", "open-b", "open-c"]);
        assert_eq!(
            ids,
            records
                .iter()
                .map(|r| r.session_id.clone())
                .collect::<Vec<String>>(),
            "the two lists must never disagree about rows or order"
        );
    }

    /// The door exists to be read OVER HTTP by an out-of-process driver, so the
    /// JSON key names are the contract — and nothing pinned them: every test of
    /// `open_records` calls the core function and reads Rust fields, which stay
    /// identical no matter what serde emits.
    ///
    /// `ListLifecycleOpenResponse` and its siblings in this module are
    /// snake_case (no `rename_all`), while the SEED record deliberately is
    /// camelCase — a driver writes `terminalId` and reads `terminal_id` back.
    /// That asymmetry is the module's existing convention rather than a defect,
    /// but it is exactly the kind of thing a well-meaning edit "tidies up",
    /// silently breaking every driver. Pin it.
    #[test]
    fn the_read_back_door_serializes_the_binding_fields_under_stable_keys() {
        let response = ListLifecycleOpenResponse {
            success: true,
            open_session_ids: vec!["sess-bound".to_string()],
            open_records: vec![OpenLifecycleRecord {
                session_id: "sess-bound".to_string(),
                terminal_id: "terminal-live-7".to_string(),
                config_dir: Some("C:/claude/.claude-work".to_string()),
                confirmed: true,
            }],
            path: "/tmp/terminal-sessions.json".to_string(),
            source: "snapshot-file",
        };

        let json = serde_json::to_value(&response).expect("response serializes");
        let record = &json["open_records"][0];
        assert_eq!(record["session_id"], "sess-bound");
        assert_eq!(record["terminal_id"], "terminal-live-7");
        assert_eq!(record["config_dir"], "C:/claude/.claude-work");
        assert_eq!(record["confirmed"], serde_json::Value::Bool(true));
        assert_eq!(
            json["open_session_ids"][0], "sess-bound",
            "the id list keeps its exact pre-existing shape"
        );

        // A dirless row emits an explicit null rather than dropping the key —
        // "bound but carries no config dir" is a real state a driver asserts on,
        // and an absent key is indistinguishable from an older build.
        let dirless = serde_json::to_value(OpenLifecycleRecord {
            session_id: "sess-dirless".to_string(),
            terminal_id: "terminal-live-8".to_string(),
            config_dir: None,
            confirmed: false,
        })
        .expect("record serializes");
        assert_eq!(dirless["config_dir"], serde_json::Value::Null);
        assert!(
            dirless.get("config_dir").is_some(),
            "the key must be present-and-null, not omitted"
        );
    }

    /// A PRESENT-but-blank `terminalId` is a 400, not a row bound to `""`.
    /// Omitting the field is the supported way to ask for the default.
    #[test]
    fn a_blank_terminal_id_is_rejected_rather_than_binding_to_nothing() {
        let mut seed = SeedLifecycleRecord {
            session_id: "sess-blank".to_string(),
            state: "open".to_string(),
            last_seen_offset_ms: 0,
            closed_at_offset_ms: None,
            close_reason: None,
            page_id: None,
            zone_index: None,
            title: None,
            working_dir: None,
            confirmed_at: Some(-1_000),
            restore_pending_at: None,
            restore_tier: None,
            origin: None,
            terminal_id: Some("   ".to_string()),
            config_dir: None,
            write_transcript: false,
        };
        let err = record_from_seed(&seed, 1_700_000_000_000)
            .expect_err("a blank terminalId must not be accepted");
        assert!(
            err.contains("terminalId must be non-empty"),
            "the error must name the field and the way out: {err}"
        );

        // The omitted form is still accepted — this rejects blank, not absent.
        seed.terminal_id = None;
        assert_eq!(
            record_from_seed(&seed, 1_700_000_000_000)
                .expect("omitted is fine")
                .terminal_id,
            "term-sess-blank"
        );
    }

    /// Same for `configDir`: blank is a mistake, absent is a supported row.
    #[test]
    fn a_blank_config_dir_is_rejected_rather_than_seeding_an_empty_path() {
        let mut seed = SeedLifecycleRecord {
            session_id: "sess-blank-dir".to_string(),
            state: "open".to_string(),
            last_seen_offset_ms: 0,
            closed_at_offset_ms: None,
            close_reason: None,
            page_id: None,
            zone_index: None,
            title: None,
            working_dir: None,
            confirmed_at: None,
            restore_pending_at: None,
            restore_tier: None,
            origin: None,
            terminal_id: None,
            config_dir: Some(String::new()),
            write_transcript: false,
        };
        let err = record_from_seed(&seed, 1_700_000_000_000)
            .expect_err("a blank configDir must not be accepted");
        assert!(err.contains("configDir must be non-empty"), "{err}");

        seed.config_dir = None;
        assert_eq!(
            record_from_seed(&seed, 1_700_000_000_000)
                .expect("omitted is fine")
                .config_dir,
            None
        );
    }

    /// The blank-field rejection reaches the ROUTE core as a 400, and the seed
    /// is refused whole — no partial store write.
    #[test]
    fn a_blank_binding_field_fails_the_whole_seed_with_a_400() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("terminal-sessions.json");
        let req = SeedLifecycleRequest {
            records: vec![SeedLifecycleRecord {
                session_id: "sess-ok".to_string(),
                state: "open".to_string(),
                last_seen_offset_ms: 0,
                closed_at_offset_ms: None,
                close_reason: None,
                page_id: None,
                zone_index: None,
                title: None,
                working_dir: None,
                confirmed_at: None,
                restore_pending_at: None,
                restore_tier: None,
                origin: None,
                terminal_id: Some(String::new()),
                config_dir: None,
                write_transcript: false,
            }],
        };
        let (status, message) =
            seed_lifecycle_store_at(&path, &req, chrono::Utc::now().timestamp_millis())
                .expect_err("blank terminalId is a bad request");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            message.contains("terminalId must be non-empty"),
            "{message}"
        );
        assert!(
            !path.exists(),
            "a rejected seed must not have written a partial store"
        );
    }
}
