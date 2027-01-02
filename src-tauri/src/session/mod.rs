//! Unified Session primitive — plan
//! [`2026-05-22-coord-native-session-coordination`] §D1 + §Phase 2.
//!
//! Today the runner has three parallel session concepts:
//!
//! - [`crate::terminal::TerminalManager`] (PTY-backed shell sessions)
//! - [`crate::claude_session::ClaudeSession`] (Claude CLI subprocesses)
//! - Workflow sessions (`unified_workflow_executor` + `task_runs`)
//!
//! Plan §D1 makes them one [`Session`] lifecycle with a typed
//! [`SessionKind`] discriminator. The transport for each kind lives under
//! [`transport`]; the wire shapes (SessionKind, SessionState,
//! SessionEventKind, Intent) mirror `qontinui-coord/src/sessions.rs`
//! byte-for-byte so the runner-side struct serializes verbatim into
//! `coord.sessions.intent` / `coord.sessions.session_kind` /
//! `coord.sessions.state` columns.
//!
//! ## Phase 2 scope (this PR)
//!
//! - Wire shapes that match `coord.sessions` exactly
//! - [`Session::start`] / [`SessionHandle`] lifecycle with transport
//!   selection
//! - [`Intent`] validation
//! - Local outbox ([`local_store::OutboxWriter`]) — JSON-lines per
//!   precedent in `wrappers/registry.rs` (see deviation note there); the
//!   plan calls out SQLite, but adding rusqlite for an outbox we read
//!   sequentially adds a new native dep + migration surface for no
//!   benefit over a JSONL file.
//! - Tauri command surface (see `commands::session`) — `session_start`,
//!   `session_focus`, `session_close`, `session_describe`,
//!   `session_steal {reason}`
//!
//! ## Out of scope (deferred to later phases)
//!
//! - **Phase 3** — the coord-sync push/heartbeat loop is a stub in
//!   [`coord_sync`]. Local outbox is written; nothing pushes to coord yet.
//! - **Phase 4** — frontend command callers (`SessionContext`) cut over
//!   from the legacy `terminal_*` / `ai_session_*` commands.
//! - **Phase 9** — the existing `commands/terminal.rs`,
//!   `claude_session/` (9 files), and legacy session tables are kept in
//!   place. They're load-bearing for ~24 consumers across `productivity`,
//!   `coordinator`, `executor`, `mcp`, `fixer`, `follow_up`,
//!   `zombie_sweep`. Phase 9 deletion happens after Phase 4 frontend
//!   cutover routes the consumers through this primitive.
//!
//! ## Why an additive layer instead of a wholesale rewrite?
//!
//! Per `CLAUDE.md` "Delete over deprecate" and the plan's "no backward
//! compat" stance, the long-term plan is deletion. But the plan's
//! own §Phase 9 explicitly slates `commands/terminal.rs` + `claude_session/`
//! for deletion AFTER Phase 4 wires the frontend to the new commands. The
//! existing modules have ~24 in-crate consumers (productivity workers,
//! coordinator deconflicter, etc.) and front-end Tauri commands that the
//! runner UI calls today. Deleting them in Phase 2 would break the
//! runner. Phase 2 is the **substrate** for Phase 4 — the new commands
//! coexist with the old ones, and Phase 9 cleans up once the new path
//! has fully absorbed the old surface.

pub mod attach; // Remote-attach grants: the `attach_request` directive arm + device-bound catch-up poll (plan 2026-08-31-remote-session-tabs-in-runner-terminal, Phase 3c)
pub mod census; // Machine-wide live Claude session census → POST /coord/session-census/:device_id (plan 2026-10-01-a-commit-author-session-is-unreachable-because-every-session-roster-is-per-account, Phases 2+4)
pub mod classify_finished; // Which children of a finished session's `claude` are process-creation shims, proven by `classify_child`: the census goes by that instead of the 60 s boot-window rule (plan 2026-11-04-runner-finished-close-closes-nothing-on-any-box, Phase 2b)
pub mod claude_activity; // The ACTIVITY axis of a live `claude` (working/idle/stale/unknown) — report-only, rendered as /restart-readiness live_claude.by_activity (plan 2026-09-29-quiet-is-measured-by-session-existence-and-machine-wide-so-a-24x7-box-never-gets-one, Phase 6)
pub mod claude_hook;
pub mod claude_session_registry;
pub mod closed_sessions; // The closed sessions of the Session Manager's Recently closed list, in a file of their own (plan 2026-12-23-finished-sessions-close-themselves, D6)
pub mod closeout_spool; // Producer for the two closeout outbox kinds — the loopback coord-write forwarders spool here when coord is UNREACHABLE (plan 2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline, Phase 3)
pub mod closing; // Finished sessions close themselves: which finish stands, what still lives in the tab, the typed /exit, the list of those still open (plan 2026-12-23-finished-sessions-close-themselves)
pub mod codex_capture; // Codex read-back identity: the session id from its rollout file, matched by cwd (plan 2026-09-20-ai-session-handling-is-claude-shaped, Phase 6)
pub mod continuation_finish_relay; // Relays a gate continuation's own work_completed/work_abandoned onto session_status finished, on its own ticker (plan 2026-10-28-finished-gate-continuations-never-free-a-slot-so-the-box-deadlocks-at-the-continuation-cap, Phase 2)
pub mod continuation_outcome_outbox; // Durable retry for a gate continuation's consume OUTCOME post (plan 2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume, Phase 2)
pub mod coord_identity; // THE seam that re-keys a pane's coord row to the harness id pid-exact evidence names — hook, rung 2, R2 resume (plan 2026-10-23-a-hookless-resume-in-a-runner-pane-leaves-the-session-with-no-active-coord-row, D1)
pub mod coord_sync;
pub(crate) mod coord_sync_finish_ack; // What a coord answer to the runner's `finished` PATCH proves — finish_synced is stamped only on an observed `finished` row (plan 2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status, Phase 4)
pub mod coord_transport_rung; // WHICH transport rung carried a coord call — the producer for `coord-transport-rung` session events (plan 2026-09-07-no-per-session-record-of-which-transport-rung-carried-a-coord-read, Phase 1)
pub mod create; // Remote-CREATE grants: the `create_request` directive arm + device-bound catch-up poll — the attach twin, so the target verifies a create grant itself instead of trusting the relay (plan 2026-09-11-headless-runner-parity-from-a-headed-runner, Phase 3b)
#[cfg(test)]
pub(crate) mod drain_probe; // Loopback coord that fails a test when a response body is left unread (lifecycle plan Phase 85)
pub mod duplicate_hosts; // Report a session live in two processes from the provider registry, report-only (plan 2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions, Phase 5)
pub mod failure; // One session-failure taxonomy + classifier + recovery table (plan 2026-09-20-ai-session-handling-is-claude-shaped, Phase 7)
pub mod failure_recovery; // Records, announces and executes the recovery policy for a classified failure (same plan, Phase 7)
pub mod handoff;
pub mod identity_stamp; // Reports every session id this machine can resolve (account root + names, live or ended) to coord's POST /coord/session-identity/:device_id (plan 2026-10-19-session-lookup-by-name-shows-claude-account-in-web, Phase 2)
pub mod in_flight; // The ONE session-scope in-flight registry — migration, resume door and respawn receiver; held by the lifecycle poll (plan 2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn, Phase 4)
pub mod intent;
pub mod launch_spec; // The profile-driven AI-CLI launch builder: one flag model, argv + PTY renderers (moved from claude_session/ by plan 2026-09-20-ai-session-handling-is-claude-shaped, Phase 6)
pub mod live_holders; // The ONE pid -> runner-pane attribution for live claude processes (plan 2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity, Phase 2)
pub mod local_store;
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod npm_claude_fixture; // A real-process npm-installed `claude` (`node`, registry-named) for tests that cross the real /proc table and registry read (plan 2026-11-18-runner-npm-claude-liveness-follow-ups-arming-through-population-entries-and-round-3-nits, Phase 1)
pub mod observation_epoch; // The last instant the liveness poll could SEE the process table — bounds open-row restore admission (plan 2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set, Phase 2)
pub mod operator_touch; // Operator-touch idempotency-key + payload builder, shared by every B2 trigger (plan 2026-08-27-operator-touch-observation-runner-emitter, Phase B2)
pub mod operator_touch_close; // The runner closes the touches it opened: the persisted open set, the D4 close words, the input/orphan signals (plan 2026-10-05-operator-touch-close-path, Phase 3)
pub mod output_pipe;
pub mod pane_label; // The ONE composition of a pane's conversation label, `<name> · <id8>` (plan 2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity, Phase 4)
pub mod pane_store;
pub mod past_sessions;
pub mod permission_accept; // The ONE decision on whether the runner pad answers a PermissionRequest dialog, behind the permission_auto_accept dial (plan 2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch, Phase 2)
pub mod permission_prompt_capture; // Classify every permission prompt the Notification intake hears into a per-class hourly aggregator (plan 2026-10-14-permission-prompts-are-never-recorded-so-guard-rules-grow-on-anecdote, Phase 2)
pub mod provider_adapter;
pub mod reconcile;
pub mod redact;
pub mod respawn;
pub mod restore_census; // Pre/post-restart session census — the G6 outcome check behind GET /control/sessions/restore-census
pub mod restore_record_emitter;
pub mod resume_argv; // The persisted launch argv and the shell-inert `--resume` relaunch built from it (plan 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions, Phase 6 / D11)
pub mod resume_door; // POST /control/sessions/resume — local resume of closed unfinished sessions (plan 2026-10-06-closed-sessions-whose-work-is-unfinished, Phase 4)
pub mod run_record_emitter; // Session RUN records -> coord.session_runs (plan 2026-10-23-session-duration-by-work-type-and-per-device-session-load, Phase 4)
pub mod served_residue; // The served-corpus residue rule: which untracked files of a tree are the runner's own copies and no work of its session — the runner half of qontinui-claude-config session-closeable.sh (plan 2026-11-03-the-runners-served-claude-corpus-makes-every-no-op-closeout-not-closeable, Phase 2)
pub mod session_id; // The ONE Rust answer to "is this a usable provider session id?" — mirrors the frontend isValidSessionId (plan 2026-08-23-single-source-derived-facts, item 1 step 1)
pub mod session_ledger; // Rebuild-safe, DISK-persisted open-session ledger — the post-rebuild "what did not come back" report (plan 2026-08-22-wip-custody, Phase 4)
pub mod session_lifecycle_store;
pub mod session_org_store; // Operator-defined Session Manager organization (groups, pins, tags, recently closed, saved views) — plan 2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search, Phase 2
pub mod session_transcript_tailer; // Interactive-pane Claude Code transcript -> coord transcript stream (plan 2026-08-26-claude-code-session-repository-in-qontinui-web, Phase 2)
pub(crate) mod set_aside; // A file that could not be read is kept beside its next version for two weeks
pub mod shutdown_marker;
pub mod snapshot_history;
pub mod spawn_prompt; // The spawn-time system-prompt carrier: ONE composed file (briefing + policy body) via --append-system-prompt-file (plan 2026-09-15-runner-policy-injection-off-sessionstart-hook-channel, Phase 1)
                      // Moved to the lib crate (`qontinui_runner_lib::tenant_pin`) so `coord_doctor`
                      // can read the same pin the proxy does — see the lib declaration for why.
                      // Re-exported here so every `crate::session::tenant_pin::…` path is unchanged.
pub use qontinui_runner_lib::tenant_pin;
pub mod finish_heal; // Heal finished marks stamped synced over a write coord never applied; the finish read-back's coord.observed (plan 2026-11-05-finish-synced-is-stamped-on-a-2xx-that-did-not-move-session-status, Phase 5)
pub mod finish_net_retire; // Every runner finish door retires the finished session's implement→ship nets BEFORE writing the mark (plan 2026-11-23-an-operator-finish-from-the-runner-ui-still-fires-the-finished-sessions-implement-ship-net, Phase 1)
pub mod launch_consumed_spool; // Undelivered launch-ledger `consumed` acks spooled to the session outbox and replayed by the CoordSync drain (plan 2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded, Phase 1.3)
pub mod spawn_report_spool; // Undelivered `spawn-failed` reports spooled to the session outbox and replayed by the CoordSync drain (plan 2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling, Phase 6)
pub mod stop_reason; // "Why did my session stop?" — the typed answer behind GET /sessions/{id}/stop-reason (plan 2026-09-20-the-published-product-works-without-knowing-a-development-environment-exists, C5)
pub mod stray_wait; // Tells a wait loop that can never end from work, so the census does not call a finished session busy because of one (plan 2026-10-23-finished-sessions-stay-busy-behind-background-wait-loops-that-can-never-exit, Phase 4)
pub mod terminal_door_key; // Door-scoped keys derived from a terminal's per-spawn secret (beside permission_accept's grant registry): how a loopback request proves WHICH terminal it comes from (plan 2026-11-05-transcript-bind-refuses-a-hosted-session-whose-only-key-is-the-workdir-nonce, Phase 2)
pub mod tracking_health;
pub mod transcript_autobind; // The watcher binds EVERY transcript it sees to a coord session (plan 2026-10-06-closed-sessions-whose-work-is-unfinished-are-found-fleet-wide-and-resumed, Phase 1)
pub mod transcript_emitter;
pub mod transcript_facts; // What a transcript says happened after a finish (turn opener, assistant work, the end of the turn), from the newest copy (plan 2026-11-16-finished-close-mints-its-close-authority-from-the-served-close-conditions, D6)
pub mod transcript_last_turn; // When a transcript last had a TURN, cached per (len, mtime) — orders a migrated session's copies and stamps last_acted_at (plan 2026-10-19-session-lookup-by-name-shows-claude-account-in-web, Phase 2)
pub mod transport;
pub mod usage_totals; // Per-session, per-model token usage off live Claude Code transcripts -> `usage_totals` outbox rows (plan 2026-10-09-kpi-telemetry-and-dashboards, Phase 1)
pub mod wind_down_executor; // The wind-down TICK: one pass of `closing`, then the finished, idle sessions of a drained computer (plan 2026-09-13-drained-runner-never-reaches-idle, Phase 4); and the one way to a typed /exit for both
pub mod wind_down_observer; // Wind-down eligibility observation — the one entry point readiness and the drain wind-down tick share (plan 2026-09-13-drained-runner-never-reaches-idle)
pub mod workspace_tenant; // The workspace's own tenant declaration — tiers 1-3 of coord_mcp's authority order (plan 2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin, D1/Phase 1)

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use thiserror::Error;
use uuid::Uuid;

use crate::auth::TenantScope;

pub use coord_sync::ResumeProbe;
pub use intent::{Intent, IntentError};
pub use transport::{DynTransport, ExternalTransport, Transport, TransportError, TransportHandle};

// ---------------------------------------------------------------------------
// Wire types — must match `coord.sessions` (snake_case enum variants, exact
// variant set). Cross-reference: qontinui-coord/src/sessions.rs ~146-202.
// ---------------------------------------------------------------------------

/// Discriminator for a [`Session`]. Mirrors the `coord.sessions.session_kind`
/// CHECK constraint and Phase 1's wire enum 1:1 — the runner serializes
/// directly into the coord column.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    TerminalShell,
    TerminalClaude,
    Agentic,
    Workflow,
    Automation,
    Debug,
}

impl SessionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::TerminalShell => "terminal_shell",
            SessionKind::TerminalClaude => "terminal_claude",
            SessionKind::Agentic => "agentic",
            SessionKind::Workflow => "workflow",
            SessionKind::Automation => "automation",
            SessionKind::Debug => "debug",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "terminal_shell" => SessionKind::TerminalShell,
            "terminal_claude" => SessionKind::TerminalClaude,
            "agentic" => SessionKind::Agentic,
            "workflow" => SessionKind::Workflow,
            "automation" => SessionKind::Automation,
            "debug" => SessionKind::Debug,
            _ => return None,
        })
    }
}

/// Mirrors `coord.sessions.state` CHECK constraint and Phase 1 wire enum
/// 1:1.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Active,
    PendingResolution,
    Stale,
    Closed,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Active => "active",
            SessionState::PendingResolution => "pending_resolution",
            SessionState::Stale => "stale",
            SessionState::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => SessionState::Active,
            "pending_resolution" => SessionState::PendingResolution,
            "stale" => SessionState::Stale,
            "closed" => SessionState::Closed,
            _ => return None,
        })
    }
}

/// Event kinds published on `qontinui.sessions.<tenant>.<machine>.<kind>`.
/// Mirrors Phase 1 wire enum 1:1 — `OutputChunk` (Phase 8) and
/// `HandoffRequest` (Phase 7) are pre-declared for stable wire shape.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventKind {
    Started,
    StateChange,
    Closed,
    Heartbeat,
    ClaimStolen,
    /// Durable output chunk (plan `2026-07-09-runner-session-history-cloud-sync`
    /// §3.2): written by [`transcript_emitter::TranscriptEmitter`] with payload
    /// `{stream, chunk_offset, payload_b64}`, drained to
    /// `POST /sessions/:id/output`. (The live PTY stream bypasses the outbox
    /// via [`output_pipe`] — lossy by design.)
    OutputChunk,
    /// Phase 7 — defined now, published when handoff lands.
    HandoffRequest,
    /// Remote-attach grant directive (plan
    /// `2026-08-31-remote-session-tabs-in-runner-terminal`, D6): coord
    /// publishes it on the TARGET device's machine subject when it mints an
    /// attach grant; the runner never emits it. Consumed by
    /// [`attach::parse_attach_push`].
    AttachRequest,
    /// Commit ↔ session lineage push-report (plan
    /// `2026-06-07-coord-commit-session-lineage.md`, Population path 2).
    /// Drained to `POST /coord/commits/report {repo, branch, shas[]}`; the
    /// payload carries `{repo, branch, shas}` and NO session id (coord resolves
    /// the session server-side from `(repo, branch)`).
    CommitReport,
    /// Work-progress report (plan
    /// `2026-06-25-session-progress-reporting-and-agent-session-linkage.md`).
    /// Drained to `PATCH /sessions/:id {progress:{…}}`, advancing
    /// `coord.sessions.last_progress_at` on a *work-activity* boundary —
    /// orthogonal to the liveness `Heartbeat`. Emitted on operator interaction
    /// by [`crate::claude_session::coord_register::AiCoordRegistrar::progress_on_interaction`].
    Progress,
    /// Helper Task Queue (plan `2026-06-29-helper-task-queue`, Phase 1.3).
    /// Drained to `POST /coord/helper-tasks`; the payload is the full
    /// `CreateHelperTaskRequest` body recorded by
    /// [`crate::helper_tasks::HelperTaskRegistrar`]. Best-effort: failures
    /// never block session events queued behind it (bounded per-record retry,
    /// then Ack-dropped); a coord `helper_task_queue_unavailable` 503
    /// (helper-task tables not migrated yet) is dropped with a warn.
    HelperTaskCreated,
    /// Restore-registry mirror (plan
    /// `2026-07-09-runner-session-history-cloud-sync` §3.4, Phase 4).
    /// Written by [`restore_record_emitter::RestoreRecordEmitter`] with the
    /// binding payload `{provider, authoritative_session_id, cwd,
    /// launch_command, restore_tier, machine_id}`; drained to coord's
    /// session-events ingest, which stores `event_kind` verbatim in
    /// `coord.session_events`. The hyphenated wire form ("restore-record")
    /// is the binding contract the web UI is built against.
    #[serde(rename = "restore-record")]
    RestoreRecord,
    /// Tenant agentic-memory record (plan
    /// `2026-07-10-tenant-agentic-memory-web-backend`, Phase 2). Written by
    /// [`crate::memory::tenant_sync`] into its own dedicated
    /// `memory-outbox.jsonl` (NOT the session outbox — the coord drain never
    /// sees it); the tenant-memory drain batches these to the web backend's
    /// `POST /api/v1/memory/records`. Payload is the wire record
    /// `{title, content, kind, importance, source}`.
    MemoryRecord,
    /// Closeout gate registration (plan
    /// `2026-08-28-closeout-has-no-durable-store-when-the-runner-is-offline`,
    /// Phase 2). The durable local record of a gate an `/unattended` closeout
    /// could not hand to coord because coord was genuinely UNREACHABLE (not
    /// merely uncredentialed — that is the sibling phase's bootstrap).
    ///
    /// Rides the SESSION outbox, not a second file: it drains to coord like
    /// every other coord-bound kind, so it reuses the one drain → auth →
    /// retry → ack machinery. (`MemoryRecord` above has its own file only
    /// because it drains to a *different* backend.)
    ///
    /// Drained to `POST /coord/work-units/<slug>/register-gate`. Payload is
    /// the full register-gate body plus the slug the path needs:
    ///
    /// ```json
    /// {
    ///   "work_unit_slug": "2026-08-28-some-plan",   // required — path segment
    ///   "predicate":      { "kind": "pr_merged", … },// required, verbatim
    ///   "phase_name":     "Phase 2",                 // required
    ///   "continuation_spawn": { … },                 // optional
    ///   "clearance_audience": "operator",            // optional
    ///   "expires_at":         "<rfc3339>",           // optional
    ///   "gate_class":         "…",                   // optional
    ///   "work_unit_upsert":   { "title": …, "status": … } // optional bootstrap
    /// }
    /// ```
    ///
    /// `work_unit_upsert` is a LAZY bootstrap: the drain sends it to
    /// `POST /coord/work-units/upsert` **only** after coord answers 404
    /// `work_unit_not_found`, then re-registers once. It is never sent
    /// unconditionally, because coord's upsert overwrites every column it
    /// carries — a row replayed hours later would otherwise stamp a live work
    /// unit's title/status back to whatever the offline session recorded.
    ///
    /// Best-effort with the same posture as [`Self::HelperTaskCreated`]:
    /// bounded per-record retry, then Ack-dropped, so a row that can never
    /// succeed never wedges the session events queued behind it.
    GateRegistration,
    /// Closeout finding (same plan/phase as [`Self::GateRegistration`]) — the
    /// durable local record of an `/unattended` finding coord was unreachable
    /// to receive. Also rides the SESSION outbox.
    ///
    /// Drained to `POST /coord/agent-findings` with the payload forwarded
    /// VERBATIM as the request body:
    /// `{title, body, kind?, scope?, topic?, resource_keys?, artifact_refs?,
    /// supersedes?}`.
    ///
    /// Verbatim is load-bearing in both directions. Coord's `PostFindingBody`
    /// is `deny_unknown_fields`, so a producer must write no key outside that
    /// set; and `tenant_id` / `author_session` / `author_device` are caller
    /// IDENTITY, lifted from the presented credential and REJECTED BY NAME
    /// with a 400 when they appear in a body — so a producer must never
    /// record them either. Best-effort, same posture as above.
    FindingPosted,
    /// Session FINISHED marker (plan
    /// `2026-09-01-session-finished-marker-and-unfinished-resume`, Phase 2).
    /// Drained to `PATCH /sessions/:id {progress:{session_status:"finished",
    /// last_progress_at}}` (the payload's `finished_at`, so coord dates the
    /// finish at the mark rather than at the drain) — the same door `Progress` uses, so the target is the URL path and the
    /// peer-clobber trap in `coord_report_status` (which resolves an omitted
    /// `claude_code_session_id` to the device's most-recently-started session)
    /// does not apply to this rung.
    ///
    /// The WORK axis, orthogonal to the liveness `Heartbeat` and to `Closed`:
    /// a live session can be finished, and a closed one is usually not.
    Finished,
    /// WHICH transport rung carried one coord call (plan
    /// `2026-09-07-no-per-session-record-of-which-transport-rung-carried-a-coord-read`,
    /// Phase 1). Written by [`coord_transport_rung::RungEmitter`] from the
    /// runner's `/coord-mcp` proxy — one row per proxied call, so
    /// `success_metric/coord-mcp-first-rung-reachability` has a population to
    /// compute a baseline out of.
    ///
    /// Drained to `POST /sessions/:id/events {seq, event_kind, payload}`, the
    /// same ingest [`Self::RestoreRecord`] uses, which stores `event_kind`
    /// verbatim in `coord.session_events` and is idempotent on
    /// `(session_id, seq)`. The lane's `session_id` must therefore be a
    /// `coord.sessions.id` — the column that table references, NOT the
    /// `coord.agent_sessions.id` the proxy's caller-self header carries. The
    /// two are different id spaces; sending the wrong one 404s and the row is
    /// dropped.
    ///
    /// The hyphenated wire form (`"coord-transport-rung"`) follows
    /// [`Self::RestoreRecord`]'s precedent and stays inside coord's
    /// `validate_event_kind` charset (`[A-Za-z0-9_-]`, ≤ 64 chars).
    ///
    /// Payload is the v1 shape
    /// [`coord_transport_rung::RungObservation::payload`] builds. Two halves,
    /// kept distinguishable on purpose: the CALLER-DECLARED (advisory)
    /// `transport` / `reporter` / `reporter_step` / `attempted`, and the
    /// RUNNER-OBSERVED `outcome` / `door` / `operation` / `agent_session_id`.
    ///
    /// ⚠️ A kind with no [`coord_sync`] `push_record` arm is ACK-DROPPED at
    /// `debug` level by that function's catch-all — written durably, drained,
    /// silently discarded, and acked as delivered, so the metric reads a clean
    /// zero with nothing erroring anywhere. This kind HAS an arm; never remove
    /// one without the other.
    #[serde(rename = "coord-transport-rung")]
    CoordTransportRung,
    /// A sensitive action an agent took OUTSIDE coord — a force-push, a ref
    /// deletion, a GitHub release, an npm/crate publish — detected from the
    /// session transcript once its `tool_result` succeeded (plan
    /// `2026-09-18-notifications-are-agent-actions-and-alerts-are-agent-work`,
    /// Phase 9; producer [`crate::terminal::commit_report::SensitiveActionTracker`]).
    ///
    /// Drained to `POST /coord/agent-notifications` — the HTTP twin of
    /// `coord_notify_sensitive_action` — with the payload forwarded VERBATIM
    /// as the body: `{action, artifact, reversible, repo?, undo?}`. Coord's
    /// body is `deny_unknown_fields`, so the payload must hold nothing else
    /// (no `tenant_id`; the lane's tenant resolves from the registry or the
    /// default slot). A coord that predates the `undo` field answers 400
    /// naming it; the drain then retries ONCE without `undo`.
    ///
    /// Best-effort, same posture as [`Self::FindingPosted`].
    AgentNotification,
    /// One operator touch — the runner-observed half of *"how often does an
    /// agent stop short and make a human do something?"* (plan
    /// `2026-08-27-operator-touch-observation-runner-emitter`, Phase B2, the
    /// runner emitter targeting the coord write route Phase B1 shipped as
    /// qontinui-coord#2288). Producers: [`crate::session::operator_touch`]
    /// (the shared idempotency-key + payload builder), called from the
    /// waiter-thread exit hooks (`session_exit`) and
    /// [`crate::terminal::operator_touch_watch`] (`idle_at_prompt`, riding the
    /// same grid-scan tick as [`crate::terminal::context_watcher`]) and the
    /// `Notification`-hook landing pad (`permission_prompt`).
    ///
    /// Drained to `POST /coord/sessions/operator-touch`. The payload is built
    /// by the producer and forwarded VERBATIM as the body — coord's
    /// `OperatorTouchBody` validates four closed vocabularies
    /// (`kind`/`policy_authorized`/`resolution`/`source`) plus the open
    /// `reason_code`, and NEVER reads `tenant_id` from the body (it comes from
    /// the verified device JWT). The runner only ever sends the three
    /// runner-observable `kind`s — `permission_prompt`, `idle_at_prompt`,
    /// `session_exit` — never `question`/`gate`, which are coord's own.
    ///
    /// `idempotency_key` is REQUIRED and caller-derived:
    /// `<coord_session_id>:<kind>:<epoch-bucket>`, bucket width 60s
    /// ([`crate::session::operator_touch::BUCKET_WIDTH_SECS`]) — see that
    /// module for why. coord stores `ON CONFLICT (idempotency_key) DO
    /// NOTHING`, so a repeat within one bucket collapses to one row rather
    /// than inflating the count; this producer ALSO holds a per-terminal
    /// once-per-episode latch at the source so a wedged session does not even
    /// spend the HTTP round trip on every tick.
    ///
    /// Best-effort, same posture as [`Self::HelperTaskCreated`]: a failure
    /// here must never block or slow a session (the whole point is
    /// observability, not gating), and coord's route is itself fail-open on
    /// every DB error (200 `recorded: false`) for the same reason.
    ///
    /// ⚠️ Like [`Self::CoordTransportRung`], a kind with no [`coord_sync`]
    /// `push_record` arm is ACK-DROPPED silently by that function's
    /// catch-all. This kind HAS an arm; never remove one without the other —
    /// `every_session_outbox_kind_has_a_dispatch_arm` fails if it is missed.
    #[serde(rename = "operator_touch")]
    OperatorTouch,
    /// A `spawn-failed` report coord did not receive (plan
    /// `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`,
    /// Phase 6). Written by [`spawn_report_spool::spool_spawn_failed`] once the
    /// live POST's bounded attempts end UNDELIVERED (transport class only — a
    /// 4xx is coord's verdict and is never spooled), on a deterministic
    /// per-agent synthetic lane, because a refused launch has no session.
    ///
    /// Drained to `POST /agents/<agent_id>/spawn-failed` under the device
    /// credential, with the payload minus `agent_id` as the body
    /// (`{reason, exit_code, restarts_attempted, phase?, push_ref?, pr?}`):
    /// 2xx → Ack, 4xx → PermanentFailure (Ack-drop), transport/5xx → retry on
    /// the lane's backoff. NOT best-effort: until coord hears it, coord counts
    /// the allocation in flight.
    ///
    /// ⚠️ Like [`Self::CoordTransportRung`], a kind with no [`coord_sync`]
    /// `push_record` arm is ACK-DROPPED silently. This kind HAS an arm.
    SpawnFailedReport,
    /// A launch-ledger `consumed` ack coord did not receive (plan
    /// `2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded`
    /// Phase 1.3). Written by [`launch_consumed_spool::spool_launch_consumed`]
    /// when the live POST's bounded attempts end UNDELIVERED, on a
    /// deterministic per-agent synthetic lane. While undelivered it also bars
    /// the pending-launches replay from launching the agent again after a
    /// restart.
    ///
    /// Drained to `POST /coord/agents/launches/<agent_id>/consumed` with `{}`
    /// under the device credential: 2xx → Ack, 4xx → PermanentFailure
    /// (Ack-drop), transport/5xx → retry. NOT best-effort.
    ///
    /// ⚠️ Like [`Self::CoordTransportRung`], a kind with no [`coord_sync`]
    /// `push_record` arm is ACK-DROPPED silently. This kind HAS an arm.
    LaunchConsumedAck,
    /// A gate continuation's consume OUTCOME (`spawned` / `spawn_failed` /
    /// `work_unreported`), written to the outbox AHEAD of every durable
    /// outcome post and ACKed by that post's direct answer or by the drain
    /// (plan
    /// `2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume`,
    /// Phase 2). Producer and drain arm:
    /// [`continuation_outcome_outbox`]. Payload
    /// `{gate_id, device_id, outcome, detail?, claude_code_session_id?, dispatched_at?}`,
    /// drained to `POST /coord/gates/{gate_id}/continuation-consumed`.
    ///
    /// NOT best-effort and exempt from the serving-failure quarantine: on the
    /// `SpawnDespiteClaimError` path this record is the ONLY record of the
    /// consume, so it is retried until coord answers. One lane per gate.
    ///
    /// ⚠️ Like [`Self::CoordTransportRung`], a kind with no [`coord_sync`]
    /// `push_record` arm is ACK-DROPPED silently by that function's catch-all.
    #[serde(rename = "gate_continuation_outcome")]
    GateContinuationOutcome,
    /// One operator-input EPISODE — the supply half of the operator-touch
    /// instrument: a human (or an ambiguous door) put input on a session's
    /// PTY in this 60-second bucket (plan
    /// `2026-09-20-agents-sustained-per-operator-hour-needs-an-operator-touch-record`,
    /// Phase 2). Producer: [`crate::terminal::operator_input`], hooked into
    /// the `TerminalSession::write` / `submit_prompt` funnel, at most one per
    /// `(terminal, channel, bucket)`.
    ///
    /// Drained to `POST /coord/sessions/operator-input`, payload forwarded
    /// VERBATIM: `channel`, `actor_class` (`human` | `unknown` — never
    /// `automated`, which coord refuses with a typed 422),
    /// `session_state_at_input`, `occurred_at` (bucket start), the
    /// caller-formed `idempotency_key` `<coord_session_id>:input:<channel>:<bucket>`
    /// and, when known, `claude_code_session_id` — the harness id coord
    /// attributes the row to. Never content, never a byte count.
    ///
    /// Best-effort, same posture as [`Self::OperatorTouch`]. ⚠️ Same
    /// load-bearing-arm hazard: without its `push_record` arm the kind is
    /// ACK-DROPPED silently — `every_session_outbox_kind_has_a_dispatch_arm`
    /// fails if it is missed.
    #[serde(rename = "operator_input")]
    OperatorInput,
    /// One session RUN event — start, merge or end of one open→close interval
    /// of one lifecycle-store record, or of one agentic-plane registration
    /// (plan `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
    /// Phase 4; producer [`run_record_emitter::RunRecordEmitter`]).
    ///
    /// Drained to `POST /coord/session-runs` — NOT to the session-events
    /// ingest — with `payload.body` forwarded verbatim; `payload.tenant_id`
    /// only selects the device-JWT slot. Rides a dedicated per-session lane
    /// ([`run_record_emitter::run_lane`]), so a failing run row can hold back
    /// only that session's other run rows. A coord that predates the route
    /// (404/405) ACK-drops the row, as the restore-record mirror does.
    ///
    /// ⚠️ Like [`Self::CoordTransportRung`], a kind with no [`coord_sync`]
    /// `push_record` arm is ACK-DROPPED silently by that function's catch-all.
    /// This kind HAS an arm; `every_session_outbox_kind_has_a_dispatch_arm`
    /// fails if it is removed.
    #[serde(rename = "session_run")]
    SessionRun,
    /// CUMULATIVE token usage of one Claude Code session, per model (plan
    /// `2026-10-09-kpi-telemetry-and-dashboards`, Phase 1). Producer:
    /// [`session_transcript_tailer::SessionTranscriptTailer`], from the totals
    /// [`usage_totals::UsageLedger`] keeps off the live transcript.
    ///
    /// Drained to `POST /coord/sessions/{claude_code_session_id}/usage` with
    /// body `{models:[…]}` — an idempotent upsert of cumulative totals per
    /// `(session, model)`. The PATH key is the Claude Code session id the
    /// payload carries, NOT the outbox lane (the coord `sessions.id`).
    ///
    /// Its own delivery posture in `coord_sync`: an older row of a session is
    /// SUPERSEDED (ACKed unsent) by a newer pending one, since the newer
    /// carries everything the older did; a transient failure (a 503 while
    /// coord's table is not migrated, a 5xx, a timeout, a 429) neither blocks
    /// the session's chain nor drops the row — it is retried on its own
    /// backoff; a 4xx is ACK-dropped, because the next row re-sends the
    /// totals anyway.
    ///
    /// ⚠️ Like [`Self::OperatorTouch`], this kind HAS a `push_record` arm;
    /// never remove one without the other.
    UsageTotals,
    /// The CLOSE of an operator touch this runner opened (plan
    /// `2026-10-05-operator-touch-close-path`, Phase 3). Producer:
    /// [`crate::session::operator_touch_close`] — the first input after an
    /// `idle_at_prompt` / `permission_prompt` opened (`answered` /
    /// `self_resolved`, worded from #1857's door classifier), or the
    /// terminal's death (`abandoned`). `session_exit` is never closed here.
    ///
    /// Rides the SAME session lane as its open, so it drains after it in the
    /// per-session seq chain — and carries the open anyway (plan D1): the
    /// outbox acks any 2xx and drops an open after its transport budget, so
    /// coord inserts the carried open and the close in one transaction.
    ///
    /// Drained to `POST /coord/sessions/operator-touch/close` with body
    /// `{touch, resolution, close_actor_class?, observed_wait_ms?}`, built by
    /// [`crate::session::operator_touch_close::close_body`] from the recorded
    /// payload and this row's own `recorded_at` (the wait is close
    /// `recorded_at` − open `recorded_at`, one device clock — plan D3).
    ///
    /// Best-effort, same posture as [`Self::OperatorTouch`]; no retry on a
    /// `touch_not_found` 200. ⚠️ Same load-bearing-arm hazard: without its
    /// `push_record` arm the kind is ACK-DROPPED silently —
    /// `every_session_outbox_kind_has_a_dispatch_arm` fails if it is missed.
    #[serde(rename = "operator_touch_close")]
    OperatorTouchClose,
    /// What the runner's closer decided about a finished session, or found when
    /// it looked again at one it closed (plan
    /// `2026-12-23-finished-sessions-close-themselves`, Phase 4). Written by
    /// `session::closing::events` with payload `{event, tenant_id?}`; `event`
    /// is the body of `POST /sessions/:id/lifecycle-events`, sent as it stands.
    ///
    /// Not best-effort: coord counts a close only when its `closed` directly
    /// follows a `close_eligible`, and it orders the rows by their arrival. So
    /// a transport failure holds the session's later rows, as for every other
    /// kind of the session's own chain; a 4xx drops the row.
    LifecycleEvent,
}

impl SessionEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionEventKind::Started => "started",
            SessionEventKind::StateChange => "state_change",
            SessionEventKind::Closed => "closed",
            SessionEventKind::Heartbeat => "heartbeat",
            SessionEventKind::ClaimStolen => "claim_stolen",
            SessionEventKind::OutputChunk => "output_chunk",
            SessionEventKind::HandoffRequest => "handoff_request",
            SessionEventKind::AttachRequest => "attach_request",
            SessionEventKind::CommitReport => "commit_report",
            SessionEventKind::Progress => "progress",
            SessionEventKind::HelperTaskCreated => "helper_task_created",
            SessionEventKind::RestoreRecord => "restore-record",
            SessionEventKind::MemoryRecord => "memory_record",
            SessionEventKind::GateRegistration => "gate_registration",
            SessionEventKind::FindingPosted => "finding_posted",
            SessionEventKind::Finished => "finished",
            SessionEventKind::CoordTransportRung => "coord-transport-rung",
            SessionEventKind::AgentNotification => "agent_notification",
            SessionEventKind::OperatorTouch => "operator_touch",
            SessionEventKind::SpawnFailedReport => "spawn_failed_report",
            SessionEventKind::LaunchConsumedAck => "launch_consumed_ack",
            SessionEventKind::GateContinuationOutcome => "gate_continuation_outcome",
            SessionEventKind::OperatorInput => "operator_input",
            SessionEventKind::SessionRun => "session_run",
            SessionEventKind::UsageTotals => "usage_totals",
            SessionEventKind::OperatorTouchClose => "operator_touch_close",
            SessionEventKind::LifecycleEvent => "lifecycle_event",
        }
    }
}

// ---------------------------------------------------------------------------
// Session + SessionHandle
// ---------------------------------------------------------------------------

/// Errors raised by the [`Session`] lifecycle.
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("invalid intent: {0}")]
    Intent(#[from] IntentError),
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
    #[error("steal reason too short ({got} < {min} chars)")]
    StealReasonTooShort { got: usize, min: usize },
    #[error("session not found: {0}")]
    NotFound(Uuid),
    #[error("local outbox error: {0}")]
    Outbox(String),
    /// A provider confirmed a harness session id that is not a UUID. Coord's
    /// `UpdateSessionRequest::claude_code_session_id` is an `Option<Uuid>`, so
    /// sending it would fail the whole PATCH (heartbeat included) with a
    /// deserialize error. Refused locally instead — see
    /// [`SessionRegistry::confirm_claude_code_session_id`].
    #[error("confirmed claude_code_session_id is not a uuid: {0:?}")]
    InvalidClaudeCodeSessionId(String),
}

/// Minimum chars on a steal reason — plan §D14.
pub const MIN_STEAL_REASON_CHARS: usize = 10;

/// Description of an existing session, returned by [`SessionHandle::describe`]
/// and the `session_describe` Tauri command. Mirrors the subset of
/// `SessionRow` the frontend needs (tenant + device omitted — those are
/// constant per machine and the frontend already knows them).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDescription {
    pub id: Uuid,
    pub kind: SessionKind,
    pub state: SessionState,
    pub intent: Intent,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub last_heartbeat_at: Option<chrono::DateTime<chrono::Utc>>,
    pub closed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub parent_session_id: Option<Uuid>,
    /// The Claude Code session id this row is keyed by — the id the session
    /// actually runs under where the spawn path knows it (the identity seam's
    /// pinned id, Phase 2a) or a provider has confirmed it
    /// ([`SessionRegistry::confirm_claude_code_session_id`]), and the runner's
    /// own ambient `CLAUDE_CODE_SESSION_ID` only as a last-resort fallback.
    /// The same id the `prepare-commit-msg` hook stamps as the `Session-Id`
    /// git trailer, and the one coord's scoped session lookup resolves a
    /// caller by. Lets attribution be a join, not a hunt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_code_session_id: Option<String>,
    pub transport_handle_kind: &'static str,
}

/// Internal record stored in [`SessionRegistry`]. The transport is held as
/// an `Arc<dyn Transport>` so the handle methods can route back to it
/// without going through a global lookup.
struct SessionRecord {
    id: Uuid,
    kind: SessionKind,
    state: SessionState,
    intent: Intent,
    started_at: chrono::DateTime<chrono::Utc>,
    last_heartbeat_at: Option<chrono::DateTime<chrono::Utc>>,
    closed_at: Option<chrono::DateTime<chrono::Utc>>,
    parent_session_id: Option<Uuid>,
    /// Ambient `CLAUDE_CODE_SESSION_ID` at session start (the id that also
    /// lands in commit `Session-Id` trailers). `None` outside Claude Code.
    claude_code_session_id: Option<String>,
    transport: DynTransport,
    transport_handle: TransportHandle,
    /// Phase 8 (plan §D10) — the opt-in output-streaming pipe task, present
    /// only when `intent.share_output` was true at start. Held so it lives
    /// for the session's lifetime; aborted on close. `None` for the
    /// default (non-shared) session — zero overhead off the opt-in path.
    output_pipe: Option<tokio::task::JoinHandle<()>>,
    /// What this process knows about the tenant coord's row for this record
    /// carries — see [`RowTenant`]. Read by [`session_row_tenant`].
    row_tenant: RowTenant,
}

/// What this process knows about the tenant of a session's coord row, as
/// distinct from `intent.tenant_id` (the CURRENT stamp the data plane writes
/// under, which [`session_tenant_scope`] reports).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowTenant {
    /// The row was created FRESH from this record (`start_inner` /
    /// `write_external_started`): this process AUTHORED the `Started` create
    /// body, which names `intent.tenant_id`. That is what was SENT, not a coord
    /// confirmation — nothing read the row back — so it says only that the
    /// stamp and the create body are the same value.
    Authored,
    /// The record was RESUMED ([`SessionRegistry::resume_external`]) and coord's
    /// 2xx answer to the resume probe's `PATCH /sessions/:id` — the row itself
    /// (`SessionRow`) — named this `tenant_id`. Coord never updates a row's
    /// tenant on a PATCH, so this is the tenant the row was created under. It
    /// need not equal `intent.tenant_id`, which a resume re-stamps from the
    /// CURRENT resolution.
    Observed(Uuid),
    /// The record was RESUMED and nothing observed the row's tenant: the probe
    /// was unreachable or refused, or its 2xx body carried no parseable
    /// `tenant_id`. The stamp is today's resolution; the row was created under
    /// whatever resolved at its first registration.
    Unobserved,
}

impl SessionRecord {
    /// Move `claude_code_session_id` from `expected` to `restore_to`, only when
    /// it still holds `expected`. `true` when it moved.
    fn restore_claude_code_session_id(
        &mut self,
        expected: &str,
        restore_to: Option<String>,
    ) -> bool {
        if self.claude_code_session_id.as_deref() != Some(expected) {
            return false;
        }
        self.claude_code_session_id = restore_to;
        true
    }

    fn describe(&self) -> SessionDescription {
        SessionDescription {
            id: self.id,
            kind: self.kind,
            state: self.state,
            intent: self.intent.clone(),
            started_at: self.started_at,
            last_heartbeat_at: self.last_heartbeat_at,
            closed_at: self.closed_at,
            parent_session_id: self.parent_session_id,
            claude_code_session_id: self.claude_code_session_id.clone(),
            transport_handle_kind: self.transport_handle.kind(),
        }
    }
}

/// Process-wide registry of live sessions. Owns the in-memory map keyed by
/// session UUID. Stored in Tauri state via `Arc<SessionRegistry>` and
/// reached from the `commands::session` plugin.
pub struct SessionRegistry {
    machine_id: Uuid,
    sessions: Mutex<HashMap<Uuid, SessionRecord>>,
    transports: SessionTransports,
    coord_sync: coord_sync::CoordSync,
    /// The re-key seam's observer ([`Self::attach_rekey_observer`]), told
    /// `(coord row, harness id, evidence source)` each time the seam answers
    /// `Queued` or `AlreadyCurrent`.
    rekey_observer: std::sync::OnceLock<RekeyObserver>,
}

/// See [`SessionRegistry::attach_rekey_observer`].
type RekeyObserver = Box<dyn Fn(Uuid, &str, coord_identity::RekeySource) + Send + Sync>;

/// Bag of per-kind transports.
pub struct SessionTransports {
    pub pty: DynTransport,
    pub claude_cli: DynTransport,
    pub workflow: DynTransport,
}

impl SessionTransports {
    fn pick(&self, kind: SessionKind) -> DynTransport {
        match kind {
            SessionKind::TerminalShell => self.pty.clone(),
            SessionKind::TerminalClaude | SessionKind::Agentic => self.claude_cli.clone(),
            SessionKind::Workflow | SessionKind::Automation | SessionKind::Debug => {
                self.workflow.clone()
            }
        }
    }
}

/// Capture the ambient Claude Code session id (`CLAUDE_CODE_SESSION_ID`) —
/// the same id the `prepare-commit-msg` hook stamps as the `Session-Id` git
/// trailer on commits. Recording it on the session row lets coord *join* its
/// session records to commit history (and to the conversation that produced
/// them) instead of forcing a forensic hunt when a worktree is later found in
/// an unexpected state. Returns `None` outside Claude Code (manual launches,
/// CI) — those stay untagged, which is the correct default.
///
/// NB: this reads the runner *process* environment, so it reflects the
/// session the runner was launched under. Per-subprocess capture (the spawned
/// `claude` CLI's own id for `TerminalClaude`/`Agentic` sessions) is a
/// follow-up to be calibrated against real runner usage; this seed is the
/// un-backfillable part — start recording it now so early coordinated history
/// is joinable.
fn ambient_claude_code_session_id() -> Option<String> {
    std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The harness session id a pane hands [`SessionRegistry::resume_external`],
/// and what the caller KNOWS about it.
///
/// The identity seam pins a fresh id into EVERY pane at spawn, but nothing runs
/// under it until a `claude` that makes no session choice of its own starts in
/// that pane. A restore types `claude --resume <id>` into a plain shell, and
/// the resumed harness keeps `<id>`: the pin is then a phantom the lifecycle
/// store evicts the moment the real id binds the terminal. So an unconfirmed
/// pin may key a FRESH row (the 404 fallback, exactly as a fresh register
/// does), but it never re-keys a RESUMED one — the hook, the provider registry
/// (`sessions/<pid>.json`) or rung 2 re-key that row once the harness runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumePin {
    /// Pinned at spawn; no harness evidence that the pane runs it.
    Unconfirmed(String),
    /// Harness evidence (a SessionStart hook, a start-anchored bind) confirmed
    /// the pane runs this id — the resumed row is re-keyed to it
    /// (`source=r2_resume`).
    Confirmed(String),
}

impl ResumePin {
    /// The id, confirmed or not — what a FRESH row is keyed by.
    pub fn into_id(self) -> String {
        match self {
            ResumePin::Unconfirmed(id) | ResumePin::Confirmed(id) => id,
        }
    }

    /// The id a RESUMED row may be re-keyed to: only a confirmed one.
    pub fn confirmed(&self) -> Option<&str> {
        match self {
            ResumePin::Confirmed(id) => Some(id),
            ResumePin::Unconfirmed(_) => None,
        }
    }
}

/// Phase 8b (plan `2026-07-02-session-scoped-multi-tenant-device-binding`
/// §D4/§D7) — record the session's tenant AT CREATION: the spawn input
/// (`intent.tenant_id`) wins; otherwise the device's default binding
/// (`machine.json::active_tenant_id`, whose semantics are now
/// default-for-NEW-sessions). Immutable afterwards — the recorded value
/// drives both the coord `POST /sessions` body and which device-JWT slot the
/// coord-sync loop presents for this session's writes.
///
/// When `machine.json` names no active tenant (an unpinned device), the
/// device's DEFAULT binding from `paired_user.json`
/// ([`crate::auth::default_binding_tenant`]) is used, so the session is owned
/// by a real tenant — its `POST /sessions` body carries that tenant rather than
/// the nil UUID, and its pushes present that tenant's device-JWT slot instead
/// of degrading to `TenantScope::Unresolved`.
///
/// The fallback applies to [`tenant_pin::TenantPin::Unpinned`] ONLY. An
/// `Unresolvable` machine (no or unreadable `machine.json`) cannot state its
/// tenant, and `tenant_pin` requires that to fail closed — so it records no
/// tenant rather than guessing one. `None` too on an unpaired device.
fn tenant_for_new_session(pin: tenant_pin::TenantPin) -> Option<Uuid> {
    match pin {
        tenant_pin::TenantPin::Pinned(t) => Some(t),
        tenant_pin::TenantPin::Unpinned => crate::auth::default_binding_tenant_for_stamping(),
        tenant_pin::TenantPin::Unresolvable => None,
    }
}

/// The tenant a NEW session with no spawn-input tenant is recorded under,
/// read from the live pin. The single source [`stamp_session_tenant`] fills
/// from, shared with the sessions that live OUTSIDE the registry — the
/// Claude AI sessions `AiCoordRegistrar` records and their federation context
/// — so every session's recorded tenant resolves the same way. `machine.json`
/// alone would answer `None` on an unpinned device, where the recorded tenant
/// is the paired default binding.
pub(crate) fn resolve_new_session_tenant() -> Option<Uuid> {
    tenant_for_new_session(tenant_pin::resolve_tenant_pin())
}

/// What [`resolve_new_session_tenant_in`] decided for a new session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewSessionTenant {
    /// This tenant owns the session.
    Stated(Uuid),
    /// The machine states no tenant (unresolvable or unpaired) — today's
    /// `None`, which downstream consumers may still fill from their own
    /// device-level sources.
    Unstated,
    /// The workspace or the repo's ownership stated something this device
    /// cannot act on: a tenant it holds no credential for, a declaration it
    /// cannot read as a tenant, or several owning tenants none of which is the
    /// default. A STANDING answer, recorded for the session's life. **Nothing
    /// may fill this with the device default**: that would file the session
    /// under another project.
    Refused,
    /// Whether this device may act as the named tenant could not be
    /// established NOW (its credential store could not be read, or the
    /// decision did not complete). Treated like [`Self::Refused`] — no tenant
    /// stamped, never the default — but it is NOT a standing answer, so the AI
    /// registrar does not record it: a later reader (the session's federation
    /// at spawn) asks again. A TERMINAL's registry intent is different: the
    /// create door stamps it (no tenant) onto the pane's coord row, and a FRESH
    /// create's row is then re-decided in the background
    /// (`commands::terminal::coord_wiring::spawn_tenant_redecision`), which
    /// posts the withheld row once a tenant reads (a resume of the same row
    /// keeps it tenant-less while the decision stays undetermined).
    Undetermined,
}

impl NewSessionTenant {
    /// Whether this is a standing decision worth recording for the session's
    /// life — everything but [`Self::Undetermined`].
    pub(crate) fn is_standing(self) -> bool {
        self != NewSessionTenant::Undetermined
    }

    /// The tenant to stamp, if any.
    pub(crate) fn tenant(self) -> Option<Uuid> {
        match self {
            NewSessionTenant::Stated(t) => Some(t),
            NewSessionTenant::Unstated
            | NewSessionTenant::Refused
            | NewSessionTenant::Undetermined => None,
        }
    }

    fn from_machine(tenant: Option<Uuid>) -> Self {
        tenant.map_or(NewSessionTenant::Unstated, NewSessionTenant::Stated)
    }
}

/// [`resolve_new_session_tenant`] for a session whose spawn directory is
/// known: the SAME authority order the coord-mcp proxy applies to a session
/// nobody named a tenant for ([`crate::coord_mcp::decide_session_tenant`]) —
/// the workspace's
/// declaration (rows 1a-1c), then the tenant owning the repo in `workdir`
/// (row 1d), then the machine rows — so an AI session spawned into a repo
/// owned by tenant B is recorded and federated as B even while the machine's
/// default is A (plan
/// `2026-09-20-a-sessions-tenant-follows-its-repo-and-every-coord-answer-names-its-tenant`
/// Phase 5, the federation half #2029 deferred).
///
/// `workdir: None` is today's answer exactly. Note tier 1a reads the RUNNER
/// process's `$QONTINUI_TENANT_ID`, exactly as the proxy does.
///
/// **One deliberate difference from the proxy:** a repo answer that has not
/// SETTLED (a transient unknown — coord slow, a worktree not readable yet)
/// falls through to the machine rows here, where the proxy refuses retryably
/// on a multi-bound device. The proxy can afford that because its client asks
/// again; this decision is made once and recorded for the session's life, so
/// refusing on a transient would leave the session unregistered and
/// unfederated for good. The machine rows are exactly the pre-repo-tier
/// answer, and the warning below says so.
///
/// The repo read is bounded by `repo_tenant::CWD_TENANT_BUDGET`; callers pay
/// it once per session, before the spawn.
pub(crate) async fn resolve_new_session_tenant_in(
    workdir: Option<&std::path::Path>,
) -> NewSessionTenant {
    resolve_new_session_tenant_settled_in(workdir).await.0
}

/// [`resolve_new_session_tenant_in`], plus whether the repo answer SETTLED
/// (`false` when the repo read was a transient unknown and the answer fell
/// through to the machine rows; `true` with no `workdir`, where no repo read is
/// made). A caller for whom a machine-row answer is not good enough on a
/// multi-bound device — the spawn-time policy body, which must never brief a
/// session under the default tenant's documents — reads the flag; recording
/// callers keep the plain answer.
pub(crate) async fn resolve_new_session_tenant_settled_in(
    workdir: Option<&std::path::Path>,
) -> (NewSessionTenant, bool) {
    let answer = resolve_new_session_tenant_answer_in(workdir).await;
    (answer.tenant, answer.repo_settled)
}

/// What [`resolve_new_session_tenant_answer_in`] answered: the decision, the
/// settled flag of [`resolve_new_session_tenant_settled_in`], and WHICH row of
/// the authority order decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NewSessionTenantAnswer {
    pub(crate) tenant: NewSessionTenant,
    /// `false` when the repo read was a transient unknown and the answer fell
    /// through to the machine rows. `true` when no repo read was needed or it
    /// settled: with no `workdir`, and — on the declaration-first entry point
    /// — when a declaration decided, and on its executor-failure arm.
    pub(crate) repo_settled: bool,
    /// A static label for the deciding row, for logs: `declared`, `repo`,
    /// `binding_pin`, `live_pin`, `jwt_claim`, `default_slot`, `unresolvable`,
    /// `refused`, `undetermined`, or `machine` (no `workdir`: the machine pin
    /// alone, [`resolve_new_session_tenant`]). [`NewSessionTenant`] alone
    /// cannot say it — `Stated` is the answer of six different rows
    /// (`DefaultSlot` too, through the default binding).
    pub(crate) tier: &'static str,
    /// Whether the MACHINE rows decided (the pin, the default slot, the JWT
    /// claim, or nothing at all) — the rows an unsettled repo answer falls
    /// through to. A declaration, a repo answer, a refusal or an undetermined
    /// admission did not come from them, so an unsettled repo read cannot
    /// have changed it ([`decided_by_machine_rows`]).
    pub(crate) machine_row: bool,
}

/// Whether `decision` came from the machine rows of the authority order — the
/// set `coord_mcp::repo_unsettled_refusal` treats as replaceable while a repo
/// answer is unsettled, plus `Unresolvable` (the machine stating nothing is no
/// more settled than the machine stating its pin). One inexactness: that guard
/// counts `BindingPin` only for `PinOrigin::MachineSampled`, while this counts
/// every `BindingPin`; the difference is unreachable here, because a new
/// session's binding is `Unpinned` and never decides at row 1.
fn decided_by_machine_rows(decision: &crate::coord_mcp::SessionTenantDecision) -> bool {
    use crate::coord_mcp::SessionTenantDecision as D;
    matches!(
        decision,
        D::BindingPin { .. } | D::LivePin(_) | D::DefaultSlot | D::JwtClaim(_) | D::Unresolvable
    )
}

/// [`resolve_new_session_tenant_settled_in`], plus the deciding row's label
/// ([`NewSessionTenantAnswer::tier`]). The one implementation; the two plainer
/// answers are projections of it.
pub(crate) async fn resolve_new_session_tenant_answer_in(
    workdir: Option<&std::path::Path>,
) -> NewSessionTenantAnswer {
    let Some(workdir) = workdir else {
        return NewSessionTenantAnswer {
            tenant: NewSessionTenant::from_machine(resolve_new_session_tenant()),
            repo_settled: true,
            tier: "machine",
            machine_row: true,
        };
    };
    let repo = qontinui_runner_lib::repo_tenant::cwd_tenant_for_path(workdir).await;
    let repo_settled = !repo.is_transient();
    if !repo_settled {
        tracing::warn!(
            "new-session tenant: the repo in {} has not settled ({repo:?}); the plain answer \
             comes from the machine rows, as before the repo tier existed; callers that refuse \
             an unsettled machine-row answer treat it as undetermined",
            workdir.display()
        );
    }
    let workdir = workdir.to_string_lossy().into_owned();
    // The declaration and admission reads are filesystem I/O.
    let decided = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        let decision = decide_new_session_tenant(
            workspace_tenant::read_workspace_declaration(Some(&workdir)),
            repo,
            tenant_pin::resolve_tenant_pin(),
            crate::auth::default_binding_tenant_for_stamping,
            crate::coord_mcp::validate_spawn_tenant,
        );
        (workdir, decision)
    })
    .await;
    match decided {
        Ok((workdir, decision)) => new_session_tenant_answer(
            &workdir,
            decision,
            repo_settled,
            crate::auth::default_binding_tenant_for_stamping,
        ),
        // An executor failure is not evidence for the default — nor a standing
        // answer.
        Err(e) => {
            tracing::warn!(
                "new-session tenant: the tenant decision did not complete ({e}); stating no \
                 tenant rather than the device default"
            );
            NewSessionTenantAnswer {
                tenant: NewSessionTenant::Undetermined,
                repo_settled,
                tier: "undetermined",
                machine_row: false,
            }
        }
    }
}

/// [`resolve_new_session_tenant_answer_in`] for a TERMINAL create, which
/// waits on the answer under a short budget: the workspace DECLARATION (rows
/// 1a-1c) is read first, and when it states anything — a tenant (admitted or
/// refused) or an unusable value — it decides on its own, so the repo read
/// (bounded only by `repo_tenant::CWD_TENANT_BUDGET`, up to 10 s) is skipped
/// and its answer counts as settled: rows 1a-1c outrank the repo row, which
/// `coord_mcp::decide_session_tenant` never even consults when a declaration
/// is present. Only with no declaration is the repo read made, exactly as
/// [`resolve_new_session_tenant_answer_in`] makes it.
///
/// A separate entry point so the AI door and the spawn-time policy body,
/// which read [`resolve_new_session_tenant_in`] /
/// [`resolve_new_session_tenant_settled_in`], keep their behaviour.
pub(crate) async fn resolve_new_session_tenant_answer_declaration_first_in(
    workdir: &std::path::Path,
) -> NewSessionTenantAnswer {
    let declared_in = workdir.to_string_lossy().into_owned();
    // The declaration and admission reads are filesystem I/O.
    let declared = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        let declaration = workspace_tenant::read_workspace_declaration(Some(&declared_in));
        if matches!(declaration, workspace_tenant::WorkspaceDeclaration::Absent) {
            return None;
        }
        let decision = decide_new_session_tenant(
            declaration,
            // Never consulted: a present declaration decides at rows 1a-1c.
            qontinui_runner_lib::repo_tenant::CwdTenant::NoRepo,
            tenant_pin::resolve_tenant_pin(),
            crate::auth::default_binding_tenant_for_stamping,
            crate::coord_mcp::validate_spawn_tenant,
        );
        Some((declared_in, decision))
    })
    .await;
    match declared {
        Ok(Some((workdir, decision))) => new_session_tenant_answer(
            &workdir,
            decision,
            true,
            crate::auth::default_binding_tenant_for_stamping,
        ),
        // No declaration: the plain answer, which reads the declaration again
        // (cheap filesystem reads) rather than taking a second entry point.
        Ok(None) => resolve_new_session_tenant_answer_in(Some(workdir)).await,
        // An executor failure is not evidence for the default — nor a standing
        // answer.
        Err(e) => {
            tracing::warn!(
                "new-session tenant: the declaration read did not complete ({e}); stating no \
                 tenant rather than the device default"
            );
            NewSessionTenantAnswer {
                tenant: NewSessionTenant::Undetermined,
                repo_settled: true,
                tier: "undetermined",
                machine_row: false,
            }
        }
    }
}

/// The pure composition of [`resolve_new_session_tenant_answer_in`]: one
/// decision and the repo read's settled flag, as an answer. Pure apart from
/// `default_binding` (read only on the default-slot arm).
fn new_session_tenant_answer(
    workdir: &str,
    decision: crate::coord_mcp::SessionTenantDecision,
    repo_settled: bool,
    default_binding: impl FnOnce() -> Option<Uuid>,
) -> NewSessionTenantAnswer {
    let machine_row = decided_by_machine_rows(&decision);
    let row = decision_row_tier(&decision);
    let tenant = new_session_tenant_from_decision(workdir, decision, default_binding);
    NewSessionTenantAnswer {
        tenant,
        repo_settled,
        tier: new_session_tier(row, tenant),
        machine_row,
    }
}

/// The authority order for a NEW session, every input injected: a session
/// with no binding of its own (so no row-1 pin) whose workspace declared
/// `declaration` and whose repo resolved to `repo`, on a machine whose pin
/// reads `live_pin`. `default_binding` is the default slot's tenant as
/// [`tenant_for_new_session`] reads it; an `Unresolvable` machine states none
/// (fail-closed, as there).
fn decide_new_session_tenant(
    declaration: workspace_tenant::WorkspaceDeclaration,
    repo: qontinui_runner_lib::repo_tenant::CwdTenant,
    live_pin: tenant_pin::TenantPin,
    default_binding: impl FnOnce() -> Option<Uuid>,
    admit: impl FnOnce(Uuid) -> Result<(), crate::coord_mcp::SpawnTenantRefusal>,
) -> crate::coord_mcp::SessionTenantDecision {
    crate::coord_mcp::decide_session_tenant(
        // A new session has no binding of its own yet.
        tenant_pin::TenantPin::Unpinned,
        crate::coord_mcp::PinOrigin::MachineSampled,
        || declaration,
        || Some(repo),
        live_pin,
        move || {
            (live_pin != tenant_pin::TenantPin::Unresolvable)
                .then(default_binding)
                .flatten()
        },
        admit,
    )
}

/// The recorded tenant for one [`crate::coord_mcp::SessionTenantDecision`]
/// (see [`resolve_new_session_tenant_in`]). Pure apart from `default_binding`,
/// which is read only on the default-slot arm.
fn new_session_tenant_from_decision(
    workdir: &str,
    decision: crate::coord_mcp::SessionTenantDecision,
    default_binding: impl FnOnce() -> Option<Uuid>,
) -> NewSessionTenant {
    use crate::coord_mcp::SessionTenantDecision as D;
    match decision {
        D::BindingPin { tenant, .. }
        | D::Declared { tenant, .. }
        | D::RepoDerived { tenant, .. }
        | D::LivePin(tenant)
        | D::JwtClaim(tenant) => NewSessionTenant::Stated(tenant),
        D::DefaultSlot => NewSessionTenant::from_machine(default_binding()),
        D::Unresolvable => NewSessionTenant::Unstated,
        // Admission could not be READ (the credential store was unreadable),
        // or the repo has not settled: UNKNOWN now, not a standing refusal.
        unknown @ (D::DeclaredTenantUnbound {
            refusal: crate::coord_mcp::SpawnTenantRefusal::CredentialStoreUnreadable { .. },
            ..
        }
        | D::RepoTenantUnbound {
            refusal: crate::coord_mcp::SpawnTenantRefusal::CredentialStoreUnreadable { .. },
            ..
        }
        | D::RepoUnsettled { .. }) => {
            tracing::warn!(
                "new-session tenant: whether a session spawned in {workdir} may act as its \
                 tenant could not be established ({unknown:?}); stating no tenant rather than \
                 the device default"
            );
            NewSessionTenant::Undetermined
        }
        refused @ (D::DeclaredTenantUnbound { .. }
        | D::DeclaredTenantUnusable { .. }
        | D::RepoTenantUnbound { .. }
        | D::RepoTenantAmbiguous { .. }) => {
            tracing::warn!(
                "new-session tenant: no tenant can be stated for a session spawned in {workdir} \
                 ({refused:?}); refusing rather than recording the device default"
            );
            NewSessionTenant::Refused
        }
    }
}

/// The static label of the authority row that decided `decision`
/// ([`NewSessionTenantAnswer::tier`]), for the rows that name themselves. The
/// refusal and unknown variants answer `None`: whether one is `refused` or
/// `undetermined` is what [`new_session_tenant_from_decision`] decided, so the
/// caller reads it off that answer rather than re-deriving it here.
fn decision_row_tier(decision: &crate::coord_mcp::SessionTenantDecision) -> Option<&'static str> {
    use crate::coord_mcp::SessionTenantDecision as D;
    match decision {
        D::BindingPin { .. } => Some("binding_pin"),
        D::Declared { .. } => Some("declared"),
        D::RepoDerived { .. } => Some("repo"),
        D::LivePin(_) => Some("live_pin"),
        D::JwtClaim(_) => Some("jwt_claim"),
        D::DefaultSlot => Some("default_slot"),
        D::Unresolvable => Some("unresolvable"),
        D::DeclaredTenantUnbound { .. }
        | D::DeclaredTenantUnusable { .. }
        | D::RepoTenantUnbound { .. }
        | D::RepoTenantAmbiguous { .. }
        | D::RepoUnsettled { .. } => None,
    }
}

/// The tier label for an answer: the deciding row's own
/// ([`decision_row_tier`]), else what [`new_session_tenant_from_decision`]
/// made of a refusal or an unknown.
fn new_session_tier(row: Option<&'static str>, tenant: NewSessionTenant) -> &'static str {
    row.unwrap_or(match tenant {
        NewSessionTenant::Undetermined => "undetermined",
        _ => "refused",
    })
}

/// Stamp a new (or resumed) session's tenant onto its intent.
///
/// An explicit `intent.tenant_id` — a caller-chosen spawn tenant — always
/// wins. Otherwise `decided` says whether the CALLER already decided the
/// tenant (plan
/// `2026-11-27-terminal-sessions-are-registered-under-the-machine-pin-not-their-workspace-tenant`
/// Design §2, the shape of the AI door's `RegisterOverrides.decided_tenant`):
///
/// - `None` — undecided: fill from the machine pin
///   ([`resolve_new_session_tenant`]), as every caller did before.
/// - `Some(d)` — stamp `d.tenant()` VERBATIM and never fall back. A decided
///   [`NewSessionTenant::Refused`] or [`NewSessionTenant::Undetermined`] stays
///   `None`: re-filling it with the pin would file the session under another
///   project, which is exactly what those answers forbid.
///
/// A parameter, not a marker on [`Intent`]: the intent is the serialized coord
/// wire and outbox payload, so a marker would either leak onto coord's wire or
/// be `serde(skip)`ped and reset to "undecided" — so to the pin — on any round
/// trip.
///
/// A decided [`NewSessionTenant::Unstated`] (the machine states no tenant) is
/// stamped `None` WITHOUT the explicit null `Refused`/`Undetermined` get on the
/// `started` row, so the drain's create body fills it from the machine pin, as
/// it always has — deliberately: `Unstated` is today's answer, not a
/// withholding one.
fn stamp_session_tenant(mut intent: Intent, decided: Option<NewSessionTenant>) -> Intent {
    if intent.tenant_id.is_none() {
        intent.tenant_id = match decided {
            Some(decided) => decided.tenant(),
            None => resolve_new_session_tenant(),
        };
    }
    intent
}

/// What [`SessionRegistry::resume_external`] does with the persisted coord row
/// under the caller's tenant decision. Pure, so the choice is testable apart
/// from the probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeDisposition {
    /// Probe the persisted row and (on any answer but a 404) resume it — the
    /// path every resume took before the decision existed.
    Resume,
    /// Resume the persisted row OPTIMISTICALLY, without the probe — the arm an
    /// unreachable coord takes: the persisted id is kept and its record
    /// re-inserted, stamped with no tenant. That record's re-activation
    /// (`state_change`) therefore goes `TenantScope::Unresolved`: on a device
    /// whose `paired_user.json` lists several bindings it is sent
    /// unauthenticated and dropped, so the persisted row stays INACTIVE for
    /// this runner's life (the pane key keeps naming it, and the next decided
    /// start re-probes it); where the file lists one binding it presents the
    /// default slot and re-activates the row by id. The reason is logged.
    ResumeWithoutProbe(&'static str),
    /// Leave the persisted row alone and register a fresh one under the
    /// decision. The reason is logged.
    RegisterFresh(&'static str),
}

/// [`ResumeDisposition`] before the probe, for the two decisions that
/// withhold a tenant:
///
/// - [`NewSessionTenant::Refused`] — a STANDING answer: the workspace stated a
///   tenant this device cannot act as. The persisted row (filed under
///   whatever this pane was stamped with before, typically the machine pin) is
///   neither probed — the probe is a re-activating `PATCH` — nor re-activated;
///   a fresh row with no tenant is registered instead, whose writes go
///   `TenantScope::Unresolved` (unauthenticated where the device lists several
///   bindings — the credential seam's D2 degrade).
/// - [`NewSessionTenant::Undetermined`] — NOT a standing answer (a timeout, an
///   unsettled repo, a door that could not wait). The persisted row is resumed
///   optimistically without the probe, exactly as when coord is unreachable:
///   re-using the persisted id is strictly better than minting a duplicate row
///   for a transient. It is stamped with no tenant, never the pin.
///
/// Undecided (`None`), a stated tenant and [`NewSessionTenant::Unstated`] (the
/// machine states none, today's answer) all probe as before.
fn resume_disposition_before_probe(decided: Option<NewSessionTenant>) -> ResumeDisposition {
    match decided {
        Some(NewSessionTenant::Refused) => ResumeDisposition::RegisterFresh(
            "the workspace stated a tenant this device cannot act as, so the persisted row \
             is not re-activated",
        ),
        Some(NewSessionTenant::Undetermined) => ResumeDisposition::ResumeWithoutProbe(
            "the tenant could not be established now, so the persisted row is resumed \
             optimistically without the probe, as when coord is unreachable",
        ),
        None | Some(NewSessionTenant::Stated(_) | NewSessionTenant::Unstated) => {
            ResumeDisposition::Resume
        }
    }
}

/// [`ResumeDisposition`] once the probe answered `Found(row_tenant)`. A row
/// coord says was created under a DIFFERENT tenant than the one the caller
/// decided is RE-HOMED: resuming it would keep the session's row in the wrong
/// tenant across every restart (coord's non-close `PATCH` matches by id
/// alone). A fresh row under the decided tenant replaces it. The old row was
/// just re-activated by the probe itself (its `PATCH` carries
/// `heartbeat: true`), so it stays active for one stale window; nothing
/// heartbeats it after that, and coord's stale reaper closes it. An unobserved
/// row tenant, or an undecided resume, resumes as before.
fn resume_disposition_on_found(
    decided: Option<NewSessionTenant>,
    row_tenant: Option<Uuid>,
) -> ResumeDisposition {
    match (decided, row_tenant) {
        (Some(NewSessionTenant::Stated(decided)), Some(row)) if row != decided => {
            ResumeDisposition::RegisterFresh(
                "the persisted row was filed under another tenant than the decided one — \
                 re-homing it to a fresh row",
            )
        }
        _ => ResumeDisposition::Resume,
    }
}

/// Resolve the [`TenantScope`] of the session that owns a coord write, from
/// the ONE shipped carrier of that fact: the live [`SessionRegistry`].
///
/// ## Why this is a published accessor and not a new ambient context
///
/// Plan `2026-08-29-runner-work-scoped-writes-default-tenant-credential` §D1
/// rejected *"a new task-local / ambient session context"* on the grounds that
/// it would be a **second carrier** beside the registry, i.e. two sources of
/// truth for one fact. This is not that. It reads the same registry
/// [`coord_sync::CoordSync`] already reads (`session_tenant_by_id`), through
/// the same `Arc<SessionRegistry>` `main.rs` already manages, and stores
/// nothing of its own. The distinction is the whole reason it is allowed:
/// publishing a read path to the shipped carrier adds no state, while an
/// ambient context would.
///
/// It goes through the process-global [`crate::tauri_app_handle`] rather than a
/// registry-specific global for the same reason — that slot is already the
/// runner's way of reaching managed state from a background task, and a second
/// slot holding a `Weak` to the same `Arc` would be one more thing to keep in
/// step with `main.rs::setup`.
///
/// ## What each answer means
///
/// - `Some(id)` naming a live session with a stamped tenant → [`TenantScope::Owned`].
/// - `None`, an id the registry does not hold, or a session stamped with no
///   tenant → [`TenantScope::Unresolved`], because a session-owned row always
///   HAS an owning tenant. It is deliberately NOT [`TenantScope::Device`]: the
///   D2 degrade fires on `Unresolved` (unauthenticated on a multi-bound device,
///   the default slot on a single-bound one, which is today's behaviour), and
///   calling it `Device` would re-collapse exactly the two outcomes the type
///   exists to separate.
///
/// The id space matters here and is not uniform. Registry ids are what
/// `SessionRegistry::register_external_with_lineage` mints and what
/// `TerminalSession::coord_session_id` carries, so the auto-response reporters
/// resolve. The claim path's `agent_session_id` is a looser space — some
/// callers pass an orchestration `task_run_id`, some pass `None` for an
/// operator-created terminal — and those resolve to `Unresolved`, which is the
/// honest answer rather than a guess.
///
/// **Never call this while holding `SessionRegistry::sessions`.** It takes that
/// lock itself; `attach_output_pipe` documents the same ordering constraint for
/// `CoordSync::session_tenant`.
pub fn session_tenant_scope(session_id: Option<Uuid>) -> TenantScope {
    use tauri::Manager;
    let Some(id) = session_id else {
        return TenantScope::Unresolved;
    };
    let Some(app) = crate::tauri_app_handle::current() else {
        return TenantScope::Unresolved;
    };
    let Some(registry) = app.try_state::<Arc<SessionRegistry>>() else {
        return TenantScope::Unresolved;
    };
    registry.tenant_scope_of(id)
}

/// What this process knows about the tenant of `session_id`'s coord row
/// ([`RowTenant`]; [`TenantScope::Owned`] from [`session_tenant_scope`] is the
/// CURRENT stamp, which for a resumed record need not be the row's). `None`
/// when the registry is unreachable or does not hold the id. In-process only.
///
/// **Never call this while holding `SessionRegistry::sessions`** — same
/// constraint as [`session_tenant_scope`].
pub fn session_row_tenant(session_id: Option<Uuid>) -> Option<RowTenant> {
    use tauri::Manager;
    let id = session_id?;
    let app = crate::tauri_app_handle::current()?;
    let registry = app.try_state::<Arc<SessionRegistry>>()?;
    registry.row_tenant_of(id)
}

impl SessionRegistry {
    pub fn new(
        machine_id: Uuid,
        transports: SessionTransports,
        coord_sync: coord_sync::CoordSync,
    ) -> Arc<Self> {
        Arc::new(Self {
            machine_id,
            sessions: Mutex::new(HashMap::new()),
            transports,
            coord_sync,
            rekey_observer: std::sync::OnceLock::new(),
        })
    }

    /// Attach the re-key seam's observer (once, at startup; plan
    /// `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced`
    /// D2). [`coord_identity`]'s seam calls it with `(coord row, harness id,
    /// source)`
    /// whenever it answers `Queued` or `AlreadyCurrent` — through every door
    /// that reaches it (`confirm_for_terminal`, and `confirm_for_session` from
    /// the restored, deferred and resume retries) — AFTER
    /// [`Self::confirm_claude_code_session_id`] has returned and outside every
    /// registry lock, so the observer may read this registry. main.rs wires it
    /// to `AiCoordRegistrar::note_pane_row`.
    pub fn attach_rekey_observer(
        &self,
        f: impl Fn(Uuid, &str, coord_identity::RekeySource) + Send + Sync + 'static,
    ) {
        if self.rekey_observer.set(Box::new(f)).is_err() {
            tracing::warn!("session registry: re-key observer already attached — ignoring");
        }
    }

    /// Tell the re-key observer, if one is attached, that the seam confirmed
    /// `claude_id` on `coord_session_id`. Must be called with no registry lock
    /// held (see [`Self::attach_rekey_observer`]).
    pub(crate) fn notify_rekey_confirmed(
        &self,
        coord_session_id: Uuid,
        claude_id: &str,
        source: coord_identity::RekeySource,
    ) {
        if let Some(f) = self.rekey_observer.get() {
            f(coord_session_id, claude_id, source);
        }
    }

    pub fn machine_id(&self) -> Uuid {
        self.machine_id
    }

    /// Start a new session. Plan §D1 single-constructor surface.
    pub fn start(self: &Arc<Self>, intent: Intent) -> Result<SessionHandle, SessionError> {
        self.start_inner(intent, None)
    }

    /// Plan §Phase 7 — start a session whose lineage points back to a
    /// source session on another machine. Used by the handoff receiver
    /// to materialize the child of a cross-machine move; the
    /// `parent_session_id` lands in the `started` outbox payload so coord
    /// stamps `coord.sessions.parent_session_id` on the create.
    pub fn start_with_parent(
        self: &Arc<Self>,
        intent: Intent,
        parent_session_id: Uuid,
    ) -> Result<SessionHandle, SessionError> {
        self.start_inner(intent, Some(parent_session_id))
    }

    fn start_inner(
        self: &Arc<Self>,
        intent: Intent,
        parent_session_id: Option<Uuid>,
    ) -> Result<SessionHandle, SessionError> {
        intent.validate()?;
        let intent = stamp_session_tenant(intent, None);

        let transport = self.transports.pick(intent.kind);
        let transport_handle = transport.start(&intent)?;

        let id = uuid_v7();
        let now = chrono::Utc::now();
        let claude_code_session_id = ambient_claude_code_session_id();

        // Phase 8 (plan §D10/§D11) — opt-in PTY output streaming. Only when
        // the session declared `share_output`: tap the transport's output
        // broadcast and spawn the publish pipe. Off by default → no tap, no
        // task, zero overhead.
        //
        // The tenant is handed to the pipe rather than looked up by it: this
        // runs BEFORE `sessions.insert(id, record)` below, so a pipe that
        // resolved its own tenant would race the record it reads and publish
        // early chunks under the DEFAULT binding — which, on the route where
        // coord derives the row's tenant from the verified bearer, files
        // another tenant's transcript.
        let output_pipe = if intent.share_output {
            match transport.tap_output(&transport_handle) {
                Some(rx) => Some(output_pipe::spawn(
                    self.coord_sync.clone(),
                    id,
                    rx,
                    intent.effective_redact_secrets(),
                    TenantScope::for_session(intent.tenant_id),
                )),
                None => {
                    tracing::debug!(
                        session = %id,
                        kind = intent.kind.as_str(),
                        "session: share_output set but transport exposes no output tap — skipping pipe"
                    );
                    None
                }
            }
        } else {
            None
        };

        let record = SessionRecord {
            id,
            kind: intent.kind,
            state: SessionState::Active,
            intent: intent.clone(),
            started_at: now,
            last_heartbeat_at: Some(now),
            closed_at: None,
            parent_session_id,
            claude_code_session_id: claude_code_session_id.clone(),
            transport: transport.clone(),
            transport_handle,
            output_pipe,
            // A fresh `Started` row: this process authored its create body.
            row_tenant: RowTenant::Authored,
        };

        // Outbox row first (durability before in-memory commit so a crash
        // between insert and outbox-write doesn't lose the record).
        // `parent_session_id` is threaded into the payload so the drain
        // loop's `rebuild_create_body` forwards it to coord's
        // `CreateSessionRequest.parent_session_id`.
        let payload = json!({
            "id": id,
            "kind": intent.kind.as_str(),
            "intent": intent,
            "state": SessionState::Active.as_str(),
            "started_at": now,
            "parent_session_id": parent_session_id,
            "claude_code_session_id": claude_code_session_id,
        });
        self.coord_sync
            .outbox()
            .record(self.machine_id, id, SessionEventKind::Started, payload)
            .map_err(|e| SessionError::Outbox(e.to_string()))?;

        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        sessions.insert(id, record);

        Ok(SessionHandle {
            id,
            registry: Arc::clone(self),
        })
    }

    /// The PTY terminal id backing session `id`, when its transport handle
    /// is a Pty. Used by the handoff receiver (plan
    /// `2026-07-09-runner-session-history-cloud-sync` §3.4, Phase 4) to
    /// attach the materialized restore-registry record to the child's REAL
    /// terminal, so the registry's liveness poll matches it instead of
    /// orphan-closing a synthetic id.
    pub fn pty_terminal_id(&self, id: Uuid) -> Option<String> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions
            .get(&id)
            .and_then(|rec| match &rec.transport_handle {
                TransportHandle::Pty { terminal_id } => Some(terminal_id.clone()),
                _ => None,
            })
    }

    /// Write input bytes to a live session's transport. Plan §Phase 7
    /// uses this to replay warm-tier PTY scrollback into a freshly
    /// materialized handoff child. Routes through the same transport the
    /// session was started on.
    pub fn write_input(&self, id: Uuid, bytes: &[u8]) -> Result<(), SessionError> {
        let (transport, handle) = {
            let sessions = self.sessions.lock().expect("session registry poisoned");
            let rec = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
            (
                Arc::clone(&rec.transport),
                clone_transport_handle(&rec.transport_handle),
            )
        };
        transport.write_input(&handle, bytes)?;
        Ok(())
    }

    /// Register a coord-native record of an **externally-owned** session.
    /// Unlike [`SessionRegistry::start`], this does NOT spawn a transport —
    /// the real PTY / CLI subprocess is owned and torn down by the
    /// `terminal_*` / `claude_session` path. The record exists purely so the
    /// dashboard renders the session from `coord.sessions`.
    ///
    /// Validates the intent, writes a `Started` outbox row (which the
    /// drain loop pushes to coord), and inserts a record backed by the
    /// no-op [`transport::ExternalTransport`]. Closing the record (by id)
    /// records a `Closed` event but never touches the operator's real
    /// terminal.
    ///
    /// Two optional lineage stamps; pass `None` for either to keep the default:
    ///
    /// - `parent_session_id` — the coord session this one CONTINUES. Threaded
    ///   into the `Started` outbox payload, which the drain loop's
    ///   `rebuild_create_body` forwards to coord's
    ///   `CreateSessionRequest.parent_session_id` — the same durable
    ///   parent→child link [`SessionRegistry::start_with_parent`] writes for
    ///   the handoff receiver. The cross-machine respawn receiver
    ///   ([`respawn`]) uses it so a respawned session is one link in the
    ///   lineage chain rather than an orphan.
    /// - `claude_code_session_id_override` — the Claude session id this row
    ///   really carries: the id the terminal's child runs under
    ///   (`QONTINUI_PINNED_SESSION_ID`, minted or adopted by the identity
    ///   seam), which is what coord's scoped `coord_report_status` resolves a
    ///   caller by. The fallback is the RUNNER's ambient id
    ///   ([`ambient_claude_code_session_id`]) — never a child's own, so every
    ///   spawn path that holds the pinned id passes it. `None` keeps the
    ///   ambient value; it is never defaulted to a nil UUID or an empty
    ///   string, either of which would read downstream as a real, joinable id.
    ///
    /// The session's tenant is UNDECIDED here: a missing `intent.tenant_id` is
    /// filled from the machine pin ([`stamp_session_tenant`]). A caller that
    /// decided it goes through
    /// [`SessionRegistry::register_external_with_lineage_decided`].
    pub fn register_external_with_lineage(
        self: &Arc<Self>,
        intent: Intent,
        parent_session_id: Option<Uuid>,
        claude_code_session_id_override: Option<String>,
    ) -> Result<Uuid, SessionError> {
        self.register_external_with_lineage_decided(
            intent,
            parent_session_id,
            claude_code_session_id_override,
            None,
        )
    }

    /// [`SessionRegistry::register_external_with_lineage`] for a caller that
    /// DECIDED the session's tenant (plan
    /// `2026-11-27-terminal-sessions-are-registered-under-the-machine-pin-not-their-workspace-tenant`).
    /// `decided_tenant` applies only to a session with no `intent.tenant_id`
    /// (see [`stamp_session_tenant`]): `None` fills it from the machine pin, as
    /// the plain variant does; `Some(d)` stamps `d.tenant()` verbatim with no
    /// fallback. The terminal create doors decide it from the pane's workspace
    /// (`commands::terminal::coord_wiring`).
    pub fn register_external_with_lineage_decided(
        self: &Arc<Self>,
        intent: Intent,
        parent_session_id: Option<Uuid>,
        claude_code_session_id_override: Option<String>,
        decided_tenant: Option<NewSessionTenant>,
    ) -> Result<Uuid, SessionError> {
        let id = uuid_v7();
        let (_, record) = self.write_external_started(
            id,
            intent,
            parent_session_id,
            claude_code_session_id_override,
            decided_tenant,
        )?;
        self.sessions
            .lock()
            .expect("session registry poisoned")
            .insert(id, record);
        Ok(id)
    }

    /// Post the coord row a terminal create WITHHELD because its tenant was
    /// [`NewSessionTenant::Undetermined`], now that a later read decided it.
    ///
    /// A create whose tenant decision missed its budget registers locally with
    /// no tenant and sends a `started` row carrying an explicit null tenant,
    /// which coord refuses — so the pane has no `coord.sessions` row, and every
    /// heartbeat, output chunk and close it emits for its life is answered
    /// `404 session_not_found` (one gate-continuation pane on spaceship,
    /// 2026-12-20; coord finding
    /// `fa18d14c-7fdf-440c-be65-cfa2a4b773fa`). This stamps `tenant` on the live
    /// record and records a fresh `started` row of the shape
    /// [`Self::write_external_started`] writes, under the SAME id, so the drain
    /// creates the row coord never had and the pane's later rows land on it.
    ///
    /// Returns `Ok(false)`, writing nothing, when the session is unknown,
    /// closed, or already carries a tenant: a stamped tenant was decided by a
    /// create or a caller, and only the withheld shape is ever re-posted.
    pub fn post_withheld_row_with_tenant(
        &self,
        id: Uuid,
        tenant: Uuid,
    ) -> Result<bool, SessionError> {
        let payload = {
            let mut sessions = self.sessions.lock().expect("session registry poisoned");
            let Some(rec) = sessions.get_mut(&id) else {
                return Ok(false);
            };
            if matches!(rec.state, SessionState::Closed) || rec.intent.tenant_id.is_some() {
                return Ok(false);
            }
            rec.intent.tenant_id = Some(tenant);
            rec.row_tenant = RowTenant::Authored;
            json!({
                "id": id,
                "kind": rec.intent.kind.as_str(),
                "intent": rec.intent,
                "state": rec.state.as_str(),
                "started_at": rec.started_at,
                "parent_session_id": rec.parent_session_id,
                "claude_code_session_id": rec.claude_code_session_id,
            })
        };
        self.coord_sync
            .outbox()
            .record(self.machine_id, id, SessionEventKind::Started, payload)
            .map_err(|e| SessionError::Outbox(e.to_string()))?;
        // The sessions lock is not held across the record, so a `close_by_id`
        // can mark the record Closed in that window. It queues its own `closed`
        // row only after `transport.close` returns, so that row usually lands
        // AFTER this `started` and this re-check adds a duplicate `closed`
        // (harmless: coord's close is an idempotent PATCH). Only when it landed
        // first would coord otherwise create a row nothing ever closes.
        let closed_at = {
            let sessions = self.sessions.lock().expect("session registry poisoned");
            sessions
                .get(&id)
                .filter(|rec| matches!(rec.state, SessionState::Closed))
                .map(|rec| rec.closed_at)
        };
        if let Some(closed_at) = closed_at {
            let payload = json!({
                "id": id,
                "state": SessionState::Closed.as_str(),
                "closed_at": closed_at,
            });
            if let Err(e) = self.coord_sync.outbox().record(
                self.machine_id,
                id,
                SessionEventKind::Closed,
                payload,
            ) {
                tracing::warn!(
                    session = %id,
                    error = %e,
                    "re-posted started row: the session closed meanwhile and its closed row could \
                     not be queued after it"
                );
            }
        }
        Ok(true)
    }

    /// [`SessionRegistry::register_external_with_lineage`], but the id is
    /// reported only once COORD has confirmed the row.
    ///
    /// The plain variant appends a `started` row to the local outbox and
    /// returns at once, leaving delivery to the drain loop. That is right for a
    /// mirror nobody addresses by id, and wrong for a REMOTE create: the source
    /// mints an attach grant by the returned id straight away, so an id whose
    /// row is still queued (or was dropped by a stalled drain) answers every
    /// attach with a `404`. Here the `started` row is pushed immediately
    /// ([`coord_sync::CoordSync::confirm_started`]) under a drain hold, bounded
    /// by `timeout`.
    ///
    /// On `Err` the session is torn down locally: the unconfirmed `started`
    /// row is ACK-dropped so the drain can never create a coord row for a
    /// session the caller has been told does not exist, and the session is
    /// never inserted into the registry (it enters only on success), so no
    /// heartbeat and no `closed` row is ever queued for it — a DELETE for a
    /// row coord never created is a guaranteed refusal (and since census E2 a
    /// `401`) that would only overwrite `/health`'s `lastFailure` with noise. On
    /// a `timeout` coord may still have created the row; coord's stale reaper
    /// closes it. The caller owns the terminal and must close it.
    ///
    /// **Runs to completion even if the caller's future is dropped.** The
    /// confirmation and its cleanup run in a spawned task that this method
    /// only awaits: a relay reconnect or shutdown that drops the caller
    /// mid-confirmation used to release the drain hold with no cleanup, leaving
    /// an Active session whose `started` row the drain then POSTed.
    pub async fn register_external_confirmed(
        self: &Arc<Self>,
        intent: Intent,
        parent_session_id: Option<Uuid>,
        claude_code_session_id_override: Option<String>,
        timeout: std::time::Duration,
    ) -> Result<Uuid, coord_sync::CoordRegistrationFailure> {
        let registry = Arc::clone(self);
        let task = tokio::spawn(async move {
            registry
                .confirm_registration(
                    intent,
                    parent_session_id,
                    claude_code_session_id_override,
                    timeout,
                )
                .await
        });
        match task.await {
            Ok(result) => result,
            Err(e) => Err(coord_sync::CoordRegistrationFailure {
                kind: "local",
                status: None,
                detail: format!("the registration task did not complete: {e}"),
            }),
        }
    }

    /// The body of [`SessionRegistry::register_external_confirmed`], run in its
    /// own task so nothing can cancel it between the push and the cleanup.
    async fn confirm_registration(
        self: Arc<Self>,
        intent: Intent,
        parent_session_id: Option<Uuid>,
        claude_code_session_id_override: Option<String>,
        timeout: std::time::Duration,
    ) -> Result<Uuid, coord_sync::CoordRegistrationFailure> {
        let id = uuid_v7();
        // Taken BEFORE the row exists, so no drain tick ever sees it un-held.
        let _hold = self.coord_sync.hold_drain(id);
        // The session enters the registry only once coord has confirmed it.
        // Inserted earlier, the heartbeat loop would snapshot it during the
        // confirmation and queue heartbeat rows that outlive a failure — PATCHes
        // for a row coord never created, or keeping a timed-out ghost alive.
        let (started, record) = self
            .write_external_started(
                id,
                intent,
                parent_session_id,
                claude_code_session_id_override,
                // The remote create stays on the device default deliberately
                // (`mcp/backend_relay.rs`): undecided.
                None,
            )
            .map_err(|e| coord_sync::CoordRegistrationFailure {
                kind: "local",
                status: None,
                detail: e.to_string(),
            })?;
        match self.coord_sync.confirm_started(&started, timeout).await {
            Ok(()) => {
                self.sessions
                    .lock()
                    .expect("session registry poisoned")
                    .insert(id, record);
                Ok(id)
            }
            Err(failure) => {
                if let Err(e) = self.coord_sync.outbox().ack(&[(id, started.seq)]) {
                    tracing::warn!(
                        session = %id,
                        error = %e,
                        "remote registration: could not discard the unconfirmed started row — \
                         the drain may still create it (coord's stale reaper closes it)"
                    );
                }
                Err(failure)
            }
        }
    }

    /// Build an external session under a caller-chosen `id` and write its
    /// `started` outbox row. Returns that row and the record, which the CALLER
    /// inserts into the registry — immediately for a plain mirror, only after
    /// coord's confirmation for [`SessionRegistry::register_external_confirmed`].
    fn write_external_started(
        self: &Arc<Self>,
        id: Uuid,
        intent: Intent,
        parent_session_id: Option<Uuid>,
        claude_code_session_id_override: Option<String>,
        decided_tenant: Option<NewSessionTenant>,
    ) -> Result<(local_store::OutboxRecord, SessionRecord), SessionError> {
        intent.validate()?;
        let intent = stamp_session_tenant(intent, decided_tenant);

        let now = chrono::Utc::now();
        let claude_code_session_id =
            claude_code_session_id_override.or_else(ambient_claude_code_session_id);
        let transport: DynTransport = Arc::new(transport::ExternalTransport);

        let record = SessionRecord {
            id,
            kind: intent.kind,
            state: SessionState::Active,
            intent: intent.clone(),
            started_at: now,
            last_heartbeat_at: Some(now),
            closed_at: None,
            parent_session_id,
            claude_code_session_id: claude_code_session_id.clone(),
            transport,
            transport_handle: TransportHandle::External,
            // Externally-owned mirror — the real PTY belongs to the legacy
            // path, so no output pipe (the legacy path doesn't share output
            // through this primitive). Phase 8 streaming only attaches to
            // sessions started via `start`/`start_with_parent`.
            output_pipe: None,
            // A fresh `Started` row: this process authored its create body,
            // which carries this tenant. Not a coord confirmation.
            row_tenant: RowTenant::Authored,
        };

        let mut payload = json!({
            "id": id,
            "kind": intent.kind.as_str(),
            "intent": intent,
            "state": SessionState::Active.as_str(),
            "started_at": now,
            // Null (the no-lineage case) is dropped by `rebuild_create_body`,
            // so the plain mirror still posts no `parent_session_id` at all.
            "parent_session_id": parent_session_id,
            "claude_code_session_id": claude_code_session_id,
        });
        // A DECIDED "no tenant" (`Refused` / `Undetermined`) is stated on the
        // row as an explicit top-level `null`. `Intent::tenant_id` is skipped
        // when `None`, and `coord_sync::rebuild_create_body` fills a create
        // body that names no tenant from the machine pin — exactly the default
        // these decisions withhold. Coord's create requires a tenant, so it
        // refuses the null (a 4xx, which the drain ACK-drops): the session gets
        // no row rather than a row under the pin. `record_session_tenant` reads
        // the null as no tenant and falls through to the registry
        // (`Unresolved`). Undecided rows and `Unstated` (today's answer) keep
        // their payload exactly.
        if intent.tenant_id.is_none()
            && matches!(
                decided_tenant,
                Some(NewSessionTenant::Refused | NewSessionTenant::Undetermined)
            )
        {
            payload["tenant_id"] = JsonValue::Null;
        }
        let started = self
            .coord_sync
            .outbox()
            .record(self.machine_id, id, SessionEventKind::Started, payload)
            .map_err(|e| SessionError::Outbox(e.to_string()))?;

        Ok((started, record))
    }

    /// Record the harness (Claude Code) session id a provider CONFIRMED for an
    /// already-registered session, and push it to coord.
    ///
    /// **Phase 2b (runner half) of plan
    /// `2026-09-02-coord-report-status-unscoped-write-hits-a-peer-session`.**
    ///
    /// Registration keys a `coord.sessions` row by the id the runner PREDICTS
    /// at spawn — the identity seam's pinned id (Phase 2a). For three
    /// populations that prediction is not the id the session ends up running
    /// under:
    ///
    /// - a RESTORED pane, whose PTY child is a plain shell and whose
    ///   `claude --resume <old>` is typed in later, so the seam minted a fresh
    ///   id nothing runs under;
    /// - an operator who types `claude --resume <x>` into any pane by hand;
    /// - an account-migration respawn, which deliberately re-attaches to the
    ///   row it already had.
    ///
    /// In every one of those the id first EXISTS when the provider's own
    /// `SessionStart` hook reports it, which is why this is confirmation-driven
    /// rather than three more spawn-time guesses. Left uncorrected, coord's
    /// scoped resolver
    /// (`WHERE claude_code_session_id = $1 AND device_id = $2 …`) cannot reach
    /// the row and the session's own `coord_report_status` answers
    /// `session_not_owned_by_caller`.
    ///
    /// `Ok(false)` means NOTHING was emitted, and it is the common case: the
    /// record already carries this value (a Phase 2a spawn whose pinned id the
    /// provider adopted verbatim). `Ok(true)` means the local record moved and
    /// a `StateChange` was queued — the drain loop turns it into
    /// `PATCH /sessions/:id {claude_code_session_id, heartbeat:true}`, whose
    /// coord half refuses to overwrite an id another ACTIVE row holds
    /// (`harness_session_already_bound`) and refuses any row outside the
    /// caller's device + tenant (`session_not_owned_by_caller`). The runner
    /// therefore never needs to check ownership itself.
    ///
    /// **A non-UUID `confirmed` is refused HERE rather than sent.** Coord's
    /// `UpdateSessionRequest::claude_code_session_id` is an `Option<Uuid>`, so
    /// a malformed value is a deserialize error that fails the WHOLE PATCH —
    /// including the `heartbeat` this event also carries. Refusing locally
    /// keeps a provider that reports a non-UUID id (none does today) from
    /// costing the session its liveness stamp.
    ///
    /// Callers go through [`coord_identity`]'s seam, which labels the evidence
    /// (`source`) and counts coord's answer. The label and the record's previous
    /// id ride the outbox row (`rekey_source` / `rekey_previous`) so the drain
    /// can report a refusal back without calling into this registry;
    /// `state_change_body` forwards neither to coord.
    pub fn confirm_claude_code_session_id(
        &self,
        id: Uuid,
        confirmed: &str,
        source: coord_identity::RekeySource,
    ) -> Result<bool, SessionError> {
        let confirmed = confirmed.trim();
        if Uuid::parse_str(confirmed).is_err() {
            return Err(SessionError::InvalidClaudeCodeSessionId(
                confirmed.to_string(),
            ));
        }

        // Held across the move AND the append, so coord's last queued row and
        // the record cannot name different ids.
        let _record_move = self.coord_sync.rekeys().record_move_guard();
        let previous = self.with_record(id, |rec| {
            if rec.claude_code_session_id.as_deref() == Some(confirmed) {
                return None;
            }
            Some(rec.claude_code_session_id.replace(confirmed.to_string()))
        })?;
        let Some(previous) = previous else {
            return Ok(false);
        };

        // Its OWN `state_change`, carrying only the corrected id (plus the
        // heartbeat every state change carries). Coord refuses the whole PATCH
        // when the id is already bound elsewhere, so folding this into an
        // unrelated state change would make that refusal cost the other fields
        // too.
        let payload = json!({
            "id": id,
            "claude_code_session_id": confirmed,
            "rekey_source": source.as_str(),
            "rekey_previous": previous,
        });
        if let Err(e) = self.coord_sync.outbox().record(
            self.machine_id,
            id,
            SessionEventKind::StateChange,
            payload,
        ) {
            // Nothing was queued, so the record must not claim the id either —
            // otherwise every later confirmation of it would read "already
            // current" and the row would never be re-keyed.
            let _ = self.with_record(id, |rec| {
                rec.restore_claude_code_session_id(confirmed, previous)
            });
            return Err(SessionError::Outbox(e.to_string()));
        }
        Ok(true)
    }

    /// Move a record's `claude_code_session_id` from `expected` back to
    /// `restore_to` — only when it still holds `expected` (a newer re-key has
    /// otherwise superseded it). `Ok(true)` when it moved. Used by
    /// [`coord_identity`] to undo a re-key coord REFUSED, since
    /// [`Self::confirm_claude_code_session_id`] moves the record before coord
    /// answers. Emits nothing: the row in coord never moved.
    pub fn restore_claude_code_session_id(
        &self,
        id: Uuid,
        expected: &str,
        restore_to: Option<String>,
    ) -> Result<bool, SessionError> {
        let _record_move = self.coord_sync.rekeys().record_move_guard();
        self.with_record(id, |rec| {
            rec.restore_claude_code_session_id(expected, restore_to)
        })
    }

    /// R2 (session-lifecycle-cleanup) — RESUME a previously-registered
    /// external session by its persisted coord id instead of minting a
    /// fresh one. Used on runner restart when a restored terminal pane has
    /// a coord session id persisted in
    /// [`crate::session::pane_store::PaneSessionStore`].
    ///
    /// ## Why this exists
    ///
    /// [`Self::register_external_with_lineage`] always allocates a new `uuid_v7`, so a
    /// pane that re-launches across restarts orphans its old `coord.sessions`
    /// row and accumulates duplicates. Resuming re-activates the EXISTING
    /// row via a PATCH (`state=active` + `heartbeat`) — coord already
    /// supports both on `UpdateSessionRequest`, so **no coord-side change
    /// is required**.
    ///
    /// ## PATCH-vs-fresh decision + 404 fallback
    ///
    /// We probe coord synchronously with `PATCH /sessions/:id`
    /// `{state:"active", heartbeat:true}`:
    ///
    /// - **2xx** → the row exists; re-insert the in-memory [`SessionRecord`]
    ///   under `persisted_id`, emit a `StateChange` outbox row (so the drain
    ///   loop keeps coord fresh and the local state is consistent), and
    ///   return `persisted_id`. The session id is unchanged across the
    ///   restart — no duplicate.
    /// - **404 / 410** → the row was GC'd (or never existed). Fall back to a
    ///   fresh [`Self::register_external_with_lineage`] (new id, `Started` POST) so the
    ///   pane is never left without a coord session, and return the NEW id.
    ///   The caller persists the new id over the stale one.
    /// - **transport error / 5xx** (coord temporarily unreachable) → resume
    ///   OPTIMISTICALLY: re-insert under `persisted_id` and emit a
    ///   `StateChange` row. The drain loop retries the PATCH on reconnect;
    ///   if the row turns out to be gone, the next heartbeat PATCH 404s and
    ///   the row is treated as permanently-failed locally (the dashboard
    ///   simply won't show it until the operator re-launches). A fresh POST
    ///   here would fail identically while coord is down, so re-using the
    ///   persisted id is the strictly-better choice (idempotent reconnect).
    /// - **401 / 403** (coord refused the probe's credential) ->
    ///   [`ResumeProbe::Refused`]: resumed exactly as the transient arm, but
    ///   logged as a refusal, never as an outage.
    ///
    /// The resumed record's `intent.tenant_id` is re-stamped from the CURRENT
    /// resolution and is NOT re-stamped from the row (that would change which
    /// credential its writes use). What coord's row carries is recorded
    /// separately (`SessionRecord::row_tenant`): [`RowTenant::Observed`] when
    /// the 2xx answer — the row itself — named a `tenant_id`, else
    /// [`RowTenant::Unobserved`]. The 404 fallback's fresh row is
    /// [`RowTenant::Authored`].
    ///
    /// Returns the coord session id the pane should now persist (either the
    /// resumed `persisted_id` or the fresh fallback id).
    ///
    /// ## The pane's current pin (Phase 2 of plan
    /// `2026-10-23-a-hookless-resume-in-a-runner-pane-leaves-the-session-with-no-active-coord-row`)
    ///
    /// `pinned` is the harness id the identity seam pinned THIS spawn's PTY
    /// child to — the same value the fresh-register arm keys a new row by —
    /// tagged with whether harness evidence confirmed it ([`ResumePin`]).
    /// After `Found`, `Unreachable` or `Refused` the row is re-keyed to a
    /// CONFIRMED pin through [`coord_identity::confirm_for_session`]
    /// (`source=r2_resume`), which queues its OWN `state_change` behind the
    /// re-activation row, so a coord `harness_session_already_bound` refusal
    /// cannot cost the re-activation. An UNCONFIRMED pin re-keys nothing: a
    /// restore types `claude --resume <id>` into the pane, and the harness
    /// then runs `<id>`, never the pin — re-keying the row to the pin bound it
    /// to a phantom no harness would ever use (2026-12-12, terminals
    /// `5c76baf4` / `ab3dddf7`). The hook, the provider registry or rung 2
    /// re-key it once the harness runs. `insert_resumed_record` deliberately
    /// does NOT pre-stamp the pin: the confirm would then compare it with
    /// itself and queue nothing. `NotFound` registers fresh WITH the pin
    /// (confirmed or not, as a fresh register does), so its `Started` row
    /// already carries it.
    ///
    /// The session's tenant is UNDECIDED here (the machine pin fills a missing
    /// `intent.tenant_id`); a caller that decided it goes through
    /// [`SessionRegistry::resume_external_decided`].
    pub async fn resume_external(
        self: &Arc<Self>,
        persisted_id: Uuid,
        intent: Intent,
        pinned: Option<ResumePin>,
    ) -> Result<Uuid, SessionError> {
        self.resume_external_decided(persisted_id, intent, pinned, None)
            .await
    }

    /// [`SessionRegistry::resume_external`] for a caller that DECIDED the
    /// session's tenant.
    ///
    /// ## The tenant decision (plan
    /// `2026-11-27-terminal-sessions-are-registered-under-the-machine-pin-not-their-workspace-tenant`
    /// Design §3)
    ///
    /// `decided_tenant` is stamped as [`stamp_session_tenant`] stamps it, and
    /// it also decides whether the persisted row is resumed at all
    /// ([`resume_disposition_before_probe`], [`resume_disposition_on_found`]):
    ///
    /// - `Some(Refused)` — the workspace stated a tenant this device cannot act
    ///   as: the persisted row is NOT probed and NOT re-activated, and a fresh
    ///   row with no tenant is registered instead (its writes go
    ///   `TenantScope::Unresolved`); its id is returned for the pane store.
    /// - `Some(Undetermined)` — the tenant could not be established NOW: the
    ///   persisted row is resumed optimistically WITHOUT the probe, the arm an
    ///   unreachable coord takes (persisted id kept, record re-inserted with no
    ///   tenant stamped, re-keyed to a confirmed `pinned`), so a transient
    ///   never mints a duplicate row.
    /// - `Some(Stated(t))` and the probe answers `Found(Some(r))` with
    ///   `r != t` — the row is RE-HOMED: a fresh row under `t` replaces it, and
    ///   its id is returned for the pane store to persist. The probe has just
    ///   heartbeated the old row, so it lingers active for one stale window
    ///   before coord's stale reaper closes it.
    /// - the 404 fallback carries the decision too.
    /// - `None` (undecided) — exactly [`SessionRegistry::resume_external`].
    pub async fn resume_external_decided(
        self: &Arc<Self>,
        persisted_id: Uuid,
        intent: Intent,
        pinned: Option<ResumePin>,
        decided_tenant: Option<NewSessionTenant>,
    ) -> Result<Uuid, SessionError> {
        intent.validate()?;
        // A caller-chosen tenant wins over any decision — the stamp keeps it —
        // so the decision then governs neither the stamp nor the resume.
        let decided_tenant = decided_tenant.filter(|_| intent.tenant_id.is_none());
        // Stamp before the probe, for the same reason `start_inner` and
        // `register_external_with_lineage` stamp: the resumed record must carry a tenant, and
        // the probe's bearer is selected from it. Unstamped, a resumed session
        // was the one session shape whose in-memory record held `tenant_id:
        // None`, which also made `record_session_tenant`'s registry arm return
        // `None` for it on every later drain.
        let intent = stamp_session_tenant(intent, decided_tenant);

        match resume_disposition_before_probe(decided_tenant) {
            ResumeDisposition::RegisterFresh(reason) => {
                tracing::info!(
                    session = %persisted_id,
                    decided_tenant = ?decided_tenant,
                    "session: not resuming the persisted coord row ({reason}) — registering a \
                     fresh row with no tenant, whose create coord will refuse"
                );
                return self.register_external_with_lineage_decided(
                    intent,
                    None,
                    pinned.map(ResumePin::into_id),
                    decided_tenant,
                );
            }
            ResumeDisposition::ResumeWithoutProbe(reason) => {
                self.insert_resumed_record(persisted_id, intent, RowTenant::Unobserved);
                tracing::warn!(
                    session = %persisted_id,
                    decided_tenant = ?decided_tenant,
                    "session: resuming the persisted coord row without the probe ({reason})"
                );
                self.rekey_resumed_to_pin(persisted_id, pinned.as_ref());
                return Ok(persisted_id);
            }
            ResumeDisposition::Resume => {}
        }

        // The probe runs BEFORE `insert_resumed_record`, so the registry cannot
        // answer this — the tenant has to come from the intent. `None` selects
        // the DEFAULT binding, not an anonymous send, so resolving it here is
        // what keeps a non-default tenant's resume off the default tenant's
        // credential.
        let probe = self
            .coord_sync
            .probe_resume(persisted_id, intent.tenant_id)
            .await;

        match probe {
            ResumeProbe::Found(row_tenant) => {
                if let ResumeDisposition::RegisterFresh(reason) =
                    resume_disposition_on_found(decided_tenant, row_tenant)
                {
                    tracing::warn!(
                        session = %persisted_id,
                        row_tenant = ?row_tenant,
                        decided_tenant = ?decided_tenant,
                        "session: not resuming the persisted coord row ({reason}); the probe \
                         just heartbeated it, and nothing heartbeats it from here, so coord's \
                         stale reaper closes it after its stale window"
                    );
                    return self.register_external_with_lineage_decided(
                        intent,
                        None,
                        pinned.map(ResumePin::into_id),
                        decided_tenant,
                    );
                }
                match (row_tenant, intent.tenant_id) {
                    (Some(row), Some(stamp)) if stamp != row => tracing::warn!(
                        session = %persisted_id,
                        row_tenant = %row,
                        stamp = %stamp,
                        "session: resumed coord row was created under a different tenant than \
                         today's stamp — writes keep the stamp; session info shows the row's"
                    ),
                    (Some(row), None) => tracing::warn!(
                        session = %persisted_id,
                        row_tenant = %row,
                        "session: resumed coord row names its tenant but today's stamp is \
                         unresolved — session info shows the row's"
                    ),
                    _ => {}
                }
                let observed = row_tenant.map_or(RowTenant::Unobserved, RowTenant::Observed);
                self.insert_resumed_record(persisted_id, intent, observed);
                tracing::info!(
                    session = %persisted_id,
                    row_tenant_observed = row_tenant.is_some(),
                    "session: resumed existing coord session (PATCH 2xx)"
                );
                self.rekey_resumed_to_pin(persisted_id, pinned.as_ref());
                Ok(persisted_id)
            }
            ResumeProbe::NotFound => {
                tracing::info!(
                    session = %persisted_id,
                    "session: persisted coord session gone (404) — registering fresh"
                );
                self.register_external_with_lineage_decided(
                    intent,
                    None,
                    pinned.map(ResumePin::into_id),
                    decided_tenant,
                )
            }
            ResumeProbe::Unreachable => {
                // Optimistic resume — coord is down, not the row. Re-use the
                // persisted id so reconnect is idempotent.
                self.insert_resumed_record(persisted_id, intent, RowTenant::Unobserved);
                tracing::warn!(
                    session = %persisted_id,
                    "session: coord unreachable during resume — resuming optimistically, drain loop will retry"
                );
                self.rekey_resumed_to_pin(persisted_id, pinned.as_ref());
                Ok(persisted_id)
            }
            ResumeProbe::Refused(status) => {
                // Coord answered but refused the probe's credential (401/403).
                // Resumption is unchanged — the same optimistic re-insert as
                // `Unreachable`, so the pane keeps its row — but this is NOT a
                // transient outage and is logged as what it is: nothing about
                // the row, its existence or its tenant, was observed.
                self.insert_resumed_record(persisted_id, intent, RowTenant::Unobserved);
                tracing::warn!(
                    session = %persisted_id,
                    status,
                    "session: coord REFUSED the resume probe's credential — resuming optimistically; \
                     the row's existence and tenant are unconfirmed"
                );
                self.rekey_resumed_to_pin(persisted_id, pinned.as_ref());
                Ok(persisted_id)
            }
        }
    }

    /// Re-key a just-resumed row to the pane's CONFIRMED pin through the seam
    /// (`source=r2_resume`). `None` (the terminal vanished before its pin was
    /// read) and an UNCONFIRMED pin re-key nothing — see [`ResumePin`].
    fn rekey_resumed_to_pin(&self, persisted_id: Uuid, pinned: Option<&ResumePin>) {
        let Some(pin) = pinned else {
            return;
        };
        match pin.confirmed() {
            Some(confirmed) => {
                coord_identity::confirm_for_session(
                    self,
                    persisted_id,
                    confirmed,
                    coord_identity::RekeySource::R2Resume,
                );
            }
            None => tracing::debug!(
                session = %persisted_id,
                pinned = ?pin,
                "session: resumed row NOT re-keyed to the spawn pin — no harness evidence \
                 confirms the pane runs it (a typed `claude --resume` keeps its own id); \
                 the hook / provider registry / rung 2 re-key it once the harness runs"
            ),
        }
    }

    /// Re-insert the in-memory mirror record for a resumed session under the
    /// persisted id, and emit a `StateChange` (→ PATCH `state=active`) so
    /// the drain loop reconciles coord. Mirrors [`Self::register_external_with_lineage`]'s
    /// record shape but reuses `persisted_id` and emits `StateChange`
    /// instead of `Started`.
    fn insert_resumed_record(
        self: &Arc<Self>,
        persisted_id: Uuid,
        intent: Intent,
        row_tenant: RowTenant,
    ) {
        let now = chrono::Utc::now();
        let claude_code_session_id = ambient_claude_code_session_id();
        let transport: DynTransport = Arc::new(transport::ExternalTransport);

        let record = SessionRecord {
            id: persisted_id,
            kind: intent.kind,
            state: SessionState::Active,
            intent: intent.clone(),
            started_at: now,
            last_heartbeat_at: Some(now),
            closed_at: None,
            parent_session_id: None,
            claude_code_session_id,
            transport,
            transport_handle: TransportHandle::External,
            output_pipe: None,
            // A resumed row was created under whatever tenant resolved when it
            // was FIRST registered; `intent.tenant_id` is today's resolution.
            // Only coord's probe answer can name the row's (passed in).
            row_tenant,
        };

        // Emit a state_change → PATCH so the drain loop re-activates the row
        // (state=active + heartbeat). state_change_body always stamps
        // heartbeat:true, refreshing last_heartbeat_at coord-side.
        let payload = json!({
            "id": persisted_id,
            "state": SessionState::Active.as_str(),
            "repo": intent.repo,
            "branch": intent.branch,
        });
        if let Err(e) = self.coord_sync.outbox().record(
            self.machine_id,
            persisted_id,
            SessionEventKind::StateChange,
            payload,
        ) {
            tracing::warn!(
                session = %persisted_id,
                error = %e,
                "session: resume state_change outbox write failed"
            );
        }

        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        sessions.insert(persisted_id, record);
    }

    fn with_record<R>(
        &self,
        id: Uuid,
        f: impl FnOnce(&mut SessionRecord) -> R,
    ) -> Result<R, SessionError> {
        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        match sessions.get_mut(&id) {
            Some(rec) => Ok(f(rec)),
            None => Err(SessionError::NotFound(id)),
        }
    }

    fn describe(&self, id: Uuid) -> Result<SessionDescription, SessionError> {
        let sessions = self.sessions.lock().expect("session registry poisoned");
        sessions
            .get(&id)
            .map(SessionRecord::describe)
            .ok_or(SessionError::NotFound(id))
    }

    fn list_all(&self) -> Vec<SessionDescription> {
        let sessions = self.sessions.lock().expect("session registry poisoned");
        sessions.values().map(SessionRecord::describe).collect()
    }

    /// Close a session by id: tear down its git credential material and its
    /// transport, and outbox the close. Idempotent: closing an already-closed
    /// session succeeds.
    ///
    /// The registry's ONE close (plan `2026-10-28-one-session-lifecycle-authority`,
    /// Phase 14). For a PTY-hosted session the transport close is
    /// `TerminalManager::close`, so the close-site roster
    /// (`runner_close_sites.txt`) classes every production caller of
    /// `close_by_id(`, and no other path reaches the transport.
    pub fn close_by_id(&self, id: Uuid) -> Result<(), SessionError> {
        // Snapshot the transport handle + transport ref under the lock,
        // then drop the lock before calling transport.close (which may
        // block on subprocess teardown).
        let snapshot: Result<_, SessionError> = (|| {
            let mut sessions = self.sessions.lock().expect("session registry poisoned");
            let rec = sessions.get_mut(&id).ok_or(SessionError::NotFound(id))?;
            if matches!(rec.state, SessionState::Closed) {
                return Ok(None); // idempotent
            }
            rec.state = SessionState::Closed;
            rec.closed_at = Some(chrono::Utc::now());
            // Phase 8 — stop the output pipe (if any). Aborting drops the
            // broadcast receiver; the pipe also exits on its own when the
            // terminal's sender drops (transport.close below), but the
            // explicit abort is immediate + idempotent. The pipe does a
            // best-effort final flush on Closed via its own RecvError path.
            if let Some(pipe) = rec.output_pipe.take() {
                pipe.abort();
            }
            let payload = json!({
                "id": id,
                "state": SessionState::Closed.as_str(),
                "closed_at": rec.closed_at,
            });
            // We must clone the transport + handle out of the record so we
            // can drop the lock before close (close may take a while).
            let transport = Arc::clone(&rec.transport);
            let handle = clone_transport_handle(&rec.transport_handle);
            Ok(Some((transport, handle, payload)))
        })();

        // Phase 4 (2026-07-15-vscode-coord-git-credential-prompt) — tear
        // down the per-session git credential material (repo-local
        // credential.helper unset + token config file removal, which is
        // also the refresh loop's exit signal). This runs
        // unconditionally, cleanup is idempotent and must happen even on a
        // double-close or an already-removed session. This is the single
        // narrowest funnel — every production teardown path (terminal_close,
        // the PTY exit watchers, session_close) reaches it; the test-only
        // `SessionHandle::close` does too. The id here is the coord
        // session UUID, the same value the per-pane install stringifies
        // (`install_credential_helper` in commands/terminal/coord_wiring.rs),
        // so `id.to_string()` reproduces the exact registry key.
        // It runs AFTER the record is marked Closed, so an install that
        // finishes late (at create, or after a tenant re-decision) either sees
        // Closed and cleans up itself, or is cleaned up here.
        crate::credential_helper::cleanup_credential_helper(&id.to_string());

        let Some((transport, handle, payload)) = snapshot? else {
            return Ok(());
        };

        let close_result = transport.close(&handle);

        // Outbox the close event regardless of transport close result —
        // the dashboard wants to know we tried to close even if the
        // subprocess was already dead.
        if let Err(e) =
            self.coord_sync
                .outbox()
                .record(self.machine_id, id, SessionEventKind::Closed, payload)
        {
            tracing::warn!("session {} close outbox write failed: {}", id, e);
        }

        close_result?;
        Ok(())
    }

    /// Plan §D14 — steal-with-reason. Min 10 chars. Records a
    /// `claim_stolen` event in the outbox; the actual claim release is
    /// driven by `agent_claims` / coord and lands in Phase 6.
    fn steal(&self, id: Uuid, reason: &str) -> Result<(), SessionError> {
        if reason.chars().count() < MIN_STEAL_REASON_CHARS {
            return Err(SessionError::StealReasonTooShort {
                got: reason.chars().count(),
                min: MIN_STEAL_REASON_CHARS,
            });
        }
        // Confirm the session exists (so we don't write phantom events
        // for unknown ids).
        let _ = self.describe(id)?;

        let payload = json!({
            "id": id,
            "reason": reason,
            "stolen_at": chrono::Utc::now(),
        });
        self.coord_sync
            .outbox()
            .record(self.machine_id, id, SessionEventKind::ClaimStolen, payload)
            .map_err(|e| SessionError::Outbox(e.to_string()))?;
        Ok(())
    }

    /// "Focus" surfaces in Phase 4 as a frontend event — currently a
    /// no-op stub that records a `state_change` heartbeat-like event so
    /// the dashboard sees the operator paying attention.
    fn focus(&self, id: Uuid) -> Result<(), SessionError> {
        let now = chrono::Utc::now();
        self.with_record(id, |rec| {
            rec.last_heartbeat_at = Some(now);
        })?;
        let payload = json!({
            "id": id,
            "kind": "focus",
            "at": now,
        });
        self.coord_sync
            .outbox()
            .record(self.machine_id, id, SessionEventKind::StateChange, payload)
            .map_err(|e| SessionError::Outbox(e.to_string()))?;
        Ok(())
    }

    /// Attach an output pipe to an existing externally-owned session so
    /// its PTY output streams to coord. Used by `terminal_create` after it
    /// registers an external session and has a broadcast receiver from the
    /// real PTY.
    ///
    /// The spawned pipe task is stored on the session record so it lives
    /// for the session's lifetime and is aborted on close (same lifecycle
    /// as pipes spawned inside `start_inner`).
    pub fn attach_output_pipe(
        &self,
        id: Uuid,
        rx: tokio::sync::broadcast::Receiver<String>,
        redact: bool,
    ) {
        // Resolved BEFORE taking the `sessions` lock: `session_tenant` locks the
        // coord-sync registry slot and then `sessions` itself, so calling it
        // while holding `sessions` would invert the order.
        //
        // Unlike `start_inner`'s pipe, this one runs after the record is
        // inserted (its callers register an external session first), so the
        // registry is the right source here.
        let tenant = self.coord_sync.session_tenant(id);
        let handle = output_pipe::spawn(self.coord_sync.clone(), id, rx, redact, tenant);
        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        if let Some(rec) = sessions.get_mut(&id) {
            // If there was already a pipe (shouldn't happen for external
            // sessions, but be safe), abort it before replacing.
            if let Some(old) = rec.output_pipe.take() {
                old.abort();
            }
            rec.output_pipe = Some(handle);
        } else {
            // Session was already closed/removed before we could attach —
            // abort the just-spawned pipe so it doesn't leak.
            handle.abort();
        }
    }

    /// Borrow the coord-sync facade. Phase 3 will use this to drive the
    /// drain loop from main.rs.
    pub fn coord_sync(&self) -> &coord_sync::CoordSync {
        &self.coord_sync
    }

    /// Read-only snapshot of all sessions. Used by the
    /// `commands::session::session_list` Tauri command and by tests.
    pub fn snapshot(&self) -> Vec<SessionDescription> {
        self.list_all()
    }

    /// Describe-by-id surface used by the Tauri command layer (which
    /// holds `tauri::State<Arc<SessionRegistry>>` and does not have a
    /// [`SessionHandle`]).
    pub fn describe_by_id(&self, id: Uuid) -> Result<SessionDescription, SessionError> {
        self.describe(id)
    }

    /// The [`TenantScope`] of a session this registry holds — the hermetically
    /// testable half of [`session_tenant_scope`], which is otherwise a Tauri
    /// state lookup with no seam.
    ///
    /// An unknown id and a known session with no stamped tenant both yield
    /// [`TenantScope::Unresolved`]; see [`session_tenant_scope`] for why that
    /// is not [`TenantScope::Device`].
    pub fn tenant_scope_of(&self, id: Uuid) -> TenantScope {
        self.tenant_scope_of_with(id, &crate::auth::device_holds_usable_binding)
    }

    /// [`Self::tenant_scope_of`] with the binding predicate injected, so every
    /// arm is testable without a real credential store.
    ///
    /// The gate is [`TenantScope::for_bound_session`]: a session's stamped
    /// tenant is only `Owned` when this device can actually present that
    /// tenant's credential. Every consumer of this accessor either declares the
    /// tenant in a request body or selects a bearer with it, and those two must
    /// agree — a body that names a tenant the bearer cannot back is the
    /// cross-tenant write `repo_tenant::scope_from_lookup` closes for a
    /// repo-derived tenant.
    ///
    /// An unbacked tenant therefore degrades to [`TenantScope::Unbacked`],
    /// which declares nothing AND presents nothing. It is deliberately not
    /// [`TenantScope::Unresolved`]: that variant means *"I could not work out
    /// who owns this"*, so D2's single-bound arm falls back to the default
    /// binding — right when the owner is unknown, wrong here, where the owner
    /// is positively known and is someone else. Falling back would present the
    /// default binding's credential for another tenant's row, which is the
    /// cross-tenant PRESENTATION the gate exists to prevent one level over
    /// from the cross-tenant DECLARATION.
    ///
    /// The session shape that reaches this is an unbound SPAWN tenant;
    /// refusing such a spawn at its source is P1 of plan
    /// `2026-09-10-spawn-tenant-never-reaches-the-session-coord-credential`.
    pub(crate) fn tenant_scope_of_with(
        &self,
        id: Uuid,
        device_is_bound_to: &dyn Fn(&Uuid) -> bool,
    ) -> TenantScope {
        match self.describe_by_id(id) {
            Ok(d) => TenantScope::for_bound_session(d.intent.tenant_id, device_is_bound_to),
            Err(_) => TenantScope::Unresolved,
        }
    }

    /// What this process knows about the tenant of `id`'s coord row — see
    /// [`RowTenant`]. `None` for an id the registry does not hold. The
    /// hermetically testable half of [`session_row_tenant`].
    pub fn row_tenant_of(&self, id: Uuid) -> Option<RowTenant> {
        self.sessions
            .lock()
            .expect("session registry poisoned")
            .get(&id)
            .map(|r| r.row_tenant)
    }

    /// Focus-by-id surface for the Tauri command layer.
    pub fn focus_by_id(&self, id: Uuid) -> Result<(), SessionError> {
        self.focus(id)
    }

    /// Steal-by-id surface for the Tauri command layer.
    pub fn steal_by_id(&self, id: Uuid, reason: &str) -> Result<(), SessionError> {
        self.steal(id, reason)
    }

    /// Plan §Phase 3 — flip an in-memory session's state without
    /// recording a wire event. Used by the coord-sync drain loop when it
    /// observes a 409 conflict (→ `PendingResolution`) and by the
    /// heartbeat loop when it observes an elapsed session (→ `Stale`).
    ///
    /// The state change is local-only — the corresponding coord update
    /// flows through whatever event the caller is already emitting (the
    /// 409 itself is the wire signal for `PendingResolution`; the stale
    /// flag is a UI cue, not a coord column).
    pub fn set_state(&self, id: Uuid, state: SessionState) {
        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        if let Some(rec) = sessions.get_mut(&id) {
            rec.state = state;
        }
    }

    /// Test-only: rewind a session's `last_heartbeat_at` so the
    /// heartbeat-loop's elapsed-time check (the local stale flip) trips
    /// deterministically without sleeping for the real stale interval.
    #[cfg(test)]
    pub fn force_heartbeat_to_for_test(&self, id: Uuid, when: chrono::DateTime<chrono::Utc>) {
        let mut sessions = self.sessions.lock().expect("session registry poisoned");
        if let Some(rec) = sessions.get_mut(&id) {
            rec.last_heartbeat_at = Some(when);
            // The sweep uses `last_heartbeat_at.unwrap_or(started_at)`,
            // so also rewind started_at to match — otherwise a brand-new
            // session with `started_at = now` would clamp elapsed to ~0.
            rec.started_at = when;
        }
    }
}

fn clone_transport_handle(h: &TransportHandle) -> TransportHandle {
    match h {
        TransportHandle::Pty { terminal_id } => TransportHandle::Pty {
            terminal_id: terminal_id.clone(),
        },
        TransportHandle::ClaudeCli { cli_session_id } => TransportHandle::ClaudeCli {
            cli_session_id: cli_session_id.clone(),
        },
        TransportHandle::Workflow { task_run_id } => TransportHandle::Workflow {
            task_run_id: task_run_id.clone(),
        },
        TransportHandle::External => TransportHandle::External,
        TransportHandle::Remote {
            device_id,
            remote_terminal_id,
        } => TransportHandle::Remote {
            device_id: device_id.clone(),
            remote_terminal_id: remote_terminal_id.clone(),
        },
    }
}

/// Lightweight handle returned to the caller of [`SessionRegistry::start`].
/// Holds an Arc back to the registry so subsequent ops can find the
/// record by id.
#[derive(Clone)]
pub struct SessionHandle {
    id: Uuid,
    registry: Arc<SessionRegistry>,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("id", &self.id)
            .finish()
    }
}

impl SessionHandle {
    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Render the current session state for the Tauri layer / dashboard.
    pub fn describe(&self) -> Result<SessionDescription, SessionError> {
        self.registry.describe(self.id)
    }

    /// Tear the session down. Idempotent.
    ///
    /// Test-only (plan `2026-10-28-one-session-lifecycle-authority`, Phase 14).
    /// For a PTY-hosted session this reaches `TerminalManager::close` through
    /// the session transport. The close-site roster (`runner_close_sites.txt`)
    /// classes every production caller of `SessionRegistry::close_by_id`. A
    /// production `handle.close()` would be a path it cannot see, so outside
    /// tests this does not exist. Close by id instead.
    #[cfg(test)]
    pub fn close(self) -> Result<(), SessionError> {
        self.registry.close_by_id(self.id)
    }

    /// Phase 4 "Focus this session" command — heartbeats the session
    /// row so the dashboard knows the operator is on it.
    pub fn focus(&self) -> Result<(), SessionError> {
        self.registry.focus(self.id)
    }

    /// Plan §D14 — initiate a claim-steal with a typed reason.
    pub fn steal(&self, reason: &str) -> Result<(), SessionError> {
        self.registry.steal(self.id, reason)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// UUIDv7 (time-ordered) for session ids. Plan §Phase 2 calls UUIDv7 out
/// explicitly so the runner-local outbox row sorts naturally with the
/// coord row — UUIDv4 would still work for correctness but defeats the
/// `(machine_id, session_id, seq)` "time-ordered" intuition.
pub(crate) fn uuid_v7() -> Uuid {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let ts = uuid::Timestamp::from_unix(uuid::NoContext, now.as_secs(), now.subsec_nanos());
    Uuid::new_v7(ts)
}

/// Convert a [`JsonValue`] payload into a [`SessionDescription`]. Used by
/// `commands::session::session_describe` to thread the registry response
/// through the Tauri `CommandResponse` envelope without `serde_json::to_value`
/// at the call site.
pub fn description_to_json(desc: &SessionDescription) -> JsonValue {
    serde_json::to_value(desc).unwrap_or(JsonValue::Null)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The `coord-transport-rung` wire spelling is a binding contract in three
    /// places at once: `coord_sync::push_record`'s arm keys on it,
    /// `coord.session_events.event_kind` stores it verbatim, and it becomes a
    /// NATS subject token on coord's hot-tier fan-out. Pin all three
    /// directions — the `as_str()` arm, and the serde rename both ways.
    #[test]
    fn coord_transport_rung_wire_spelling_is_pinned() {
        assert_eq!(
            SessionEventKind::CoordTransportRung.as_str(),
            "coord-transport-rung"
        );
        assert_eq!(
            serde_json::to_value(SessionEventKind::CoordTransportRung).unwrap(),
            serde_json::json!("coord-transport-rung"),
            "the #[serde(rename)] must match as_str(): the outbox row stores \
             as_str(), while every serde-serialized copy of the enum (NATS \
             subjects, the attach/handoff wire types) uses the rename — two \
             spellings would fork the same event"
        );
        assert_eq!(
            serde_json::from_value::<SessionEventKind>(serde_json::json!("coord-transport-rung"))
                .unwrap(),
            SessionEventKind::CoordTransportRung,
            "an outbox row written before a restart must still deserialize"
        );
        // Coord's own ingest validator: [A-Za-z0-9_-], 1..=64 chars.
        let wire = SessionEventKind::CoordTransportRung.as_str();
        assert!(!wire.is_empty() && wire.len() <= 64);
        assert!(wire
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
    }

    // ── A new session's tenant follows its workspace and repo (plan
    //    2026-09-20 Phase 5, the federation half) ──────────────────────────

    const MACHINE_A: Uuid = Uuid::from_u128(0xa0a0_0000_0000_4000_8000_0000000000a1);
    const REPO_B: Uuid = Uuid::from_u128(0xb0b0_0000_0000_4000_8000_0000000000b2);
    const OTHER_C: Uuid = Uuid::from_u128(0xc0c0_0000_0000_4000_8000_0000000000c3);

    fn resolved(tenant_id: Uuid) -> qontinui_runner_lib::repo_tenant::CwdTenant {
        qontinui_runner_lib::repo_tenant::CwdTenant::Resolved {
            tenant_id,
            repo: "acme/widgets".into(),
            source: "test".into(),
            observed_at: "2026-10-14T00:00:00Z".into(),
        }
    }

    /// The whole new-session path with every input injected: decision, then
    /// the recorded tenant.
    fn new_session_tenant(
        repo: qontinui_runner_lib::repo_tenant::CwdTenant,
        live_pin: tenant_pin::TenantPin,
        default_binding: Option<Uuid>,
        admitted: &[Uuid],
    ) -> Option<Uuid> {
        new_session_decision(repo, live_pin, default_binding, admitted).tenant()
    }

    fn new_session_decision(
        repo: qontinui_runner_lib::repo_tenant::CwdTenant,
        live_pin: tenant_pin::TenantPin,
        default_binding: Option<Uuid>,
        admitted: &[Uuid],
    ) -> NewSessionTenant {
        let decision = decide_new_session_tenant(
            workspace_tenant::WorkspaceDeclaration::Absent,
            repo,
            live_pin,
            || default_binding,
            |t| {
                if admitted.contains(&t) {
                    Ok(())
                } else {
                    Err(crate::coord_mcp::SpawnTenantRefusal::NotPaired { tenant: t })
                }
            },
        );
        new_session_tenant_from_decision("/w", decision, || default_binding)
    }

    #[test]
    fn a_new_session_in_a_repo_owned_by_another_paired_tenant_is_that_tenant() {
        // Machine pinned to A, the repo owned by B (paired): B — the
        // divergence the plan closes for AI/federation sessions.
        assert_eq!(
            new_session_tenant(
                resolved(REPO_B),
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                Some(MACHINE_A),
                &[MACHINE_A, REPO_B],
            ),
            Some(REPO_B)
        );
        // Unpinned machine: the repo still outranks the paired default.
        assert_eq!(
            new_session_tenant(
                resolved(REPO_B),
                tenant_pin::TenantPin::Unpinned,
                Some(MACHINE_A),
                &[MACHINE_A, REPO_B],
            ),
            Some(REPO_B)
        );
    }

    #[test]
    fn a_new_session_whose_repo_tenant_is_not_paired_records_no_tenant() {
        // Refusal, never the machine default: that would file the session's
        // records under another project.
        assert_eq!(
            new_session_decision(
                resolved(REPO_B),
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                Some(MACHINE_A),
                &[MACHINE_A],
            ),
            NewSessionTenant::Refused
        );
    }

    #[test]
    fn several_owners_keep_the_default_only_when_it_is_one_of_them() {
        let several = |ids: Vec<Uuid>| qontinui_runner_lib::repo_tenant::CwdTenant::Several {
            repo: "acme/widgets".into(),
            tenant_ids: ids,
        };
        // Pinned machine among the owners.
        assert_eq!(
            new_session_tenant(
                several(vec![MACHINE_A, REPO_B]),
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                Some(MACHINE_A),
                &[MACHINE_A, REPO_B],
            ),
            Some(MACHINE_A)
        );
        // Unpinned machine: the default slot's tenant is the paired default,
        // and it is among the owners.
        assert_eq!(
            new_session_tenant(
                several(vec![MACHINE_A, REPO_B]),
                tenant_pin::TenantPin::Unpinned,
                Some(MACHINE_A),
                &[MACHINE_A, REPO_B],
            ),
            Some(MACHINE_A)
        );
        // The default is not among them: no tenant can be stated.
        assert_eq!(
            new_session_decision(
                several(vec![REPO_B, OTHER_C]),
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                Some(MACHINE_A),
                &[MACHINE_A, REPO_B, OTHER_C],
            ),
            NewSessionTenant::Refused
        );
    }

    #[test]
    fn a_repo_that_names_no_owner_keeps_todays_answer() {
        use qontinui_runner_lib::repo_tenant::CwdTenant;
        for repo in [
            CwdTenant::NoRepo,
            CwdTenant::RepoUnregistered {
                repo: "acme/widgets".into(),
            },
            CwdTenant::unknown("coord unreachable"),
        ] {
            // Exactly `tenant_for_new_session`: the pin, else the paired
            // default, and nothing for an unresolvable machine.
            assert_eq!(
                new_session_tenant(
                    repo.clone(),
                    tenant_pin::TenantPin::Pinned(MACHINE_A),
                    Some(OTHER_C),
                    &[],
                ),
                Some(MACHINE_A)
            );
            assert_eq!(
                new_session_tenant(
                    repo.clone(),
                    tenant_pin::TenantPin::Unpinned,
                    Some(OTHER_C),
                    &[]
                ),
                Some(OTHER_C)
            );
            // `Unstated`, not `Refused`: nothing was named, so device-level
            // fallbacks downstream keep today's behaviour.
            assert_eq!(
                new_session_decision(
                    repo,
                    tenant_pin::TenantPin::Unresolvable,
                    Some(OTHER_C),
                    &[],
                ),
                NewSessionTenant::Unstated
            );
        }
    }

    #[test]
    fn an_unreadable_credential_store_is_undetermined_not_a_standing_refusal() {
        // The store may be mid-write; a session decided ONCE must not be
        // frozen out of its tenant by that. Nor may it take the default.
        let decision = decide_new_session_tenant(
            workspace_tenant::WorkspaceDeclaration::Absent,
            resolved(REPO_B),
            tenant_pin::TenantPin::Pinned(MACHINE_A),
            || Some(MACHINE_A),
            |t| {
                Err(
                    crate::coord_mcp::SpawnTenantRefusal::CredentialStoreUnreadable {
                        tenant: t,
                        error: "slot store mid-write".into(),
                    },
                )
            },
        );
        let answer = new_session_tenant_from_decision("/w", decision, || Some(MACHINE_A));
        assert_eq!(answer, NewSessionTenant::Undetermined);
        assert_eq!(answer.tenant(), None);
        assert!(!answer.is_standing());
        assert!(NewSessionTenant::Refused.is_standing());
    }

    #[test]
    fn an_unsettled_repo_is_decided_from_the_machine_rows_never_refused() {
        // A transient unknown would settle later, but this decision is made
        // ONCE and recorded for the session's life: refusing would leave the
        // session unregistered and unfederated for good. The machine rows —
        // the pre-repo-tier answer — decide it instead.
        let unsettled =
            || qontinui_runner_lib::repo_tenant::CwdTenant::unknown_transient("coord timed out");
        assert_eq!(
            new_session_decision(
                unsettled(),
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                Some(MACHINE_A),
                &[MACHINE_A, REPO_B],
            ),
            NewSessionTenant::Stated(MACHINE_A)
        );
        assert_eq!(
            new_session_decision(
                unsettled(),
                tenant_pin::TenantPin::Unpinned,
                Some(OTHER_C),
                &[OTHER_C, REPO_B],
            ),
            NewSessionTenant::Stated(OTHER_C)
        );
    }

    #[test]
    fn a_workspace_declaration_outranks_the_repo_as_on_the_proxy() {
        // The proxy's precedence: a workspace declaration (rows 1a-1c) is read
        // before the repo (row 1d), so a session whose workspace names C is C
        // even inside a repo owned by B, on a machine pinned to A.
        let decide = |declaration| {
            let decision = decide_new_session_tenant(
                declaration,
                resolved(REPO_B),
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                || Some(MACHINE_A),
                |_| Ok(()),
            );
            new_session_tenant_from_decision("/w", decision, || Some(MACHINE_A))
        };
        assert_eq!(
            decide(workspace_tenant::WorkspaceDeclaration::Declared {
                tenant: OTHER_C,
                source: workspace_tenant::TenantDeclarationSource::Env,
            }),
            NewSessionTenant::Stated(OTHER_C)
        );
        // A declaration that cannot be read as a tenant still outranks the
        // repo: it refuses, and neither the repo's tenant nor the machine
        // default fills it.
        assert_eq!(
            decide(workspace_tenant::WorkspaceDeclaration::Unusable {
                source: workspace_tenant::TenantDeclarationSource::Env,
                detail: "not a uuid".into(),
            }),
            NewSessionTenant::Refused
        );
    }

    #[test]
    fn a_repo_tenant_is_stated_even_on_an_unresolvable_machine() {
        // An unresolvable machine states no tenant of its own, but the repo
        // tier is not a machine row: a paired repo owner still names the
        // session's tenant.
        assert_eq!(
            new_session_decision(
                resolved(REPO_B),
                tenant_pin::TenantPin::Unresolvable,
                Some(MACHINE_A),
                &[REPO_B],
            ),
            NewSessionTenant::Stated(REPO_B)
        );
    }

    /// In-memory transport that records every call for test inspection.
    /// Doesn't talk to a real PTY / subprocess — that's the point: tests
    /// should not depend on Tauri runtime, OS shells, or external
    /// processes.
    struct FakeTransport {
        kind_filter: SessionKind,
        starts: AtomicUsize,
        writes: AtomicUsize,
        resizes: AtomicUsize,
        closes: AtomicUsize,
    }

    impl FakeTransport {
        fn new(kind_filter: SessionKind) -> Self {
            Self {
                kind_filter,
                starts: AtomicUsize::new(0),
                writes: AtomicUsize::new(0),
                resizes: AtomicUsize::new(0),
                closes: AtomicUsize::new(0),
            }
        }
    }

    impl Transport for FakeTransport {
        fn start(&self, intent: &Intent) -> Result<TransportHandle, TransportError> {
            if intent.kind != self.kind_filter {
                return Err(TransportError::InvalidIntent(format!(
                    "fake transport wants {:?}, got {:?}",
                    self.kind_filter, intent.kind
                )));
            }
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(TransportHandle::Pty {
                terminal_id: "fake-1".to_string(),
            })
        }
        fn write_input(&self, _h: &TransportHandle, _b: &[u8]) -> Result<(), TransportError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn resize(&self, _h: &TransportHandle, _c: u16, _r: u16) -> Result<(), TransportError> {
            self.resizes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn close(&self, _h: &TransportHandle) -> Result<(), TransportError> {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        /// No output broadcast — this fake is used by the tests that assert
        /// the NO-pipe paths. `TappingTransport` below is the one that taps.
        fn tap_output(
            &self,
            _h: &TransportHandle,
        ) -> Option<tokio::sync::broadcast::Receiver<String>> {
            None
        }
    }

    /// What every registry test must keep alive for its whole duration.
    ///
    /// The outbox reopens its file on every `record`, so a dropped `TempDir`
    /// (deleted on drop) makes later writes fail with `ENOENT`. And `start`
    /// stamps each session's tenant from `machine.json`
    /// (`stamp_session_tenant`), so every registry test READS the ambient
    /// seam — the `IsolatedAmbient` guard gives it its own, empty machine, and
    /// a test that wants a pinned one writes it through `amb`.
    struct RegistryFixture {
        amb: crate::test_env::IsolatedAmbient,
        _dir: tempfile::TempDir,
    }

    /// Returns the registry plus the [`RegistryFixture`] the caller MUST keep
    /// alive for the test's duration.
    fn make_registry() -> (Arc<SessionRegistry>, RegistryFixture) {
        let amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox =
            Arc::new(local_store::OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let coord_sync = coord_sync::CoordSync::new(outbox);

        let pty = Arc::new(FakeTransport::new(SessionKind::TerminalShell)) as DynTransport;
        let claude_cli = Arc::new(FakeTransport::new(SessionKind::TerminalClaude)) as DynTransport;
        let workflow = Arc::new(FakeTransport::new(SessionKind::Workflow)) as DynTransport;

        let registry = SessionRegistry::new(
            Uuid::new_v4(),
            SessionTransports {
                pty,
                claude_cli,
                workflow,
            },
            coord_sync,
        );
        (registry, RegistryFixture { amb, _dir: dir })
    }

    fn shell_intent() -> Intent {
        Intent {
            kind: SessionKind::TerminalShell,
            purpose: "smoke test".into(),
            repo: None,
            branch: None,
            work_unit_slug: None,
            plan_slug: None,
            correlation_topic: None,
            page_id: None,
            declared_paths: vec![],
            share_output: false,
            redact_secrets: None,
            tenant_id: None,
        }
    }

    /// Phase 5 (plan `2026-08-29-runner-work-scoped-writes-default-tenant-credential`)
    /// — the registry is the S-class tenant source, and `tenant_scope_of` is the
    /// read the 12 threaded call sites reach it through. The three answers must
    /// be distinguishable: a stamped session is `Owned`, an id the registry does
    /// not hold is `Unresolved`, and a session stamped with NO tenant is also
    /// `Unresolved` — never `Device`, because a session row has an owning tenant
    /// whether or not we can name it, and only `Unresolved` arms the D2 degrade.
    ///
    /// ## Why every registry test holds an `IsolatedAmbient`
    ///
    /// The `bare` case below spawns a session with NO `tenant_id`, and
    /// [`stamp_session_tenant`] then fills it from
    /// `~/.qontinui/machine.json::active_tenant_id`. That is a read of AMBIENT
    /// machine state, outside this test's fixture: on a clean CI runner there
    /// is no such file and the assertion holds, while on a configured operator
    /// box the file names a tenant and the same assertion fails as
    /// `left: Owned(6c0a78b7-…) right: Unresolved` — an ordinary-looking
    /// mismatch that reads as "my diff broke this". CI on #1325 reproduced it
    /// deliberately under a poisoned `$HOME`: this was the ONE test in the
    /// whole suite that reddened, on both the ubuntu and the windows leg.
    ///
    /// The fixture (`make_registry` holds one for every registry test) points
    /// `QONTINUI_HOME` at an empty temp dir, so "no tenant stamped" is a
    /// property of the FIXTURE rather than of the machine.
    /// Plan `2026-09-03-runner-tests-read-ambient-machine-state`.
    #[test]
    fn tenant_scope_of_distinguishes_owned_from_both_unknowns() {
        let (registry, _fx) = make_registry();
        // The "bare" case below only means anything if THIS test's machine
        // has no default tenant to stamp: the fixture's home is empty, provably.
        assert!(
            !qontinui_runner_lib::ambient::read_machine_json().readable,
            "the fixture must start with no machine.json"
        );
        let tenant = Uuid::from_u128(0xD1);

        let mut stamped = shell_intent();
        stamped.tenant_id = Some(tenant);
        let owned = registry.start(stamped).unwrap();
        assert_eq!(
            registry.tenant_scope_of_with(owned.id(), &|_| true),
            TenantScope::Owned(tenant)
        );

        // Live session, no tenant stamped (single-tenant install with no
        // configured default): the row still has an owner we cannot name.
        let bare = registry.start(shell_intent()).unwrap();
        assert_eq!(
            registry.tenant_scope_of_with(bare.id(), &|_| true),
            TenantScope::Unresolved
        );

        // An id the registry never held — the claim path's `agent_session_id`
        // is a looser space than the registry's (orchestration `task_run_id`s
        // land here), which is exactly why this must not resolve to anything.
        assert_eq!(
            registry.tenant_scope_of_with(Uuid::new_v4(), &|_| true),
            TenantScope::Unresolved
        );

        assert_ne!(
            registry.tenant_scope_of_with(bare.id(), &|_| true),
            TenantScope::Device,
            "an unstamped session must never be reported as having no tenant dimension"
        );
    }

    /// The gate: a session whose stamped tenant this device holds no usable
    /// credential for is `Unbacked`, so nothing downstream can DECLARE it.
    ///
    /// The predicate is injected (`tenant_scope_of_with`) rather than read from
    /// the credential store, so this asserts the rule rather than the machine's
    /// pairing state — the same reason the sibling above holds an
    /// `IsolatedAmbient`.
    #[test]
    fn a_session_tenant_with_no_usable_credential_is_unbacked() {
        let _ambient = qontinui_runner_lib::ambient::test_support::IsolatedAmbient::new();
        let (registry, _dir) = make_registry();
        let bound = Uuid::from_u128(0xB1);
        let unbound = Uuid::from_u128(0xB2);

        let mut stamped = shell_intent();
        stamped.tenant_id = Some(unbound);
        let session = registry.start(stamped).unwrap();

        // This device is bound to `bound` alone.
        let holds = |t: &Uuid| *t == bound;
        assert_eq!(
            registry.tenant_scope_of_with(session.id(), &holds),
            TenantScope::Unbacked(unbound),
            "an unbacked session tenant must not stay Owned — a body would declare a tenant \
             the bearer lookup cannot present. It must also not become `Unresolved`, whose \
             single-bound arm would present the DEFAULT binding for this row"
        );
        assert_eq!(
            registry
                .tenant_scope_of_with(session.id(), &holds)
                .declared_tenant(),
            None,
            "and it must declare nothing on the wire"
        );

        // The same session, on a device that DOES hold the binding.
        let mut ok_intent = shell_intent();
        ok_intent.tenant_id = Some(bound);
        let ok = registry.start(ok_intent).unwrap();
        assert_eq!(
            registry.tenant_scope_of_with(ok.id(), &holds),
            TenantScope::Owned(bound)
        );
    }

    /// The other half of the fixture, and the point of the seam: with a
    /// `machine.json` present, an intent carrying no tenant IS stamped from it.
    ///
    /// The sibling above proves the absence case is a fixture property; this
    /// proves the presence case is too. Between them the ambient file has
    /// become a test INPUT — which is the whole exit criterion of plan
    /// `2026-09-03-runner-tests-read-ambient-machine-state`. Previously neither
    /// case was under the test's control: both were whatever the box had.
    #[test]
    fn unstamped_session_takes_the_machine_json_tenant_from_the_fixture() {
        let (registry, fx) = make_registry();
        let device_default = Uuid::from_u128(0xD2);
        fx.amb.write_active_tenant_id(device_default);

        // No `tenant_id` on the intent — `stamp_session_tenant` must reach the
        // device default, and it must be the one we wrote.
        let stamped = registry.start(shell_intent()).unwrap();
        assert_eq!(
            registry.tenant_scope_of_with(stamped.id(), &|_| true),
            TenantScope::Owned(device_default),
            "the device default in the fixture's machine.json must reach the session"
        );

        // An explicit intent tenant still wins over the device default —
        // `stamp_session_tenant` only fills a `None`.
        let explicit = Uuid::from_u128(0xD3);
        let mut intent = shell_intent();
        intent.tenant_id = Some(explicit);
        let owned = registry.start(intent).unwrap();
        assert_eq!(
            registry.tenant_scope_of_with(owned.id(), &|_| true),
            TenantScope::Owned(explicit)
        );
    }

    /// Phase 8 — a transport that exposes a real output broadcast so the
    /// `share_output` path can spawn its pipe. `start` returns a Pty handle;
    /// `tap_output` hands back a fresh receiver on the held sender.
    struct TappingTransport {
        tx: tokio::sync::broadcast::Sender<String>,
    }

    impl TappingTransport {
        fn new() -> Self {
            let (tx, _) = tokio::sync::broadcast::channel(16);
            Self { tx }
        }
    }

    impl Transport for TappingTransport {
        fn start(&self, _intent: &Intent) -> Result<TransportHandle, TransportError> {
            Ok(TransportHandle::Pty {
                terminal_id: "tap-1".to_string(),
            })
        }
        fn write_input(&self, _h: &TransportHandle, _b: &[u8]) -> Result<(), TransportError> {
            Ok(())
        }
        fn resize(&self, _h: &TransportHandle, _c: u16, _r: u16) -> Result<(), TransportError> {
            Ok(())
        }
        fn close(&self, _h: &TransportHandle) -> Result<(), TransportError> {
            Ok(())
        }
        fn tap_output(
            &self,
            _h: &TransportHandle,
        ) -> Option<tokio::sync::broadcast::Receiver<String>> {
            Some(self.tx.subscribe())
        }
    }

    fn make_tapping_registry() -> (Arc<SessionRegistry>, RegistryFixture) {
        let amb = crate::test_env::isolated_ambient();
        let dir = tempfile::tempdir().unwrap();
        let outbox =
            Arc::new(local_store::OutboxWriter::open(dir.path().join("outbox.jsonl")).unwrap());
        let coord_sync = coord_sync::CoordSync::new(outbox);
        let pty = Arc::new(TappingTransport::new()) as DynTransport;
        let claude_cli = Arc::new(FakeTransport::new(SessionKind::TerminalClaude)) as DynTransport;
        let workflow = Arc::new(FakeTransport::new(SessionKind::Workflow)) as DynTransport;
        let registry = SessionRegistry::new(
            Uuid::new_v4(),
            SessionTransports {
                pty,
                claude_cli,
                workflow,
            },
            coord_sync,
        );
        (registry, RegistryFixture { amb, _dir: dir })
    }

    /// Outside any async runtime, like the command that starts a session.
    #[test]
    fn share_output_spawns_pipe_and_close_aborts_it() {
        let (reg, _fx) = make_tapping_registry();
        let mut intent = shell_intent();
        intent.share_output = true;
        let handle = reg.start(intent).unwrap();
        let id = handle.id();
        // The pipe task is held on the record.
        {
            let sessions = reg.sessions.lock().unwrap();
            let rec = sessions.get(&id).unwrap();
            assert!(
                rec.output_pipe.is_some(),
                "share_output=true must spawn the output pipe"
            );
        }
        // Closing aborts + clears the pipe handle.
        handle.close().unwrap();
        {
            let sessions = reg.sessions.lock().unwrap();
            let rec = sessions.get(&id).unwrap();
            assert!(
                rec.output_pipe.is_none(),
                "close must take + abort the output pipe"
            );
        }
    }

    #[tokio::test]
    async fn no_share_output_spawns_no_pipe() {
        let (reg, _fx) = make_tapping_registry();
        // Default intent has share_output=false.
        let handle = reg.start(shell_intent()).unwrap();
        let id = handle.id();
        let sessions = reg.sessions.lock().unwrap();
        let rec = sessions.get(&id).unwrap();
        assert!(
            rec.output_pipe.is_none(),
            "default (non-shared) session pays zero overhead — no pipe"
        );
    }

    #[test]
    fn session_kind_round_trips_snake_case() {
        for k in [
            SessionKind::TerminalShell,
            SessionKind::TerminalClaude,
            SessionKind::Agentic,
            SessionKind::Workflow,
            SessionKind::Automation,
            SessionKind::Debug,
        ] {
            let json = serde_json::to_string(&k).unwrap();
            let back: SessionKind = serde_json::from_str(&json).unwrap();
            assert_eq!(k, back);
            // The serialized form must be the same string SessionKind::as_str
            // returns — coord matches on these literals.
            assert_eq!(json.trim_matches('"'), k.as_str());
        }
    }

    #[test]
    fn session_state_round_trips_snake_case() {
        for s in [
            SessionState::Active,
            SessionState::PendingResolution,
            SessionState::Stale,
            SessionState::Closed,
        ] {
            let json = serde_json::to_string(&s).unwrap();
            let back: SessionState = serde_json::from_str(&json).unwrap();
            assert_eq!(s, back);
            assert_eq!(json.trim_matches('"'), s.as_str());
        }
    }

    #[test]
    fn session_event_kind_round_trips_snake_case() {
        let kinds = [
            SessionEventKind::Started,
            SessionEventKind::StateChange,
            SessionEventKind::Closed,
            SessionEventKind::Heartbeat,
            SessionEventKind::ClaimStolen,
            SessionEventKind::OutputChunk,
            SessionEventKind::HandoffRequest,
            SessionEventKind::AttachRequest,
            SessionEventKind::CommitReport,
            SessionEventKind::HelperTaskCreated,
            SessionEventKind::RestoreRecord,
            SessionEventKind::MemoryRecord,
        ];
        for k in kinds {
            let json = serde_json::to_string(&k).unwrap();
            let back: SessionEventKind = serde_json::from_str(&json).unwrap();
            assert_eq!(k, back);
            assert_eq!(json.trim_matches('"'), k.as_str());
        }
    }

    #[test]
    fn lifecycle_start_describe_close() {
        let (reg, _fx) = make_registry();
        let handle = reg.start(shell_intent()).unwrap();
        let desc = handle.describe().unwrap();
        assert_eq!(desc.kind, SessionKind::TerminalShell);
        assert_eq!(desc.state, SessionState::Active);
        assert_eq!(desc.intent.purpose, "smoke test");
        assert!(desc.closed_at.is_none());

        let id = handle.id();
        handle.close().unwrap();

        let again = reg.describe(id).unwrap();
        assert_eq!(again.state, SessionState::Closed);
        assert!(again.closed_at.is_some());
    }

    #[test]
    fn close_is_idempotent() {
        let (reg, _fx) = make_registry();
        let handle = reg.start(shell_intent()).unwrap();
        let id = handle.id();
        handle.clone().close().unwrap();
        // Second close — no panic, no error.
        reg.close_by_id(id).unwrap();
    }

    #[test]
    fn start_rejects_invalid_intent() {
        let (reg, _fx) = make_registry();
        let mut intent = shell_intent();
        intent.purpose = "x".into();
        let err = reg.start(intent).unwrap_err();
        assert!(matches!(err, SessionError::Intent(_)));
    }

    #[test]
    fn register_external_with_lineage_does_not_spawn_transport() {
        // An externally-owned session must NOT start a transport — the real
        // process is owned by the `terminal_*` / `claude_session` path. We
        // assert the FakeTransport's `start` counter stays at zero across
        // the registration.
        let (reg, _fx) = make_registry();
        let id = reg
            .register_external_with_lineage(shell_intent(), None, None)
            .unwrap();
        let desc = reg.describe(id).unwrap();
        assert_eq!(desc.kind, SessionKind::TerminalShell);
        assert_eq!(desc.state, SessionState::Active);
        // The external mirror reports the no-op transport handle kind.
        assert_eq!(desc.transport_handle_kind, "external");
    }

    #[test]
    fn register_external_closeable_by_id_without_touching_real_process() {
        // Closing the mirror records a Closed event and never errors —
        // the no-op ExternalTransport's close is a clean Ok(()).
        let (reg, _fx) = make_registry();
        let id = reg
            .register_external_with_lineage(shell_intent(), None, None)
            .unwrap();
        reg.close_by_id(id).unwrap();
        let again = reg.describe(id).unwrap();
        assert_eq!(again.state, SessionState::Closed);
        assert!(again.closed_at.is_some());
    }

    /// The override is what lands on the record — not the runner's ambient
    /// id. This is the registry half of keying a runner-spawned session's
    /// coord row by the harness id it runs under (`QONTINUI_PINNED_SESSION_ID`)
    /// so coord's scoped `coord_report_status` resolves it; the outbox half
    /// (`rebuild_create_body` forwarding the field) is pinned beside the
    /// drain loop in `coord_sync`.
    #[test]
    fn register_external_with_lineage_keys_the_record_by_the_override() {
        let (reg, _fx) = make_registry();
        let id = reg
            .register_external_with_lineage(
                shell_intent(),
                None,
                Some("pinned-harness-session".to_string()),
            )
            .unwrap();
        let desc = reg.describe(id).unwrap();
        assert_eq!(
            desc.claude_code_session_id.as_deref(),
            Some("pinned-harness-session")
        );
        assert_eq!(
            desc.parent_session_id, None,
            "a fresh spawn has no coord parent"
        );
    }

    /// A create whose tenant was `Undetermined` sent a `started` row coord
    /// refuses; once a later read decides the tenant, the SAME id gets a fresh
    /// `started` row carrying it, exactly once, and never for a closed
    /// session or one that already carries a tenant.
    #[test]
    fn post_withheld_row_with_tenant_reposts_started_once_under_the_same_id() {
        let (reg, _fx) = make_registry();
        let id = reg
            .register_external_with_lineage_decided(
                shell_intent(),
                None,
                Some("33333333-3333-4333-8333-333333333333".to_string()),
                Some(NewSessionTenant::Undetermined),
            )
            .unwrap();
        let started = |reg: &Arc<SessionRegistry>| -> Vec<serde_json::Value> {
            reg.coord_sync
                .outbox()
                .pending()
                .unwrap()
                .into_iter()
                .filter(|r| {
                    r.event_kind == SessionEventKind::Started.as_str() && r.session_id == id
                })
                .map(|r| r.payload)
                .collect()
        };
        let first = started(&reg);
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0].get("tenant_id"),
            Some(&serde_json::Value::Null),
            "the withheld create names no tenant"
        );

        let tenant = Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap();
        assert!(reg.post_withheld_row_with_tenant(id, tenant).unwrap());
        let rows = started(&reg);
        assert_eq!(rows.len(), 2, "one fresh started row");
        let again = &rows[1];
        assert_eq!(again["id"], id.to_string());
        assert_eq!(again["intent"]["tenant_id"], tenant.to_string());
        assert!(
            again.get("tenant_id").is_none(),
            "no explicit null on the re-post"
        );
        assert_eq!(
            again["claude_code_session_id"],
            "33333333-3333-4333-8333-333333333333"
        );
        assert_eq!(reg.describe(id).unwrap().intent.tenant_id, Some(tenant));

        // Already stamped: a second decision writes nothing.
        assert!(!reg.post_withheld_row_with_tenant(id, tenant).unwrap());
        assert_eq!(started(&reg).len(), 2);

        // Closed and unknown sessions write nothing either.
        let other = reg
            .register_external_with_lineage_decided(
                shell_intent(),
                None,
                None,
                Some(NewSessionTenant::Undetermined),
            )
            .unwrap();
        reg.close_by_id(other).unwrap();
        assert!(!reg.post_withheld_row_with_tenant(other, tenant).unwrap());
        assert!(!reg
            .post_withheld_row_with_tenant(Uuid::new_v4(), tenant)
            .unwrap());
    }

    /// Phase 2b of plan
    /// `2026-09-02-coord-report-status-unscoped-write-hits-a-peer-session`: a
    /// provider's CONFIRMED harness id re-keys the record and queues exactly
    /// one `state_change` carrying it; re-confirming the same value is a no-op
    /// with no second outbox row (a restored pane's hook can fire more than
    /// once); and a non-UUID is refused LOCALLY rather than sent, because coord
    /// would fail the whole PATCH — heartbeat included — on the deserialize.
    #[test]
    fn confirm_claude_code_session_id_rekeys_the_record_and_emits_once() {
        let (reg, _fx) = make_registry();
        let id = reg
            .register_external_with_lineage(
                shell_intent(),
                None,
                Some("11111111-1111-4111-8111-111111111111".to_string()),
            )
            .unwrap();
        let confirmed = "22222222-2222-4222-8222-222222222222";

        let state_changes = |reg: &Arc<SessionRegistry>| -> Vec<serde_json::Value> {
            reg.coord_sync
                .outbox()
                .pending()
                .unwrap()
                .into_iter()
                .filter(|r| r.event_kind == SessionEventKind::StateChange.as_str())
                .map(|r| r.payload)
                .collect()
        };
        assert!(
            state_changes(&reg).is_empty(),
            "registration emits `started`, never a state change"
        );

        assert!(reg
            .confirm_claude_code_session_id(id, confirmed, coord_identity::RekeySource::Hook)
            .unwrap());
        assert_eq!(
            reg.describe(id).unwrap().claude_code_session_id.as_deref(),
            Some(confirmed),
            "the record must carry the id the provider actually runs under"
        );
        let emitted = state_changes(&reg);
        assert_eq!(emitted.len(), 1, "exactly one confirmation event");
        assert_eq!(emitted[0]["claude_code_session_id"], confirmed);
        assert_eq!(emitted[0]["rekey_source"], "hook");
        assert!(
            emitted[0].get("state").is_none(),
            "the confirmation rides alone — coord refuses the WHOLE patch when \
             the id is already bound elsewhere"
        );

        // Idempotent: the hook can fire again for the same session.
        assert!(!reg
            .confirm_claude_code_session_id(id, confirmed, coord_identity::RekeySource::Hook)
            .unwrap());
        assert_eq!(state_changes(&reg).len(), 1, "no second event");

        // Whitespace is trimmed, so a padded re-send is still the same value.
        assert!(!reg
            .confirm_claude_code_session_id(
                id,
                &format!("  {confirmed}  "),
                coord_identity::RekeySource::Hook
            )
            .unwrap());

        // A non-uuid never reaches the outbox, and never moves the record.
        assert!(matches!(
            reg.confirm_claude_code_session_id(id, "not-a-uuid", coord_identity::RekeySource::Hook),
            Err(SessionError::InvalidClaudeCodeSessionId(_))
        ));
        assert_eq!(
            reg.describe(id).unwrap().claude_code_session_id.as_deref(),
            Some(confirmed)
        );
        assert_eq!(state_changes(&reg).len(), 1);

        // An unknown session is NotFound, not a silent success.
        assert!(matches!(
            reg.confirm_claude_code_session_id(
                Uuid::new_v4(),
                confirmed,
                coord_identity::RekeySource::Hook
            ),
            Err(SessionError::NotFound(_))
        ));
    }

    #[test]
    fn register_external_rejects_invalid_intent() {
        let (reg, _fx) = make_registry();
        let mut intent = shell_intent();
        intent.purpose = "x".into();
        let err = reg
            .register_external_with_lineage(intent, None, None)
            .unwrap_err();
        assert!(matches!(err, SessionError::Intent(_)));
    }

    #[test]
    fn steal_requires_long_reason() {
        let (reg, _fx) = make_registry();
        let handle = reg.start(shell_intent()).unwrap();
        let err = handle.steal("short").unwrap_err();
        assert!(matches!(
            err,
            SessionError::StealReasonTooShort { got, min }
            if got == 5 && min == MIN_STEAL_REASON_CHARS
        ));
        // Exact-min-chars reason is accepted.
        handle.steal("1234567890").unwrap();
    }

    #[test]
    fn focus_heartbeats_session() {
        let (reg, _fx) = make_registry();
        let handle = reg.start(shell_intent()).unwrap();
        let before = handle.describe().unwrap().last_heartbeat_at;
        std::thread::sleep(std::time::Duration::from_millis(2));
        handle.focus().unwrap();
        let after = handle.describe().unwrap().last_heartbeat_at;
        assert!(after > before);
    }

    #[test]
    fn snapshot_lists_all_sessions() {
        let (reg, _fx) = make_registry();
        let _a = reg.start(shell_intent()).unwrap();
        let _b = reg.start(shell_intent()).unwrap();
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 2);
    }

    #[test]
    fn transports_pick_routes_by_kind() {
        // FakeTransport rejects non-matching kinds, so this proves the
        // router picked the right transport.
        let (reg, _fx) = make_registry();

        let mut shell = shell_intent();
        shell.kind = SessionKind::TerminalShell;
        reg.start(shell).unwrap();

        let mut claude = shell_intent();
        claude.kind = SessionKind::TerminalClaude;
        reg.start(claude).unwrap();

        let mut wf = shell_intent();
        wf.kind = SessionKind::Workflow;
        reg.start(wf).unwrap();
    }

    #[test]
    fn description_serializes_with_snake_case_enums() {
        let (reg, _fx) = make_registry();
        let handle = reg.start(shell_intent()).unwrap();
        let desc = handle.describe().unwrap();
        let json = serde_json::to_value(&desc).unwrap();
        assert_eq!(json["kind"], "terminal_shell");
        assert_eq!(json["state"], "active");
    }
}

// Tests for the new-session tenant ANSWER (its row label and machine-row
// flag), the decided stamp and the resume disposition (plan
// `2026-11-27-terminal-sessions-are-registered-under-the-machine-pin-not-their-workspace-tenant`).
// A module of its own so it can be built — and removed — whole.
#[cfg(test)]
mod session_tenant_decision_tests {
    use super::*;

    const MACHINE_A: Uuid = Uuid::from_u128(0xa0a0_0000_0000_4000_8000_0000_0000_00a1);
    const REPO_B: Uuid = Uuid::from_u128(0xb0b0_0000_0000_4000_8000_0000_0000_00b2);
    const THIRD_TENANT_C: Uuid = Uuid::from_u128(0xc0c0_0000_0000_4000_8000_0000_0000_00c3);

    fn resolved(tenant_id: Uuid) -> qontinui_runner_lib::repo_tenant::CwdTenant {
        qontinui_runner_lib::repo_tenant::CwdTenant::Resolved {
            tenant_id,
            repo: "acme/widgets".into(),
            source: "test".into(),
            observed_at: "2026-10-14T00:00:00Z".into(),
        }
    }

    fn shell_intent() -> Intent {
        Intent {
            kind: SessionKind::TerminalShell,
            purpose: "smoke test".into(),
            repo: None,
            branch: None,
            work_unit_slug: None,
            plan_slug: None,
            correlation_topic: None,
            page_id: None,
            declared_paths: vec![],
            share_output: false,
            redact_secrets: None,
            tenant_id: None,
        }
    }

    /// Every row of the authority order names itself: the label the terminal
    /// doors log beside the decided tenant, which `NewSessionTenant` alone
    /// cannot carry (`Stated` is the answer of six rows).
    #[test]
    fn each_decision_row_has_its_own_tier_label() {
        use qontinui_runner_lib::repo_tenant::CwdTenant;
        let tier = |repo: CwdTenant, pin: tenant_pin::TenantPin, default: Option<Uuid>| {
            let decision = decide_new_session_tenant(
                workspace_tenant::WorkspaceDeclaration::Absent,
                repo,
                pin,
                || default,
                |t| {
                    if t == REPO_B || t == MACHINE_A {
                        Ok(())
                    } else {
                        Err(crate::coord_mcp::SpawnTenantRefusal::NotPaired { tenant: t })
                    }
                },
            );
            let row = decision_row_tier(&decision);
            let tenant = new_session_tenant_from_decision("/w", decision, || default);
            (tenant, new_session_tier(row, tenant))
        };
        assert_eq!(
            tier(
                resolved(REPO_B),
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                None
            ),
            (NewSessionTenant::Stated(REPO_B), "repo")
        );
        assert_eq!(
            tier(
                CwdTenant::NoRepo,
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                None
            ),
            (NewSessionTenant::Stated(MACHINE_A), "live_pin")
        );
        assert_eq!(
            tier(
                CwdTenant::NoRepo,
                tenant_pin::TenantPin::Unpinned,
                Some(THIRD_TENANT_C)
            ),
            (NewSessionTenant::Stated(THIRD_TENANT_C), "default_slot")
        );
        assert_eq!(
            tier(
                resolved(THIRD_TENANT_C),
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                None
            ),
            (NewSessionTenant::Refused, "refused")
        );
        assert_eq!(
            tier(CwdTenant::NoRepo, tenant_pin::TenantPin::Unresolvable, None).1,
            "unresolvable"
        );
        // An admission that could not be READ is undetermined, not refused.
        let unreadable = decide_new_session_tenant(
            workspace_tenant::WorkspaceDeclaration::Absent,
            resolved(REPO_B),
            tenant_pin::TenantPin::Pinned(MACHINE_A),
            || Some(MACHINE_A),
            |t| {
                Err(
                    crate::coord_mcp::SpawnTenantRefusal::CredentialStoreUnreadable {
                        tenant: t,
                        error: "slot store mid-write".into(),
                    },
                )
            },
        );
        let row = decision_row_tier(&unreadable);
        assert_eq!(row, None);
        let tenant = new_session_tenant_from_decision("/w", unreadable, || Some(MACHINE_A));
        assert_eq!(
            (tenant, new_session_tier(row, tenant)),
            (NewSessionTenant::Undetermined, "undetermined")
        );
        // Only the machine rows are what an unsettled repo answer falls
        // through to.
        use crate::coord_mcp::SessionTenantDecision as D;
        assert!(decided_by_machine_rows(&D::LivePin(MACHINE_A)));
        assert!(decided_by_machine_rows(&D::DefaultSlot));
        assert!(decided_by_machine_rows(&D::JwtClaim(MACHINE_A)));
        assert!(decided_by_machine_rows(&D::Unresolvable));
        assert!(!decided_by_machine_rows(&D::RepoDerived {
            tenant: REPO_B,
            repo: "acme/widgets".into(),
            source: "test".into(),
        }));
        assert!(!decided_by_machine_rows(&D::RepoTenantAmbiguous {
            repo: "acme/widgets".into(),
            tenant_ids: vec![REPO_B, THIRD_TENANT_C],
        }));
        let env = || workspace_tenant::TenantDeclarationSource::Env;
        assert!(!decided_by_machine_rows(&D::Declared {
            tenant: REPO_B,
            source: env(),
        }));
        assert!(!decided_by_machine_rows(&D::DeclaredTenantUnbound {
            tenant: REPO_B,
            source: env(),
            refusal: crate::coord_mcp::SpawnTenantRefusal::NotPaired { tenant: REPO_B },
        }));
        assert!(!decided_by_machine_rows(&D::DeclaredTenantUnusable {
            source: env(),
            detail: "not a uuid".into(),
        }));
        assert!(!decided_by_machine_rows(&D::RepoTenantUnbound {
            tenant: REPO_B,
            repo: "acme/widgets".into(),
            refusal: crate::coord_mcp::SpawnTenantRefusal::NotPaired { tenant: REPO_B },
        }));
        assert!(!decided_by_machine_rows(&D::RepoUnsettled {
            reason: "coord timed out".into(),
        }));
    }

    /// The answer composition with a workspace DECLARATION and a repo read that
    /// did not settle: the declaration (rows 1a-1c) outranks the repo row, so
    /// the answer is the declared tenant, NOT from the machine rows — which is
    /// what lets the terminal doors keep it on a multi-bound device. Without
    /// the declaration the same unsettled read falls through to the machine
    /// pin, which IS a machine-row answer.
    #[test]
    fn a_declaration_with_an_unsettled_repo_is_not_a_machine_row_answer() {
        use qontinui_runner_lib::repo_tenant::CwdTenant;
        let answer = |declaration: workspace_tenant::WorkspaceDeclaration| {
            let repo = CwdTenant::unknown_transient("coord timed out");
            let repo_settled = !repo.is_transient();
            let decision = decide_new_session_tenant(
                declaration,
                repo,
                tenant_pin::TenantPin::Pinned(MACHINE_A),
                || Some(MACHINE_A),
                |_| Ok(()),
            );
            new_session_tenant_answer("/w", decision, repo_settled, || Some(MACHINE_A))
        };
        assert_eq!(
            answer(workspace_tenant::WorkspaceDeclaration::Declared {
                tenant: REPO_B,
                source: workspace_tenant::TenantDeclarationSource::Env,
            }),
            NewSessionTenantAnswer {
                tenant: NewSessionTenant::Stated(REPO_B),
                repo_settled: false,
                tier: "declared",
                machine_row: false,
            }
        );
        assert_eq!(
            answer(workspace_tenant::WorkspaceDeclaration::Absent),
            NewSessionTenantAnswer {
                tenant: NewSessionTenant::Stated(MACHINE_A),
                repo_settled: false,
                tier: "live_pin",
                machine_row: true,
            }
        );
    }

    /// `stamp_session_tenant` under each kind of caller decision, on a machine
    /// pinned to A: undecided fills the pin (today's stamp); a decision is
    /// stamped verbatim and a decided "no tenant" is NEVER re-filled with the
    /// pin; an explicit intent tenant wins over everything.
    #[test]
    fn a_decided_tenant_is_stamped_verbatim_and_never_re_filled_with_the_pin() {
        let amb = crate::test_env::isolated_ambient();
        amb.write_active_tenant_id(MACHINE_A);
        let stamp = |intent_tenant: Option<Uuid>, decided: Option<NewSessionTenant>| {
            let mut intent = shell_intent();
            intent.tenant_id = intent_tenant;
            stamp_session_tenant(intent, decided).tenant_id
        };
        assert_eq!(stamp(None, None), Some(MACHINE_A), "undecided → the pin");
        assert_eq!(
            stamp(None, Some(NewSessionTenant::Stated(REPO_B))),
            Some(REPO_B)
        );
        for withheld in [
            NewSessionTenant::Refused,
            NewSessionTenant::Undetermined,
            NewSessionTenant::Unstated,
        ] {
            assert_eq!(stamp(None, Some(withheld)), None, "{withheld:?}");
        }
        for decided in [
            None,
            Some(NewSessionTenant::Stated(REPO_B)),
            Some(NewSessionTenant::Refused),
        ] {
            assert_eq!(
                stamp(Some(THIRD_TENANT_C), decided),
                Some(THIRD_TENANT_C),
                "an explicit spawn tenant wins over {decided:?}"
            );
        }
    }

    /// The resume choice, before and after the probe. Neither decision that
    /// withholds a tenant probes: a standing `Refused` registers a fresh row,
    /// a transient `Undetermined` resumes the persisted row optimistically
    /// without the probe. A row coord says was created under another tenant
    /// than the decided one is re-homed to a fresh row; undecided and matching
    /// rows resume.
    #[test]
    fn the_resume_disposition_re_homes_a_foreign_row_and_never_probes_a_withheld_one() {
        use ResumeDisposition::{RegisterFresh, Resume, ResumeWithoutProbe};
        let fresh = |d: ResumeDisposition| matches!(d, RegisterFresh(_));

        assert_eq!(resume_disposition_before_probe(None), Resume);
        assert_eq!(
            resume_disposition_before_probe(Some(NewSessionTenant::Stated(REPO_B))),
            Resume
        );
        assert_eq!(
            resume_disposition_before_probe(Some(NewSessionTenant::Unstated)),
            Resume
        );
        assert!(fresh(resume_disposition_before_probe(Some(
            NewSessionTenant::Refused
        ))));
        assert!(
            matches!(
                resume_disposition_before_probe(Some(NewSessionTenant::Undetermined)),
                ResumeWithoutProbe(_)
            ),
            "a transient Undetermined resumes the persisted row, never a duplicate"
        );

        let stated_b = Some(NewSessionTenant::Stated(REPO_B));
        assert!(
            fresh(resume_disposition_on_found(stated_b, Some(MACHINE_A))),
            "Found(Some(A)) under Stated(B) re-homes"
        );
        assert_eq!(resume_disposition_on_found(stated_b, Some(REPO_B)), Resume);
        assert_eq!(
            resume_disposition_on_found(stated_b, None),
            Resume,
            "an unobserved row tenant cannot be told apart, so it resumes"
        );
        assert_eq!(
            resume_disposition_on_found(None, Some(MACHINE_A)),
            Resume,
            "undecided keeps today's resume"
        );
        assert_eq!(
            resume_disposition_on_found(Some(NewSessionTenant::Unstated), Some(MACHINE_A)),
            Resume
        );
    }
}
