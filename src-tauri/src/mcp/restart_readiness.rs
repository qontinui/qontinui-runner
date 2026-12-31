//! `GET /restart-readiness` — the one surface that answers *"is it safe to
//! restart this runner?"* (plan
//! `2026-08-29-no-single-answer-to-is-it-safe-to-restart-the-runner`, Phase 1).
//!
//! ## The incident this exists to prevent
//!
//! An operator nearly restarted a runner carrying 23 live agent sessions.
//! They reasoned correctly from the evidence the runner offered:
//! `GET /task-runs/running` returned `[]` (it is a port-filtered *workflow*
//! ledger) and `GET /sessions/history` showed one closed row (it is a
//! DISPLAY-only record of *past* terminal sessions). Both answered their own
//! narrow question truthfully; both read as *idle*. The authoritative count
//! was a nested field inside `/health` → `data.sessionTracking`, under a key
//! that reads like a subsystem-health metric.
//!
//! ## Two disjoint session planes — the crux
//!
//! There is no single number, so this endpoint never emits one (D6):
//!
//! | | `terminal_sessions` | `ai_sessions` |
//! |---|---|---|
//! | Population | `claude` processes in the runner's **inclusive process subtree**, cross-referenced against open `SessionLifecycleStore` records — i.e. terminal-hosted agent sessions ([`crate::session::tracking_health`]) | `SessionManager::active_claude_sessions()` — the AI / task-run plane, keyed by `task_run_id` |
//! | `POST /drain` acts on it | **NO** | yes |
//!
//! The census **explicitly exempts** the AI plane (it subtracts precisely the
//! set `drain()` operates on), so a session counted in `terminal_sessions` is
//! by definition a session a drain will not touch. Measured on `merytshost`
//! 2026-08-29: `liveClaudeTotal: 25` while `/task-runs/running` returned `[]`,
//! so a drain right then would have taken its
//! `"drain: no live AI sessions — fast no-op"` branch and reported
//! `drained_sessions: 0` while 25 live agent sessions carried on.
//!
//! ## Three populations, not one (2026-09-07)
//!
//! The census plane above is itself made of **four disjoint classes**
//! ([`crate::session::tracking_health::TrackingHealthReport`]): terminal-hosted,
//! the AI plane, agent-runtime **headless-exempt** children, and the
//! unclassified residue. This endpoint used to surface their SUM as
//! `terminal_sessions.count` and render it as *"N terminal-hosted agent
//! sessions"*. On a headless box that is false about every one of them:
//! measured here 2026-09-07, `count: 9` with `tracked_open_total: 0`,
//! `sessions: []`, `ai_sessions.count: 0` — nine live agent `claude` processes,
//! every detail array empty, and the one label attached to them describing a
//! plane with no members on that box.
//!
//! So `terminal_sessions.count` now means **terminal-hosted only**;
//! `headless_sessions` is its own plane with its own count and per-process
//! detail; and `live_claude` carries the TOTAL so nothing that read the old
//! number loses it. **The verdict is unchanged** — `safe_to_restart` is still
//! `live_claude_total == 0 && ai_sessions.count == 0`. Splitting a count is a
//! labelling fix; it must never become a safety change. Plan
//! `2026-09-07-restart-readiness-counts-headless-exempt-sessions-as-terminal-hosted`.
//!
//! Note the corollary the detail makes visible: these are **processes**, and one
//! agent session routinely fans out into several nested subagent `claude`
//! children (4 top-level vs 9 processes, same measurement). `root_count` is the
//! honest "how many sessions"; `count` is the honest "how many processes".
//!
//! **Hence D3: this endpoint never emits `drain_required`, and never
//! recommends a drain for the terminal plane.** A verdict that said
//! *"unsafe → drain → now safe"* for that population would manufacture a false
//! safe carrying the runner's own authority — strictly worse than the status
//! quo it replaces.
//!
//! ## Liveness is not activity (2026-09-10)
//!
//! Everything above counts PROCESSES. That answers *"what is running"* and it
//! does not answer *"what is still working"* — and on a headless box the two
//! diverge permanently, because an operator there cannot CLOSE a session. Every
//! session ever opened stays in the process table, so the verdict was
//! permanently `false` and said the same thing whether one session was
//! mid-build or all sixteen had finished hours ago. Measured on `merytshost`
//! 2026-09-10: `live_claude.total: 16`, all terminal-hosted, oldest 11h04m,
//! `hasLiveChildren: false` on every one.
//!
//! `coord.sessions.session_status` is the axis that answers it — coord's own
//! docs call it *"a SECOND, orthogonal axis ALONGSIDE"* liveness — and
//! `/finish-session` has been writing `finished` to it all along. This endpoint
//! now JOINS each terminal-hosted process to the open lifecycle record that
//! claims it and reads that axis in bulk from
//! `GET /coord/sessions/work-status` ([`crate::mcp::session_work_status`]).
//!
//! **The verdict reads `live_claude.blocking`, not `live_claude.total`.** The
//! two differ by exactly `finished_discounted`, and a process is discounted
//! ONLY when its coord row resolved to an explicit `finished`
//! ([`crate::session::tracking_health::blocks_restart`], `false` for nothing
//! else). Absent, unset, unrecognised, ambiguous, non-terminal-hosted and
//! coord-unreachable all still block — so the change moves the verdict in the
//! finished-discounting direction and in no other, and a coord outage
//! reproduces the previous verdict bit-for-bit.
//!
//! ⚠ **Finishing does not terminate anything.** A discounted process is still
//! running, still holds memory, is still in `total`, and a restart still kills
//! it. `safe_to_restart: true` means *"no work worth protecting"*, never
//! *"nothing is running"* — see [`BOUNDARY`], which says so on every response.
//! Plan `2026-09-10-restart-readiness-counts-open-sessions-not-active-ones`.
//!
//! ## Working is not open (2026-09-29)
//!
//! `blocking` still counts every non-`finished` process, because a restart
//! kills an idle session as surely as a working one. But "245 blocking" hides
//! what an operator needs to decide what to finish first. Coord finding
//! `0675c4e4` (merytshost, 2026-09-29) counted 245 live sessions of which
//! Claude Code's own records called 220 `idle` and only 8 had exchanged a
//! message in the last hour — a hand measurement cited here, not something
//! this code measured. `live_claude.by_activity {working, idle, stale, unknown}` splits the
//! same `total` on the ACTIVITY axis ([`crate::session::claude_activity`]):
//! the runner's own pane observation (already taken by the wind-down
//! observer) where it is decisive, else Claude Code's `sessions/<pid>.json`.
//! **Report-only: the verdict does not read it** — an idle session still dies
//! on a restart. Plan
//! `2026-09-29-quiet-is-measured-by-session-existence-and-machine-wide-so-a-24x7-box-never-gets-one`,
//! Phase 6.
//!
//! ## PTY-holder panes are counted, never invisible (2026-10-14)
//!
//! With `terminal.pty_holder` on — the Linux default since plan
//! `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions` Phase 5
//! (opt-in on Windows and macOS) — each new local pane's PTY lives in its own `qontinui-pty-holder` process.
//! That process can leave this runner's subtree (a WMI-spawned holder; every
//! holder adopted after a restart), and the census above walks the subtree, so
//! without more a restart could read "safe" because the sessions became
//! INVISIBLE (the plan's Risk 2). So every pass also takes the HOLDER CENSUS
//! (`crate::terminal::holder_census`, over `qontinui_pty_holder::client::census`
//! — the same classifier the Phase 3 boot sweep uses): one answered handshake
//! per holder, concurrently, under one deadline. Its panes' trees join the
//! live universe as a fifth partition class (`holder_sessions`), and a holder
//! that holds its lock without answering (`unknown`) or speaks no common
//! protocol version (`incompatible`, D15) blocks as a PANE
//! (`live_claude.holder_unresolved_panes`) — counted, never zero. A census that
//! cannot enumerate the pane directory is an UNKNOWN verdict. Like the rest,
//! it is taken fresh on every request.
//!
//! ## Fresh, not cached (D5)
//!
//! The verdict calls [`crate::session::tracking_health::compute`] on demand.
//! It never reads `tracking_health::latest()`: `CHECK_INTERVAL` is **600 s**,
//! so the `/health` cache is routinely minutes stale (measured: `lastCheckAt`
//! advanced exactly once across 19 polls, by 600,024 ms), and for the first
//! 120 s after boot the count fields are *absent from the object entirely* —
//! a consumer's `?? 0` reads that as idle during the highest-risk window there
//! is, because boot-restore is re-opening exactly the sessions a restart would
//! destroy. The background census's age is reported in `census` as
//! **observability only**; the verdict does not depend on it.
//!
//! Computing fresh is reuse, not a second census (D1): it is the same
//! `evaluate` body, over the same handles, keyed on the same
//! `primary_boot_unix_millis`. Nothing here counts anything on its own.
//!
//! ## Database schema health gates the AI plane (2026-09-07)
//!
//! The AI/task-run plane is enriched with `age_s` from `project.task_runs`,
//! and plan `2026-09-07-health-database-reachable-is-a-connect-probe-not-a-
//! schema-probe` names that exact relation as the concrete backing of one of
//! the four independent idle signals `production-and-cost` `runner-lifecycle`
//! requires before an operator-requested restart. `/health`'s
//! `database.reachable` only proves a connect+auth handshake, not that
//! `project.task_runs` (or the rest of the schema the runner needs) actually
//! exists — so a reachable-but-unmigrated database answers every query
//! against it with a continuous error while `reachable: true` gives no hint
//! why, and a caller could misread that error as "zero active sessions"
//! (exactly the `verification-and-evidence` `silent-empty-is-unknown` failure
//! mode this plan exists to close).
//!
//! This endpoint reuses Phase 1's own probe rather than re-deriving it —
//! `crate::mcp_api::{pg_liveness_probe, pg_schema_probe, derive_schema_health}`,
//! widened to `pub(crate)` for exactly this call — fresh on every request, in
//! keeping with D5 above. Whenever the resulting `schema_ok` is **not**
//! `Some(true)` (i.e. `Some(false)` or `None`), the AI plane is reported as
//! `ai_sessions: null` — UNOBTAINABLE, never a count, and never silently `0` —
//! via the SAME `unknowns`/fail-closed path every other unresolved plane
//! already uses, so `safe_to_restart` can never read `true` on an unknown
//! schema. `schema_ok == Some(true)` changes nothing: the AI plane is built
//! exactly as it was before this change.
//!
//! ## Fail closed
//!
//! `safe_to_restart` is `false` on every unknown — an unreadable process
//! table, an unresolvable `SessionManager`/`TerminalManager`/lifecycle store,
//! an uninitialized PID-reuse reference, an unobtainable database schema
//! health signal — with the cause named in `reason` and the affected plane
//! serialized as `null` rather than `0`. This surface is consulted precisely
//! when someone is about to do something destructive.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use serde::Serialize;

use crate::mcp::session_work_status::{self, SessionStatusSource};
use crate::mcp::types::ApiState;
use crate::session::claude_activity::{self, ActivityCounts, LivePid, RecordReading};
use crate::session::session_lifecycle_store::TerminalSessionRecord;
use crate::session::tracking_health::{
    self, HolderPane, HolderPaneState, LiveClaudeProcess, PaneHandoff, TrackingHealthReport,
};
use crate::session::wind_down_observer::{self, ObservedInputs, TerminalObservation};
use qontinui_runner_lib::wind_down::{self, WindDownView};

/// What the subtree cross-reference structurally cannot see. Emitted verbatim
/// on every response so a reader is never invited to infer omniscience from a
/// confident-looking count.
pub const BOUNDARY: &str = "counts `claude` PROCESSES in this runner's inclusive process subtree and in every PTY holder pane's process tree (see `holder_sessions`) — each process, so a nested subagent counts alongside the agent that spawned it (`nestedUnderClaude` marks those, and `root_count` excludes them); a session doing non-`claude` work, or a child that escaped the subtree, is not represented; `cwd` is read from `/proc/<pid>/cwd` and is null on Windows and for any pid whose link could not be resolved; `hasLiveChildren` is a hint that a child process signalling WORK is attached right now (a shell, a nested `claude`, an unreadable image, or any child spawned after the session's first 60 s — a stdio MCP server the session started at boot is infrastructure and does not count), never a verdict that a session is busy or idle, and is null when the snapshot never enumerated that pid — null means UNCOMPUTABLE, never \"no children\"; `sessionStatus` is the coord WORK axis (`coord.sessions.session_status`), read fresh per request from `GET /coord/sessions/work-status` — a session marked `finished` is DISCOUNTED from `blocking` but its `claude` PROCESS IS STILL RUNNING, still holds memory, and will still be killed by a restart, so `finished` means \"no work worth protecting\", NEVER \"not running\"; `sessionStatusSince` is when coord's row entered that `sessionStatus` (coord's `state_started_at`, served as `since`), in unix MILLISECONDS — for `finished` it is coord's finish time, which a later finish moves again ONLY on a coord build carrying plan `2026-10-23-coord-records-a-session-finished-but-not-when-so-a-revival-cannot-be-told-from-a-re-finish` Phase 2 (an older coord moves it only when the status actually changes, so after a re-finish of a row coord still reads `finished` it can lag the runner's `finishedAt`) — and it is null wherever `sessionStatus` is null and wherever coord served no `since`, null meaning UNKNOWN, never \"now\"; it is coord's time BESIDE the runner's own `finishedAt` marker, never a replacement for it; every other status, an unreadable coord, an absent row, an unset axis, an unrecognised value, an ambiguous process->session mapping and every non-terminal-hosted process all count as BLOCKING; a NESTED subagent `claude` is never discounted by its ancestor's declaration (nobody declared IT finished), and a live `claude` whose own lifecycle record has no live terminal at all is invisible to this join and is attributed to whichever live terminal's subtree contains it, or to none; `terminal_sessions.dead_open` names every open lifecycle row with no live `claude` (`terminal_live` says whether something still carries its terminal) — a runner restart can leave such rows open, and an absent `dead_open` means it could not be determined, never that there are none; `windDown` (on each top-level terminal-hosted process) and `windDownCandidates` are a wind-down eligibility report — whether a session is still working is decided by Claude Code's own `sessions/<pid>.json` status (only `idle` can close; `busy`, `waiting`, `shell` and an absent or unreadable record are `record_busy` / `record_waiting` / `record_shell` / `record_unknown`), the screen only VETOES a close on an unsent draft, an open dialog or no prompt (`prompt_not_ready`), and the grace runs from the transcript's last message (`transcript_age_unknown` when it cannot be read); `windDown.idleEvidence` names which clause of the screen's turn-complete heuristic made the grid read busy (`indicator:<constant>`, `glyph:<char>`, `no_prompt`, `cursor_above_prompt`, `generation_moved`) whenever it does, beside whatever `reason` decided, and is null for an idle or unobservable grid; it is a matched constant, never screen text, and never a `reason` — but any value except `generation_moved` also holds the drain arm's own attempt, which types `/exit` only past that same heuristic; THIS ENDPOINT closes nothing, but the drain arm of the wind-down executor acts on the same verdict WHILE COORD HOLDS THIS DEVICE DRAINED — it presents no close authority, so a live `claude` refuses it (`no_close_authority`); the tab of a finished session is closed by another rule, on facts of its own and with NO drain at all, and nothing in `windDown` says when: `GET /sessions/closing` lists every finished session that is still open and what holds it; `windDown` and `windDownCandidates` are computed whether or not the runner is drained, and the drain arm's own gates (the drain, a wall-clock-jump quarantine, a per-tick close budget, that refusal, and the screen heuristic `windDown.idleEvidence` reports) are NOT reflected in `eligibility`, so `eligible` is a candidacy and never a prediction; `windDown.custody` is on every session that reported finished and on no other: what the last pass over the finished sessions found in that session's OWN worktrees, never a probe made by this request — `clean`, `dirty` (files or commits exist only on this computer) or `unknown` (a worktree could not be read, or nobody has judged them since the session finished), the last two with reason `own_unsaved_work`, and `judgedAt` is when that pass ended, null when none has since the runner started — absent means \"not finished\", never \"clean\"; and an `eligible` session's `since` is the latest of its transcript's last message, its last sideband report, its `finished` declaration, the last time THIS PROCESS saw its screen change (or first observed it, so a full grace always passes after a runner start) and the last input written to its PTY; `live_claude.by_activity` classifies the same `total` processes as working / idle / stale / unknown from the pane observation where decisive, else Claude Code's internal `sessions/<pid>.json` record (a `busy`/`shell` status is `working` only with a transcript message in the last 30 min, else `stale`) — it is REPORT-ONLY, the verdict never reads it, an `idle` session still dies on a restart, and a missing, unparseable, ambiguous or unrecognised record is `unknown`, never `idle`; `holder_sessions` adds what the PTY-holder census sees — a pane's `claude` is counted even when its holder has left this runner's subtree, a holder that holds its lock but does not answer within the census deadline is `unknown` and one with no common protocol version is `incompatible`, and each such PANE blocks a restart whatever processes it shows (`live_claude.holder_unresolved_panes`); `safe_to_restart` (unchanged) does NOT treat a holder pane as surviving a restart — the ONE exception is a HANDOFF restart (a graceful close that DETACHES holder panes instead of killing them), reported separately as `safe_with_handoff`: each pane's `handoff` is `survivable` only for a live, answering holder whose `protection` was OBSERVED as `protected` (Linux: its own `qontinui-pty-holder-*.scope` or no systemd unit; Windows and macOS: by spawn-route construction), `killed` with `handoffReason` `unprotected_cgroup` for a holder inside a systemd unit cgroup and `holder_dead` for a dead holder's still-running child, `unknown` (`unresolved_holder` / `protection_unknown`) whenever nothing proves it, and an unknown is NEVER counted survivable; `safe_with_handoff` is `true` when `safe_to_restart` is, or when every holder pane is survivable (or has no process), `terminal_sessions.killed_by_handoff_blocking` (the in-process panes' `claude`s whose session is not `finished` — discounted exactly as `blocking` discounts; `terminal_sessions.killed_by_handoff` is the full count of in-process `claude`s, which no handoff can keep) is 0, and the headless, AI and unclassified planes are empty and no process is `live_claude.undecided` — `null` whenever the verdict is UNKNOWN; it describes a handoff restart ONLY: an ordinary restart, a crash, or a supervisor kill still takes every pane down, and a handed-off pane is kept only if the next build adopts it; a `claude` is a process whose image is `claude` OR one Claude Code's session registry (`sessions/<pid>.json`) names, whatever its image, so an npm-installed `claude` (`node … cli.js`) counts — and a process whose image could be one (`node`, `nodejs`, `bun`, or unreadable) that the registry could not settle is `live_claude.undecided`: counted in `total` and `blocking`, in no plane, and never read as absent; an npm-installed `claude` NESTED under a native `claude` is not looked up in the registry (that skip spares an environment read for every `npx` server under every native `claude`), so it is not counted as a process of its own — its native ancestor is, and still blocks a restart unless its session is `finished`; `unattendedGateHeld` counts unattended spawns waiting inside the unattended spawn gate right now, held for load or for their pace slot (nothing waits there for coord's drain: every site reads the drain before the gate, and work coord already dispatched runs through a drain that arms while it waits) — work waiting to spawn (a continuation already holds its coord claim and often a worktree) that is not a session yet and so appears in no plane above — and blocks a restart while it is above 0, making `safe_with_handoff` false too (a handoff restart drops it as well)";

/// `drain.covers` — the constant, honest scope of `POST /drain`.
///
/// Unchanged by the PTY-holder census (plan 2026-09-12 Phase 5): a pane whose
/// PTY lives in an out-of-process holder is still a terminal-plane pane, and
/// `POST /drain` acts on neither — `terminal_sessions` and `holder_sessions`
/// both carry `drain_covers_these: false`.
pub const DRAIN_COVERS: &str = "ai_sessions only";

/// How many recent task runs to pull when resolving AI-plane `age_s`. One
/// lightweight, deliberately **un**-port-filtered query (the port filter is
/// what made `/task-runs/running` return `[]` during the incident).
const TASK_RUN_AGE_LOOKUP_LIMIT: u32 = 500;

// ---------------------------------------------------------------------------
// Response shape
// ---------------------------------------------------------------------------

/// One live session in either plane.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionEntry {
    pub id: String,
    /// Seconds since this session started, or `null` where no creation
    /// timestamp is reachable. NEVER a fabricated value: `ClaudeSession` has
    /// no creation field at all (only `last_activity_tracker()`, which mutates
    /// on activity and is not a start time), so an AI-plane entry whose
    /// `task_runs` join misses is honestly unknown.
    pub age_s: Option<i64>,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The pane's conversation label, `<name> · <id8>` (plan
    /// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`,
    /// Phase 4), composed by `session::pane_label`. Terminal plane only; `None`
    /// on the AI plane, which shares this struct.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_label: Option<String>,
    /// The pane's OSC-0/2 current-activity title, when its child emitted one.
    /// Never the identity: that is `id` / `conversation_label`. Terminal plane
    /// only; `None` on the AI plane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_title: Option<String>,
    /// What backs this session's pane, when its terminal is open here and
    /// recorded one (plan
    /// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
    /// D7): `holder: false` with the machine-readable reason for an
    /// in-process pane. Absent = no open local pane (or a remote mirror),
    /// never "holder-backed".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<crate::terminal::daemon_pane_io::HolderState>,
}

/// An open lifecycle row with no live `claude`: one
/// [`TrackingHealthReport::tracked_dead`] record.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DeadOpenRow {
    /// The Claude session id.
    pub id: String,
    /// A live terminal (a bare shell whose `claude` exited), a pane being built
    /// or adopted, a PTY holder not proven dead, or a SessionManager session
    /// still carries the row's `terminal_id`. `false` is the shape a killed session can leave behind.
    pub terminal_live: bool,
}

/// The terminal-hosted agent-session plane — the population in the incident.
///
/// ⚠ **`count` changed meaning on 2026-09-07.** It was `live_claude_total`, the
/// sum of every live `claude` in the subtree including the headless-exempt
/// ones; it is now **terminal-hosted only**. The old number lives on, unchanged,
/// as [`LiveClaudeTotals::total`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TerminalPlane {
    /// Live `claude` PROCESSES claimed by a live tracked terminal. Not
    /// sessions: see `root_count`.
    pub count: usize,
    /// Of `count`, the processes that count as WORK IN FLIGHT — i.e. every one
    /// whose coord work axis is not an explicit `finished`. **This is the
    /// number the verdict reads for this plane.**
    pub blocking_count: usize,
    /// Of `count`, the processes DISCOUNTED because their coord session row
    /// reads `finished`. Reported beside `blocking_count` and never instead of
    /// it (D6): an operator must be able to see what was discounted.
    ///
    /// ⚠ These processes are **still running**. Finishing is metadata; it does
    /// not terminate anything. See [`BOUNDARY`].
    pub finished_count: usize,
    /// Of `count`, the processes that are NOT nested subagents — the closest
    /// honest analogue of "how many terminal-hosted sessions".
    pub root_count: usize,
    /// **Always `false`.** `drain()` operates on `active_claude_sessions()`,
    /// a set the census explicitly exempts. See D3. That holds whether a
    /// pane's PTY is in-process or held by an out-of-process holder
    /// (`terminal.pty_holder`): a holder-held pane a live tracked terminal
    /// claims is counted HERE, and the drain no-ops on it all the same.
    pub drain_covers_these: bool,
    /// Open `SessionLifecycleStore` records at compute time.
    pub tracked_open_total: usize,
    /// Live `claude` processes NOTHING accounts for — no live terminal, no AI
    /// session, no headless registration. These would be dropped silently by a
    /// restart and are absent from `sessions` below; `unclassified_processes`
    /// now names them instead of leaving only a count.
    pub live_untracked_count: usize,
    /// Open records whose terminal is gone / whose subtree has no live
    /// `claude`. Reported for observability; does NOT affect the verdict.
    pub tracked_dead_count: usize,
    /// The records `tracked_dead_count` counts, each with whether something
    /// still carries its terminal (plan
    /// `2026-12-31-sweep-unfinished-skips-sessions-a-runner-restart-killed-because-their-row-still-reads-open`).
    /// A runner restart can leave such a row `open` until its page is opened, so
    /// `open` alone never proves a session is running. ABSENT when it could not
    /// be determined, never `[]`: read an absent field as "every open row may be
    /// live". Observability only; the verdict never reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dead_open: Option<Vec<DeadOpenRow>>,
    /// Max over the non-`null` `age_s` in `sessions`, or `null`.
    pub oldest_session_age_s: Option<i64>,
    /// The live tracked sessions (open records minus the tracked-dead ones).
    pub sessions: Vec<SessionEntry>,
    /// Per-process detail for the terminal-hosted plane: pid, age, cwd,
    /// children hint. Complements `sessions`, which is record-shaped.
    pub processes: Vec<LiveClaudeProcess>,
    /// Per-process detail for `live_untracked_count`. Previously a count with
    /// no names at all — on a headless box that is the whole of what an
    /// operator could learn about a session a restart would silently destroy.
    pub unclassified_processes: Vec<LiveClaudeProcess>,
    /// Of `count`, the processes in no PTY holder pane's tree — IN-PROCESS
    /// panes, whose PTY dies with the runner, so even a handoff restart kills
    /// them (plan `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
    /// D6). Every such process counts, nested and `finished` ones included.
    /// A holder-held pane a live terminal claims is NOT here: its fate is its
    /// pane's `handoff` in `holder_sessions.panes`.
    pub killed_by_handoff: usize,
    /// Of `killed_by_handoff`, the ones that BLOCK — their session is not
    /// `finished`, discounted exactly as `blocking_count` discounts. This, not
    /// the full count, is what `safe_with_handoff` gates on: a finished
    /// session's `claude` dies on a handoff restart too, but it has no work
    /// worth protecting, the same reading `safe_to_restart` makes.
    pub killed_by_handoff_blocking: usize,
}

/// The **headless-exempt** plane: `claude` children the agent runtime owns
/// directly (`register_headless_claude_pid` — direct tokio children, no PTY, no
/// `capture_hint`).
///
/// This plane had no field at all before 2026-09-07: its members were counted
/// inside `terminal_sessions.count` and described as terminal-hosted, which
/// they are not. On a headless box (no display, no terminal panes, no lifecycle
/// records) it is typically the ONLY non-empty plane, and
/// `GET /restart-readiness` is the only window onto it — hence the per-process
/// detail rather than a bare number.
///
/// `drain_covers_these` is **`false`**, exactly as for the terminal plane:
/// `POST /drain` acts on `active_claude_sessions()` only ([`DRAIN_COVERS`]), so
/// D3 holds here too — nothing about this plane may be read as "drain, then
/// restart".
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HeadlessPlane {
    /// Live headless `claude` PROCESSES. Not sessions: see `root_count`.
    pub count: usize,
    /// Of `count`, the processes whose parent is not itself a counted
    /// `claude` — i.e. top-level agent sessions rather than their nested
    /// subagents. Measured here 2026-09-07: `count: 9`, `root_count: 4`.
    pub root_count: usize,
    /// **Always `false`** — see D3 and [`DRAIN_COVERS`].
    pub drain_covers_these: bool,
    /// Max over the non-`null` `age_s` in `processes`, or `null`.
    pub oldest_age_s: Option<i64>,
    /// pid, parent, age, cwd (the agent worktree), and the children hint.
    pub processes: Vec<LiveClaudeProcess>,
}

/// The **PTY-holder** plane (plan
/// `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
/// Phase 5, D9): what the fresh holder census found, and the live `claude`
/// in holder panes that no live tracked terminal claims.
///
/// A holder pane's process tree can leave the runner's subtree (a holder spawned
/// through WMI; every holder adopted after a restart), so without this plane a
/// restart could read "safe" because those sessions became INVISIBLE (Risk 2).
///
/// **Both of its counts block a restart.** `blocking_count` (processes) feeds
/// `live_claude.blocking`; `unresolved_panes` — a holder that holds its lock
/// but does not answer (`unknown`), or that speaks no common protocol version
/// (`incompatible`, D15) — feeds `live_claude.holder_unresolved_panes` and
/// blocks as a PANE, because nothing this runner can drive proves what it is
/// running. A LIVE holder pane whose tree holds no `claude` (a plain shell)
/// does not block, exactly as an in-process shell pane does not: this endpoint
/// counts agent sessions, and a shell carries none. `safe_to_restart` does not
/// treat a holder pane as surviving a restart: a plain restart, crash or kill
/// takes it down, so that verdict stays fail-closed.
///
/// **The handoff exception** (plan
/// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
/// D6): a HANDOFF restart detaches holder panes instead of killing them. What
/// it would keep is reported per pane (`HolderPane::handoff`) and summed in
/// `survivable_by_handoff` / `killed_by_handoff` / `unknown`, feeding the
/// separate top-level `safe_with_handoff`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HolderPlane {
    /// Live `claude` PROCESSES in holder panes and claimed by no live tracked
    /// terminal (one that IS claimed is in `terminal_sessions`).
    pub count: usize,
    /// Of `count`, the ones that block (every one; no work axis reaches them).
    pub blocking_count: usize,
    /// Of `count`, the top-level (non-nested) processes.
    pub root_count: usize,
    /// **Always `false`** — see D3 and [`DRAIN_COVERS`].
    pub drain_covers_these: bool,
    /// Every pane the census found, in every state.
    pub panes_total: usize,
    pub live_panes: usize,
    pub unknown_panes: usize,
    pub incompatible_panes: usize,
    /// Panes whose holder is dead (lock free). A still-running recorded child
    /// of one is counted in `count` if it is a `claude`; the pane itself does
    /// not block.
    pub dead_panes: usize,
    /// `unknown_panes + incompatible_panes`. **Each blocks a restart.**
    pub unresolved_panes: usize,
    /// Of `panes_total`, the panes whose `handoff` is `survivable`: a live,
    /// answering holder with OBSERVED protection, which a handoff restart
    /// detaches and leaves running (D6).
    pub survivable_by_handoff: usize,
    /// Of `panes_total`, the panes whose `handoff` is `killed` — an
    /// `unprotected_cgroup` holder, or a dead holder's still-running child.
    pub killed_by_handoff: usize,
    /// Of `panes_total`, the panes whose `handoff` is `unknown` — an
    /// unresolved holder, or a live one whose protection could not be
    /// observed. **Never counted survivable.** Not to be confused with
    /// `unknown_panes`, the census STATE count (which is a subset of this).
    pub unknown: usize,
    /// Per-pane detail: state, holder and child pid, build, versions, why,
    /// and the pane's `protection` / `handoff` / `handoffReason`.
    pub panes: Vec<HolderPane>,
    /// pid, age, cwd and the children hint for `count`.
    pub processes: Vec<LiveClaudeProcess>,
    /// The census could not enumerate the pane directory. Non-null forces an
    /// UNKNOWN verdict: an unreadable census is never an empty one.
    pub census_error: Option<String>,
}

/// The live-`claude` census total and its five-way split — emitted so that
/// splitting `terminal_sessions.count` regresses no consumer: `total` is the
/// exact number that field carried before 2026-09-07, and it is what
/// `safe_to_restart` reads.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LiveClaudeTotals {
    /// Every live `claude` process in the runner's inclusive subtree, PLUS
    /// every one in a PTY holder pane's tree (plan 2026-09-12 Phase 5) — the
    /// sum of the five process classes. Unresolved holder PANES are not in
    /// it: see `holder_unresolved_panes`.
    pub total: usize,
    pub terminal_hosted: usize,
    /// Held by a PTY holder pane and claimed by no live tracked terminal.
    pub holder_hosted: usize,
    pub ai_plane: usize,
    pub headless_exempt: usize,
    /// Holder panes this runner cannot drive — `unknown` (lock held, no
    /// answer) plus `incompatible` (no common protocol version). PANES, not
    /// processes, and therefore NOT part of `total` or `blocking`: the verdict
    /// reads this beside `blocking`, and any non-zero value is unsafe.
    pub holder_unresolved_panes: usize,
    /// Claimed by nothing. Blocks a restart like any other live process —
    /// fail-closed: what the runner cannot explain, it does not wave through.
    pub unclassified: usize,
    /// Processes that may be a live `claude` and may not: an image that could
    /// be a JS-runtime Claude Code (an npm install runs as `node … cli.js`)
    /// which Claude Code's session registry could not settle (plan
    /// `2026-11-05-npm-installed-claude-is-invisible-to-the-image-only-liveness-checks-outside-the-pane-probe`).
    /// In `total` and in `blocking`, in no class, and **any non-zero value is
    /// unsafe on its own** — an undecided process is never read as absent.
    pub undecided: usize,
    /// Live processes counted as WORK IN FLIGHT: `total - finished_discounted`.
    /// **This is what `safe_to_restart` reads**, in place of `total`.
    pub blocking: usize,
    /// Live processes whose coord session row reads `finished`, and which are
    /// therefore discounted from `blocking`. **Only these are ever
    /// discounted** — an absent, unreadable, unset, unrecognised or ambiguous
    /// status blocks, so this number can never be inflated by a coord outage.
    ///
    /// ⚠ Discounted is not gone: the processes are still live, still in
    /// `total`, still named in `terminal_sessions.processes`, and a restart
    /// still kills them.
    pub finished_discounted: usize,
    /// The ACTIVITY axis over the same `total` processes: how many are
    /// `working` right now, sitting `idle` at a turn boundary or a prompt,
    /// `stale` (Claude Code says `busy`/`shell` but nothing has moved for 30
    /// min), or `unknown`. `working + idle + stale + unknown == total` always:
    /// a process that cannot be classified is `unknown`, never `idle`.
    ///
    /// ⚠ **REPORT-ONLY — the verdict never reads it.** An idle session still
    /// dies on a restart. This exists so an operator can see how many of the
    /// open sessions are actually working and decide what to finish first; see
    /// [`crate::session::claude_activity`] for the evidence and its precedence.
    pub by_activity: ActivityCounts,
}

/// Everything `live_claude.by_activity` reads beyond the census pass itself.
/// The default is "no evidence at all", which classifies every process
/// `unknown` — the honest answer when nothing was observed.
#[derive(Debug, Clone, Default)]
pub struct ActivityEvidence {
    /// pid → the pane observation of the top-level terminal-hosted `claude`
    /// the runner spawned in it. Built by [`pane_observations_by_pid`].
    pub pane_by_pid: HashMap<u32, TerminalObservation>,
    /// pid → Claude Code's own `sessions/<pid>.json` reading. A pid absent
    /// from this map was not read, and classifies like a missing record.
    pub records: HashMap<u32, RecordReading>,
    pub now_ms: i64,
}

/// The AI / task-run plane — `SessionManager::active_claude_sessions()`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AiPlane {
    pub count: usize,
    /// `true` — this is the only plane `POST /drain` acts on.
    pub drain_covers_these: bool,
    /// Subset holding an isolated `worktree()`. A drain writes
    /// `refs/wip/<agent_session_id>` only for these; a session in the shared
    /// cwd is deliberately skipped so a shared checkout is not polluted.
    pub wip_capture_eligible: usize,
    pub oldest_session_age_s: Option<i64>,
    pub sessions: Vec<SessionEntry>,
    /// The census's view of this plane: the live `claude` PROCESSES whose
    /// subtree an AI-plane root claims, with pid/age/cwd/children-hint.
    ///
    /// `sessions` is keyed by `task_run_id` from `SessionManager` and answers
    /// "which runs are open"; this answers "which processes are on the box".
    /// They are different questions and can legitimately differ in length —
    /// one run can own several `claude` processes, and a run whose process has
    /// exited leaves a session entry with no process here.
    pub processes: Vec<LiveClaudeProcess>,
}

/// Drain state, reported — never performed. A drain is TERMINAL (`DRAINING`
/// is never reset), so triggering one on an operator's behalf would silently
/// end the runner's useful life.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DrainInfo {
    pub already_drained: bool,
    pub is_draining: bool,
    /// `true` when `ai_sessions.count == 0` (or a drain already completed) —
    /// i.e. calling `POST /drain` right now would change nothing.
    pub would_be_noop: bool,
    /// Always [`DRAIN_COVERS`].
    pub covers: &'static str,
    pub call: String,
    /// Coord's DEVICE drain as this runner reads it (plan
    /// `2026-09-13-drained-runner-never-reaches-idle`, Phase 3) — a different
    /// lever from the local `is_draining` above: coord's drain is reversible
    /// and expiring, and defers this runner's AUTONOMOUS spawns; the local
    /// `POST /drain` is terminal and acts on the AI-session plane. The two are
    /// reported side by side and never merged.
    #[serde(rename = "coordDrain")]
    pub coord_drain: crate::coord_drain_state::CoordDrainSnapshot,
}

/// Age/health of the BACKGROUND `tracking_health` task.
///
/// ⚠ **Observability only.** This endpoint computes its own fresh pass; none
/// of these fields feeds `safe_to_restart` (D5).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CensusInfo {
    /// `checked_at_ms` of the cached report `/health` serves, or `null` before
    /// the first background pass completes.
    pub background_last_check_at: Option<i64>,
    pub background_age_s: Option<i64>,
    pub check_interval_s: u64,
    /// `false` when `background_age_s > 2 * check_interval_s`; `null` while no
    /// background pass has completed (the task's 120 s initial delay may
    /// simply not have elapsed — unknown, not healthy).
    pub periodic_task_healthy: Option<bool>,
}

/// The `GET /restart-readiness` body.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RestartReadiness {
    pub safe_to_restart: bool,
    pub reason: String,
    /// `null` when the plane could not be determined — never `0`.
    pub terminal_sessions: Option<TerminalPlane>,
    /// The agent-runtime headless plane. `null` when it could not be
    /// determined — never `0`. Resolves from the SAME `tracking_health` pass
    /// as `terminal_sessions`, so the two are `Some`/`None` together.
    pub headless_sessions: Option<HeadlessPlane>,
    /// The PTY-holder plane (plan 2026-09-12 Phase 5). `null` when it could
    /// not be determined — never `0`. Resolves from the same pass as
    /// `terminal_sessions`.
    pub holder_sessions: Option<HolderPlane>,
    /// `null` when the plane could not be determined — never `0`.
    pub ai_sessions: Option<AiPlane>,
    /// The census total and its split. `null` on the same unknown as the
    /// terminal plane. `total` is the pre-2026-09-07
    /// `terminal_sessions.count`.
    pub live_claude: Option<LiveClaudeTotals>,
    pub drain: DrainInfo,
    pub census: CensusInfo,
    /// WHERE the work-axis evidence came from, and whether it was there at
    /// all. `degraded: true` means the coord read failed and **every** live
    /// process is counted as blocking — the pre-work-axis verdict — rather
    /// than "coord said nothing is finished". The two are indistinguishable
    /// from the counts alone, which is why this block exists.
    pub session_status_source: SessionStatusSource,
    /// How many top-level terminal-hosted processes are wind-down `eligible`
    /// right now — the count of `windDown.eligibility == "eligible"` across
    /// `terminal_sessions.processes` (plan
    /// `2026-09-13-drained-runner-never-reaches-idle`).
    ///
    /// ⚠ **NOT a dry run**, and this is the WIRE contract, so an external
    /// consumer reads it here. THIS ENDPOINT closes nothing and the count is
    /// computed whether or not the runner is drained — but the drain arm of the
    /// wind-down executor acts on the same verdict while the device IS drained.
    /// It is a count of CANDIDATES, not a prediction: that arm applies further
    /// gates of its own (a wall-clock-jump quarantine, a per-tick budget, a
    /// re-check immediately before each close, and the refusal of a live
    /// `claude`, for which it presents no close authority). The tab of a
    /// finished session closes by another rule (`crate::session::closing`).
    /// `null` when the terminal plane could not be determined — never `0`.
    #[serde(rename = "windDownCandidates")]
    pub wind_down_candidates: Option<usize>,
    /// Unattended spawns waiting inside the unattended spawn gate right now
    /// (plan `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`,
    /// Phase 2): held for load or for their pace slot — never for coord's drain,
    /// which every site reads before the gate and which dispatched work runs
    /// through.
    /// Each is work waiting to spawn (a continuation already holds its coord
    /// claim and often a worktree) that is not a session yet, so no plane above
    /// counts it, and a restart drops it before it spawns. Blocks the verdict
    /// while above 0 ([`fold_unattended_gate`]).
    #[serde(rename = "unattendedGateHeld")]
    pub unattended_gate_held: usize,
    /// Whether a HANDOFF restart (holder panes detached, not killed) would
    /// lose no work worth protecting (plan
    /// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
    /// D6). `true` when `safe_to_restart` is (a handoff kills a subset of what
    /// a plain restart kills), or when every holder pane is `survivable` (or
    /// has no process), no in-process terminal pane runs a `claude`, no holder
    /// pane is unresolved, and the headless, AI and unclassified planes are
    /// empty. `null` whenever any input is unknown — never a default.
    /// [`fold_unattended_gate`] also turns a `true` into `false` while any
    /// spawn is held in the unattended gate (a handoff restart drops it too).
    /// `safe_to_restart` itself is unchanged. See [`safe_with_handoff`].
    pub safe_with_handoff: Option<bool>,
    /// The open LOCAL panes that would not survive a runner upgrade, with the
    /// machine-readable reason for each (plan
    /// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
    /// D7). REPORT-ONLY: the verdict above does not read it (a fallback pane's
    /// `claude` is already counted in `terminal_sessions`). `null` when the
    /// terminal registry could not be read — never an empty block.
    pub not_upgrade_safe_panes: Option<NotUpgradeSafePanes>,
    pub boundary: &'static str,
}

/// `not_upgrade_safe_panes`: every open local pane whose
/// [`HolderState`](crate::terminal::daemon_pane_io::HolderState) is not
/// upgrade-safe.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NotUpgradeSafePanes {
    /// Panes not upgrade-safe, for any reason.
    pub count: usize,
    /// Of `count`, the panes with NO holder (`holder: false`): in-process
    /// PTYs, by configuration or by fallback.
    pub non_holder_count: usize,
    /// `count` split by reason token (`holder_disabled`,
    /// `holder_spawn_failed`, `unprotected_cgroup`, `cgroup_unknown`).
    pub by_reason: std::collections::BTreeMap<&'static str, usize>,
    /// Per pane, ordered by terminal id.
    pub panes: Vec<NotUpgradeSafePane>,
}

/// One pane in [`NotUpgradeSafePanes`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NotUpgradeSafePane {
    pub terminal_id: String,
    pub holder: bool,
    pub reason: crate::terminal::daemon_pane_io::NotUpgradeSafe,
}

/// Build [`NotUpgradeSafePanes`] from the registry's holder states, and stamp
/// each terminal-plane session whose terminal is open here with its pane's
/// state. PURE over its inputs. `Err` (an unreadable registry) leaves the
/// sessions unstamped and the block `null`.
pub fn attach_holder_states(
    verdict: &mut RestartReadiness,
    states: Result<
        &std::collections::HashMap<String, Option<crate::terminal::daemon_pane_io::HolderState>>,
        &str,
    >,
) {
    let Ok(states) = states else {
        verdict.not_upgrade_safe_panes = None;
        return;
    };
    if let Some(t) = verdict.terminal_sessions.as_mut() {
        for entry in &mut t.sessions {
            entry.holder = entry
                .terminal_id
                .as_ref()
                .and_then(|id| states.get(id))
                .cloned()
                .flatten();
        }
    }
    let mut panes: Vec<NotUpgradeSafePane> = states
        .iter()
        .filter_map(|(id, st)| {
            let st = st.as_ref()?;
            Some(NotUpgradeSafePane {
                terminal_id: id.clone(),
                holder: st.holder,
                reason: st.not_upgrade_safe.clone()?,
            })
        })
        .collect();
    panes.sort_by(|a, b| a.terminal_id.cmp(&b.terminal_id));
    let mut by_reason = std::collections::BTreeMap::new();
    for p in &panes {
        *by_reason.entry(p.reason.as_str()).or_insert(0) += 1;
    }
    verdict.not_upgrade_safe_panes = Some(NotUpgradeSafePanes {
        count: panes.len(),
        non_holder_count: panes.iter().filter(|p| !p.holder).count(),
        by_reason,
        panes,
    });
}

// ---------------------------------------------------------------------------
// Pure shaping + verdict
// ---------------------------------------------------------------------------

fn age_s_from(started_ms: i64, now_ms: i64) -> Option<i64> {
    if started_ms <= 0 {
        return None;
    }
    let secs = (now_ms - started_ms) / 1000;
    // A record stamped in the future is a clock artifact, not an age.
    if secs < 0 {
        None
    } else {
        Some(secs)
    }
}

fn oldest(sessions: &[SessionEntry]) -> Option<i64> {
    sessions.iter().filter_map(|s| s.age_s).max()
}

/// Max over the non-`null` `age_s` of a live-process list.
fn oldest_process(procs: &[LiveClaudeProcess]) -> Option<i64> {
    procs.iter().filter_map(|p| p.age_s).max()
}

/// Shape the terminal plane from one [`tracking_health`] pass.
///
/// `sessions` is the open records MINUS the pass's `tracked_dead` set (a stale
/// row masquerading as a restorable session is not live work).
///
/// ⚠ `count` is the pass's **`terminal_hosted`** class, not `live_claude_total`.
/// Before 2026-09-07 it was the total, which meant a box whose every live
/// `claude` was headless-exempt reported them all here and the reason string
/// called them terminal-hosted. The total is emitted separately by
/// [`live_claude_totals_from`]; the verdict reads that, so the change is
/// labelling only.
///
/// `activity_by_terminal` is `TerminalManager::activity_titles` (terminal id →
/// OSC activity title); it only labels entries and never changes a count.
pub fn terminal_plane_from(
    report: &TrackingHealthReport,
    open_records: &[TerminalSessionRecord],
    activity_by_terminal: &HashMap<String, String>,
    now_ms: i64,
) -> TerminalPlane {
    let dead: std::collections::HashSet<&str> = report
        .tracked_dead
        .iter()
        .map(|d| d.claude_session_id.as_str())
        .collect();

    let sessions: Vec<SessionEntry> = open_records
        .iter()
        .filter(|r| !dead.contains(r.claude_session_id.as_str()))
        .map(|r| SessionEntry {
            id: r.claude_session_id.clone(),
            age_s: age_s_from(r.opened_at, now_ms),
            state: r.state.clone(),
            terminal_id: Some(r.terminal_id.clone()),
            title: r.title.clone(),
            conversation_label: Some(
                crate::session::pane_label::identity_of_record(Some(r)).conversation_label,
            ),
            activity_title: crate::session::pane_label::clean_activity_title(
                activity_by_terminal.get(&r.terminal_id).map(String::as_str),
            ),
            holder: None,
        })
        .collect();

    TerminalPlane {
        count: report.terminal_hosted.len(),
        root_count: TrackingHealthReport::root_count(&report.terminal_hosted),
        blocking_count: TrackingHealthReport::blocking_count(&report.terminal_hosted),
        finished_count: TrackingHealthReport::finished_count(&report.terminal_hosted),
        // D3: never true. `drain()` acts on a set this census subtracts.
        drain_covers_these: false,
        tracked_open_total: report.tracked_open_total,
        live_untracked_count: report.live_untracked.len(),
        tracked_dead_count: report.tracked_dead.len(),
        // `attach_dead_open` fills it: this pass has no terminal registry.
        dead_open: None,
        oldest_session_age_s: oldest(&sessions),
        sessions,
        processes: report.terminal_hosted.clone(),
        unclassified_processes: report.live_untracked.clone(),
        killed_by_handoff: in_process_count(report, false),
        killed_by_handoff_blocking: in_process_count(report, true),
    }
}

/// Name the pass's tracked-dead records in `plane.dead_open`. `live_ids` is
/// every terminal id something still carries, read AFTER the pass; `None` (it
/// could not be read) leaves the field absent, because a row reported with no
/// terminal is one a reader may resume. A holder pane the pass saw alive, or
/// running a `claude`, carries its id too, adopted or not; a holder census that
/// failed leaves the field absent as well.
pub fn attach_dead_open(
    plane: &mut TerminalPlane,
    report: &TrackingHealthReport,
    live_ids: Option<&std::collections::HashSet<String>>,
) {
    let held: std::collections::HashSet<&str> = report
        .holder_panes
        .iter()
        .filter(|p| {
            p.state != crate::session::tracking_health::HolderPaneState::Dead
                || !p.claude_pids.is_empty()
        })
        .map(|p| p.pane_id.as_str())
        .collect();
    let live_ids = live_ids.filter(|_| report.holder_census_error.is_none());
    plane.dead_open = live_ids.map(|live| {
        report
            .tracked_dead
            .iter()
            .map(|d| DeadOpenRow {
                id: d.claude_session_id.clone(),
                terminal_live: live.contains(&d.terminal_id)
                    || held.contains(d.terminal_id.as_str()),
            })
            .collect()
    });
}

/// Terminal-hosted `claude` processes found in NO holder pane's tree: their
/// PTY is in-process and dies with the runner. A pane whose holder has no
/// observable pid lists no `claude_pids`, so its processes land here — the
/// fail-closed direction (`killed`), and that pane is unresolved anyway.
///
/// `blocking_only` counts just the processes that block a restart (not
/// `finished`) — the subset `safe_with_handoff` gates on.
fn in_process_count(report: &TrackingHealthReport, blocking_only: bool) -> usize {
    let held: std::collections::HashSet<u32> = report
        .holder_panes
        .iter()
        .flat_map(|p| p.claude_pids.iter().copied())
        .collect();
    report
        .terminal_hosted
        .iter()
        .filter(|p| !held.contains(&p.pid))
        .filter(|p| !blocking_only || p.blocks_restart)
        .count()
}

/// Shape the headless-exempt plane from the SAME pass — no second census.
pub fn headless_plane_from(report: &TrackingHealthReport) -> HeadlessPlane {
    HeadlessPlane {
        count: report.headless_exempt.len(),
        root_count: TrackingHealthReport::root_count(&report.headless_exempt),
        // D3 applies here too: `POST /drain` covers `ai_sessions` only.
        drain_covers_these: false,
        oldest_age_s: oldest_process(&report.headless_exempt),
        processes: report.headless_exempt.clone(),
    }
}

/// Shape the PTY-holder plane from the SAME pass — no second census: the
/// holder census was taken inside that pass (`tracking_health::compute`).
pub fn holder_plane_from(report: &TrackingHealthReport) -> HolderPlane {
    let unknown = report.holder_pane_count(HolderPaneState::Unknown);
    let incompatible = report.holder_pane_count(HolderPaneState::Incompatible);
    // Re-derived here so the per-pane verdict can never disagree with the
    // facts it is served beside, whoever built the pane.
    let mut panes: Vec<HolderPane> = report.holder_panes.clone();
    for p in &mut panes {
        p.refresh_handoff();
    }
    let handoff_count = |h: PaneHandoff| panes.iter().filter(|p| p.handoff == h).count();
    let survivable_by_handoff = handoff_count(PaneHandoff::Survivable);
    let killed_by_handoff = handoff_count(PaneHandoff::Killed);
    let handoff_unknown = handoff_count(PaneHandoff::Unknown);
    HolderPlane {
        count: report.holder_hosted.len(),
        blocking_count: TrackingHealthReport::blocking_count(&report.holder_hosted),
        root_count: TrackingHealthReport::root_count(&report.holder_hosted),
        // D3: `POST /drain` covers `ai_sessions` only.
        drain_covers_these: false,
        panes_total: report.holder_panes.len(),
        live_panes: report.holder_pane_count(HolderPaneState::Live),
        unknown_panes: unknown,
        incompatible_panes: incompatible,
        dead_panes: report.holder_pane_count(HolderPaneState::Dead),
        unresolved_panes: unknown + incompatible,
        survivable_by_handoff,
        killed_by_handoff,
        unknown: handoff_unknown,
        panes,
        processes: report.holder_hosted.clone(),
        census_error: report.holder_census_error.clone(),
    }
}

/// The census total plus its five-way split, from the same pass.
///
/// `total` is `live_claude_total` verbatim — the number `terminal_sessions.count`
/// carried before the split, and the number the verdict reads. Emitting it keeps
/// the split a labelling change rather than a loss of information.
pub fn live_claude_totals_from(report: &TrackingHealthReport) -> LiveClaudeTotals {
    live_claude_totals_observed(report, &ActivityEvidence::default())
}

/// [`live_claude_totals_from`] with the activity axis classified from
/// `evidence`. Every count except `by_activity` is independent of `evidence`,
/// so the verdict — which reads `blocking` — cannot move with it.
pub fn live_claude_totals_observed(
    report: &TrackingHealthReport,
    evidence: &ActivityEvidence,
) -> LiveClaudeTotals {
    LiveClaudeTotals {
        total: report.live_claude_total,
        terminal_hosted: report.terminal_hosted.len(),
        holder_hosted: report.holder_hosted.len(),
        ai_plane: report.ai_plane.len(),
        headless_exempt: report.headless_exempt.len(),
        holder_unresolved_panes: report.holder_unresolved_count(),
        unclassified: report.live_untracked.len(),
        undecided: report.undecided.len(),
        // Only the terminal-hosted plane can carry a work axis (it is the only
        // class with a `claude_session_id` coord can be asked about), but the
        // sum is taken over EVERY class — and every undecided process, which
        // has no work axis and blocks — so the arithmetic
        // `blocking + finished_discounted == total` holds unconditionally.
        blocking: report
            .classes()
            .iter()
            .map(|l| TrackingHealthReport::blocking_count(l))
            .sum::<usize>()
            + report.undecided.len(),
        finished_discounted: report
            .classes()
            .iter()
            .map(|l| TrackingHealthReport::finished_count(l))
            .sum(),
        by_activity: activity_counts(report, evidence),
    }
}

/// Classify every live process in all five census classes, and every
/// undecided one as `unknown` — the same population `total` counts, so the
/// four cells always sum to it.
pub fn activity_counts(
    report: &TrackingHealthReport,
    evidence: &ActivityEvidence,
) -> ActivityCounts {
    let mut counts = ActivityCounts::default();
    for list in report.classes() {
        for process in list {
            counts.add(claude_activity::classify(
                evidence.pane_by_pid.get(&process.pid),
                process.has_live_children,
                evidence
                    .records
                    .get(&process.pid)
                    .unwrap_or(&RecordReading::Missing),
                evidence.now_ms,
            ));
        }
    }
    for _ in &report.undecided {
        counts.add(claude_activity::Activity::Unknown);
    }
    counts
}

/// pid → pane observation, for the top-level terminal-hosted processes whose
/// pane the wind-down observer actually looked at in this pass. A nested
/// subagent is not its pane's top-level `claude`, so the pane says nothing
/// about it; a process whose pane was not observed gets no entry (never
/// [`TerminalObservation::UNOBSERVABLE`] standing in for one).
pub fn pane_observations_by_pid(
    report: &TrackingHealthReport,
    observed: &ObservedInputs,
) -> HashMap<u32, TerminalObservation> {
    report
        .terminal_hosted
        .iter()
        .filter(|p| !p.nested_under_claude)
        .filter_map(|p| {
            let terminal_id = observed.terminal_for(p.session_id.as_deref()?)?;
            let observation = observed.by_terminal.get(terminal_id)?;
            Some((p.pid, *observation))
        })
        .collect()
}

/// How long the Claude Code record read may take before every undecided
/// process is reported `unknown`. `/restart-readiness` is polled on every Stop
/// turn under a short client timeout; a slow disk must cost the activity
/// split, never the verdict's availability.
pub const RECORD_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Set while a Claude Code record read is running. See
/// [`gather_activity_evidence`].
pub static RECORD_READ_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// The unlistable-`sessions/`-dir condition as this reader last logged it.
static UNLISTABLE_SESSIONS_LOG: claude_activity::UnlistableLog =
    claude_activity::UnlistableLog::new(
        "restart-readiness",
        "every undecided process without a record elsewhere reads activity `unknown`",
    );

/// The live processes whose activity the pane did NOT decide — the only ones
/// whose Claude Code record is worth reading — with the census's process age
/// for the record's identity check.
fn pids_needing_a_record(
    report: &TrackingHealthReport,
    pane_by_pid: &HashMap<u32, TerminalObservation>,
    now_ms: i64,
) -> Vec<LivePid> {
    report
        .classes()
        .into_iter()
        .flat_map(|l| l.iter())
        .filter(|p| {
            pane_by_pid
                .get(&p.pid)
                .and_then(|obs| {
                    claude_activity::classify_from_pane(obs, p.has_live_children, now_ms)
                })
                .is_none()
        })
        .map(|p| LivePid {
            pid: p.pid,
            // From the census's OWN snapshot time, not a later clock read: the
            // age was measured at `checked_at_ms`.
            process_started_ms: p.age_s.map(|age_s| report.checked_at_ms - age_s * 1000),
        })
        .collect()
}

/// Assemble the activity evidence for one pass: the pane observations the
/// wind-down observer already took, plus Claude Code's records for every
/// process the pane could not decide. `prior` is the read the same pass
/// already made for the wind-down verdict (`FreshPass::records`); only the
/// processes it does not cover are read again, from `config_dirs()` — called
/// inside the blocking section — off the executor and bounded by
/// `read_timeout`. A read that fails or times out costs those records — the
/// processes read `unknown`, never `idle`.
/// `proc_start` is [`claude_activity::proc_start_ticks`] in production.
///
/// `in_flight` admits ONE read at a time: while a read (even an abandoned,
/// timed-out one) is still running, a new call skips the read and reports its
/// undecided processes `unknown`. Production passes
/// [`RECORD_READ_IN_FLIGHT`].
pub async fn gather_activity_evidence<D>(
    report: &TrackingHealthReport,
    observed: &ObservedInputs,
    prior: HashMap<u32, claude_activity::RecordReading>,
    config_dirs: D,
    proc_start: fn(u32) -> Option<String>,
    read_timeout: std::time::Duration,
    in_flight: &'static AtomicBool,
) -> ActivityEvidence
where
    D: FnOnce() -> Vec<PathBuf> + Send + 'static,
{
    let now_ms = chrono::Utc::now().timestamp_millis();
    let pane_by_pid = pane_observations_by_pid(report, observed);
    let pids: Vec<LivePid> = pids_needing_a_record(report, &pane_by_pid, now_ms)
        .into_iter()
        .filter(|p| !prior.contains_key(&p.pid))
        .collect();
    let mut records = prior;
    if !pids.is_empty() {
        let read = claude_activity::read_records_bounded(in_flight, read_timeout, move || {
            let config_dirs = config_dirs();
            let readings = claude_activity::read_records(
                &config_dirs,
                &pids,
                &proc_start,
                claude_activity::RecordDepth::Activity,
            );
            // An unlistable `sessions/` dir has already turned every would-be
            // `Missing` or `PidReused` into `Unlisted`, which classifies
            // `unknown` as both of those already did — so the counts stay
            // honest by construction. The dir is named in the log, once per
            // transition, because nothing else says WHY those processes read
            // unknown.
            UNLISTABLE_SESSIONS_LOG.observe(&config_dirs, &readings.unlistable);
            readings.by_pid
        })
        .await;
        match read {
            Ok(read) => records.extend(read),
            Err(miss) => tracing::warn!(
                "restart-readiness: {miss} — every undecided process it would have \
                 covered reads activity `unknown`"
            ),
        }
    }
    ActivityEvidence {
        pane_by_pid,
        records,
        now_ms,
    }
}

/// One AI-plane session as collected from `SessionManager` + the `task_runs`
/// creation-time join.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiSessionInput {
    /// `task_run_id` — the AI plane's key.
    pub id: String,
    pub state: String,
    /// Holds an isolated `worktree()`, so a drain could write a WIP ref.
    pub has_worktree: bool,
    /// `task_runs.created_at` in unix millis, or `None` where the join missed.
    pub created_at_ms: Option<i64>,
}

/// `processes` is the census's view of the AI plane (the pass's `ai_plane`
/// class); pass `&[]` where no pass resolved. It is deliberately separate from
/// `entries`, which are `SessionManager` rows — see [`AiPlane::processes`].
pub fn ai_plane_from(
    entries: &[AiSessionInput],
    processes: &[LiveClaudeProcess],
    now_ms: i64,
) -> AiPlane {
    let sessions: Vec<SessionEntry> = entries
        .iter()
        .map(|e| SessionEntry {
            id: e.id.clone(),
            age_s: e.created_at_ms.and_then(|ms| age_s_from(ms, now_ms)),
            state: e.state.clone(),
            terminal_id: None,
            title: None,
            conversation_label: None,
            activity_title: None,
            holder: None,
        })
        .collect();

    AiPlane {
        count: entries.len(),
        drain_covers_these: true,
        wip_capture_eligible: entries.iter().filter(|e| e.has_worktree).count(),
        oldest_session_age_s: oldest(&sessions),
        sessions,
        processes: processes.to_vec(),
    }
}

/// Shape the background-census observability block. Never feeds the verdict.
pub fn census_info(latest: Option<&TrackingHealthReport>, now_ms: i64) -> CensusInfo {
    let interval_s = tracking_health::CHECK_INTERVAL.as_secs();
    match latest {
        Some(r) => {
            let age_s = ((now_ms - r.checked_at_ms) / 1000).max(0);
            CensusInfo {
                background_last_check_at: Some(r.checked_at_ms),
                background_age_s: Some(age_s),
                check_interval_s: interval_s,
                periodic_task_healthy: Some(age_s <= (interval_s as i64) * 2),
            }
        }
        None => CensusInfo {
            background_last_check_at: None,
            background_age_s: None,
            check_interval_s: interval_s,
            // Unknown, not healthy — the 120 s initial delay may not have
            // elapsed, or the task may have died before its first pass.
            periodic_task_healthy: None,
        },
    }
}

/// Compose the verdict.
///
/// **Fail closed.** Any `unknowns` entry, or either plane missing, forces
/// `safe_to_restart: false` with the cause named. There is no path on which an
/// unknown resolves to `true`.
///
/// **D3.** The reason string never recommends a drain, and no `drain_required`
/// field exists to be set.
///
/// **The work axis, and the ONE direction the verdict may move.** `safe` reads
/// `totals.blocking` where it used to read `totals.total`. Those differ by
/// exactly `totals.finished_discounted`, and a process is discounted ONLY when
/// its coord session row resolved to an explicit `finished`
/// ([`crate::session::tracking_health::blocks_restart`], which is `false` for
/// nothing else). So a session that blocked before and is not `finished` still
/// blocks, and a coord outage — which resolves no statuses at all — reproduces
/// the previous verdict bit-for-bit. `status_source.degraded` says which of
/// those two worlds produced the number.
///
/// **A failed work-axis read is NOT an `unknowns` entry.** It is reported in
/// `session_status_source` and named in `reason` while the verdict stays
/// answerable. Escalating a coord blip to UNKNOWN would be no safer than the
/// fail-closed count already is, and would make the endpoint unreadable
/// precisely when an operator is trying to use it.
#[allow(clippy::too_many_arguments)]
pub fn build_verdict(
    terminal: Option<TerminalPlane>,
    headless: Option<HeadlessPlane>,
    holder: Option<HolderPlane>,
    ai: Option<AiPlane>,
    totals: Option<LiveClaudeTotals>,
    unknowns: Vec<String>,
    drain: DrainInfo,
    census: CensusInfo,
    status_source: SessionStatusSource,
) -> RestartReadiness {
    let mut unknowns = unknowns;
    // The holder plane comes from the same pass as the terminal plane; a
    // missing one, or a census that could not enumerate the pane directory,
    // is UNKNOWN — an unreadable holder census is never an empty one (D9).
    match &holder {
        None if !unknowns.iter().any(|u| u.contains("PTY-holder")) => {
            unknowns.push("the PTY-holder plane could not be determined".to_string())
        }
        Some(h) => {
            if let Some(e) = &h.census_error {
                unknowns.push(format!("the PTY-holder census could not be taken: {e}"));
            }
        }
        None => {}
    }
    if terminal.is_none() && !unknowns.iter().any(|u| u.contains("terminal")) {
        unknowns.push("the terminal-session plane could not be determined".to_string());
    }
    // The headless plane and the totals come from the SAME `tracking_health`
    // pass as the terminal plane, so either missing on its own is a coding
    // error rather than a live unknown — say so explicitly rather than
    // silently emitting a `null` beside a confident verdict.
    if headless.is_none() && !unknowns.iter().any(|u| u.contains("headless")) {
        unknowns.push("the headless agent-runtime plane could not be determined".to_string());
    }
    if totals.is_none() && !unknowns.iter().any(|u| u.contains("live-`claude` census")) {
        unknowns.push("the live-`claude` census total could not be determined".to_string());
    }
    if ai.is_none() && !unknowns.iter().any(|u| u.contains("AI")) {
        unknowns.push("the AI/task-run plane could not be determined".to_string());
    }

    let wind_down_candidates = terminal.as_ref().map(wind_down_candidates_in);

    if !unknowns.is_empty() {
        return RestartReadiness {
            safe_to_restart: false,
            reason: format!("UNKNOWN, so treated as unsafe: {}", unknowns.join("; ")),
            terminal_sessions: terminal,
            headless_sessions: headless,
            holder_sessions: holder,
            ai_sessions: ai,
            live_claude: totals,
            drain,
            census,
            session_status_source: status_source,
            wind_down_candidates,
            unattended_gate_held: 0,
            // Any unknown input: the handoff verdict is unknown too.
            safe_with_handoff: None,
            not_upgrade_safe_panes: None,
            boundary: BOUNDARY,
        };
    }

    // Every plane resolved.
    let t = terminal.expect("checked above");
    let h = headless.expect("checked above");
    let hp = holder.expect("checked above");
    let a = ai.expect("checked above");
    let totals = totals.expect("checked above");

    let mut parts: Vec<String> = Vec::new();
    if t.blocking_count > 0 {
        // The ACTIVITY axis leads, and both numbers are always present: an
        // operator must be able to see what was discounted and why, never a
        // single count that hides the reasoning (D6).
        parts.push(format!(
            "{} of {} live terminal-hosted agent `claude` process{} {} still working{} ({} top-level live); no graceful stop path exists for {}, so {} in-flight work will be lost",
            t.blocking_count,
            t.count,
            if t.count == 1 { "" } else { "es" },
            if t.blocking_count == 1 { "is" } else { "are" },
            if t.finished_count > 0 {
                format!(
                    " ({} marked finished on {} coord work axis, discounted — but still RUNNING, and a restart still kills {})",
                    t.finished_count,
                    if t.finished_count == 1 { "its" } else { "their" },
                    if t.finished_count == 1 { "it" } else { "them" },
                )
            } else {
                String::new()
            },
            t.root_count,
            if t.blocking_count == 1 { "it" } else { "them" },
            if t.blocking_count == 1 { "its" } else { "their" },
        ));
    } else if t.finished_count > 0 {
        // Every terminal-hosted process is discounted. Say plainly that they
        // are STILL THERE — `safe_to_restart: true` means "no work worth
        // protecting", never "nothing is running".
        parts.push(format!(
            "0 of {} live terminal-hosted agent `claude` process{} {} still working (all {} marked finished on their coord work axis); {} process{} {} still running and a restart will still kill {}",
            t.count,
            if t.count == 1 { "" } else { "es" },
            if t.count == 1 { "is" } else { "are" },
            t.finished_count,
            t.finished_count,
            if t.finished_count == 1 { "" } else { "es" },
            if t.finished_count == 1 { "is" } else { "are" },
            if t.finished_count == 1 { "it" } else { "them" },
        ));
    }
    if h.count > 0 {
        // NEVER call these terminal-hosted. They are direct children of the
        // runner with no PTY and no lifecycle record BY DESIGN, and on a
        // headless box they are typically the whole population.
        parts.push(format!(
            "{} headless agent `claude` process{} {} live as direct child{} of this runner ({} top-level, {} nested subagent{}); they are NOT terminal-hosted and `POST /drain` does not cover them, so a restart kills them mid-work — see `headless_sessions.processes` for pid, age and cwd",
            h.count,
            if h.count == 1 { "" } else { "es" },
            if h.count == 1 { "is" } else { "are" },
            if h.count == 1 { "" } else { "ren" },
            h.root_count,
            h.count - h.root_count,
            if h.count - h.root_count == 1 { "" } else { "s" },
        ));
    }
    if hp.count > 0 {
        parts.push(format!(
            "{} live agent `claude` process{} {} held by out-of-process PTY holder{} and claimed by no live tracked terminal ({} top-level); counted as live work — a holder pane is not yet proven to survive a restart — see `holder_sessions.processes`",
            hp.count,
            if hp.count == 1 { "" } else { "es" },
            if hp.count == 1 { "is" } else { "are" },
            if hp.count == 1 { "" } else { "s" },
            hp.root_count,
        ));
    }
    if hp.unresolved_panes > 0 {
        parts.push(format!(
            "{} PTY holder pane{} cannot be driven by this runner ({} unknown: lock held, handshake unanswered; {} incompatible: no common protocol version) — counted as live work, never as zero — see `holder_sessions.panes`",
            hp.unresolved_panes,
            if hp.unresolved_panes == 1 { "" } else { "s" },
            hp.unknown_panes,
            hp.incompatible_panes,
        ));
    }
    if t.live_untracked_count > 0 {
        parts.push(format!(
            "{} live `claude` process{} match{} no live terminal, no AI session and no headless registration — unclassified, so counted as live work and named in `terminal_sessions.unclassified_processes`",
            t.live_untracked_count,
            if t.live_untracked_count == 1 { "" } else { "es" },
            if t.live_untracked_count == 1 { "es" } else { "" },
        ));
    }
    if totals.undecided > 0 {
        parts.push(format!(
            "{} process{} {} be a live npm-installed `claude` (a `node`/`bun` image, or an unreadable one) that Claude Code's session registry could not settle — UNDECIDED, so counted as live work, never as absent",
            totals.undecided,
            if totals.undecided == 1 { "" } else { "es" },
            if totals.undecided == 1 { "may" } else { "may each" },
        ));
    }
    if a.count > 0 {
        parts.push(format!(
            "{} AI/task-run session{} {} live ({} hold an isolated worktree)",
            a.count,
            if a.count == 1 { "" } else { "s" },
            if a.count == 1 { "is" } else { "are" },
            a.wip_capture_eligible,
        ));
    }

    if a.count == 0 && totals.ai_plane > 0 {
        // The census attributed live processes to an AI-plane root while
        // `SessionManager::active_claude_sessions()` reports no open run — a
        // race, or a leaked child. Either way it is live work, and it must not
        // fall through to a reason string that names nothing.
        parts.push(format!(
            "{} live `claude` process{} sit{} under the AI/task-run plane's roots while no AI session is reported open — a leaked or racing child, counted as live work",
            totals.ai_plane,
            if totals.ai_plane == 1 { "" } else { "es" },
            if totals.ai_plane == 1 { "s" } else { "" },
        ));
    }

    if status_source.degraded && totals.total > 0 {
        // NAME the degradation in the reason, not only in the block below it:
        // a reader who sees `blocking == total` must be able to tell "coord
        // said nothing is finished" from "coord could not be asked".
        parts.push(format!(
            "the coord work axis could NOT be read ({}), so every live process is counted as work in flight — fail-closed: absence is never \"finished\"",
            if status_source.note.is_empty() {
                "no cause reported".to_string()
            } else {
                status_source.note.clone()
            },
        ));
    }

    // The verdict now reads `totals.blocking`, which is `totals.total` minus
    // ONLY the processes whose coord session row resolved to an explicit
    // `finished`. Every other class — every non-terminal status, an absent or
    // unset axis, an unrecognised word, an ambiguous attribution, a coord
    // outage, and every non-terminal-hosted plane — is still in `blocking`, so
    // the change moves the verdict in the finished-discounting direction and
    // in no other. `ai_sessions.count` is untouched: that plane is keyed by
    // `task_run_id`, not by `claude_code_session_id`, so the work axis says
    // nothing about it.
    // An unresolved holder pane (unknown / incompatible) is a PANE whose
    // processes this runner cannot vouch for: it blocks on its own, beside
    // `blocking`, and is never folded into a process count that could read 0.
    // An undecided process is already in `blocking`; it is named here too so
    // the verdict cannot lose it to a future change in how `blocking` is summed.
    let safe = totals.blocking == 0
        && totals.undecided == 0
        && totals.holder_unresolved_panes == 0
        && a.count == 0;
    let reason = if safe && totals.total == 0 {
        "no live agent sessions in any plane".to_string()
    } else if safe && parts.is_empty() {
        // Unreachable (a discounted process always emits a clause), but a safe
        // verdict must never imply the box is empty when it is not.
        format!(
            "no live agent session is still working ({} live `claude` process(es) are marked finished and remain RUNNING — a restart still kills them)",
            totals.finished_discounted
        )
    } else if parts.is_empty() {
        // Unreachable given `safe` above, but a reason string is never empty on
        // an unsafe verdict: an operator reading a bare `false` learns nothing.
        format!(
            "{} live `claude` process(es) in the runner's subtree could not be attributed to a named plane",
            totals.total
        )
    } else {
        parts.join("; ")
    };

    let safe_with_handoff = Some(safe_with_handoff(safe, &t, &h, &hp, &a, &totals));

    RestartReadiness {
        safe_to_restart: safe,
        reason,
        terminal_sessions: Some(t),
        headless_sessions: Some(h),
        holder_sessions: Some(hp),
        ai_sessions: Some(a),
        live_claude: Some(totals),
        drain,
        census,
        session_status_source: status_source,
        wind_down_candidates,
        unattended_gate_held: 0,
        safe_with_handoff,
        not_upgrade_safe_panes: None,
        boundary: BOUNDARY,
    }
}

/// Fold the unattended spawn gate's held work into a verdict: `held` spawns
/// waiting inside the gate are live work no plane counts (see
/// [`RestartReadiness::unattended_gate_held`]), so any of them makes the
/// verdict unsafe, named in `reason`. PURE; `held == 0` changes nothing but the
/// reported count.
pub fn fold_unattended_gate(mut readiness: RestartReadiness, held: usize) -> RestartReadiness {
    readiness.unattended_gate_held = held;
    if held == 0 {
        return readiness;
    }
    let clause = format!(
        "{held} unattended spawn{} {} waiting in the unattended spawn gate (held for load or \
         its pace slot) — work waiting to spawn (a continuation already holds its coord claim \
         and often a worktree) that is not a session yet, so a restart drops it before it \
         spawns; see `unattendedGateHeld`",
        if held == 1 { "" } else { "s" },
        if held == 1 { "is" } else { "are" },
    );
    readiness.reason = if readiness.safe_to_restart {
        clause
    } else {
        format!("{}; {clause}", readiness.reason)
    };
    readiness.safe_to_restart = false;
    // A handoff restart drops a spawn still waiting in the gate just as a
    // plain restart does: no holder pane carries it yet.
    if readiness.safe_with_handoff == Some(true) {
        readiness.safe_with_handoff = Some(false);
    }
    readiness
}

/// The handoff verdict over RESOLVED planes (D6). `build_verdict` reports
/// `null` instead whenever any plane is unknown.
///
/// A handoff restart kills a SUBSET of what a plain restart kills, so a safe
/// plain restart is a safe handoff restart. Otherwise every condition must
/// hold: every holder pane `survivable` (a `no_process` pane has nothing to
/// keep or lose; `killed` and `unknown` both fail), no unresolved holder pane,
/// no BLOCKING in-process terminal `claude` (a `finished` one is discounted,
/// exactly as `safe_to_restart` discounts it), and the planes no handoff
/// reaches —
/// headless (every process blocks: no work axis reaches it), AI/task-run
/// (`kill_orphaned_ai_processes` ends it on any restart) and unclassified —
/// all empty, and no `live_claude.undecided` process (in no plane, so never
/// proven kept).
pub fn safe_with_handoff(
    safe_to_restart: bool,
    t: &TerminalPlane,
    h: &HeadlessPlane,
    hp: &HolderPlane,
    a: &AiPlane,
    totals: &LiveClaudeTotals,
) -> bool {
    if safe_to_restart {
        return true;
    }
    let every_pane_kept = hp
        .panes
        .iter()
        .all(|p| matches!(p.handoff, PaneHandoff::Survivable | PaneHandoff::NoProcess));
    every_pane_kept
        && hp.unresolved_panes == 0
        && t.killed_by_handoff_blocking == 0
        && t.live_untracked_count == 0
        && h.count == 0
        && a.count == 0
        && totals.ai_plane == 0
        // An undecided process (a `node` / `bun` / unreadable image the
        // session registry could not settle) is in no plane, so nothing above
        // can say whether a handoff keeps it: it is never read as kept.
        && totals.undecided == 0
}

/// Whether the AI/task-run plane may be reported this request, given
/// `/health`'s `schema_ok` derivation (plan `2026-09-07-health-database-
/// reachable-is-a-connect-probe-not-a-schema-probe`, Phase 2) — pure and
/// unit-testable apart from the handler's async plumbing.
///
/// `Ok(())` ONLY on `schema_ok == Some(true)`; every other value (`Some(false)`
/// or `None`) is `Err` naming why, so the handler can push it straight into
/// `unknowns` and report the plane as `None` — unobtainable, never a count,
/// never a silent `0` — which forces `safe_to_restart: false` through the
/// same fail-closed path every other unresolved plane already uses.
pub fn ai_plane_schema_gate(
    schema_ok: Option<bool>,
    schema_detail: Option<&str>,
) -> Result<(), String> {
    if schema_ok == Some(true) {
        Ok(())
    } else {
        Err(format!(
            "the AI/task-run plane could not be determined: database schema unavailable ({})",
            schema_detail.unwrap_or("no detail reported")
        ))
    }
}

/// `windDownCandidates` for a resolved terminal plane: top-level processes
/// whose wind-down verdict is `eligible`. Computed whether or not the runner is
/// drained, and THIS endpoint closes none of them — but the drain arm of the
/// wind-down executor acts on the same verdict, so this is a count of
/// candidates, not of sessions that will certainly be closed.
pub fn wind_down_candidates_in(plane: &TerminalPlane) -> usize {
    plane
        .processes
        .iter()
        .filter(|p| p.wind_down.as_ref().is_some_and(WindDownView::is_eligible))
        .count()
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

/// Parse `task_runs.created_at` (RFC 3339, per `PgDb`'s `to_rfc3339()`) into
/// unix millis. Anything unparseable is `None` — an honest unknown.
fn rfc3339_to_millis(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// `GET /restart-readiness` — see the module docs.
pub async fn restart_readiness_handler(
    State(state): State<Arc<ApiState>>,
) -> Json<RestartReadiness> {
    Json(compute_restart_readiness(&state).await)
}

/// The verdict `GET /restart-readiness` serves, computed fresh. Shared with
/// the upgrade preflight (`crate::runner_upgrade::preflight`), which reads
/// the session and holder census from THIS verdict rather than deriving a
/// second one (plan
/// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`,
/// D3.1: one census, one verdict).
pub async fn compute_restart_readiness(state: &Arc<ApiState>) -> RestartReadiness {
    use tauri::Manager;

    let now_ms = chrono::Utc::now().timestamp_millis();
    let app = &state.app_handle;
    let mut unknowns: Vec<String> = Vec::new();

    // ── Database schema health (plan `2026-09-07-health-database-reachable-
    //    is-a-connect-probe-not-a-schema-probe`, Phase 2) ───────────────────
    //
    // Computed fresh, every request (D5) — see the module docs under
    // "Database schema health gates the AI plane". Reuses Phase 1's own
    // probe/derivation (`mcp_api`, widened to `pub(crate)`) rather than
    // re-deriving the same check.
    let pg_reachable = crate::mcp_api::pg_liveness_probe().await;
    let schema_probe_result = if pg_reachable == Some(true) {
        Some(crate::mcp_api::pg_schema_probe().await)
    } else {
        None
    };
    let (schema_ok, schema_detail) =
        crate::mcp_api::derive_schema_health(pg_reachable, schema_probe_result);

    // ── Drain state: reported, never performed ────────────────────────────
    let port = state
        .app_state
        .api_port
        .load(std::sync::atomic::Ordering::Relaxed);
    let already_drained = crate::drain::already_drained();

    // ── AI plane ──────────────────────────────────────────────────────────
    let ai_raw: Option<Vec<(String, String, bool)>> =
        match app.try_state::<Arc<crate::claude_session::SessionManager>>() {
            Some(sm) => Some(
                sm.active_claude_sessions()
                    .into_iter()
                    .map(|(task_run_id, session)| {
                        (
                            task_run_id,
                            session.state().to_string(),
                            session.worktree().is_some(),
                        )
                    })
                    .collect(),
            ),
            None => {
                unknowns.push(
                    "the AI/task-run plane could not be determined: SessionManager did not resolve"
                        .to_string(),
                );
                None
            }
        };

    // Creation times for the AI plane come from `task_runs.created_at` —
    // `ClaudeSession` carries none. ONE lightweight query, deliberately NOT
    // port-filtered (the port filter is exactly what made `/task-runs/running`
    // read as idle during the incident). A failure here costs `age_s: null`
    // per entry, never a fabricated age and never the verdict.
    let ai_inputs: Option<Vec<AiSessionInput>> = match ai_raw {
        Some(raw) if raw.is_empty() => Some(Vec::new()),
        Some(raw) => {
            let created: std::collections::HashMap<String, i64> = match state
                .app_state
                .pg_db
                .get_recent_task_runs(TASK_RUN_AGE_LOOKUP_LIMIT, None)
                .await
            {
                Ok(runs) => runs
                    .into_iter()
                    .filter_map(|r| rfc3339_to_millis(&r.created_at).map(|ms| (r.id, ms)))
                    .collect(),
                Err(e) => {
                    tracing::debug!(
                        "restart-readiness: task_runs creation-time lookup failed ({e}) — \
                         AI-plane age_s will be null"
                    );
                    std::collections::HashMap::new()
                }
            };
            Some(
                raw.into_iter()
                    .map(|(id, st, has_worktree)| AiSessionInput {
                        created_at_ms: created.get(&id).copied(),
                        id,
                        state: st,
                        has_worktree,
                    })
                    .collect(),
            )
        }
        None => None,
    };

    // ── ONE fresh, observed census pass ──────────────────────────────────
    //
    // `wind_down_observer::fresh_pass` owns the whole sequence: the bulk coord
    // WORK-axis read, `tracking_health::compute` against that FRESH map (never
    // the background census's empty one), and the wind-down observation. The
    // Phase 4 wind-down tick calls the same function, so the two can never
    // build two differently-shaped censuses (D1).
    //
    // The fetch NEVER fails (see `session_work_status`): a coord outage yields
    // an empty map, every process blocks, and the verdict is bit-for-bit the
    // pre-work-axis one — with the degradation stated in the response.
    //
    // This HANDLER acts on nothing: it reports the verdicts and closes no
    // session. That is a property of the endpoint, not of the verdict — since
    // Phase 4 the wind-down executor reads the same one and does act on it,
    // while drained. Do not restore the old "DRY RUN" wording: it described the
    // verdict, and stopped being true of it.
    // Stamp for the systemd watchdog gate's snapshot: when this census pass
    // was observed, not when its verdict is published (plan 2026-10-19 Phase 2b).
    let observed_at = std::time::Instant::now();
    let fresh = wind_down_observer::fresh_pass(
        app,
        wind_down::grace_from_env(),
        claude_activity::RecordDepth::ActivityAndWindDown,
        wind_down_observer::RecordReadLane::Report,
        None,
    )
    .await;
    let wind_down_observer::FreshPass {
        mut pass,
        status_fetch,
        observed,
        records: wind_down_records,
        unknowns: pass_unknowns,
    } = fresh;
    // `windDown.custody`: what the last pass over the finished sessions found.
    // Never probed here, because this endpoint answers under a 2 s client
    // timeout.
    if let Some(p) = pass.as_mut() {
        crate::session::closing::custody::attach(&mut p.report.terminal_hosted, &p.open_records);
    }
    unknowns.extend(pass_unknowns);
    let status_source = SessionStatusSource::from(&status_fetch);

    // ── The ACTIVITY axis (report-only; the verdict never reads it) ───────
    //
    // The pane half is the observation `fresh_pass` already took for the
    // wind-down verdicts — no second look at any pane. The record half reuses
    // the records that pass read (with `busy`/`shell` tails too) and reads
    // Claude Code's `sessions/<pid>.json` only for the undecided processes it
    // did not cover, off the executor and under `RECORD_READ_TIMEOUT`.
    let activity_evidence = match pass.as_ref() {
        Some(p) => {
            gather_activity_evidence(
                &p.report,
                &observed,
                wind_down_records,
                || {
                    crate::terminal::transcript::find_transcript_config_dirs(
                        &qontinui_runner_lib::cli_profile::claude::PROFILE,
                    )
                },
                claude_activity::proc_start_ticks,
                RECORD_READ_TIMEOUT,
                &RECORD_READ_IN_FLIGHT,
            )
            .await
        }
        None => ActivityEvidence::default(),
    };

    // Activity titles label the terminal-plane entries (Phase 4 of plan
    // 2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-
    // its-identity). `TerminalInfo` from `list()` carries no activity title, so
    // the manager's own map is read. An unresolved manager labels nothing and
    // changes no count.
    let activity_by_terminal: HashMap<String, String> = app
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .map(|tm| tm.activity_titles())
        .unwrap_or_default();
    let terminal = pass.as_ref().map(|p| {
        let mut plane =
            terminal_plane_from(&p.report, &p.open_records, &activity_by_terminal, now_ms);
        // Read after the pass, so a terminal opened during it still counts. The
        // rows are the pass's: one re-recorded on a new terminal since is still
        // judged by its old one, and the resume door reads it afresh. A
        // structured or worker row's `terminal_id` is its SessionManager key;
        // either manager missing or unreadable leaves the whole field absent.
        let live_ids = app
            .try_state::<Arc<crate::terminal::TerminalManager>>()
            .and_then(|tm| tm.rebind_live_terminal_ids())
            .zip(app.try_state::<Arc<crate::claude_session::SessionManager>>())
            .and_then(|(mut ids, sm)| {
                ids.extend(sm.ids_checked()?);
                Some(ids)
            });
        attach_dead_open(&mut plane, &p.report, live_ids.as_ref());
        plane
    });
    let headless = pass.as_ref().map(|p| headless_plane_from(&p.report));
    let holder = pass.as_ref().map(|p| holder_plane_from(&p.report));
    let totals = pass
        .as_ref()
        .map(|p| live_claude_totals_observed(&p.report, &activity_evidence));
    // The AI plane joins `SessionManager` rows with the census's own view of
    // that plane's processes. A census that did not resolve costs `processes:
    // []` — an empty DETAIL array beside an explicit unknown in `unknowns`,
    // never a `0` that reads as idle.
    let ai_census: Vec<LiveClaudeProcess> = pass
        .as_ref()
        .map(|p| p.report.ai_plane.clone())
        .unwrap_or_default();
    // `ai_plane_schema_gate` (plan `2026-09-07-health-database-reachable-is-a-
    // connect-probe-not-a-schema-probe`, Phase 2): the AI plane's `age_s`
    // enrichment and the broader `runner-lifecycle` idle signal it stands in
    // for both depend on `project.task_runs` actually existing, not merely on
    // a successful connect. On anything but `schema_ok == Some(true)`, report
    // the plane as unobtainable (`None`) rather than a count that may be
    // silently wrong or read as `0` — the SAME fail-closed path `build_verdict`
    // already applies to every other unresolved plane. The `Ok(())` arm is a
    // no-op, so `schema_ok == Some(true)` leaves this exactly as it was before
    // this change.
    let ai = match ai_plane_schema_gate(schema_ok, schema_detail.as_deref()) {
        Ok(()) => ai_inputs.map(|inputs| ai_plane_from(&inputs, &ai_census, now_ms)),
        Err(msg) => {
            unknowns.push(msg);
            None
        }
    };

    let drain = DrainInfo {
        already_drained,
        is_draining: crate::drain::is_draining(),
        would_be_noop: already_drained || ai.as_ref().map(|p| p.count == 0).unwrap_or(false),
        covers: DRAIN_COVERS,
        call: format!("POST http://127.0.0.1:{port}/drain"),
        coord_drain: crate::coord_drain_state::snapshot(),
    };

    let census = census_info(tracking_health::latest().as_ref(), now_ms);

    let verdict = fold_unattended_gate(
        build_verdict(
            terminal,
            headless,
            holder,
            ai,
            totals,
            unknowns,
            drain,
            census,
            status_source,
        ),
        crate::unattended_spawn_gate::held_now(),
    );
    // Which open panes would not survive an upgrade, and why (plan
    // 2026-11-24 D7) — report-only, read from the registry, not the census.
    let mut verdict = verdict;
    {
        use tauri::Manager;
        // `try_state`: an unmanaged TerminalManager reports UNKNOWN through
        // the same fail-closed path as an unreadable registry, never panics.
        let holder_states =
            match app.try_state::<std::sync::Arc<crate::terminal::TerminalManager>>() {
                Some(tm) => tm.holder_states(),
                None => Err("terminal manager is not managed by this app".to_string()),
            };
        attach_holder_states(&mut verdict, holder_states.as_ref().map_err(String::as_str));
    }
    // Fresher than the 600 s background census: the systemd watchdog gate
    // reads the newest published verdict (plan 2026-10-19 Phase 2b).
    crate::sd_notify::publish_readiness_verdict(&verdict, observed_at);
    verdict
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tracking_health::{
        evaluate, HandoffReason, HolderProtection, LiveClaudeProcess, SessionWorkStatus,
        TrackedDeadRecord, TrackingHealthReport,
    };
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::Ordering;

    // Mirrors `tracking_health::tests::snap_with` — the same synthetic-snapshot
    // harness, so these tests drive the REAL `evaluate` body rather than a
    // hand-written stand-in.
    fn snap_with(
        parent_map: &[(u32, &[u32])],
        creation: &[(u32, i64)],
        names: &[(u32, &str)],
    ) -> crate::process_capture::process_tree::ProcessSnapshot {
        let mut s = crate::process_capture::process_tree::ProcessSnapshot::default();
        for (p, kids) in parent_map {
            s.parent_map.insert(*p, kids.to_vec());
        }
        for (pid, t) in creation {
            s.creation_times.insert(*pid, *t);
        }
        for (pid, n) in names {
            s.names.insert(*pid, n.to_string());
        }
        s
    }

    fn record(claude_session_id: &str, terminal_id: &str, opened_at: i64) -> TerminalSessionRecord {
        TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: claude_session_id.to_string(),
            config_dir: None,
            working_dir: Some("D:/work".to_string()),
            page_id: "default".to_string(),
            zone_index: 0,
            title: Some(format!("title-{claude_session_id}")),
            terminal_id: terminal_id.to_string(),
            opened_at,
            last_seen_at: opened_at,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: "claude".to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: None,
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
        }
    }

    fn idle_drain() -> DrainInfo {
        DrainInfo {
            already_drained: false,
            is_draining: false,
            would_be_noop: true,
            covers: DRAIN_COVERS,
            call: "POST http://127.0.0.1:9876/drain".to_string(),
            coord_drain: crate::coord_drain_state::snapshot_fixture(
                &crate::coord_drain_state::CoordDrainState::Clear,
            ),
        }
    }

    /// Plan `2026-09-13-drained-runner-never-reaches-idle`, Phase 3: coord's
    /// device drain is reported beside the local drain, under its own key.
    #[test]
    fn drain_reports_coord_drain_beside_the_local_drain() {
        let json = serde_json::to_value(idle_drain()).unwrap();
        assert_eq!(json["is_draining"], false);
        assert_eq!(json["coordDrain"]["state"], "clear");
        assert_eq!(json["coordDrain"]["autonomousSpawnsAllowed"], true);
        assert!(json.get("coord_drain").is_none(), "{json}");

        let drained = DrainInfo {
            coord_drain: crate::coord_drain_state::snapshot_fixture(
                &crate::coord_drain_state::CoordDrainState::Drained {
                    until: None,
                    reason: Some("rebuild".into()),
                },
            ),
            ..idle_drain()
        };
        let json = serde_json::to_value(drained).unwrap();
        assert_eq!(json["is_draining"], false, "the local drain is untouched");
        assert_eq!(json["coordDrain"]["state"], "drained");
        assert_eq!(json["coordDrain"]["reason"], "rebuild");
    }

    /// Phase 4 (plan 2026-10-27-click-resume-forks-a-live-conversation-and-
    /// pane-titles-hide-its-identity): each terminal-plane entry carries the
    /// pane's conversation label and, when its child emitted one, the OSC
    /// activity title — and the activity never replaces the identity.
    #[test]
    fn restart_readiness_terminal_entries_carry_the_conversation_label() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut lead = record(
            "9b40e22d-deec-415c-9379-5f85ae994ad8",
            "t-lead",
            now_ms - 1_000,
        );
        lead.title = Some("maxim".to_string());
        let mut unnamed = record(
            "3da13dea-0000-4000-8000-000000000000",
            "t-other",
            now_ms - 1_000,
        );
        unnamed.title = None;
        let activity: HashMap<String, String> = [
            ("t-lead".to_string(), "Fix Phase 5b round 11".to_string()),
            ("t-other".to_string(), "   ".to_string()),
        ]
        .into_iter()
        .collect();

        let t = terminal_plane_from(&empty_report(now_ms), &[lead, unnamed], &activity, now_ms);
        let lead = &t.sessions[0];
        assert_eq!(lead.id, "9b40e22d-deec-415c-9379-5f85ae994ad8");
        assert_eq!(lead.conversation_label.as_deref(), Some("maxim · 9b40e22d"));
        assert_eq!(
            lead.activity_title.as_deref(),
            Some("Fix Phase 5b round 11")
        );
        assert_eq!(
            lead.title.as_deref(),
            Some("maxim"),
            "the record title is the name"
        );

        let other = &t.sessions[1];
        assert_eq!(
            other.conversation_label.as_deref(),
            Some("(unnamed) · 3da13dea")
        );
        assert_eq!(
            other.activity_title, None,
            "a blank activity is not a title"
        );

        let wire = serde_json::to_value(&t).unwrap();
        assert_eq!(
            wire["sessions"][0]["conversation_label"],
            "maxim · 9b40e22d"
        );
        assert_eq!(
            wire["sessions"][0]["activity_title"],
            "Fix Phase 5b round 11"
        );
        assert!(wire["sessions"][1].get("activity_title").is_none());
    }

    /// The AI plane shares `SessionEntry` but has no pane: both new fields are
    /// `None` and absent from the wire.
    #[test]
    fn restart_readiness_ai_plane_entries_carry_no_pane_label() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let ai = ai_plane_from(
            &[AiSessionInput {
                id: "run-1".to_string(),
                state: "processing".to_string(),
                has_worktree: false,
                created_at_ms: None,
            }],
            &[],
            now_ms,
        );
        assert_eq!(ai.sessions[0].conversation_label, None);
        assert_eq!(ai.sessions[0].activity_title, None);
        let wire = serde_json::to_value(&ai.sessions[0]).unwrap();
        assert!(wire.get("conversation_label").is_none());
        assert!(wire.get("activity_title").is_none());
    }

    /// A census pass with every class empty — an idle box.
    fn empty_report(now_ms: i64) -> TrackingHealthReport {
        TrackingHealthReport {
            checked_at_ms: now_ms,
            live_claude_total: 0,
            tracked_open_total: 0,
            terminal_hosted: vec![],
            ai_plane: vec![],
            headless_exempt: vec![],
            live_untracked: vec![],
            tracked_dead: vec![],
            holder_hosted: vec![],
            holder_panes: vec![],
            holder_census_error: None,
            undecided: Vec::new(),
        }
    }

    fn fresh_census(now_ms: i64) -> CensusInfo {
        census_info(Some(&empty_report(now_ms - 60_000)), now_ms)
    }

    /// Plan 2026-11-24 D7: `/restart-readiness` names every open pane that
    /// would not survive an upgrade, per pane and as counts by reason, and
    /// stamps each terminal-plane session with its pane's state. An
    /// unreadable registry is `null`, never an empty block.
    #[test]
    fn not_upgrade_safe_panes_are_counted_by_reason_and_stamped_per_session() {
        use crate::terminal::daemon_pane_io::{HolderState, NotUpgradeSafe};
        let now_ms = 1_800_000_000_000;
        let records = vec![
            record("sid-fallback", "t-fallback", now_ms - 1000),
            record("sid-holder", "t-holder", now_ms - 1000),
        ];
        let mut v = verdict_from(
            &empty_report(now_ms),
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert_eq!(v.not_upgrade_safe_panes, None, "unset until attached");
        let fallback = HolderState::in_process(NotUpgradeSafe::HolderSpawnFailed {
            kind: "child_enoent".into(),
            detail: "PTY holder spawn failed".into(),
        });
        let states = HashMap::from([
            ("t-fallback".to_string(), Some(fallback.clone())),
            ("t-holder".to_string(), Some(HolderState::holder(None))),
            (
                "t-plain".to_string(),
                Some(HolderState::in_process(NotUpgradeSafe::HolderDisabled)),
            ),
            (
                "t-cgroup".to_string(),
                Some(HolderState::holder(Some(
                    &qontinui_runner_lib::pty_holder::spawn::Unprotected::Cgroup {
                        fallback_reason: None,
                    },
                ))),
            ),
            ("t-remote".to_string(), None),
        ]);
        attach_holder_states(&mut v, Ok(&states));
        let block = v.not_upgrade_safe_panes.clone().expect("attached");
        assert_eq!(block.count, 3);
        assert_eq!(block.non_holder_count, 2);
        assert_eq!(block.by_reason.get("holder_spawn_failed"), Some(&1));
        assert_eq!(block.by_reason.get("holder_disabled"), Some(&1));
        assert_eq!(block.by_reason.get("unprotected_cgroup"), Some(&1));
        let ids: Vec<&str> = block.panes.iter().map(|p| p.terminal_id.as_str()).collect();
        assert_eq!(ids, ["t-cgroup", "t-fallback", "t-plain"]);
        let sessions = &v.terminal_sessions.as_ref().unwrap().sessions;
        let by_tid = |tid: &str| {
            sessions
                .iter()
                .find(|e| e.terminal_id.as_deref() == Some(tid))
                .unwrap()
                .holder
                .clone()
        };
        assert_eq!(by_tid("t-fallback"), Some(fallback));
        assert_eq!(by_tid("t-holder"), Some(HolderState::holder(None)));
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["not_upgrade_safe_panes"]["count"], 3);
        assert_eq!(
            json["not_upgrade_safe_panes"]["panes"][1]["reason"]["kind"],
            "child_enoent"
        );

        attach_holder_states(&mut v, Err("terminal registry lock poisoned"));
        assert_eq!(v.not_upgrade_safe_panes, None, "unreadable is null");
    }

    /// `build_verdict` over ONE pass, shaping every census-derived plane from
    /// the same report — exactly what the handler does, so a test can never
    /// hand the verdict a set of planes the handler could not produce.
    fn verdict_from(
        report: &TrackingHealthReport,
        open_records: &[TerminalSessionRecord],
        ai: Option<AiPlane>,
        unknowns: Vec<String>,
        drain: DrainInfo,
        census: CensusInfo,
        now_ms: i64,
    ) -> RestartReadiness {
        build_verdict(
            Some(terminal_plane_from(
                report,
                open_records,
                &HashMap::new(),
                now_ms,
            )),
            Some(headless_plane_from(report)),
            Some(holder_plane_from(report)),
            ai,
            Some(live_claude_totals_from(report)),
            unknowns,
            drain,
            census,
            clean_status_source(),
        )
    }

    /// A CLEAN work-axis read: coord answered. Tests that want the degraded
    /// posture ask for it explicitly — never by omission.
    fn clean_status_source() -> SessionStatusSource {
        SessionStatusSource {
            source: "coord",
            door: session_work_status::DOOR,
            requested: 0,
            resolved: 0,
            degraded: false,
            note: String::new(),
        }
    }

    /// The coord read FAILED. Every process blocks, and the response says so.
    fn degraded_status_source(requested: usize, note: &str) -> SessionStatusSource {
        SessionStatusSource {
            source: "unavailable",
            door: session_work_status::DOOR,
            requested,
            resolved: 0,
            degraded: true,
            note: note.to_string(),
        }
    }

    /// **The D3 regression test — the one that matters most.**
    ///
    /// With terminal-hosted agent sessions live the verdict is `false`, and
    /// NOTHING in the response recommends a drain: `drain_covers_these` is
    /// `false`, `would_be_noop` is `true`, the reason never mentions a drain,
    /// and the field `drain_required` does not exist anywhere in the payload.
    ///
    /// Shipping this without the assertion would have produced a *worse*
    /// system than the status quo — an operator who drains, sees
    /// `drained_sessions: 0`, and restarts believing the work was captured.
    #[test]
    fn terminal_sessions_live_is_unsafe_and_never_recommends_a_drain() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner (1) → shell 5 → claude 10 (tracked "t-5"), shell 6 → claude 11
        // (tracked "t-6"). Two live terminal-hosted agent sessions.
        let snap = snap_with(
            &[(1, &[5, 6]), (5, &[10]), (6, &[11])],
            &[(5, now_s), (6, now_s), (10, now_s), (11, now_s)],
            &[
                (5, "powershell.exe"),
                (6, "powershell.exe"),
                (10, "claude.exe"),
                (11, "claude.exe"),
            ],
        );
        let opened_at = now_ms - 2_231_000;
        let records = vec![
            record("sess-a", "t-5", opened_at),
            record("sess-b", "t-6", now_ms - 60_000),
        ];
        let terminal_pids: HashMap<String, u32> =
            [("t-5".to_string(), 5u32), ("t-6".to_string(), 6u32)]
                .into_iter()
                .collect();

        let report = evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        assert_eq!(report.live_claude_total, 2);

        // The AI plane is genuinely empty — exactly the incident's shape.
        let ai = ai_plane_from(&[], &[], now_ms);

        let v = verdict_from(
            &report,
            &records,
            Some(ai),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );

        assert!(!v.safe_to_restart, "verdict must be unsafe: {v:?}");

        let t = v.terminal_sessions.as_ref().unwrap();
        assert_eq!(t.count, 2);
        assert_eq!(t.sessions.len(), 2);
        assert!(
            !t.drain_covers_these,
            "D3: a drain NEVER covers the terminal plane"
        );
        assert_eq!(t.oldest_session_age_s, Some(2231));

        let a = v.ai_sessions.as_ref().unwrap();
        assert_eq!(a.count, 0);
        assert!(a.drain_covers_these);

        assert!(
            v.drain.would_be_noop,
            "a drain with 0 AI sessions is a no-op"
        );
        assert_eq!(v.drain.covers, "ai_sessions only");

        // The reason must say what is lost, and must NOT point at the drain.
        assert!(
            !v.reason.to_lowercase().contains("drain"),
            "D3: the reason must not recommend a drain: {}",
            v.reason
        );
        assert!(v.reason.contains("no graceful stop path"), "{}", v.reason);
        assert!(v.reason.contains("will be lost"), "{}", v.reason);

        // And the deleted field must not have crept back in.
        let json = serde_json::to_string(&v).unwrap();
        assert!(
            !json.contains("drain_required"),
            "D3: `drain_required` is deleted, not renamed: {json}"
        );
        assert!(json.contains("\"boundary\""));
    }

    /// Restart readiness over an npm-installed `claude` (`node … cli.js`,
    /// runner 1 → shell 5 → `node` 50): named by the registry it blocks the
    /// restart as a live process; unsettled it blocks as UNDECIDED; with the
    /// witness dropped — the regression — the box reads safe.
    #[test]
    fn an_npm_claude_blocks_the_restart_and_an_undecided_one_does_too() {
        use crate::terminal::graceful_exit::{PaneLook, RegistryWitness};
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let mut snap = snap_with(
            &[(1, &[5]), (5, &[50])],
            &[(5, now_s), (50, now_s)],
            &[(5, "bash"), (50, "node")],
        );
        snap.stale = false;
        let verdict = |w: RegistryWitness| {
            let report = evaluate(
                &PaneLook::over_whole_table(snap.clone(), w),
                1,
                &[],
                &HashMap::new(),
                &HashSet::new(),
                &HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
                now_ms,
                now_ms,
                &crate::session::tracking_health::HolderCensus::default(),
            );
            let totals = live_claude_totals_from(&report);
            assert_eq!(totals.by_activity.sum(), totals.total);
            assert_eq!(totals.blocking + totals.finished_discounted, totals.total);
            let v = verdict_from(
                &report,
                &[],
                Some(ai_plane_from(&[], &[], now_ms)),
                vec![],
                idle_drain(),
                fresh_census(now_ms),
                now_ms,
            );
            (v, totals)
        };

        let (named, totals) = verdict(RegistryWitness::naming(&[50]));
        assert!(!named.safe_to_restart, "{}", named.reason);
        assert_eq!(
            (totals.total, totals.unclassified, totals.undecided),
            (1, 1, 0)
        );

        let (undecided, totals) = verdict(RegistryWitness::unreadable("test"));
        assert!(!undecided.safe_to_restart, "{}", undecided.reason);
        assert_eq!((totals.total, totals.undecided, totals.blocking), (1, 1, 1));
        assert!(
            undecided.reason.contains("UNDECIDED"),
            "{}",
            undecided.reason
        );
        let json = serde_json::to_value(&undecided).unwrap();
        assert_eq!(json["live_claude"]["undecided"], 1, "{json}");

        let (dropped, _) = verdict(RegistryWitness::naming(&[]));
        assert!(
            dropped.safe_to_restart,
            "the regression this pins: {}",
            dropped.reason
        );
    }

    /// One REAL census pass — `tracking_health::compute`, the one body behind
    /// `GET /restart-readiness` — with nothing tracked: no terminal, no open
    /// record, no AI-plane session, empty coord status maps.
    #[cfg(target_os = "linux")]
    async fn real_census_pass(
        primary_boot_unix_millis: i64,
    ) -> crate::session::tracking_health::TrackingHealthPass {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(
            crate::session::session_lifecycle_store::SessionLifecycleStore::open(
                dir.path().join("terminal-sessions.json"),
            )
            .unwrap(),
        );
        crate::session::tracking_health::compute(
            &std::sync::Arc::new(crate::terminal::TerminalManager::new()),
            &store,
            &std::sync::Arc::new(crate::claude_session::SessionManager::new()),
            primary_boot_unix_millis,
            &HashMap::new(),
            &HashMap::new(),
        )
        .await
        .expect("the process table could not be read")
    }

    /// Restart readiness over a REAL npm-installed `claude` (plan
    /// `2026-11-18-runner-npm-claude-liveness-follow-ups-arming-through-population-entries-and-round-3-nits`,
    /// Phase 2): a `node` child of this process, named by its own
    /// `CLAUDE_CONFIG_DIR`'s registry record (`session::npm_claude_fixture`),
    /// counted by `compute` over the real `/proc` table and the real registry
    /// read — not a hand-built `PaneLook` — then judged by the handler's own
    /// verdict assembly (`verdict_from`). Named, it is a live untracked
    /// process and the restart is unsafe; with the record dropped it is a
    /// plain `node`, counted nowhere (what #2967 kept); with `sessions/`
    /// unlistable it is UNDECIDED, and the restart is still unsafe — never
    /// zero.
    ///
    /// Asserted by the child's pid, never by totals alone: anything else this
    /// test binary has running under the test process is in the same subtree.
    /// The limit: the test enters at `compute`, which the route calls, not at
    /// the axum route itself, because no in-process `AppHandle` exists.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn compute_over_the_real_table_counts_an_npm_claude_and_blocks_the_restart() {
        use crate::session::npm_claude_fixture::NpmClaudeFixture;
        let fixture = NpmClaudeFixture::spawn().await;
        let pid = fixture.pid();
        // The PID-reuse guard reads the runner's boot: before the child began,
        // never now().
        let boot = fixture.started_s() * 1000 - 60_000;
        let classified = |report: &TrackingHealthReport| {
            report
                .classes()
                .iter()
                .any(|class| class.iter().any(|p| p.pid == pid))
        };
        let undecided =
            |report: &TrackingHealthReport| report.undecided.iter().any(|u| u.pid == pid);
        let verdict = |pass: &crate::session::tracking_health::TrackingHealthPass| {
            let now_ms = chrono::Utc::now().timestamp_millis();
            verdict_from(
                &pass.report,
                &pass.open_records,
                Some(ai_plane_from(&[], &[], now_ms)),
                vec![],
                idle_drain(),
                fresh_census(now_ms),
                now_ms,
            )
        };

        let named = real_census_pass(boot).await;
        let report = &named.report;
        assert!(
            report.live_untracked.iter().any(|p| p.pid == pid),
            "a registry-named `node` no terminal claims is a live untracked claude: {report:?}"
        );
        assert!(!undecided(report), "{report:?}");
        assert!(report.partition_covers_total(), "{report:?}");
        assert!(report.live_claude_total >= 1, "{report:?}");
        let v = verdict(&named);
        assert!(!v.safe_to_restart, "{}", v.reason);
        assert!(
            v.live_claude.as_ref().is_some_and(|t| t.total >= 1),
            "the claude is counted: {v:?}"
        );

        fixture.drop_record();
        let dropped = real_census_pass(boot).await;
        let report = &dropped.report;
        assert!(
            !classified(report) && !undecided(report),
            "a `node` no record names is not a claude: {report:?}"
        );
        assert!(report.partition_covers_total(), "{report:?}");

        fixture.make_sessions_unlistable();
        let unlistable = real_census_pass(boot).await;
        let report = &unlistable.report;
        assert!(
            undecided(report) && !classified(report),
            "a `node` whose sessions dir cannot be listed is UNDECIDED: {report:?}"
        );
        assert!(report.partition_covers_total(), "{report:?}");
        assert!(report.live_claude_total >= 1, "never zero: {report:?}");
        let v = verdict(&unlistable);
        assert!(!v.safe_to_restart, "{}", v.reason);
    }

    /// A genuinely idle runner: both planes empty → `safe_to_restart: true`.
    #[test]
    fn idle_runner_is_safe() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner (1) → a bare shell, no claude anywhere.
        let snap = snap_with(&[(1, &[5])], &[(5, now_s)], &[(5, "powershell.exe")]);

        let report = evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        assert_eq!(report.live_claude_total, 0);

        let v = verdict_from(
            &report,
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );

        assert!(v.safe_to_restart, "{v:?}");
        assert_eq!(v.reason, "no live agent sessions in any plane");
        assert_eq!(v.terminal_sessions.as_ref().unwrap().count, 0);
        assert_eq!(
            v.terminal_sessions.as_ref().unwrap().oldest_session_age_s,
            None
        );
        assert_eq!(v.ai_sessions.as_ref().unwrap().count, 0);
    }

    /// Round-3 review B1 (with round-4 W1): under an armed coord drain nothing
    /// waits in the unattended spawn gate FOR the drain. Every site reads the
    /// drain before its gate call, so drain-deferred work never enters the gate,
    /// and work coord already dispatched — a continuation, a condition check —
    /// runs through a drain that arms while it waits. A remembered deferral is
    /// not waiting either. So once the only gate entries left were deferred, the
    /// verdict is safe; parking dispatched work in the queue for the drain would
    /// keep it unsafe until the drain lifted.
    #[tokio::test(start_paused = true)]
    async fn readiness_is_safe_once_the_only_gate_entries_left_were_drain_deferred() {
        use crate::coord_drain_state::{CoordDrainState, SpawnOrigin};
        use crate::resource_guard::SpawnGate;
        use crate::unattended_spawn_gate::{
            admit_or_defer_with, admit_with, GateConfig, GateState,
        };
        use std::sync::Arc;

        let gate = Arc::new(GateState::new());
        // A respawn deferred earlier for load: remembered, not waiting.
        let respawn = admit_or_defer_with(
            SpawnOrigin::Respawn,
            "respawned session",
            "respawn:1",
            std::time::Duration::ZERO,
            &GateConfig::DEFAULT,
            || {
                SpawnGate::Warn(crate::resource_guard::GateObservation {
                    lane: "threads".to_string(),
                    metric: crate::resource_guard::LaneMetric::ThreadCount,
                    observed: 262,
                    limit: 256,
                })
            },
            &gate,
        )
        .await;
        assert!(respawn.is_err(), "fixture: the respawn deferred");
        // A continuation and a condition check, admitted while the drain reads
        // deferring.
        let admitted: Vec<_> = [
            (SpawnOrigin::GateContinuation, "gate:1"),
            (SpawnOrigin::CoordDispatch, "condition_run:1"),
        ]
        .into_iter()
        .map(|(origin, key)| {
            let gate = gate.clone();
            tokio::spawn(async move {
                admit_with(
                    origin,
                    "unattended terminal",
                    key,
                    &GateConfig::DEFAULT,
                    || SpawnGate::Proceed,
                    || Some("coord has drained this device".to_string()),
                    &gate,
                )
                .await
            })
        })
        .collect();
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let held = gate.held();
        for task in admitted {
            task.abort();
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        let drain = DrainInfo {
            coord_drain: crate::coord_drain_state::snapshot_fixture(&CoordDrainState::Drained {
                until: None,
                reason: Some("rebuild".into()),
            }),
            ..idle_drain()
        };
        let v = fold_unattended_gate(
            verdict_from(
                &empty_report(now_ms),
                &[],
                Some(ai_plane_from(&[], &[], now_ms)),
                vec![],
                drain,
                fresh_census(now_ms),
                now_ms,
            ),
            held,
        );
        assert_eq!(v.unattended_gate_held, 0, "nothing waits for the drain");
        assert!(v.safe_to_restart, "{}", v.reason);
    }

    /// Round-3 N1: a continuation waiting inside the unattended spawn gate holds
    /// a coord claim (often a worktree) and is not a session yet, so no plane
    /// sees it. An otherwise idle runner with work held in the gate is UNSAFE,
    /// with the count reported and named; an empty gate leaves the verdict alone.
    #[test]
    fn work_held_in_the_unattended_spawn_gate_blocks_a_restart() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let idle = || {
            verdict_from(
                &empty_report(now_ms),
                &[],
                Some(ai_plane_from(&[], &[], now_ms)),
                vec![],
                idle_drain(),
                fresh_census(now_ms),
                now_ms,
            )
        };
        assert!(
            idle().safe_to_restart,
            "fixture: the runner is otherwise idle"
        );

        let held = fold_unattended_gate(idle(), 2);
        assert!(!held.safe_to_restart, "{held:?}");
        assert_eq!(held.unattended_gate_held, 2);
        assert!(
            held.reason
                .starts_with("2 unattended spawns are waiting in the unattended spawn gate"),
            "{}",
            held.reason
        );
        let json = serde_json::to_value(&held).expect("serializes");
        assert_eq!(json["unattendedGateHeld"], 2);
        assert_eq!(json["safe_to_restart"], false);
        // A handoff restart drops a held spawn too: it is in no holder pane.
        assert_eq!(idle().safe_with_handoff, Some(true), "fixture");
        assert_eq!(held.safe_with_handoff, Some(false));

        // An already-unsafe verdict keeps its own reason and gains the clause.
        let unknown = build_verdict(
            None,
            None,
            None,
            None,
            None,
            vec!["the terminal-session plane could not be determined".to_string()],
            idle_drain(),
            fresh_census(now_ms),
            clean_status_source(),
        );
        let both = fold_unattended_gate(unknown, 1);
        assert!(
            both.reason.starts_with("UNKNOWN, so treated as unsafe"),
            "{}",
            both.reason
        );
        assert!(
            both.reason.contains("; 1 unattended spawn is waiting"),
            "{}",
            both.reason
        );

        // Nothing held: the verdict is untouched apart from the reported 0.
        let empty = fold_unattended_gate(idle(), 0);
        assert!(empty.safe_to_restart);
        assert_eq!(empty.reason, "no live agent sessions in any plane");
        assert_eq!(empty.unattended_gate_held, 0);
        assert_eq!(empty.safe_with_handoff, Some(true));
    }

    /// Fail-closed: an unreadable process table (empty `parent_map`) is the
    /// existing fail-OPEN skip for the periodic task and must be fail-CLOSED
    /// here, with the cause named and the plane serialized `null` — never `0`.
    #[test]
    fn empty_process_snapshot_is_unsafe_with_the_cause_named() {
        let now_ms = chrono::Utc::now().timestamp_millis();

        // `compute` returns None on an UNKNOWN table (empty, or the stale
        // last-good one); the handler turns that into this unknown. Assert the
        // composition end of that contract.
        let cause = crate::session::wind_down_observer::TERMINAL_PLANE_TABLE_UNKNOWN;
        let v = build_verdict(
            None,
            None,
            None,
            Some(ai_plane_from(&[], &[], now_ms)),
            None,
            vec![cause.to_string()],
            idle_drain(),
            fresh_census(now_ms),
            clean_status_source(),
        );

        assert!(!v.safe_to_restart, "an unknown must never read as safe");
        assert!(v.reason.starts_with("UNKNOWN, so treated as unsafe:"));
        assert!(
            v.reason.contains("process table is unreadable"),
            "{}",
            v.reason
        );
        assert!(v.terminal_sessions.is_none());

        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(
            json["terminal_sessions"],
            serde_json::Value::Null,
            "an undetermined plane is null, never 0"
        );
        assert_eq!(json["safe_to_restart"], serde_json::Value::Bool(false));
    }

    /// A missing plane with no explicit cause still fails closed and still
    /// names which plane went unknown (no silent `true`).
    #[test]
    fn missing_plane_without_a_stated_cause_still_fails_closed() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = empty_report(now_ms);
        let v = verdict_from(
            &report,
            &[],
            None,
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(!v.safe_to_restart);
        assert!(v.reason.contains("AI/task-run plane"), "{}", v.reason);
        assert!(v.ai_sessions.is_none());
    }

    /// A stalled background census reports `periodic_task_healthy: false` —
    /// and the verdict is UNAFFECTED by it, because the verdict comes from
    /// this endpoint's own fresh pass (D5).
    #[test]
    fn stale_background_census_flags_the_task_but_not_the_verdict() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let interval_s = tracking_health::CHECK_INTERVAL.as_secs() as i64;

        // Stale: 3x the interval old (> the 2x threshold).
        let stale = TrackingHealthReport {
            checked_at_ms: now_ms - interval_s * 3 * 1000,
            terminal_hosted: vec![],
            ai_plane: vec![],
            headless_exempt: vec![],
            // Deliberately DISAGREES with the fresh pass below: the cache says
            // 7 sessions were live 30 minutes ago. If the verdict ever read the
            // cache, this test would fail.
            live_claude_total: 7,
            tracked_open_total: 7,
            live_untracked: vec![LiveClaudeProcess {
                pid: 42,
                parent_pid: Some(1),
                image: Some("claude.exe".to_string()),
                age_s: Some(90),
                cwd: None,
                has_live_children: Some(false),
                nested_under_claude: false,
                session_id: None,
                session_status: None,
                session_status_since: None,
                blocks_restart: true,
                wind_down: None,
                stray_wait_shells: 0,
            }],
            tracked_dead: vec![TrackedDeadRecord {
                claude_session_id: "ghost".to_string(),
                terminal_id: "t-ghost".to_string(),
                title: None,
            }],
            holder_hosted: vec![],
            holder_panes: vec![],
            holder_census_error: None,
            undecided: Vec::new(),
        };
        let census = census_info(Some(&stale), now_ms);
        assert_eq!(census.periodic_task_healthy, Some(false));
        assert_eq!(census.background_age_s, Some(interval_s * 3));
        assert_eq!(census.check_interval_s, interval_s as u64);

        // Fresh pass: genuinely idle.
        let fresh = empty_report(now_ms);
        let v = verdict_from(
            &fresh,
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            census,
            now_ms,
        );

        assert!(
            v.safe_to_restart,
            "a stalled BACKGROUND task must not flip the verdict (D5): {v:?}"
        );
        assert_eq!(v.census.periodic_task_healthy, Some(false));
        assert_eq!(v.terminal_sessions.as_ref().unwrap().count, 0);
    }

    /// Before the first background pass the census age is UNKNOWN — `null`,
    /// never "healthy" and never `0`.
    #[test]
    fn census_before_first_background_pass_is_unknown_not_healthy() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let c = census_info(None, now_ms);
        assert_eq!(c.background_last_check_at, None);
        assert_eq!(c.background_age_s, None);
        assert_eq!(c.periodic_task_healthy, None);

        let json = serde_json::to_value(c).unwrap();
        assert_eq!(json["periodic_task_healthy"], serde_json::Value::Null);
    }

    /// Live AI sessions: the plane is reported honestly (count, worktree
    /// eligibility, `age_s` null where the `task_runs` join missed), the
    /// verdict is unsafe, and `would_be_noop` is false.
    #[test]
    fn ai_plane_reports_wip_eligibility_and_null_age_on_a_missed_join() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let inputs = vec![
            AiSessionInput {
                id: "run-1".to_string(),
                state: "processing".to_string(),
                has_worktree: true,
                created_at_ms: Some(now_ms - 300_000),
            },
            AiSessionInput {
                id: "run-2".to_string(),
                state: "ready".to_string(),
                has_worktree: false,
                // Join missed — honestly unknown, NOT 0 and NOT `now`.
                created_at_ms: None,
            },
        ];
        let ai = ai_plane_from(&inputs, &[], now_ms);
        assert_eq!(ai.count, 2);
        assert_eq!(ai.wip_capture_eligible, 1);
        assert_eq!(ai.sessions[0].age_s, Some(300));
        assert_eq!(ai.sessions[1].age_s, None);
        assert_eq!(ai.oldest_session_age_s, Some(300));

        let report = empty_report(now_ms);
        let drain = DrainInfo {
            would_be_noop: false,
            ..idle_drain()
        };
        let v = verdict_from(
            &report,
            &[],
            Some(ai),
            vec![],
            drain,
            fresh_census(now_ms),
            now_ms,
        );
        assert!(!v.safe_to_restart);
        assert!(
            v.reason.contains("2 AI/task-run sessions are live"),
            "{}",
            v.reason
        );
        assert!(!v.drain.would_be_noop);

        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(
            json["ai_sessions"]["sessions"][1]["age_s"],
            serde_json::Value::Null
        );
    }

    /// A tracked-dead record is excluded from the live session list, while a
    /// live-but-untracked `claude` still counts toward `count` (it has no
    /// record to list) and is named in the reason.
    #[test]
    fn tracked_dead_excluded_and_live_untracked_counted() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner (1) → shell 5 → claude 10 (tracked "t-5"); stray claude 20 with
        // no record; record "sess-ghost" points at a terminal that is gone.
        let snap = snap_with(
            &[(1, &[5, 20]), (5, &[10])],
            &[(5, now_s), (10, now_s), (20, now_s)],
            &[
                (5, "powershell.exe"),
                (10, "claude.exe"),
                (20, "claude.exe"),
            ],
        );
        let records = vec![
            record("sess-live", "t-5", now_ms - 10_000),
            record("sess-ghost", "t-gone", now_ms - 10_000),
        ];
        let terminal_pids: HashMap<String, u32> = [("t-5".to_string(), 5u32)].into_iter().collect();

        let report = evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        let t = terminal_plane_from(&report, &records, &HashMap::new(), now_ms);

        // POST-SPLIT: `count` is terminal-hosted ONLY — pid 10. The untracked
        // stray (pid 20) is no longer folded in here; it stays in
        // `live_untracked_count`, is NAMED in `unclassified_processes`, and
        // still shows up in the total below.
        assert_eq!(t.count, 1, "count is terminal-hosted only");
        assert_eq!(t.root_count, 1);
        assert_eq!(
            live_claude_totals_from(&report).total,
            2,
            "the pre-split number is still emitted, as live_claude.total"
        );
        assert_eq!(
            t.unclassified_processes
                .iter()
                .map(|p| p.pid)
                .collect::<Vec<_>>(),
            vec![20],
            "the stray is NAMED now, not just counted"
        );
        assert_eq!(t.tracked_open_total, 2);
        assert_eq!(t.live_untracked_count, 1);
        assert_eq!(t.tracked_dead_count, 1);
        let ids: Vec<&str> = t.sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["sess-live"],
            "the dead record is not a live session"
        );

        let v = verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(!v.safe_to_restart);
        // POST-SPLIT wording: the residue is called what it is — unclassified
        // — and the reason points at the array that names it, instead of
        // describing it as "N of those terminal-hosted sessions".
        // 2026-09-10: the clause now LEADS with the activity split
        // (`<blocking> of <live>`), so the count and the label are no longer
        // adjacent. The label itself is unchanged and still names the plane.
        assert!(
            v.reason.contains("1 of 1 live terminal-hosted agent"),
            "{}",
            v.reason
        );
        assert!(
            v.reason.contains("unclassified, so counted as live work"),
            "{}",
            v.reason
        );
        assert!(
            v.reason
                .contains("terminal_sessions.unclassified_processes"),
            "{}",
            v.reason
        );
    }

    /// A holder outlives its terminal: a pane whose holder is not proven dead,
    /// or that still runs a `claude`, carries its row's terminal although no
    /// terminal is registered. A dead, empty pane does not.
    #[test]
    fn dead_open_counts_an_unadopted_holder_pane_as_a_live_terminal() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let dead_open = |state: HolderPaneState, claude_pids: Vec<u32>, error: Option<&str>| {
            let records = [record("s", "t-gone", now_ms)];
            let mut report = evaluate(
                &crate::terminal::graceful_exit::PaneLook::image_only(&snap_with(&[], &[], &[])),
                1,
                &records,
                &HashMap::new(),
                &HashSet::new(),
                &HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
                now_ms,
                now_ms,
                &crate::session::tracking_health::HolderCensus::default(),
            );
            let mut pane = holder_census_pane("t-gone", state, None);
            pane.claude_pids = claude_pids;
            report.holder_panes = vec![pane];
            report.holder_census_error = error.map(str::to_string);
            let mut plane = terminal_plane_from(&report, &records, &HashMap::new(), now_ms);
            attach_dead_open(&mut plane, &report, Some(&HashSet::new()));
            plane.dead_open
        };
        let live_with =
            |state, claude_pids| dead_open(state, claude_pids, None).unwrap()[0].terminal_live;
        assert!(live_with(HolderPaneState::Live, vec![]));
        assert!(live_with(HolderPaneState::Unknown, vec![]));
        assert!(live_with(HolderPaneState::Incompatible, vec![]));
        assert!(live_with(HolderPaneState::Dead, vec![10]));
        assert!(!live_with(HolderPaneState::Dead, vec![]));
        assert_eq!(
            dead_open(HolderPaneState::Dead, vec![], Some("unreadable pane dir")),
            None,
            "the holders could not be listed"
        );
    }

    /// `dead_open` lists exactly the pass's tracked-dead rows: a session with a
    /// live `claude` is not in it, a bare shell reads `terminal_live: true`, a
    /// row whose terminal is gone reads `false`, and re-recorded on a live
    /// terminal (a verified resume) the row is gone from it. Unreadable
    /// terminals, or no census, leave the field ABSENT.
    #[test]
    fn dead_open_lists_exactly_the_tracked_dead_rows() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let now_s = now_ms / 1000;
        // Runner 1: terminal t-5 runs `claude` 10; t-6 is a bare shell.
        let snap = snap_with(
            &[(1, &[5, 6]), (5, &[10])],
            &[(5, now_s), (6, now_s), (10, now_s)],
            &[(5, "bash"), (6, "bash"), (10, "claude")],
        );
        let pids: HashMap<String, u32> = [("t-5".to_string(), 5u32), ("t-6".to_string(), 6u32)]
            .into_iter()
            .collect();
        let live_ids: HashSet<String> = pids.keys().cloned().collect();
        let plane = |records: &[TerminalSessionRecord], live: Option<&HashSet<String>>| {
            let report = evaluate(
                &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
                1,
                records,
                &pids,
                &HashSet::new(),
                &HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
                now_ms,
                now_ms,
                &crate::session::tracking_health::HolderCensus::default(),
            );
            let mut plane = terminal_plane_from(&report, records, &HashMap::new(), now_ms);
            attach_dead_open(&mut plane, &report, live);
            serde_json::to_value(plane).unwrap()
        };

        let killed = [
            record("live", "t-5", now_ms),
            record("shell", "t-6", now_ms),
            record("killed", "t-gone", now_ms),
        ];
        let v = plane(&killed, Some(&live_ids));
        assert_eq!(
            v["dead_open"],
            serde_json::json!([
                {"id": "shell", "terminal_live": true},
                {"id": "killed", "terminal_live": false},
            ])
        );
        assert_eq!(v["tracked_dead_count"], 2, "the count stays");

        let resumed = [record("killed", "t-5", now_ms)];
        assert_eq!(
            plane(&resumed, Some(&live_ids))["dead_open"],
            serde_json::json!([]),
            "determined, and none"
        );
        assert!(plane(&killed, None).get("dead_open").is_none());
        // No census: the whole plane is null, so the field is absent with it.
        let no_census = build_verdict(
            None,
            None,
            None,
            None,
            None,
            vec!["no census".to_string()],
            idle_drain(),
            fresh_census(now_ms),
            clean_status_source(),
        );
        let v = serde_json::to_value(no_census).unwrap();
        assert!(v["terminal_sessions"].is_null(), "{v}");
    }

    /// A record stamped in the future (clock skew) yields `age_s: null`, never
    /// a negative or fabricated age.
    #[test]
    fn future_or_missing_timestamps_yield_null_age() {
        let now_ms = 1_000_000_000i64;
        assert_eq!(age_s_from(0, now_ms), None);
        assert_eq!(age_s_from(-5, now_ms), None);
        assert_eq!(age_s_from(now_ms + 60_000, now_ms), None);
        assert_eq!(age_s_from(now_ms - 5_000, now_ms), Some(5));
    }

    // ------------------------------------------------------------------
    // The population split (plan
    // `2026-09-07-restart-readiness-counts-headless-exempt-sessions-as-terminal-hosted`)
    // ------------------------------------------------------------------

    /// The headless-box fixture, shaped like the live 2026-09-07 measurement:
    /// four direct agent-runtime `claude` children of the runner, two of which
    /// spawned a nested subagent `claude`; no terminals, no lifecycle records,
    /// no AI sessions. Returns the pass report.
    fn headless_box_report(now_ms: i64) -> TrackingHealthReport {
        let now_s = now_ms / 1000;
        let snap = snap_with(
            &[(1, &[10, 11, 12, 13]), (10, &[100, 900]), (11, &[110])],
            &[
                (10, now_s - 4_443),
                (11, now_s - 4_440),
                (12, now_s - 4_400),
                (13, now_s - 4_390),
                (100, now_s - 393),
                (110, now_s - 138),
                (900, now_s - 30),
            ],
            &[
                (10, "claude"),
                (11, "claude"),
                (12, "claude"),
                (13, "claude"),
                (100, "claude"),
                (110, "claude"),
                (900, "cargo"),
            ],
        );
        let cwds: HashMap<u32, String> = [
            (10u32, "/w/01a07bad-a553/qontinui-coord".to_string()),
            (11u32, "/w/01a07bad-ac3f/qontinui-coord".to_string()),
            (12u32, "/w/01a07bad-b2e3/qontinui-runner".to_string()),
            (13u32, "/w/01a07bad-c043/qontinui-runner".to_string()),
            (100u32, "/w/01a07bad-a553/qontinui-coord".to_string()),
            (110u32, "/w/01a07bad-ac3f/qontinui-coord".to_string()),
        ]
        .into_iter()
        .collect();
        let agent_runtime: HashSet<u32> = [10u32, 11, 12, 13].into_iter().collect();

        evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &agent_runtime,
            &HashSet::new(),
            &cwds,
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        )
    }

    /// **The regression this plan exists for.**
    ///
    /// On a headless box every live `claude` is headless-exempt. The response
    /// must file them under `headless_sessions`, must NOT call them
    /// terminal-hosted, must still block the restart, and must still keep the
    /// pre-split total available.
    #[test]
    fn all_headless_reason_never_says_terminal_hosted() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = headless_box_report(now_ms);
        let v = verdict_from(
            &report,
            &[],
            Some(ai_plane_from(&[], &report.ai_plane, now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );

        assert!(
            !v.safe_to_restart,
            "6 live agent processes must block: {v:?}"
        );

        let t = v.terminal_sessions.as_ref().unwrap();
        assert_eq!(t.count, 0, "nothing here is terminal-hosted");
        assert_eq!(t.tracked_open_total, 0);
        assert_eq!(t.live_untracked_count, 0);
        assert!(t.sessions.is_empty());

        let h = v.headless_sessions.as_ref().unwrap();
        assert_eq!(h.count, 6, "the population is the headless plane");
        assert_eq!(h.root_count, 4, "4 agent sessions, 6 processes");
        assert!(!h.drain_covers_these, "D3 holds for this plane too");
        assert_eq!(h.processes.len(), 6);

        let a = v.ai_sessions.as_ref().unwrap();
        assert_eq!(a.count, 0);

        // The pre-split number is not lost.
        let totals = v.live_claude.as_ref().unwrap();
        assert_eq!(totals.total, 6);
        assert_eq!(totals.terminal_hosted, 0);
        assert_eq!(totals.headless_exempt, 6);
        assert_eq!(totals.ai_plane, 0);
        assert_eq!(totals.unclassified, 0);
        assert_eq!(
            totals.terminal_hosted + totals.ai_plane + totals.headless_exempt + totals.unclassified,
            totals.total
        );

        // The reason names the right population and slanders no other. The
        // only occurrence of "terminal-hosted" allowed here is the DENIAL the
        // headless clause carries; the terminal clause ("N terminal-hosted
        // agent `claude` process…") must be absent entirely.
        assert!(
            !v.reason.contains("terminal-hosted agent"),
            "headless children must never be described as terminal-hosted \
             agent sessions: {}",
            v.reason
        );
        assert!(
            v.reason.contains("NOT terminal-hosted"),
            "the denial is the point: {}",
            v.reason
        );
        assert!(
            v.reason.contains("headless agent `claude` process"),
            "{}",
            v.reason
        );
        assert!(
            v.reason.contains("4 top-level, 2 nested subagents"),
            "{}",
            v.reason
        );
        // D3 survives the rewrite. The reason may MENTION a drain only to DENY
        // that it covers this plane — never to recommend one. That denial is
        // load-bearing: the incident's false-safe was exactly an operator
        // draining, seeing `drained_sessions: 0`, and restarting. Assert every
        // occurrence of "drain" sits inside the denial.
        assert_eq!(
            v.reason.matches("drain").count(),
            v.reason
                .matches("`POST /drain` does not cover them")
                .count(),
            "the only permitted mention of a drain is the denial: {}",
            v.reason
        );
        assert!(!v.drain.covers.contains("headless"));
        assert_eq!(v.drain.covers, DRAIN_COVERS);

        // D6/D3 at the wire level: no `drain_required` key anywhere.
        let json = serde_json::to_value(&v).unwrap();
        assert!(
            !serde_json::to_string(&json)
                .unwrap()
                .contains("drain_required"),
            "D3: the field must not exist"
        );
        assert_eq!(json["headless_sessions"]["count"], 6);
        assert_eq!(json["live_claude"]["total"], 6);
    }

    /// The detail an operator on a headless box actually needs: pid, age, cwd
    /// (the agent worktree), and the children hint — for every live process,
    /// not just a number.
    #[test]
    fn headless_processes_carry_pid_age_cwd_and_children_hint() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = headless_box_report(now_ms);
        let h = headless_plane_from(&report);

        assert_eq!(
            h.processes.iter().map(|p| p.pid).collect::<Vec<_>>(),
            vec![10, 11, 12, 13, 100, 110]
        );
        for p in &h.processes {
            assert!(p.age_s.is_some(), "pid {} has no age", p.pid);
            assert!(p.cwd.is_some(), "pid {} has no cwd", p.pid);
        }
        assert_eq!(h.oldest_age_s, Some(4_443));

        let first = &h.processes[0];
        assert_eq!(first.pid, 10);
        assert_eq!(
            first.cwd.as_deref(),
            Some("/w/01a07bad-a553/qontinui-coord")
        );
        assert_eq!(
            first.has_live_children,
            Some(true),
            "pid 10 has a `cargo` child — the HINT, not a verdict"
        );
        assert!(!first.nested_under_claude);

        // The two nested subagents are marked as such, and share their
        // parent's worktree — which is exactly how an operator tells a
        // subagent from a session.
        let nested: Vec<u32> = h
            .processes
            .iter()
            .filter(|p| p.nested_under_claude)
            .map(|p| p.pid)
            .collect();
        assert_eq!(nested, vec![100, 110]);
        assert_eq!(
            h.processes[4].cwd, h.processes[0].cwd,
            "subagent 100 shares agent 10's worktree"
        );

        // No CPU field anywhere: this endpoint takes ONE snapshot and a CPU
        // number would require an interval.
        let json = serde_json::to_string(&serde_json::to_value(&h).unwrap()).unwrap();
        for forbidden in ["cpu", "busy", "idle"] {
            assert!(!json.contains(forbidden), "unexpected `{forbidden}` field");
        }
    }

    /// Splitting the count is a LABELLING change: the same population yields
    /// the same `safe_to_restart` whether it lands in one class or four, and
    /// an unclassified process still blocks.
    #[test]
    fn splitting_the_count_does_not_change_the_verdict() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;

        // Same three claude processes, attributed three different ways.
        let snap = snap_with(
            &[(1, &[10, 11, 12])],
            &[(10, now_s), (11, now_s), (12, now_s)],
            &[(10, "claude"), (11, "claude"), (12, "claude")],
        );
        let all: HashSet<u32> = [10u32, 11, 12].into_iter().collect();

        // (a) all headless-exempt, (b) all unclassified.
        let a = evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &all,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        let b = evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        assert_eq!(a.live_claude_total, b.live_claude_total);
        assert_eq!(a.headless_exempt.len(), 3);
        assert_eq!(b.live_untracked.len(), 3);

        for report in [&a, &b] {
            let v = verdict_from(
                report,
                &[],
                Some(ai_plane_from(&[], &report.ai_plane, now_ms)),
                vec![],
                idle_drain(),
                fresh_census(now_ms),
                now_ms,
            );
            assert!(
                !v.safe_to_restart,
                "3 live claude must block however they are classified: {v:?}"
            );
            assert_eq!(v.live_claude.as_ref().unwrap().total, 3);
            assert!(!v.reason.is_empty(), "an unsafe verdict always says why");
        }

        // And the unclassified residue is NAMED, not merely counted — the
        // fail-closed arm must still be legible to a headless operator.
        let v = verdict_from(
            &b,
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(v.reason.contains("unclassified"), "{}", v.reason);
        assert_eq!(
            v.terminal_sessions
                .as_ref()
                .unwrap()
                .unclassified_processes
                .len(),
            3
        );
    }

    /// A missing headless plane is an UNKNOWN, and an unknown never reads as
    /// safe — even when every other plane says idle.
    #[test]
    fn missing_headless_plane_fails_closed() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = empty_report(now_ms);
        let v = build_verdict(
            Some(terminal_plane_from(&report, &[], &HashMap::new(), now_ms)),
            None,
            None,
            Some(ai_plane_from(&[], &[], now_ms)),
            Some(live_claude_totals_from(&report)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            clean_status_source(),
        );
        assert!(!v.safe_to_restart);
        assert!(v.reason.contains("headless"), "{}", v.reason);
        assert!(v.headless_sessions.is_none(), "null, never 0");
    }

    /// The boundary statement ships verbatim on every response.
    #[test]
    fn boundary_is_emitted_verbatim() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = empty_report(now_ms);
        let v = verdict_from(
            &report,
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert_eq!(v.boundary, BOUNDARY);
        // The statement must stay TRUE of what is emitted, not merely present:
        // it names the process-vs-session distinction, the nested-subagent
        // marker, and the two ways `cwd` can be null.
        for claim in [
            "PROCESSES",
            "nested subagent",
            "nestedUnderClaude",
            "root_count",
            "cwd",
            "null on Windows",
            "hasLiveChildren",
            "never a verdict",
        ] {
            assert!(v.boundary.contains(claim), "boundary lost `{claim}`");
        }
    }

    /// No per-process field may appear in BOUNDARY under a spelling the
    /// payload does not use.
    ///
    /// BOUNDARY is emitted verbatim as the endpoint's own self-description, so
    /// a key named there that is not in the JSON sends a reader grepping for
    /// something that is not in the response. `LiveClaudeProcess` is
    /// `#[serde(rename_all = "camelCase")]` while `TerminalPlane` is NOT, and
    /// that mixed provenance is what drifted the prose: the sentence carried
    /// `has_live_children` / `session_status` / `nested_under_claude` against a
    /// camelCase payload, beside a correct `root_count` from the plane and a
    /// correct `windDown` added later in the same string.
    ///
    /// Derived from the SERIALIZED object rather than a literal list, in both
    /// directions: every camelCase key BOUNDARY mentions must appear
    /// backticked, and no key's snake_case twin may appear backticked at all.
    /// A fourth field added to the sentence later is therefore covered too.
    #[test]
    fn boundary_names_process_fields_by_their_serialized_keys() {
        fn to_snake(camel: &str) -> String {
            let mut out = String::new();
            for c in camel.chars() {
                if c.is_ascii_uppercase() {
                    out.push('_');
                    out.push(c.to_ascii_lowercase());
                } else {
                    out.push(c);
                }
            }
            out
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        let json = serde_json::to_value(wind_down_proc(
            1,
            Some("sess"),
            Some("finished"),
            false,
            false,
        ))
        .unwrap();
        let keys: Vec<String> = json.as_object().unwrap().keys().cloned().collect();
        assert!(
            keys.iter().any(|k| k == "hasLiveChildren"),
            "fixture did not serialize the field this test is about: {keys:?}"
        );

        let mut named = 0usize;
        for key in &keys {
            let snake = to_snake(key);
            if snake == *key {
                continue; // single-word key: no twin to confuse it with
            }
            // `session_status` is the ONE legitimate snake spelling in the
            // sentence — but as `coord.sessions.session_status`, the coord
            // COLUMN, so the backticked bare token must still be absent.
            assert!(
                !BOUNDARY.contains(&format!("`{snake}`")),
                "BOUNDARY carries `{snake}`, which the payload spells `{key}`"
            );
            if BOUNDARY.contains(&format!("`{key}`")) {
                named += 1;
            }
        }
        assert!(
            named >= 3,
            "BOUNDARY should still name the per-process keys it describes; named {named}"
        );

        // `root_count` IS correct: it lives on TerminalPlane, which has no
        // `rename_all`.
        let plane = serde_json::to_value(terminal_plane_from(
            &empty_report(now_ms),
            &[],
            &HashMap::new(),
            now_ms,
        ))
        .unwrap();
        assert!(plane.get("root_count").is_some(), "{plane}");
        assert!(BOUNDARY.contains("`root_count`"));

        // `windDownCandidates` is camelCase only by an explicit
        // `#[serde(rename)]` on a struct with no `rename_all`, so it is the
        // most fragile spelling in the sentence: dropping that attribute
        // renames the field and nothing else would fail.
        let verdict = serde_json::to_value(verdict_from(
            &empty_report(now_ms),
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        ))
        .unwrap();
        assert!(
            verdict.get("windDownCandidates").is_some(),
            "the #[serde(rename)] on wind_down_candidates is gone: {verdict}"
        );
        assert!(BOUNDARY.contains("`windDownCandidates`"));
        assert!(BOUNDARY.contains("`windDown.idleEvidence`"));
        assert!(!BOUNDARY.contains("idle_evidence"));
    }

    #[test]
    fn rfc3339_parsing() {
        assert_eq!(rfc3339_to_millis("1970-01-01T00:00:01Z"), Some(1000),);
        assert_eq!(rfc3339_to_millis("not-a-timestamp"), None);
    }

    // =======================================================================
    // The WORK axis — plan
    // `2026-09-10-restart-readiness-counts-open-sessions-not-active-ones`
    //
    // Every one of these drives the REAL `evaluate` over a synthetic snapshot,
    // with the coord status map INJECTED exactly as `cwd_by_pid` is. No
    // processes, no coord, no clock.
    // =======================================================================

    /// Three terminal-hosted sessions, one live `claude` each, claimed by
    /// their own live terminal.
    fn three_terminal_sessions(
        now_ms: i64,
    ) -> (
        crate::process_capture::process_tree::ProcessSnapshot,
        Vec<TerminalSessionRecord>,
        HashMap<String, u32>,
    ) {
        let snap = snap_with(
            &[(1, &[10, 20, 30]), (10, &[11]), (20, &[21]), (30, &[31])],
            &[
                (11, now_ms / 1000 - 600),
                (21, now_ms / 1000 - 600),
                (31, now_ms / 1000 - 600),
            ],
            &[(11, "claude"), (21, "claude"), (31, "claude")],
        );
        let records = vec![
            record("sess-0", "t-0", now_ms - 600_000),
            record("sess-1", "t-1", now_ms - 600_000),
            record("sess-2", "t-2", now_ms - 600_000),
        ];
        let terminal_pids: HashMap<String, u32> = [
            ("t-0".to_string(), 10u32),
            ("t-1".to_string(), 20u32),
            ("t-2".to_string(), 30u32),
        ]
        .into_iter()
        .collect();
        (snap, records, terminal_pids)
    }

    fn evaluate_with_status(
        snap: &crate::process_capture::process_tree::ProcessSnapshot,
        records: &[TerminalSessionRecord],
        terminal_pids: &HashMap<String, u32>,
        statuses: &HashMap<String, SessionWorkStatus>,
        now_ms: i64,
    ) -> TrackingHealthReport {
        evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(snap),
            1,
            records,
            terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            statuses,
            now_ms - 3_600_000,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        )
    }

    fn statuses(pairs: &[(&str, &str)]) -> HashMap<String, SessionWorkStatus> {
        pairs
            .iter()
            .map(|(id, raw)| (id.to_string(), SessionWorkStatus::parse(raw)))
            .collect()
    }

    /// **The headline.** Every live session declared finished ⇒ nothing blocks
    /// ⇒ the restart is safe — and the reason says the processes are STILL
    /// RUNNING, because finishing never terminates anything.
    #[test]
    fn finished_sessions_do_not_block_the_restart() {
        let now_ms = 1_800_000_000_000;
        let (snap, records, tpids) = three_terminal_sessions(now_ms);
        let report = evaluate_with_status(
            &snap,
            &records,
            &tpids,
            &statuses(&[
                ("sess-0", "finished"),
                ("sess-1", "finished"),
                ("sess-2", "finished"),
            ]),
            now_ms,
        );
        assert_eq!(report.live_claude_total, 3);
        assert_eq!(report.terminal_hosted.len(), 3);

        let v = verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        let totals = v.live_claude.as_ref().expect("totals");
        assert_eq!(totals.total, 3, "the live count is UNCHANGED");
        assert_eq!(totals.blocking, 0);
        assert_eq!(totals.finished_discounted, 3);
        assert!(v.safe_to_restart, "reason was: {}", v.reason);
        assert!(
            v.reason.contains("still running"),
            "a safe verdict must never imply the box is empty: {}",
            v.reason
        );
        assert!(v.reason.contains("0 of 3"), "{}", v.reason);
    }

    /// **The direction-of-change pin.** One session still working ⇒ it still
    /// blocks, and BOTH numbers are reported (D6).
    #[test]
    fn a_working_session_still_blocks_and_both_numbers_are_reported() {
        let now_ms = 1_800_000_000_000;
        let (snap, records, tpids) = three_terminal_sessions(now_ms);
        let report = evaluate_with_status(
            &snap,
            &records,
            &tpids,
            &statuses(&[
                ("sess-0", "finished"),
                ("sess-1", "finished"),
                ("sess-2", "working"),
            ]),
            now_ms,
        );
        let v = verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        let totals = v.live_claude.as_ref().expect("totals");
        assert_eq!(
            (totals.total, totals.blocking, totals.finished_discounted),
            (3, 1, 2)
        );
        assert!(!v.safe_to_restart);
        let t = v.terminal_sessions.as_ref().expect("terminal plane");
        assert_eq!((t.count, t.blocking_count, t.finished_count), (3, 1, 2));
        assert!(v.reason.contains("1 of 3"), "{}", v.reason);
        assert!(v.reason.contains("still working"), "{}", v.reason);
        assert!(v.reason.contains("2 marked finished"), "{}", v.reason);
        assert!(
            v.reason.contains("still RUNNING"),
            "the discount must never read as termination: {}",
            v.reason
        );
    }

    /// Every NON-terminal status blocks. `finished` is the only word that
    /// discounts anything.
    #[test]
    fn every_non_finished_status_still_blocks() {
        let now_ms = 1_800_000_000_000;
        for word in ["working", "blocked", "stalled", "waiting_human"] {
            let (snap, records, tpids) = three_terminal_sessions(now_ms);
            let report = evaluate_with_status(
                &snap,
                &records,
                &tpids,
                &statuses(&[("sess-0", word), ("sess-1", word), ("sess-2", word)]),
                now_ms,
            );
            let v = verdict_from(
                &report,
                &records,
                Some(ai_plane_from(&[], &[], now_ms)),
                vec![],
                idle_drain(),
                fresh_census(now_ms),
                now_ms,
            );
            let totals = v.live_claude.as_ref().expect("totals");
            assert_eq!(totals.blocking, 3, "status `{word}` must block");
            assert_eq!(totals.finished_discounted, 0, "status `{word}`");
            assert!(
                !v.safe_to_restart,
                "status `{word}` must never read as safe"
            );
        }
    }

    /// An ABSENT status is UNKNOWN and blocks. Absence is never "finished".
    #[test]
    fn an_absent_status_blocks() {
        let now_ms = 1_800_000_000_000;
        let (snap, records, tpids) = three_terminal_sessions(now_ms);
        let report = evaluate_with_status(
            &snap,
            &records,
            &tpids,
            &statuses(&[("sess-0", "finished")]),
            now_ms,
        );
        let v = verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        let totals = v.live_claude.as_ref().expect("totals");
        assert_eq!(
            (totals.total, totals.blocking, totals.finished_discounted),
            (3, 2, 1)
        );
        assert!(!v.safe_to_restart);
        let t = v.terminal_sessions.as_ref().expect("terminal plane");
        let without: Vec<&LiveClaudeProcess> = t
            .processes
            .iter()
            .filter(|p| p.session_status.is_none())
            .collect();
        assert_eq!(without.len(), 2);
        assert!(
            without.iter().all(|p| p.blocks_restart),
            "a process with no status must block"
        );
    }

    /// A status word this build does not know reaches the operator VERBATIM
    /// and BLOCKS. A growing vocabulary must never grow a new way to say safe.
    #[test]
    fn an_unrecognised_status_blocks_and_is_carried_verbatim() {
        let now_ms = 1_800_000_000_000;
        let (snap, records, tpids) = three_terminal_sessions(now_ms);
        let report = evaluate_with_status(
            &snap,
            &records,
            &tpids,
            &statuses(&[
                ("sess-0", "finished"),
                ("sess-1", "finished"),
                ("sess-2", "vacationing"),
            ]),
            now_ms,
        );
        let odd = report
            .terminal_hosted
            .iter()
            .find(|p| p.session_id.as_deref() == Some("sess-2"))
            .expect("sess-2 process");
        assert_eq!(odd.session_status.as_deref(), Some("vacationing"));
        assert!(odd.blocks_restart);

        let v = verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(!v.safe_to_restart);
        assert_eq!(v.live_claude.as_ref().unwrap().blocking, 1);
    }

    /// coord's legacy `"done"` wire word parses to `Finished` in coord itself,
    /// so it must mean the same here — otherwise an old writer's finish
    /// silently stops counting.
    #[test]
    fn the_legacy_done_alias_counts_as_finished() {
        let now_ms = 1_800_000_000_000;
        let (snap, records, tpids) = three_terminal_sessions(now_ms);
        let report = evaluate_with_status(
            &snap,
            &records,
            &tpids,
            &statuses(&[("sess-0", "done"), ("sess-1", "done"), ("sess-2", "DONE")]),
            now_ms,
        );
        let v = verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert_eq!(v.live_claude.as_ref().unwrap().finished_discounted, 3);
        assert!(v.safe_to_restart, "{}", v.reason);
    }

    /// **AMBIGUOUS attribution blocks.** Two open records whose terminals
    /// share a subtree both claim the same live `claude`; the runner cannot
    /// say whose it is, so it reports no session id and counts it as work —
    /// even when BOTH candidate sessions are marked finished.
    #[test]
    fn an_ambiguous_process_to_session_mapping_blocks() {
        let now_ms = 1_800_000_000_000;
        let snap = snap_with(
            &[(1, &[10]), (10, &[20]), (20, &[11])],
            &[(11, now_ms / 1000 - 600)],
            &[(11, "claude")],
        );
        let records = vec![
            record("sess-a", "t-a", now_ms - 600_000),
            record("sess-b", "t-b", now_ms - 600_000),
        ];
        let tpids: HashMap<String, u32> = [("t-a".to_string(), 10u32), ("t-b".to_string(), 20u32)]
            .into_iter()
            .collect();
        let report = evaluate_with_status(
            &snap,
            &records,
            &tpids,
            &statuses(&[("sess-a", "finished"), ("sess-b", "finished")]),
            now_ms,
        );
        assert_eq!(report.terminal_hosted.len(), 1);
        let p = &report.terminal_hosted[0];
        assert_eq!(p.session_id, None, "an ambiguous claim names no session");
        assert_eq!(p.session_status, None);
        assert!(
            p.blocks_restart,
            "ambiguity is an unknown, and unknowns block"
        );

        let v = verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(!v.safe_to_restart);
        assert_eq!(v.live_claude.as_ref().unwrap().blocking, 1);
    }

    /// The work axis is TERMINAL-HOSTED ONLY. An AI-plane, headless-exempt or
    /// unclassified process has no `claude_session_id` coord can be asked
    /// about, so it blocks regardless of what the status map contains.
    #[test]
    fn non_terminal_planes_are_never_discounted() {
        let now_ms = 1_800_000_000_000;
        let snap = snap_with(
            &[
                (1, &[10, 20, 30, 41]),
                (10, &[11]),
                (20, &[21]),
                (30, &[31]),
            ],
            &[],
            &[
                (11, "claude"),
                (21, "claude"),
                (31, "claude"),
                (41, "claude"),
            ],
        );
        let records = vec![record("sess-0", "t-0", now_ms - 600_000)];
        let tpids: HashMap<String, u32> = [("t-0".to_string(), 10u32)].into_iter().collect();
        let map = statuses(&[
            ("sess-0", "finished"),
            ("sess-ai", "finished"),
            ("sess-headless", "finished"),
        ]);
        let report = evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            1,
            &records,
            &tpids,
            &[30u32].into_iter().collect(),
            &[20u32].into_iter().collect(),
            &HashMap::new(),
            &map,
            now_ms - 3_600_000,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        assert_eq!(report.live_claude_total, 4);
        assert_eq!(report.terminal_hosted.len(), 1);
        assert_eq!(report.ai_plane.len(), 1);
        assert_eq!(report.headless_exempt.len(), 1);
        assert_eq!(report.live_untracked.len(), 1);
        for p in report
            .ai_plane
            .iter()
            .chain(&report.headless_exempt)
            .chain(&report.live_untracked)
        {
            assert_eq!(p.session_id, None);
            assert_eq!(p.session_status, None);
            assert!(p.blocks_restart, "pid {} must block", p.pid);
        }
        let totals = live_claude_totals_from(&report);
        assert_eq!(
            (totals.total, totals.blocking, totals.finished_discounted),
            (4, 3, 1)
        );
        assert!(report.partition_covers_total());
    }

    /// **The regression pin.** With an EMPTY status map — which is exactly
    /// what a coord outage produces — the verdict is the pre-2026-09-10 one:
    /// `blocking == total`, nothing discounted, unsafe.
    #[test]
    fn an_empty_status_map_reproduces_the_previous_verdict() {
        let now_ms = 1_800_000_000_000;
        let (snap, records, tpids) = three_terminal_sessions(now_ms);
        let report = evaluate_with_status(&snap, &records, &tpids, &HashMap::new(), now_ms);
        let totals = live_claude_totals_from(&report);
        assert_eq!(totals.total, 3);
        assert_eq!(
            totals.blocking, totals.total,
            "with no status source, EVERY live process blocks"
        );
        assert_eq!(totals.finished_discounted, 0);
        assert!(report.terminal_hosted.iter().all(|p| p.blocks_restart));

        let v = verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(!v.safe_to_restart);
        assert!(v.reason.contains("3 of 3"), "{}", v.reason);
        assert!(
            !v.reason.contains("marked finished"),
            "nothing was discounted: {}",
            v.reason
        );
    }

    /// A coord outage is DEGRADED, not UNKNOWN: the endpoint still answers,
    /// every process blocks, `unknowns` stays empty, and the response says
    /// which of the two worlds produced the number.
    #[test]
    fn an_unreadable_work_axis_is_degraded_not_unknown() {
        let now_ms = 1_800_000_000_000;
        let (snap, records, tpids) = three_terminal_sessions(now_ms);
        let report = evaluate_with_status(&snap, &records, &tpids, &HashMap::new(), now_ms);
        let v = build_verdict(
            Some(terminal_plane_from(
                &report,
                &records,
                &HashMap::new(),
                now_ms,
            )),
            Some(headless_plane_from(&report)),
            Some(holder_plane_from(&report)),
            Some(ai_plane_from(&[], &[], now_ms)),
            Some(live_claude_totals_from(&report)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            degraded_status_source(3, "coord work-status: request timed out after 2s"),
        );
        assert!(!v.safe_to_restart);
        assert!(
            !v.reason.starts_with("UNKNOWN"),
            "a coord blip must not make the endpoint unreadable: {}",
            v.reason
        );
        assert!(v.reason.contains("could NOT be read"), "{}", v.reason);
        assert!(v.reason.contains("timed out"), "{}", v.reason);
        assert!(v.reason.contains("fail-closed"), "{}", v.reason);
        assert!(v.session_status_source.degraded);
        assert_eq!(v.session_status_source.source, "unavailable");
        assert_eq!(v.live_claude.as_ref().unwrap().blocking, 3);
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(
            json["session_status_source"]["degraded"],
            serde_json::json!(true)
        );
        assert_eq!(json["live_claude"]["blocking"], serde_json::json!(3));
        assert_eq!(
            json["live_claude"]["finished_discounted"],
            serde_json::json!(0)
        );
    }

    /// The per-process detail carries the join, so an operator triaging
    /// remotely can see WHICH sessions are still working before deciding what
    /// to close (initiative scope 1).
    #[test]
    fn per_process_detail_names_the_session_and_its_status() {
        let now_ms = 1_800_000_000_000;
        let (snap, records, tpids) = three_terminal_sessions(now_ms);
        let report = evaluate_with_status(
            &snap,
            &records,
            &tpids,
            &statuses(&[
                ("sess-0", "finished"),
                ("sess-1", "working"),
                ("sess-2", "waiting_human"),
            ]),
            now_ms,
        );
        let t = terminal_plane_from(&report, &records, &HashMap::new(), now_ms);
        let json = serde_json::to_value(&t).unwrap();
        let procs = json["processes"].as_array().expect("processes");
        assert_eq!(procs.len(), 3);
        let mut seen: Vec<(String, String, bool)> = procs
            .iter()
            .map(|p| {
                (
                    p["sessionId"].as_str().unwrap_or("<none>").to_string(),
                    p["sessionStatus"].as_str().unwrap_or("<none>").to_string(),
                    p["blocksRestart"].as_bool().expect("blocksRestart"),
                )
            })
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            vec![
                ("sess-0".to_string(), "finished".to_string(), false),
                ("sess-1".to_string(), "working".to_string(), true),
                ("sess-2".to_string(), "waiting_human".to_string(), true),
            ]
        );
    }

    /// The BOUNDARY says, verbatim on every response, that a finished session
    /// is still running — the honest limitation this change must not hide.
    #[test]
    fn boundary_states_that_finishing_does_not_terminate_the_process() {
        assert!(BOUNDARY.contains("sessionStatus"));
        assert!(BOUNDARY.contains("sessionStatusSince"));
        assert!(BOUNDARY.contains("PROCESS IS STILL RUNNING"));
        assert!(BOUNDARY.contains("NEVER \"not running\""));
        assert!(BOUNDARY.contains("ambiguous"));
    }

    // ---- wind-down (reported here; ACTED ON by the executor) -------------

    use crate::session::wind_down_observer::{
        apply_wind_down, terminal_ids_by_session, TerminalObservation,
    };
    use qontinui_runner_lib::wind_down::{GridIdle, SessionKind, Sideband};

    fn wind_down_proc(
        pid: u32,
        session_id: Option<&str>,
        status: Option<&str>,
        nested: bool,
        children: bool,
    ) -> LiveClaudeProcess {
        LiveClaudeProcess {
            pid,
            parent_pid: None,
            image: Some("claude".to_string()),
            age_s: Some(3_600),
            cwd: None,
            has_live_children: Some(children),
            nested_under_claude: nested,
            session_id: session_id.map(str::to_string),
            session_status: status.map(str::to_string),
            session_status_since: None,
            blocks_restart: status != Some("finished"),
            wind_down: None,
            stray_wait_shells: 0,
        }
    }

    /// Claude Code's record says `idle` for every pid these fixtures use,
    /// with the transcript quiet since t=1000 — the instant `IDLE_LONG_AGO`'s
    /// grid went idle, so the record-first verdict keeps the same clock.
    fn idle_records() -> HashMap<u32, qontinui_runner_lib::wind_down::SessionRecord> {
        (0..100)
            .map(|pid| {
                (
                    pid,
                    qontinui_runner_lib::wind_down::SessionRecord {
                        status: qontinui_runner_lib::wind_down::RecordStatus::Idle,
                        last_message_ms: Some(1_000),
                    },
                )
            })
            .collect()
    }

    const IDLE_LONG_AGO: TerminalObservation = TerminalObservation {
        sideband: Sideband::NeverReported,
        grid: GridIdle::Idle { since_ms: 1_000 },
        prompt: qontinui_runner_lib::wind_down::PromptScreen::Ready,
        screen_quiet_since_ms: Some(1_000),
        last_input_at_ms: None,
    };

    #[test]
    fn wind_down_is_attached_per_top_level_terminal_process_and_counted() {
        let now_ms = 1_000 + 3_600_000;
        let grace = std::time::Duration::from_secs(600);
        let open = vec![
            record("sess-done", "t-done", 1),
            record("sess-busy", "t-busy", 1),
            record("sess-gone", "t-gone", 1),
            record("sess-loop", "t-loop", 1),
        ];
        let mut processes = vec![
            // finished + idle for an hour → eligible
            wind_down_proc(10, Some("sess-done"), Some("finished"), false, false),
            // its nested subagent → no windDown at all
            wind_down_proc(11, Some("sess-done"), None, true, false),
            // still working on the coord axis → ineligible, never eligible
            wind_down_proc(20, Some("sess-busy"), Some("working"), false, false),
            // pane not observable → unknown
            wind_down_proc(30, Some("sess-gone"), Some("finished"), false, false),
            // ambiguous attribution (no session id) → unknown
            wind_down_proc(40, None, None, false, false),
            // a looping agent needs no finished declaration
            wind_down_proc(50, Some("sess-loop"), None, false, false),
        ];
        let observations: HashMap<String, TerminalObservation> = [
            ("t-done".to_string(), IDLE_LONG_AGO),
            ("t-busy".to_string(), IDLE_LONG_AGO),
            ("t-loop".to_string(), IDLE_LONG_AGO),
        ]
        .into();
        let loops: HashSet<String> = ["t-loop".to_string()].into();

        apply_wind_down(
            &mut processes,
            &terminal_ids_by_session(&open),
            &observations,
            &HashMap::new(),
            &idle_records(),
            &HashSet::new(),
            &loops,
            grace,
            now_ms,
        );

        let view = |i: usize| processes[i].wind_down.clone();
        let done = view(0).expect("top-level process gets a view");
        assert_eq!((done.eligibility, done.since), ("eligible", Some(1_000)));
        assert_eq!(view(1), None, "nested subagent");
        let busy = view(2).unwrap();
        assert_eq!(
            (busy.eligibility, busy.reason),
            ("ineligible", Some("not_finished"))
        );
        let gone = view(3).unwrap();
        assert_eq!(gone.eligibility, "unknown");
        let ambiguous = view(4).unwrap();
        assert_eq!(
            (ambiguous.eligibility, ambiguous.reason),
            ("unknown", Some("work_status_unknown"))
        );
        let looping = view(5).unwrap();
        assert_eq!(
            (looping.eligibility, looping.kind),
            ("eligible", SessionKind::Looping)
        );

        let report = TrackingHealthReport {
            live_claude_total: processes.len(),
            tracked_open_total: open.len(),
            terminal_hosted: processes,
            ..empty_report(now_ms)
        };
        let v = verdict_from(
            &report,
            &open,
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert_eq!(v.wind_down_candidates, Some(2));

        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["windDownCandidates"], 2);
        let procs = json["terminal_sessions"]["processes"].as_array().unwrap();
        assert_eq!(procs[0]["windDown"]["eligibility"], "eligible");
        assert_eq!(procs[0]["windDown"]["since"], 1_000);
        assert!(procs[1].get("windDown").is_none(), "nested omits windDown");
    }

    /// `windDown.idleEvidence` names the clause behind every busy grid, in its
    /// wire spelling, and is `null` for an idle grid (plan
    /// `2026-10-23-wind-down-idle-check-mistakes-the-completed-turn-line-for-a-spinner`,
    /// D2). Since D3 a busy grid does not block a close: with an idle record,
    /// an old transcript and a clean prompt each of these panes is eligible,
    /// and the evidence still rides beside the verdict.
    #[test]
    fn wind_down_reports_idle_evidence_for_a_busy_grid() {
        use qontinui_runner_lib::wind_down::GridBusyEvidence;

        let now_ms = 1_000 + 3_600_000;
        let grace = std::time::Duration::from_secs(600);
        let cases = [
            (
                GridBusyEvidence::Screen(
                    qontinui_runner_lib::looping_agent::idle::IdleVeto::Indicator {
                        indicator: "tokens ·",
                        row: 0,
                    },
                ),
                "indicator:tokens ·",
            ),
            (
                GridBusyEvidence::Screen(
                    qontinui_runner_lib::looping_agent::idle::IdleVeto::Glyph {
                        glyph: '✻',
                        row: 0,
                    },
                ),
                "glyph:✻",
            ),
            (
                GridBusyEvidence::Screen(
                    qontinui_runner_lib::looping_agent::idle::IdleVeto::NoPrompt,
                ),
                "no_prompt",
            ),
            (
                GridBusyEvidence::Screen(
                    qontinui_runner_lib::looping_agent::idle::IdleVeto::CursorAbovePrompt {
                        cursor_row: 0,
                        prompt_row: 1,
                    },
                ),
                "cursor_above_prompt",
            ),
            (GridBusyEvidence::GenerationMoved, "generation_moved"),
        ];
        let mut open = vec![record("sess-idle", "t-idle", 1)];
        let mut processes = vec![wind_down_proc(
            1,
            Some("sess-idle"),
            Some("finished"),
            false,
            false,
        )];
        let mut observations: HashMap<String, TerminalObservation> =
            [("t-idle".to_string(), IDLE_LONG_AGO)].into();
        for (i, (evidence, _)) in cases.iter().enumerate() {
            let (sid, tid) = (format!("sess-{i}"), format!("t-{i}"));
            open.push(record(&sid, &tid, 1));
            processes.push(wind_down_proc(
                10 + i as u32,
                Some(&sid),
                Some("finished"),
                false,
                false,
            ));
            observations.insert(
                tid,
                TerminalObservation {
                    sideband: Sideband::NeverReported,
                    grid: GridIdle::Busy {
                        evidence: *evidence,
                    },
                    prompt: qontinui_runner_lib::wind_down::PromptScreen::Ready,
                    screen_quiet_since_ms: Some(1_000),
                    last_input_at_ms: None,
                },
            );
        }

        apply_wind_down(
            &mut processes,
            &terminal_ids_by_session(&open),
            &observations,
            &HashMap::new(),
            &idle_records(),
            &HashSet::new(),
            &HashSet::new(),
            grace,
            now_ms,
        );

        let json = serde_json::to_value(&processes).unwrap();
        let idle = &json[0]["windDown"];
        assert_eq!(idle["eligibility"], "eligible");
        assert!(idle["idleEvidence"].is_null(), "{idle}");
        for (i, (_, wire)) in cases.iter().enumerate() {
            let view = &json[i + 1]["windDown"];
            assert_eq!(view["eligibility"], "eligible", "{view}");
            assert_eq!(view["idleEvidence"], *wire, "{view}");
        }
    }

    #[test]
    fn wind_down_does_not_change_the_restart_verdict() {
        // An eligible finished session is already discounted by the work
        // axis; wind-down eligibility is a report beside the verdict and moves
        // nothing in it.
        let now_ms = 1_000 + 3_600_000;
        let open = vec![record("sess-done", "t-done", 1)];
        let mut with = vec![wind_down_proc(
            10,
            Some("sess-done"),
            Some("working"),
            false,
            false,
        )];
        let without = with.clone();
        apply_wind_down(
            &mut with,
            &terminal_ids_by_session(&open),
            &[("t-done".to_string(), IDLE_LONG_AGO)].into(),
            &HashMap::new(),
            &idle_records(),
            &HashSet::new(),
            &HashSet::new(),
            std::time::Duration::from_secs(600),
            now_ms,
        );
        let verdict = |procs: Vec<LiveClaudeProcess>| {
            let report = TrackingHealthReport {
                live_claude_total: procs.len(),
                tracked_open_total: 1,
                terminal_hosted: procs,
                ..empty_report(now_ms)
            };
            verdict_from(
                &report,
                &open,
                Some(ai_plane_from(&[], &[], now_ms)),
                vec![],
                idle_drain(),
                fresh_census(now_ms),
                now_ms,
            )
        };
        let (a, b) = (verdict(with), verdict(without));
        assert_eq!(
            (a.safe_to_restart, &a.reason),
            (b.safe_to_restart, &b.reason)
        );
        assert_eq!(a.wind_down_candidates, Some(0));
        assert_eq!(b.wind_down_candidates, Some(0));
    }

    #[test]
    fn wind_down_candidates_are_null_when_the_terminal_plane_is_unknown() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let v = build_verdict(
            None,
            None,
            None,
            Some(ai_plane_from(&[], &[], now_ms)),
            None,
            vec!["the terminal-session plane could not be determined: test".to_string()],
            idle_drain(),
            fresh_census(now_ms),
            clean_status_source(),
        );
        assert_eq!(v.wind_down_candidates, None);
        assert!(serde_json::to_value(&v).unwrap()["windDownCandidates"].is_null());
    }

    /// Older scripts take a missing `windDown.custody` for "no objection" and
    /// close the tab, so no answer may leave out the step that fills it in.
    #[test]
    fn every_answer_says_what_is_known_of_a_finished_sessions_worktrees() {
        let source = include_str!("restart_readiness.rs");
        let (production, _) = source.split_once("#[cfg(test)]").unwrap();
        assert_eq!(production.matches("closing::custody::attach(").count(), 1);
    }

    #[test]
    /// Phase 4 made the verdict ACTIONABLE, so the boundary must no longer
    /// call it a dry run — but it must still say that THIS endpoint closes
    /// nothing, and that an `eligible` is a candidacy rather than a prediction.
    fn boundary_states_what_wind_down_is_and_is_not() {
        assert!(
            !BOUNDARY.contains("DRY-RUN"),
            "the wind-down executor acts on this verdict while drained — the \
             boundary must not still call it a dry run"
        );
        assert!(BOUNDARY.contains("THIS ENDPOINT closes nothing"));
        assert!(BOUNDARY.contains("WHILE COORD HOLDS THIS DEVICE DRAINED"));
        // A finished session closes without a drain and by another rule, so the
        // boundary must not let `windDown` stand for that rule's answer.
        assert!(BOUNDARY.contains("with NO drain at all"));
        assert!(BOUNDARY.contains("`GET /sessions/closing`"));
        assert!(BOUNDARY.contains("`windDown.custody`"));
        assert!(BOUNDARY.contains("never \"clean\""));
        for gone in ["obligations", "closeGuard", "custody.worktrees"] {
            assert!(!BOUNDARY.contains(gone), "`{gone}` is not in the answer");
        }
        assert!(BOUNDARY.contains("a candidacy and never a prediction"));
        assert!(BOUNDARY.contains("windDownCandidates"));
        assert!(BOUNDARY.contains("whether or not the runner is drained"));
    }

    // ---- the ACTIVITY axis: `live_claude.by_activity` (report-only) -------
    //
    // Plan `2026-09-29-quiet-is-measured-by-session-existence-and-machine-wide-so-a-24x7-box-never-gets-one`,
    // Phase 6. The classification table itself is pinned in
    // `session::claude_activity::tests`; these pin the AGGREGATION — every
    // census class is classified, the cells sum to `total`, the pane is
    // consulted only for the process it hosts, and the verdict never moves.

    const ACT_NOW: i64 = 1_790_000_000_000;

    fn act_record(status: &str, msg_age_min: Option<i64>) -> RecordReading {
        RecordReading::Parsed(claude_activity::RecordEvidence {
            status: status.to_string(),
            status_updated_at_ms: None,
            last_message_ms: msg_age_min.map(|m| ACT_NOW - m * 60_000),
            session_id: None,
        })
    }

    /// One process per census class plus extras, so every class and every
    /// record shape is represented.
    fn activity_report() -> TrackingHealthReport {
        TrackingHealthReport {
            checked_at_ms: ACT_NOW,
            live_claude_total: 9,
            tracked_open_total: 3,
            terminal_hosted: vec![
                wind_down_proc(1, Some("s1"), Some("working"), false, false), // pane: working
                wind_down_proc(2, Some("s2"), Some("finished"), false, false), // pane: idle
                wind_down_proc(3, Some("s1"), None, true, false),             // nested: record
                // An idle pane, but a live child (a days-old MCP shim) vetoes
                // pane-idle WITHOUT counting as work: the record decides.
                wind_down_proc(4, Some("s4"), Some("working"), false, true),
            ],
            ai_plane: vec![wind_down_proc(5, None, None, false, false)],
            headless_exempt: vec![
                wind_down_proc(6, None, None, false, false),
                wind_down_proc(7, None, None, false, false),
            ],
            live_untracked: vec![
                wind_down_proc(8, None, None, false, false),
                wind_down_proc(9, None, None, false, false),
            ],
            tracked_dead: vec![],
            holder_hosted: vec![],
            holder_panes: vec![],
            holder_census_error: None,
            undecided: Vec::new(),
        }
    }

    fn activity_evidence() -> ActivityEvidence {
        ActivityEvidence {
            pane_by_pid: [
                (
                    1,
                    TerminalObservation {
                        sideband: Sideband::NeverReported,
                        grid: GridIdle::Busy {
                            evidence: qontinui_runner_lib::wind_down::GridBusyEvidence::Screen(
                                qontinui_runner_lib::looping_agent::idle::IdleVeto::NoPrompt,
                            ),
                        },
                        prompt: qontinui_runner_lib::wind_down::PromptScreen::Ready,
                        screen_quiet_since_ms: Some(1_000),
                        last_input_at_ms: None,
                    },
                ),
                (
                    2,
                    TerminalObservation {
                        sideband: Sideband::Reported {
                            state: qontinui_runner_lib::wind_down::SidebandState::NotWorking,
                            set_at_ms: 1,
                        },
                        grid: GridIdle::Idle { since_ms: 1 },
                        prompt: qontinui_runner_lib::wind_down::PromptScreen::Ready,
                        screen_quiet_since_ms: Some(1_000),
                        last_input_at_ms: None,
                    },
                ),
                (
                    4,
                    TerminalObservation {
                        sideband: Sideband::Reported {
                            state: qontinui_runner_lib::wind_down::SidebandState::NotWorking,
                            set_at_ms: 1,
                        },
                        grid: GridIdle::Idle { since_ms: 1 },
                        prompt: qontinui_runner_lib::wind_down::PromptScreen::Ready,
                        screen_quiet_since_ms: Some(1_000),
                        last_input_at_ms: None,
                    },
                ),
            ]
            .into(),
            records: [
                // pid 1 and 2: the pane decides, whatever the record says.
                (1, act_record("idle", None)),
                (2, act_record("busy", Some(1))),
                (3, act_record("busy", Some(2))),       // working
                (4, act_record("waiting", None)),       // idle
                (5, act_record("shell", Some(600))),    // stale
                (6, RecordReading::Unparseable),        // unknown
                (7, act_record("compacting", Some(1))), // unknown status
                (8, RecordReading::Ambiguous),          // unknown
                                                        // pid 9: no record at all — unknown.
            ]
            .into(),
            now_ms: ACT_NOW,
        }
    }

    #[test]
    fn by_activity_classifies_every_census_class_and_sums_to_total() {
        let report = activity_report();
        let totals = live_claude_totals_observed(&report, &activity_evidence());
        assert_eq!(
            totals.by_activity,
            ActivityCounts {
                working: 2, // pid 1 (pane grid busy), pid 3 (busy + recent message)
                idle: 2, // pid 2 (pane idle beats a busy record), pid 4 (child-vetoed pane, waiting record)
                stale: 1, // pid 5 (shell, silent 10 h)
                unknown: 4, // pids 6-9: unparseable, unknown status, ambiguous, missing
            }
        );
        assert_eq!(totals.by_activity.sum(), totals.total);
        assert_eq!(totals.total, 9);
    }

    #[test]
    fn by_activity_with_no_evidence_is_all_unknown_never_idle() {
        let report = activity_report();
        let totals = live_claude_totals_from(&report);
        assert_eq!(
            totals.by_activity,
            ActivityCounts {
                unknown: 9,
                ..ActivityCounts::default()
            }
        );
        assert_eq!(totals.by_activity.sum(), totals.total);
        // And on an empty box every cell is zero, still summing to total.
        let empty = live_claude_totals_from(&empty_report(ACT_NOW));
        assert_eq!(empty.by_activity, ActivityCounts::default());
        assert_eq!(empty.by_activity.sum(), empty.total);
    }

    #[test]
    fn by_activity_does_not_move_any_other_count_or_the_verdict() {
        let report = activity_report();
        let plain = live_claude_totals_from(&report);
        let observed = live_claude_totals_observed(&report, &activity_evidence());
        assert_eq!(
            LiveClaudeTotals {
                by_activity: plain.by_activity,
                ..observed.clone()
            },
            plain,
            "only by_activity may differ"
        );

        // An all-idle box that is still blocking stays unsafe: the verdict
        // reads `blocking`, never `by_activity`.
        let one = TrackingHealthReport {
            live_claude_total: 1,
            terminal_hosted: vec![wind_down_proc(1, Some("s1"), Some("working"), false, false)],
            ..empty_report(ACT_NOW)
        };
        let idle_everywhere = ActivityEvidence {
            records: [(1, act_record("idle", None))].into(),
            now_ms: ACT_NOW,
            ..ActivityEvidence::default()
        };
        let totals = live_claude_totals_observed(&one, &idle_everywhere);
        assert_eq!(totals.by_activity.idle, 1);
        let v = build_verdict(
            Some(terminal_plane_from(&one, &[], &HashMap::new(), ACT_NOW)),
            Some(headless_plane_from(&one)),
            Some(holder_plane_from(&one)),
            Some(ai_plane_from(&[], &[], ACT_NOW)),
            Some(totals),
            vec![],
            idle_drain(),
            fresh_census(ACT_NOW),
            clean_status_source(),
        );
        assert!(!v.safe_to_restart, "an idle session still dies on restart");
    }

    #[test]
    fn by_activity_serializes_under_live_claude_in_the_modules_snake_case() {
        let report = activity_report();
        let v = build_verdict(
            Some(terminal_plane_from(&report, &[], &HashMap::new(), ACT_NOW)),
            Some(headless_plane_from(&report)),
            Some(holder_plane_from(&report)),
            Some(ai_plane_from(&[], &report.ai_plane, ACT_NOW)),
            Some(live_claude_totals_observed(&report, &activity_evidence())),
            vec![],
            idle_drain(),
            fresh_census(ACT_NOW),
            clean_status_source(),
        );
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(
            json["live_claude"]["by_activity"],
            serde_json::json!({"working": 2, "idle": 2, "stale": 1, "unknown": 4})
        );
        assert!(json["live_claude"].get("byActivity").is_none(), "{json}");
    }

    #[test]
    fn pane_observations_cover_only_observed_top_level_terminal_processes() {
        let report = activity_report();
        let observed = ObservedInputs {
            terminal_by_session: [
                ("s1".to_string(), "t1".to_string()),
                ("s2".to_string(), "t2".to_string()),
                ("s4".to_string(), "t4".to_string()),
            ]
            .into(),
            // t4 was not observed this pass.
            by_terminal: [
                ("t1".to_string(), IDLE_LONG_AGO),
                ("t2".to_string(), TerminalObservation::UNOBSERVABLE),
            ]
            .into(),
            ..ObservedInputs::default()
        };
        let by_pid = pane_observations_by_pid(&report, &observed);
        // pid 3 shares s1's pane but is nested: the pane is not ITS
        // observation. pid 4's pane was never observed: no stand-in entry.
        assert_eq!(
            by_pid,
            [(1, IDLE_LONG_AGO), (2, TerminalObservation::UNOBSERVABLE)].into()
        );
    }

    /// Only processes the pane did NOT decide get a record read (L2): pid 1
    /// (busy grid) and pid 2 (idle pane) are decided; pid 4's idle pane is
    /// vetoed by its child, so it still needs one.
    #[test]
    fn records_are_read_only_for_processes_the_pane_did_not_decide() {
        let report = activity_report();
        let evidence = activity_evidence();
        let pids: Vec<u32> = pids_needing_a_record(&report, &evidence.pane_by_pid, ACT_NOW)
            .into_iter()
            .map(|p| p.pid)
            .collect();
        assert_eq!(pids, vec![3, 4, 5, 6, 7, 8, 9]);
    }

    fn write_record(dir: &std::path::Path, pid: u32, status: &str) {
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        std::fs::write(
            dir.join(format!("sessions/{pid}.json")),
            format!(r#"{{"pid":{pid},"sessionId":"s{pid}","status":"{status}","procStart":"77"}}"#),
        )
        .unwrap();
    }

    fn kernel_agrees(_: u32) -> Option<String> {
        Some("77".to_string())
    }

    /// Review finding 3: one record read per pass. Readings the wind-down
    /// pass already made are reused as-is — the config dirs are not even
    /// consulted when they cover every undecided process.
    #[tokio::test]
    async fn gather_activity_evidence_reuses_the_passs_records() {
        let report = activity_report();
        let prior: HashMap<u32, claude_activity::RecordReading> = (1..=9)
            .map(|pid| (pid, claude_activity::RecordReading::Missing))
            .collect();
        // A panic inside the reader would be swallowed as a `JoinError` by
        // `read_records_bounded`, so the probe records the consult in a flag
        // instead — and a control proves the probe can fire.
        static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
        static CONSULTED: AtomicBool = AtomicBool::new(false);
        let evidence = gather_activity_evidence(
            &report,
            &ObservedInputs::default(),
            prior.clone(),
            || -> Vec<PathBuf> {
                CONSULTED.store(true, Ordering::SeqCst);
                Vec::new()
            },
            kernel_agrees,
            RECORD_READ_TIMEOUT,
            &IN_FLIGHT,
        )
        .await;
        assert!(
            !CONSULTED.load(Ordering::SeqCst),
            "no second read when the pass's read covers every undecided process"
        );
        assert_eq!(evidence.records, prior);

        // Control: drop one undecided pid from the prior read, and the config
        // dirs ARE consulted for it.
        static CONTROL_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
        static CONTROL_CONSULTED: AtomicBool = AtomicBool::new(false);
        let partial: HashMap<u32, claude_activity::RecordReading> = prior
            .iter()
            .filter(|(pid, _)| **pid != 9)
            .map(|(pid, r)| (*pid, r.clone()))
            .collect();
        gather_activity_evidence(
            &report,
            &ObservedInputs::default(),
            partial,
            || -> Vec<PathBuf> {
                CONTROL_CONSULTED.store(true, Ordering::SeqCst);
                Vec::new()
            },
            kernel_agrees,
            RECORD_READ_TIMEOUT,
            &CONTROL_IN_FLIGHT,
        )
        .await;
        assert!(
            CONTROL_CONSULTED.load(Ordering::SeqCst),
            "the probe must be able to observe a consult"
        );
    }

    /// L1: the handler's evidence assembly, end to end against a temp config
    /// dir — pane-decided processes, record-decided ones, and a missing
    /// record, summing to `total`.
    #[tokio::test]
    async fn gather_activity_evidence_reads_records_from_the_given_config_dirs() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".claude-x");
        for pid in [3, 4, 6, 7, 8] {
            write_record(&dir, pid, "idle");
        }
        write_record(&dir, 5, "waiting");
        // pid 9: no record at all.
        let report = activity_report();
        let observed = ObservedInputs {
            terminal_by_session: [
                ("s1".to_string(), "t1".to_string()),
                ("s2".to_string(), "t2".to_string()),
            ]
            .into(),
            by_terminal: [
                (
                    "t1".to_string(),
                    TerminalObservation {
                        sideband: Sideband::NeverReported,
                        grid: GridIdle::Busy {
                            evidence: qontinui_runner_lib::wind_down::GridBusyEvidence::Screen(
                                qontinui_runner_lib::looping_agent::idle::IdleVeto::NoPrompt,
                            ),
                        },
                        prompt: qontinui_runner_lib::wind_down::PromptScreen::Ready,
                        screen_quiet_since_ms: Some(1_000),
                        last_input_at_ms: None,
                    },
                ),
                ("t2".to_string(), IDLE_LONG_AGO),
            ]
            .into(),
            ..ObservedInputs::default()
        };
        static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
        let evidence = gather_activity_evidence(
            &report,
            &observed,
            HashMap::new(),
            move || vec![dir],
            kernel_agrees,
            RECORD_READ_TIMEOUT,
            &IN_FLIGHT,
        )
        .await;
        assert!(
            !evidence.records.contains_key(&1),
            "a pane-decided process is never read"
        );
        let totals = live_claude_totals_observed(&report, &evidence);
        // pid 1 working (busy grid); pid 2's pane never reported a sideband so
        // it falls to the record — none written for it, so unknown; 3-8 idle
        // from their records; 9 missing → unknown.
        assert_eq!(
            totals.by_activity,
            ActivityCounts {
                working: 1,
                idle: 6,
                stale: 0,
                unknown: 2,
            }
        );
        assert_eq!(totals.by_activity.sum(), totals.total);
    }

    /// A `sessions/` dir that exists and cannot be listed: every undecided
    /// process whose record sits there reads `unknown` (its reading is
    /// `Unlisted`, never `Missing`), while the records of a dir that WAS
    /// listed still decide, and the sum holds.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unlistable_sessions_dir_leaves_its_processes_unknown() {
        let root = tempfile::tempdir().unwrap();
        let listed = root.path().join(".claude-x");
        for pid in [3, 4, 5] {
            write_record(&listed, pid, "idle");
        }
        let hidden = root.path().join(".claude-y");
        for pid in 6..=9 {
            write_record(&hidden, pid, "idle");
        }
        let Some(_restore) =
            crate::session::claude_activity::unlistable_fixture::unreadable_sessions_dir(&hidden)
        else {
            return;
        };
        static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
        let report = activity_report();
        let evidence = gather_activity_evidence(
            &report,
            &ObservedInputs::default(),
            HashMap::new(),
            move || vec![listed, hidden],
            kernel_agrees,
            RECORD_READ_TIMEOUT,
            &IN_FLIGHT,
        )
        .await;
        for pid in 6..=9 {
            assert_eq!(evidence.records[&pid], RecordReading::Unlisted, "pid {pid}");
        }
        let totals = live_claude_totals_observed(&report, &evidence);
        // 3-5 idle from the listed dir; 1, 2 have no record anywhere and the
        // hidden dir could hold theirs too; 6-9 sit in the hidden dir.
        assert_eq!(
            totals.by_activity,
            ActivityCounts {
                idle: 3,
                unknown: 6,
                ..ActivityCounts::default()
            }
        );
        assert_eq!(totals.by_activity.sum(), totals.total);
    }

    /// L2: a record read that overruns its budget costs the records — every
    /// undecided process reads `unknown`, never `idle` — and the sum holds.
    /// The kernel read sleeps ONCE, so the abandoned thread ends promptly.
    #[tokio::test]
    async fn a_record_read_that_times_out_leaves_every_undecided_process_unknown() {
        static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
        static SLEPT: AtomicBool = AtomicBool::new(false);
        fn slow_once(_: u32) -> Option<String> {
            if !SLEPT.swap(true, Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Some("77".to_string())
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".claude-x");
        for pid in 1..=9 {
            write_record(&dir, pid, "idle");
        }
        let report = activity_report();
        let evidence = gather_activity_evidence(
            &report,
            &ObservedInputs::default(),
            HashMap::new(),
            move || vec![dir],
            slow_once,
            std::time::Duration::from_millis(20),
            &IN_FLIGHT,
        )
        .await;
        assert!(evidence.records.is_empty());
        let totals = live_claude_totals_observed(&report, &evidence);
        assert_eq!(
            totals.by_activity,
            ActivityCounts {
                unknown: 9,
                ..ActivityCounts::default()
            }
        );
    }

    /// N2: while an abandoned read is still running, a new call does NOT
    /// start another (that would leak a blocking thread per poll on a hung
    /// filesystem) — it reports `unknown` — and once the read ends, reads
    /// resume.
    #[tokio::test]
    async fn only_one_record_read_is_in_flight_at_a_time() {
        static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
        static SLEPT: AtomicBool = AtomicBool::new(false);
        fn slow_once(_: u32) -> Option<String> {
            if !SLEPT.swap(true, Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Some("77".to_string())
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".claude-x");
        for pid in 1..=9 {
            write_record(&dir, pid, "idle");
        }
        let report = activity_report();
        let observed = ObservedInputs::default();
        async fn gather(
            report: &TrackingHealthReport,
            observed: &ObservedInputs,
            dir: &std::path::Path,
            kernel: fn(u32) -> Option<String>,
            timeout_ms: u64,
        ) -> ActivityEvidence {
            gather_activity_evidence(
                report,
                observed,
                HashMap::new(),
                {
                    let dir = dir.to_path_buf();
                    move || vec![dir]
                },
                kernel,
                std::time::Duration::from_millis(timeout_ms),
                &IN_FLIGHT,
            )
            .await
        }

        // 1. Times out; its blocking read is still running.
        assert!(gather(&report, &observed, &dir, slow_once, 20)
            .await
            .records
            .is_empty());
        assert!(
            IN_FLIGHT.load(Ordering::SeqCst),
            "the abandoned read holds the slot"
        );

        // 2. Skipped outright, even with a fast kernel and a generous budget.
        let skipped = gather(&report, &observed, &dir, kernel_agrees, 3_000).await;
        assert!(skipped.records.is_empty());
        assert_eq!(
            live_claude_totals_observed(&report, &skipped)
                .by_activity
                .unknown,
            9
        );

        // 3. Once the abandoned read finishes, the slot is free again.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while IN_FLIGHT.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "the read never ended");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let resumed = gather(&report, &observed, &dir, kernel_agrees, 3_000).await;
        assert_eq!(resumed.records.len(), 9);
        assert_eq!(
            live_claude_totals_observed(&report, &resumed)
                .by_activity
                .idle,
            9
        );
    }

    // ------------------------------------------------------------------
    // Phase 2 of `2026-09-07-health-database-reachable-is-a-connect-probe-
    // not-a-schema-probe`: the AI/task-run plane is reported as unobtainable
    // — never a count, never a silent `0` — whenever `/health`'s `schema_ok`
    // is anything but `Some(true)`.
    // ------------------------------------------------------------------

    #[test]
    fn ai_plane_schema_gate_blocks_on_schema_ok_false() {
        let err = ai_plane_schema_gate(Some(false), Some("missing relation: project.task_runs"))
            .expect_err("schema_ok: false must gate the AI plane");
        assert!(err.contains("database schema unavailable"));
        assert!(err.contains("missing relation: project.task_runs"));
    }

    #[test]
    fn ai_plane_schema_gate_blocks_on_schema_ok_none() {
        // `schema_ok: null` must never be read as safe any more than
        // `schema_ok: false` — both are "not `Some(true)`".
        let err = ai_plane_schema_gate(None, Some("not attempted: reachable=false"))
            .expect_err("schema_ok: null must gate the AI plane, never read as safe");
        assert!(err.contains("database schema unavailable"));
        assert!(err.contains("not attempted: reachable=false"));
    }

    #[test]
    fn ai_plane_schema_gate_names_a_missing_detail_rather_than_panicking() {
        let err = ai_plane_schema_gate(None, None).expect_err("still a gate with no detail string");
        assert!(err.contains("no detail reported"));
    }

    #[test]
    fn ai_plane_schema_gate_passes_only_on_schema_ok_true() {
        assert_eq!(ai_plane_schema_gate(Some(true), None), Ok(()));
    }

    /// End-to-end through `build_verdict`, mirroring exactly what the handler
    /// does with the gate's result: a `schema_ok: Some(false)` must make the
    /// overall verdict unsafe via the SAME fail-closed `unknowns` path every
    /// other unresolved plane uses — never `safe_to_restart: true` beside an
    /// `ai_sessions: null`.
    #[test]
    fn schema_ok_false_forces_the_verdict_unsafe_with_ai_sessions_null() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = empty_report(now_ms);
        let open: Vec<TerminalSessionRecord> = vec![];
        let mut unknowns = Vec::new();
        let ai =
            match ai_plane_schema_gate(Some(false), Some("missing relation: project.task_runs")) {
                Ok(()) => Some(ai_plane_from(&[], &[], now_ms)),
                Err(msg) => {
                    unknowns.push(msg);
                    None
                }
            };
        let v = verdict_from(
            &report,
            &open,
            ai,
            unknowns,
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );

        assert!(
            !v.safe_to_restart,
            "an unobtainable AI plane must never read as safe: {v:?}"
        );
        assert!(
            v.ai_sessions.is_none(),
            "the AI plane must be reported null, never a count"
        );
        assert!(v.reason.contains("database schema unavailable"));
        assert!(v.reason.contains("missing relation: project.task_runs"));
        assert!(serde_json::to_value(&v).unwrap()["ai_sessions"].is_null());
    }

    /// Same end-to-end path, but for `schema_ok: None` (the probe itself could
    /// not run, or `reachable` was not `Some(true)`) — equally unsafe, never
    /// treated as "zero active sessions".
    #[test]
    fn schema_ok_none_forces_the_verdict_unsafe_with_ai_sessions_null() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = empty_report(now_ms);
        let open: Vec<TerminalSessionRecord> = vec![];
        let mut unknowns = Vec::new();
        let ai = match ai_plane_schema_gate(None, Some("not attempted: reachable=unknown")) {
            Ok(()) => Some(ai_plane_from(&[], &[], now_ms)),
            Err(msg) => {
                unknowns.push(msg);
                None
            }
        };
        let v = verdict_from(
            &report,
            &open,
            ai,
            unknowns,
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );

        assert!(
            !v.safe_to_restart,
            "schema_ok: null must never read as safe: {v:?}"
        );
        assert!(v.ai_sessions.is_none());
        assert!(v.reason.contains("database schema unavailable"));
        assert!(v.reason.contains("not attempted: reachable=unknown"));
    }

    /// `schema_ok == Some(true)`: the gate is a no-op, so the AI plane is
    /// built exactly as it was before this change. Smoke-level — the AI
    /// plane's own shaping is already covered by the tests above.
    #[test]
    fn schema_ok_true_leaves_the_ai_plane_unaffected() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = empty_report(now_ms);
        let open: Vec<TerminalSessionRecord> = vec![];
        let mut unknowns = Vec::new();
        let ai = match ai_plane_schema_gate(Some(true), None) {
            Ok(()) => Some(ai_plane_from(&[], &[], now_ms)),
            Err(msg) => {
                unknowns.push(msg);
                None
            }
        };
        let v = verdict_from(
            &report,
            &open,
            ai,
            unknowns,
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );

        assert!(v.safe_to_restart, "{}", v.reason);
        assert!(
            v.ai_sessions.is_some(),
            "schema_ok: true must not gate the AI plane"
        );
        assert_eq!(v.ai_sessions.as_ref().unwrap().count, 0);
    }

    // -----------------------------------------------------------------------
    // The PTY-holder census (plan 2026-09-12 Phase 5, D9)
    // -----------------------------------------------------------------------

    fn holder_census_pane(id: &str, state: HolderPaneState, holder_pid: Option<u32>) -> HolderPane {
        HolderPane {
            pane_id: id.to_string(),
            state,
            holder_pid,
            child_pid: None,
            holder_build: Some("b".into()),
            negotiated_version: None,
            holder_versions: vec![],
            detail: None,
            claude_pids: vec![],
            // A live holder's protection is OBSERVED by the census; these
            // fixtures stand for a holder outside every systemd unit.
            protection: HolderProtection::Protected,
            handoff: PaneHandoff::Unknown,
            handoff_reason: None,
        }
    }

    /// Risk 2: holders outside the runner's subtree — one live pane running
    /// claude (holder 100 → claude 101), one unknown and one incompatible pane
    /// whose trees show nothing. The verdict is UNSAFE, names both, and no
    /// count it emits reads zero for them.
    #[test]
    fn holder_panes_block_the_restart_and_none_reads_as_zero() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[]), (100, &[101])],
            &[(100, now_s), (101, now_s)],
            &[(100, "qontinui-pty-holder"), (101, "claude")],
        );
        let census = crate::session::tracking_health::HolderCensus {
            panes: vec![
                holder_census_pane("live", HolderPaneState::Live, Some(100)),
                holder_census_pane("wedged", HolderPaneState::Unknown, None),
                holder_census_pane("foreign", HolderPaneState::Incompatible, None),
            ],
            error: None,
            verified_terminal_pids: Default::default(),
        };
        let report = evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &census,
        );
        assert!(report.partition_covers_total());

        let v = verdict_from(
            &report,
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(!v.safe_to_restart, "{}", v.reason);
        let totals = v.live_claude.as_ref().unwrap();
        assert_eq!(totals.total, 1);
        assert_eq!(totals.holder_hosted, 1);
        assert_eq!(totals.blocking, 1);
        assert_eq!(totals.holder_unresolved_panes, 2);
        assert_eq!(totals.by_activity.sum(), totals.total);
        let h = v.holder_sessions.as_ref().unwrap();
        assert_eq!((h.count, h.blocking_count, h.root_count), (1, 1, 1));
        assert_eq!(h.panes_total, 3);
        assert_eq!(
            (h.live_panes, h.unknown_panes, h.incompatible_panes),
            (1, 1, 1)
        );
        assert_eq!(h.unresolved_panes, 2);
        assert!(
            !h.drain_covers_these,
            "D3: the drain covers ai_sessions only"
        );
        assert_eq!(DRAIN_COVERS, "ai_sessions only");
        assert!(v.reason.contains("PTY holder"), "{}", v.reason);
        assert!(v.reason.contains("1 unknown"), "{}", v.reason);
        assert!(v.reason.contains("1 incompatible"), "{}", v.reason);

        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["holder_sessions"]["unresolved_panes"], 2);
        assert_eq!(json["live_claude"]["holder_unresolved_panes"], 2);
    }

    /// An unresolved holder pane blocks ON ITS OWN: no live `claude` anywhere
    /// in the partition (`total == 0`), and still unsafe — never "no live
    /// agent sessions in any plane".
    #[test]
    fn an_unanswering_holder_alone_makes_the_restart_unsafe() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        for state in [HolderPaneState::Unknown, HolderPaneState::Incompatible] {
            let report = TrackingHealthReport {
                holder_panes: vec![holder_census_pane("p", state, None)],
                ..empty_report(now_ms)
            };
            assert!(report.partition_covers_total());
            let v = verdict_from(
                &report,
                &[],
                Some(ai_plane_from(&[], &[], now_ms)),
                vec![],
                idle_drain(),
                fresh_census(now_ms),
                now_ms,
            );
            assert!(!v.safe_to_restart, "{state:?}: {}", v.reason);
            assert_eq!(v.live_claude.as_ref().unwrap().total, 0);
            assert_eq!(v.live_claude.as_ref().unwrap().holder_unresolved_panes, 1);
            assert!(!v.reason.contains("no live agent sessions"), "{}", v.reason);
        }

        // A live holder whose pane runs no claude (a plain shell) is not
        // work, exactly as an in-process shell pane is not.
        let shell = TrackingHealthReport {
            holder_panes: vec![holder_census_pane("p", HolderPaneState::Live, Some(9))],
            ..empty_report(now_ms)
        };
        let v = verdict_from(
            &shell,
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(v.safe_to_restart, "{}", v.reason);
    }

    /// A census that could not enumerate the pane directory is UNKNOWN —
    /// never an empty census — and an absent holder plane is too.
    #[test]
    fn an_unreadable_holder_census_is_unknown_not_empty() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let report = TrackingHealthReport {
            holder_census_error: Some("pane dir refused".into()),
            ..empty_report(now_ms)
        };
        let v = verdict_from(
            &report,
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(!v.safe_to_restart);
        assert!(v.reason.starts_with("UNKNOWN"), "{}", v.reason);
        assert!(v.reason.contains("pane dir refused"), "{}", v.reason);

        let empty = empty_report(now_ms);
        let v = build_verdict(
            Some(terminal_plane_from(&empty, &[], &HashMap::new(), now_ms)),
            Some(headless_plane_from(&empty)),
            None,
            Some(ai_plane_from(&[], &[], now_ms)),
            Some(live_claude_totals_from(&empty)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            clean_status_source(),
        );
        assert!(!v.safe_to_restart);
        assert!(v.reason.contains("PTY-holder plane"), "{}", v.reason);
    }

    // -----------------------------------------------------------------------
    // The handoff verdict (plan 2026-10-21 graceful-runner-restart-detaches-
    // holder-panes-instead-of-killing-them, D6 / Phase 3)
    // -----------------------------------------------------------------------

    fn holder_pane_with(
        id: &str,
        holder_pid: u32,
        child_pid: Option<u32>,
        protection: HolderProtection,
    ) -> HolderPane {
        HolderPane {
            child_pid,
            protection,
            ..holder_census_pane(id, HolderPaneState::Live, Some(holder_pid))
        }
    }

    /// One census pass over `snap` with `panes` as the holder census, an
    /// optional tracked terminal (`(terminal_id, pid)`) and optional headless
    /// roots — then the verdict exactly as the handler composes it.
    fn handoff_verdict_over(
        snap: &crate::process_capture::process_tree::ProcessSnapshot,
        panes: Vec<HolderPane>,
        terminals: &[(&str, u32)],
        headless_roots: &[u32],
        unknowns: Vec<String>,
        now_ms: i64,
    ) -> RestartReadiness {
        handoff_verdict_with_status(
            snap,
            panes,
            terminals,
            headless_roots,
            unknowns,
            &HashMap::new(),
            now_ms,
        )
    }

    /// [`handoff_verdict_over`] with coord work statuses (records are
    /// `sess-<index of the terminal>`).
    fn handoff_verdict_with_status(
        snap: &crate::process_capture::process_tree::ProcessSnapshot,
        panes: Vec<HolderPane>,
        terminals: &[(&str, u32)],
        headless_roots: &[u32],
        unknowns: Vec<String>,
        status: &HashMap<String, SessionWorkStatus>,
        now_ms: i64,
    ) -> RestartReadiness {
        let records: Vec<TerminalSessionRecord> = terminals
            .iter()
            .enumerate()
            .map(|(i, (tid, _))| record(&format!("sess-{i}"), tid, now_ms - 60_000))
            .collect();
        let terminal_pids: HashMap<String, u32> = terminals
            .iter()
            .map(|(tid, pid)| (tid.to_string(), *pid))
            .collect();
        let census = crate::session::tracking_health::HolderCensus {
            panes,
            error: None,
            verified_terminal_pids: Default::default(),
        };
        let report = evaluate(
            &crate::terminal::graceful_exit::PaneLook::image_only(snap),
            1,
            &records,
            &terminal_pids,
            &headless_roots.iter().copied().collect(),
            &HashSet::new(),
            &HashMap::new(),
            status,
            now_ms,
            now_ms,
            &census,
        );
        assert!(report.partition_covers_total());
        verdict_from(
            &report,
            &records,
            Some(ai_plane_from(&[], &[], now_ms)),
            unknowns,
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        )
    }

    /// The wire shape: every new field under the spelling a consumer (the
    /// supervisor's handoff gate, `/restart-readiness` docs) reads. A live,
    /// protected holder pane running `claude` keeps `safe_to_restart: false`
    /// — unchanged — while `safe_with_handoff` reads `true`.
    #[test]
    fn handoff_fields_are_served_under_their_wire_names() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[]), (100, &[101])],
            &[(100, now_s), (101, now_s)],
            &[(100, "qontinui-pty-holder"), (101, "claude")],
        );
        let v = handoff_verdict_over(
            &snap,
            vec![holder_pane_with(
                "kept",
                100,
                Some(101),
                HolderProtection::Protected,
            )],
            &[],
            &[],
            vec![],
            now_ms,
        );
        assert!(
            !v.safe_to_restart,
            "the plain verdict is unchanged: {}",
            v.reason
        );
        assert_eq!(v.safe_with_handoff, Some(true));

        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["safe_with_handoff"], true);
        assert_eq!(json["safe_to_restart"], false);
        let hp = &json["holder_sessions"];
        assert_eq!(hp["survivable_by_handoff"], 1);
        assert_eq!(hp["killed_by_handoff"], 0);
        assert_eq!(hp["unknown"], 0);
        let pane = &hp["panes"][0];
        assert_eq!(pane["handoff"], "survivable");
        assert!(pane["handoffReason"].is_null(), "{pane}");
        assert_eq!(pane["protection"], "protected");
        assert_eq!(json["terminal_sessions"]["killed_by_handoff"], 0);
        assert!(BOUNDARY.contains("`safe_with_handoff`"));
        assert!(BOUNDARY.contains("`handoffReason`"));
        assert!(BOUNDARY.contains("`terminal_sessions.killed_by_handoff`"));
        assert!(BOUNDARY.contains("`terminal_sessions.killed_by_handoff_blocking`"));
        assert_eq!(json["terminal_sessions"]["killed_by_handoff_blocking"], 0);
        assert!(
            BOUNDARY.contains("the ONE exception is a HANDOFF restart"),
            "the BOUNDARY names the handoff exception"
        );
    }

    /// An IN-PROCESS terminal pane's `claude` dies on any restart: it makes
    /// `safe_with_handoff` false and is counted in
    /// `terminal_sessions.killed_by_handoff`. A terminal that claims a
    /// HOLDER pane's `claude` is not counted there.
    #[test]
    fn an_in_process_pane_makes_safe_with_handoff_false() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner 1 → shell 5 → claude 10 (in-process, tracked t-5). Holder 100
        // (outside the subtree) → shell 101 → claude 102, tracked t-7 via 101.
        let snap = snap_with(
            &[(1, &[5]), (5, &[10]), (100, &[101]), (101, &[102])],
            &[
                (5, now_s),
                (10, now_s),
                (100, now_s),
                (101, now_s),
                (102, now_s),
            ],
            &[
                (5, "bash"),
                (10, "claude"),
                (100, "qontinui-pty-holder"),
                (101, "bash"),
                (102, "claude"),
            ],
        );
        let panes = vec![holder_pane_with(
            "t-7",
            100,
            Some(101),
            HolderProtection::Protected,
        )];
        let v = handoff_verdict_over(
            &snap,
            panes.clone(),
            &[("t-5", 5), ("t-7", 101)],
            &[],
            vec![],
            now_ms,
        );
        let t = v.terminal_sessions.as_ref().unwrap();
        assert_eq!(t.count, 2, "both are terminal-hosted");
        assert_eq!(t.killed_by_handoff, 1, "only the in-process one");
        assert_eq!(v.holder_sessions.as_ref().unwrap().survivable_by_handoff, 1);
        assert_eq!(v.safe_with_handoff, Some(false), "{}", v.reason);
        assert!(!v.safe_to_restart);

        // Without the in-process pane, the holder-hosted terminal survives.
        let held_only = snap_with(
            &[(1, &[]), (100, &[101]), (101, &[102])],
            &[(100, now_s), (101, now_s), (102, now_s)],
            &[(100, "qontinui-pty-holder"), (101, "bash"), (102, "claude")],
        );
        let v = handoff_verdict_over(
            &held_only,
            panes.clone(),
            &[("t-7", 101)],
            &[],
            vec![],
            now_ms,
        );
        assert_eq!(v.terminal_sessions.as_ref().unwrap().killed_by_handoff, 0);
        assert_eq!(v.safe_with_handoff, Some(true), "{}", v.reason);

        // Rebase review: an UNDECIDED process (in no plane — `safe_to_restart`
        // already refuses on it) is never read as kept by a handoff either.
        let mut undecided = v.live_claude.clone().unwrap();
        undecided.undecided = 1;
        assert!(!safe_with_handoff(
            false,
            v.terminal_sessions.as_ref().unwrap(),
            v.headless_sessions.as_ref().unwrap(),
            v.holder_sessions.as_ref().unwrap(),
            v.ai_sessions.as_ref().unwrap(),
            &undecided,
        ));

        // Review round 1: an in-process `claude` whose session is FINISHED is
        // discounted exactly as `safe_to_restart` discounts it — still counted
        // in `killed_by_handoff` (it does die), but not blocking the handoff.
        let v = handoff_verdict_with_status(
            &snap,
            panes,
            &[("t-5", 5), ("t-7", 101)],
            &[],
            vec![],
            &statuses(&[("sess-0", "finished"), ("sess-1", "working")]),
            now_ms,
        );
        let t = v.terminal_sessions.as_ref().unwrap();
        assert_eq!(t.killed_by_handoff, 1, "the finished one still dies");
        assert_eq!(t.killed_by_handoff_blocking, 0, "but it blocks nothing");
        assert_eq!(v.safe_with_handoff, Some(true), "{}", v.reason);
        assert!(
            !v.safe_to_restart,
            "the holder pane's working claude still blocks a plain restart"
        );
    }

    /// D4: a holder inside a systemd unit cgroup (`Unprotected::Cgroup`)
    /// dies with that unit — `killed` / `unprotected_cgroup`, never
    /// `survivable` — and the handoff verdict is false.
    #[test]
    fn an_unprotected_holder_pane_reads_killed_unprotected_cgroup() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[]), (100, &[101])],
            &[(100, now_s), (101, now_s)],
            &[(100, "qontinui-pty-holder"), (101, "claude")],
        );
        let v = handoff_verdict_over(
            &snap,
            vec![holder_pane_with(
                "doomed",
                100,
                Some(101),
                HolderProtection::UnprotectedCgroup,
            )],
            &[],
            &[],
            vec![],
            now_ms,
        );
        let hp = v.holder_sessions.as_ref().unwrap();
        assert_eq!(hp.panes[0].handoff, PaneHandoff::Killed);
        assert_eq!(
            hp.panes[0].handoff_reason,
            Some(HandoffReason::UnprotectedCgroup)
        );
        assert_eq!(
            (hp.survivable_by_handoff, hp.killed_by_handoff, hp.unknown),
            (0, 1, 0)
        );
        assert_eq!(v.safe_with_handoff, Some(false));
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["holder_sessions"]["panes"][0]["handoff"], "killed");
        assert_eq!(
            json["holder_sessions"]["panes"][0]["handoffReason"],
            "unprotected_cgroup"
        );
        assert_eq!(
            json["holder_sessions"]["panes"][0]["protection"],
            "unprotected_cgroup"
        );
    }

    /// A blocking headless `claude` (a direct child of the runner, which no
    /// handoff reaches) makes `safe_with_handoff` false even when every
    /// holder pane is survivable.
    #[test]
    fn a_blocking_headless_session_makes_safe_with_handoff_false() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[7]), (100, &[101])],
            &[(7, now_s), (100, now_s), (101, now_s)],
            &[(7, "claude"), (100, "qontinui-pty-holder"), (101, "claude")],
        );
        let v = handoff_verdict_over(
            &snap,
            vec![holder_pane_with(
                "kept",
                100,
                Some(101),
                HolderProtection::Protected,
            )],
            &[],
            &[7],
            vec![],
            now_ms,
        );
        assert_eq!(v.headless_sessions.as_ref().unwrap().count, 1);
        assert_eq!(v.holder_sessions.as_ref().unwrap().survivable_by_handoff, 1);
        assert_eq!(v.safe_with_handoff, Some(false), "{}", v.reason);
    }

    /// Unknown inputs: any unresolved plane makes `safe_with_handoff` NULL —
    /// never a default `false` or `true` — and a pane whose protection or
    /// holder could not be observed is `unknown`, never `survivable`.
    #[test]
    fn unknown_inputs_yield_a_null_or_never_survivable_handoff() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[]), (100, &[101])],
            &[(100, now_s), (101, now_s)],
            &[(100, "qontinui-pty-holder"), (101, "claude")],
        );
        let v = handoff_verdict_over(
            &snap,
            vec![holder_pane_with(
                "kept",
                100,
                Some(101),
                HolderProtection::Protected,
            )],
            &[],
            &[],
            vec!["the AI/task-run plane could not be determined".into()],
            now_ms,
        );
        assert_eq!(v.safe_with_handoff, None);
        assert!(serde_json::to_value(&v).unwrap()["safe_with_handoff"].is_null());

        // An absent holder plane is unknown too.
        let empty = empty_report(now_ms);
        let v = build_verdict(
            Some(terminal_plane_from(&empty, &[], &HashMap::new(), now_ms)),
            Some(headless_plane_from(&empty)),
            None,
            Some(ai_plane_from(&[], &[], now_ms)),
            Some(live_claude_totals_from(&empty)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            clean_status_source(),
        );
        assert_eq!(v.safe_with_handoff, None);

        // Unobserved protection on a live holder: `unknown`, and false.
        let v = handoff_verdict_over(
            &snap,
            vec![holder_pane_with(
                "unseen",
                100,
                Some(101),
                HolderProtection::Unknown,
            )],
            &[],
            &[],
            vec![],
            now_ms,
        );
        let hp = v.holder_sessions.as_ref().unwrap();
        assert_eq!(hp.panes[0].handoff, PaneHandoff::Unknown);
        assert_eq!(
            hp.panes[0].handoff_reason,
            Some(HandoffReason::ProtectionUnknown)
        );
        assert_eq!((hp.survivable_by_handoff, hp.unknown), (0, 1));
        assert_eq!(v.safe_with_handoff, Some(false));

        // An unresolved holder (unknown / incompatible) can never be asked
        // to detach: `unknown` / `unresolved_holder`, and false.
        for state in [HolderPaneState::Unknown, HolderPaneState::Incompatible] {
            let report = TrackingHealthReport {
                holder_panes: vec![HolderPane {
                    protection: HolderProtection::Protected,
                    ..holder_census_pane("p", state, None)
                }],
                ..empty_report(now_ms)
            };
            let v = verdict_from(
                &report,
                &[],
                Some(ai_plane_from(&[], &[], now_ms)),
                vec![],
                idle_drain(),
                fresh_census(now_ms),
                now_ms,
            );
            let hp = v.holder_sessions.as_ref().unwrap();
            assert_eq!(hp.panes[0].handoff, PaneHandoff::Unknown, "{state:?}");
            assert_eq!(
                hp.panes[0].handoff_reason,
                Some(HandoffReason::UnresolvedHolder)
            );
            assert_eq!(v.safe_with_handoff, Some(false), "{state:?}");
        }
    }

    /// A safe plain restart is a safe handoff restart (a handoff kills a
    /// subset), and a dead holder's still-running child is `killed`.
    #[test]
    fn safe_to_restart_implies_safe_with_handoff_and_a_dead_holders_child_is_killed() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let v = verdict_from(
            &empty_report(now_ms),
            &[],
            Some(ai_plane_from(&[], &[], now_ms)),
            vec![],
            idle_drain(),
            fresh_census(now_ms),
            now_ms,
        );
        assert!(v.safe_to_restart);
        assert_eq!(v.safe_with_handoff, Some(true));

        let mut dead = holder_census_pane("gone", HolderPaneState::Dead, None);
        dead.child_pid = Some(400);
        let mut over = holder_census_pane("over", HolderPaneState::Dead, None);
        over.child_pid = None;
        let plane = holder_plane_from(&TrackingHealthReport {
            holder_panes: vec![dead, over],
            ..empty_report(now_ms)
        });
        assert_eq!(plane.panes[0].handoff, PaneHandoff::Killed);
        assert_eq!(
            plane.panes[0].handoff_reason,
            Some(HandoffReason::HolderDead)
        );
        assert_eq!(plane.panes[1].handoff, PaneHandoff::NoProcess);
        assert_eq!(
            (
                plane.survivable_by_handoff,
                plane.killed_by_handoff,
                plane.unknown
            ),
            (0, 1, 0)
        );
    }
}
