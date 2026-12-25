//! Session-tracking health check + untracked-backend-spawn counter (plan
//! `2026-07-03-runner-session-tracking-drift-and-guardrails`, Phase 3 items
//! 1–2).
//!
//! ## Why
//!
//! Three prior "spawned but never durably recorded" fixes each patched one
//! call site; nothing detects the NEXT gap. The 2026-07-03 live audit found
//! 9 of 11 live Claude sessions untracked/mis-tracked — discovered only by a
//! manual multi-hour process-tree cross-reference. This module performs that
//! exact cross-reference automatically on a slow interval:
//!
//! - **live-but-untracked** — a live `claude` process in the runner's own
//!   process subtree that no open [`SessionLifecycleStore`] record accounts
//!   for (a restart would silently drop it), and
//! - **tracked-open-but-dead** — an open record whose terminal is gone or
//!   whose subtree no longer contains a live `claude` (a stale row the
//!   liveness poll should have flipped).
//!
//! ## Legitimate headless planes are EXEMPT
//!
//! Two claude planes legitimately run outside the terminal lifecycle store
//! and must not trip the WARN (false-positive alert fatigue is the exact
//! failure mode this plan fights):
//!
//! 1. **WS `LaunchPayload` agent spawns** (`agent_runtime::run_agent_subprocess`
//!    → `spawn_claude_child`, plus the headless gate-continuation arm) —
//!    direct tokio children with no PTY and no `capture_hint` BY DESIGN.
//!    Their child PIDs are registered here via
//!    [`register_headless_claude_pid`] for the child's lifetime.
//! 2. **Headless AI-session / task-run plane** (`ClaudeSession::spawn`,
//!    inline PIDs) — restore rides the task-run DB plane via a
//!    pinned `--session-id <task_run_id>`, not the terminal store. Their PIDs
//!    come from `SessionManager::list_all_with_state()` at check time.
//!
//! Both exemptions are by tracked child PID (each PID's inclusive subtree is
//! subtracted), never by name/cmdline heuristics.
//!
//! **They are exempt from the WARN, not invisible.** [`evaluate`] keeps the two
//! planes APART and reports each by name, alongside the terminal-hosted plane
//! and the unclassified residue — see [`TrackingHealthReport`]. Folding them
//! into one `accounted` set is what let `/restart-readiness` describe nine
//! headless agent children as *"9 terminal-hosted agent sessions"* on a box
//! with zero terminal records (measured 2026-09-07). Exempting a population
//! from an alert must not also erase it from the census a destructive
//! operation is gated on.
//!
//! The decision core ([`evaluate`]) is a pure function over a
//! [`ProcessSnapshot`] + the open records, so it is unit-testable with a
//! synthetic snapshot and a tempdir store — no real processes needed. Process
//! enumeration REUSES `process_capture::process_tree` (one snapshot per tick,
//! same as the liveness poll); no new enumerator.
//!
//! The latest result is held in a module-global (same idiom as the
//! `auth.rs` data-plane counters) and surfaced on `/health` as the
//! `sessionTracking` object via [`health_json`].

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use tracing::{debug, warn};

use crate::process_capture::process_tree::ProcessSnapshot;
use crate::session::session_lifecycle_store::{SessionLifecycleStore, TerminalSessionRecord};
use crate::terminal::graceful_exit::PaneLook;
use crate::terminal::TerminalManager;

/// How often the periodic cross-reference runs.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(600);
/// Boot delay before the first check — lets boot-restore re-open its records
/// and the restored PTYs register, so the first tick doesn't report the
/// restore window itself as drift.
const INITIAL_DELAY: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------------------
// Untracked-backend-spawn counter (Phase 3 item 1)
// ---------------------------------------------------------------------------

/// `session_lifecycle_untracked_backend_spawn_total` — total backend-flavored
/// `create_terminal_session_backend` calls that arrived with
/// `capture_hint: None` (i.e. spawns that will NOT be durably recorded and
/// would be silently lost on restart). Same static-`AtomicU64` idiom as
/// `auth.rs::DATA_PLANE_TOTAL`; surfaced on `/health` via [`health_json`].
static UNTRACKED_BACKEND_SPAWN_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Increment the untracked-backend-spawn counter, returning the new total.
/// The caller owns the accompanying `warn!` (it has the spawn context).
pub fn note_untracked_backend_spawn() -> u64 {
    UNTRACKED_BACKEND_SPAWN_TOTAL.fetch_add(1, Ordering::Relaxed) + 1
}

/// Current value of `session_lifecycle_untracked_backend_spawn_total`.
pub fn untracked_backend_spawn_total() -> u64 {
    UNTRACKED_BACKEND_SPAWN_TOTAL.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Headless-plane exemption registry (agent-runtime children)
// ---------------------------------------------------------------------------

/// Live PIDs of headless `claude` children the agent runtime owns directly
/// (WS `LaunchPayload` spawns + the headless gate-continuation arm). These
/// legitimately have no lifecycle record — the spawn loop registers each
/// child for its lifetime so the health check never flags a normal agent run.
static HEADLESS_CLAUDE_PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();

fn headless_pids_cell() -> &'static Mutex<HashSet<u32>> {
    HEADLESS_CLAUDE_PIDS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Mark a headless agent-runtime `claude` child as exempt from the
/// live-but-untracked diff. Pair with [`unregister_headless_claude_pid`] when
/// the child exits (a leaked entry is self-limiting — the PID stops matching
/// a live claude once the process dies).
pub fn register_headless_claude_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    if let Ok(mut g) = headless_pids_cell().lock() {
        g.insert(pid);
    }
}

/// Remove a headless child from the exemption set (its process exited).
pub fn unregister_headless_claude_pid(pid: u32) {
    if let Ok(mut g) = headless_pids_cell().lock() {
        g.remove(&pid);
    }
}

/// Snapshot of the currently-registered headless agent-runtime child PIDs.
pub fn headless_claude_pids() -> HashSet<u32> {
    headless_pids_cell()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// The PTY-holder census (plan 2026-09-12 Phase 5, D9)
// ---------------------------------------------------------------------------

/// What the holder census saw for one pane — the D3 / D13 classification
/// (`qontinui_pty_holder::client::Probe`), one row per `<pane-id>.lock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderPaneState {
    /// The holder answered the handshake in time.
    Live,
    /// The lock is held but no handshake was answered in time — starting,
    /// wedged, unreachable, or a pane this runner is spawning right now.
    /// **Counted and blocking, never absent, never healthy.**
    Unknown,
    /// A live holder that speaks none of this runner's protocol versions
    /// (D15). **Counted and blocking**: this runner cannot drive it, and
    /// nothing proves what it is running.
    Incompatible,
    /// The lock is free: the holder is dead. Its recorded child may still be
    /// alive (the boot sweep reaps it), and if it is a `claude` it is counted
    /// as a process like any other.
    Dead,
}

/// One pane of the holder census, as `GET /restart-readiness` and `/health`
/// report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HolderPane {
    /// The lock file's stem (the terminal id the pane was spawned under).
    pub pane_id: String,
    pub state: HolderPaneState,
    /// The holder's pid: from its `hello_ack` when it answered, else from its
    /// lock record — and then only when the record's start token still
    /// matches that pid (an unverifiable record is kept: fail-closed toward
    /// counting). `None` for a dead holder.
    pub holder_pid: Option<u32>,
    /// The pane's child pid, from the same sources under the same rule. For a
    /// dead holder: kept only while the recorded child is (or cannot be proven
    /// not to be) the same process, and dropped once the record says the
    /// child exited on its own.
    pub child_pid: Option<u32>,
    pub holder_build: Option<String>,
    /// The protocol version negotiated with a live holder.
    pub negotiated_version: Option<u32>,
    /// Every version the holder speaks, where known (an incompatible holder's
    /// answer, or its lock record).
    pub holder_versions: Vec<u32>,
    /// Why the pane is unknown / incompatible / dead, in the census's words.
    pub detail: Option<String>,
    /// The live `claude` processes found in this pane's process tree (the
    /// holder's inclusive subtree plus the child's). Filled by [`evaluate`];
    /// the census itself leaves it empty.
    pub claude_pids: Vec<u32>,
    /// Whether the holder is protected from the runner's own stop (plan
    /// `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
    /// D4/D6). Observed by the census from the LIVE holder
    /// (`crate::terminal::holder_census::holder_protection`), never assumed.
    pub protection: HolderProtection,
    /// What a HANDOFF restart (a graceful close that detaches holder panes
    /// instead of killing them) would do to this pane. Derived from `state`,
    /// `protection` and `child_pid` by [`HolderPane::handoff_verdict`]; kept
    /// in step by [`HolderPane::refresh_handoff`].
    pub handoff: PaneHandoff,
    /// Why `handoff` is `killed` or `unknown`; `null` for `survivable` and
    /// `no_process`.
    pub handoff_reason: Option<HandoffReason>,
}

/// Whether a holder is protected from something the runner's own stop
/// triggers. The Linux spawner's `Unprotected::Cgroup`
/// (`qontinui_pty_holder::spawn`), observed rather than remembered: a plain
/// holder inside a systemd unit's cgroup dies when that unit stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderProtection {
    /// Outside every unit the runner's stop takes down — its own transient
    /// `qontinui-pty-holder-*.scope`, or no systemd unit at all; on Windows
    /// and macOS, by spawn-route construction (no route there leaves a holder
    /// inside the runner's kill domain, so the spawner never reports one).
    Protected,
    /// Shares a systemd unit cgroup with whatever spawned it, and dies when
    /// that unit stops or crash-restarts.
    UnprotectedCgroup,
    /// Not observed: no holder pid, an unreadable `/proc/<pid>/cgroup`, or a
    /// dead holder. **Never read as protected.**
    Unknown,
}

/// What a handoff restart would do to one holder pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneHandoff {
    /// A live, answering holder whose protection is proven: detached, it
    /// keeps its child running across the restart.
    Survivable,
    /// The pane's process dies anyway — see [`HandoffReason`].
    Killed,
    /// Nothing proves either way. **Never counted as survivable.**
    Unknown,
    /// The holder is dead and no recorded child may still be running:
    /// nothing for a handoff to keep or to lose.
    NoProcess,
}

/// Why a pane's handoff is `killed` or `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffReason {
    /// Live holder inside a systemd unit cgroup: dies with that unit (D4).
    UnprotectedCgroup,
    /// The holder is already dead; its still-running child is reaped by the
    /// next boot sweep.
    HolderDead,
    /// The holder is `unknown` or `incompatible`: this runner cannot ask it
    /// to detach.
    UnresolvedHolder,
    /// A live holder whose protection could not be observed.
    ProtectionUnknown,
}

impl HolderPane {
    /// Unknown or incompatible: a pane this runner cannot drive. It blocks a
    /// restart as a PANE, whatever processes the snapshot can see in it.
    pub fn is_unresolved(&self) -> bool {
        matches!(
            self.state,
            HolderPaneState::Unknown | HolderPaneState::Incompatible
        )
    }

    /// What a handoff restart would do to this pane — fail-closed: only a
    /// LIVE holder whose protection is PROVEN is `survivable`.
    pub fn handoff_verdict(&self) -> (PaneHandoff, Option<HandoffReason>) {
        match self.state {
            HolderPaneState::Unknown | HolderPaneState::Incompatible => {
                (PaneHandoff::Unknown, Some(HandoffReason::UnresolvedHolder))
            }
            HolderPaneState::Dead if self.child_pid.is_some() => {
                (PaneHandoff::Killed, Some(HandoffReason::HolderDead))
            }
            HolderPaneState::Dead => (PaneHandoff::NoProcess, None),
            HolderPaneState::Live => match self.protection {
                HolderProtection::Protected => (PaneHandoff::Survivable, None),
                HolderProtection::UnprotectedCgroup => {
                    (PaneHandoff::Killed, Some(HandoffReason::UnprotectedCgroup))
                }
                HolderProtection::Unknown => {
                    (PaneHandoff::Unknown, Some(HandoffReason::ProtectionUnknown))
                }
            },
        }
    }

    /// Re-derive `handoff` / `handoff_reason` from the pane's current facts.
    pub fn refresh_handoff(&mut self) {
        let (handoff, reason) = self.handoff_verdict();
        self.handoff = handoff;
        self.handoff_reason = reason;
    }
}

/// One holder census, taken fresh for the pass it feeds
/// (`crate::terminal::holder_census::take`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderCensus {
    pub panes: Vec<HolderPane>,
    /// The pane directory exists but could not be enumerated (unreadable, or
    /// refused as not private). The census is then UNKNOWN — never empty — and
    /// `/restart-readiness` fails closed on it.
    pub error: Option<String>,
    /// Live terminal pids PROVEN to be a holder's recorded child — the lock
    /// record's `child_start` token matches the live process
    /// (`crate::terminal::holder_census::verified_holder_children`). The
    /// PID-reuse guard's boot-time comparison is replaced by that proof for
    /// these pids ([`pid_reuse_reference`]): a pane adopted after a restart
    /// legitimately predates this boot.
    pub verified_terminal_pids: HashSet<u32>,
}

/// The reference instant for the PID-reuse guard
/// ([`PaneLook::claude_present`]) for terminal pid `pid`.
///
/// Normally this runner's own boot: a terminal root created BEFORE it cannot
/// be a pane this runner spawned, so it is a recycled pid. A pane ADOPTED
/// from its PTY holder after a restart breaks that premise — its child
/// predates the boot by construction (plan 2026-09-12 Phase 5, review F1).
/// For a pid in `verified` (identity proven by its holder's lock record start
/// token) the boot comparison is skipped: `i64::MIN` makes no creation time
/// "earlier". Every other pid keeps the boot guard unchanged.
pub fn pid_reuse_reference(pid: u32, verified: &HashSet<u32>, boot_unix_millis: i64) -> i64 {
    if verified.contains(&pid) {
        i64::MIN
    } else {
        boot_unix_millis
    }
}

/// The session-lifecycle poll's per-record liveness read (`main.rs`): is a
/// live `claude` present under terminal pid `pid` in `look`, and may the poll
/// judge the record on this tick? Returns `(claude_present, snapshot_ok)`.
///
/// An UNDECIDED presence ([`PaneLook::claude_present`] `None` — a `node`/`bun`
/// the session registry could not settle may be the `claude`) reads
/// `snapshot_ok = false`, so `classify` Skips the record and the poll never
/// closes it on that tick; `claude_present` is then `false` only because the
/// tuple needs a value, and nothing reads it.
///
/// `pid` is `0` for a live terminal that reports no pid. No look covers pid
/// 0, so it would read undecided and force `snapshot_ok = false`, and the
/// record would be Skipped on every tick, forever. `claude_present` does not
/// matter for it — `pid_alive(0)` is `false`, so classify reads the terminal
/// dead and Closes — so the only thing that must not happen is forcing
/// `snapshot_ok` false: it is the tick's own snapshot health. (At the base
/// this replaces, root 0 walked the whole table and read `true` when
/// any `claude` ran anywhere; that value was equally unread.)
pub fn poll_claude_presence(
    look: &PaneLook,
    pid: u32,
    reference_unix_millis: i64,
    tick_snapshot_ok: bool,
) -> (bool, bool) {
    if pid == 0 {
        return (false, tick_snapshot_ok);
    }
    match look.claude_present(pid, reference_unix_millis) {
        Some(present) => (present, tick_snapshot_ok),
        None => (false, false),
    }
}

/// The session-lifecycle poll's one look per tick (`main.rs`), with the two
/// facts the tick derives from its table. See [`poll_tick_look`].
pub(crate) struct PollTickLook {
    /// The tick's look: a FRESH process table and Claude Code's session
    /// registry read for the runner's and every live terminal's subtree.
    pub(crate) look: PaneLook,
    /// When the table's read began — a lower bound on every row's
    /// observation — capped at when it was asked for; the ask time when no
    /// read produced the table (`observed_at_ms` 0).
    pub(crate) snap_captured_at_ms: i64,
    /// The table is this tick's and readable ([`ProcessSnapshot::is_unknown`]
    /// is false). When it is not, `classify` Skips every matched record.
    pub(crate) tick_snapshot_ok: bool,
}

/// Take the lifecycle poll's look for one tick: one system-wide look shared by
/// every open record, rooted at the runner and at every live terminal pid in
/// `live_terminal_pids` (a pid of `0` — a terminal that reports none — is not
/// a root), so an npm-installed `claude` (`node … cli.js`) reads present (plan
/// 2026-11-05-npm-installed-claude-is-invisible-…). FRESH, never the memo: the
/// poll closes a record on an ABSENT `claude`.
///
/// Extracted from the poll closure in `main.rs` so a test can drive the poll's
/// own look over a real process table (plan
/// 2026-11-18-runner-npm-claude-liveness-follow-ups-…, Phase 3); the poll is
/// its one non-test caller, and the extraction changes nothing it computes.
pub(crate) async fn poll_tick_look(live_terminal_pids: &[u32]) -> PollTickLook {
    let asked_at_ms = chrono::Utc::now().timestamp_millis();
    let look_roots: Vec<u32> = std::iter::once(std::process::id())
        .chain(live_terminal_pids.iter().copied().filter(|&p| p > 0))
        .collect();
    let look = PaneLook::take_fresh(&look_roots).await;
    let snap = look.snapshot();
    // Stamp the epoch with when the table's read began — a lower bound on
    // every row's observation — not with the time it was asked for. A table
    // no read produced (observed_at_ms 0) is UNKNOWN and records nothing
    // (`tick_snapshot_ok` below).
    let snap_captured_at_ms = if snap.observed_at_ms > 0 {
        snap.observed_at_ms.min(asked_at_ms)
    } else {
        asked_at_ms
    };
    // A totally-empty system parent_map means the snapshot helper failed, and
    // a `stale` one is the last good table, not this tick's → classify Skips
    // every matched record.
    let tick_snapshot_ok = !snap.is_unknown();
    PollTickLook {
        look,
        snap_captured_at_ms,
        tick_snapshot_ok,
    }
}

// ---------------------------------------------------------------------------
// Health-check report
// ---------------------------------------------------------------------------

/// The coord WORK axis for one session — `coord.sessions.session_status`,
/// mirrored runner-side.
///
/// **Orthogonal to liveness by construction.** coord's own definition
/// (`qontinui-coord` `crates/coord/src/sessions.rs`) calls it *"a SECOND,
/// orthogonal axis ALONGSIDE"* [`crate::session::session_lifecycle_store`]'s
/// `state`, noting that a row can be `state=active` AND
/// `session_status=stalled`. The same holds here: a `Finished` session's
/// `claude` PROCESS IS STILL RUNNING — finishing is metadata and never
/// terminates anything (`/finish-session`: *"This never touches the
/// process"*).
///
/// [`Unrecognised`](Self::Unrecognised) exists so a status coord starts
/// serving tomorrow reaches an operator VERBATIM instead of being silently
/// dropped — and, crucially, still BLOCKS. A vocabulary that grows must never
/// be able to grow a new way to say "safe to restart".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWorkStatus {
    Working,
    Blocked,
    Stalled,
    WaitingHuman,
    /// The agent declared its work complete. **The only value that discounts
    /// a live process from the restart verdict.**
    Finished,
    /// A value coord served that this build does not know. Carried onto the
    /// wire as-is; treated as blocking.
    Unrecognised(String),
}

impl SessionWorkStatus {
    /// Total — never fails. Mirrors coord's `SessionStatus::parse`, including
    /// its legacy `"done"` alias for `Finished` (parse-only there too);
    /// anything else becomes [`Self::Unrecognised`] rather than `None`, so the
    /// raw word survives to the response.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "working" => Self::Working,
            "blocked" => Self::Blocked,
            "stalled" => Self::Stalled,
            "waiting_human" => Self::WaitingHuman,
            "finished" => Self::Finished,
            // Legacy alias, accepted by coord's own parser.
            "done" => Self::Finished,
            _ => Self::Unrecognised(raw.trim().to_string()),
        }
    }

    /// The wire word, for the response body.
    pub fn as_wire(&self) -> String {
        match self {
            Self::Working => "working".to_string(),
            Self::Blocked => "blocked".to_string(),
            Self::Stalled => "stalled".to_string(),
            Self::WaitingHuman => "waiting_human".to_string(),
            Self::Finished => "finished".to_string(),
            Self::Unrecognised(raw) => raw.clone(),
        }
    }
}

/// **The whole safety argument, in one total function. FAIL CLOSED.**
///
/// The ONLY input that yields `false` is a status that resolved to
/// [`SessionWorkStatus::Finished`]. Absent (no coord row, coord unreachable,
/// the work axis unset), unrecognised, unattributed (nothing claims the
/// process), ambiguous (two records claim it) and every non-terminal status
/// all yield `true`.
///
/// Absence is never "finished". A permissive default here would let a restart
/// destroy live work while the endpoint said it was safe — which is the exact
/// failure `GET /restart-readiness` exists to prevent.
pub fn blocks_restart(status: Option<&SessionWorkStatus>) -> bool {
    !matches!(status, Some(SessionWorkStatus::Finished))
}

/// Child images that mean a `claude` has WORK in flight: the shells its Bash
/// tool (and a background task started through it) runs under, and a nested
/// `claude` (an agent process it launched). Compared against a child's image
/// after [`normalize_image`].
pub const WORK_CHILD_IMAGES: [&str; 14] = [
    "bash",
    "sh",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "tcsh",
    "csh",
    "pwsh",
    "powershell",
    "cmd",
    "nu",
    "busybox",
    "claude",
];

/// PURE: an image name lowercased, path and `.exe` stripped.
fn normalize_image(image: &str) -> String {
    let base = image
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(image)
        .trim()
        .to_ascii_lowercase();
    base.strip_suffix(".exe")
        .map(str::to_string)
        .unwrap_or(base)
}

/// How soon after its parent `claude` started a child must have started to
/// count as session infrastructure: Claude Code spawns its stdio MCP servers
/// while it boots, before any turn can run a tool.
pub const SESSION_START_CHILD_WINDOW_S: i64 = 60;

/// PURE: does this direct child of a `claude` count as WORK in flight?
///
/// The default is WORK; infrastructure is the exception that has to be
/// earned with positive evidence. A child is infrastructure only when its
/// image is readable, it is not a shell or a nested `claude` (the shells
/// Claude Code's Bash tool runs commands and background tasks under, and an
/// agent process it launched — always work), AND both creation times are
/// known and it started within [`SESSION_START_CHILD_WINDOW_S`] of its parent:
/// the stdio MCP servers a session spawns at boot (every fleet session holds a
/// `coord-mcp-shim.py`), language servers. Anything else — an unreadable
/// image, an unknown creation time, a child spawned later (a directly
/// spawned `rg` or `git`, a job a shell `exec`'d into, an MCP server
/// reconnected mid-session, a node-hosted nested agent) — is work, so the
/// error is always toward keeping the session open.
///
/// A shell is work HERE because this reads one process's image alone. The one
/// shell that is NOT work — `cmd.exe` wrapping a stdio MCP server, which is how
/// Claude Code launches EVERY stdio MCP server on Windows
/// (`cmd /d /s /c "…python3.exe …coord-mcp-shim.py …"`, finding `a1e753fd`; since
/// 2.1.353 `cmd /d /e:on /v:off /s /c "…"`) —
/// is recognised only from the wrapper's own children, over the snapshot, by
/// [`is_mcp_server_shell_wrapper`]; every census reads a `claude`'s children
/// through [`child_signals_work_in`], which applies both.
///
/// Known limits, both in the direction of keeping a session open or of a
/// short-lived misread while a turn is visibly running:
/// - an MCP server launched through `sh -c …` / `bash -c …` (e.g. a
///   hand-written server config) is a shell child and counts as work, so
///   such a session never reads idle — without argv a `bash` wrapping one
///   server cannot be told from the Bash tool's `bash` running one command,
///   so only `cmd` is looked
///   through ([`MCP_WRAPPER_SHELL_IMAGES`]);
/// - an MCP server Claude Code RECONNECTS mid-session starts late and counts
///   as work, wrapped or not: the census carries no argv and no record of the
///   session's configured MCP servers, so nothing here can tell a reconnected
///   server from a tool's job;
/// - a non-shell child a tool starts in the first
///   [`SESSION_START_CHILD_WINDOW_S`] (a direct `rg` from a turn that begins
///   at boot, a job `exec`'d into within the window) reads as infrastructure
///   while it lives, and work running UNDER a boot-time MCP server is not
///   seen, since only direct children are inspected.
///
/// Counting boot-time MCP servers as work made every MCP-equipped session
/// permanently "busy", so wind-down could never rate one idle (plan
/// `2026-10-03-finished-runner-sessions-close-their-window-without-a-drain`,
/// Phase 2 on a temp runner, 2026-10-04). This exemption is about idleness
/// only: `terminal::graceful_exit` still refuses any `claude` holding a child
/// process, these MCP servers included, so an idle session that holds one is
/// still not closed.
///
/// The other discount, a proven-stray wait loop under a FINISHED session,
/// needs argv and is applied after the pass:
/// [`TrackingHealthReport::discount_stray_shells`].
pub fn child_signals_work(
    image: Option<&str>,
    child_created_s: Option<i64>,
    parent_created_s: Option<i64>,
) -> bool {
    let Some(image) = image else {
        return true;
    };
    let name = normalize_image(image);
    if name.is_empty() || WORK_CHILD_IMAGES.contains(&name.as_str()) {
        return true;
    }
    let known = |t: Option<i64>| t.filter(|&s| s > 0);
    match (known(child_created_s), known(parent_created_s)) {
        (Some(child), Some(parent)) => {
            let after = child - parent;
            !(0..=SESSION_START_CHILD_WINDOW_S).contains(&after)
        }
        _ => true,
    }
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl LiveClaudeProcess {
    fn is_finished_with_live_children(&self) -> bool {
        self.has_live_children == Some(true)
            && self.session_status.as_deref()
                == Some(SessionWorkStatus::Finished.as_wire().as_str())
    }
}

/// The shell image Claude Code wraps a stdio MCP server in: on Windows it
/// launches every stdio server as `cmd /d /s /c "<command> <args>"` (since 2.1.353
/// `cmd /d /e:on /v:off /s /c "…"`).
///
/// Deliberately `cmd` alone, not `sh`/`bash`: Claude Code's Bash tool runs
/// commands (and `run_in_background` jobs) under `bash`/`sh` — Git Bash on
/// Windows — and a `bash` holding one `python3` it started in the first minute
/// of a session spawned WITH a prompt is, image for image and second for
/// second, the same tree as a `bash -c` MCP wrapper. Only argv tells them
/// apart, and the census carries none.
///
/// A `cmd` child is NOT always an MCP launch: Claude Code's PowerShell tool
/// runs under one too (`cmd.exe /d /s /c ""…chcp.com" 65001 >nul &
/// "…powershell.exe" …"`, measured as a direct child of `claude`). What keeps
/// a tool shell from reading as infrastructure is the wrapper's grandchild: a
/// `cmd` holding `powershell` holds a shell ([`WORK_CHILD_IMAGES`]), and one
/// holding the launcher's transient `chcp` holds a non-server
/// ([`WRAPPER_NON_SERVER_IMAGES`]) — both read as work.
///
/// Residual, toward closing early: a boot-time `shell: true` spawn of one
/// non-shell program that is NOT an MCP server — a `SessionStart` hook run as
/// `cmd` → `python3 hook.py` — reads as infrastructure while it lives. This
/// predicate does not rule that out (a resumed session's hook runs under a
/// fresh `claude` whose record may already read `finished`); what keeps it
/// from closing such a session is the wind-down grace period, which a hook
/// lasting seconds stays well inside.
pub const MCP_WRAPPER_SHELL_IMAGES: [&str; 1] = ["cmd"];

/// The console host Windows attaches under a console process started from a
/// hidden-console parent: the wrapper's plumbing, never the server.
const CONSOLE_HOST_IMAGES: [&str; 1] = ["conhost"];

/// Grandchildren that prove a `cmd` is NOT wrapping a server: `chcp`, the
/// code-page step Claude Code's PowerShell-tool launcher runs before
/// `powershell` (`cmd` → {`conhost`, `chcp`} is that launcher mid-start). It
/// is `chcp.com`, and [`normalize_image`] strips only `.exe`, so both
/// spellings are listed.
const WRAPPER_NON_SERVER_IMAGES: [&str; 2] = ["chcp", "chcp.com"];

/// PURE: is `kid` (a direct child of the `claude` `parent`) a shell WRAPPING
/// one stdio MCP server Claude Code started while the session booted — and so
/// infrastructure, not work?
///
/// Every condition must be positively read from `snapshot`; any gap is `false`
/// (work), because this feeds the reading that decides whether a session may
/// be wound down:
/// - `kid`'s image is a [`MCP_WRAPPER_SHELL_IMAGES`] shell, and `kid` and
///   `parent` both have known creation times, `kid`'s inside
///   [`SESSION_START_CHILD_WINDOW_S`] of `parent`'s;
/// - leaving out console hosts, `kid` has EXACTLY ONE child, whose image is
///   readable and is neither a shell nor a `claude` ([`WORK_CHILD_IMAGES`]) nor
///   a [`WRAPPER_NON_SERVER_IMAGES`] step: a wrapper holding a shell is a
///   command line (the PowerShell tool's `cmd` → `powershell` among them), one
///   holding `chcp` that same launcher mid-start, one holding a `claude` a
///   nested agent, one holding two processes not a single server's launch, and
///   one holding nothing (no `parent_map` entry) a bare shell;
/// - that one child also has a known creation time inside the window of
///   `parent`;
/// - every console host's image is readable (an unreadable sibling could be
///   anything).
///
/// The measured shape (finding `a1e753fd`: every one of 35-36 finished sessions
/// on a Windows box held by it): `claude` → `cmd.exe` (+1 s) → {`conhost.exe`,
/// `python3.exe` (+1 s)}. Work running UNDER the server is not looked at,
/// exactly as for a server started without a wrapper.
pub fn is_mcp_server_shell_wrapper(kid: u32, parent: u32, snapshot: &ProcessSnapshot) -> bool {
    let known = |pid: u32| {
        snapshot
            .creation_times
            .get(&pid)
            .copied()
            .filter(|&s| s > 0)
    };
    let Some(parent_s) = known(parent) else {
        return false;
    };
    let in_window = |pid: u32| {
        known(pid).is_some_and(|s| (0..=SESSION_START_CHILD_WINDOW_S).contains(&(s - parent_s)))
    };
    let image = |pid: u32| {
        snapshot
            .names
            .get(&pid)
            .map(|n| normalize_image(n))
            .filter(|n| !n.is_empty())
    };
    let Some(wrapper) = image(kid) else {
        return false;
    };
    if !MCP_WRAPPER_SHELL_IMAGES.contains(&wrapper.as_str()) || !in_window(kid) {
        return false;
    }
    let mut server: Option<(u32, String)> = None;
    for &grandkid in snapshot.parent_map.get(&kid).into_iter().flatten() {
        let Some(name) = image(grandkid) else {
            return false;
        };
        if CONSOLE_HOST_IMAGES.contains(&name.as_str()) {
            continue;
        }
        if server.replace((grandkid, name)).is_some() {
            return false;
        }
    }
    server.is_some_and(|(pid, name)| {
        !WORK_CHILD_IMAGES.contains(&name.as_str())
            && !WRAPPER_NON_SERVER_IMAGES.contains(&name.as_str())
            && in_window(pid)
    })
}

/// Does `kid`, a direct child of the `claude` `parent`, count as WORK, read
/// over one snapshot? [`child_signals_work`] on its own image and times, except
/// that a [`is_mcp_server_shell_wrapper`] and Claude Code's proven search
/// helper ([`ProcessSnapshot::search_helpers`]) are infrastructure. The ONE predicate
/// every census and stray pass reads a `claude`'s children through, except that
/// [`TrackingHealthReport::replace_boot_window_for_finished`] replaces its
/// answer for a finished terminal session.
pub fn child_signals_work_in(kid: u32, parent: u32, snapshot: &ProcessSnapshot) -> bool {
    !snapshot.search_helpers.contains(&kid)
        && child_signals_work(
            snapshot.names.get(&kid).map(String::as_str),
            snapshot.creation_times.get(&kid).copied(),
            snapshot.creation_times.get(&parent).copied(),
        )
        && !is_mcp_server_shell_wrapper(kid, parent, snapshot)
}

/// `pid`'s direct children that [`child_signals_work_in`] counts, over one snapshot.
fn work_children(pid: u32, snapshot: &ProcessSnapshot) -> impl Iterator<Item = u32> + '_ {
    snapshot
        .parent_map
        .get(&pid)
        .into_iter()
        .flatten()
        .copied()
        .filter(move |&kid| child_signals_work_in(kid, pid, snapshot))
}

/// One live `claude` process in the runner's inclusive subtree, with every
/// fact about it that the SNAPSHOT already carries.
///
/// Used for all four classes [`evaluate`] partitions the live set into
/// (terminal-hosted, AI plane, headless-exempt, unclassified), so an operator
/// on a HEADLESS box — where there are no terminal panes to look at and
/// `/restart-readiness` is the only window onto the work — can see what is
/// actually running instead of a bare number.
///
/// Every field is derived from the one [`ProcessSnapshot`] the pass already
/// took, plus the injected `cwd_by_pid` map. **Nothing here samples anything
/// over an interval**: this type feeds a single-snapshot endpoint that gates a
/// destructive operation, and a sampler would make it slow without making it
/// more true.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LiveClaudeProcess {
    pub pid: u32,
    /// Parent pid from the snapshot's `parent_map`, when the process appears
    /// as somebody's child. `None` for the subtree root itself, or where the
    /// snapshot could not resolve a parent.
    pub parent_pid: Option<u32>,
    /// Image name from the snapshot (e.g. `claude.exe` on Windows, `comm` on
    /// Unix), when resolved.
    pub image: Option<String>,
    /// Seconds since the process started, from the snapshot's
    /// `creation_times` (epoch SECONDS — normalized here). `None` where the
    /// platform helper could not resolve a creation time (`0`, a `/proc` or
    /// WMI miss) or where the value is in the future (a clock artifact).
    /// NEVER a fabricated age.
    pub age_s: Option<i64>,
    /// Working directory, from `process_tree::working_directories_for_pids`.
    /// On this fleet that is the agent worktree, which is the single most
    /// useful identifier for a headless session. `None` on Windows (a
    /// process's cwd is not exposed by `Win32_Process`) and for any pid whose
    /// `/proc/<pid>/cwd` could not be read.
    pub cwd: Option<String>,
    /// **HINT, NOT A VERDICT.** `Some(true)` iff this pid has at least one
    /// child in the same snapshot that signals WORK — a shell, or a child
    /// whose image could not be read ([`child_signals_work`]). Session
    /// infrastructure (its stdio MCP servers) does not count, and neither does
    /// a proven-stray wait loop under a FINISHED session, which
    /// `stray_wait_shells` then counts instead. A `claude`
    /// mid-tool-call has such a child (the shell running a `cargo`, a `git`);
    /// a `claude` between turns has none and is NOT
    /// therefore idle, abandoned, or safe to kill. Read it as "there is
    /// visibly a child process attached right now", never as "this session is
    /// busy" — and never let it weaken the restart verdict, which counts every
    /// live process regardless.
    ///
    /// `None` means the snapshot could not compute it: the pass did not
    /// enumerate this pid at all (a `/proc` read that failed or raced the
    /// process). It does NOT mean "no children" — that is `Some(false)`, and
    /// conflating the two is what this `Option` exists to prevent. The
    /// distinction is load-bearing downstream: `wind_down::eligibility` turns
    /// `None` into `UnknownReason::ChildrenUnknown` and refuses to call a pane
    /// eligible, per `verification-and-evidence`
    /// `unknown-must-not-render-as-a-default`. Serialized as JSON `null`.
    pub has_live_children: Option<bool>,
    /// True iff this process's parent is ITSELF a counted `claude` in the same
    /// live set — i.e. it is a nested subagent rather than a top-level agent
    /// session. Load-bearing for honest prose: `live_claude_total` is a count
    /// of PROCESSES, and on this fleet one agent session routinely fans out
    /// into several, so "N sessions" over the raw total is wrong by a factor.
    pub nested_under_claude: bool,
    /// The `claude_session_id` this process is attributed to — the key coord
    /// addresses a session by (`claude_code_session_id`). `None` for every
    /// non-terminal-hosted class (nothing attributes them), and `None` where
    /// two different open records claim the same pid: an AMBIGUOUS attribution
    /// is an unknown, and unknowns block. Never a guess.
    pub session_id: Option<String>,
    /// The coord WORK axis for [`Self::session_id`], verbatim as coord served
    /// it. `None` = not resolved — which is UNKNOWN, not "not finished".
    ///
    /// **Always `None` for a nested subagent** ([`Self::nested_under_claude`]),
    /// even when its ancestor's session reads `finished`: nobody declared THIS
    /// process complete, and an inherited declaration is not an observation
    /// about it.
    pub session_status: Option<String>,
    /// When coord's row ENTERED [`Self::session_status`], in unix
    /// MILLISECONDS — coord's `state_started_at`, served as `since` by
    /// `GET /coord/sessions/work-status`. For a `finished` row it is coord's
    /// finish time, which a reader compares against the session's last real
    /// prompt to tell a revived session from one that finished again (plan
    /// `2026-10-23-coord-records-a-session-finished-but-not-when-so-a-revival-cannot-be-told-from-a-re-finish`).
    /// A finished → finished re-finish moves it only on a coord build carrying
    /// that plan's Phase 2; an older coord moves it only when the status
    /// actually changes, so after such a re-finish it can lag the runner's
    /// `finishedAt`.
    ///
    /// `None` = UNKNOWN, never "now" and never "the epoch": it is `None`
    /// wherever [`Self::session_status`] is (a nested subagent, an ambiguous
    /// or absent attribution, an unresolved row, every non-terminal-hosted
    /// process), and also where coord served no parseable `since` (an older
    /// coord). It is the coord time, beside — never instead of — the runner's
    /// own `finishedAt` marker, which stays the resume authority.
    ///
    /// Filled by [`TrackingHealthReport::attach_status_since`]; [`evaluate`]
    /// leaves it `None`. Serialized as JSON `null` when `None`, like
    /// `sessionStatus`, so an absent key means a runner build that predates
    /// the field.
    pub session_status_since: Option<i64>,
    /// Does this process count as work in flight? `true` for every process
    /// except one whose [`Self::session_status`] resolved to exactly
    /// `finished`. See [`blocks_restart`] — this field IS that function's
    /// answer, recorded per process so an operator can see which sessions were
    /// discounted and why.
    ///
    /// ⚠ `false` does NOT mean the process is gone. It is still running, still
    /// holding memory, and a restart will still kill it. It means only that
    /// its session declared its work complete.
    pub blocks_restart: bool,
    /// Wind-down eligibility (plan
    /// `2026-09-13-drained-runner-never-reaches-idle`). Filled for top-level
    /// terminal-hosted processes; `None` — and omitted from the JSON —
    /// everywhere else, including every background census and `/health`.
    ///
    /// ⚠ **NOT a dry run any more.** It was one in Phase 1, when the only
    /// reader was `GET /restart-readiness`. Since Phase 4 the wind-down
    /// executor (`session::wind_down_executor`) reads the same field and ACTS
    /// on it — an `eligible` on a DRAINED device is a session the runner will
    /// graceful-`/exit` on its next tick, and an `eligible` FINISHED terminal
    /// session is one its `finished_close` arm will close without a drain once
    /// its custody is clean. Reading it costs nothing; writing a wrong one
    /// closes a session.
    ///
    /// The two readers still differ, and the difference is the endpoint's, not
    /// this field's: `/restart-readiness` reports whatever the verdict says
    /// whether or not the runner is drained and closes nothing itself, while
    /// the executor applies its own further gates (the drain or the
    /// `finished_close` switch, that arm's custody gate, a wall-clock-jump
    /// quarantine, a per-tick budget, and a re-check immediately before each
    /// close). So `eligible` here is a candidacy, never a prediction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_down: Option<qontinui_runner_lib::wind_down::WindDownView>,
    /// How many proven-stray wait loops were discounted from `has_live_children`
    /// ([`TrackingHealthReport::discount_stray_shells`]), so a row reading "no live
    /// children" above a live `bash` says why. The operator closer's `N stray wait
    /// loop(s)` note; absent when 0.
    #[serde(skip_serializing_if = "is_zero")]
    pub stray_wait_shells: usize,
}

/// An open lifecycle record whose terminal is gone or whose subtree contains
/// no live `claude` — a stale row masquerading as a restorable session.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TrackedDeadRecord {
    pub claude_session_id: String,
    pub terminal_id: String,
    pub title: Option<String>,
}

/// A process in the live universe that may be a live `claude` and may not:
/// its image could be a JS-runtime Claude Code (`node`, `nodejs`, `bun`, or an
/// image the snapshot could not read) and Claude Code's session registry could
/// not settle it ([`crate::terminal::graceful_exit::SubtreeClaudes::undecided`]).
/// An npm-installed `claude` whose `sessions/` dir cannot be listed is exactly
/// this. **Counted in `live_claude_total` and blocking a restart, never in
/// any class and never a zero.**
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UndecidedProcess {
    pub pid: u32,
    pub image: Option<String>,
    /// Why the registry could not settle it.
    pub reason: String,
    /// Another undecided process is its ancestor: it adds no unit of
    /// undecided work of its own (an `npx` server, a test worker of an
    /// undecided `node`), and only the ROOTS are worth a log line.
    pub nested_under_undecided: bool,
}

/// How often a census that STAYS undecided is reported again.
pub const UNDECIDED_REWARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(600);

/// What one [`UndecidedLog::observe_at`] emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndecidedLogLine {
    /// Nothing: the undecided population is unchanged since the last line.
    Silent,
    /// `warn!`: it turned non-empty, or its roots or causes changed.
    Warned,
    /// `warn!` again: unchanged, but undecided for another
    /// [`UNDECIDED_REWARN_INTERVAL`].
    Rewarned,
    /// `info!`: it cleared.
    Cleared,
}

/// The part of an undecided population a log line is keyed on: its ROOTS
/// (undecided processes no other undecided process is an ancestor of) and
/// its distinct causes with each pid taken out. In the stall this exists for
/// (an unlistable `sessions/` dir) short-lived `node` children — `npx` MCP
/// servers, test workers — come and go every pass; keyed on the pid set, the
/// line would repeat on nearly every pass.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UndecidedKey {
    roots: Vec<u32>,
    causes: std::collections::BTreeSet<String>,
}

impl UndecidedKey {
    fn of(undecided: &[UndecidedProcess]) -> Self {
        Self {
            roots: undecided_roots(undecided),
            causes: undecided.iter().map(pid_free_reason).collect(),
        }
    }
}

/// The ROOTS of an undecided population, sorted: the undecided processes no
/// other undecided process is an ancestor of. The one roots computation, for
/// the census log key and the periodic warn.
fn undecided_roots(undecided: &[UndecidedProcess]) -> Vec<u32> {
    let mut roots: Vec<u32> = undecided
        .iter()
        .filter(|u| !u.nested_under_undecided)
        .map(|u| u.pid)
        .collect();
    roots.sort_unstable();
    roots
}

/// `u.reason` with its own pid taken out: the witness names the pid inside
/// the sentence, and the cause — not the pid — is what a reader acts on.
fn pid_free_reason(u: &UndecidedProcess) -> String {
    without_pid_token(&u.reason, u.pid)
}

/// `reason` with every `pid <pid>` TOKEN rewritten to `pid <pid>` literally:
/// only where the word `pid` (not the tail of a longer word) is followed by
/// exactly these digits and then a non-digit. Any other occurrence of the
/// digits — another pid that starts with them, a `5 s` budget, a path
/// number — is part of the cause and is left alone.
fn without_pid_token(reason: &str, pid: u32) -> String {
    let needle = format!("pid {pid}");
    let mut out = String::with_capacity(reason.len());
    let mut copied = 0;
    for (at, _) in reason.match_indices(&needle) {
        let end = at + needle.len();
        let (Some(head), Some(tail)) = (reason.get(..at), reason.get(end..)) else {
            continue;
        };
        let word_start = head
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let digits_end = tail.chars().next().is_none_or(|c| !c.is_ascii_digit());
        if word_start && digits_end {
            out.push_str(reason.get(copied..at).unwrap_or_default());
            out.push_str("pid <pid>");
            copied = end;
        }
    }
    out.push_str(reason.get(copied..).unwrap_or_default());
    out
}

/// Logs the UNDECIDED population a census blocks on — once when it appears,
/// again when its roots or causes change, again every
/// [`UNDECIDED_REWARN_INTERVAL`] while it lasts, and once at `info!` when it
/// clears. The once-per-transition posture of `claude_activity::UnlistableLog`,
/// plus a reminder: a census that stays undecided holds every restart and
/// every wind-down close box-wide, so the stall must stay visible, while a
/// per-pass line would bury the log (`/restart-readiness` answers every Stop
/// turn).
pub struct UndecidedLog {
    /// The key last reported and when, or `None` while nothing is undecided.
    reported: Mutex<Option<(UndecidedKey, std::time::Instant)>>,
    site: &'static str,
    consequence: &'static str,
}

impl UndecidedLog {
    /// `site` names the reader; `consequence` says what an undecided census
    /// costs.
    pub const fn new(site: &'static str, consequence: &'static str) -> Self {
        Self {
            reported: Mutex::new(None),
            site,
            consequence,
        }
    }

    /// [`Self::observe_at`] now.
    pub fn observe(&self, undecided: &[UndecidedProcess]) -> UndecidedLogLine {
        self.observe_at(undecided, std::time::Instant::now())
    }

    /// Record one pass's undecided population as of `now`, and log what
    /// changed (see the type docs).
    pub fn observe_at(
        &self,
        undecided: &[UndecidedProcess],
        now: std::time::Instant,
    ) -> UndecidedLogLine {
        let mut reported = self
            .reported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if undecided.is_empty() {
            if reported.take().is_none() {
                return UndecidedLogLine::Silent;
            }
            tracing::info!(
                "{}: every process the session registry could not settle is now decided",
                self.site
            );
            return UndecidedLogLine::Cleared;
        }
        let key = UndecidedKey::of(undecided);
        let line = match reported.as_ref() {
            Some((last, at)) if *last == key => {
                if now.saturating_duration_since(*at) < UNDECIDED_REWARN_INTERVAL {
                    return UndecidedLogLine::Silent;
                }
                UndecidedLogLine::Rewarned
            }
            _ => UndecidedLogLine::Warned,
        };
        warn!(
            undecided_roots = ?key.roots,
            undecided_total = undecided.len(),
            causes = ?key.causes,
            still = line == UndecidedLogLine::Rewarned,
            "{}: {} process tree(s) may be a live npm-installed `claude` that Claude Code's \
             session registry could not settle — {}",
            self.site,
            key.roots.len(),
            self.consequence
        );
        *reported = Some((key, now));
        line
    }
}

/// Child -> parent, inverted from a parent -> children index. A table read
/// from the OS lists each pid under one parent; should a malformed one list a
/// pid under several, the MINIMUM parent pid wins, so the answer never depends
/// on the map's iteration order. The one inversion: `graceful_exit`'s
/// `parent_index` calls it too.
pub(crate) fn child_to_min_parent(parent_map: &HashMap<u32, Vec<u32>>) -> HashMap<u32, u32> {
    let mut parent_of: HashMap<u32, u32> = HashMap::new();
    for (&parent, kids) in parent_map {
        for &kid in kids {
            parent_of
                .entry(kid)
                .and_modify(|p| *p = (*p).min(parent))
                .or_insert(parent);
        }
    }
    parent_of
}

/// Result of one cross-reference pass.
///
/// ## The live `claude` set is PARTITIONED, not merely filtered
///
/// [`evaluate`] assigns every live `claude` pid in the runner's inclusive
/// subtree to exactly one of four disjoint classes:
///
/// | field | population |
/// |---|---|
/// | [`Self::terminal_hosted`] | claimed by a LIVE tracked terminal's subtree — the terminal-hosted plane |
/// | [`Self::holder_hosted`] | claimed by a PTY holder's pane tree (and by no live tracked terminal) — plan 2026-09-12 Phase 5 |
/// | [`Self::ai_plane`] | claimed by a `SessionManager::list_all_with_state()` root — the AI / task-run plane |
/// | [`Self::headless_exempt`] | claimed by a [`register_headless_claude_pid`] root — agent-runtime headless children |
/// | [`Self::live_untracked`] | claimed by NOTHING — drift, and a restart would drop it silently |
///
/// so `terminal_hosted + holder_hosted + ai_plane + headless_exempt +
/// live_untracked + undecided == live_claude_total`
/// ([`Self::partition_covers_total`]).
///
/// ## A process the registry cannot settle is UNDECIDED, not absent
///
/// A live `claude` is a pid whose image is `claude`, or one Claude Code's own
/// session registry names, whatever its image — an npm-installed Claude Code
/// runs as `node … cli.js` (plan
/// `2026-11-05-npm-installed-claude-is-invisible-to-the-image-only-liveness-checks-outside-the-pane-probe`).
/// A pid whose image could be such a `claude` and which the registry cannot
/// settle (an unlistable `sessions/` dir, an unparseable record, a read that
/// failed) is listed in [`Self::undecided`]: outside the five classes, inside
/// `live_claude_total`, and blocking a restart. A record whose terminal holds
/// no proven `claude` but such a pid is never `tracked_dead`.
///
/// ## The holder census is the fifth source (plan 2026-09-12, D9)
///
/// A pane whose PTY lives in an out-of-process holder (`terminal.pty_holder`)
/// can leave the runner's process subtree — a holder spawned through WMI, or
/// any holder adopted after a runner restart, is no descendant of this
/// process. Walking the runner's subtree alone would then make a restart read
/// "safe" by making those sessions INVISIBLE (the plan's Risk 2). So the live
/// universe is the runner's subtree UNION every holder pane's tree
/// ([`HolderCensus`], taken fresh per pass), and the partition gains
/// [`Self::holder_hosted`]: a holder-held `claude` that no live tracked
/// terminal claims. One that a terminal DOES claim stays terminal-hosted, so
/// the coord work axis (the `finished` discount) still applies to it.
///
/// A pane whose holder cannot be driven — no answer while its lock is held
/// ([`HolderPaneState::Unknown`]), or no common protocol version
/// ([`HolderPaneState::Incompatible`], D15) — is a unit of live work this
/// runner cannot see into. It is listed in [`Self::holder_panes`] and counted
/// by [`Self::holder_unresolved_count`] as a PANE, whatever processes the
/// snapshot shows in it, and it blocks a restart on its own. It never drops
/// out of the report and never reads as zero.
///
/// **Why the split exists.** These were previously merged into one
/// `accounted` set, leaving the report with only a total. `/restart-readiness`
/// then surfaced that total as `terminal_sessions.count` and its reason string
/// called it *"N terminal-hosted agent sessions"* — on a headless box, where
/// `tracked_open_total` is `0` and EVERY live claude is headless-exempt, that
/// is a description of a population that does not exist there, attached to a
/// count of one that does. Measured 2026-09-07: 9 live, 0 tracked records,
/// reason `"9 terminal-hosted agent sessions are live"`, all detail arrays
/// empty. The exemption machinery existed precisely to tell these apart; the
/// report just wasn't carrying the answer forward. Plan
/// `2026-09-07-restart-readiness-counts-headless-exempt-sessions-as-terminal-hosted`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackingHealthReport {
    /// Unix millis when this pass ran.
    pub checked_at_ms: i64,
    /// Total live `claude` PROCESSES found in the runner's inclusive subtree —
    /// the sum of the four classes below, and the number every prior consumer
    /// of this report read. Unchanged in meaning.
    pub live_claude_total: usize,
    /// Total open lifecycle records at check time.
    pub tracked_open_total: usize,
    /// Live claude claimed by a live tracked terminal.
    pub terminal_hosted: Vec<LiveClaudeProcess>,
    /// Live claude claimed by the AI / task-run plane.
    pub ai_plane: Vec<LiveClaudeProcess>,
    /// Live claude claimed by the agent-runtime headless registry.
    pub headless_exempt: Vec<LiveClaudeProcess>,
    /// Live claude nothing claims. **Definition unchanged** by the split:
    /// `live − (terminal ∪ AI ∪ agent-runtime)` is exactly the old
    /// `live − accounted`, because `exempt_root_pids` was precisely the union
    /// of the latter two.
    pub live_untracked: Vec<LiveClaudeProcess>,
    pub tracked_dead: Vec<TrackedDeadRecord>,
    /// Live claude held by a PTY holder's pane and claimed by no live tracked
    /// terminal. See the type docs.
    pub holder_hosted: Vec<LiveClaudeProcess>,
    /// Every pane of the holder census, in every state, with the `claude`
    /// pids found in its tree.
    pub holder_panes: Vec<HolderPane>,
    /// The holder census could not enumerate the pane directory: UNKNOWN,
    /// never an empty census.
    pub holder_census_error: Option<String>,
    /// Processes that may be a live `claude` and may not (see the type docs).
    /// In `live_claude_total`, in no class.
    pub undecided: Vec<UndecidedProcess>,
}

impl TrackingHealthReport {
    pub fn is_clean(&self) -> bool {
        self.live_untracked.is_empty() && self.tracked_dead.is_empty() && self.undecided.is_empty()
    }

    /// The five classes plus [`Self::undecided`] account for every process in
    /// `live_claude_total`, with no pid counted twice and none dropped.
    /// Asserted by the unit tests; a false here would mean the readiness
    /// endpoint is under- or over-reporting live work.
    ///
    /// Also: every `claude` pid found in a holder pane's tree lands in some
    /// class — a holder-held process cannot fall out of the partition.
    pub fn partition_covers_total(&self) -> bool {
        let classes = self.classes();
        let covered: usize = classes.iter().map(|c| c.len()).sum();
        let classified: HashSet<u32> = classes
            .iter()
            .flat_map(|c| c.iter().map(|p| p.pid))
            .collect();
        let undecided: HashSet<u32> = self.undecided.iter().map(|u| u.pid).collect();
        covered + self.undecided.len() == self.live_claude_total
            && classified.len() == covered
            && undecided.len() == self.undecided.len()
            && classified.is_disjoint(&undecided)
            && self
                .holder_panes
                .iter()
                .flat_map(|p| p.claude_pids.iter())
                .all(|pid| classified.contains(pid))
    }

    /// The five process classes, in precedence order.
    pub fn classes(&self) -> [&Vec<LiveClaudeProcess>; 5] {
        [
            &self.terminal_hosted,
            &self.holder_hosted,
            &self.ai_plane,
            &self.headless_exempt,
            &self.live_untracked,
        ]
    }

    /// Stamp [`LiveClaudeProcess::session_status_since`] from
    /// `since_by_session_id` (coord's `since`, unix millis, keyed by
    /// `claude_session_id`) onto every process in every class.
    ///
    /// Keyed on the `session_status` [`evaluate`] already decided, so the time
    /// travels with exactly the status it dates: a process whose status is
    /// `None` — a nested subagent, an ambiguous attribution, an unresolved
    /// row, any non-terminal-hosted process — gets `None` here too, whatever
    /// the map holds, and so does a resolved row the map has no time for.
    /// Overwrites rather than merges, so a second call cannot leave a stale
    /// time beside a status it does not date. Pure; no I/O.
    pub fn attach_status_since(&mut self, since_by_session_id: &HashMap<String, i64>) {
        for class in [
            &mut self.terminal_hosted,
            &mut self.holder_hosted,
            &mut self.ai_plane,
            &mut self.headless_exempt,
            &mut self.live_untracked,
        ] {
            for p in class.iter_mut() {
                p.session_status_since = match (&p.session_status, &p.session_id) {
                    (Some(_), Some(id)) => since_by_session_id.get(id).copied(),
                    _ => None,
                };
            }
        }
    }

    /// The direct children holding a FINISHED process's `has_live_children`
    /// true: what [`crate::session::stray_wait::stray_shells`] is asked about.
    /// Empty wherever no work axis was consulted, so the periodic census never
    /// reads an argv. Pure; no I/O.
    /// Each candidate is `(parent, child)`: the verdict re-checks the parent on its
    /// own fresh process table, so a pid reused since this snapshot is not judged.
    pub fn stray_candidates(&self, snapshot: &ProcessSnapshot) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for p in self.finished_with_live_children() {
            out.extend(work_children(p.pid, snapshot).map(|kid| (p.pid, kid)));
        }
        out
    }

    /// A finished session whose only work children are proven-stray wait loops
    /// has no live children: nothing it started can ever end, and nothing it
    /// owes is running. Every other process keeps its reading, so an unfinished
    /// session held by the same loop stays busy here, and one real child beside
    /// any number of strays keeps a finished one busy too. Pure; no I/O.
    pub fn discount_stray_shells(&mut self, snapshot: &ProcessSnapshot, strays: &HashSet<u32>) {
        for class in [
            &mut self.terminal_hosted,
            &mut self.holder_hosted,
            &mut self.ai_plane,
            &mut self.headless_exempt,
            &mut self.live_untracked,
        ] {
            for p in class.iter_mut() {
                if !p.is_finished_with_live_children() {
                    continue;
                }
                let work: Vec<u32> = work_children(p.pid, snapshot).collect();
                if work.iter().all(|kid| strays.contains(kid)) {
                    p.has_live_children = Some(false);
                    p.stray_wait_shells = work.len();
                }
            }
        }
    }

    /// Read a FINISHED terminal-hosted session's children through
    /// `classify_child` instead of [`child_signals_work`]'s 60 s boot-window
    /// rule (plan `2026-11-04-runner-finished-close-closes-nothing-on-any-box`,
    /// Phase 2b; served `finished-criteria` v11 condition 2).
    ///
    /// For each such session whose children were read at all, EVERY direct child
    /// counts — whatever its image and however early it started — unless it is a
    /// proven stray wait loop (`strays`) or `verdicts` classifies it
    /// [`session_lifecycle::ChildClass::ShimOrPump`] for that session. So
    /// `has_live_children` becomes `Some(false)` only when nothing but shims and
    /// strays is attached, and `Some(true)` for a `Work` or `Unknown` child, a
    /// session `verdicts` holds no verdict for (`None` is the whole read being
    /// UNKNOWN), and a boot-time child the window rule used to wave through.
    /// `stray_wait_shells` counts the strays among the children only while they
    /// are all that holds the session. Any other session keeps the window rule.
    /// Pure; no I/O.
    pub fn replace_boot_window_for_finished(
        &mut self,
        snapshot: &ProcessSnapshot,
        strays: &HashSet<u32>,
        verdicts: Option<&HashMap<u32, session_lifecycle::SessionVerdict>>,
    ) {
        for p in self.terminal_hosted.iter_mut() {
            if p.nested_under_claude
                || p.session_status.as_deref()
                    != Some(SessionWorkStatus::Finished.as_wire().as_str())
                || p.has_live_children.is_none()
            {
                continue;
            }
            let Some(kids) = snapshot.parent_map.get(&p.pid).filter(|k| !k.is_empty()) else {
                continue;
            };
            let verdict = verdicts.and_then(|v| v.get(&p.pid));
            let held_by: Vec<u32> = kids
                .iter()
                .copied()
                .filter(|kid| {
                    !strays.contains(kid)
                        && !verdict.is_some_and(|v| {
                            v.children.iter().any(|c| {
                                c.pid == *kid
                                    && c.class == session_lifecycle::ChildClass::ShimOrPump
                            })
                        })
                })
                .collect();
            if held_by.is_empty() {
                p.has_live_children = Some(false);
                p.stray_wait_shells = kids.iter().filter(|kid| strays.contains(kid)).count();
            } else {
                p.has_live_children = Some(true);
                p.stray_wait_shells = 0;
            }
        }
    }

    fn finished_with_live_children(&self) -> impl Iterator<Item = &LiveClaudeProcess> {
        self.terminal_hosted
            .iter()
            .chain(&self.holder_hosted)
            .chain(&self.ai_plane)
            .chain(&self.headless_exempt)
            .chain(&self.live_untracked)
            .filter(|p| p.is_finished_with_live_children())
    }

    /// Holder panes this runner cannot drive (unknown or incompatible). Each
    /// one blocks a restart; see [`HolderPane::is_unresolved`].
    pub fn holder_unresolved_count(&self) -> usize {
        self.holder_panes
            .iter()
            .filter(|p| p.is_unresolved())
            .count()
    }

    /// Holder panes in `state`.
    pub fn holder_pane_count(&self, state: HolderPaneState) -> usize {
        self.holder_panes
            .iter()
            .filter(|p| p.state == state)
            .count()
    }

    /// Count of entries in `list` that are NOT nested subagents — i.e. the
    /// top-level agent processes, which is the closest honest analogue of
    /// "how many sessions".
    pub fn root_count(list: &[LiveClaudeProcess]) -> usize {
        list.iter().filter(|p| !p.nested_under_claude).count()
    }

    /// Count of entries in `list` that count as WORK IN FLIGHT — everything
    /// except a process whose coord session row reads `finished`.
    pub fn blocking_count(list: &[LiveClaudeProcess]) -> usize {
        list.iter().filter(|p| p.blocks_restart).count()
    }

    /// Count of entries in `list` DISCOUNTED because their session declared
    /// its work finished. The complement of [`Self::blocking_count`], reported
    /// separately so no consumer ever sees one number that hides the other.
    pub fn finished_count(list: &[LiveClaudeProcess]) -> usize {
        list.iter().filter(|p| !p.blocks_restart).count()
    }
}

/// One completed cross-reference pass, plus the open records it was computed
/// against.
///
/// [`compute`] returns the records so an on-demand caller (the
/// `/restart-readiness` verdict, plan
/// `2026-08-29-no-single-answer-to-is-it-safe-to-restart-the-runner` Phase 1)
/// can render a per-session list without re-reading the store — the report
/// alone carries only counts plus the two drift lists.
#[derive(Debug, Clone)]
pub struct TrackingHealthPass {
    pub report: TrackingHealthReport,
    /// The open lifecycle records `report` was cross-referenced against.
    pub open_records: Vec<TerminalSessionRecord>,
}

/// Reference instant for the PID-reuse guard: the runner primary's OWN boot
/// time, captured once and shared by EVERY caller of [`evaluate`].
///
/// ⚠ Read the doc comment on [`PaneLook::claude_present`] before
/// touching this. It is deliberately NOT `now()` and deliberately NOT a
/// per-record `opened_at`: a later record can legitimately reuse an
/// already-running terminal whose PID predates that record, and an
/// `opened_at`-keyed guard falsely flips such live idle sessions to
/// tracked-dead (measured live 2026-07-03: all 9 `trackedDead` were this
/// artifact). Substituting `now()` in an on-demand caller would reintroduce
/// exactly that defect for every session on the box.
///
/// Hoisted out of `run_periodic`'s local so the on-demand `/restart-readiness`
/// pass computes against the identical reference — two passes keyed on
/// different instants could disagree, which is the D1 "second census" failure
/// this plan forbids.
static PRIMARY_BOOT_UNIX_MILLIS: OnceLock<i64> = OnceLock::new();

/// Set the primary-boot reference instant (first writer wins), returning the
/// effective value. Called once from startup (`main.rs` setup) before the API
/// server can serve a readiness request, and again — harmlessly — by
/// [`run_periodic`] so the periodic task still works if startup never set it.
pub fn set_primary_boot_unix_millis(ms: i64) -> i64 {
    *PRIMARY_BOOT_UNIX_MILLIS.get_or_init(|| ms)
}

/// The primary-boot reference instant, or `None` if startup has not set it
/// yet. An on-demand caller MUST treat `None` as UNKNOWN (fail closed) rather
/// than substituting `now()` — see [`PRIMARY_BOOT_UNIX_MILLIS`].
pub fn primary_boot_unix_millis() -> Option<i64> {
    PRIMARY_BOOT_UNIX_MILLIS.get().copied()
}

/// This process generation's boot instant, initializing it to `now()` if
/// startup has not set it (first writer wins, so every caller agrees on one
/// value). The gate-continuation generation stamp and the close observer's
/// prior-generation test (plan
/// `2026-10-03-a-runner-crash-leaves-its-continuations-spawned-forever-…`) key
/// on THIS instant — the same one the PID-reuse guard uses — rather than a
/// second clock. In production startup sets it before any spawn can run.
pub fn primary_boot_unix_millis_or_init() -> i64 {
    set_primary_boot_unix_millis(chrono::Utc::now().timestamp_millis())
}

/// Latest completed report — `/health` reads this; the periodic task is the
/// sole writer. `None` until the first pass completes.
static LATEST: OnceLock<Mutex<Option<TrackingHealthReport>>> = OnceLock::new();

fn latest_cell() -> &'static Mutex<Option<TrackingHealthReport>> {
    LATEST.get_or_init(|| Mutex::new(None))
}

/// Clone of the most recent report, if any pass has completed.
pub fn latest() -> Option<TrackingHealthReport> {
    latest_cell().lock().ok().and_then(|g| g.clone())
}

fn store_latest(report: TrackingHealthReport) {
    if let Ok(mut g) = latest_cell().lock() {
        *g = Some(report);
    }
}

/// The `/health` `sessionTracking` object: last run timestamp + drift counts
/// (fields null before the first pass), plus the untracked-backend-spawn
/// counter (always live — it counts spawns, not checks).
pub fn health_json() -> serde_json::Value {
    let counter = untracked_backend_spawn_total();
    match latest() {
        Some(r) => serde_json::json!({
            "lastCheckAt": r.checked_at_ms,
            "liveClaudeTotal": r.live_claude_total,
            "trackedOpenTotal": r.tracked_open_total,
            "liveUntracked": r.live_untracked.len(),
            "trackedDead": r.tracked_dead.len(),
            "liveUntrackedDetail": r.live_untracked,
            "trackedDeadDetail": r.tracked_dead,
            // The population split (plan
            // `2026-09-07-restart-readiness-counts-headless-exempt-sessions-as-terminal-hosted`).
            // `liveClaudeTotal` above is still the TOTAL; these say what it is
            // made of, so `/health` and `/restart-readiness` agree on shape.
            "terminalHostedTotal": r.terminal_hosted.len(),
            "aiPlaneTotal": r.ai_plane.len(),
            "headlessExemptTotal": r.headless_exempt.len(),
            "headlessExemptDetail": r.headless_exempt,
            // The PTY-holder census (plan 2026-09-12 Phase 5, D9).
            "holderHostedTotal": r.holder_hosted.len(),
            "holderHostedDetail": r.holder_hosted,
            "holderUnresolvedPanes": r.holder_unresolved_count(),
            "holderPanes": r.holder_panes,
            "holderCensusError": r.holder_census_error,
            // Processes the session registry could not settle (plan
            // 2026-11-05-npm-installed-claude-is-invisible-…): in
            // `liveClaudeTotal`, in no class.
            "undecidedTotal": r.undecided.len(),
            "undecidedDetail": r.undecided,
            "untrackedBackendSpawnsTotal": counter,
        }),
        None => serde_json::json!({
            "lastCheckAt": serde_json::Value::Null,
            "liveUntracked": serde_json::Value::Null,
            "trackedDead": serde_json::Value::Null,
            "untrackedBackendSpawnsTotal": counter,
        }),
    }
}

// ---------------------------------------------------------------------------
// Pure decision core
// ---------------------------------------------------------------------------

/// Cross-reference one process snapshot against the open lifecycle records,
/// PARTITIONING every live `claude` into the four classes
/// [`TrackingHealthReport`] documents.
///
/// Pure over its inputs (testable with a synthetic look — no real
/// processes, no filesystem, no clock):
///
/// - `look` is the one process-table snapshot and session-registry read the
///   pass judges by ([`PaneLook`]): a `claude` is a pid whose image is
///   `claude` or one the registry names, whatever its image, so an
///   npm-installed Claude Code (`node … cli.js`) counts. The look must cover
///   `runner_pid`, every holder-pane root and every terminal pid; a root it
///   does not cover reads undecided. Everything else reads `look.snapshot()`.
/// - `runner_pid` roots the "live claude" universe: every live `claude` in
///   its inclusive subtree. A pid there the registry cannot settle is
///   [`TrackingHealthReport::undecided`].
/// - `terminal_pids` maps each LIVE terminal id to its PTY child PID (from
///   `TerminalManager::list()`); a record whose terminal id is absent has no
///   live PTY.
/// - A record is **accounted** when its terminal's subtree has a live claude
///   (per [`PaneLook::claude_present`], including its PID-reuse
///   guard against `primary_boot_unix_millis` — the runner primary's OWN boot
///   time, NEVER a per-record `opened_at`: a later record can legitimately
///   reuse an already-running terminal, whose PID then predates that record's
///   `opened_at` by design, and an `opened_at`-keyed guard falsely flips such
///   live idle sessions to tracked-dead — see the guard fn's doc comment);
///   those claude PIDs become **terminal-hosted**. A record whose terminal
///   holds no proven `claude` but a pid the registry cannot settle is
///   UNDECIDED: never tracked-dead, and that pid joins
///   [`TrackingHealthReport::undecided`]. Every other open record that is not
///   accounted is **tracked-open-but-dead**.
/// - `ai_plane_root_pids` and `agent_runtime_root_pids` are the two legitimate
///   headless planes the module docs name. They were previously ONE
///   `exempt_root_pids` set, and merging them is what left the readiness
///   endpoint unable to say which population was blocking a restart. Each
///   root's inclusive-subtree claude PIDs are claimed by its own class, so a
///   normal agent run still reports no drift AND is now visible by name.
/// - `cwd_by_pid` is injected (resolved by [`compute`] via
///   `process_tree::working_directories_for_pids`) so this stays a pure
///   function — it performs no I/O of its own. An absent pid yields
///   `cwd: None`, never a guess.
/// - `session_status_by_id` is injected the SAME way and for the SAME reason:
///   the coord WORK axis keyed by `claude_session_id`, resolved by the caller
///   (`GET /restart-readiness` → `crate::mcp::session_work_status::fetch`)
///   over a bounded network read this function must never perform. Pass an
///   EMPTY map wherever no status source was consulted — the periodic census
///   does exactly that — and every process then blocks, which is today's
///   behaviour bit-for-bit.
///
/// **The work axis is TERMINAL-HOSTED ONLY.** Only a terminal-hosted process
/// has an open lifecycle record, so only it has a `claude_session_id` coord can
/// be asked about. AI-plane, headless-exempt and unclassified processes get
/// `session_id: None` and therefore block regardless of what the map contains.
/// A pid claimed by two DIFFERENT records is ambiguous and also gets `None` —
/// fail-closed, per [`blocks_restart`].
///
/// **Precedence is fixed and total**: terminal → PTY holder → AI plane →
/// agent-runtime headless → unclassified. A pid claimed by more than one root
/// lands in the first matching class and is never double-counted, so the five
/// vectors sum to `live_claude_total`.
///
/// `holders` is the fresh holder census (plan 2026-09-12 Phase 5, D9). Every
/// pane's tree — its holder's inclusive subtree and its child's — is walked
/// over the SAME snapshot, and the `claude` found there joins the live
/// universe whether or not it descends from `runner_pid`: a holder exists to
/// outlive the runner, so it is routinely not a descendant. A root of `0`,
/// `1` or `runner_pid` itself is never walked (it would claim the whole box,
/// or the runner's own tree). Pass [`HolderCensus::default`] where no census
/// was taken. Terminal wins because a durable lifecycle record is
/// the strongest claim on the box; the residue is deliberately the LAST class,
/// so anything the runner cannot explain is still reported as live work and
/// still blocks a restart.
#[allow(clippy::too_many_arguments)]
pub fn evaluate(
    look: &PaneLook,
    runner_pid: u32,
    open_records: &[TerminalSessionRecord],
    terminal_pids: &HashMap<String, u32>,
    agent_runtime_root_pids: &HashSet<u32>,
    ai_plane_root_pids: &HashSet<u32>,
    cwd_by_pid: &HashMap<u32, String>,
    session_status_by_id: &HashMap<String, SessionWorkStatus>,
    primary_boot_unix_millis: i64,
    now_ms: i64,
    holders: &HolderCensus,
) -> TrackingHealthReport {
    let snapshot = look.snapshot();
    // Pids that may be a live `claude` and may not, first seen first. A pid in
    // the live set is never here (a registry-named or image-proven pid is
    // decided in every subtree it appears in).
    let mut undecided: Vec<UndecidedProcess> = Vec::new();
    let mut undecided_set: HashSet<u32> = HashSet::new();
    let mut note_undecided = |pid: u32, reason: String| {
        if undecided_set.insert(pid) {
            undecided.push(UndecidedProcess {
                pid,
                image: snapshot.names.get(&pid).cloned(),
                reason,
                nested_under_undecided: false,
            });
        }
    };
    // The live `claude`s of `root`'s subtree; its undecided pids are noted.
    // An unread subtree notes its root.
    let mut live_in = |root: u32| -> Vec<u32> {
        match look.claude_reading(root) {
            Ok(reading) => {
                for (pid, why) in reading.undecided {
                    note_undecided(pid, why);
                }
                reading.live
            }
            Err(why) => {
                note_undecided(root, why);
                Vec::new()
            }
        }
    };

    let mut live_claude: Vec<u32> = live_in(runner_pid);
    let mut live_set: HashSet<u32> = live_claude.iter().copied().collect();

    // The fifth source (D9): each holder pane's tree, over the same snapshot.
    // Its `claude` joins the live universe even when it is no descendant of
    // the runner — the case the holder exists for.
    let mut holder_panes: Vec<HolderPane> = holders.panes.clone();
    let mut holder_claimed: HashSet<u32> = HashSet::new();
    for pane in &mut holder_panes {
        let mut pids: Vec<u32> = Vec::new();
        for root in [pane.holder_pid, pane.child_pid].into_iter().flatten() {
            if root <= 1 || root == runner_pid {
                continue;
            }
            for pid in live_in(root) {
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
        }
        for &pid in &pids {
            holder_claimed.insert(pid);
            if live_set.insert(pid) {
                live_claude.push(pid);
            }
        }
        pane.claude_pids = pids;
    }
    let live_set = live_set;

    // Child -> parent, inverted once from the snapshot's parent -> children
    // index. Used only for `parent_pid` / `nested_under_claude` reporting.
    let parent_of = child_to_min_parent(&snapshot.parent_map);

    // A claim is only ever made on a LIVE pid: an undecided pid under a plane
    // root stays undecided (it was noted when the universe was walked, or is
    // noted here when the root lies outside it).
    let mut ai_claimed: HashSet<u32> = HashSet::new();
    for &root in ai_plane_root_pids {
        ai_claimed.extend(live_in(root));
    }
    let mut agent_runtime_claimed: HashSet<u32> = HashSet::new();
    for &root in agent_runtime_root_pids {
        agent_runtime_claimed.extend(live_in(root));
    }

    let mut terminal_claimed: HashSet<u32> = HashSet::new();
    // Which open record claims each terminal-hosted pid — the join key for the
    // coord work axis. A pid claimed by a SECOND, DIFFERENT record is recorded
    // as ambiguous and reports no session id at all: two records disagreeing
    // about who owns a process is an unknown, and unknowns block.
    let mut claim_by_pid: HashMap<u32, String> = HashMap::new();
    let mut ambiguous_pids: HashSet<u32> = HashSet::new();
    let mut tracked_dead: Vec<TrackedDeadRecord> = Vec::new();

    for rec in open_records {
        let alive = match terminal_pids.get(&rec.terminal_id) {
            Some(&pid) => {
                let presence = look.claude_present(
                    pid,
                    pid_reuse_reference(
                        pid,
                        &holders.verified_terminal_pids,
                        primary_boot_unix_millis,
                    ),
                );
                // UNDECIDED: no `claude` is proven in the terminal and some
                // pid there may be one. The record is neither accounted nor
                // dead, and the pids that leave it open are counted (they may
                // lie outside the runner's subtree, where the walk above never
                // saw them).
                let Some(present) = presence else {
                    let _ = live_in(pid);
                    continue;
                };
                // ⚠ The CLAIM is registered whether or not the record is
                // `present`, while `terminal_claimed` (the classification set)
                // stays gated on `present` exactly as before.
                //
                // Why: `present` is `false` for a record whose terminal PID
                // fails the PID-reuse guard, yet that terminal's subtree can
                // still hold a live `claude`. If that pid ALSO sits inside a
                // present record's subtree, gating the claim on `present`
                // would attribute it solely to the present record — and if
                // THAT record reads `finished`, a process belonging to a
                // different session would be silently discounted. Registering
                // the claim unconditionally makes the pid AMBIGUOUS instead,
                // which blocks. Fail-closed beats tidy.
                for claimed in live_in(pid) {
                    if present {
                        terminal_claimed.insert(claimed);
                    }
                    match claim_by_pid.get(&claimed) {
                        Some(existing) if existing != &rec.claude_session_id => {
                            ambiguous_pids.insert(claimed);
                        }
                        Some(_) => {}
                        None => {
                            claim_by_pid.insert(claimed, rec.claude_session_id.clone());
                        }
                    }
                }
                present
            }
            // No live terminal hosts this record at all. Nothing to walk, so
            // no claim can be registered — and a live `claude` belonging to
            // such a record is, by construction, invisible to this join. See
            // `BOUNDARY`.
            None => false,
        };
        if !alive {
            tracked_dead.push(TrackedDeadRecord {
                claude_session_id: rec.claude_session_id.clone(),
                terminal_id: rec.terminal_id.clone(),
                title: rec.title.clone(),
            });
        }
    }

    // `session_id` is `None` for every class but terminal-hosted, and `None`
    // for an ambiguously-claimed pid — so `status` is `None` there too and
    // `blocks_restart` is `true`. Fail-closed falls out of the types.
    let describe = |pid: u32, terminal_hosted: bool| -> LiveClaudeProcess {
        let parent_pid = parent_of.get(&pid).copied();
        let nested_under_claude = parent_pid.map(|p| live_set.contains(&p)).unwrap_or(false);
        let session_id = if terminal_hosted && !ambiguous_pids.contains(&pid) {
            claim_by_pid.get(&pid).cloned()
        } else {
            None
        };
        // ⚠ **A NESTED process is never discounted by its ancestor's
        // declaration.** The claim walk is subtree-wide, so every `claude`
        // under a terminal inherits that terminal's record id — but a nested
        // subagent has no coord row of its own and nobody declared IT
        // finished. `/finish-session` explicitly does not touch the process,
        // so a parent marked finished while a nested `claude` is mid-write
        // must NOT flip the verdict to safe. The attribution is still
        // reported (`session_id` says which session it belongs to); only the
        // DISCOUNT is withheld, so an inherited status reads as UNKNOWN and
        // blocks. Fail-closed: absence of a declaration about THIS process is
        // never "finished".
        let status = if nested_under_claude {
            None
        } else {
            session_id
                .as_deref()
                .and_then(|id| session_status_by_id.get(id))
        };
        LiveClaudeProcess {
            pid,
            parent_pid,
            image: snapshot.names.get(&pid).cloned(),
            age_s: age_s_from_creation(snapshot.creation_times.get(&pid).copied(), now_ms),
            cwd: cwd_by_pid.get(&pid).cloned(),
            // Absence from `parent_map` is ambiguous on its own: a childless
            // process has no entry, and so does a process the snapshot never
            // saw. `creation_times` disambiguates — the Unix and Windows
            // builders both insert one entry per pid they successfully
            // enumerate, so a pid present there was seen and its missing
            // `parent_map` entry genuinely means "no children", while a pid
            // absent there was not seen at all and its children are
            // UNCOMPUTABLE rather than absent.
            has_live_children: snapshot
                .creation_times
                .contains_key(&pid)
                .then(|| work_children(pid, snapshot).next().is_some()),
            nested_under_claude,
            session_status: status.map(|s| s.as_wire()),
            // Filled after the pass by `attach_status_since`, keyed on the
            // `session_status` decided just above — so it can never be set
            // where that is `None`.
            session_status_since: None,
            session_id,
            blocks_restart: blocks_restart(status),
            wind_down: None,
            stray_wait_shells: 0,
        }
    };

    let mut terminal_hosted: Vec<LiveClaudeProcess> = Vec::new();
    let mut holder_hosted: Vec<LiveClaudeProcess> = Vec::new();
    let mut ai_plane: Vec<LiveClaudeProcess> = Vec::new();
    let mut headless_exempt: Vec<LiveClaudeProcess> = Vec::new();
    let mut live_untracked: Vec<LiveClaudeProcess> = Vec::new();

    // Iterate `live_claude` (deterministic BFS order) so the emitted arrays are
    // stable across passes with an unchanged process table.
    for &pid in &live_claude {
        let is_terminal_hosted = terminal_claimed.contains(&pid);
        let entry = describe(pid, is_terminal_hosted);
        if is_terminal_hosted {
            terminal_hosted.push(entry);
        } else if holder_claimed.contains(&pid) {
            holder_hosted.push(entry);
        } else if ai_claimed.contains(&pid) {
            ai_plane.push(entry);
        } else if agent_runtime_claimed.contains(&pid) {
            headless_exempt.push(entry);
        } else {
            live_untracked.push(entry);
        }
    }

    // Defensive: a pid's reading does not depend on the root it was reached
    // from, so no pid should be both live and undecided — but the partition
    // must never count one twice, and live is the reading that blocks too.
    undecided.retain(|u| !live_set.contains(&u.pid));
    let undecided_pids: HashSet<u32> = undecided.iter().map(|u| u.pid).collect();
    for u in &mut undecided {
        let mut seen: HashSet<u32> = HashSet::from([u.pid]);
        let mut ancestor = parent_of.get(&u.pid).copied();
        while let Some(pid) = ancestor {
            if undecided_pids.contains(&pid) {
                u.nested_under_undecided = true;
                break;
            }
            if !seen.insert(pid) {
                break;
            }
            ancestor = parent_of.get(&pid).copied();
        }
    }

    TrackingHealthReport {
        checked_at_ms: now_ms,
        live_claude_total: live_claude.len() + undecided.len(),
        tracked_open_total: open_records.len(),
        terminal_hosted,
        ai_plane,
        headless_exempt,
        live_untracked,
        tracked_dead,
        holder_hosted,
        holder_panes,
        holder_census_error: holders.error.clone(),
        undecided,
    }
}

/// Seconds between a snapshot creation time (epoch SECONDS, `0`/absent when
/// the platform helper could not resolve one) and `now_ms` (epoch MILLIS).
///
/// `None` for an unknown creation time and for a negative result (a process
/// stamped in the future is a clock artifact, not an age). Never fabricates.
fn age_s_from_creation(created_secs: Option<i64>, now_ms: i64) -> Option<i64> {
    let created = created_secs?;
    if created <= 0 {
        return None;
    }
    let age = now_ms / 1000 - created;
    if age < 0 {
        None
    } else {
        Some(age)
    }
}

// ---------------------------------------------------------------------------
// Periodic task
// ---------------------------------------------------------------------------

/// One live cross-reference pass — snapshot the process table, resolve the
/// exempt planes, run [`evaluate`]. **Computes only**: it neither logs a
/// verdict nor publishes to the `latest()` cache.
///
/// This is the single shared body behind both consumers:
///
/// - [`run_periodic`] → [`run_once`], which logs + `store_latest`s the result;
/// - `GET /restart-readiness` (`mcp/restart_readiness.rs`), which calls this
///   directly so its verdict is FRESH rather than up to `CHECK_INTERVAL`
///   (600 s) stale.
///
/// Splitting rather than copying is load-bearing: two counting bodies could
/// disagree, and a readiness verdict that disagrees with `/health` is worse
/// than the buried-but-consistent number it replaces (plan
/// `2026-08-29-no-single-answer-…` D1).
///
/// Returns `None` when the process snapshot helper failed — an empty parent
/// map means "couldn't see the process table", **not** "no drift". Each caller
/// owns the posture for that: the periodic task skips the pass (fail-open,
/// keeping the previous result — same as the liveness poll's
/// `tick_snapshot_ok`), while the readiness endpoint MUST fail closed.
///
/// `session_status_by_id` is passed straight through to [`evaluate`] and is
/// the ONLY way the coord work axis enters a pass. **[`run_periodic`] passes
/// an empty map deliberately**: the background census runs every
/// [`CHECK_INTERVAL`] whether anyone is asking or not, and it must never do
/// network I/O. Only the on-demand `/restart-readiness` path resolves statuses,
/// and it resolves them before calling this.
///
/// `session_status_since_by_id` is the same read's `since` per session (unix
/// millis), applied after [`evaluate`] by
/// [`TrackingHealthReport::attach_status_since`]. It dates only a status this
/// pass resolved, so it is inert beside an empty status map; [`run_periodic`]
/// passes an empty one for the same reason as above.
///
/// **The PTY-holder census runs on every pass, both callers** (plan
/// 2026-09-12 Phase 5, D9): one local-IPC handshake per holder pane, all under
/// one deadline ([`crate::terminal::holder_census::CENSUS_TIMEOUT`]) — local,
/// bounded, and not network I/O. A pass without it would drop every holder
/// pane outside the runner's subtree from the count.
pub async fn compute(
    terminal_manager: &Arc<TerminalManager>,
    store: &Arc<SessionLifecycleStore>,
    session_manager: &Arc<crate::claude_session::SessionManager>,
    primary_boot_unix_millis: i64,
    session_status_by_id: &HashMap<String, SessionWorkStatus>,
    session_status_since_by_id: &HashMap<String, i64>,
) -> Option<TrackingHealthPass> {
    // The PTY-holder census (plan 2026-09-12 Phase 5, D9): FRESH every pass,
    // one answered handshake per holder, all under one deadline. Taken BEFORE
    // the process snapshot so every pid it names is judged against a snapshot
    // at least as new as the answer.
    let mut holders = crate::terminal::holder_census::take(terminal_manager).await;
    let runner_pid = std::process::id();
    let open = store.open_records();
    let terminal_pids: HashMap<String, u32> = terminal_manager
        .list()
        .into_iter()
        .filter_map(|i| i.pid.filter(|&p| p > 0).map(|p| (i.id, p)))
        .collect();

    // The two exempt planes (module docs), kept SEPARATE rather than unioned:
    // agent-runtime headless children (registry) and the AI-session/task-run
    // plane (ClaudeSessions, inline PIDs, workers). Merging them is what left
    // `/restart-readiness` unable to name the population blocking a restart.
    let agent_runtime_roots: HashSet<u32> = headless_claude_pids();
    let ai_plane_roots: HashSet<u32> = session_manager
        .list_all_with_state()
        .into_iter()
        .map(|(_, _, pid)| pid)
        .filter(|&p| p > 0)
        .collect();

    // ONE look for the whole pass: a FRESH process table (never the memo —
    // this pass reports absence) and Claude Code's session registry read for
    // every subtree `evaluate` walks, so an npm-installed `claude` is counted
    // (plan 2026-11-05-npm-installed-claude-is-invisible-…). Its roots are the
    // runner, every holder-pane root (a holder routinely sits outside the
    // runner's subtree), the two exempt planes' roots and every terminal pid.
    let mut roots: Vec<u32> = vec![runner_pid];
    for pane in &holders.panes {
        roots.extend(
            [pane.holder_pid, pane.child_pid]
                .into_iter()
                .flatten()
                .filter(|&root| root > 1 && root != runner_pid),
        );
    }
    roots.extend(agent_runtime_roots.iter().copied());
    roots.extend(ai_plane_roots.iter().copied());
    roots.extend(terminal_pids.values().copied());
    roots.sort_unstable();
    roots.dedup();
    let look = PaneLook::take_fresh(&roots).await;
    if look.snapshot().is_unknown() {
        return None;
    }
    // Review F2: a pane that began spawning after the census walked the pane
    // directory is in neither the census nor (on the WMI route) this
    // snapshot's runner subtree. Every terminal still being built NOW — read
    // after the snapshot — is a counted Unknown row.
    crate::terminal::holder_census::add_in_flight(&mut holders, &terminal_manager.in_flight_ids());

    // Working directories for exactly the live claude pids — the agent
    // worktree, which on a headless box is the only identifier an operator
    // has. TARGETED (≤ tens of pids), fail-open, no subprocess.
    //
    // D1: this is NOT a second census. It is the SAME look over the SAME
    // roots that `evaluate` is handed one line later, so the two walks cannot
    // disagree — they are the same computation, evaluated twice over one look.
    let mut live_pids: Vec<u32> = look
        .claude_reading(runner_pid)
        .map(|r| r.live)
        .unwrap_or_default();
    // The holder panes' `claude` too (the same roots `evaluate` walks), so a
    // holder-hosted process outside the runner's subtree reports its cwd.
    for pane in &holders.panes {
        for root in [pane.holder_pid, pane.child_pid].into_iter().flatten() {
            if root <= 1 || root == runner_pid {
                continue;
            }
            for pid in look
                .claude_reading(root)
                .map(|r| r.live)
                .unwrap_or_default()
            {
                if !live_pids.contains(&pid) {
                    live_pids.push(pid);
                }
            }
        }
    }
    let cwd_by_pid =
        crate::process_capture::process_tree::working_directories_for_pids(&live_pids).await;

    let mut report = evaluate(
        &look,
        runner_pid,
        &open,
        &terminal_pids,
        &agent_runtime_roots,
        &ai_plane_roots,
        &cwd_by_pid,
        session_status_by_id,
        primary_boot_unix_millis,
        chrono::Utc::now().timestamp_millis(),
        &holders,
    );
    report.attach_status_since(session_status_since_by_id);
    // Only a finished session's work children, and only once it reads as held.
    // Bounded inside: a loop can name any path, and this route must still answer.
    let stray_candidates = report.stray_candidates(look.snapshot());
    let mut strays: HashSet<u32> = HashSet::new();
    if !stray_candidates.is_empty() {
        strays = crate::session::stray_wait::stray_shells(stray_candidates).await;
        report.discount_stray_shells(look.snapshot(), &strays);
    }
    // Plan `2026-11-04-runner-finished-close-closes-nothing-on-any-box` Phase 2b:
    // where the `finished_close` arm runs, a finished terminal-hosted session's
    // children are read through `classify_child`, not the 60 s boot-window rule.
    if crate::session::finished_close::current_mode() != crate::settings::FinishedSessionClose::Off
    {
        let verdicts = crate::session::classify_finished::judge_finished(
            &report.terminal_hosted,
            look.snapshot(),
        )
        .await;
        report.replace_boot_window_for_finished(look.snapshot(), &strays, verdicts.as_ref());
    }

    Some(TrackingHealthPass {
        report,
        open_records: open,
    })
}

/// One live pass for the PERIODIC task: [`compute`], then log + publish.
/// Skips (keeping the previous result) when the snapshot helper failed — an
/// empty parent map means "couldn't see the process table", not "no drift"
/// (same posture as the liveness poll's `tick_snapshot_ok`).
async fn run_once(
    terminal_manager: &Arc<TerminalManager>,
    store: &Arc<SessionLifecycleStore>,
    session_manager: &Arc<crate::claude_session::SessionManager>,
    primary_boot_unix_millis: i64,
) {
    // When this census was observed: the systemd watchdog gate ages and
    // orders the readiness snapshot by it (plan 2026-10-19 Phase 2b).
    let observed_at = std::time::Instant::now();
    let Some(pass) = compute(
        terminal_manager,
        store,
        session_manager,
        primary_boot_unix_millis,
        // The periodic census never consults coord: an EMPTY map means every
        // live process blocks, which is exactly what this task reported before
        // the work axis existed. `/health`'s numbers are unchanged, and this
        // 600 s task does no network I/O.
        &HashMap::new(),
        &HashMap::new(),
    )
    .await
    else {
        debug!("session tracking health: process snapshot unavailable — skipping this pass");
        return;
    };
    let report = pass.report;

    if report.is_clean() {
        debug!(
            live_claude = report.live_claude_total,
            tracked_open = report.tracked_open_total,
            "session tracking health: clean"
        );
    }
    if !report.undecided.is_empty() {
        let roots = undecided_roots(&report.undecided);
        warn!(
            undecided_roots = ?roots,
            undecided_total = report.undecided.len(),
            undecided_root_count = roots.len(),
            live_claude_total = report.live_claude_total,
            "session tracking health: UNDECIDED — processes that may be a live npm-installed \
             `claude` the session registry could not settle (a restart would be refused)"
        );
    }
    if !report.live_untracked.is_empty() || !report.tracked_dead.is_empty() {
        let untracked_pids: Vec<u32> = report.live_untracked.iter().map(|p| p.pid).collect();
        let dead_sessions: Vec<&str> = report
            .tracked_dead
            .iter()
            .map(|d| d.claude_session_id.as_str())
            .collect();
        warn!(
            live_untracked = report.live_untracked.len(),
            tracked_dead = report.tracked_dead.len(),
            live_claude_total = report.live_claude_total,
            tracked_open_total = report.tracked_open_total,
            untracked_pids = ?untracked_pids,
            dead_sessions = ?dead_sessions,
            "session tracking health: DRIFT — live claude sessions not durably tracked \
             (would be lost on restart) and/or stale open records"
        );
    }
    if report.holder_unresolved_count() > 0 || report.holder_census_error.is_some() {
        let unresolved: Vec<&str> = report
            .holder_panes
            .iter()
            .filter(|p| p.is_unresolved())
            .map(|p| p.pane_id.as_str())
            .collect();
        warn!(
            holder_unresolved = unresolved.len(),
            unresolved_panes = ?unresolved,
            census_error = ?report.holder_census_error,
            "session tracking health: PTY holder panes this runner cannot drive (unknown or \
             incompatible), or a holder census that could not be taken"
        );
    }

    // The last-good readiness snapshot the systemd watchdog gate reads from
    // its own OS thread (plan 2026-10-19 Phase 2b, `crate::sd_notify`).
    crate::sd_notify::publish_census_report(&report, observed_at);
    store_latest(report);
}

/// Detached periodic health check — spawned once at startup alongside the
/// liveness poll (main.rs setup). Runs forever; every pass is fail-open.
pub async fn run_periodic(
    terminal_manager: Arc<TerminalManager>,
    store: Arc<SessionLifecycleStore>,
    session_manager: Arc<crate::claude_session::SessionManager>,
) {
    // Reference instant for the PID-reuse guard: this primary's own boot time,
    // NOT a per-record `opened_at`. Same idiom as the liveness poll in main.rs;
    // see the doc comment on `PaneLook::claude_present` for the
    // incident writeup (2026-07-03).
    //
    // Now shared via the process-global `OnceLock` so the on-demand
    // `/restart-readiness` pass keys on the IDENTICAL instant. Startup sets it
    // before the API server binds; this `get_or_init` is the fallback for a
    // build/path where it didn't, and is a no-op when it did.
    let primary_boot_unix_millis =
        set_primary_boot_unix_millis(chrono::Utc::now().timestamp_millis());
    tokio::time::sleep(INITIAL_DELAY).await;
    loop {
        run_once(
            &terminal_manager,
            &store,
            &session_manager,
            primary_boot_unix_millis,
        )
        .await;
        tokio::time::sleep(CHECK_INTERVAL).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn snap_with(
        parent_map: &[(u32, &[u32])],
        creation: &[(u32, i64)],
        names: &[(u32, &str)],
    ) -> ProcessSnapshot {
        let mut s = ProcessSnapshot::default();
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
            gate_dispatched_at: None,
        }
    }

    /// A minimal [`LiveClaudeProcess`] for tests that only care about the pid.
    fn proc_entry(pid: u32) -> LiveClaudeProcess {
        LiveClaudeProcess {
            pid,
            parent_pid: None,
            image: Some("claude".to_string()),
            age_s: None,
            cwd: None,
            has_live_children: Some(false),
            nested_under_claude: false,
            session_id: None,
            session_status: None,
            session_status_since: None,
            blocks_restart: true,
            wind_down: None,
            stray_wait_shells: 0,
        }
    }

    /// Reusable tempdir-based store harness: open records flow through a real
    /// `SessionLifecycleStore` so the test exercises the same read path
    /// (`open_records`) the live task uses.
    fn store_with(
        records: &[TerminalSessionRecord],
    ) -> (Arc<SessionLifecycleStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        for rec in records {
            store.record_open(rec.clone());
        }
        (store, dir)
    }

    /// Fixture: runner (pid 1) → shell 5 → claude 10 (tracked, "t-5"), and a
    /// stray claude 20 directly under the runner with no record. Creation
    /// times sit at `now` so the PID-reuse guard is a no-op.
    #[test]
    fn detects_live_untracked_claude() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[5, 20]), (5, &[10])],
            &[(5, now_s), (10, now_s), (20, now_s)],
            &[
                (5, "powershell.exe"),
                (10, "claude.exe"),
                (20, "claude.exe"),
            ],
        );
        let (store, _dir) = store_with(&[record("sess-a", "t-5", now_ms)]);
        let terminal_pids: HashMap<String, u32> = [("t-5".to_string(), 5)].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &store.open_records(),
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
        assert_eq!(report.tracked_open_total, 1);
        assert!(report.tracked_dead.is_empty());
        let untracked: Vec<u32> = report.live_untracked.iter().map(|p| p.pid).collect();
        assert_eq!(untracked, vec![20]);
        assert_eq!(
            report.live_untracked[0].image,
            Some("claude.exe".to_string())
        );
        assert!(report.partition_covers_total());
        assert!(!report.is_clean());
    }

    /// An open record whose terminal id maps to no live PTY, and one whose
    /// PTY subtree has no claude, are both tracked-open-but-dead.
    #[test]
    fn detects_tracked_open_but_dead() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner (1) → bare shell 5 (no claude child anywhere).
        let snap = snap_with(&[(1, &[5])], &[(5, now_s)], &[(5, "powershell.exe")]);
        let (store, _dir) = store_with(&[
            record("sess-gone-terminal", "t-missing", now_ms),
            record("sess-no-claude", "t-5", now_ms),
        ]);
        let terminal_pids: HashMap<String, u32> = [("t-5".to_string(), 5)].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &store.open_records(),
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        assert!(report.live_untracked.is_empty());
        let mut dead: Vec<&str> = report
            .tracked_dead
            .iter()
            .map(|d| d.claude_session_id.as_str())
            .collect();
        dead.sort();
        assert_eq!(dead, vec!["sess-gone-terminal", "sess-no-claude"]);
        assert!(!report.is_clean());
    }

    /// Fully-consistent state: every live claude is accounted for by an open
    /// record, and every open record is alive → clean report. Covers both
    /// session shapes (claude-as-child under a shell, tracked PID *is*
    /// claude).
    #[test]
    fn clean_when_fully_tracked() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[5, 30]), (5, &[10])],
            &[(5, now_s), (10, now_s), (30, now_s)],
            &[(5, "pwsh.exe"), (10, "claude.exe"), (30, "claude.exe")],
        );
        let (store, _dir) = store_with(&[
            record("sess-shell", "t-5", now_ms),
            // Agent shape: the tracked PID itself is claude.
            record("sess-agent", "t-30", now_ms),
        ]);
        let terminal_pids: HashMap<String, u32> =
            [("t-5".to_string(), 5u32), ("t-30".to_string(), 30u32)]
                .into_iter()
                .collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &store.open_records(),
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        assert!(report.is_clean(), "unexpected drift: {report:?}");
        assert_eq!(report.live_claude_total, 2);
        assert_eq!(report.tracked_open_total, 2);
    }

    /// Headless-plane exemption: a claude with no lifecycle record whose PID
    /// (or subtree root) is exempt — an agent-runtime child or an
    /// AI-session/task-run child — must NOT be reported as live-untracked. A
    /// second genuinely-untracked claude in the same pass still is.
    #[test]
    fn exempt_headless_planes_do_not_report_drift() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner (1) → agent claude 40 (exempt, with a nested claude 41 in its
        // subtree), and a stray claude 50 that is NOT exempt.
        let snap = snap_with(
            &[(1, &[40, 50]), (40, &[41])],
            &[(40, now_s), (41, now_s), (50, now_s)],
            &[(40, "claude.exe"), (41, "claude.exe"), (50, "claude.exe")],
        );
        let (store, _dir) = store_with(&[]);
        let exempt: HashSet<u32> = [40].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &store.open_records(),
            &HashMap::new(),
            &exempt,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        // 40 and its subtree member 41 are exempt; only 50 remains.
        let untracked: Vec<u32> = report.live_untracked.iter().map(|p| p.pid).collect();
        assert_eq!(untracked, vec![50]);
        assert!(report.tracked_dead.is_empty());
    }

    /// P3 regression (defect 1): a session whose claude process PREDATES its
    /// record's `opened_at` — a later record opened against an already-running
    /// terminal (reconnect into an existing pane) — must NOT be classified
    /// tracked-dead. The PID-reuse reference is the runner primary's own boot
    /// time; keyed on `opened_at` (the old bug) the guard falsely read the
    /// older PID as recycled and flipped the live idle session to trackedDead
    /// (measured live: all 9 trackedDead were this artifact).
    #[test]
    fn claude_predating_opened_at_is_not_tracked_dead() {
        // Boot at 1_000s (1_000_000ms). Shell 5 + claude 10 created at boot
        // (1_000s). The record against t-5 was opened MUCH later (2_000_000ms).
        let primary_boot_ms = 1_000_000;
        let now_ms = 3_000_000;
        let snap = snap_with(
            &[(1, &[5]), (5, &[10])],
            &[(5, 1_000), (10, 1_000)],
            &[(5, "powershell.exe"), (10, "claude.exe")],
        );
        let (store, _dir) = store_with(&[record("sess-reconnect", "t-5", 2_000_000)]);
        let terminal_pids: HashMap<String, u32> = [("t-5".to_string(), 5)].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &store.open_records(),
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            primary_boot_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        assert!(
            report.tracked_dead.is_empty(),
            "live session falsely tracked-dead: {report:?}"
        );
        assert!(report.live_untracked.is_empty());
        assert!(report.is_clean());
    }

    /// P3 regression (defect 2): a qontinui path-identity shim — image name
    /// `claude.exe`, exe path inside a shim dir — must NOT count toward
    /// `live_claude_total` nor surface as live-untracked, while a real
    /// `claude.exe` at a non-shim path still does.
    #[test]
    fn shim_process_is_not_counted_as_live_claude() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner (1) → shim claude 20 (shim dir) and real stray claude 30.
        let mut snap = snap_with(
            &[(1, &[20, 30])],
            &[(20, now_s), (30, now_s)],
            &[(20, "claude.exe"), (30, "claude.exe")],
        );
        snap.exe_paths.insert(
            20,
            r"C:\Users\x\AppData\Local\Temp\qontinui-identity-t9\claude.exe".to_string(),
        );
        snap.exe_paths.insert(
            30,
            r"C:\Users\x\AppData\Local\Programs\claude\claude.exe".to_string(),
        );
        let (store, _dir) = store_with(&[]);

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &store.open_records(),
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        assert_eq!(report.live_claude_total, 1, "shim excluded from the count");
        let untracked: Vec<u32> = report.live_untracked.iter().map(|p| p.pid).collect();
        assert_eq!(untracked, vec![30], "only the REAL claude reports drift");
    }

    #[test]
    fn headless_pid_registry_round_trip() {
        register_headless_claude_pid(0); // ignored — 0 means "unknown"
        register_headless_claude_pid(9999);
        assert!(headless_claude_pids().contains(&9999));
        assert!(!headless_claude_pids().contains(&0));
        unregister_headless_claude_pid(9999);
        assert!(!headless_claude_pids().contains(&9999));
    }

    #[test]
    fn untracked_backend_spawn_counter_increments() {
        let before = untracked_backend_spawn_total();
        let after = note_untracked_backend_spawn();
        assert!(after > before);
        assert!(untracked_backend_spawn_total() >= after);
    }

    // ------------------------------------------------------------------
    // The population split (plan
    // `2026-09-07-restart-readiness-counts-headless-exempt-sessions-as-terminal-hosted`)
    // ------------------------------------------------------------------

    /// Ids of a class, in emitted order.
    fn pids(list: &[LiveClaudeProcess]) -> Vec<u32> {
        list.iter().map(|p| p.pid).collect()
    }

    /// **THE REGRESSION TEST — this is the shape that shipped broken.**
    ///
    /// A headless box: zero terminals, zero lifecycle records, zero AI
    /// sessions, and every live `claude` a direct agent-runtime child of the
    /// runner (two of them having spawned a nested subagent `claude`).
    /// Measured live 2026-09-07 as `terminal_sessions.count: 9`,
    /// `tracked_open_total: 0`, `sessions: []`, reason
    /// `"9 terminal-hosted agent sessions are live"`.
    ///
    /// Before the split the report carried only `live_claude_total: 6` and the
    /// readiness endpoint had no way to say these were not terminal-hosted.
    #[test]
    fn all_live_claude_headless_exempt_is_not_terminal_hosted() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner (1) → four headless claude children (10..13); 10 and 11 each
        // spawned a nested subagent claude (100, 110).
        let snap = snap_with(
            &[(1, &[10, 11, 12, 13]), (10, &[100]), (11, &[110])],
            &[
                (10, now_s - 4_000),
                (11, now_s - 4_000),
                (12, now_s - 4_000),
                (13, now_s - 4_000),
                (100, now_s - 100),
                (110, now_s - 100),
            ],
            &[
                (10, "claude"),
                (11, "claude"),
                (12, "claude"),
                (13, "claude"),
                (100, "claude"),
                (110, "claude"),
            ],
        );
        let agent_runtime: HashSet<u32> = [10u32, 11, 12, 13].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &[], // no lifecycle records exist on a headless box
            &HashMap::new(),
            &agent_runtime,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        assert_eq!(report.live_claude_total, 6);
        assert_eq!(report.tracked_open_total, 0);
        assert!(
            report.terminal_hosted.is_empty(),
            "NOTHING here is terminal-hosted: {:?}",
            report.terminal_hosted
        );
        assert!(report.ai_plane.is_empty());
        assert_eq!(report.headless_exempt.len(), 6);
        assert!(
            report.live_untracked.is_empty(),
            "the exemption still suppresses the drift WARN"
        );
        assert!(report.is_clean());
        assert!(report.partition_covers_total());

        // Processes are not sessions: 4 top-level agents, 6 processes.
        assert_eq!(TrackingHealthReport::root_count(&report.headless_exempt), 4);
        let nested: Vec<u32> = report
            .headless_exempt
            .iter()
            .filter(|p| p.nested_under_claude)
            .map(|p| p.pid)
            .collect();
        assert_eq!(nested, vec![100, 110]);

        // The activity HINT: 10 and 11 have a child attached; 12/13/100/110 do
        // not — which does not make them idle, only childless.
        let with_children: Vec<u32> = report
            .headless_exempt
            .iter()
            .filter(|p| p.has_live_children == Some(true))
            .map(|p| p.pid)
            .collect();
        assert_eq!(with_children, vec![10, 11]);
    }

    /// Terminal-hosted, AI-plane, headless and unclassified live claude in one
    /// snapshot land in four disjoint classes that sum to the total.
    #[test]
    fn mixed_terminal_and_headless_are_classified_separately() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // Runner (1) → shell 5 → claude 10 (tracked "t-5")
        //            → shell 6 → claude 11 (tracked "t-6")
        //            → headless claude 20, 21
        //            → AI-plane worker 30 → claude 31
        //            → stray claude 40 (nothing claims it)
        let snap = snap_with(
            &[
                (1, &[5, 6, 20, 21, 30, 40]),
                (5, &[10]),
                (6, &[11]),
                (30, &[31]),
            ],
            &[
                (5, now_s),
                (6, now_s),
                (10, now_s),
                (11, now_s),
                (20, now_s),
                (21, now_s),
                (30, now_s),
                (31, now_s),
                (40, now_s),
            ],
            &[
                (5, "bash"),
                (6, "bash"),
                (10, "claude"),
                (11, "claude"),
                (20, "claude"),
                (21, "claude"),
                (30, "node"),
                (31, "claude"),
                (40, "claude"),
            ],
        );
        let records = vec![
            record("sess-a", "t-5", now_ms - 60_000),
            record("sess-b", "t-6", now_ms - 60_000),
        ];
        let terminal_pids: HashMap<String, u32> =
            [("t-5".to_string(), 5u32), ("t-6".to_string(), 6u32)]
                .into_iter()
                .collect();
        let agent_runtime: HashSet<u32> = [20u32, 21].into_iter().collect();
        let ai_roots: HashSet<u32> = [30u32].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &agent_runtime,
            &ai_roots,
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        assert_eq!(report.live_claude_total, 6);
        assert_eq!(pids(&report.terminal_hosted), vec![10, 11]);
        assert_eq!(pids(&report.ai_plane), vec![31]);
        assert_eq!(pids(&report.headless_exempt), vec![20, 21]);
        assert_eq!(pids(&report.live_untracked), vec![40]);
        assert!(report.partition_covers_total());
        assert!(report.tracked_dead.is_empty());
        // None of these is nested under another claude.
        assert_eq!(TrackingHealthReport::root_count(&report.headless_exempt), 2);
    }

    /// No claude anywhere: every class empty, total zero, clean, and the
    /// partition still holds (0 == 0). The empty case must not special-case.
    #[test]
    fn empty_subtree_reports_every_class_empty() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[5]), (5, &[9])],
            &[(5, now_s), (9, now_s)],
            &[(5, "bash"), (9, "cargo")],
        );

        let report = evaluate(
            &PaneLook::image_only(&snap),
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
        assert!(report.terminal_hosted.is_empty());
        assert!(report.ai_plane.is_empty());
        assert!(report.headless_exempt.is_empty());
        assert!(report.live_untracked.is_empty());
        assert!(report.tracked_dead.is_empty());
        assert!(report.is_clean());
        assert!(report.partition_covers_total());
    }

    /// Phase 2 of plan `2026-10-03-finished-runner-sessions-close-their-window-without-a-drain`:
    /// a stdio MCP server child (every fleet session holds a
    /// `coord-mcp-shim.py`) is session infrastructure, not work, so it must not
    /// make an idle `claude` read as having live children forever. A shell, a
    /// nested `claude` or an unreadable image still does.
    #[test]
    fn only_a_boot_time_non_shell_child_is_infrastructure() {
        let parent = Some(1_000);
        let at_boot = Some(1_005);
        let late = Some(1_000 + SESSION_START_CHILD_WINDOW_S + 1);
        // Always work, whenever they started.
        for image in [
            "bash",
            "/usr/bin/zsh",
            "C:\\Program Files\\Git\\bin\\bash.exe",
            "pwsh.exe",
            "claude",
            "",
        ] {
            assert!(
                child_signals_work(Some(image), at_boot, parent),
                "{image:?}"
            );
        }
        assert!(
            child_signals_work(None, at_boot, parent),
            "an unreadable image is work"
        );
        // A boot-time MCP server is infrastructure.
        for image in ["python3", "node", "uv"] {
            assert!(
                !child_signals_work(Some(image), at_boot, parent),
                "{image:?} at boot"
            );
        }
        // A late non-shell child is work: a direct rg/git, an exec'd job, a
        // node-hosted nested agent, a reconnected MCP server.
        for image in ["rg", "git", "cargo", "node", "python3"] {
            assert!(
                child_signals_work(Some(image), late, parent),
                "{image:?} late"
            );
        }
        // Unknown creation times, or a child that predates its parent, are work.
        assert!(child_signals_work(Some("python3"), None, parent));
        assert!(child_signals_work(Some("python3"), at_boot, None));
        assert!(child_signals_work(Some("python3"), Some(0), parent));
        assert!(child_signals_work(Some("python3"), Some(990), parent));

        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let born = now_s - 600;
        // 10 holds only a boot-time MCP server; 11 a boot-time MCP server AND
        // a shell; 12 a boot-time MCP server and a late `rg`.
        let snap = snap_with(
            &[
                (1, &[10, 11, 12]),
                (10, &[90]),
                (11, &[91, 92]),
                (12, &[93, 94]),
            ],
            &[
                (10, born),
                (11, born),
                (12, born),
                (90, born + 2),
                (91, born + 2),
                (92, now_s),
                (93, born + 2),
                (94, now_s),
            ],
            &[
                (10, "claude"),
                (11, "claude"),
                (12, "claude"),
                (90, "python3"),
                (91, "node"),
                (92, "bash"),
                (93, "python3"),
                (94, "rg"),
            ],
        );
        let agent_runtime: HashSet<u32> = [10u32, 11, 12].into_iter().collect();
        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &agent_runtime,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &HolderCensus::default(),
        );
        let children = |pid: u32| {
            report
                .headless_exempt
                .iter()
                .find(|p| p.pid == pid)
                .and_then(|p| p.has_live_children)
        };
        assert_eq!(
            children(10),
            Some(false),
            "a boot-time MCP server alone is not work"
        );
        assert_eq!(children(11), Some(true), "a shell beside it is");
        assert_eq!(children(12), Some(true), "a late direct rg is");
    }

    /// Plan `2026-10-28-finished-gate-continuations-never-free-a-slot-so-the-box-deadlocks-at-the-continuation-cap`
    /// Phase 3: the boot-time MCP-child exemption covers the `coord-mcp-shim.py`
    /// every fleet session holds and NOTHING the session's tools spawned. A
    /// finished session that holds the shim PLUS a background `bash` (Claude
    /// Code's Bash tool runs `run_in_background` commands under a shell) must
    /// still read `live_children` at wind-down — including a background shell
    /// started inside the boot window, where only the image tells it apart
    /// from an MCP server. The shim alone must not.
    #[test]
    fn the_shim_plus_a_background_bash_is_still_live_children() {
        use qontinui_runner_lib::wind_down::{
            eligibility, Eligibility, EligibilityInputs, ExemptionRead, GridIdle, SessionKind,
            Sideband, WorkStatus,
        };
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let born = now_s - 3_600;
        // `coord-mcp-shim.py` runs under the interpreter, so its image is
        // `python3`; it starts while the session boots.
        // 20: the shim only. 21: the shim + a background bash from a late
        // turn. 22: the shim + a background bash started 10 s after boot.
        let snap = snap_with(
            &[
                (1, &[20, 21, 22]),
                (20, &[80]),
                (21, &[81, 82]),
                (22, &[83, 84]),
            ],
            &[
                (20, born),
                (21, born),
                (22, born),
                (80, born + 2),
                (81, born + 2),
                (82, now_s - 120),
                (83, born + 2),
                (84, born + 10),
            ],
            &[
                (20, "claude"),
                (21, "claude"),
                (22, "claude"),
                (80, "python3"),
                (81, "python3"),
                (82, "bash"),
                (83, "python3"),
                (84, "/usr/bin/bash"),
            ],
        );
        let agent_runtime: HashSet<u32> = [20u32, 21, 22].into_iter().collect();
        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &agent_runtime,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &HolderCensus::default(),
        );
        let children = |pid: u32| {
            report
                .headless_exempt
                .iter()
                .find(|p| p.pid == pid)
                .and_then(|p| p.has_live_children)
        };
        assert_eq!(
            children(20),
            Some(false),
            "the shim alone is infrastructure"
        );
        assert_eq!(
            children(21),
            Some(true),
            "shim + late background bash is work"
        );
        assert_eq!(
            children(22),
            Some(true),
            "shim + a background bash inside the boot window is still work"
        );

        // And the wind-down verdict a finished, idle, past-grace session gets.
        let verdict = |has_live_children| {
            eligibility(
                &EligibilityInputs {
                    kind: SessionKind::Terminal,
                    exemption: ExemptionRead::NotExempt,
                    work_status: WorkStatus::Finished,
                    sideband: Sideband::NeverReported,
                    grid: GridIdle::Idle { since_ms: 1_000 },
                    has_live_children,
                    finished_at_ms: None,
                    grace: std::time::Duration::from_secs(1),
                },
                i64::MAX,
            )
        };
        // Every input but the children hint is identical across the three, and
        // the shim alone is eligible, so an ineligible verdict for 21 and 22 is
        // the live_children rule firing.
        for pid in [21, 22] {
            let v = verdict(children(pid));
            assert!(
                matches!(v, Eligibility::Ineligible { .. }),
                "pid {pid}: {v:?}"
            );
        }
        assert!(verdict(children(20)).is_eligible(), "the shim alone");
    }

    /// Plan `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
    /// Phase 7b, from finding `a1e753fd`'s measured fixture: on Windows Claude
    /// Code launches every stdio MCP server as `cmd /d /s /c "…python3.exe
    /// …coord-mcp-shim.py …"`, so the shim's direct parent is `cmd.exe` (with a
    /// `conhost.exe` beside the server). That wrapper is infrastructure.
    ///
    /// Mutation caught: drop the `!is_mcp_server_shell_wrapper(..)` term from
    /// `child_signals_work_in` (or make the predicate return `false`) and pid 30
    /// reads `Some(true)` — every MCP-equipped Windows session `live_children`
    /// forever, the 35-36 sessions the finding measured.
    #[test]
    fn a_boot_time_cmd_wrapping_one_mcp_server_is_not_work() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let born = now_s - 3_600;
        let snap = snap_with(
            &[(1, &[30]), (30, &[300]), (300, &[3000, 3001])],
            &[
                (30, born),
                (300, born + 1),
                (3000, born + 1),
                (3001, born + 1),
            ],
            &[
                (30, "claude.exe"),
                (300, "C:\\Windows\\System32\\cmd.exe"),
                (3000, "conhost.exe"),
                (3001, "python3.exe"),
            ],
        );
        assert!(is_mcp_server_shell_wrapper(300, 30, &snap));
        assert!(!child_signals_work_in(300, 30, &snap));
        // The image-only rule alone still calls the shell work; the
        // look-through is what changes the reading.
        assert!(child_signals_work(
            Some("cmd.exe"),
            Some(born + 1),
            Some(born)
        ));
        let agent_runtime: HashSet<u32> = [30u32].into_iter().collect();
        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &agent_runtime,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &HolderCensus::default(),
        );
        let row = report
            .headless_exempt
            .iter()
            .find(|p| p.pid == 30)
            .expect("claude 30 is in the census");
        assert_eq!(row.has_live_children, Some(false));
    }

    /// Phase 7b, through the census entry ONLY: the measured Windows session
    /// (finding `a1e753fd`) — `claude` → `cmd.exe` (+1 s) → {`conhost.exe`,
    /// `python3.exe` (+1 s)} — read by `evaluate`, the pass every
    /// `has_live_children` consumer (restart-readiness, wind-down) is fed by.
    ///
    /// Mutation caught: remove the wrapper look-through (the `cmd` child read
    /// by its image alone) and the row reads `Some(true)`.
    #[test]
    fn a_boot_time_mcp_wrapper_session_reads_no_live_children() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let born = now_s - 3_600;
        let snap = snap_with(
            &[(1, &[40]), (40, &[400]), (400, &[4000, 4001])],
            &[
                (40, born),
                (400, born + 1),
                (4000, born + 1),
                (4001, born + 1),
            ],
            &[
                (40, "claude.exe"),
                (400, "C:\\Windows\\System32\\cmd.exe"),
                (4000, "C:\\Windows\\System32\\conhost.exe"),
                (4001, "C:\\Python312\\python3.exe"),
            ],
        );
        let agent_runtime: HashSet<u32> = [40u32].into_iter().collect();
        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &agent_runtime,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &HolderCensus::default(),
        );
        let row = report
            .headless_exempt
            .iter()
            .find(|p| p.pid == 40)
            .expect("claude 40 is in the census");
        assert_eq!(row.has_live_children, Some(false));
    }

    /// Plan `2026-12-21-claude-search-helper-and-new-cmd-wrapper-read-as-session-work`
    /// Phase 5: a session whose only extra child is Claude Code's proven search
    /// helper is ONE process with no live children. Unproven, the same tree is
    /// two processes and work, as before.
    #[test]
    fn a_proven_search_helper_is_neither_a_claude_nor_work() {
        let now_s = chrono::Utc::now().timestamp();
        let born = now_s - 3_600;
        let mut snap = snap_with(
            &[(1, &[40]), (40, &[41])],
            &[(40, born), (41, born + 1)],
            &[(40, "claude.exe"), (41, "claude.exe")],
        );
        let census = |snap: &ProcessSnapshot, plane: usize| {
            let (mut agent, mut ai) = (HashSet::new(), HashSet::new());
            let (mut records, mut terminals) = (Vec::new(), HashMap::new());
            match plane {
                0 => _ = agent.insert(40u32),
                1 => _ = ai.insert(40u32),
                _ => {
                    records.push(record("sess-a", "t-a", born * 1000));
                    terminals.insert("t-a".to_string(), 40u32);
                }
            }
            let report = evaluate(
                &PaneLook::image_only(snap),
                1,
                &records,
                &terminals,
                &agent,
                &ai,
                &HashMap::new(),
                &HashMap::new(),
                // The runner started before the pane, or the terminal's pid
                // reads as a reused one and claims nothing.
                (born - 60) * 1000,
                now_s * 1000,
                &HolderCensus::default(),
            );
            let rows = match plane {
                0 => report.headless_exempt,
                1 => report.ai_plane,
                _ => report.terminal_hosted,
            };
            (report.live_claude_total, rows)
        };
        for plane in [0, 1, 2] {
            snap.search_helpers.clear();
            let (total, rows) = census(&snap, plane);
            assert_eq!((total, rows.len()), (2, 2), "unproven, plane {plane}");
            assert!(child_signals_work_in(41, 40, &snap));
            snap.search_helpers.insert(41);
            let (total, rows) = census(&snap, plane);
            assert_eq!((total, rows.len()), (1, 1), "proven, plane {plane}");
            assert_eq!(rows[0].pid, 40);
            assert!(!rows[0].nested_under_claude);
            assert_eq!(rows[0].has_live_children, Some(false));
        }
    }

    /// Phase 7b: everything that is NOT exactly a boot-time wrapper of one
    /// non-shell server keeps counting as work, because the reading gates a
    /// session close. One case per condition of `is_mcp_server_shell_wrapper`;
    /// each assertion fails under the mutation that drops that condition.
    #[test]
    fn a_cmd_that_is_not_exactly_a_boot_time_mcp_wrapper_is_still_work() {
        let parent = 30u32;
        let born = 1_000_000i64;
        // claude -> cmd(at `cmd_at`) -> kids, each (pid, image, created).
        let tree = |cmd_at: Option<i64>, kids: &[(u32, Option<&str>, Option<i64>)]| {
            let mut s = snap_with(
                &[(parent, &[300])],
                &[(parent, born)],
                &[(parent, "claude")],
            );
            s.names.insert(300, "cmd.exe".to_string());
            if let Some(t) = cmd_at {
                s.creation_times.insert(300, t);
            }
            if !kids.is_empty() {
                s.parent_map
                    .insert(300, kids.iter().map(|(pid, _, _)| *pid).collect());
            }
            for (pid, image, at) in kids {
                if let Some(image) = image {
                    s.names.insert(*pid, image.to_string());
                }
                if let Some(at) = at {
                    s.creation_times.insert(*pid, *at);
                }
            }
            s
        };
        let boot = Some(born + 1);
        let conhost = (3000u32, Some("conhost.exe"), boot);
        let python = (3001u32, Some("python3.exe"), boot);
        let is_work = |s: &ProcessSnapshot| child_signals_work_in(300, parent, s);

        // Control: the measured shape is infrastructure.
        assert!(!is_work(&tree(boot, &[conhost, python])), "measured shape");
        // A server needs no console host to be recognised.
        assert!(!is_work(&tree(boot, &[python])), "no conhost");

        // (a) the wrapper's start: late (the measured +45375 s reconnect —
        // kept as work, since the census has no argv or configured-server list
        // to identify a reconnected server by), unknown, or before its parent.
        let reconnect = Some(born + 45_375);
        assert!(
            is_work(&tree(
                reconnect,
                &[
                    (3000, Some("conhost.exe"), reconnect),
                    (3001, Some("python3.exe"), reconnect)
                ]
            )),
            "a reconnect's wrapper outside the window"
        );
        assert!(
            is_work(&tree(None, &[conhost, python])),
            "cmd start unknown"
        );
        assert!(
            is_work(&tree(Some(born - 5), &[conhost, python])),
            "cmd predates claude"
        );
        // (b) the wrapper's children: none, a shell, a claude, two, unreadable.
        assert!(is_work(&tree(boot, &[])), "a cmd with no children");
        assert!(
            is_work(&tree(boot, &[conhost])),
            "a cmd holding only its console host"
        );
        assert!(
            is_work(&tree(
                boot,
                &[conhost, python, (3002, Some("bash.exe"), boot)]
            )),
            "cmd -> {{python3, bash}}"
        );
        assert!(
            is_work(&tree(boot, &[(3002, Some("bash.exe"), boot)])),
            "cmd -> bash"
        );
        assert!(
            is_work(&tree(boot, &[(3002, Some("cmd.exe"), boot)])),
            "cmd -> cmd"
        );
        assert!(
            is_work(&tree(boot, &[(3002, Some("claude.exe"), boot)])),
            "cmd -> claude"
        );
        assert!(
            is_work(&tree(boot, &[python, (3002, Some("node.exe"), boot)])),
            "two servers under one wrapper"
        );
        assert!(
            is_work(&tree(boot, &[(3001, None, boot)])),
            "server image unreadable"
        );
        assert!(
            is_work(&tree(boot, &[(3000, None, boot), python])),
            "an unreadable sibling of the server"
        );
        // (c) the server's start: late, or unknown.
        assert!(
            is_work(&tree(
                boot,
                &[
                    conhost,
                    (
                        3001,
                        Some("python3.exe"),
                        Some(born + SESSION_START_CHILD_WINDOW_S + 1)
                    )
                ]
            )),
            "server started outside the window"
        );
        assert!(
            is_work(&tree(boot, &[conhost, (3001, Some("python3.exe"), None)])),
            "server start unknown"
        );
        // The parent's start unknown: nothing is inside a window of nothing.
        let mut no_parent_time = tree(boot, &[conhost, python]);
        no_parent_time.creation_times.remove(&parent);
        assert!(is_work(&no_parent_time), "claude start unknown");
        // A creation time of 0 is an unread one, not the epoch. With all three
        // at 0 every gap is 0 s, so only the `s > 0` filter keeps this work;
        // each one alone at 0 is work too.
        let zero = Some(0);
        let mut all_zero = tree(
            zero,
            &[
                (3000, Some("conhost.exe"), zero),
                (3001, Some("python3.exe"), zero),
            ],
        );
        all_zero.creation_times.insert(parent, 0);
        assert!(is_work(&all_zero), "claude, wrapper and server all at 0");
        let mut parent_zero = tree(
            Some(1),
            &[
                (3000, Some("conhost.exe"), Some(1)),
                (3001, Some("python3.exe"), Some(1)),
            ],
        );
        parent_zero.creation_times.insert(parent, 0);
        assert!(is_work(&parent_zero), "claude created at 0");
        assert!(
            is_work(&tree(zero, &[conhost, python])),
            "wrapper created at 0"
        );
        assert!(
            is_work(&tree(boot, &[conhost, (3001, Some("python3.exe"), zero)])),
            "server created at 0"
        );
        // Claude Code's PowerShell-tool launcher is a `cmd` child of `claude`
        // too: mid-start it holds `chcp`, then `powershell`. Neither is a server.
        assert!(
            is_work(&tree(
                boot,
                &[
                    conhost,
                    (3001, Some("C:\\Windows\\System32\\chcp.com"), boot)
                ]
            )),
            "cmd -> {{conhost, chcp}} is the PowerShell tool launching"
        );
        assert!(
            is_work(&tree(
                boot,
                &[conhost, (3001, Some("powershell.exe"), boot)]
            )),
            "cmd -> {{conhost, powershell}} is the PowerShell tool"
        );
        // Only `cmd` is looked through: a `bash`/`sh` holding one boot-time
        // python3 is the Bash tool's shape too, and argv is not in the census.
        for shell in ["bash", "sh", "/usr/bin/bash", "pwsh.exe"] {
            let mut s = tree(boot, &[python]);
            s.names.insert(300, shell.to_string());
            assert!(is_work(&s), "{shell} is not looked through");
        }
    }

    /// Every detail field comes from the snapshot (or the injected cwd map),
    /// and an unresolvable one is `None` — never a fabricated value.
    #[test]
    fn detail_fields_come_from_the_snapshot_and_never_fabricate() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // 10: known creation time, a cwd, and a live child.
        // 11: creation time UNKNOWN (0), no cwd entry, no children.
        let snap = snap_with(
            &[(1, &[10, 11]), (10, &[99])],
            &[(10, now_s - 273), (11, 0), (99, now_s)],
            // 99 is a `cargo` spawned 273 s after its parent — late, so work.
            &[(10, "claude"), (11, "claude"), (99, "cargo")],
        );
        let cwds: HashMap<u32, String> = [(
            10u32,
            "/home/x/qontinui-worktrees/01a07bad/qontinui-coord".to_string(),
        )]
        .into_iter()
        .collect();
        let agent_runtime: HashSet<u32> = [10u32, 11].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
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
        );

        let a = &report.headless_exempt[0];
        assert_eq!(a.pid, 10);
        assert_eq!(a.parent_pid, Some(1));
        assert_eq!(a.image, Some("claude".to_string()));
        assert_eq!(a.age_s, Some(273));
        assert_eq!(
            a.cwd.as_deref(),
            Some("/home/x/qontinui-worktrees/01a07bad/qontinui-coord")
        );
        assert_eq!(a.has_live_children, Some(true), "pid 99 is attached to it");
        assert!(!a.nested_under_claude);

        let b = &report.headless_exempt[1];
        assert_eq!(b.pid, 11);
        assert_eq!(b.age_s, None, "an unknown creation time is null, not 0");
        assert_eq!(b.cwd, None, "an unresolvable cwd is null, not a guess");
        assert_eq!(
            b.has_live_children,
            Some(false),
            "the snapshot saw pid 11 and it has no children — not UNKNOWN"
        );
    }

    /// A pid the snapshot never enumerated reports `has_live_children: None`,
    /// not `Some(false)`.
    ///
    /// The two states are NOT interchangeable and the difference is the whole
    /// point of the `Option`: `Some(false)` says "looked, found no children",
    /// `None` says "could not look". Downstream,
    /// `wind_down::eligibility` turns `None` into `ChildrenUnknown` and
    /// refuses to call the pane eligible, while `Some(false)` is one of the
    /// conditions FOR eligibility — so flattening `None` into `Some(false)`
    /// promotes an uncomputable input to a permissive default, which is what
    /// `verification-and-evidence` `unknown-must-not-render-as-a-default`
    /// forbids. Before this, `LiveClaudeProcess` carried a bare `bool` built
    /// with `unwrap_or(false)`, so `ChildrenUnknown` was unreachable.
    #[test]
    fn a_pid_the_snapshot_never_saw_has_unknown_children_not_no_children() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // 10 is a child of 1 per the parent_map, but NO creation_times entry —
        // the shape a /proc walk leaves when it races the process or cannot
        // read its stat. 11 is fully enumerated and childless.
        let snap = snap_with(
            &[(1, &[10, 11])],
            &[(11, now_s)],
            &[(10, "claude"), (11, "claude")],
        );
        let agent_runtime: HashSet<u32> = [10u32, 11].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &[],
            &HashMap::new(),
            &agent_runtime,
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        let unseen = report
            .headless_exempt
            .iter()
            .find(|p| p.pid == 10)
            .expect("pid 10 is in the report");
        assert_eq!(
            unseen.has_live_children, None,
            "the snapshot never enumerated pid 10 — its children are \
             UNCOMPUTABLE, and null is the only honest answer"
        );

        let seen = report
            .headless_exempt
            .iter()
            .find(|p| p.pid == 11)
            .expect("pid 11 is in the report");
        assert_eq!(
            seen.has_live_children,
            Some(false),
            "pid 11 WAS enumerated and has no children — a real negative"
        );
    }

    /// A clock-skewed process (created in the "future") reports `age_s: None`
    /// rather than a negative age.
    #[test]
    fn future_creation_time_is_unknown_not_negative() {
        assert_eq!(age_s_from_creation(Some(0), 1_000_000), None);
        assert_eq!(age_s_from_creation(None, 1_000_000), None);
        assert_eq!(age_s_from_creation(Some(1_100), 1_000_000), None);
        assert_eq!(age_s_from_creation(Some(900), 1_000_000), Some(100));
    }

    /// The split does not move `live_untracked`: the new classification's
    /// residue equals the OLD `live − (agent_runtime ∪ ai)` expression, since
    /// `exempt_root_pids` was precisely that union.
    #[test]
    fn live_untracked_definition_is_unchanged_by_the_split() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let snap = snap_with(
            &[(1, &[5, 20, 30, 40]), (5, &[10]), (30, &[31])],
            &[
                (5, now_s),
                (10, now_s),
                (20, now_s),
                (30, now_s),
                (31, now_s),
                (40, now_s),
            ],
            &[
                (5, "bash"),
                (10, "claude"),
                (20, "claude"),
                (30, "node"),
                (31, "claude"),
                (40, "claude"),
            ],
        );
        let records = vec![record("sess-a", "t-5", now_ms - 60_000)];
        let terminal_pids: HashMap<String, u32> = [("t-5".to_string(), 5u32)].into_iter().collect();
        let agent_runtime: HashSet<u32> = [20u32].into_iter().collect();
        let ai_roots: HashSet<u32> = [30u32].into_iter().collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &agent_runtime,
            &ai_roots,
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );

        // Recompute the PRE-SPLIT expression by hand from the same snapshot.
        let look = PaneLook::image_only(&snap);
        let mut exempt_union: HashSet<u32> = HashSet::new();
        for root in agent_runtime.iter().chain(ai_roots.iter()) {
            exempt_union.extend(look.claude_pids(*root).unwrap());
        }
        exempt_union.extend(look.claude_pids(5).unwrap());
        let expected_untracked: Vec<u32> = look
            .claude_pids(1)
            .unwrap()
            .into_iter()
            .filter(|p| !exempt_union.contains(p))
            .collect();

        assert_eq!(pids(&report.live_untracked), expected_untracked);
        assert_eq!(expected_untracked, vec![40]);
    }

    /// `health_json` always carries the counter; report fields flip from null
    /// to concrete after a pass is stored.
    #[test]
    fn health_json_shape() {
        let v = health_json();
        assert!(v.get("untrackedBackendSpawnsTotal").is_some());

        store_latest(TrackingHealthReport {
            checked_at_ms: 123,
            live_claude_total: 1,
            tracked_open_total: 1,
            terminal_hosted: vec![],
            ai_plane: vec![],
            headless_exempt: vec![proc_entry(77)],
            live_untracked: vec![],
            tracked_dead: vec![],
            holder_hosted: vec![],
            holder_panes: vec![],
            holder_census_error: None,
            undecided: Vec::new(),
        });
        let v = health_json();
        assert_eq!(v["lastCheckAt"], 123);
        assert_eq!(v["liveUntracked"], 0);
        assert_eq!(v["trackedDead"], 0);
        // The split is surfaced on /health too, so the two doors agree.
        assert_eq!(v["liveClaudeTotal"], 1);
        // The PTY-holder census is surfaced on /health too (plan 2026-09-12
        // Phase 5): present, and empty rather than absent on a box with none.
        assert_eq!(v["holderHostedTotal"], 0);
        assert_eq!(v["holderUnresolvedPanes"], 0);
        assert!(v["holderPanes"].as_array().unwrap().is_empty());
        assert!(v["holderCensusError"].is_null());
        assert_eq!(v["terminalHostedTotal"], 0);
        assert_eq!(v["aiPlaneTotal"], 0);
        assert_eq!(v["headlessExemptTotal"], 1);
        assert_eq!(v["headlessExemptDetail"][0]["pid"], 77);
    }

    // ── The WORK axis (plan 2026-09-10) ─────────────────────────────────────

    /// [`SessionWorkStatus::parse`] is TOTAL and mirrors coord's own parser,
    /// including its legacy `"done"` alias. Nothing round-trips to `None`.
    #[test]
    fn work_status_parse_mirrors_coords_vocabulary() {
        use SessionWorkStatus::*;
        assert_eq!(SessionWorkStatus::parse("working"), Working);
        assert_eq!(SessionWorkStatus::parse("blocked"), Blocked);
        assert_eq!(SessionWorkStatus::parse("stalled"), Stalled);
        assert_eq!(SessionWorkStatus::parse("waiting_human"), WaitingHuman);
        assert_eq!(SessionWorkStatus::parse("finished"), Finished);
        // Legacy wire word — coord still PARSES it, so this mirror must too.
        assert_eq!(SessionWorkStatus::parse("done"), Finished);
        // Case and surrounding whitespace are normalized.
        assert_eq!(SessionWorkStatus::parse("  FINISHED "), Finished);
        // Anything else survives verbatim rather than vanishing.
        assert_eq!(
            SessionWorkStatus::parse("vacationing"),
            Unrecognised("vacationing".to_string())
        );
        assert_eq!(
            SessionWorkStatus::parse("vacationing").as_wire(),
            "vacationing"
        );
    }

    /// **The fail-closed core.** `finished` is the ONLY input that stops a
    /// process counting as work in flight.
    #[test]
    fn only_finished_stops_a_process_blocking() {
        use SessionWorkStatus::*;
        assert!(!blocks_restart(Some(&Finished)));
        for s in [
            Working,
            Blocked,
            Stalled,
            WaitingHuman,
            Unrecognised("something-new".to_string()),
        ] {
            assert!(blocks_restart(Some(&s)), "{s:?} must block");
        }
        // Absence is never "finished".
        assert!(blocks_restart(None));
    }

    /// A terminal-hosted process is joined to the record that claims it, and
    /// its status comes from the injected map — the same injection posture as
    /// `cwd_by_pid`.
    #[test]
    fn terminal_hosted_processes_carry_their_session_id_and_status() {
        let now_ms = 1_800_000_000_000;
        let snap = snap_with(
            &[(1, &[5]), (5, &[6]), (6, &[7])],
            &[],
            &[(6, "claude"), (7, "claude")],
        );
        let records = vec![record("sess-x", "t-5", now_ms - 60_000)];
        let terminal_pids: HashMap<String, u32> = [("t-5".to_string(), 5u32)].into_iter().collect();
        let statuses: HashMap<String, SessionWorkStatus> =
            [("sess-x".to_string(), SessionWorkStatus::Finished)]
                .into_iter()
                .collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &statuses,
            now_ms - 3_600_000,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        assert_eq!(
            report.terminal_hosted.len(),
            2,
            "the nested subagent counts too"
        );
        // Both processes are ATTRIBUTED to the record that claims them...
        for p in &report.terminal_hosted {
            assert_eq!(p.session_id.as_deref(), Some("sess-x"));
        }
        // ...but only the ROOT is discounted. The nested subagent inherits the
        // attribution, NOT the declaration: nobody declared it finished, and
        // `/finish-session` does not touch the process, so a parent marked
        // finished while a nested `claude` is mid-write must not read as safe.
        let root = report
            .terminal_hosted
            .iter()
            .find(|p| !p.nested_under_claude)
            .expect("root process");
        assert_eq!(root.session_status.as_deref(), Some("finished"));
        assert!(!root.blocks_restart);

        let nested = report
            .terminal_hosted
            .iter()
            .find(|p| p.nested_under_claude)
            .expect("nested process");
        assert_eq!(
            nested.session_status, None,
            "an INHERITED status is not an observation about this process"
        );
        assert!(
            nested.blocks_restart,
            "a nested subagent is never discounted by its ancestor's declaration"
        );

        assert_eq!(
            TrackingHealthReport::blocking_count(&report.terminal_hosted),
            1
        );
        assert_eq!(
            TrackingHealthReport::finished_count(&report.terminal_hosted),
            1
        );
        assert!(report.partition_covers_total());
    }

    /// `sessionStatusSince` dates exactly the status it travels with: a
    /// top-level process whose status resolved gets coord's `since`; a nested
    /// subagent of that same session (status withheld), a resolved row coord
    /// served no time for, a terminal-hosted row with no resolved status, and a
    /// non-terminal-hosted process all stay `None` — UNKNOWN — even when the
    /// map holds a time for their session id.
    #[test]
    fn status_since_is_attached_only_beside_a_resolved_top_level_status() {
        let now_ms = 1_800_000_000_000;
        // 1 -> 5 (terminal x) -> 6 (claude) -> 7 (nested claude)
        // 1 -> 8 (terminal y) -> 9 (claude, status unresolved)
        // 1 -> 10 (terminal z) -> 11 (claude, resolved, no `since` served)
        // 1 -> 12 (claude, claimed by nothing)
        let snap = snap_with(
            &[
                (1, &[5, 8, 10, 12]),
                (5, &[6]),
                (6, &[7]),
                (8, &[9]),
                (10, &[11]),
            ],
            &[],
            &[
                (6, "claude"),
                (7, "claude"),
                (9, "claude"),
                (11, "claude"),
                (12, "claude"),
            ],
        );
        let records = vec![
            record("sess-x", "t-x", now_ms - 60_000),
            record("sess-y", "t-y", now_ms - 60_000),
            record("sess-z", "t-z", now_ms - 60_000),
        ];
        let terminal_pids: HashMap<String, u32> = [
            ("t-x".to_string(), 5u32),
            ("t-y".to_string(), 8u32),
            ("t-z".to_string(), 10u32),
        ]
        .into_iter()
        .collect();
        let statuses: HashMap<String, SessionWorkStatus> = [
            ("sess-x".to_string(), SessionWorkStatus::Finished),
            ("sess-z".to_string(), SessionWorkStatus::Working),
        ]
        .into_iter()
        .collect();
        // A time for every session id, including the unresolved `sess-y` —
        // the status, not the map, decides whether a time is attached.
        let since: HashMap<String, i64> = [
            ("sess-x".to_string(), 1_789_293_600_000),
            ("sess-y".to_string(), 1_789_293_601_000),
        ]
        .into_iter()
        .collect();

        let mut report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &statuses,
            now_ms - 3_600_000,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        assert!(
            report
                .classes()
                .iter()
                .flat_map(|c| c.iter())
                .all(|p| p.session_status_since.is_none()),
            "evaluate alone attaches no time"
        );
        report.attach_status_since(&since);

        let by_pid = |pid: u32| {
            report
                .classes()
                .into_iter()
                .flat_map(|c| c.iter())
                .find(|p| p.pid == pid)
                .cloned()
                .expect("pid in the report")
        };
        let root = by_pid(6);
        assert_eq!(root.session_status.as_deref(), Some("finished"));
        assert_eq!(
            root.session_status_since,
            Some(1_789_293_600_000),
            "a resolved top-level row carries coord's since"
        );
        let nested = by_pid(7);
        assert_eq!(nested.session_id.as_deref(), Some("sess-x"));
        assert_eq!(
            nested.session_status_since, None,
            "a nested subagent's status is withheld, so is its time"
        );
        let unresolved = by_pid(9);
        assert_eq!(unresolved.session_status, None);
        assert_eq!(
            unresolved.session_status_since, None,
            "no resolved status, no time — even with one in the map"
        );
        let no_time = by_pid(11);
        assert_eq!(no_time.session_status.as_deref(), Some("working"));
        assert_eq!(
            no_time.session_status_since, None,
            "an older coord serving no since leaves it UNKNOWN"
        );
        let untracked = by_pid(12);
        assert!(report.live_untracked.iter().any(|p| p.pid == 12));
        assert_eq!(untracked.session_status_since, None);

        // Wire shape: camelCase, and `null` (not absent) when unknown.
        let json = serde_json::to_value(&root).unwrap();
        assert_eq!(json["sessionStatusSince"], 1_789_293_600_000_i64);
        let json = serde_json::to_value(&nested).unwrap();
        assert!(json.get("sessionStatusSince").is_some_and(|v| v.is_null()));
    }

    /// **F2 regression.** A record whose terminal fails the PID-reuse guard
    /// (`present == false`, so it is `tracked_dead`) still REGISTERS its claim,
    /// so a live `claude` that also sits inside a present record's subtree
    /// becomes AMBIGUOUS and blocks — instead of being silently discounted on
    /// the present record's `finished`.
    #[test]
    fn a_dead_records_claim_still_makes_a_shared_pid_ambiguous() {
        let now_ms = 1_800_000_000_000;
        // 1 -> 5 (terminal A) -> 20 (terminal B) -> 21 (claude).
        // Terminal B's pid predates the primary-boot reference, so the
        // PID-reuse guard reports B as not present.
        let snap = snap_with(
            &[(1, &[5]), (5, &[20]), (20, &[21])],
            &[(20, 1_000), (21, now_ms / 1000 - 600)],
            &[(21, "claude")],
        );
        let records = vec![
            record("sess-a", "t-a", now_ms - 60_000),
            record("sess-b", "t-b", now_ms - 60_000),
        ];
        let terminal_pids: HashMap<String, u32> =
            [("t-a".to_string(), 5u32), ("t-b".to_string(), 20u32)]
                .into_iter()
                .collect();
        let statuses: HashMap<String, SessionWorkStatus> =
            [("sess-a".to_string(), SessionWorkStatus::Finished)]
                .into_iter()
                .collect();

        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &statuses,
            // Primary boot AFTER terminal B's creation time, so B fails the
            // PID-reuse guard while A (no creation time recorded) does not.
            2_000_000,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        assert_eq!(report.terminal_hosted.len(), 1);
        let p = &report.terminal_hosted[0];
        assert_eq!(
            p.session_id, None,
            "two records claim this pid — the attribution is ambiguous"
        );
        assert_eq!(p.session_status, None);
        assert!(
            p.blocks_restart,
            "an ambiguous claim must never be discounted on one claimant's `finished`"
        );
    }

    /// With no status source at all, every live process blocks — the
    /// pre-2026-09-10 behaviour, which is what a coord outage must reproduce.
    #[test]
    fn an_empty_status_map_leaves_every_process_blocking() {
        let now_ms = 1_800_000_000_000;
        let snap = snap_with(&[(1, &[5]), (5, &[6])], &[], &[(6, "claude")]);
        let records = vec![record("sess-x", "t-5", now_ms - 60_000)];
        let terminal_pids: HashMap<String, u32> = [("t-5".to_string(), 5u32)].into_iter().collect();
        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms - 3_600_000,
            now_ms,
            &crate::session::tracking_health::HolderCensus::default(),
        );
        assert_eq!(report.terminal_hosted.len(), 1);
        let p = &report.terminal_hosted[0];
        assert_eq!(
            p.session_id.as_deref(),
            Some("sess-x"),
            "the JOIN still happens"
        );
        assert_eq!(p.session_status, None, "but no status was resolved");
        assert!(p.blocks_restart);
        assert_eq!(
            TrackingHealthReport::blocking_count(&report.terminal_hosted),
            1
        );
    }

    // -----------------------------------------------------------------------
    // The PTY-holder census (plan 2026-09-12 Phase 5, D9)
    // -----------------------------------------------------------------------

    fn holder_pane(
        id: &str,
        state: HolderPaneState,
        holder_pid: Option<u32>,
        child_pid: Option<u32>,
    ) -> HolderPane {
        HolderPane {
            pane_id: id.to_string(),
            state,
            holder_pid,
            child_pid,
            holder_build: None,
            negotiated_version: None,
            holder_versions: vec![],
            detail: None,
            claude_pids: vec![],
            protection: HolderProtection::Unknown,
            handoff: PaneHandoff::Unknown,
            handoff_reason: None,
        }
    }

    /// A box where every holder has left the runner's subtree (WMI spawn, or
    /// adoption after a restart): the runner (pid 1) has no children at all.
    /// Pane trees: live holder 100 → shell 101 → claude 102; unknown holder
    /// 200 → claude 201; an incompatible holder 300 whose tree shows no claude;
    /// an unknown pane with no pid at all; a dead pane whose recorded child 400
    /// is a still-running claude.
    fn holder_box(now_s: i64) -> (ProcessSnapshot, HolderCensus) {
        let snap = snap_with(
            &[
                (1, &[]),
                (100, &[101]),
                (101, &[102]),
                (200, &[201]),
                (300, &[301]),
            ],
            &[
                (1, now_s),
                (100, now_s),
                (101, now_s),
                (102, now_s),
                (200, now_s),
                (201, now_s),
                (300, now_s),
                (301, now_s),
                (400, now_s),
            ],
            &[
                (100, "qontinui-pty-holder"),
                (101, "bash"),
                (102, "claude"),
                (200, "qontinui-pty-holder"),
                (201, "claude"),
                (300, "qontinui-pty-holder"),
                (301, "bash"),
                (400, "claude"),
            ],
        );
        let census = HolderCensus {
            panes: vec![
                holder_pane("live", HolderPaneState::Live, Some(100), Some(101)),
                holder_pane("wedged", HolderPaneState::Unknown, Some(200), Some(201)),
                holder_pane(
                    "foreign",
                    HolderPaneState::Incompatible,
                    Some(300),
                    Some(301),
                ),
                holder_pane("unanswered", HolderPaneState::Unknown, None, None),
                holder_pane("dead", HolderPaneState::Dead, None, Some(400)),
            ],
            error: None,
            verified_terminal_pids: Default::default(),
        };
        (snap, census)
    }

    fn eval_holders(
        snap: &ProcessSnapshot,
        records: &[TerminalSessionRecord],
        terminal_pids: &HashMap<String, u32>,
        census: &HolderCensus,
        now_ms: i64,
    ) -> TrackingHealthReport {
        evaluate(
            &PaneLook::image_only(snap),
            1,
            records,
            terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms - 60_000,
            now_ms,
            census,
        )
    }

    /// Plan `2026-10-23-finished-sessions-stay-busy-behind-background-wait-loops-that-can-never-exit`
    /// Phase 4, through the path production takes: a real open record per terminal,
    /// because only a terminal-hosted process can read as finished. Under terminal
    /// 5, finished claude 20 with one shell. Under 6, unfinished claude 30 with the
    /// same shell. Under 7, finished claude 40 with a shell and a later non-shell
    /// child. Under 8, finished claude 60, whose only child is nested claude 61 with
    /// a shell of its own.
    fn stray_fixture() -> (ProcessSnapshot, TrackingHealthReport) {
        let now_ms = 1_800_000_000_000;
        // After the runner's boot (`now_ms - 3_600_000` below), or nothing is tracked.
        let t0 = now_ms / 1_000 - 1_800;
        let snap = snap_with(
            &[
                (1, &[5, 6, 7, 8]),
                (5, &[20]),
                (20, &[21]),
                (6, &[30]),
                (30, &[31]),
                (7, &[40]),
                (40, &[41, 42]),
                (8, &[60]),
                (60, &[61]),
                (61, &[62]),
            ],
            // Every pid enumerated (an unseen pid reads "could not look"), and each
            // child started well past the session-start window, so it counts as work.
            &[
                (5, t0),
                (6, t0),
                (7, t0),
                (8, t0),
                (20, t0),
                (30, t0),
                (40, t0),
                (60, t0),
                (21, t0 + 600),
                (31, t0 + 600),
                (41, t0 + 600),
                (42, t0 + 600),
                (61, t0 + 600),
                (62, t0 + 1_200),
            ],
            &[
                (20, "claude"),
                (21, "bash"),
                (30, "claude"),
                (31, "bash"),
                (40, "claude"),
                (41, "bash"),
                (42, "rg"),
                (60, "claude"),
                (61, "claude"),
                (62, "bash"),
            ],
        );
        let records = vec![
            record("sess-20", "t-5", now_ms - 60_000),
            record("sess-30", "t-6", now_ms - 60_000),
            record("sess-40", "t-7", now_ms - 60_000),
            record("sess-60", "t-8", now_ms - 60_000),
        ];
        let terminal_pids: HashMap<String, u32> =
            [("t-5", 5u32), ("t-6", 6), ("t-7", 7), ("t-8", 8)]
                .into_iter()
                .map(|(t, p)| (t.to_string(), p))
                .collect();
        let statuses: HashMap<String, SessionWorkStatus> = [
            ("sess-20", SessionWorkStatus::Finished),
            ("sess-30", SessionWorkStatus::Working),
            ("sess-40", SessionWorkStatus::Finished),
            ("sess-60", SessionWorkStatus::Finished),
        ]
        .into_iter()
        .map(|(id, status)| (id.to_string(), status))
        .collect();
        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &statuses,
            now_ms - 3_600_000,
            now_ms,
            &HolderCensus::default(),
        );
        (snap, report)
    }

    fn stray_row(report: &TrackingHealthReport, pid: u32) -> (Option<bool>, usize) {
        let p = report
            .terminal_hosted
            .iter()
            .find(|p| p.pid == pid)
            .expect("terminal-hosted");
        (p.has_live_children, p.stray_wait_shells)
    }

    #[test]
    fn a_finished_session_held_only_by_proven_strays_has_no_live_children() {
        let (snap, mut report) = stray_fixture();
        assert_eq!(
            stray_row(&report, 20),
            (Some(true), 0),
            "before the discount"
        );
        report.discount_stray_shells(&snap, &[21u32, 31, 41, 62].into_iter().collect());
        assert_eq!(stray_row(&report, 20), (Some(false), 1));
    }

    #[test]
    fn a_stray_never_discounts_an_unfinished_session() {
        let (snap, mut report) = stray_fixture();
        report.discount_stray_shells(&snap, &[21u32, 31, 41, 62].into_iter().collect());
        assert_eq!(stray_row(&report, 30), (Some(true), 0));
    }

    #[test]
    fn one_real_child_beside_a_stray_keeps_a_finished_session_held() {
        let (snap, mut report) = stray_fixture();
        report.discount_stray_shells(&snap, &[41u32].into_iter().collect());
        assert_eq!(stray_row(&report, 40), (Some(true), 0), "rg is still work");
    }

    #[test]
    fn a_shell_not_proven_stray_keeps_a_finished_session_held() {
        let (snap, mut report) = stray_fixture();
        report.discount_stray_shells(&snap, &HashSet::new());
        assert_eq!(stray_row(&report, 20), (Some(true), 0));
    }

    /// Phase 2b's fixture: four panes whose `claude` holds children that all
    /// started inside the 60 s boot window, so the window rule reads every one
    /// as infrastructure. 20 holds one `python3` (21) and a late `bash` (22);
    /// 30 a `python3` (31) and an early `rg` (32); 40 one `python3` (41); 50
    /// (WORKING) one `python3` (51). 20, 30 and 40 are finished.
    fn boot_window_fixture() -> (ProcessSnapshot, TrackingHealthReport) {
        let now_ms = 1_800_000_000_000;
        let t0 = now_ms / 1_000 - 1_800;
        let snap = snap_with(
            &[
                (1, &[5, 6, 7, 8]),
                (5, &[20]),
                (20, &[21, 22]),
                (6, &[30]),
                (30, &[31, 32]),
                (7, &[40]),
                (40, &[41]),
                (8, &[50]),
                (50, &[51]),
            ],
            &[
                (5, t0),
                (6, t0),
                (7, t0),
                (8, t0),
                (20, t0),
                (30, t0),
                (40, t0),
                (50, t0),
                (21, t0 + 1),
                (22, t0 + 600),
                (31, t0 + 1),
                (32, t0 + 1),
                (41, t0 + 1),
                (51, t0 + 1),
            ],
            &[
                (20, "claude"),
                (21, "python3"),
                (22, "bash"),
                (30, "claude"),
                (31, "python3"),
                (32, "rg"),
                (40, "claude"),
                (41, "python3"),
                (50, "claude"),
                (51, "python3"),
            ],
        );
        let records = vec![
            record("sess-20", "t-5", now_ms - 60_000),
            record("sess-30", "t-6", now_ms - 60_000),
            record("sess-40", "t-7", now_ms - 60_000),
            record("sess-50", "t-8", now_ms - 60_000),
        ];
        let terminal_pids: HashMap<String, u32> =
            [("t-5", 5u32), ("t-6", 6), ("t-7", 7), ("t-8", 8)]
                .into_iter()
                .map(|(t, p)| (t.to_string(), p))
                .collect();
        let statuses: HashMap<String, SessionWorkStatus> = [
            ("sess-20", SessionWorkStatus::Finished),
            ("sess-30", SessionWorkStatus::Finished),
            ("sess-40", SessionWorkStatus::Finished),
            ("sess-50", SessionWorkStatus::Working),
        ]
        .into_iter()
        .map(|(id, status)| (id.to_string(), status))
        .collect();
        let report = evaluate(
            &PaneLook::image_only(&snap),
            1,
            &records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &statuses,
            now_ms - 3_600_000,
            now_ms,
            &HolderCensus::default(),
        );
        (snap, report)
    }

    fn child_verdict(
        pid: u32,
        class: session_lifecycle::ChildClass,
    ) -> session_lifecycle::ChildVerdict {
        session_lifecycle::ChildVerdict {
            pid,
            class,
            chain: None,
            reason: String::new(),
            // Deliberately None even for a pid the test treats as a stray:
            // `replace_boot_window_for_finished` takes stray-ness from its
            // separate `strays` set and never reads `ChildVerdict::stray`.
            stray: None,
        }
    }

    fn session_verdict(
        claude_pid: u32,
        children: Vec<session_lifecycle::ChildVerdict>,
    ) -> (u32, session_lifecycle::SessionVerdict) {
        let admit = children
            .iter()
            .all(|c| c.class == session_lifecycle::ChildClass::ShimOrPump);
        (
            claude_pid,
            session_lifecycle::SessionVerdict {
                claude_pid,
                admit,
                children,
                refusal: None,
                pinned_by_strays: false,
            },
        )
    }

    /// The replacement, row by row: the window rule read 20 (but for its late
    /// `bash`), 30, 40 and 50 as infrastructure-only; `classify_child` keeps
    /// the proven shim out of the count and nothing it cannot prove.
    #[test]
    fn classify_child_replaces_the_boot_window_rule_for_a_finished_session() {
        use session_lifecycle::ChildClass::{ShimOrPump, Unknown, Work};
        let (snap, mut report) = boot_window_fixture();
        // Before: the window rule — only 20's late bash is work.
        assert_eq!(stray_row(&report, 20), (Some(true), 0));
        assert_eq!(
            stray_row(&report, 30),
            (Some(false), 0),
            "window: all boot-time"
        );
        assert_eq!(stray_row(&report, 40), (Some(false), 0));
        assert_eq!(stray_row(&report, 50), (Some(false), 0));

        let verdicts: HashMap<u32, session_lifecycle::SessionVerdict> = [
            session_verdict(
                20,
                vec![child_verdict(21, ShimOrPump), child_verdict(22, Work)],
            ),
            session_verdict(
                30,
                vec![child_verdict(31, ShimOrPump), child_verdict(32, Work)],
            ),
            session_verdict(40, vec![child_verdict(41, Unknown)]),
            session_verdict(50, vec![child_verdict(51, Work)]),
        ]
        .into_iter()
        .collect();
        // 22 is a proven stray: 20 is then held by a shim and a stray only.
        report.replace_boot_window_for_finished(
            &snap,
            &[22u32].into_iter().collect(),
            Some(&verdicts),
        );
        assert_eq!(stray_row(&report, 20), (Some(false), 1), "shim + stray");
        assert_eq!(
            stray_row(&report, 30),
            (Some(true), 0),
            "an early rg the window waved through is work"
        );
        assert_eq!(
            stray_row(&report, 40),
            (Some(true), 0),
            "UNKNOWN keeps it open"
        );
        assert_eq!(
            stray_row(&report, 50),
            (Some(false), 0),
            "an unfinished session keeps the window rule"
        );
    }

    /// No verdict at all (the reads are off, stalled or out of time) is UNKNOWN:
    /// every child of a finished session counts, a shim included.
    #[test]
    fn no_verdict_keeps_every_finished_session_with_a_child_held() {
        let (snap, mut report) = boot_window_fixture();
        report.replace_boot_window_for_finished(&snap, &HashSet::new(), None);
        for pid in [20, 30, 40] {
            assert_eq!(stray_row(&report, pid), (Some(true), 0), "pid {pid}");
        }
        assert_eq!(stray_row(&report, 50), (Some(false), 0));
    }

    /// A verdict for one `claude` says nothing about another's children, and a
    /// verdict naming a pid that is not a child of this `claude` admits nothing.
    #[test]
    fn a_shim_verdict_admits_only_that_sessions_own_child() {
        use session_lifecycle::ChildClass::ShimOrPump;
        let (snap, mut report) = boot_window_fixture();
        let verdicts: HashMap<u32, session_lifecycle::SessionVerdict> = [
            session_verdict(40, vec![child_verdict(41, ShimOrPump)]),
            // 31 is a child of 30, not of 20; 20 has no verdict.
            session_verdict(
                30,
                vec![child_verdict(31, ShimOrPump), child_verdict(32, ShimOrPump)],
            ),
        ]
        .into_iter()
        .collect();
        report.replace_boot_window_for_finished(&snap, &HashSet::new(), Some(&verdicts));
        assert_eq!(stray_row(&report, 40), (Some(false), 0));
        assert_eq!(stray_row(&report, 30), (Some(false), 0));
        assert_eq!(stray_row(&report, 20), (Some(true), 0), "no verdict for 20");
    }

    /// A nested `claude` is never discounted by its ancestor's declaration, and it
    /// is work to that ancestor whatever runs under it.
    #[test]
    fn a_nested_session_is_never_discounted() {
        let (snap, mut report) = stray_fixture();
        report.discount_stray_shells(&snap, &[62u32].into_iter().collect());
        assert_eq!(stray_row(&report, 61), (Some(true), 0));
        assert_eq!(stray_row(&report, 60), (Some(true), 0));
    }

    /// Only a finished session's children are read, so a pass with no work axis
    /// (the periodic census) reads no argv at all.
    #[test]
    fn only_a_finished_sessions_children_are_candidates() {
        let (snap, report) = stray_fixture();
        let mut got: Vec<u32> = report
            .stray_candidates(&snap)
            .into_iter()
            .map(|(_, kid)| kid)
            .collect();
        got.sort_unstable();
        assert_eq!(
            got,
            vec![21, 41, 42, 61],
            "not 31 (working), not 62 (nested)"
        );
    }

    /// The readers of `/restart-readiness`: an unaffected row reads as it always did.
    #[test]
    fn the_stray_count_is_on_the_wire_only_when_it_is_not_zero() {
        let (snap, mut report) = stray_fixture();
        report.discount_stray_shells(&snap, &[21u32].into_iter().collect());
        let row = |pid: u32| {
            let p = report
                .terminal_hosted
                .iter()
                .find(|p| p.pid == pid)
                .unwrap();
            serde_json::to_value(p).unwrap()
        };
        assert_eq!(row(20)["strayWaitShells"], 1);
        assert_eq!(row(20)["hasLiveChildren"], false);
        assert!(row(30).get("strayWaitShells").is_none());
    }

    /// Risk 2, the failure Phase 5 exists to prevent: before the census, a box
    /// whose sessions all live in holders outside the runner's subtree read
    /// as EMPTY. With it, every holder-held `claude` is counted, every pane is
    /// listed, unknown and incompatible panes are counted as unresolved, and
    /// the partition still covers the total.
    #[test]
    fn pty_holder_census_counts_live_unknown_incompatible_and_dead_panes() {
        let now_s = chrono::Utc::now().timestamp();
        let (snap, census) = holder_box(now_s);

        let blind = eval_holders(
            &snap,
            &[],
            &HashMap::new(),
            &HolderCensus::default(),
            now_s * 1000,
        );
        assert_eq!(
            blind.live_claude_total, 0,
            "the invisibility the census closes"
        );

        let report = eval_holders(&snap, &[], &HashMap::new(), &census, now_s * 1000);
        let pids = |l: &[LiveClaudeProcess]| l.iter().map(|p| p.pid).collect::<Vec<_>>();
        assert_eq!(pids(&report.holder_hosted), vec![102, 201, 400]);
        assert_eq!(report.live_claude_total, 3);
        assert!(report.live_untracked.is_empty());
        assert!(report.partition_covers_total());

        // Every pane is a row — none dropped — and each knows its claude.
        assert_eq!(report.holder_panes.len(), 5);
        let pane = |id: &str| {
            report
                .holder_panes
                .iter()
                .find(|p| p.pane_id == id)
                .unwrap()
        };
        assert_eq!(pane("live").claude_pids, vec![102]);
        assert_eq!(pane("wedged").claude_pids, vec![201]);
        assert!(pane("foreign").claude_pids.is_empty());
        assert!(pane("unanswered").claude_pids.is_empty());
        assert_eq!(pane("dead").claude_pids, vec![400]);

        // Unknown and incompatible are counted as unresolved — including the
        // two whose trees show NO claude: neither reads as zero.
        assert_eq!(report.holder_unresolved_count(), 3);
        assert_eq!(report.holder_pane_count(HolderPaneState::Live), 1);
        assert_eq!(report.holder_pane_count(HolderPaneState::Unknown), 2);
        assert_eq!(report.holder_pane_count(HolderPaneState::Incompatible), 1);
        assert_eq!(report.holder_pane_count(HolderPaneState::Dead), 1);
        // Nothing discounts a holder-hosted process: no work axis reaches it.
        assert_eq!(
            TrackingHealthReport::blocking_count(&report.holder_hosted),
            3
        );
    }

    /// A holder pane that a live tracked terminal claims stays TERMINAL-hosted
    /// (precedence terminal → holder), so the coord work axis still reaches it;
    /// a holder-held claude inside the runner's own subtree (the plain spawn
    /// route) is counted once, not twice.
    #[test]
    fn pty_holder_census_terminal_claim_wins_and_nothing_is_double_counted() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        // The holder 100 is the runner's child here (plain route).
        let snap = snap_with(
            &[(1, &[100]), (100, &[101]), (101, &[102])],
            &[(100, now_s), (101, now_s), (102, now_s)],
            &[(100, "qontinui-pty-holder"), (101, "bash"), (102, "claude")],
        );
        let census = HolderCensus {
            panes: vec![holder_pane(
                "t-1",
                HolderPaneState::Live,
                Some(100),
                Some(101),
            )],
            error: None,
            verified_terminal_pids: Default::default(),
        };
        let unclaimed = eval_holders(&snap, &[], &HashMap::new(), &census, now_ms);
        assert_eq!(unclaimed.live_claude_total, 1);
        assert_eq!(unclaimed.holder_hosted.len(), 1);
        assert!(unclaimed.live_untracked.is_empty());
        assert!(unclaimed.partition_covers_total());

        let records = [record("sess-1", "t-1", now_ms)];
        let terminal_pids: HashMap<String, u32> = [("t-1".to_string(), 101)].into_iter().collect();
        let claimed = eval_holders(&snap, &records, &terminal_pids, &census, now_ms);
        assert_eq!(claimed.live_claude_total, 1);
        assert_eq!(claimed.terminal_hosted.len(), 1);
        assert!(claimed.holder_hosted.is_empty());
        assert_eq!(
            claimed.terminal_hosted[0].session_id.as_deref(),
            Some("sess-1")
        );
        assert!(claimed.partition_covers_total());
    }

    /// A census root of 0, 1 or the runner's own pid is never walked: it would
    /// claim the whole box, or the runner's own tree, for one pane.
    #[test]
    fn pty_holder_census_never_walks_init_or_the_runner() {
        let now_s = chrono::Utc::now().timestamp();
        let snap = snap_with(
            &[(1, &[5]), (5, &[6])],
            &[(5, now_s), (6, now_s)],
            &[(5, "bash"), (6, "claude")],
        );
        let census = HolderCensus {
            panes: vec![holder_pane(
                "bogus",
                HolderPaneState::Unknown,
                Some(1),
                Some(0),
            )],
            error: None,
            verified_terminal_pids: Default::default(),
        };
        let report = eval_holders(&snap, &[], &HashMap::new(), &census, now_s * 1000);
        assert!(report.holder_hosted.is_empty());
        assert_eq!(
            report.live_untracked.len(),
            1,
            "the runner's own tree is unaffected"
        );
        assert!(report.holder_panes[0].claude_pids.is_empty());
        // ...and the pane is still counted.
        assert_eq!(report.holder_unresolved_count(), 1);
        assert!(report.partition_covers_total());
    }

    /// A partition that lost a holder-held pid is caught.
    #[test]
    fn pty_holder_partition_check_catches_a_dropped_holder_pid() {
        let now_s = chrono::Utc::now().timestamp();
        let (snap, census) = holder_box(now_s);
        let mut report = eval_holders(&snap, &[], &HashMap::new(), &census, now_s * 1000);
        let dropped = report.holder_hosted.pop().unwrap();
        report.live_claude_total -= 1;
        assert!(!report.partition_covers_total(), "dropped {}", dropped.pid);
    }

    /// Review F1: a pane ADOPTED from its holder after a restart. Its shell
    /// (101, the terminal pid) and `claude` (102) were created an hour before
    /// this runner booted, so the PID-reuse guard alone calls the shell
    /// recycled: the record reads tracked-dead and the `claude` lands in
    /// `holder_hosted`. With the shell's identity PROVEN by its holder's lock
    /// record (`verified_terminal_pids`), the pane is a live terminal-hosted
    /// pane — it keeps the coord-finished discount and wind-down eligibility.
    /// An unproven pid (the mismatched-token case resolves to "not in the set")
    /// keeps the boot guard.
    #[test]
    fn pty_holder_adopted_pane_with_a_proven_identity_is_live_and_terminal_hosted() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let boot_ms = now_ms - 60_000;
        let born = now_s - 3600;
        let snap = snap_with(
            &[(1, &[]), (100, &[101]), (101, &[102])],
            &[(100, born), (101, born), (102, born)],
            &[(100, "qontinui-pty-holder"), (101, "bash"), (102, "claude")],
        );
        let records = [record("sess-1", "t-1", now_ms - 7_200_000)];
        let terminal_pids: HashMap<String, u32> = [("t-1".to_string(), 101)].into_iter().collect();
        let census = |verified: &[u32]| HolderCensus {
            panes: vec![holder_pane(
                "t-1",
                HolderPaneState::Live,
                Some(100),
                Some(101),
            )],
            error: None,
            verified_terminal_pids: verified.iter().copied().collect(),
        };
        let run = |c: &HolderCensus| {
            evaluate(
                &PaneLook::image_only(&snap),
                1,
                &records,
                &terminal_pids,
                &HashSet::new(),
                &HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
                boot_ms,
                now_ms,
                c,
            )
        };

        // Unproven (no token match): the boot guard calls it recycled.
        let unproven = run(&census(&[]));
        assert_eq!(unproven.tracked_dead.len(), 1);
        assert!(unproven.terminal_hosted.is_empty());
        assert_eq!(
            unproven.holder_hosted.len(),
            1,
            "still counted, fail-closed"
        );
        assert!(unproven.partition_covers_total());

        // Proven: a live terminal-hosted pane, attributed to its session.
        let proven = run(&census(&[101]));
        assert!(proven.tracked_dead.is_empty());
        assert_eq!(proven.terminal_hosted.len(), 1);
        assert_eq!(
            proven.terminal_hosted[0].session_id.as_deref(),
            Some("sess-1")
        );
        assert!(proven.holder_hosted.is_empty());
        assert!(proven.partition_covers_total());

        // The liveness poll's input (main.rs): `claude_present` for the record,
        // computed with the same reference — dead without the proof, alive with
        // it. That bool is the only thing the poll's `classify` reads from the
        // process table, so with the proof the record is never closed
        // `poll-dead`.
        let look = PaneLook::image_only(&snap);
        let present = |verified: &HashSet<u32>| {
            look.claude_present(101, pid_reuse_reference(101, verified, boot_ms))
                .expect("an image-only reading is decided")
        };
        assert!(!present(&HashSet::new()));
        assert!(present(&[101].into_iter().collect()));
        // A different proven pid does not lift the guard for this one.
        assert!(!present(&[999].into_iter().collect()));
        assert_eq!(pid_reuse_reference(5, &HashSet::new(), boot_ms), boot_ms);
    }

    // -----------------------------------------------------------------------
    // An npm-installed `claude` (plan 2026-11-05-npm-installed-claude-is-
    // invisible-…). Runner 1 → shell 5 → `node` 50 (`node … cli.js`).
    // -----------------------------------------------------------------------

    fn npm_box(now_s: i64) -> ProcessSnapshot {
        let mut snap = snap_with(
            &[(1, &[5]), (5, &[50])],
            &[(5, now_s), (50, now_s)],
            &[(5, "bash"), (50, "node")],
        );
        snap.stale = false;
        snap
    }

    fn eval_npm(
        look: &PaneLook,
        records: &[TerminalSessionRecord],
        now_ms: i64,
    ) -> TrackingHealthReport {
        let terminal_pids: HashMap<String, u32> = [("t-5".to_string(), 5)].into_iter().collect();
        evaluate(
            look,
            1,
            records,
            &terminal_pids,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            now_ms,
            now_ms,
            &HolderCensus::default(),
        )
    }

    /// The census counts an npm `claude` the registry names: terminal-hosted,
    /// its record accounted, the restart blocked. Partner: drop the witness
    /// (`naming(&[])`) and the same pane reads claude-free — the record is
    /// `tracked_dead` and nothing is live, i.e. "safe to restart".
    #[test]
    fn an_npm_claude_the_registry_names_is_terminal_hosted_not_tracked_dead() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let (store, _dir) = store_with(&[record("sess-npm", "t-5", now_ms)]);
        let named = PaneLook::over_whole_table(
            npm_box(now_s),
            crate::terminal::graceful_exit::RegistryWitness::naming(&[50]),
        );
        let report = eval_npm(&named, &store.open_records(), now_ms);
        assert_eq!(pids(&report.terminal_hosted), vec![50]);
        assert!(report.tracked_dead.is_empty());
        assert!(report.undecided.is_empty());
        assert_eq!(report.live_claude_total, 1);
        assert!(report.partition_covers_total());

        let dropped = PaneLook::over_whole_table(
            npm_box(now_s),
            crate::terminal::graceful_exit::RegistryWitness::naming(&[]),
        );
        let report = eval_npm(&dropped, &store.open_records(), now_ms);
        assert_eq!(report.live_claude_total, 0);
        assert_eq!(report.tracked_dead.len(), 1);
    }

    /// A `node` the registry cannot settle is UNDECIDED: counted in
    /// `live_claude_total`, in no class, and its record is never
    /// `tracked_dead`.
    #[test]
    fn an_undecided_node_is_counted_and_its_record_is_never_tracked_dead() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let (store, _dir) = store_with(&[record("sess-npm", "t-5", now_ms)]);
        let look = PaneLook::over_whole_table(
            npm_box(now_s),
            crate::terminal::graceful_exit::RegistryWitness::unreadable("test"),
        );
        let report = eval_npm(&look, &store.open_records(), now_ms);
        assert_eq!(
            report.undecided.iter().map(|u| u.pid).collect::<Vec<_>>(),
            vec![50]
        );
        assert_eq!(report.undecided[0].image.as_deref(), Some("node"));
        assert!(report.tracked_dead.is_empty(), "{:?}", report.tracked_dead);
        assert_eq!(report.live_claude_total, 1);
        assert!(report.classes().iter().all(|c| c.is_empty()));
        assert!(report.partition_covers_total());
        assert!(!report.is_clean());
    }

    /// The lifecycle poll: an npm `claude` the registry names is present;
    /// dropped, it is absent (the poll would close the record); unsettled, the
    /// record's snapshot is not ok, so it is never closed on that tick.
    #[test]
    fn the_lifecycle_poll_reads_an_npm_claude_present_and_an_undecided_one_unjudged() {
        let now_s = chrono::Utc::now().timestamp();
        let look = |w| PaneLook::over_whole_table(npm_box(now_s), w);
        use crate::terminal::graceful_exit::RegistryWitness;
        assert_eq!(
            poll_claude_presence(&look(RegistryWitness::naming(&[50])), 5, 0, true),
            (true, true)
        );
        assert_eq!(
            poll_claude_presence(&look(RegistryWitness::naming(&[])), 5, 0, true),
            (false, true)
        );
        assert_eq!(
            poll_claude_presence(&look(RegistryWitness::unreadable("test")), 5, 0, true),
            (false, false)
        );
        // An unknown tick stays unknown whatever the registry says.
        assert_eq!(
            poll_claude_presence(&look(RegistryWitness::naming(&[50])), 5, 0, false),
            (true, false)
        );
    }

    /// Review A3: a live terminal that reports no pid (the poll maps it to
    /// root 0, which no look covers) reads no `claude`, judged on the tick's
    /// own snapshot health — it is never Skipped forever. Partner: without the
    /// pid-0 guard the uncovered root reads undecided, `(false, false)`, on
    /// every tick.
    #[test]
    fn a_pidless_live_terminal_is_judged_absent_on_the_ticks_health() {
        use crate::terminal::graceful_exit::RegistryWitness;
        let now_s = chrono::Utc::now().timestamp();
        let look = |w| PaneLook::over_whole_table(npm_box(now_s), w);
        assert_eq!(
            poll_claude_presence(&look(RegistryWitness::naming(&[50])), 0, 0, true),
            (false, true)
        );
        assert_eq!(
            poll_claude_presence(&look(RegistryWitness::unreadable("test")), 0, 0, true),
            (false, true)
        );
        assert_eq!(
            poll_claude_presence(&look(RegistryWitness::naming(&[50])), 0, 0, false),
            (false, false)
        );
        assert_eq!(
            look(RegistryWitness::naming(&[50])).claude_present(0, 0),
            None,
            "root 0 is uncovered — what the guard exists for"
        );
    }

    fn undecided(pid: u32, nested: bool) -> UndecidedProcess {
        UndecidedProcess {
            pid,
            image: Some("node".to_string()),
            reason: format!(
                "Claude Code's session registry could not be listed in full, so whether pid \
                 {pid} in the pane is a JS-runtime `claude` is unknown"
            ),
            nested_under_undecided: nested,
        }
    }

    /// A new undecided population warns; a repeat is silent; clearing logs
    /// once at info, and an already-clear census is silent.
    #[test]
    fn the_undecided_log_warns_on_a_new_set_and_logs_its_clearing_once() {
        let log = UndecidedLog::new("test", "test consequence");
        let t0 = std::time::Instant::now();
        assert_eq!(log.observe_at(&[], t0), UndecidedLogLine::Silent);
        assert_eq!(
            log.observe_at(&[undecided(50, false)], t0),
            UndecidedLogLine::Warned
        );
        assert_eq!(
            log.observe_at(&[undecided(50, false)], t0),
            UndecidedLogLine::Silent
        );
        assert_eq!(
            log.observe_at(&[undecided(60, false)], t0),
            UndecidedLogLine::Warned,
            "a new undecided root is a new line"
        );
        assert_eq!(log.observe_at(&[], t0), UndecidedLogLine::Cleared);
        assert_eq!(log.observe_at(&[], t0), UndecidedLogLine::Silent);
    }

    /// Short-lived children of an undecided process (npx servers, test
    /// workers) come and go every pass: the line is keyed on the ROOTS and
    /// the pid-free causes, so their churn is silent.
    #[test]
    fn the_undecided_log_is_silent_when_only_descendants_churn() {
        let log = UndecidedLog::new("test", "test consequence");
        let t0 = std::time::Instant::now();
        assert_eq!(
            log.observe_at(&[undecided(50, false), undecided(51, true)], t0),
            UndecidedLogLine::Warned
        );
        assert_eq!(
            log.observe_at(
                &[
                    undecided(50, false),
                    undecided(52, true),
                    undecided(53, true)
                ],
                t0
            ),
            UndecidedLogLine::Silent
        );
        assert_eq!(
            log.observe_at(&[undecided(50, false)], t0),
            UndecidedLogLine::Silent
        );
    }

    /// A census that STAYS undecided is reported again every interval.
    #[test]
    fn the_undecided_log_rewarns_after_the_interval() {
        let log = UndecidedLog::new("test", "test consequence");
        let t0 = std::time::Instant::now();
        let set = [undecided(50, false)];
        assert_eq!(log.observe_at(&set, t0), UndecidedLogLine::Warned);
        let almost = t0 + UNDECIDED_REWARN_INTERVAL - std::time::Duration::from_secs(1);
        assert_eq!(log.observe_at(&set, almost), UndecidedLogLine::Silent);
        let due = t0 + UNDECIDED_REWARN_INTERVAL;
        assert_eq!(log.observe_at(&set, due), UndecidedLogLine::Rewarned);
        assert_eq!(log.observe_at(&set, due), UndecidedLogLine::Silent);
    }

    /// Only the exact `pid <n>` token is taken out of a cause: a longer pid
    /// that starts with the same digits, a possessive, and the digits
    /// anywhere else in the sentence are left alone.
    #[test]
    fn the_pid_token_rewrite_takes_out_only_the_exact_pid_token() {
        assert_eq!(
            without_pid_token("pid 50 and pid 5's record", 5),
            "pid 50 and pid <pid>'s record"
        );
        assert_eq!(
            without_pid_token("pid 50 is unknown", 5),
            "pid 50 is unknown"
        );
        assert_eq!(without_pid_token("pid 5", 5), "pid <pid>");
        assert_eq!(
            without_pid_token("within a 5 s budget, pid 5 in /tmp/5 is unknown", 5),
            "within a 5 s budget, pid <pid> in /tmp/5 is unknown"
        );
        assert_eq!(
            without_pid_token("rapid 5 then pid 5.", 5),
            "rapid 5 then pid <pid>."
        );
        // Two distinct pids with one cause are one cause.
        let causes: std::collections::BTreeSet<String> = [undecided(5, false), undecided(7, false)]
            .iter()
            .map(pid_free_reason)
            .collect();
        assert_eq!(causes.len(), 1, "{causes:?}");
    }

    /// The roots are the sorted non-nested pids.
    #[test]
    fn undecided_roots_are_the_sorted_non_nested_pids() {
        assert_eq!(
            undecided_roots(&[
                undecided(70, false),
                undecided(71, true),
                undecided(50, false)
            ]),
            vec![50, 70]
        );
        assert!(undecided_roots(&[]).is_empty());
    }

    /// Pins existing behaviour: a new cause under unchanged roots is a new
    /// line, while the same cause with only the pids changed is silent.
    #[test]
    fn the_undecided_log_warns_on_a_new_cause_under_the_same_roots() {
        let log = UndecidedLog::new("test", "test consequence");
        let t0 = std::time::Instant::now();
        assert_eq!(
            log.observe_at(&[undecided(50, false), undecided(51, true)], t0),
            UndecidedLogLine::Warned
        );
        let mut other_cause = undecided(51, true);
        other_cause.reason = "a different cause".to_string();
        assert_eq!(
            log.observe_at(&[undecided(50, false), other_cause.clone()], t0),
            UndecidedLogLine::Warned,
            "same roots, a new cause"
        );
        let mut other_cause_new_pid = other_cause;
        other_cause_new_pid.pid = 52;
        assert_eq!(
            log.observe_at(&[undecided(50, false), other_cause_new_pid], t0),
            UndecidedLogLine::Silent,
            "same roots and causes, only a pid changed"
        );
    }

    /// ARMING: a census whose nested undecided pid merely churns, under an
    /// unchanged root and cause, stays silent even when the cause sentence
    /// carries a number that shares the pid's digits.
    #[test]
    fn the_census_undecided_log_is_silent_when_a_nested_pid_sharing_the_causes_digits_churns() {
        fn row(pid: u32, nested: bool) -> UndecidedProcess {
            UndecidedProcess {
                pid,
                image: Some("node".to_string()),
                reason: format!(
                    "Claude Code's session registry did not answer within a 5 s budget, so \
                     whether pid {pid} in the pane is a JS-runtime claude is unknown"
                ),
                nested_under_undecided: nested,
            }
        }
        let log = UndecidedLog::new("test", "test consequence");
        assert_eq!(
            log.observe(&[row(50, false), row(5, true)]),
            UndecidedLogLine::Warned
        );
        assert_eq!(
            log.observe(&[row(50, false), row(6, true)]),
            UndecidedLogLine::Silent,
            "only a nested pid churned; the root and the cause are unchanged"
        );
    }

    /// `evaluate` marks an undecided process under another undecided one as
    /// nested, so only the roots key the log.
    #[test]
    fn evaluate_marks_undecided_descendants_as_nested() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let mut snap = snap_with(
            &[(1, &[5]), (5, &[50]), (50, &[51])],
            &[(5, now_s), (50, now_s), (51, now_s)],
            &[(5, "bash"), (50, "node"), (51, "node")],
        );
        snap.stale = false;
        let look = PaneLook::over_whole_table(
            snap,
            crate::terminal::graceful_exit::RegistryWitness::unreadable("test"),
        );
        let report = eval_npm(&look, &[], now_ms);
        let nested: Vec<(u32, bool)> = report
            .undecided
            .iter()
            .map(|u| (u.pid, u.nested_under_undecided))
            .collect();
        assert_eq!(nested, vec![(50, false), (51, true)]);
    }

    /// A child listed under several parents takes the MINIMUM parent, so the
    /// answer does not depend on iteration order: 64 fresh maps, each with
    /// its own `RandomState`, all agree.
    #[test]
    fn a_child_under_several_parents_takes_the_minimum_parent() {
        for _ in 0..64 {
            let parent_map: HashMap<u32, Vec<u32>> = [90, 7, 300, 12]
                .into_iter()
                .map(|parent| (parent, vec![50]))
                .collect();
            assert_eq!(child_to_min_parent(&parent_map).get(&50), Some(&7));
        }
    }

    /// The same malformed table at the level that reports it: `evaluate`'s
    /// `parent_pid` for a `claude` listed under parents 90, 7, 300 and 12 is
    /// the literal minimum, 7, over 64 iterations, two fresh maps each (each
    /// map its own `RandomState`), and `nested_under_claude` follows that same parent —
    /// false while 7 is a plain process, true once 7 is itself a `claude`.
    /// Pins `evaluate`'s inversion, not only the helper's: a last-wins
    /// inversion rebuilt inside `evaluate` fails here.
    #[test]
    fn evaluate_reports_the_minimum_parent_of_a_pid_listed_under_several() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let row = |parent_is_claude: bool| -> LiveClaudeProcess {
            let mut names = vec![(90, "bash"), (300, "bash"), (12, "bash"), (50, "claude")];
            names.push((7, if parent_is_claude { "claude" } else { "bash" }));
            let snap = snap_with(
                &[
                    (1, &[90, 7, 300, 12]),
                    (90, &[50]),
                    (7, &[50]),
                    (300, &[50]),
                    (12, &[50]),
                ],
                &[
                    (90, now_s - 60),
                    (7, now_s - 60),
                    (300, now_s - 60),
                    (12, now_s - 60),
                    (50, now_s - 30),
                ],
                &names,
            );
            let report = evaluate(
                &PaneLook::image_only(&snap),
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
            let found = report
                .classes()
                .into_iter()
                .flatten()
                .find(|p| p.pid == 50)
                .cloned();
            found.unwrap_or_else(|| panic!("claude 50 is classified somewhere: {report:?}"))
        };
        for _ in 0..64 {
            let plain = row(false);
            assert_eq!(plain.parent_pid, Some(7), "{plain:?}");
            assert!(!plain.nested_under_claude, "{plain:?}");

            let nested = row(true);
            assert_eq!(nested.parent_pid, Some(7), "{nested:?}");
            assert!(nested.nested_under_claude, "{nested:?}");
        }
    }

    /// The nesting walk passes through a DECIDED intermediate: shell 51
    /// (decided by its image) between undecided `node` 50 and undecided
    /// `node` 52 does not stop 52 being nested.
    #[test]
    fn evaluate_nests_an_undecided_process_through_a_decided_intermediate() {
        let now_s = chrono::Utc::now().timestamp();
        let now_ms = now_s * 1000;
        let mut snap = snap_with(
            &[(1, &[5]), (5, &[50]), (50, &[51]), (51, &[52])],
            &[(5, now_s), (50, now_s), (51, now_s), (52, now_s)],
            &[(5, "bash"), (50, "node"), (51, "bash"), (52, "node")],
        );
        snap.stale = false;
        let look = PaneLook::over_whole_table(
            snap,
            crate::terminal::graceful_exit::RegistryWitness::unreadable("test"),
        );
        let report = eval_npm(&look, &[], now_ms);
        let nested: Vec<(u32, bool)> = report
            .undecided
            .iter()
            .map(|u| (u.pid, u.nested_under_undecided))
            .collect();
        assert_eq!(nested, vec![(50, false), (52, true)]);
    }
}

/// The lifecycle poll's population entry (plan
/// `2026-11-18-runner-npm-claude-liveness-follow-ups-arming-through-population-entries-and-round-3-nits`,
/// Phase 3): the poll's own look ([`poll_tick_look`]) over the REAL process
/// table and the REAL registry read, then the same per-record read and
/// decision the poll makes ([`poll_claude_presence`] →
/// `session_lifecycle_store::classify`), for a pane whose shell runs a real
/// npm-installed `claude` (`session::npm_claude_fixture`). Linux only: the
/// fixture is.
#[cfg(all(test, target_os = "linux"))]
mod poll_tick_tests {
    use super::*;
    use crate::session::npm_claude_fixture::NpmClaudeFixture;
    use crate::session::session_lifecycle_store::{PollAction, WorkerPlane};

    /// One poll tick's decision for a confirmed record whose terminal (the
    /// pane root `shell`) is alive, after `consecutive_dead` claude-absent
    /// ticks.
    async fn tick_action(
        shell: u32,
        reference_unix_millis: i64,
        consecutive_dead: u32,
    ) -> PollAction {
        let tick = poll_tick_look(&[shell]).await;
        assert!(
            tick.tick_snapshot_ok,
            "the tick's process table could not be read"
        );
        assert!(tick.snap_captured_at_ms > 0);
        let (claude_present, snapshot_ok) = poll_claude_presence(
            &tick.look,
            shell,
            reference_unix_millis,
            tick.tick_snapshot_ok,
        );
        crate::session::session_lifecycle_store::classify(
            Some(true),
            claude_present,
            consecutive_dead,
            0,
            snapshot_ok,
            false,
            true,
            WorkerPlane::NotWorker,
        )
    }

    /// A live npm-installed `claude` keeps its record open on every tick; the
    /// same `node` with no record behind it is a bare shell the debounce
    /// closes (the pre-#2967 reading of a live npm session, which closed it);
    /// and with the registry unlistable the record is Skipped, never closed,
    /// however long the dead streak.
    #[tokio::test]
    async fn the_poll_tick_keeps_an_npm_claude_and_never_closes_an_undecided_one() {
        // The runner's boot, for the PID-reuse guard: before the pane began.
        let reference = chrono::Utc::now().timestamp_millis() - 60_000;
        let fixture = NpmClaudeFixture::spawn_under_shell().await;
        let shell = fixture
            .shell_pid()
            .expect("a shell-hosted fixture has a shell");

        assert_eq!(
            tick_action(shell, reference, 0).await,
            PollAction::KeepAlive
        );
        assert_eq!(
            tick_action(shell, reference, u32::MAX).await,
            PollAction::KeepAlive,
            "a present claude keeps the record whatever the dead streak"
        );

        fixture.drop_record();
        assert_eq!(
            tick_action(shell, reference, 0).await,
            PollAction::NeedsConfirm
        );
        assert_eq!(
            tick_action(shell, reference, u32::MAX).await,
            PollAction::Close,
            "a `node` no record names is no claude: past the debounce the record closes"
        );

        fixture.make_sessions_unlistable();
        for consecutive_dead in [0, u32::MAX] {
            assert_eq!(
                tick_action(shell, reference, consecutive_dead).await,
                PollAction::Skip,
                "an undecided `node` is never closed (dead streak {consecutive_dead})"
            );
        }
    }
}
