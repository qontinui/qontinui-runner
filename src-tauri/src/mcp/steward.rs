//! HTTP control surface for the runner's **steward** sessions.
//!
//! Modeled on `mcp/terminals.rs`'s `create_terminal_handler` /
//! `list_terminals_handler` (the closest template — NOT `mcp/worktrees.rs`,
//! which is cited only for its `ApiResponse` envelope shape): a titled PTY
//! terminal session is a steward's entire lifecycle. Opening the tab starts
//! it; closing the tab (killing the PTY child) stops it. There is at most one
//! session **per steward kind**, tracked by terminal **id** in
//! [`steward_meta_store`] (see [`find_running_steward`] for why title cannot
//! serve as the marker — discovered in manual testing, corrects the plan's
//! original §6 Q2 resolution).
//!
//! `POST /steward/{kind}/start` spawns the PTY **server-side** (mirroring
//! `create_terminal_handler`, `mcp/terminals.rs:137`) so the identical code
//! path serves both a UI button (which just calls this endpoint instead of
//! hand-rolling open-tab + type-command) and an agent driving it via `curl`
//! (which has no frontend to type into — server-side spawn is necessary for
//! parity, not just simpler; see plan §6 Q3).
//!
//! # Why this module is a roster and not three constants
//!
//! It launched exactly one steward (`merge-train-steward`) from three
//! module-level constants until 2026-08-28. Every other steward skill the
//! fleet has — `dev-ops-steward`, `cleanup-steward` — therefore had **no
//! supported launch path at all**, and in particular no path that sets the
//! enablement env var its own kill-switch reads. A `/dev-ops-steward` session
//! started by hand ran for 50 iterations with `COORD_DEVOPS_STEWARD_ENABLED`
//! unset: nothing on the machine wrote it, so the documented way to stop that
//! steward ("unset the flag") was inert, because the flag was never set in the
//! first place. Adding a steward is now one [`STEWARDS`] row.

use axum::extract::{Json, Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::Manager;
use tracing::{debug, error, info, warn};

use crate::mcp::types::{api_error, ApiResponse, ApiState};
use crate::terminal::types::TerminalInfo;
use crate::terminal::TerminalManager;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ============================================================================
// The steward roster
// ============================================================================

/// One steward the runner knows how to launch.
///
/// Every field here was a module-level constant before the roster existed, and
/// **none of them can be derived from the others** — which is why this is a
/// table rather than a naming convention:
///
/// * `enable_env` alternates prefix between skills (`COORD_MERGE_STEWARD_ENABLED`,
///   `COORD_DEVOPS_STEWARD_ENABLED`, but `QONTINUI_CLEANUP_STEWARD_ENABLED`).
/// * `default_mode` is drawn from a **different vocabulary** per skill —
///   `observe`/`autonomous` for two of them, `report`/`reap` for cleanup — so
///   this module deliberately does not validate mode against an enum.
/// * `extra_args` exists because one skill arms its own `/loop` and the others
///   do not; see the field's own doc comment.
pub struct StewardSpec {
    /// Stable identifier and URL path segment (`merge-train`, `dev-ops`, …).
    pub kind: &'static str,
    /// Human-readable label; the UI renders this verbatim.
    pub label: &'static str,
    /// The slash-command this launches, **without** the leading slash. Also
    /// used as the terminal's initial cosmetic title.
    pub skill: &'static str,
    /// The environment variable the skill's own enablement gate reads. The
    /// launch command sets it to `1`; a steward started any other way will
    /// find it unset and refuse to do anything, which is the whole point.
    pub enable_env: &'static str,
    /// Default `--mode=`, matching the skill document's own stated default.
    pub default_mode: &'static str,
    /// Default `/loop` interval, matching the skill document's own stated
    /// default rather than a separately-guessed value.
    pub default_interval: &'static str,
    /// Extra arguments appended after `--mode=`.
    ///
    /// `dev-ops-steward` **arms its own `/loop`** unless told not to, so
    /// wrapping it in `/loop` without `--no-loop` would leave two loops
    /// driving one session — the accumulation hazard that skill's own Step 0
    /// warns about. `merge-train-steward` and `cleanup-steward` do not
    /// self-arm and do not recognise the flag, so it must not be passed to
    /// them: this is per-steward data, not a global.
    pub extra_args: &'static [&'static str],
}

/// Every steward the runner can launch. Adding one is a row here; nothing
/// else in this module is per-steward.
pub const STEWARDS: &[StewardSpec] = &[
    StewardSpec {
        kind: "merge-train",
        label: "Merge-train steward",
        skill: "merge-train-steward",
        enable_env: "COORD_MERGE_STEWARD_ENABLED",
        // CORRECTED 2026-08-28. This was `observe`, with a comment claiming it
        // matched "`merge-train-steward.md`'s own stated default". It has not
        // matched since 2026-07-22, when that skill moved its default to
        // `autonomous` after completing its observe soak; the launcher was
        // never updated and the comment silently became false. Tracking the
        // skill is the point of this table — a launcher that disagrees with
        // the skill it launches is the defect this module was rewritten to
        // end. An observe re-soak — which that skill asks for after a major
        // change — is still reachable, but only over the API
        // (`POST /steward/merge-train/start {"mode":"observe"}`): the UI
        // button sends an empty body and so can only ever launch this default.
        default_mode: "autonomous",
        default_interval: "5m",
        extra_args: &[],
    },
    StewardSpec {
        kind: "dev-ops",
        label: "Dev-ops steward",
        skill: "dev-ops-steward",
        enable_env: "COORD_DEVOPS_STEWARD_ENABLED",
        default_mode: "autonomous",
        default_interval: "10m",
        extra_args: &["--no-loop"],
    },
    StewardSpec {
        kind: "cleanup",
        label: "Cleanup steward",
        skill: "cleanup-steward",
        enable_env: "QONTINUI_CLEANUP_STEWARD_ENABLED",
        // `report` (detect + print only) is this skill's own documented
        // default; `reap` is the mutating mode and is opt-in.
        default_mode: "report",
        default_interval: "15m",
        extra_args: &[],
    },
];

/// Look up a steward by its `kind` path segment.
pub fn steward_spec(kind: &str) -> Option<&'static StewardSpec> {
    STEWARDS.iter().find(|s| s.kind == kind)
}

/// The 404 body for an unrecognised kind — names what IS valid, so a caller
/// that guessed the segment is told the roster rather than just refused.
fn unknown_kind_error(kind: &str) -> (StatusCode, Json<ApiResponse<()>>) {
    let valid: Vec<&str> = STEWARDS.iter().map(|s| s.kind).collect();
    (
        StatusCode::NOT_FOUND,
        Json(api_error(format!(
            "unknown steward kind '{}' (valid: {})",
            kind,
            valid.join(", ")
        ))),
    )
}

// ============================================================================
// In-process steward metadata (kind/mode/interval used at launch)
// ============================================================================

/// What a steward terminal was started as. Keyed by terminal id so
/// `GET /steward/{kind}/status` can echo back what `start` was called with.
/// Runner-local and in-memory only: a runner restart kills the PTY (and thus
/// the steward) anyway, so there's nothing durable to lose.
struct StewardMeta {
    kind: String,
    mode: String,
    interval: String,
    /// Has a `claude` EVER been observed in this pane?
    ///
    /// The latch that separates "the steward has not arrived yet" from "the
    /// steward left" — two states a single process-table look cannot tell
    /// apart, because both read as no `claude` in a perfectly readable table.
    ///
    /// `start_steward` inserts this row and returns 200 the moment
    /// `TerminalManager::create` succeeds, but the launch command is typed by
    /// a DETACHED task after a 300 ms sleep, and `claude` then has to start —
    /// realistically 1-3 s, longer on a loaded box. The pane has a real root
    /// pid from PTY spawn, so throughout that window the probe correctly
    /// answers `Some(false)`. Without this latch the single-instance guard
    /// (which is `steward_status().running` once `StartClaim` drops) stood
    /// open for that whole window, and two `merge-train` stewards driving the
    /// merge train at once is the exact outcome the fail direction exists to
    /// prevent.
    ///
    /// ## Who sets it, and why that list is the whole point
    ///
    /// A latch needs an EVENT. The first version of this field had none it
    /// owned: it was set only from [`tracked_panes`], which is reachable only
    /// from HTTP handlers — `GET /stewards`, `GET /steward/{kind}/status`, the
    /// start guard, the stop handler. There is no in-process poller, and the
    /// only prober in the tree is a React component mounted behind a
    /// collapsible sidebar. An UNATTENDED runner — the scenario this whole
    /// plan exists for — therefore probes ZERO times, the latch never sets,
    /// and a pane that ran `claude` for hours reads as "still starting"
    /// forever: not reapable, permanently `running: true`, every future start
    /// refused. That is round 2's bug restored in full, and it was reached by
    /// asserting the probe rather than emitting it.
    ///
    /// So it now has a writer the backend owns: the wind-down executor calls
    /// [`record_claude_seen`] whenever a `graceful_exit` outcome carries
    /// `claude_pids`, which is POSITIVE PROOF a `claude` was in that pane —
    /// evidence already in hand at the exact moment the husk is created.
    /// [`tracked_panes`] still sets it opportunistically; it is no longer the
    /// only path.
    ///
    /// The remaining route — a pane where `claude` NEVER starts, so no
    /// evidence exists to latch on — is closed by time instead, not by this
    /// field: see [`STARTUP_GRACE`].
    ///
    /// Latched (never cleared). A restart of the runner drops the whole store
    /// with the PTYs, so there is nothing stale to inherit.
    claude_seen: bool,
}

/// Global registry of steward metadata, keyed by terminal id. Holds at most
/// one live entry per `kind` — enforced by the single-instance guard in
/// [`steward_start_handler`] — but is a flat map rather than a map-of-kind so
/// that stale-entry pruning stays a single `retain` over live terminal ids.
fn steward_meta_store() -> &'static Mutex<HashMap<String, StewardMeta>> {
    static STORE: OnceLock<Mutex<HashMap<String, StewardMeta>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Terminal ids of every steward session this runner started and still
/// tracks — the steward half of wind-down's session-kind resolution
/// (`mcp/restart_readiness.rs`). May name a terminal that has since exited;
/// callers join it against live terminals. A poisoned store yields an empty
/// set, which classifies every session as an ordinary terminal session — the
/// strictest kind, since it alone must be declared `finished`.
pub(crate) fn steward_terminal_ids() -> std::collections::HashSet<String> {
    steward_meta_store()
        .lock()
        .map(|guard| guard.keys().cloned().collect())
        .unwrap_or_default()
}

/// The steward KIND a terminal hosts, when this runner started one there.
///
/// The wind-down executor needs this to record a `stopped_by_drain` kind: the
/// census knows a pane is a steward (its terminal id is in
/// [`steward_terminal_ids`]) but not WHICH one, and the undrain restart is
/// per-kind. A poisoned store answers `None` — the close still happens, the
/// restart is then owed to an operator, which is the honest degradation.
pub(crate) fn steward_kind_for_terminal(terminal_id: &str) -> Option<String> {
    steward_meta_store()
        .lock()
        .ok()
        .and_then(|guard| guard.get(terminal_id).map(|meta| meta.kind.clone()))
}

/// Kinds whose `start` is currently in flight.
///
/// The single-instance guard cannot be enforced by the metadata store alone:
/// that store is keyed by *terminal id*, and there is no id to record until
/// `TerminalManager::create` has already spawned the PTY. Two concurrent
/// `POST /steward/{kind}/start` calls — the UI button and an agent driving
/// the same endpoint by `curl`, say — would therefore both read
/// `running: false`, both spawn, and both insert. The store would then hold
/// two live rows for one kind, and `stop` would kill whichever `list()`
/// yielded first — leaving the survivor invisible to `status` until a prune
/// exposes it, so it takes a SECOND `stop` to end. Recoverable, not
/// unrecoverable: an earlier version of this comment said "unstoppable from
/// any surface", which overstates it. What is not recoverable is the interval
/// — for a merge-train steward it is spent with two of them driving the merge
/// train. This set closes the window by claiming the kind *before* the check.
fn starting_kinds() -> &'static Mutex<std::collections::HashSet<String>> {
    static STARTING: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    STARTING.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// An RAII claim on one kind's start slot, released on drop.
///
/// Drop rather than explicit removal because `steward_start_handler` has
/// several early-return paths (the 409, the spawn failure) and a missed
/// removal on any one of them would wedge that kind's start forever — a
/// worse failure than the race it guards.
struct StartClaim(String);

impl StartClaim {
    /// Claim the slot, or `None` if a start of this kind is already in
    /// flight. A poisoned lock also yields `None`: refusing a concurrent
    /// start is the safe direction.
    fn acquire(kind: &str) -> Option<Self> {
        let mut guard = starting_kinds().lock().ok()?;
        if !guard.insert(kind.to_string()) {
            return None;
        }
        Some(StartClaim(kind.to_string()))
    }
}

impl Drop for StartClaim {
    fn drop(&mut self) {
        if let Ok(mut guard) = starting_kinds().lock() {
            guard.remove(&self.0);
        }
    }
}

fn prune_stale_meta(terminal_manager: &TerminalManager) {
    let alive_ids: std::collections::HashSet<String> = terminal_manager
        .list()
        .into_iter()
        .filter(|info| info.is_alive)
        .map(|info| info.id)
        .collect();
    if let Ok(mut guard) = steward_meta_store().lock() {
        guard.retain(|id, _| alive_ids.contains(id));
    }
}

/// The terminal ids recorded for one steward kind.
///
/// Split out of [`find_running_steward`] so the kind-filtering — the part
/// that decides whether one steward's session can be mistaken for another's
/// — is testable without a Tauri `AppHandle` or a live PTY.
fn tracked_ids_for_kind(
    store: &HashMap<String, StewardMeta>,
    kind: &str,
) -> std::collections::HashSet<String> {
    store
        .iter()
        .filter(|(_, meta)| meta.kind == kind)
        .map(|(id, _)| id.clone())
        .collect()
}

/// How long a steward pane may sit alive with NO `claude` in it before that
/// stops meaning "it has not arrived yet" and starts meaning "it never
/// arrived".
///
/// The launch is a detached task with a 300 ms sleep followed by a program
/// start — 1-3 s in practice, more on a loaded box (this runner's own
/// `/health` has been sampled at 10 s there). Two minutes is far past any of
/// that and still bounded, which is the property that matters: it is the only
/// thing that resolves a pane whose `claude` never started at all, and that
/// pane has no evidence to latch on by construction. The precedent is in this
/// module's own history — a `claude` PowerShell function with a `$PROFILE`
/// syntax error shadowed the CLI, so the command was typed and nothing ever
/// appeared in the process table.
///
/// Without this bound such a pane is permanently "still starting": it counts
/// as running, so every future start of the kind is refused, and the only
/// recovery is a `stop` then `start` that no autonomous path performs —
/// `restart_after_drain` has none. "A refused start an operator can see and
/// retry" is the stated cost of a false "running", and a retry does not clear
/// this one.
pub(crate) const STARTUP_GRACE: Duration = Duration::from_secs(120);

/// What ONE look at a tracked pane established. Everything the two predicates
/// below judge, and nothing else, so they stay pure and exhaustively testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PaneEvidence {
    /// Is the pane's SHELL alive? (`TerminalInfo::is_alive`.)
    pub is_alive: bool,
    /// Does a `claude` live in its subtree right now? `None` = the process
    /// table could not be read, or the pane has no local pid.
    pub hosts_claude: Option<bool>,
    /// Has one EVER been seen here? See [`StewardMeta::claude_seen`].
    pub claude_seen: bool,
    /// How long the pane has existed, from `TerminalInfo::created_at`.
    pub age: Duration,
    /// Direct children of the pane's own root process. `None` = unreadable.
    /// This is NOT `ClaudeProbe`'s `top_level_children`, which counts children
    /// of the first `claude` and is therefore always 0 on a pane with none.
    pub shell_children: Option<usize>,
}

impl PaneEvidence {
    /// Has the startup window closed? A pane younger than [`STARTUP_GRACE`] is
    /// given the benefit of the doubt; one older is not.
    ///
    /// Age is wall-clock (`created_at` is a unix timestamp), so a clock that
    /// jumps BACKWARD saturates this to "not expired" — the safe direction,
    /// and self-correcting as soon as the clock is sane again.
    fn startup_window_closed(&self) -> bool {
        self.age >= STARTUP_GRACE
    }

    /// Is the pane provably empty of `claude` AND past the point where that
    /// could still mean "starting"? The shared core of both predicates below,
    /// which is why they cannot disagree.
    fn is_provably_vacant(&self) -> bool {
        self.hosts_claude == Some(false) && (self.claude_seen || self.startup_window_closed())
    }
}

/// PURE: is this pane still running the steward?
///
/// ## Why the shell's liveness is not the question
///
/// A steward IS a `claude`. The pane's shell outliving it is not the steward
/// running — it is a bare prompt. This mattered from the moment wind-down
/// started closing stewards: `graceful_exit` reaches its close callback only
/// after `claude` is proven gone, so a `CloseRefused` (ordinary — a single
/// `ClaudeProbe::Unreadable` on a contended box produces one) leaves a pane
/// that is REGISTERED and whose SHELL is alive, with no `claude` in it. Keyed
/// on `is_alive` alone, that pane answered `running: true` forever: the
/// undrain restart hit the single-instance guard, took a 409 (whose body
/// carries no `DeferClass` code, so it read as the benign "already running"
/// family), dropped the kind from the stopped-by-drain set, and logged "no
/// restart needed — already running".
///
/// ## Why the process table alone is not the answer either
///
/// `hosts_claude == Some(false)` is a single instantaneous observation, and it
/// is produced by THREE different pane states: one that has not started yet,
/// one whose `claude` has left, and one where `claude` never started at all.
/// Reading it as any one of them is wrong two thirds of the time. The other
/// two fields are what separate them — [`StewardMeta::claude_seen`] (evidence
/// it was once occupied) and [`STARTUP_GRACE`] (time enough that "not yet" has
/// stopped being credible) — and BOTH are needed, because each closes a route
/// the other cannot reach.
///
/// **Fail direction: a pane counts as running unless it is provably vacant.**
/// `None` keeps the old answer, and so does a `Some(false)` inside the startup
/// window on a pane that has never been occupied.
///
/// The asymmetry is deliberate. A false "running" costs a refused start an
/// operator can see and retry — PROVIDED the state it comes from can still be
/// left, which is exactly what `STARTUP_GRACE` guarantees and why an unbounded
/// "still starting" was not acceptable. A false "not running" costs two
/// stewards of one kind, and — measured against the code rather than asserted
/// — that is recoverable but not free: `stop` kills whichever `list()` yields
/// first, `close` drops it from the manager map, `prune_stale_meta` drops its
/// row, and the NEXT `status` then finds the survivor, so a second `stop` ends
/// it. Two stop calls, not zero. Temporarily invisible, not permanently
/// ungovernable — an earlier version of this comment claimed the latter, and
/// the overstatement is worth correcting because it is exactly the cost model
/// that should have caught the start-window hole above.
pub(crate) fn steward_pane_is_running(ev: &PaneEvidence) -> bool {
    ev.is_alive && !ev.is_provably_vacant()
}

/// PURE: is this pane a tracked steward that has been EMPTIED — provably
/// vacant, and holding nothing else that a close would destroy?
///
/// These are what a refused graceful close leaves behind (`CloseRefused` /
/// `CloseOutcomeUnknown` are reached only after `claude` is gone, and neither
/// closes the tab), plus the pane whose `claude` never started. Once the
/// liveness predicate above stopped mistaking them for the running steward,
/// the undrain starts a SECOND pane and the husk would be retained forever —
/// live shell so `prune_stale_meta` never evicts it, no top-level `claude` so
/// the wind-down census never sees it again, and nothing else closes it. One
/// leaked pane per drain/undrain cycle. See [`reap_emptied_panes`].
///
/// ## `shell_children == Some(0)` is a SAFETY clause, not thrift
///
/// Vacancy proves only that no `claude` is in the subtree. The husk is a bare
/// interactive shell in a visible tab, and an operator who typed `cargo build`
/// or a long `git` operation into it would have it closed underneath them with
/// no confirmation. So the reap additionally requires the shell to have no
/// children of its own — `snapshot.parent_map.get(&root_pid)`, which is the
/// shell's OWN children and not `ClaudeProbe::top_level_children` (that counts
/// children of the first `claude`, so on a pane with none it is always 0 and
/// would prove nothing here).
///
/// `None` — an unreadable table — does NOT reap. "Could not look" is never
/// evidence that a pane is empty.
///
/// A husk an operator has adopted is therefore never reaped, and that is the
/// intended outcome: it is their pane now. It is also no longer the steward,
/// so a fresh one can start beside it.
pub(crate) fn steward_pane_is_emptied(ev: &PaneEvidence) -> bool {
    ev.is_alive && ev.is_provably_vacant() && ev.shell_children == Some(0)
}

/// Does a `claude` live in the pane rooted at `root_pid`, as one already-taken
/// look sees it? `None` when the question cannot be answered — a remote pane
/// with no local pid, an unreadable table, or a pane holding a process only
/// Claude Code's registry could settle while the registry could not be read.
///
/// A `claude` is the graceful-exit probe's: an image named `claude`, OR a pid
/// a Claude Code registry record names, which is how an npm-installed
/// `claude` (running as `node … cli.js`) is seen — a steward launched by one
/// used to read `Some(false)` here, vacant, while it ran.
pub(crate) fn pane_hosts_claude(
    look: &crate::terminal::graceful_exit::PaneLook,
    root_pid: Option<u32>,
) -> Option<bool> {
    let root = root_pid?;
    match look.probe(root, &[]) {
        crate::terminal::graceful_exit::ClaudeProbe::Readable(view) => {
            Some(!view.subtree_claude.is_empty())
        }
        crate::terminal::graceful_exit::ClaudeProbe::Unreadable(_) => None,
    }
}

/// One tracked pane of a kind, with everything the two predicates above need.
struct TrackedPane {
    info: TerminalInfo,
    evidence: PaneEvidence,
}

/// The tracked panes of one kind, judged against an already-taken snapshot —
/// **and the `claude_seen` latch advanced where this look supplies the
/// evidence.**
///
/// The latch is advanced here rather than at start because start has nothing
/// to latch on: the pane is empty then, by construction.
///
/// **This is an OPPORTUNISTIC writer, not the one the latch relies on.** It
/// runs only when something calls an HTTP handler — `GET /stewards`, `GET
/// /steward/{kind}/status`, the start guard, the stop handler — and there is
/// no in-process poller behind any of them. On an unattended runner it may
/// never run at all, which is exactly how the first version of the latch
/// failed. The writer that is always reached is
/// [`record_claude_seen`], called by the wind-down executor from an exit
/// outcome carrying `claude_pids`; see [`StewardMeta::claude_seen`].
///
/// A poisoned store yields no latch, so every pane reads as `claude_seen:
/// false` — running, and never reaped. That is the safe direction for both
/// predicates.
fn tracked_panes(
    terminal_manager: &TerminalManager,
    kind: &str,
    look: &crate::terminal::graceful_exit::PaneLook,
    now_ms: u64,
) -> Vec<TrackedPane> {
    let tracked_ids = steward_meta_store()
        .lock()
        .map(|guard| tracked_ids_for_kind(&guard, kind))
        .unwrap_or_default();
    if tracked_ids.is_empty() {
        return Vec::new();
    }
    let observed: Vec<(TerminalInfo, Option<bool>, Option<usize>)> = terminal_manager
        .list()
        .into_iter()
        .filter(|info| tracked_ids.contains(&info.id))
        .map(|info| {
            let hosts = pane_hosts_claude(look, info.pid);
            let children = pane_child_count(look.snapshot(), info.pid);
            (info, hosts, children)
        })
        .collect();

    let mut latched: HashMap<String, bool> = HashMap::new();
    if let Ok(mut guard) = steward_meta_store().lock() {
        for (info, hosts, _) in &observed {
            if let Some(meta) = guard.get_mut(&info.id) {
                if *hosts == Some(true) {
                    meta.claude_seen = true;
                }
                latched.insert(info.id.clone(), meta.claude_seen);
            }
        }
    }

    observed
        .into_iter()
        .map(|(info, hosts_claude, shell_children)| {
            let evidence = PaneEvidence {
                is_alive: info.is_alive,
                hosts_claude,
                claude_seen: latched.get(&info.id).copied().unwrap_or(false),
                age: Duration::from_millis(now_ms.saturating_sub(info.created_at)),
                shell_children,
            };
            TrackedPane { info, evidence }
        })
        .collect()
}

/// Wall-clock now, in unix millis — the same base `TerminalInfo::created_at`
/// is stamped from, so the two subtract to a pane's age.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// How many direct children does the pane's own root process have? `None` when
/// the question cannot be answered — a remote pane with no local pid, or an
/// unreadable table.
///
/// The shell's OWN children, which is what [`steward_pane_is_emptied`] needs
/// and what `ClaudeProbe::top_level_children` is not.
pub(crate) fn pane_child_count(
    snapshot: &crate::process_capture::process_tree::ProcessSnapshot,
    root_pid: Option<u32>,
) -> Option<usize> {
    let root = root_pid?;
    if snapshot.is_unknown() {
        return None;
    }
    Some(snapshot.parent_map.get(&root).map_or(0, Vec::len))
}

/// Record that a `claude` was POSITIVELY OBSERVED in this pane — the latch
/// writer the backend owns.
///
/// Called by the wind-down executor from an outcome carrying `claude_pids`,
/// which is proof rather than inference. See [`StewardMeta::claude_seen`] for
/// why a writer reachable without an HTTP request is the whole point.
///
/// Returns whether a tracked row was updated; `false` means this terminal is
/// not a steward, which is the ordinary case for every other pane.
pub(crate) fn record_claude_seen(terminal_id: &str) -> bool {
    match steward_meta_store().lock() {
        Ok(mut guard) => match guard.get_mut(terminal_id) {
            Some(meta) => {
                let first = !meta.claude_seen;
                meta.claude_seen = true;
                if first {
                    debug!(
                        terminal_id,
                        kind = %meta.kind,
                        "steward: latched claude_seen from a graceful-exit outcome"
                    );
                }
                true
            }
            None => false,
        },
        Err(e) => {
            warn!(
                terminal_id,
                "steward: could not latch claude_seen — metadata store poisoned: {e}"
            );
            false
        }
    }
}

/// [`find_running_steward`] against an already-taken look.
///
/// The look is required rather than optional. A caller with nothing to judge
/// passes `PaneLook::default()`, whose empty snapshot makes
/// [`pane_hosts_claude`] answer `None` — the same fall-back-to-shell-liveness
/// behaviour an `Option::None` used to encode, without a second way to spell
/// it or an arm to keep in sync.
fn find_running_steward_in(
    terminal_manager: &TerminalManager,
    kind: &str,
    look: &crate::terminal::graceful_exit::PaneLook,
) -> Option<TerminalInfo> {
    tracked_panes(terminal_manager, kind, look, now_ms())
        .into_iter()
        .find(|pane| steward_pane_is_running(&pane.evidence))
        .map(|pane| pane.info)
}

/// Close the tracked panes of this kind that have been EMPTIED — see
/// [`steward_pane_is_emptied`] for what leaves them behind and why nothing
/// else ever removes them.
///
/// **Closing is safe precisely because of the predicate**, and the predicate
/// now carries two clauses rather than one. The snapshot proves there is no
/// `claude` in the subtree, so this cannot kill a live agent session — the act
/// D5 and served policy `production-and-cost` `runner-lifecycle` forbid. It
/// also proves the shell has no children of its own, so this cannot kill an
/// operator's `cargo build` either. An earlier version of this sentence read
/// "It is a bare shell being closed", which the vacancy clause alone does not
/// establish: it proves no `claude`, not nothing at all.
///
/// Returns how many it closed. Called from [`start_steward`] BEFORE the
/// single-instance guard, which is the moment the leak would otherwise
/// double: the undrain restart is about to open a second pane for a kind
/// whose first one is an empty husk.
///
/// ## The residual this call site leaves, and why it stays here
///
/// Reaping on `start` sweeps the ordinary cycle completely, because `undrain`
/// restarts each stopped kind through `start_steward`: drain → `CloseRefused`
/// → undrain → reap, with the husk gone before its replacement opens. What it
/// does NOT cover is a husk whose kind is never started again — a runner that
/// drains and then exits without ever undraining. That residual is **one husk
/// per kind per drain, bounded, and it dies with the process**.
///
/// An unconditional sweep on the wind-down tick would buy that narrow case at
/// the price of running this predicate — and therefore taking a process-table
/// snapshot — on every tick forever. That is the same trade declined for the
/// roster's own look (see [`look_for_kind`]: uncached, but skipped
/// entirely when nothing is tracked), and taking it here while declining it
/// there would be inconsistent. The tick is also the wrong edge: it is gated
/// on `Drained`, and the husk only becomes a leak on the UNDRAIN edge, which
/// is exactly where this call site sits.
async fn reap_emptied_panes(
    terminal_manager: &Arc<TerminalManager>,
    kind: &str,
    look: &crate::terminal::graceful_exit::PaneLook,
) -> usize {
    let emptied: Vec<String> = tracked_panes(terminal_manager, kind, look, now_ms())
        .into_iter()
        .filter(|pane| steward_pane_is_emptied(&pane.evidence))
        .map(|pane| pane.info.id)
        .collect();

    let mut closed = 0usize;
    for id in emptied {
        let mgr = terminal_manager.clone();
        let target = id.clone();
        match spawn_blocking_tracked(move || mgr.close(&target)).await {
            Ok(Ok(())) => {
                info!(
                    "steward: reaped emptied {} pane {} — shell alive, no claude in it",
                    kind, id
                );
                closed += 1;
                if let Ok(mut guard) = steward_meta_store().lock() {
                    guard.remove(&id);
                }
            }
            Ok(Err(e)) => warn!(
                "steward: could not close emptied {} pane {}: {}",
                kind, id, e
            ),
            Err(e) => warn!(
                "steward: reaper task for {} pane {} failed to join: {}",
                kind, id, e
            ),
        }
    }
    closed
}

/// Find the live terminal session tracked as the steward **of this kind**, if
/// any.
///
/// Keyed on terminal **id** via [`steward_meta_store`], NOT on `title`.
/// Manual testing (2026-07-19, temp-runner UI Bridge verification) found
/// that `title` could not serve as a durable single-instance marker on this
/// runner: PowerShell (and other shells) emit OSC 0/2 title-change escape
/// sequences, and xterm.js relayed those back into the terminal's title,
/// silently overwriting our title sentinel moments after the shell started.
/// Since plan
/// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
/// D3 the relay (`terminal_set_title` → `TerminalManager::set_title`) writes
/// the OSC string to `TerminalSession::activity_title` instead and leaves the
/// display title alone — but a title is still a label, not an identity, so
/// the id stays the key. The skill name is still set at creation as the
/// terminal's initial cosmetic label, but only the metadata-store id
/// membership is authoritative for "running".
///
/// Takes a look ONLY when this kind has a tracked pane to judge, so the common
/// "not running" answer stays free.
async fn find_running_steward(
    terminal_manager: &TerminalManager,
    kind: &str,
) -> Option<TerminalInfo> {
    let look = look_for_kind(terminal_manager, kind).await;
    find_running_steward_in(terminal_manager, kind, &look)
}

/// The local root pids of the live terminals whose ids `tracked` holds — the
/// subtrees a look must read Claude Code's registry for.
fn tracked_roots(
    terminal_manager: &TerminalManager,
    tracked: &std::collections::HashSet<String>,
) -> Vec<u32> {
    terminal_manager
        .list()
        .into_iter()
        .filter(|info| tracked.contains(&info.id))
        .filter_map(|info| info.pid)
        .collect()
}

/// A look for judging one kind's panes — the process table plus the registry
/// read for that kind's tracked panes — taken only when the kind has a tracked
/// pane, and otherwise the empty default (see [`find_running_steward_in`]). A
/// table read begun now, never the memo: the reaper closes a pane, and the
/// single-instance guard admits a second steward, because of what is ABSENT
/// from it.
async fn look_for_kind(
    terminal_manager: &TerminalManager,
    kind: &str,
) -> crate::terminal::graceful_exit::PaneLook {
    let tracked = steward_meta_store()
        .lock()
        .map(|guard| tracked_ids_for_kind(&guard, kind))
        .unwrap_or_default();
    if tracked.is_empty() {
        return Default::default();
    }
    crate::terminal::graceful_exit::PaneLook::take_fresh(&tracked_roots(terminal_manager, &tracked))
        .await
}

// ============================================================================
// Request / Response Types
// ============================================================================

/// Request body for `POST /steward/{kind}/start`.
#[derive(Debug, Deserialize)]
pub struct StewardStartRequest {
    /// Skill mode. The valid values are the launched skill's own, not a
    /// vocabulary this module owns — see [`StewardSpec::default_mode`].
    #[serde(default)]
    pub mode: Option<String>,
    /// `/loop` polling interval (e.g. `"5m"`).
    #[serde(default)]
    pub interval: Option<String>,
}

/// Response for `GET /steward/{kind}/status`, and one element of
/// `GET /stewards`.
#[derive(Debug, Serialize)]
pub struct StewardStatusResponse {
    /// Which steward this row describes.
    pub kind: String,
    pub label: String,
    pub skill: String,
    /// What `start` would use when the caller supplies nothing — surfaced so
    /// a UI can show the cadence it is about to launch without duplicating
    /// this table.
    pub default_mode: String,
    pub default_interval: String,
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<String>,
    /// Unix timestamp in milliseconds the steward's terminal was created at
    /// (the terminal's own `created_at`, not a separately-tracked value).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
}

/// Compute one steward's status — shared by `GET /steward/{kind}/status`, the
/// `GET /stewards` roster, and the single-instance guard in
/// `POST /steward/{kind}/start`.
fn steward_status_in(
    terminal_manager: &TerminalManager,
    spec: &'static StewardSpec,
    look: &crate::terminal::graceful_exit::PaneLook,
) -> StewardStatusResponse {
    let running = find_running_steward_in(terminal_manager, spec.kind, look);
    prune_stale_meta(terminal_manager);

    let base = StewardStatusResponse {
        kind: spec.kind.to_string(),
        label: spec.label.to_string(),
        skill: spec.skill.to_string(),
        default_mode: spec.default_mode.to_string(),
        default_interval: spec.default_interval.to_string(),
        running: false,
        session_id: None,
        mode: None,
        interval: None,
        started_at: None,
    };

    match running {
        Some(info) => {
            let (mode, interval) = steward_meta_store()
                .lock()
                .ok()
                .and_then(|guard| {
                    guard
                        .get(&info.id)
                        .map(|meta| (Some(meta.mode.clone()), Some(meta.interval.clone())))
                })
                .unwrap_or((None, None));

            StewardStatusResponse {
                running: true,
                session_id: Some(info.id.clone()),
                mode,
                interval,
                started_at: Some(info.created_at),
                ..base
            }
        }
        None => base,
    }
}

/// The longest `mode` or `interval` this endpoint will accept.
///
/// Every legitimate value is a short word (`autonomous`) or a duration
/// (`10m`); the cap exists so a pasted blob cannot become a multi-kilobyte
/// line typed into a live shell.
const MAX_LAUNCH_TOKEN_LEN: usize = 32;

/// Reject a `mode`/`interval` that would not survive being typed into a shell
/// as a bare word.
///
/// **This is the boundary that makes the endpoint a steward launcher rather
/// than an arbitrary local-command executor.** Both values are interpolated
/// into [`build_launch_command`] and the result is written straight into a PTY
/// (`session.write`, in [`steward_start_handler`]) — so every byte reaches a
/// live shell. Unvalidated, `{"mode":"autonomous; <anything>"}` runs
/// `<anything>` on the box, and a value containing `\r` or `\n` injects an
/// entire second command line, because the writer terminates the command with
/// `\r\n`. The runner's HTTP API is loopback-only, but "loopback" includes
/// every local process and every agent that can reach port 9876.
///
/// This deliberately validates **shape, not vocabulary**. The three skills
/// draw modes from different vocabularies (`observe`/`autonomous` versus
/// `report`/`reap`) and this module owns none of them — see
/// [`StewardSpec::default_mode`] — so an unrecognised-but-well-formed mode is
/// still forwarded, and the skill reports it itself. Quoting the value instead
/// of refusing it was rejected for the same reason `build_launch_command`
/// branches on the shell: the correct quoting differs between PowerShell and
/// POSIX, and a quoting bug here fails open.
fn validate_launch_token(value: &str, field: &str) -> Result<(), String> {
    if value.len() > MAX_LAUNCH_TOKEN_LEN {
        return Err(format!(
            "{} is too long ({} chars, max {})",
            field,
            value.len(),
            MAX_LAUNCH_TOKEN_LEN
        ));
    }
    // Alphanumerics plus `-`, `_` and `.`: enough for every mode the three
    // skills define and every `/loop` interval spelling (`5m`, `10m`, `1h30m`),
    // with no character a shell treats as syntax.
    if let Some(bad) = value
        .chars()
        .find(|&c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    {
        return Err(format!(
            "{} contains an unsupported character {:?} \
             (allowed: letters, digits, '-', '_', '.')",
            field, bad
        ));
    }
    Ok(())
}

/// Build the launch command typed into the PTY, platform-appropriate for the
/// env-var prefix. `TerminalSession::build_shell_command` (`terminal/session.rs`)
/// spawns `powershell.exe` on Windows and `$SHELL` (bash by default) on
/// other platforms, so the env-var syntax must match — the same convention
/// already used by the frontend's `buildAiLaunchCommand`
/// (`aiLaunchCommand.ts`): `$env:VAR="value"; cmd` on Windows,
/// `VAR=value cmd` (POSIX prefix form) elsewhere. The plan's literal
/// invocation is POSIX-shaped; this reproduces its effect on both shells
/// rather than typing bash syntax into a PowerShell prompt where it would not
/// parse.
///
/// The `enable_env` assignment is the load-bearing half: every steward skill
/// gates itself on that variable and does nothing at all when it is unset, so
/// a launch command that omitted it would start a session that reports itself
/// disabled on every iteration.
fn build_launch_command(spec: &StewardSpec, mode: &str, interval: &str) -> String {
    let mut base = format!("claude /loop {} /{} --mode={}", interval, spec.skill, mode);
    for arg in spec.extra_args {
        base.push(' ');
        base.push_str(arg);
    }
    if cfg!(target_os = "windows") {
        format!("$env:{}=\"1\"; {}", spec.enable_env, base)
    } else {
        format!("{}=1 {}", spec.enable_env, base)
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Get the TerminalManager from Tauri managed state (same helper pattern as
/// `mcp/terminals.rs::get_terminal_manager`).
fn get_terminal_manager(state: &ApiState) -> Arc<TerminalManager> {
    state
        .app_handle
        .state::<Arc<TerminalManager>>()
        .inner()
        .clone()
}

// ============================================================================
// Handlers
// ============================================================================

/// [`steward_status_in`] taking its own look. One look serves every kind, and
/// it is skipped entirely when nothing is tracked.
///
/// The memoized process table, not a fresh walk: this serves only the `GET
/// /stewards` roster a UI polls every couple of seconds, and closes, reaps and
/// admits nothing. Those act on absence and read [`look_for_kind`] (fresh).
async fn steward_status_all(terminal_manager: &TerminalManager) -> Vec<StewardStatusResponse> {
    let tracked: std::collections::HashSet<String> = steward_meta_store()
        .lock()
        .map(|guard| guard.keys().cloned().collect())
        .unwrap_or_default();
    let look = if tracked.is_empty() {
        Default::default()
    } else {
        crate::terminal::graceful_exit::PaneLook::take(&tracked_roots(terminal_manager, &tracked))
            .await
    };
    STEWARDS
        .iter()
        .map(|spec| steward_status_in(terminal_manager, spec, &look))
        .collect()
}

/// [`steward_status_in`] for ONE kind, taking its own look when that kind has
/// a tracked pane to judge.
async fn steward_status(
    terminal_manager: &TerminalManager,
    spec: &'static StewardSpec,
) -> StewardStatusResponse {
    let look = look_for_kind(terminal_manager, spec.kind).await;
    steward_status_in(terminal_manager, spec, &look)
}

/// `GET /stewards` — the whole roster with each steward's live status.
///
/// One request answers "what can this runner launch, and what is up right
/// now?", so a polling UI does not have to know the roster in advance or fan
/// out one request per kind.
pub async fn stewards_list_handler(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<ApiResponse<Vec<StewardStatusResponse>>>, (StatusCode, Json<ApiResponse<()>>)> {
    let terminal_manager = get_terminal_manager(&state);
    let rows = steward_status_all(&terminal_manager).await;
    Ok(Json(ApiResponse::success(rows)))
}

/// `GET /steward/{kind}/status` — is this steward running, and if so, which
/// terminal/mode/interval?
pub async fn steward_status_handler(
    State(state): State<Arc<ApiState>>,
    Path(kind): Path<String>,
) -> Result<Json<ApiResponse<StewardStatusResponse>>, (StatusCode, Json<ApiResponse<()>>)> {
    let spec = steward_spec(&kind).ok_or_else(|| unknown_kind_error(&kind))?;
    let terminal_manager = get_terminal_manager(&state);
    Ok(Json(ApiResponse::success(
        steward_status(&terminal_manager, spec).await,
    )))
}

/// `POST /steward/{kind}/start` — spawn this steward's PTY terminal session
/// server-side, mirroring `create_terminal_handler`
/// (`mcp/terminals.rs:137`). Refuses with 409 if a steward **of this kind** is
/// already running; different kinds coexist by design.
///
/// An HTTP caller is AUTONOMOUS under coord's device drain (plan
/// `2026-09-13-drained-runner-never-reaches-idle`, D3): while the device is
/// drained, or its drain state is unknown, this answers 409 and starts nothing.
/// The runner UI starts stewards through the [`steward_start`] Tauri command
/// instead, which is an operator action and is never deferred.
pub async fn steward_start_handler(
    State(state): State<Arc<ApiState>>,
    Path(kind): Path<String>,
    Json(request): Json<StewardStartRequest>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    start_steward_detached(
        state.app_handle.clone(),
        kind,
        request,
        crate::coord_drain_state::SpawnOrigin::Steward,
    )
    .await
}

/// `steward_start` — the runner UI's own start button. An operator sitting at
/// this runner (D3), so the coord device drain never defers it; the UI shows the
/// draining banner instead. Same validation, single-instance guard and launch as
/// `POST /steward/{kind}/start`. Returns that route's `data` object, or the
/// refusal text (prefixed with its HTTP status) as the error.
#[tauri::command]
pub async fn steward_start(
    app_handle: tauri::AppHandle,
    kind: String,
    mode: Option<String>,
    interval: Option<String>,
) -> Result<serde_json::Value, String> {
    match start_steward_detached(
        app_handle,
        kind,
        StewardStartRequest { mode, interval },
        crate::coord_drain_state::SpawnOrigin::OperatorTerminal,
    )
    .await
    {
        Ok(Json(resp)) => Ok(resp.data.unwrap_or(serde_json::Value::Null)),
        Err((status, Json(err))) => Err(format!(
            "{}: {}",
            status.as_u16(),
            err.error
                .unwrap_or_else(|| "steward start refused".to_string())
        )),
    }
}

/// Restart a steward the drained-runner wind-down stopped (plan
/// `2026-09-13-drained-runner-never-reaches-idle`, Phase 4 / D6).
///
/// Its own defaults are used, exactly as `POST /steward/{kind}/start` with an
/// empty body would: the runner does not persist the mode and interval a
/// stopped steward was launched with — the metadata store is in-memory and the
/// close removed the row — so reconstructing them would be invention. *"undrain
/// returns the runner to what it was running"* is satisfied at the roster's
/// granularity, and an operator who launched a non-default mode over the API
/// relaunches it the same way.
///
/// Carries [`SpawnOrigin::Steward`] — the AUTONOMOUS origin — deliberately: the
/// restart is the runner's own act, not an operator's, so it passes the same
/// gate every other autonomous steward start passes. A drain that re-armed
/// between the undrain decision and this call therefore defers it rather than
/// spawning into a drained device, and [`RestartOutcome::Deferred`] is what
/// says so — the caller KEEPS the kind owed, so the next undrain restarts it.
///
/// That sentence used to read *"the kind is already out of the stopped-by-drain
/// set, so nothing retries forever"*, which was the pre-S-2 behaviour: the
/// whole set was cleared before the restarts ran, so a deferral silently lost
/// the steward. Settlement is now per-kind and keyed on this outcome, and the
/// no-retry-forever property comes from the undrain edge being the only
/// trigger, not from the kind having already been dropped.
pub(crate) async fn restart_after_drain(
    app_handle: tauri::AppHandle,
    kind: &str,
) -> Result<RestartOutcome, String> {
    match start_steward_detached(
        app_handle,
        kind.to_string(),
        StewardStartRequest {
            mode: None,
            interval: None,
        },
        crate::coord_drain_state::SpawnOrigin::Steward,
    )
    .await
    {
        Ok(_) => Ok(RestartOutcome::Started),
        // 409 covers TWO families, and collapsing them loses a steward.
        //
        // * A DRAIN DEFERRAL — the drain re-armed between the undrain decision
        //   and this call. Nothing started, and nothing else will re-record the
        //   kind: there is no tab left to close, so the wind-down tick can never
        //   put it back in the stopped-by-drain set. The caller must keep it
        //   owed. `code` is exactly what says so — `api_refusal` stamps
        //   `DeferClass`'s `device_drained` / `drain_unreadable`.
        // * A LOADED MACHINE — the unattended spawn gate's `machine_loaded`.
        //   Nothing started; the kind stays owed and the wind-down executor's
        //   next tick retries it, exactly like a drain deferral.
        // * ANYTHING ELSE — already running (an operator restarted it by hand
        //   during the drain), or a start already in flight. Benign; nothing is
        //   owed, and the caller settles the kind out of its set.
        //
        // The "already running" arm is only benign because
        // `steward_pane_is_running` now asks whether a `claude` lives in the
        // pane. While it keyed on the SHELL, a pane wind-down had emptied
        // answered `running: true` forever and landed HERE, which dropped the
        // kind from the stopped-by-drain set and left the steward down.
        Err((StatusCode::CONFLICT, Json(err))) => {
            // A dispatch role closing the agent lane is a deferral too: the
            // kind stays owed, and the wind-down executor holds its undrain
            // until the role reopens the lane (`hold_undrain_for_role`).
            let deferred = err.code.as_deref().is_some_and(|code| {
                code == crate::coord_drain_state::DeferClass::Drained.code()
                    || code == crate::coord_drain_state::DeferClass::Unknown.code()
                    || code == crate::coord_drain_state::DeferClass::RoleClosed.code()
                    || code == crate::unattended_spawn_gate::MACHINE_LOADED_CODE
            });
            let reason = err
                .error
                .unwrap_or_else(|| "already running or deferred".to_string());
            Ok(if deferred {
                RestartOutcome::Deferred(reason)
            } else {
                RestartOutcome::NotNeeded(reason)
            })
        }
        Err((status, Json(err))) => Err(format!(
            "{}: {}",
            status.as_u16(),
            err.error
                .unwrap_or_else(|| "steward restart refused".to_string())
        )),
    }
}

/// What [`restart_after_drain`] achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RestartOutcome {
    /// A fresh steward session was started.
    Started,
    /// Nothing was started, and nothing is wrong: the reason is carried so the
    /// caller can log WHICH benign case it was.
    NotNeeded(String),
    /// The coord device drain deferred the restart — it re-armed between the
    /// undrain decision and this call. Nothing was started and the kind is
    /// STILL OWED: no tab is left to close, so nothing else will re-record it.
    Deferred(String),
}

/// Run [`start_steward`] detached from the caller's future, so a disconnecting
/// client cannot cancel a start whose PTY has already opened.
async fn start_steward_detached(
    app_handle: tauri::AppHandle,
    kind: String,
    request: StewardStartRequest,
    origin: crate::coord_drain_state::SpawnOrigin,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    // Detached, so a client that disconnects while the create runs off-worker
    // cannot drop this start after the PTY opened: the steward would never be
    // recorded, `stop` could not find it, and a retry would open a second pane.
    crate::spawn_off_worker::run_detached(start_steward(app_handle, kind, request, origin)).await
}

/// The shared start path behind the HTTP route and the Tauri command. `origin`
/// decides how the coord device drain applies: `Steward` (autonomous) is
/// deferred while the drain holds, `OperatorTerminal` is not. An autonomous
/// start also passes the unattended spawn gate, decided once: a loaded or busy
/// machine is a 409 `machine_loaded`, which the HTTP caller retries and
/// [`restart_after_drain`] keeps owed for the wind-down executor's next tick.
async fn start_steward(
    app_handle: tauri::AppHandle,
    kind: String,
    request: StewardStartRequest,
    origin: crate::coord_drain_state::SpawnOrigin,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let spec = steward_spec(&kind).ok_or_else(|| unknown_kind_error(&kind))?;
    let terminal_manager: Arc<TerminalManager> =
        app_handle.state::<Arc<TerminalManager>>().inner().clone();

    // Resolve and validate BEFORE taking the start claim or spawning anything,
    // so a malformed body is a clean 400 with no side effects — it neither
    // occupies the single-instance slot nor leaves a PTY behind.
    let mode = request
        .mode
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| spec.default_mode.to_string());
    let interval = request
        .interval
        .filter(|i| !i.is_empty())
        .unwrap_or_else(|| spec.default_interval.to_string());

    for (value, field) in [(&mode, "mode"), (&interval, "interval")] {
        if let Err(detail) = validate_launch_token(value, field) {
            warn!(
                "HTTP: Refusing to start {} — {} (value rejected before reaching the shell)",
                spec.skill, detail
            );
            return Err((StatusCode::BAD_REQUEST, Json(api_error(detail))));
        }
    }

    // Coord device drain (D3). After validation, so a malformed body is still a
    // clean 400; before the start claim, so a deferral occupies nothing; and
    // before the unattended spawn gate below, so a drained device answers
    // `device_drained` rather than `machine_loaded`. The deferral is counted on
    // the draining banner, keyed by steward kind.
    if let crate::coord_drain_state::DrainGate::Defer { reason, class } =
        crate::coord_drain_state::drain_gate_for_work(origin, &format!("steward:{}", spec.kind))
    {
        warn!("HTTP: Not starting {} — {reason}", spec.skill);
        return Err((
            StatusCode::CONFLICT,
            Json(crate::coord_drain_state::api_refusal(&reason, class)),
        ));
    }

    // Unattended spawn gate (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box,
    // D1). Decided ONCE — neither caller is held: the HTTP route answers 409
    // `machine_loaded`, and `restart_after_drain` keeps the kind owed for the
    // wind-down executor's next tick. After the drain read above (the gate decides
    // once and never holds, so it adds no wait for a drain to arm in), and before
    // the start claim, so a loaded machine never makes the operator's
    // own `steward_start` answer "already starting". The slot is committed
    // immediately before the PTY create; any refusal in between drops it, which
    // refunds it. An operator origin passes untouched.
    let unattended_slot = match crate::unattended_spawn_gate::check_request(
        origin,
        "steward terminal",
        &format!("steward:{}", spec.kind),
    ) {
        Ok(slot) => slot,
        Err(loaded) => {
            warn!("HTTP: Not starting {} now — {}", spec.skill, loaded.reason);
            return Err((StatusCode::CONFLICT, Json(loaded.api_refusal())));
        }
    };

    // Claim the start slot BEFORE the running-check, and hold it for the rest
    // of this handler (released on drop). Checking first and claiming later
    // would leave exactly the window this claim exists to close — see
    // [`starting_kinds`].
    let _claim = StartClaim::acquire(spec.kind).ok_or_else(|| {
        warn!(
            "HTTP: Refusing to start {} — another start of this kind is already in flight",
            spec.skill
        );
        (
            StatusCode::CONFLICT,
            Json(api_error(format!("{} is already starting", spec.skill))),
        )
    })?;

    // Reap this kind's emptied panes BEFORE the guard reads them. A refused
    // graceful close leaves a live shell with no `claude` in it, and nothing
    // else ever removes one: `prune_stale_meta` keeps it (the shell is alive)
    // and the wind-down census skips it (no top-level `claude`). Without this
    // the undrain restart below opens a second pane beside the husk and the
    // runner accumulates one per drain/undrain cycle.
    //
    // Its look is NOT reused for the guard. The guard takes its own,
    // deliberately: it must see the state AFTER these closes, and it is the
    // one read where a stale answer re-opens the double-start window.
    let reaper_look = look_for_kind(&terminal_manager, spec.kind).await;
    let reaped = reap_emptied_panes(&terminal_manager, spec.kind, &reaper_look).await;
    if reaped > 0 {
        info!(
            "HTTP: reaped {} emptied {} pane(s) before starting",
            reaped, spec.skill
        );
    }

    // Single-instance guard, PER KIND: refuse if `GET /steward/{kind}/status`
    // would report running: true. A merge-train steward must not block a
    // dev-ops one.
    let current = steward_status(&terminal_manager, spec).await;
    if current.running {
        let session_id = current.session_id.unwrap_or_default();
        warn!(
            "HTTP: Refusing to start {} — already running as terminal {}",
            spec.skill, session_id
        );
        return Err((
            StatusCode::CONFLICT,
            Json(api_error(format!(
                "{} is already running (terminal {})",
                spec.skill, session_id
            ))),
        ));
    }

    let launch_command = build_launch_command(spec, &mode, &interval);

    // The PTY opens next: keep the unattended gate's slot (paced to this moment).
    unattended_slot.commit().await;

    info!(
        "HTTP: Starting {} (mode={}, interval={})",
        spec.skill, mode, interval
    );

    // Every steward shares the `stewards-<n>` pages with the looping agents
    // (see `terminal::spawn_pages`) instead of landing on the operator's page,
    // under the restore-aware loads of `terminal::page_placement`.
    let placement = crate::terminal::spawn_pages::place(
        crate::terminal::spawn_pages::SpawnGroup::Steward,
        || {
            crate::terminal::page_placement::page_loads(
                &terminal_manager,
                crate::terminal::page_placement::lifecycle_store(&app_handle).as_deref(),
            )
        },
    );
    // `create` consumes `app_handle`; the post-create coord wiring needs it.
    let wiring_handle = app_handle.clone();
    // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-per-device-
    // session-load, Phase 4): the instant before the terminal exists, and an
    // AppHandle kept back from the one `create` consumes.
    let spawn_since = crate::session::run_record_emitter::spawn_clock_ms();
    let facts_app = app_handle.clone();
    // Off the API runtime's workers: this create can block for seconds to
    // minutes (see `spawn_off_worker`).
    let created = {
        let terminal_manager = terminal_manager.clone();
        let page_id = placement.page_id().to_string();
        crate::spawn_off_worker::run_terminal_create_off_worker(move || {
            terminal_manager.create(
                Some(spec.skill.to_string()),
                None, // working_dir — default to workspace root
                Some(page_id),
                None, // cols — default
                None, // rows — default
                app_handle,
                None, // command override — interactive shell, we type the command in
                // The shared session-env contribution. No isolated edit context here
                // (a steward runs in the shared checkout), so `QONTINUI_SESSION_WORKTREES`
                // is omitted exactly as before — but a steward is an agent session and
                // must still learn where the plans live. See `agent_worktree::session_env`.
                // No tenant key either: a steward runs under the machine default tenant
                // (`None` below), so it reads the device-default directories.
                crate::agent_worktree::session_env::session_extra_env(None, None),
                // UNATTENDED spawn — respect the critical floor. A steward is a
                // long-running autonomous agent session; starting one on a box
                // that is already out of commit is how the incident's `claude`-inside-a-
                // terminal deaths happened. The refusal returns as this endpoint's error
                // body (with lane/headroom/floor), and stewards are explicitly
                // restartable, so a refusal defers the steward rather than losing it.
                false,
                // Interactive shell; the skill command is typed in afterwards and the
                // account is chosen then, so the every-account mint applies.
                crate::terminal::TrustArm::AccountChosenLater,
                // A steward session runs under the machine default tenant.
                None,
                // `Steward` from the HTTP door, `OperatorTerminal` from the runner UI.
                origin,
            )
        })
        .await
    };
    // Listed by the manager now (or failed): the reservation would double-count.
    placement.release();
    match created {
        Ok(info) => {
            info!("HTTP: Created {} terminal: {}", spec.skill, info.id);
            // Run ledger: a steward session, its skill named, under the origin
            // the caller stated (`Steward`, or `OperatorTerminal` from the
            // runner UI). The claude the steward command launches in this shell
            // inherits the facts.
            crate::session::run_record_emitter::stamp_spawn_facts(
                &facts_app,
                &info.id,
                crate::session::run_record_emitter::SpawnFacts::new(origin)
                    .spawn_kind(spec.kind)
                    .skill(crate::session::run_record_emitter::valid_first_command(
                        spec.skill,
                    )),
                spawn_since,
            );

            // Recording the terminal id is what makes this steward reachable
            // by `status` and `stop`. If it fails we must NOT leave the PTY
            // running: an unrecorded steward reports as absent and answers
            // `stop` with a 404, which is precisely the ungovernable-steward
            // failure this module exists to prevent. Close what we just
            // opened and report the failure instead of leaking it.
            // Reduce the lock result to a plain `Result<(), String>` in its own
            // statement. A `PoisonError` carries the `MutexGuard`, which is not
            // `Send`, so holding it across the `.await` below would make this
            // handler's future non-`Send` and it would stop satisfying axum's
            // `Handler` bound — a compile error whose message names the route,
            // not the guard. Scoping the lock here drops it before any await.
            let recorded: Result<(), String> = match steward_meta_store().lock() {
                Ok(mut guard) => {
                    guard.insert(
                        info.id.clone(),
                        StewardMeta {
                            kind: spec.kind.to_string(),
                            mode: mode.clone(),
                            interval: interval.clone(),
                            // Nothing to latch yet — the pane is empty by
                            // construction at this instant, and stays so until
                            // the detached launch task has typed the command
                            // and `claude` has started.
                            claude_seen: false,
                        },
                    );
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            };

            if let Err(detail) = recorded {
                error!(
                    "HTTP: steward metadata store poisoned while registering {} \
                     (terminal {}): {} — closing the terminal rather than leaking \
                     an unstoppable steward",
                    spec.skill, info.id, detail
                );
                let mgr = terminal_manager.clone();
                let orphan = info.id.clone();
                // Not `let _`: a `JoinError` here means the PTY this handler
                // just refused to leak WAS leaked, and it is now an
                // unrecorded, unstoppable steward — exactly the failure the
                // comment above invokes. Say so; there is nothing left to
                // retry with.
                match spawn_blocking_tracked(move || mgr.close(&orphan)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => error!(
                        "HTTP: failed to close the orphaned {} terminal {}: {} — \
                         it is now an unrecorded steward",
                        spec.skill, info.id, e
                    ),
                    Err(e) => error!(
                        "HTTP: the orphan-close task for {} terminal {} did not \
                         join: {} — the PTY is LEAKED and unreachable by stop",
                        spec.skill, info.id, e
                    ),
                }
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(api_error(format!(
                        "Failed to register {}: metadata store unavailable",
                        spec.skill
                    ))),
                ));
            }

            // The post-create coord wiring every create door shares. A steward
            // is NOT exempt from it, and never was on purpose: it is a
            // terminal-hosted agent session like any other, and without a
            // coord row it could not be ended from another device (plan
            // 2026-11-05-remote-session-end-reaches-the-target-but-cannot-end-a-real-session,
            // Phase 4; see `commands::terminal::coord_wiring`). Fresh, not
            // pane-keyed: this door has no restore round-trip. Before the
            // launch command is typed, so the output pipe sees its first bytes.
            let intent = crate::commands::terminal::coord_wiring::terminal_shell_intent(
                Some(spec.skill),
                "Steward session",
                None,
                None,
                None,
                None,
                None,
            );
            let registry = wiring_handle
                .try_state::<Arc<crate::session::SessionRegistry>>()
                .map(|r| r.inner().clone());
            crate::commands::terminal::coord_wiring::finish_terminal_create(
                &terminal_manager,
                registry.as_ref(),
                Some(&wiring_handle),
                &info.id,
                None,
                intent,
                crate::commands::terminal::coord_wiring::CoordRegistration::FreshPinned,
                None,
                "steward_start",
            )
            .await;

            // Type the launch command in after a short delay for shell
            // initialization — identical pattern to `create_terminal_handler`'s
            // `initial_command` handling (`mcp/terminals.rs:194-205`).
            //
            // Manual testing (2026-07-19, temp-runner UI Bridge verification)
            // initially misread this as a `$` → `$$` corruption bug: reading
            // the buffer via `?format=text` (ANSI-stripped) visually mangles
            // PSReadLine's per-token syntax-highlighting colors into what
            // looks like a doubled leading character. The raw (base64,
            // un-stripped) buffer confirmed the actual bytes PowerShell
            // receives are byte-for-byte correct, and PowerShell's own
            // `\x1b]633;E;...` shell-integration readback echoes the exact,
            // uncorrupted command line back — this write path has no bug.
            // The "Syntaxfehler" seen in that same manual test traced to an
            // unrelated, pre-existing `claude` PowerShell **function**
            // already defined in the test machine's own `$PROFILE`
            // (confirmed via `Get-Command claude` → `Function`, not the CLI
            // binary) whose own body has a syntax error — an environment
            // issue on that machine, out of scope for this plan.
            let mgr = terminal_manager.clone();
            let tid = info.id.clone();
            let cmd = launch_command.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if let Some(session) = mgr.get(&tid) {
                    let cmd = format!("{}\r\n", cmd);
                    let _ = session.write(
                        cmd.as_bytes(),
                        crate::terminal::session::PtyWriteCaller::StewardLaunchCommand,
                    );
                }
            });

            Ok(Json(ApiResponse::success(serde_json::json!({
                "id": info.id,
                "kind": spec.kind,
                "title": spec.skill,
                "mode": mode,
                "interval": interval,
            }))))
        }
        Err(e) => {
            error!("HTTP: Failed to start {}: {}", spec.skill, e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to start {}: {}", spec.skill, e))),
            ))
        }
    }
}

/// Query for `POST /steward/{kind}/stop`.
#[derive(Debug, Default, Deserialize)]
pub struct StewardStopQuery {
    /// `boundary` for the GRACEFUL variant (plan
    /// `2026-09-13-drained-runner-never-reaches-idle`, D6). Anything else — or
    /// absent — keeps the shipped kill.
    pub at: Option<String>,
}

/// The `at=` value that selects the graceful stop.
pub const STOP_AT_BOUNDARY: &str = "boundary";

/// PURE: does this `at=` select the graceful variant? Exact match, so a
/// mistyped value takes the DOCUMENTED default (the kill) rather than silently
/// becoming the other one.
pub fn stops_at_boundary(at: Option<&str>) -> bool {
    at.map(str::trim) == Some(STOP_AT_BOUNDARY)
}

/// The `?at=boundary` stop of the running steward `spec` in terminal
/// `terminal_id`: `TerminalManager::graceful_exit`, presenting NO close
/// authority, answered as the stop route's body.
///
/// No authority, because a steward stop is an HTTP door any local process
/// reaches, and only the lifecycle Closer will mint one (plan
/// `2026-10-28-one-session-lifecycle-authority`, Phase 14 / R0a). So while the
/// steward's `claude` is in the pane, this is refused `no_close_authority`
/// before a byte is typed. The answer is `stopped: false` with that outcome,
/// and the metadata row is kept, so `status` and the default stop still reach
/// the steward. A pane whose `claude` is already gone answers `NoLiveClaude`,
/// as before.
///
/// Split out of [`steward_stop_handler`] so its refusal is testable without an
/// `AppHandle`. The handler resolves the running steward, then calls this.
pub(crate) async fn stop_at_boundary(
    manager: &Arc<TerminalManager>,
    spec: &StewardSpec,
    terminal_id: &str,
) -> Result<serde_json::Value, (StatusCode, Json<ApiResponse<()>>)> {
    info!(
        "HTTP: Stopping {} at its iteration boundary (terminal {})",
        spec.skill, terminal_id
    );
    let outcome = manager
        .graceful_exit(
            terminal_id,
            crate::terminal::graceful_exit::DEFAULT_DEADLINE,
            None,
            crate::terminal::graceful_exit::ChildExemptions::none(),
        )
        .await
        .map_err(|e| {
            error!("HTTP: Failed to stop {} gracefully: {}", spec.skill, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to stop {}: {}", spec.skill, e))),
            )
        })?;
    let stopped = matches!(
        outcome,
        crate::terminal::graceful_exit::GracefulExitOutcome::Exited { .. }
    );
    // Only a real exit retires the metadata row. A steward left running
    // must stay reachable by `status` and `stop`.
    if stopped {
        if let Ok(mut guard) = steward_meta_store().lock() {
            guard.remove(terminal_id);
        }
    } else {
        warn!(
            outcome = outcome.word(),
            "HTTP: {} was NOT stopped at its boundary — left running: {:?}", spec.skill, outcome
        );
    }
    Ok(serde_json::json!({
        "stopped": stopped,
        "kind": spec.kind,
        "session_id": terminal_id,
        "at": STOP_AT_BOUNDARY,
        "outcome": outcome,
    }))
}

/// `POST /steward/{kind}/stop` — stop this steward's tracked terminal session.
///
/// Two variants, selected by `?at=`:
///
/// * **default** — the shipped `TerminalManager::close` kill path
///   (`terminal/manager.rs:221`, same as `close_terminal_handler`,
///   `mcp/terminals.rs:387`). Immediate, and it kills the `claude` in the pane.
/// * **`?at=boundary`** — `TerminalManager::graceful_exit` ([`stop_at_boundary`]):
///   types `/exit` at the steward's idle window (its `/loop` iteration
///   boundary), waits for `claude` to leave, and only then closes the tab.
///   Never kills a live `claude` (D5), so it can answer `exit_stuck` and leave
///   the steward RUNNING — the response says which, and the caller must read
///   it rather than assume a 200 means stopped. Since plan
///   `2026-10-28-one-session-lifecycle-authority` Phase 14 (R0a) it presents
///   no close authority, so while the steward's `claude` is in the pane it
///   answers `stopped: false`, `no_close_authority`, and types nothing.
///
/// This is the same graceful path the wind-down executor uses; the difference
/// is only that this one is asked for, so it does not wait for the idle window
/// to have lasted a grace period — `graceful_exit` refuses on its own if the
/// pane is not at an empty prompt.
pub async fn steward_stop_handler(
    State(state): State<Arc<ApiState>>,
    Path(kind): Path<String>,
    axum::extract::Query(query): axum::extract::Query<StewardStopQuery>,
) -> Result<Json<ApiResponse<serde_json::Value>>, (StatusCode, Json<ApiResponse<()>>)> {
    let spec = steward_spec(&kind).ok_or_else(|| unknown_kind_error(&kind))?;
    let terminal_manager = get_terminal_manager(&state);

    let info = find_running_steward(&terminal_manager, spec.kind)
        .await
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(api_error(format!("{} is not running", spec.skill))),
            )
        })?;

    let manager = terminal_manager.clone();
    let terminal_id = info.id.clone();

    if stops_at_boundary(query.at.as_deref()) {
        return stop_at_boundary(&manager, spec, &terminal_id)
            .await
            .map(|body| Json(ApiResponse::success(body)));
    }

    info!("HTTP: Stopping {} (terminal {})", spec.skill, terminal_id);

    spawn_blocking_tracked(move || manager.close(&terminal_id))
        .await
        .map_err(|e| {
            error!(
                "HTTP: spawn_blocking error closing {} terminal: {}",
                spec.skill, e
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Internal error: {}", e))),
            )
        })?
        .map_err(|e| {
            error!("HTTP: Failed to stop {}: {}", spec.skill, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(api_error(format!("Failed to stop {}: {}", spec.skill, e))),
            )
        })?;

    if let Ok(mut guard) = steward_meta_store().lock() {
        guard.remove(&info.id);
    }

    Ok(Json(ApiResponse::success(serde_json::json!({
        "stopped": true,
        "kind": spec.kind,
        "session_id": info.id,
    }))))
}

// ============================================================================
// Routes
// ============================================================================

/// Create routes for this module.
pub fn routes() -> axum::Router<Arc<ApiState>> {
    use axum::routing::{get, post};

    axum::Router::new()
        .route("/stewards", get(stewards_list_handler))
        .route("/steward/{kind}/status", get(steward_status_handler))
        .route("/steward/{kind}/start", post(steward_start_handler))
        .route("/steward/{kind}/stop", post(steward_stop_handler))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Assert that `values` has no duplicates, naming the offender.
    fn assert_unique(values: impl Iterator<Item = &'static str>, field: &str) {
        let mut seen: Vec<&str> = values.collect();
        let before = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(
            before,
            seen.len(),
            "duplicate {} in the steward roster — remaining: {:?}",
            field,
            seen
        );
    }

    /// A pane with the given evidence, defaulted to the ordinary running
    /// steward so each test states only what it is about.
    fn ev() -> PaneEvidence {
        PaneEvidence {
            is_alive: true,
            hosts_claude: Some(true),
            claude_seen: true,
            age: Duration::from_secs(3600),
            shell_children: Some(0),
        }
    }

    /// B-1: a steward is a `claude`, not a shell. The pane wind-down emptied
    /// has a LIVE shell and no `claude`, and keying on the shell made it answer
    /// `running: true` forever — which swallowed the undrain restart as a
    /// benign "already running" 409 and left the steward down.
    #[test]
    fn a_pane_whose_claude_left_is_not_a_running_steward() {
        assert!(!steward_pane_is_running(&PaneEvidence {
            hosts_claude: Some(false),
            claude_seen: true,
            ..ev()
        }));
        // ...and the ordinary running case still is.
        assert!(steward_pane_is_running(&ev()));
        // A dead pane is not running whatever the process table says.
        for hosts in [Some(true), Some(false), None] {
            assert!(!steward_pane_is_running(&PaneEvidence {
                is_alive: false,
                hosts_claude: hosts,
                ..ev()
            }));
        }
    }

    /// B3-1: the START WINDOW. Between `TerminalManager::create` returning and
    /// `claude` appearing — a detached task, a 300 ms sleep, then a program
    /// start — the pane is alive, has a real root pid, and provably hosts no
    /// `claude`. That is the same observation as an emptied pane.
    ///
    /// Reading it as "not running" is not a cosmetic wrong answer: the roster
    /// IS the single-instance guard, so for that whole window `start` would
    /// admit a SECOND steward of the kind.
    #[test]
    fn a_steward_that_has_not_arrived_yet_is_still_running() {
        assert!(
            steward_pane_is_running(&PaneEvidence {
                hosts_claude: Some(false),
                claude_seen: false,
                age: Duration::from_secs(2),
                ..ev()
            }),
            "an empty pane that has NEVER hosted a claude, inside the startup \
             window, is starting — not stopped"
        );
    }

    /// B4-1, the other half. "Still starting" must be BOUNDED. A pane whose
    /// `claude` never started at all has no evidence to latch on — the
    /// precedent is a shell function shadowing the CLI — so without a time
    /// bound it stays "running" forever, every future start of the kind is
    /// refused, and no autonomous path can clear it: `restart_after_drain`
    /// only ever calls `start`, and a retry is exactly what does not help.
    #[test]
    fn a_claude_that_never_arrived_stops_counting_as_starting() {
        let never_started = PaneEvidence {
            hosts_claude: Some(false),
            claude_seen: false,
            age: STARTUP_GRACE,
            ..ev()
        };
        assert!(
            !steward_pane_is_running(&never_started),
            "past STARTUP_GRACE an empty pane is a failed start, not a pending one"
        );
        // And it is reapable, so the next start of the kind can succeed
        // without an operator ever touching it.
        assert!(steward_pane_is_emptied(&never_started));

        // The boundary is the constant itself, not a hardcoded duration.
        let one_tick_earlier = PaneEvidence {
            age: STARTUP_GRACE - Duration::from_millis(1),
            ..never_started
        };
        assert!(steward_pane_is_running(&one_tick_earlier));
        assert!(!steward_pane_is_emptied(&one_tick_earlier));
    }

    /// FAIL DIRECTION. An unanswerable process table must keep the old
    /// answer, because a false "not running" admits a second steward of the
    /// kind. Recoverable — two stop calls, not zero — but two is not zero.
    #[test]
    fn an_unreadable_process_table_keeps_the_pane_running() {
        for seen in [true, false] {
            for age in [Duration::ZERO, STARTUP_GRACE * 10] {
                let e = PaneEvidence {
                    hosts_claude: None,
                    claude_seen: seen,
                    age,
                    ..ev()
                };
                assert!(
                    steward_pane_is_running(&e),
                    "a pane counts as running unless it is PROVEN vacant"
                );
                assert!(
                    !steward_pane_is_emptied(&e),
                    "and is never reaped on a guess"
                );
            }
        }
    }

    /// S4-1: vacancy proves no `claude`. It does NOT prove the pane is empty
    /// — the husk is an interactive shell in a visible tab, and an operator
    /// may have typed a build into it. The reap must not close that.
    #[test]
    fn a_husk_an_operator_is_using_is_never_reaped() {
        let adopted = PaneEvidence {
            hosts_claude: Some(false),
            claude_seen: true,
            shell_children: Some(1),
            ..ev()
        };
        assert!(
            !steward_pane_is_emptied(&adopted),
            "a shell with a child of its own is somebody's work, not a husk"
        );
        // It is still not the steward, so a fresh one can start beside it.
        assert!(!steward_pane_is_running(&adopted));

        // An unreadable child count is not evidence of emptiness either.
        assert!(!steward_pane_is_emptied(&PaneEvidence {
            shell_children: None,
            ..adopted
        }));
    }

    /// The reaper's predicate fires only on states that genuinely leak, and
    /// never on one where closing could destroy something.
    #[test]
    fn only_a_vacant_childless_pane_is_reaped() {
        assert!(steward_pane_is_emptied(&PaneEvidence {
            hosts_claude: Some(false),
            claude_seen: true,
            ..ev()
        }));

        // Never on a starting pane — closing one of those races the launch.
        assert!(!steward_pane_is_emptied(&PaneEvidence {
            hosts_claude: Some(false),
            claude_seen: false,
            age: Duration::from_secs(1),
            ..ev()
        }));
        // Never on an occupied pane. This is the load-bearing one: the reaper
        // CLOSES, and closing a pane that hosts a live `claude` is the act D5
        // and `runner-lifecycle` forbid.
        assert!(!steward_pane_is_emptied(&ev()));
        // A dead pane needs no reaping; `prune_stale_meta` already has it.
        assert!(!steward_pane_is_emptied(&PaneEvidence {
            is_alive: false,
            hosts_claude: Some(false),
            ..ev()
        }));
    }

    /// The two predicates never both hold: nothing is reaped while it counts
    /// as the running steward.
    ///
    /// N4-1: this is exhaustive over the predicates' whole input domain, so
    /// for the PURE functions it is a proof rather than a sample. It says
    /// nothing about the call site, which makes two observations at different
    /// instants — `reap_emptied_panes` and the single-instance guard each take
    /// their own snapshot, deliberately (see `start_steward`). Exclusivity of
    /// the predicates does not extend to exclusivity across two looks.
    #[test]
    fn a_reaped_pane_is_never_a_running_one() {
        for is_alive in [true, false] {
            for hosts_claude in [Some(true), Some(false), None] {
                for claude_seen in [true, false] {
                    for age in [
                        Duration::ZERO,
                        STARTUP_GRACE - Duration::from_millis(1),
                        STARTUP_GRACE,
                    ] {
                        for shell_children in [Some(0), Some(2), None] {
                            let e = PaneEvidence {
                                is_alive,
                                hosts_claude,
                                claude_seen,
                                age,
                                shell_children,
                            };
                            assert!(
                                !(steward_pane_is_running(&e) && steward_pane_is_emptied(&e)),
                                "{e:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// `?at=boundary` selects the GRACEFUL stop; everything else keeps the
    /// shipped kill. Exact match, so a typo takes the documented default
    /// rather than silently becoming the other variant.
    #[test]
    fn only_an_exact_at_boundary_selects_the_graceful_stop() {
        assert!(stops_at_boundary(Some("boundary")));
        assert!(stops_at_boundary(Some("  boundary  ")));
        assert!(!stops_at_boundary(None));
        for other in [
            "",
            "Boundary",
            "boundry",
            "iteration-boundary",
            "kill",
            "now",
        ] {
            assert!(!stops_at_boundary(Some(other)), "{other:?}");
        }
    }

    /// R0a, the steward stop's `?at=boundary`, entered at the stop route's
    /// own boundary arm. The running steward's pane holds one live `claude`
    /// with ZERO children, at an empty prompt: a steward sitting at its
    /// `/loop` boundary, the moment this stop exists for. Refused
    /// `no_close_authority`, and reported in the route's body
    /// (`stopped: false`). Nothing typed, nothing killed; the pane stays
    /// registered and its metadata row is kept.
    #[tokio::test(start_paused = true)]
    async fn the_boundary_stop_is_refused_no_close_authority_on_a_live_steward() {
        let pane = crate::terminal::session::tests::live_claude_pane();
        let tm = Arc::new(TerminalManager::new());
        let id = "steward-r0a-boundary-stop";
        tm.insert_for_test(id, pane.session.clone());
        let spec = steward_spec("merge-train").expect("a roster kind");
        steward_meta_store().lock().unwrap().insert(
            id.to_string(),
            StewardMeta {
                kind: spec.kind.to_string(),
                mode: spec.default_mode.to_string(),
                interval: spec.default_interval.to_string(),
                claude_seen: true,
            },
        );

        let body = stop_at_boundary(&tm, spec, id).await;
        let kept = steward_meta_store().lock().unwrap().remove(id).is_some();

        let body = body.expect("a refused stop still answers 200 with its outcome");
        assert_eq!(body["stopped"], false);
        assert_eq!(body["at"], STOP_AT_BOUNDARY);
        assert_eq!(body["outcome"]["outcome"], "no_close_authority");
        assert_eq!(
            body["outcome"]["claude_pids"],
            serde_json::json!(pane.claude_pids)
        );
        assert!(pane.typed().is_empty(), "typed into a live steward");
        assert_eq!(pane.kills(), 0);
        assert!(
            tm.get(id).is_some(),
            "the steward's pane must stay registered"
        );
        assert!(
            kept,
            "a steward left running must stay reachable by status and stop"
        );
    }

    /// R0c-2 at the steward: a steward launched by an npm-installed Claude
    /// Code runs as `node`. A registry record naming that pid makes the pane
    /// host a `claude` — never vacant, so never reaped as an emptied husk —
    /// and a registry that could not be read leaves it UNKNOWN (`None`, which
    /// both predicates read as "running, not reaped").
    #[test]
    fn a_registry_named_node_steward_hosts_claude_and_an_unread_registry_is_unknown() {
        use crate::process_capture::process_tree::ProcessSnapshot;
        use crate::terminal::graceful_exit::{PaneLook, RegistryWitness};

        let table = || {
            // A live read: `Default` alone is a stale table, which reads UNKNOWN.
            let mut snap = ProcessSnapshot {
                stale: false,
                ..ProcessSnapshot::default()
            };
            for (pid, ppid, name) in [(100, 1, "bash"), (210, 100, "node")] {
                snap.parent_map.entry(ppid).or_default().push(pid);
                snap.creation_times.insert(pid, 10);
                snap.names.insert(pid, name.to_string());
            }
            snap
        };
        let named = PaneLook::from_parts(&[100], table(), RegistryWitness::naming(&[210]));
        assert_eq!(pane_hosts_claude(&named, Some(100)), Some(true));
        let unnamed = PaneLook::from_parts(&[100], table(), RegistryWitness::naming(&[]));
        assert_eq!(pane_hosts_claude(&unnamed, Some(100)), Some(false));
        let unread = PaneLook::from_parts(
            &[100],
            table(),
            RegistryWitness::unreadable("a sessions dir could not be listed"),
        );
        assert_eq!(pane_hosts_claude(&unread, Some(100)), None);
        let husk = PaneEvidence {
            is_alive: true,
            hosts_claude: pane_hosts_claude(&unread, Some(100)),
            claude_seen: true,
            age: STARTUP_GRACE * 2,
            shell_children: Some(0),
        };
        assert!(steward_pane_is_running(&husk));
        assert!(!steward_pane_is_emptied(&husk));
    }

    /// R0c-2 through the steward roster's own consumer: a tracked steward pane
    /// whose `claude` is an npm-installed `node`, named by a Claude Code
    /// registry record in the look, is found RUNNING — not a vacant husk that
    /// a start would reap and double.
    #[tokio::test]
    async fn a_steward_running_as_an_npm_claude_is_found_running() {
        use crate::process_capture::process_tree::ProcessSnapshot;
        use crate::terminal::graceful_exit::{PaneLook, RegistryWitness};
        use crate::terminal::session::tests::{npm_claude_pane_as, NPM_CLAUDE_PID};

        // The roster finds a pane through `TerminalManager::list`, which names
        // it by its session's own id, so the session must carry the id it is
        // registered and tracked under, as it does in production.
        let id = "steward-r0c2-npm";
        let pane = npm_claude_pane_as(id);
        let root = pane.session.child_pid().expect("a local pane");
        let tm = TerminalManager::new();
        tm.insert_for_test(id, pane.session.clone());
        let spec = steward_spec("merge-train").expect("a roster kind");
        steward_meta_store().lock().unwrap().insert(
            id.to_string(),
            StewardMeta {
                kind: spec.kind.to_string(),
                mode: spec.default_mode.to_string(),
                interval: spec.default_interval.to_string(),
                claude_seen: true,
            },
        );
        // A live read: `Default` alone is a stale table, which reads UNKNOWN.
        let mut snap = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        for (pid, ppid, name) in [(root, 1, "bash"), (NPM_CLAUDE_PID, root, "node")] {
            snap.parent_map.entry(ppid).or_default().push(pid);
            snap.creation_times.insert(pid, 10);
            snap.names.insert(pid, name.to_string());
        }
        let look = PaneLook::from_parts(&[root], snap, RegistryWitness::naming(&[NPM_CLAUDE_PID]));

        let found = find_running_steward_in(&tm, spec.kind, &look).map(|info| info.id);
        steward_meta_store().lock().unwrap().remove(id);

        assert_eq!(found.as_deref(), Some(id));
    }

    #[test]
    fn roster_kinds_are_unique() {
        // `kind` is both the routing key and the single-instance key, so a
        // duplicate silently makes one steward unreachable.
        assert_unique(STEWARDS.iter().map(|s| s.kind), "kind");
    }

    #[test]
    fn roster_enablement_variables_are_unique() {
        // The highest-consequence data error in this table is a copy-paste
        // that gives two stewards the SAME enablement variable: the launch
        // command would then set a flag the started skill does not read, so
        // that steward runs and refuses to act on every iteration — which is
        // indistinguishable from a healthy idle watch, and is the exact bug
        // this roster was introduced to fix. Uniqueness is checked separately
        // from `kind` because the leak-check in
        // `launch_command_sets_the_skills_own_enablement_variable` skips any
        // pair whose variables are equal, so without this assertion that
        // error would pass every other test in this file.
        assert_unique(STEWARDS.iter().map(|s| s.enable_env), "enable_env");
        assert_unique(STEWARDS.iter().map(|s| s.skill), "skill");
    }

    #[test]
    fn roster_matches_the_skill_documents() {
        // A SECOND, INDEPENDENT copy of the three variable names, transcribed
        // from the skill documents that own them:
        //   merge-train-steward.md:84   COORD_MERGE_STEWARD_ENABLED
        //   dev-ops-steward.md:157      COORD_DEVOPS_STEWARD_ENABLED
        //   cleanup-steward.md:63       QONTINUI_CLEANUP_STEWARD_ENABLED
        // Everything else in this file derives its expectations from STEWARDS
        // itself and so cannot fail on a wrong name. This can.
        let expected: &[(&str, &str, &str, &str)] = &[
            (
                "merge-train",
                "COORD_MERGE_STEWARD_ENABLED",
                "autonomous",
                "5m",
            ),
            (
                "dev-ops",
                "COORD_DEVOPS_STEWARD_ENABLED",
                "autonomous",
                "10m",
            ),
            (
                "cleanup",
                "QONTINUI_CLEANUP_STEWARD_ENABLED",
                "report",
                "15m",
            ),
        ];
        assert_eq!(
            STEWARDS.len(),
            expected.len(),
            "roster changed size — update this transcription from the skill docs"
        );
        for (kind, env, mode, interval) in expected {
            let spec = steward_spec(kind).unwrap_or_else(|| panic!("{} missing from roster", kind));
            assert_eq!(spec.enable_env, *env, "{} enablement variable", kind);
            assert_eq!(spec.default_mode, *mode, "{} default mode", kind);
            assert_eq!(
                spec.default_interval, *interval,
                "{} default interval",
                kind
            );
        }
    }

    #[test]
    fn tracked_ids_for_kind_does_not_mix_kinds() {
        // The per-kind single-instance guard is only correct if this filter
        // is: a merge-train session leaking into dev-ops' id set would let
        // `stop` kill the wrong steward.
        let mut store: HashMap<String, StewardMeta> = HashMap::new();
        for (id, kind) in [
            ("term-a", "merge-train"),
            ("term-b", "dev-ops"),
            ("term-c", "dev-ops"),
        ] {
            store.insert(
                id.to_string(),
                StewardMeta {
                    kind: kind.to_string(),
                    mode: "autonomous".to_string(),
                    interval: "5m".to_string(),
                    claude_seen: false,
                },
            );
        }

        let merge = tracked_ids_for_kind(&store, "merge-train");
        assert_eq!(merge.len(), 1);
        assert!(merge.contains("term-a"));

        let dev_ops = tracked_ids_for_kind(&store, "dev-ops");
        assert_eq!(dev_ops.len(), 2);
        assert!(dev_ops.contains("term-b") && dev_ops.contains("term-c"));
        assert!(
            !dev_ops.contains("term-a"),
            "dev-ops picked up a merge-train terminal"
        );

        // A kind with no rows must be empty, not everything.
        assert!(tracked_ids_for_kind(&store, "cleanup").is_empty());
    }

    #[test]
    fn start_claim_excludes_a_concurrent_start_of_the_same_kind_only() {
        let first = StartClaim::acquire("merge-train").expect("first claim");
        assert!(
            StartClaim::acquire("merge-train").is_none(),
            "a second concurrent start of the same kind must be refused"
        );
        // A different kind is unaffected — stewards of different kinds are
        // meant to coexist.
        let other = StartClaim::acquire("dev-ops").expect("a different kind is not blocked");
        drop(other);

        drop(first);
        // Released on drop, so the kind can start again afterwards.
        assert!(
            StartClaim::acquire("merge-train").is_some(),
            "the claim must be released on drop, or that kind can never start again"
        );
    }

    #[test]
    fn spec_lookup_matches_by_kind_and_rejects_unknown() {
        assert_eq!(
            steward_spec("dev-ops").map(|s| s.skill),
            Some("dev-ops-steward")
        );
        assert_eq!(
            steward_spec("merge-train").map(|s| s.skill),
            Some("merge-train-steward")
        );
        // The skill name is NOT the kind; looking one up by skill must miss.
        assert!(steward_spec("dev-ops-steward").is_none());
        assert!(steward_spec("nope").is_none());
    }

    #[test]
    fn launch_command_sets_the_skills_own_enablement_variable() {
        // The discriminating assertion: each steward must get ITS variable,
        // not a shared one. `COORD_MERGE_STEWARD_ENABLED=1 claude
        // /dev-ops-steward` would launch a session whose gate never opens.
        for spec in STEWARDS {
            let cmd = build_launch_command(spec, spec.default_mode, spec.default_interval);
            assert!(
                cmd.contains(spec.enable_env),
                "{} launch command omits {}: {}",
                spec.kind,
                spec.enable_env,
                cmd
            );
            assert!(
                cmd.contains(&format!("/{} ", spec.skill)),
                "{} launch command does not invoke /{}: {}",
                spec.kind,
                spec.skill,
                cmd
            );
            for other in STEWARDS {
                if other.enable_env != spec.enable_env {
                    assert!(
                        !cmd.contains(other.enable_env),
                        "{} launch command leaks {}'s variable: {}",
                        spec.kind,
                        other.kind,
                        cmd
                    );
                }
            }
        }
    }

    #[test]
    fn build_launch_command_is_shell_appropriate() {
        let spec = steward_spec("merge-train").expect("merge-train is in the roster");
        let cmd = build_launch_command(spec, "observe", "5m");
        if cfg!(target_os = "windows") {
            assert_eq!(
                cmd,
                "$env:COORD_MERGE_STEWARD_ENABLED=\"1\"; claude /loop 5m /merge-train-steward --mode=observe"
            );
        } else {
            assert_eq!(
                cmd,
                "COORD_MERGE_STEWARD_ENABLED=1 claude /loop 5m /merge-train-steward --mode=observe"
            );
        }
    }

    #[test]
    fn build_launch_command_honors_custom_mode_and_interval() {
        let spec = steward_spec("merge-train").expect("merge-train is in the roster");
        let cmd = build_launch_command(spec, "autonomous", "10m");
        assert!(cmd.contains("--mode=autonomous"));
        assert!(cmd.contains("/loop 10m"));
    }

    #[test]
    fn only_the_self_arming_steward_is_told_not_to_loop() {
        // `dev-ops-steward` arms its own `/loop`; wrapping it in one without
        // `--no-loop` leaves two loops driving a single session. The other two
        // skills do not recognise the flag at all, so passing it would be an
        // unknown argument rather than a harmless extra.
        let dev_ops = build_launch_command(
            steward_spec("dev-ops").expect("dev-ops is in the roster"),
            "autonomous",
            "10m",
        );
        assert!(dev_ops.ends_with("--no-loop"), "got: {}", dev_ops);

        for kind in ["merge-train", "cleanup"] {
            let spec = steward_spec(kind).expect("in the roster");
            let cmd = build_launch_command(spec, spec.default_mode, spec.default_interval);
            assert!(
                !cmd.contains("--no-loop"),
                "{} got --no-loop: {}",
                kind,
                cmd
            );
        }
    }

    #[test]
    fn every_roster_default_survives_validation() {
        // The gate runs on the RESOLVED values, so a roster default that the
        // validator rejects would make that steward permanently unlaunchable
        // from the UI button (which sends an empty body and therefore always
        // takes the defaults). This is the assertion that couples the two.
        for spec in STEWARDS {
            assert!(
                validate_launch_token(spec.default_mode, "mode").is_ok(),
                "{} default mode {:?} is rejected by its own launcher",
                spec.kind,
                spec.default_mode
            );
            assert!(
                validate_launch_token(spec.default_interval, "interval").is_ok(),
                "{} default interval {:?} is rejected by its own launcher",
                spec.kind,
                spec.default_interval
            );
        }
    }

    #[test]
    fn validation_accepts_the_modes_the_skills_actually_define() {
        // Shape, not vocabulary: this module does not own any skill's mode
        // list, so every well-formed word from every skill must pass —
        // including the ones no roster row uses as a default (`observe` after
        // a major change, `reap` for a mutating cleanup run).
        for value in ["observe", "autonomous", "report", "reap"] {
            assert!(
                validate_launch_token(value, "mode").is_ok(),
                "{} must be forwardable",
                value
            );
        }
        for value in ["5m", "10m", "15m", "1h30m", "90s"] {
            assert!(
                validate_launch_token(value, "interval").is_ok(),
                "{} must be forwardable",
                value
            );
        }
    }

    #[test]
    fn validation_rejects_values_that_would_reach_the_shell_as_syntax() {
        // Each of these is a working local-command execution against the
        // launcher if the value is interpolated unchecked: the resulting line
        // is typed verbatim into a PTY. `\r` matters as much as `;` — the
        // writer appends `\r\n`, so an embedded carriage return submits an
        // entire second command line.
        for payload in [
            "autonomous; calc",
            "autonomous && whoami",
            "autonomous | whoami",
            "autonomous\rcalc",
            "autonomous\ncalc",
            "$(whoami)",
            "`whoami`",
            "autonomous ; rm -rf /",
            "--mode=x --dangerously-skip-permissions",
        ] {
            let err = match validate_launch_token(payload, "mode") {
                Ok(()) => panic!("{:?} must be refused, not typed into a shell", payload),
                Err(e) => e,
            };
            assert!(
                err.contains("mode"),
                "the refusal must name the offending field: {}",
                err
            );
        }

        // Length is capped independently of the character set — an
        // all-alphanumeric blob is well-formed but still has no business
        // being typed into a shell.
        let long = "a".repeat(MAX_LAUNCH_TOKEN_LEN + 1);
        assert!(validate_launch_token(&long, "interval").is_err());
        assert!(validate_launch_token(&"a".repeat(MAX_LAUNCH_TOKEN_LEN), "interval").is_ok());
    }

    #[test]
    fn a_rejected_value_never_reaches_the_built_command() {
        // Belt-and-braces: prove the payload the validator refuses WOULD have
        // been interpolated verbatim, so this test fails if a future refactor
        // starts sanitising in `build_launch_command` and drops the gate.
        let spec = steward_spec("merge-train").expect("merge-train is in the roster");
        let payload = "autonomous; calc";
        assert!(validate_launch_token(payload, "mode").is_err());
        assert!(
            build_launch_command(spec, payload, "5m").contains("; calc"),
            "build_launch_command does not quote — the validator is the only guard"
        );
    }

    #[test]
    fn unknown_kind_error_names_the_valid_kinds() {
        let (status, Json(body)) = unknown_kind_error("bogus");
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.success);

        // Read the MESSAGE, not just the status. An earlier version of this
        // test destructured the body away and so passed against an empty
        // error string — it asserted a property of `STEWARDS` rather than of
        // the function under test.
        let message = body.error.expect("error envelope carries a message");
        assert!(
            message.contains("bogus"),
            "message should quote the offending kind: {}",
            message
        );
        for spec in STEWARDS {
            assert!(
                message.contains(spec.kind),
                "message should name the valid kind '{}' so a caller can \
                 self-correct: {}",
                spec.kind,
                message
            );
        }
    }
}
