//! The `idle_at_prompt` operator-touch trigger (plan
//! `2026-08-27-operator-touch-observation-runner-emitter`, Phase B2, §2a's
//! RESOLVED seam).
//!
//! ## Why this rides `context_watcher`'s tick instead of the looping-agent
//! ## supervisor's
//!
//! The plan's own first draft routed this through
//! `looping_agent_supervisor.rs`'s ticker. That seam sees only terminals
//! reached via a REGISTERED LOOPING AGENT (`LoopingAgentRegistry::list()`),
//! not ordinary operator sessions — instrumenting it would measure a subset
//! of the fleet and report the number as the whole fleet, which is exactly
//! the "emission gap reading as a good week" failure the plan's own Risks
//! section warns about. `terminal::context_watcher::scan_terminals_once`
//! rides the SAME auto-response grid-scan tick but evaluates EVERY live
//! terminal, keyed per terminal id — the right population. This module is a
//! sibling to `context_watcher`, not a change to it, so the two once-per-
//! session latches (context-handoff's and this one's) never share a keyspace
//! and cannot suppress each other.
//!
//! ## "Once per episode", not "once per terminal forever"
//!
//! `context_watcher`'s own `mark_fired` is a permanent once-per-terminal
//! latch, correct for context-handoff (a terminal that hands off is done).
//! An idle-at-prompt touch is different: a terminal can go idle, become busy
//! again (the operator or the agent responds), and go idle again later — a
//! NEW episode that should be counted again. So this module does not reuse
//! `mark_fired`'s keyspace; instead it tracks, per terminal id, the
//! `since_ms` of the idle episode it last fired for
//! ([`qontinui_runner_lib::wind_down::GridIdle::Idle`], via
//! `TerminalSession::observe_grid_idle`, the SAME tracked-idle-window
//! primitive `wind_down` already carries per pane — reused rather than
//! re-implementing a second copy of the idle debounce).
//!
//! A changed `since_ms` alone is not a new wait: the tracker restarts it on
//! any redraw at the prompt (a resize, a status-line refresh, hook output).
//! ONE wait is ONE touch (plan `2026-10-05-operator-touch-close-path` Phase 3):
//! a tick fires only for an episode its latch has not fired for AND while the
//! terminal holds no live idle open
//! ([`crate::session::operator_touch_close::OpenTouchStore::holds_live_idle_open`]).
//! That open stops counting once a path takes it — the first input, the
//! episode's end (two consecutive `Busy` ticks, which also release the latch)
//! or the terminal's death, even when that close then fails to be recorded —
//! and only then can the pane's next wait fire.
//!
//! Even if two ticks raced past those checks, coord's `ON CONFLICT
//! (idempotency_key) DO NOTHING` on the same 60s bucket absorbs the duplicate
//! — the latch only saves the wasted round trip (plan §2a's resolution: "a
//! latch at the source is cheaper... but the idempotency key's epoch bucket
//! bounds it").
//!
//! ## Only a pane that hosts `claude` counts
//!
//! The idle heuristic (`snapshot_looks_idle`) keys on Claude Code's `❯`
//! input caret, and plain shell prompts draw the same glyph (starship,
//! zsh-pure). Every terminal created through `terminal_create` gets a coord
//! mirror, so a bare shell tab sitting at its prompt would otherwise read as
//! an agent waiting on the operator and be recorded as one — inflating the
//! very metric this store exists to measure. So before a candidate fires,
//! the scan proves a `claude` process lives in the pane's inclusive process
//! subtree (`mcp::steward::pane_hosts_claude`, the probe the steward already
//! uses) — a `claude` image, or a pid a Claude Code registry record names
//! (an npm-installed `claude` runs as `node`). The process-table snapshot and
//! that registry read are taken at most once per tick and ONLY when some pane
//! is about to fire, so the steady-state tick stays as cheap as before.
//!
//! Three outcomes, see [`decide_candidate`]: proven `claude` → emit; proven
//! no `claude` → the episode is settled without a touch (no re-probe until
//! the pane's next idle episode); could not tell → no touch, episode left
//! open. A pane with no local pid (a remote pane) is never a candidate here,
//! and an unreadable table decides nothing and backs further probes off for
//! [`UNREADABLE_PROBE_BACKOFF_MS`]. "Could not look" is never recorded as a
//! touch.
//!
//! ## The threshold
//!
//! 60 seconds — the same width as [`crate::session::operator_touch`]'s dedup
//! bucket, and the plan's own reasoning for it: Claude Code's `Notification`
//! idle event fires at 60s, so one idle episode maps to one bucket either
//! way this is observed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tracing::warn;

/// How long a terminal must have looked continuously idle before this counts
/// as an `idle_at_prompt` touch, in milliseconds. Same width as
/// [`crate::session::operator_touch::BUCKET_WIDTH_SECS`] — see the module
/// docs for why.
const IDLE_THRESHOLD_MS: i64 = crate::session::operator_touch::BUCKET_WIDTH_SECS * 1000;

/// Per-terminal `since_ms` of the idle episode this watcher last SETTLED —
/// fired a touch for, or proved hosts no `claude` (module docs). A terminal
/// whose CURRENT episode is unsettled is simply absent, or present with a
/// different `since_ms` (a NEW episode has started). Never pruned except for
/// terminals no longer live — mirrors `context_watcher::SCAN_GATE`'s own
/// liveness prune.
static LAST_SETTLED_SINCE_MS: Mutex<Option<HashMap<String, FiredLatch>>> = Mutex::new(None);

/// How long to wait before re-taking the process-table snapshot after one
/// came back unreadable. On Windows a snapshot is a PowerShell/WMI spawn
/// bounded by its own timeout; without this a persistently failing table
/// would cost one such spawn on every grid-scan tick.
const UNREADABLE_PROBE_BACKOFF_MS: i64 = 60_000;

/// Wall-clock millis before which no process-table snapshot is taken (the
/// backoff above). `0` = no backoff in force.
static PROBE_NOT_BEFORE_MS: Mutex<i64> = Mutex::new(0);

/// How many emitted `idle_at_prompt` touches [`EMITTED_IDLE_TOUCHES`] keeps
/// per terminal: the history `GET /operator-touches/idle-at-prompt` lists
/// beside the key of the touch still open for the pane's current wait (which
/// it reads from the open-touch store, not from this history).
pub const IDLE_TOUCH_HISTORY: usize = 8;

/// One `idle_at_prompt` touch this runner emitted (plan
/// `2026-10-01-overlord-session-supervisor-classifies-stops-and-absorbs-avoidable-escalations`
/// Phase 4). `key` is the caller-form idempotency key the runner enqueued it
/// under (coord stores it tenant-prefixed; its classify door takes this
/// caller form): the only address `coord_operator_touch_classify` accepts
/// for a touch older than its 15-minute `kind` window, and the `touch_key`
/// an overlord intervention row names when it absorbed this stop.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmittedIdleTouch {
    pub key: String,
    /// Start of the idle episode the touch was emitted for (wall-clock ms).
    pub idle_since_ms: i64,
    /// When the touch was enqueued (wall-clock ms).
    pub emitted_at_ms: i64,
}

/// Per live terminal id, the touches emitted for it, newest first, at most
/// [`IDLE_TOUCH_HISTORY`]. In memory only: a runner restart forgets them, so
/// an empty list is UNKNOWN to a reader, never "no touch". Pruned with
/// [`LAST_SETTLED_SINCE_MS`], for terminals no longer live.
static EMITTED_IDLE_TOUCHES: Mutex<Option<HashMap<String, Vec<EmittedIdleTouch>>>> =
    Mutex::new(None);

/// Record one emitted touch for `terminal_id`, newest first, bounded.
fn record_emitted_idle_touch(terminal_id: &str, touch: EmittedIdleTouch) {
    let mut guard = EMITTED_IDLE_TOUCHES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let list = guard
        .get_or_insert_with(HashMap::new)
        .entry(terminal_id.to_string())
        .or_default();
    list.insert(0, touch);
    list.truncate(IDLE_TOUCH_HISTORY);
}

/// The touches this runner emitted for `terminal_id`, newest first.
pub fn emitted_idle_touches(terminal_id: &str) -> Vec<EmittedIdleTouch> {
    let guard = EMITTED_IDLE_TOUCHES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .and_then(|m| m.get(terminal_id))
        .cloned()
        .unwrap_or_default()
}

/// PURE: keep the touch ledger of live terminals only, so a closed
/// terminal's touches cannot outlive it.
fn retain_live_touches(
    map: &mut HashMap<String, Vec<EmittedIdleTouch>>,
    live: &std::collections::HashSet<&String>,
) {
    map.retain(|tid, _| live.contains(tid));
}

/// Record the touch an idle episode's emit enqueued. `None` means the
/// emitter is disarmed and enqueued nothing, so nothing is recorded.
/// Returns whether a touch was recorded.
fn record_enqueued_idle_touch(
    terminal_id: &str,
    idle_since_ms: i64,
    emitted_at_ms: i64,
    key: Option<String>,
) -> bool {
    let Some(key) = key else {
        return false;
    };
    record_emitted_idle_touch(
        terminal_id,
        EmittedIdleTouch {
            key,
            idle_since_ms,
            emitted_at_ms,
        },
    );
    true
}

/// What one idle candidate's episode resolves to, given whether its pane is
/// proven to host a `claude` process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateDecision {
    /// A `claude` is in the pane — record the `idle_at_prompt` touch.
    Emit,
    /// Proven no `claude` (a shell at its own `❯` prompt) — settle the
    /// episode without a touch, so it is not re-probed every tick.
    SettleWithoutTouch,
    /// Could not tell — no touch, episode left open for a later tick.
    Undecided,
}

/// Pure: map `pane_hosts_claude`'s three-valued answer to a decision.
fn decide_candidate(hosts_claude: Option<bool>) -> CandidateDecision {
    match hosts_claude {
        Some(true) => CandidateDecision::Emit,
        Some(false) => CandidateDecision::SettleWithoutTouch,
        None => CandidateDecision::Undecided,
    }
}

fn settle_episode(tid: String, since_ms: i64) {
    let mut guard = LAST_SETTLED_SINCE_MS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_with(HashMap::new).insert(
        tid,
        FiredLatch {
            since_ms,
            busy_ticks: 0,
        },
    );
}

/// One terminal's fired idle episode: the `since_ms` it fired for, and how
/// many CONSECUTIVE ticks have since read the pane `Busy` (plan
/// `2026-10-05-operator-touch-close-path` Phase 3, D4's episode-end row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FiredLatch {
    since_ms: i64,
    busy_ticks: u32,
}

/// Consecutive `Busy` ticks that END a fired idle episode. Two, not one: a
/// single busy frame can be a transient redraw at the prompt, and closing the
/// open on it would turn the human's answer that follows into a
/// `self_resolved`.
const EPISODE_END_BUSY_TICKS: u32 = 2;

/// One grid-scan tick: evaluate every live terminal's tracked idle window and
/// emit an `idle_at_prompt` touch for any terminal that just crossed
/// [`IDLE_THRESHOLD_MS`] in its CURRENT idle episode and whose pane is proven
/// to host a `claude` process (module docs). Called from the same tick as
/// `context_watcher::scan_terminals_once` — see
/// `terminal::auto_response::scan_once_blocking`.
///
/// Best-effort by construction: `observe_grid_idle` and `operator_touch::emit`
/// are synchronous and lock-bounded. The one heavier call, the process-table
/// snapshot, runs only on a tick where some pane is about to fire, at most
/// once per tick, and is itself timeout-bounded. The tick already runs on a
/// blocking-pool thread (`auto_response::scan_once_blocking`), so blocking on
/// it here never parks an async worker.
pub fn scan_idle_touches_once() {
    use tauri::Manager;

    let Some(app) = crate::tauri_app_handle::current() else {
        return;
    };
    let Some(tm) = app.try_state::<Arc<crate::terminal::TerminalManager>>() else {
        return;
    };
    let registry = app
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .map(|s| s.inner().clone());
    let Some(registry) = registry else {
        return;
    };

    // Close path (plan `2026-10-05-operator-touch-close-path` Phase 3, D4):
    // the terminals holding a remembered open are read BEFORE the live
    // snapshot, so an open remembered after the snapshot cannot be mistaken
    // for an orphan of a terminal the snapshot predates.
    let open_touch_terminals = registry.coord_sync().open_touches().terminal_ids();

    // A holder-adopted pane keeps its terminal id across a restart, and the
    // boot sweep adopts it on a thread of its own, possibly after this tick.
    // What the sweep may still adopt is read BEFORE the live snapshot, the same
    // discipline as the candidates above: a pane the sweep has finished with by
    // the time of this read is already in the snapshot (the adoption inserts
    // the terminal before it releases its hold).
    let sweep = crate::terminal::holder_boot_sweep::sweep_status(std::time::Duration::ZERO);
    let adoption_pending: std::collections::HashSet<String> = open_touch_terminals
        .iter()
        .filter(|t| crate::terminal::holder_boot_sweep::adoption_pending(t.as_str()))
        .cloned()
        .collect();

    let sessions = tm.sessions_snapshot();

    // A remembered open whose terminal is gone (removed, exited, or minted by
    // a previous process — a created terminal's id is fresh per process, so
    // this is also the startup recovery) is closed `abandoned`. A pane the
    // boot sweep may still adopt is live, not an orphan: the lifecycle poll
    // holds such a pane the same way (`held || adoption_pending`).
    {
        let alive: std::collections::HashSet<&str> = sessions
            .iter()
            .filter(|(_, s)| s.is_alive())
            .map(|(t, _)| t.as_str())
            .collect();
        crate::session::operator_touch_close::close_orphaned(
            &registry,
            &open_touch_terminals,
            |tid| alive.contains(tid) || adoption_may_be_pending(tid, &sweep, &adoption_pending),
        );
    }

    // Prune entries for terminals that have gone away, so a closed terminal's
    // id cannot outlive it in this map (same discipline as
    // `context_watcher::SCAN_GATE::retain_live`).
    {
        let live: std::collections::HashSet<&String> = sessions.iter().map(|(t, _)| t).collect();
        let mut guard = LAST_SETTLED_SINCE_MS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(map) = guard.as_mut() {
            map.retain(|tid, _| live.contains(tid));
        }
        drop(guard);
        let mut emitted = EMITTED_IDLE_TOUCHES
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(map) = emitted.as_mut() {
            retain_live_touches(map, &live);
        }
    }

    // Candidates: live, coord-mirrored, idle past the threshold, and not yet
    // settled for this episode. Collected first so the process-table snapshot
    // below is taken only when at least one exists.
    let mut candidates = Vec::new();
    for (tid, session) in sessions {
        // An exited pane stays in the snapshot (a non-zero exit is kept
        // visible), and its frozen last frame can read as "idle at the
        // prompt" forever. A dead process is not waiting on the operator.
        if !session.is_alive() {
            continue;
        }
        // No local pid (a remote pane) ⇒ the `claude`-host proof below can
        // never be made here, and skipping now keeps such a pane from
        // forcing a process-table snapshot on every tick.
        if session.child_pid().is_none() {
            continue;
        }
        let Some(coord_session_id) = session.coord_session_id() else {
            // No coord mirror ⇒ nothing to attribute the touch to. Not an
            // error: plenty of terminals (a bare shell tab, a session whose
            // registration failed) never get one.
            continue;
        };
        let state = session.observe_grid_idle();

        // D4's "episode ends with no input" (plan
        // `2026-10-05-operator-touch-close-path` Phase 3): the pane has left
        // the idle episode this latch fired for. An input that answered it
        // already took its open; whatever is left closes `self_resolved`, and
        // the latch is released.
        // Read before the latch map is locked: the two locks are never nested.
        let holds_reloaded_idle_open = registry
            .coord_sync()
            .open_touches()
            .holds_reloaded_idle_open(&tid);
        let episode_ended = {
            let mut guard = LAST_SETTLED_SINCE_MS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let map = guard.get_or_insert_with(HashMap::new);
            let mut latch = map.get(&tid).copied();
            seed_latch_for_reloaded_open(&mut latch, holds_reloaded_idle_open, &state);
            let ended = idle_episode_step(&mut latch, &state);
            match latch {
                Some(l) => map.insert(tid.clone(), l),
                None => map.remove(&tid),
            };
            ended
        };
        if episode_ended {
            crate::session::operator_touch_close::close_idle_episode(&registry, &tid);
        }

        let since_ms = match state {
            qontinui_runner_lib::wind_down::GridIdle::Idle { since_ms } => since_ms,
            qontinui_runner_lib::wind_down::GridIdle::Busy { .. }
            | qontinui_runner_lib::wind_down::GridIdle::Unknown => continue,
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        if now_ms - since_ms < IDLE_THRESHOLD_MS {
            continue;
        }

        let latch = {
            let guard = LAST_SETTLED_SINCE_MS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|m| m.get(&tid).copied())
        };
        // ONE wait is ONE touch (plan `2026-10-05-operator-touch-close-path`
        // Phase 3): a repaint restarts `since_ms` while the pane still waits,
        // so a live idle open on this terminal suppresses a new touch until
        // that open is closed by some path.
        let holds_live_open = registry
            .coord_sync()
            .open_touches()
            .holds_live_idle_open(&tid);
        if !should_fire_idle_touch(latch, since_ms, holds_live_open) {
            continue;
        }
        candidates.push((tid, session, coord_session_id, since_ms));
    }
    if candidates.is_empty() {
        return;
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    if now_ms
        < *PROBE_NOT_BEFORE_MS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    {
        return;
    }
    // One look for every candidate: the process table, plus Claude Code's
    // registry read for the candidates' subtrees — an npm-installed `claude`
    // runs as `node`, and only its registry record says it is a `claude`.
    let roots: Vec<u32> = candidates
        .iter()
        .filter_map(|(_, session, _, _)| session.child_pid())
        .collect();
    let look =
        tauri::async_runtime::block_on(crate::terminal::graceful_exit::PaneLook::take(&roots));
    if look.snapshot().is_unknown() {
        // Unreadable (or stale) table: nothing can be proven for any
        // candidate this tick.
        *PROBE_NOT_BEFORE_MS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = now_ms + UNREADABLE_PROBE_BACKOFF_MS;
        warn!(
            candidates = candidates.len(),
            "operator_touch_watch: process table unreadable — idle_at_prompt candidates left undecided, retrying after backoff"
        );
        return;
    }

    let mut left_undecided = 0usize;
    for (tid, session, coord_session_id, since_ms) in candidates {
        match decide_candidate(crate::mcp::steward::pane_hosts_claude(
            &look,
            session.child_pid(),
        )) {
            CandidateDecision::Emit => {}
            CandidateDecision::SettleWithoutTouch => {
                settle_episode(tid, since_ms);
                continue;
            }
            CandidateDecision::Undecided => {
                left_undecided += 1;
                continue;
            }
        }

        // `&str`, not `Option` — a terminal with no identity-seam pin reports
        // an empty string, which `touch_payload` already treats as absent.
        //
        // Latch the episode ONLY on a successful enqueue. `emit`'s `Err` means
        // the LOCAL outbox append itself failed (disk full, poisoned lock) —
        // nothing was durably recorded — so latching here regardless would
        // silently drop the touch for the rest of a continuous idle episode,
        // which for a wedged terminal can be hours. Leaving it unlatched
        // means the very next tick retries, at the cost of one extra
        // synchronous append attempt per tick until it succeeds.
        //
        // Backstop first. Reaching here means no LIVE idle open is held (one
        // would have suppressed this episode above), so this can never close
        // an open whose episode is still live. What it does close is an older
        // idle open put back after a failed close (input, episode end or
        // death): it retries that close with the words already decided —
        // `self_resolved` for a failed episode end, `answered` for a failed
        // input — before the new episode opens.
        crate::session::operator_touch_close::close_idle_episode(&registry, &tid);

        match crate::session::operator_touch::emit(
            &registry,
            coord_session_id,
            crate::session::operator_touch::KIND_IDLE_AT_PROMPT,
            Some(session.pinned_session_id()),
            Some(&tid),
        ) {
            Ok(key) => {
                // The history `GET /operator-touches/idle-at-prompt` lists.
                // The key of the wait's touch itself is read from the
                // open-touch store, which `emit` already wrote.
                record_enqueued_idle_touch(
                    &tid,
                    since_ms,
                    chrono::Utc::now().timestamp_millis(),
                    key,
                );
                settle_episode(tid, since_ms);
            }
            Err(e) => {
                warn!(
                    terminal_id = %tid,
                    coord_session = %coord_session_id,
                    error = %e,
                    "operator_touch_watch: idle_at_prompt enqueue failed — will retry next tick"
                );
            }
        }
    }

    // A registry that could not be read leaves a candidate UNDECIDED only when
    // its pane holds a process whose image could be a JS-runtime `claude`
    // (`node`, `bun`); the candidates the image settles were handled above. An
    // unreadable `sessions/` dir does not heal between ticks, so when it left
    // any candidate open, further looks back off exactly as for an unreadable
    // table. The condition itself is logged by the probe once per transition.
    if left_undecided > 0 {
        if let Some(why) = look.registry().incomplete_reason() {
            *PROBE_NOT_BEFORE_MS
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = now_ms + UNREADABLE_PROBE_BACKOFF_MS;
            tracing::debug!(
                left_undecided,
                registry = %why,
                "operator_touch_watch: Claude Code session registry unreadable — undecided \
                 candidates retried after backoff"
            );
        }
    }
}

/// One tick of a terminal's fired-episode latch. `true` iff this tick ENDS
/// the episode the latch fired for, in which case the latch is released
/// (`*latch = None`). Pure.
///
/// Only `Busy` ends an episode, and only on [`EPISODE_END_BUSY_TICKS`]
/// CONSECUTIVE ticks. An `Idle` reading — even with a new `since_ms` —
/// never does: `GridIdleTracker` restarts `since_ms` on ANY grid-generation
/// bump (a resize/SIGWINCH redraw, a status-line refresh, hook output) while
/// the pane still sits at the prompt, so a changed `since_ms` is not evidence
/// the wait ended. A genuinely new idle episode is covered by the backstop
/// when it fires. `Idle` and `Unknown` (the grid could not be read) both
/// break a busy streak — the streak must be consecutive evidence.
fn idle_episode_step(
    latch: &mut Option<FiredLatch>,
    state: &qontinui_runner_lib::wind_down::GridIdle,
) -> bool {
    use qontinui_runner_lib::wind_down::GridIdle;
    let Some(l) = latch.as_mut() else {
        return false;
    };
    match state {
        GridIdle::Busy { .. } => {
            l.busy_ticks += 1;
            if l.busy_ticks >= EPISODE_END_BUSY_TICKS {
                *latch = None;
                return true;
            }
            false
        }
        GridIdle::Idle { .. } | GridIdle::Unknown => {
            l.busy_ticks = 0;
            false
        }
    }
}

/// May the PTY-holder boot sweep still adopt a pane under `tid`? True while
/// the sweep is running and its census is not in (any pane may be a holder
/// pane then), while the census lists `tid` as held, and while `tid`'s
/// adoption is pending or retrying (`pending`, read from
/// `holder_boot_sweep::adoption_pending`). A pane in that state is live to the
/// orphan close even though the terminal snapshot does not hold it yet. Pure.
fn adoption_may_be_pending(
    tid: &str,
    sweep: &crate::terminal::holder_boot_sweep::SweepStatus,
    pending: &std::collections::HashSet<String>,
) -> bool {
    let census_not_in = !sweep.settled && sweep.held.is_none();
    census_not_in
        || sweep
            .held
            .as_ref()
            .is_some_and(|held| held.iter().any(|id| id == tid))
        || pending.contains(tid)
}

/// Give a terminal that holds a RELOADED idle open (loaded from disk by a
/// later process) the fired-episode latch that open would have had. The latch
/// map is per process, so after a restart a pane that is still live — a
/// holder-adopted pane keeps its terminal id — has an open and no latch, and
/// [`idle_episode_step`] returns `false` forever without one: the open would
/// never see its wait end, would suppress every new idle touch for the pane
/// ([`should_fire_idle_touch`]), and would finally be closed `answered`/`human`
/// by whatever keystroke arrives next, hours after the agent resumed on its
/// own. The seeded latch carries the episode's `since_ms` while the pane still
/// reads `Idle`, and a value no episode can equal otherwise, so the ordinary
/// two-Busy-tick end applies and the open closes `self_resolved`. No-op when a
/// latch already exists. Pure.
fn seed_latch_for_reloaded_open(
    latch: &mut Option<FiredLatch>,
    holds_reloaded_idle_open: bool,
    state: &qontinui_runner_lib::wind_down::GridIdle,
) {
    use qontinui_runner_lib::wind_down::GridIdle;
    if latch.is_some() || !holds_reloaded_idle_open {
        return;
    }
    let since_ms = match state {
        GridIdle::Idle { since_ms } => *since_ms,
        GridIdle::Busy { .. } | GridIdle::Unknown => i64::MIN,
    };
    *latch = Some(FiredLatch {
        since_ms,
        busy_ticks: 0,
    });
}

/// Should this tick emit a new `idle_at_prompt` touch for an idle episode
/// starting at `since_ms` that has crossed the threshold? Not if the latch
/// already fired for this exact episode, and not while the terminal holds a
/// live idle open — a repaint restarts `since_ms` while the operator is still
/// on the same wait, and counting it again would turn one wait into several
/// touches. Pure.
fn should_fire_idle_touch(latch: Option<FiredLatch>, since_ms: i64, holds_live_open: bool) -> bool {
    if latch.is_some_and(|l| l.since_ms == since_ms) {
        return false;
    }
    !holds_live_open
}

/// `src` with every `//` comment removed, line by line — so a source guard's
/// substring match cannot be satisfied by a commented-out call. Crude by
/// design: it also cuts at a `//` inside a string literal, and it leaves
/// `/* */` block comments in place.
#[cfg(test)]
pub(crate) fn code_only(src: &str) -> String {
    src.lines()
        .map(|l| l.split_once("//").map_or(l, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n")
}

// ===========================================================================
// The `Notification` hook landing pad — triggers 2/3 (permission_prompt,
// collapsing the question-tool case; plan §2a2/§2a3/§2a4)
// ===========================================================================

/// Substrings Claude Code's own 60-second-idle `Notification.message` is
/// known to carry. Trigger 1 (`idle_at_prompt`) already owns that event via
/// [`scan_idle_touches_once`]; recording it AGAIN here under
/// `permission_prompt` would double-count the same real-world touch under
/// two DIFFERENT `kind`s, which coord's per-kind idempotency key cannot
/// dedup (§2a3: the payload distinguishes permission-needed from idle only
/// by this free-text field). Named as a constant, not inlined, so the
/// double-count hazard stays legible at the call site rather than folded
/// into a boolean.
const IDLE_SHAPED_MESSAGE_SUBSTRINGS: [&str; 2] = ["waiting for your input", "waiting for input"];

/// Pure classifier: does this `Notification` payload look like the 60s-idle
/// case rather than a permission/question prompt? See the constant above.
fn message_is_idle_shaped(payload: &Value) -> bool {
    let Some(message) = payload.get("message").and_then(Value::as_str) else {
        return false;
    };
    let lower = message.to_ascii_lowercase();
    IDLE_SHAPED_MESSAGE_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Wire-facing outcome of one `Notification` hook POST.
#[derive(Debug, Clone)]
pub struct NotificationOutcome {
    pub recorded: bool,
    pub kind: Option<&'static str>,
    pub reason: String,
}

/// Handle one `Notification` hook POST for terminal key `key` — the runner
/// terminal id (`QONTINUI_TERMINAL_ID`) the hook script sends, looked up with
/// a plain `TerminalManager::get`. There is deliberately NO Claude
/// session-id fallback (plan vet D1): the hook keys on the terminal id only
/// and stands down when it has none. Fail-open at every step: a hook that
/// cannot be attributed to a live
/// terminal, a coord mirror, or a registry records nothing rather than
/// erroring, matching `on_precompact_signal`'s own posture (a broken watcher
/// must never break a hook).
///
/// §2a3's collapse, restated as code: everything that is NOT idle-shaped is
/// recorded as `permission_prompt` — Claude Code gives this hook no way to
/// tell a permission prompt from a rendered question tool, so the plan
/// accepts the collapse rather than fabricating a distinction.
pub fn on_notification_signal(key: &str, payload: &Value) -> NotificationOutcome {
    let done = |recorded: bool, kind: Option<&'static str>, reason: &str| NotificationOutcome {
        recorded,
        kind,
        reason: reason.to_string(),
    };

    if message_is_idle_shaped(payload) {
        return done(
            false,
            None,
            "idle-shaped Notification — owned by the idle_at_prompt grid-scan \
             trigger, not re-recorded here (see IDLE_SHAPED_MESSAGE_SUBSTRINGS)",
        );
    }

    use tauri::Manager;
    let Some(app) = crate::tauri_app_handle::current() else {
        return done(false, None, "no app handle");
    };
    let Some(tm) = app.try_state::<Arc<crate::terminal::TerminalManager>>() else {
        return done(false, None, "no terminal manager");
    };
    let Some(session) = tm.get(key) else {
        return done(false, None, "unknown terminal/session key");
    };
    let Some(coord_session_id) = session.coord_session_id() else {
        return done(false, None, "terminal has no coord mirror");
    };
    let Some(registry) = app
        .try_state::<Arc<crate::session::SessionRegistry>>()
        .map(|s| s.inner().clone())
    else {
        return done(false, None, "no session registry");
    };

    match crate::session::operator_touch::emit(
        &registry,
        coord_session_id,
        crate::session::operator_touch::KIND_PERMISSION_PROMPT,
        Some(session.pinned_session_id()),
        Some(session.id()),
    ) {
        Ok(_) => done(
            true,
            Some(crate::session::operator_touch::KIND_PERMISSION_PROMPT),
            "recorded",
        ),
        Err(e) => {
            warn!(key = %key, error = %e, "operator_touch_watch: permission_prompt enqueue failed");
            done(false, None, "enqueue failed")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qontinui_runner_lib::wind_down::{GridBusyEvidence, GridIdle as TestGridIdle};

    const BUSY: TestGridIdle = TestGridIdle::Busy {
        evidence: GridBusyEvidence::GenerationMoved,
    };

    /// The tick's record decision: an enqueued key is recorded with the
    /// episode it was emitted for, and a disarmed emit records nothing.
    #[test]
    fn an_enqueued_key_is_recorded_and_a_disarmed_emit_records_nothing() {
        let terminal = format!("t-enqueued-{}", uuid::Uuid::new_v4());
        assert!(!record_enqueued_idle_touch(&terminal, 1_000, 2_000, None));
        assert!(emitted_idle_touches(&terminal).is_empty());
        assert!(record_enqueued_idle_touch(
            &terminal,
            1_000,
            2_000,
            Some("k".to_string())
        ));
        assert_eq!(
            emitted_idle_touches(&terminal),
            vec![EmittedIdleTouch {
                key: "k".to_string(),
                idle_since_ms: 1_000,
                emitted_at_ms: 2_000,
            }]
        );
    }

    /// The prune keeps a live terminal's touches and drops a closed one's.
    #[test]
    fn the_prune_drops_the_touches_of_terminals_no_longer_live() {
        let live_id = "t-live".to_string();
        let gone_id = "t-gone".to_string();
        let touch = |key: &str, since: i64| EmittedIdleTouch {
            key: key.to_string(),
            idle_since_ms: since,
            emitted_at_ms: since,
        };
        let mut map = HashMap::new();
        map.insert(live_id.clone(), vec![touch("a", 1)]);
        map.insert(gone_id.clone(), vec![touch("b", 2)]);
        let live: std::collections::HashSet<&String> = [&live_id].into_iter().collect();
        retain_live_touches(&mut map, &live);
        assert_eq!(map.len(), 1);
        assert_eq!(map[&live_id], vec![touch("a", 1)]);
        assert!(!map.contains_key(&gone_id));
    }

    fn emitted(key: &str, since: i64) -> EmittedIdleTouch {
        EmittedIdleTouch {
            key: key.to_string(),
            idle_since_ms: since,
            emitted_at_ms: since + 60_000,
        }
    }

    /// The ledger keeps each terminal's touches newest first, bounded at
    /// [`IDLE_TOUCH_HISTORY`], and never mixes two terminals' touches.
    #[test]
    fn the_emitted_touch_ledger_is_newest_first_bounded_and_per_terminal() {
        let terminal = format!("t-ledger-{}", uuid::Uuid::new_v4());
        let other = format!("t-ledger-{}", uuid::Uuid::new_v4());
        for i in 0..(IDLE_TOUCH_HISTORY as i64 + 3) {
            record_emitted_idle_touch(&terminal, emitted(&format!("k{i}"), i));
        }
        record_emitted_idle_touch(&other, emitted("other", 1));
        let touches = emitted_idle_touches(&terminal);
        assert_eq!(touches.len(), IDLE_TOUCH_HISTORY);
        let newest = IDLE_TOUCH_HISTORY as i64 + 2;
        assert_eq!(touches[0].key, format!("k{newest}"));
        assert_eq!(touches[IDLE_TOUCH_HISTORY - 1].key, "k3");
        assert_eq!(emitted_idle_touches(&other), vec![emitted("other", 1)]);
        assert!(emitted_idle_touches("t-never-emitted").is_empty());
    }

    /// `IDLE_THRESHOLD_MS` must stay derived from the shared bucket constant,
    /// not re-typed as an independent literal that could drift from it.
    #[test]
    fn idle_threshold_matches_the_shared_bucket_width_in_milliseconds() {
        assert_eq!(
            IDLE_THRESHOLD_MS,
            crate::session::operator_touch::BUCKET_WIDTH_SECS * 1000
        );
        assert_eq!(IDLE_THRESHOLD_MS, 60_000);
    }

    fn fired(since_ms: i64) -> Option<FiredLatch> {
        Some(FiredLatch {
            since_ms,
            busy_ticks: 0,
        })
    }

    /// A redraw at the prompt (`GridIdleTracker` restarts `since_ms` on any
    /// generation bump) is not the end of the wait.
    #[test]
    fn a_repaint_that_stays_idle_ends_nothing() {
        use qontinui_runner_lib::wind_down::GridIdle;
        let mut latch = fired(100);
        for since_ms in [100, 250, 400] {
            assert!(!idle_episode_step(&mut latch, &GridIdle::Idle { since_ms }));
        }
        assert_eq!(latch, fired(100), "the latch is untouched");
    }

    #[test]
    fn one_busy_tick_ends_nothing() {
        use qontinui_runner_lib::wind_down::GridIdle;
        let mut latch = fired(100);
        assert!(!idle_episode_step(&mut latch, &BUSY));
        assert!(latch.is_some());
        // A busy streak must be consecutive: Idle or Unknown resets it.
        assert!(!idle_episode_step(
            &mut latch,
            &GridIdle::Idle { since_ms: 500 }
        ));
        assert!(!idle_episode_step(&mut latch, &BUSY));
        assert!(!idle_episode_step(&mut latch, &GridIdle::Unknown));
        assert!(!idle_episode_step(&mut latch, &BUSY));
        assert!(latch.is_some());
    }

    /// Two consecutive Busy ticks end the episode — and the close that
    /// follows (`close_idle_episode`'s decision) is `self_resolved` / `none`.
    #[test]
    fn two_consecutive_busy_ticks_end_the_episode_and_self_resolve_its_open() {
        use crate::session::operator_touch_close::{
            idle_episode_end_closes, CloseActorClass, OpenTouch, OpenTouchStore, Resolution,
        };
        use qontinui_runner_lib::wind_down::GridIdle;
        let mut latch = fired(100);
        assert!(!idle_episode_step(&mut latch, &BUSY));
        assert!(idle_episode_step(&mut latch, &BUSY));
        assert!(latch.is_none(), "the latch is released");
        assert!(
            !idle_episode_step(&mut latch, &BUSY),
            "no latch, nothing to end"
        );

        let sid = uuid::Uuid::new_v4();
        let kind = crate::session::operator_touch::KIND_IDLE_AT_PROMPT;
        let store = OpenTouchStore::in_memory();
        store
            .remember(OpenTouch {
                terminal_id: "t1".to_string(),
                kind: kind.to_string(),
                coord_session_id: sid,
                idempotency_key: crate::session::operator_touch::idempotency_key(sid, kind, 60),
                open_payload: crate::session::operator_touch::touch_payload(kind, sid, None, 60),
                open_recorded_at: chrono::Utc::now(),
                open_confirmed: true,
                failed_close: None,
                tenant_id: None,
                reloaded: false,
            })
            .unwrap();
        let closes = idle_episode_end_closes(&store, "t1");
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].resolution, Resolution::SelfResolved);
        assert_eq!(closes[0].actor_class, Some(CloseActorClass::None));
    }

    fn idle_open(sid: uuid::Uuid) -> crate::session::operator_touch_close::OpenTouch {
        let kind = crate::session::operator_touch::KIND_IDLE_AT_PROMPT;
        crate::session::operator_touch_close::OpenTouch {
            terminal_id: "t1".to_string(),
            kind: kind.to_string(),
            coord_session_id: sid,
            idempotency_key: crate::session::operator_touch::idempotency_key(sid, kind, 60),
            open_payload: crate::session::operator_touch::touch_payload(kind, sid, None, 60),
            open_recorded_at: chrono::Utc::now(),
            open_confirmed: true,
            failed_close: None,
            tenant_id: None,
            reloaded: false,
        }
    }

    /// One wait is one touch: a repaint 60 s+ later restarts `since_ms`, but
    /// the held open suppresses a second touch.
    #[test]
    fn a_repaint_with_an_idle_open_held_emits_no_second_touch() {
        use crate::session::operator_touch_close::OpenTouchStore;
        let store = OpenTouchStore::in_memory();
        store.remember(idle_open(uuid::Uuid::new_v4())).unwrap();
        let latch = fired(100);
        assert!(!should_fire_idle_touch(
            latch,
            100,
            store.holds_live_idle_open("t1")
        ));
        assert!(
            !should_fire_idle_touch(latch, 70_000, store.holds_live_idle_open("t1")),
            "a restarted since_ms is still the same wait"
        );
    }

    #[test]
    fn after_a_two_busy_tick_end_the_next_idle_episode_emits_a_new_touch() {
        use crate::session::operator_touch_close::{idle_episode_end_closes, OpenTouchStore};
        use qontinui_runner_lib::wind_down::GridIdle;
        let store = OpenTouchStore::in_memory();
        store.remember(idle_open(uuid::Uuid::new_v4())).unwrap();
        let mut latch = fired(100);
        assert!(!idle_episode_step(&mut latch, &BUSY));
        assert!(idle_episode_step(&mut latch, &BUSY));
        assert_eq!(idle_episode_end_closes(&store, "t1").len(), 1);
        assert!(should_fire_idle_touch(
            latch,
            70_000,
            store.holds_live_idle_open("t1")
        ));
    }

    #[test]
    fn after_an_input_close_the_next_idle_episode_emits_a_new_touch() {
        use crate::session::operator_touch_close::{closes_for_input, OpenTouchStore};
        let store = OpenTouchStore::in_memory();
        store.remember(idle_open(uuid::Uuid::new_v4())).unwrap();
        let latch = fired(100); // an input does not release the latch
        let closed = closes_for_input(
            &store,
            "t1",
            &crate::terminal::session::PtyWriteCaller::TauriTerminalWrite,
        );
        assert_eq!(closed.len(), 1);
        assert!(should_fire_idle_touch(
            latch,
            70_000,
            store.holds_live_idle_open("t1")
        ));
        assert!(
            !should_fire_idle_touch(latch, 100, false),
            "never twice for the exact episode the latch fired for"
        );
    }

    fn reloaded_idle_open(sid: uuid::Uuid) -> crate::session::operator_touch_close::OpenTouch {
        let mut open = idle_open(sid);
        open.reloaded = true;
        open
    }

    /// A holder-adopted pane keeps its terminal id across a restart, so its
    /// reloaded open meets a live pane with no latch. Without the seed
    /// `idle_episode_step` never ends it (review finding, 2026-12-13): it
    /// would suppress every new idle touch and finally close `answered` on the
    /// next keystroke, however long ago the agent resumed on its own.
    #[test]
    fn a_reloaded_idle_open_on_a_live_pane_ends_after_two_busy_ticks_as_self_resolved() {
        use crate::session::operator_touch_close::{
            idle_episode_end_closes, CloseActorClass, OpenTouchStore, Resolution,
        };
        use qontinui_runner_lib::wind_down::GridIdle;
        let store = OpenTouchStore::in_memory();
        store
            .remember(reloaded_idle_open(uuid::Uuid::new_v4()))
            .unwrap();
        let holds = store.holds_reloaded_idle_open("t1");
        assert!(holds);

        let mut latch = None;
        // The pane resumed work while the runner was down: Busy on the first
        // tick of the new process.
        seed_latch_for_reloaded_open(&mut latch, holds, &BUSY);
        assert!(!idle_episode_step(&mut latch, &BUSY));
        // The seed is once per episode: the next tick finds the latch in place.
        seed_latch_for_reloaded_open(&mut latch, holds, &BUSY);
        assert!(
            idle_episode_step(&mut latch, &BUSY),
            "two consecutive Busy ticks end the reloaded episode like any other"
        );
        let closes = idle_episode_end_closes(&store, "t1");
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].resolution, Resolution::SelfResolved);
        assert_eq!(closes[0].actor_class, Some(CloseActorClass::None));
    }

    /// The same pane still waiting: no early close, and the repaint-proof
    /// suppression still holds, so a restart does not turn one wait into two
    /// touches either.
    #[test]
    fn a_reloaded_idle_open_on_a_pane_still_waiting_is_neither_ended_nor_refired() {
        use crate::session::operator_touch_close::OpenTouchStore;
        use qontinui_runner_lib::wind_down::GridIdle;
        let store = OpenTouchStore::in_memory();
        store
            .remember(reloaded_idle_open(uuid::Uuid::new_v4()))
            .unwrap();
        let holds = store.holds_reloaded_idle_open("t1");
        let idle = GridIdle::Idle { since_ms: 5_000 };

        let mut latch = None;
        seed_latch_for_reloaded_open(&mut latch, holds, &idle);
        assert_eq!(latch, fired(5_000));
        assert!(!idle_episode_step(&mut latch, &idle));
        assert!(!should_fire_idle_touch(
            latch,
            70_000,
            store.holds_live_idle_open("t1")
        ));
        // A single Busy frame between idle readings is a redraw, not an end.
        assert!(!idle_episode_step(&mut latch, &BUSY));
        assert!(!idle_episode_step(&mut latch, &idle));
        assert!(!idle_episode_step(&mut latch, &BUSY));
    }

    #[test]
    fn the_seed_needs_a_reloaded_idle_open_and_never_replaces_a_latch() {
        use crate::session::operator_touch_close::OpenTouchStore;
        use qontinui_runner_lib::wind_down::GridIdle;
        let idle = GridIdle::Idle { since_ms: 5_000 };

        let mut none = None;
        seed_latch_for_reloaded_open(&mut none, false, &idle);
        assert_eq!(none, None, "no reloaded open, nothing to latch");

        let mut present = fired(100);
        seed_latch_for_reloaded_open(&mut present, true, &idle);
        assert_eq!(present, fired(100), "an existing latch is never replaced");

        // The store predicate: only a RELOADED IDLE open, on that terminal.
        let sid = uuid::Uuid::new_v4();
        let live = OpenTouchStore::in_memory();
        live.remember(idle_open(sid)).unwrap();
        assert!(
            !live.holds_reloaded_idle_open("t1"),
            "an open this process made has its own latch"
        );
        let reloaded = OpenTouchStore::in_memory();
        reloaded.remember(reloaded_idle_open(sid)).unwrap();
        assert!(reloaded.holds_reloaded_idle_open("t1"));
        assert!(!reloaded.holds_reloaded_idle_open("t2"), "another terminal");
        let permission = OpenTouchStore::in_memory();
        let mut prompt = reloaded_idle_open(sid);
        prompt.kind = crate::session::operator_touch::KIND_PERMISSION_PROMPT.to_string();
        prompt.idempotency_key = crate::session::operator_touch::idempotency_key(
            sid,
            crate::session::operator_touch::KIND_PERMISSION_PROMPT,
            60,
        );
        permission.remember(prompt).unwrap();
        assert!(
            !permission.holds_reloaded_idle_open("t1"),
            "a permission prompt has no idle episode to end"
        );
    }

    /// The orphan close must not close an open whose pane the boot sweep is
    /// about to adopt: before the census is in (any pane may be a holder pane),
    /// while the census lists it as held, and while its adoption is pending.
    #[test]
    fn a_pane_the_boot_sweep_may_still_adopt_is_not_an_orphan() {
        use crate::terminal::holder_boot_sweep::SweepStatus;
        use std::collections::HashSet;
        let none: HashSet<String> = HashSet::new();

        // Sweep running, census not in: everything may be adopted.
        let census_pending = SweepStatus {
            settled: false,
            held: None,
        };
        assert!(adoption_may_be_pending("t1", &census_pending, &none));

        // Census in: only the held panes.
        let census_in = SweepStatus {
            settled: false,
            held: Some(vec!["t1".to_string()]),
        };
        assert!(adoption_may_be_pending("t1", &census_in, &none));
        assert!(!adoption_may_be_pending("t2", &census_in, &none));

        // Settled (or never started): nothing is held, so a missing terminal
        // IS an orphan — unless its adoption is still retrying.
        let settled = SweepStatus {
            settled: true,
            held: Some(Vec::new()),
        };
        assert!(!adoption_may_be_pending("t1", &settled, &none));
        let retrying: HashSet<String> = ["t1".to_string()].into_iter().collect();
        assert!(adoption_may_be_pending("t1", &settled, &retrying));
        assert!(!adoption_may_be_pending("t2", &settled, &retrying));
    }

    /// A reloaded open whose close already failed is retried by the backstop
    /// (a new idle touch's `close_idle_episode`), not by the seeded latch: its
    /// wait has ended, so seeding it would stamp a genuinely new wait's
    /// `since_ms` and suppress the touch that carries the retry.
    #[test]
    fn a_reloaded_open_with_a_failed_close_is_not_seeded() {
        use crate::session::operator_touch_close::{
            CloseActorClass, FailedClose, OpenTouchStore, Resolution,
        };
        let store = OpenTouchStore::in_memory();
        let mut open = reloaded_idle_open(uuid::Uuid::new_v4());
        open.failed_close = Some(FailedClose {
            resolution: Resolution::Answered,
            actor_class: Some(CloseActorClass::Human),
        });
        store.remember(open).unwrap();
        assert!(!store.holds_reloaded_idle_open("t1"));
        assert!(
            !store.holds_live_idle_open("t1"),
            "and it does not suppress the new touch whose backstop retries it"
        );
    }

    /// SOURCE GUARD: the tick is the only production caller of the orphan
    /// close, the episode-end close and its backstop, and of the record and
    /// the prune of the touch history the read route lists. It needs a Tauri
    /// app to run, so deleting a call would otherwise pass every test.
    #[test]
    fn the_tick_wires_every_close_signal_it_owns() {
        let src = code_only(include_str!("operator_touch_watch.rs"));
        let tick = src
            .split_once("pub fn scan_idle_touches_once()")
            .expect("the tick exists")
            .1
            .split_once("\nfn idle_episode_step")
            .expect("the tick ends before the episode step")
            .0;
        assert!(tick.contains("open_touches().terminal_ids()"));
        assert!(tick.contains("operator_touch_close::close_orphaned("));
        assert!(tick.contains("idle_episode_step(&mut latch, &state)"));
        assert!(tick.contains("should_fire_idle_touch(latch, since_ms, holds_live_open)"));
        assert!(
            tick.contains("retain_live_touches(map, &live)"),
            "a closed terminal's touch history is pruned"
        );
        assert!(
            tick.contains("record_enqueued_idle_touch("),
            "an emitted touch is recorded in the history"
        );
        // A holder-adopted pane keeps its terminal id across a restart: its
        // pending adoption is live to the orphan close, and its reloaded open
        // gets the latch that lets its wait end.
        assert!(
            tick.contains("|tid| alive.contains(tid) || adoption_may_be_pending(tid, &sweep, &adoption_pending)"),
            "a pane the boot sweep may still adopt must not be closed `abandoned`"
        );
        assert!(
            tick.contains("holder_boot_sweep::adoption_pending(t.as_str())"),
            "the pending set comes from the sweep's own predicate"
        );
        assert!(
            tick.find("holder_boot_sweep::sweep_status(").unwrap()
                < tick.find("tm.sessions_snapshot()").unwrap()
                && tick.find("holder_boot_sweep::adoption_pending(").unwrap()
                    < tick.find("tm.sessions_snapshot()").unwrap(),
            "what the sweep may still adopt is read BEFORE the live snapshot"
        );
        assert!(
            tick.contains(".holds_reloaded_idle_open(&tid)"),
            "the seed's input is the store's own predicate"
        );
        assert!(
            tick.find("seed_latch_for_reloaded_open(&mut latch, holds_reloaded_idle_open, &state)")
                .unwrap()
                < tick.find("idle_episode_step(&mut latch, &state)").unwrap(),
            "the seed runs before the episode step reads the latch"
        );
        assert!(
            tick.find("should_fire_idle_touch(").unwrap()
                < tick
                    .rfind("operator_touch_close::close_idle_episode(")
                    .unwrap(),
            "the one-wait-one-touch suppression runs before the backstop"
        );
        assert_eq!(
            tick.matches("operator_touch_close::close_idle_episode(")
                .count(),
            2,
            "episode end + new-episode backstop"
        );
        assert!(
            tick.find("open_touches().terminal_ids()").unwrap()
                < tick.find("tm.sessions_snapshot()").unwrap(),
            "candidates must be read BEFORE the live snapshot"
        );
        let hook = src
            .split_once("pub fn on_notification_signal(")
            .expect("the hook exists")
            .1;
        assert!(
            hook.contains("Some(session.id())"),
            "the permission prompt is tracked on its terminal"
        );
    }

    #[test]
    fn only_a_proven_claude_pane_emits_an_idle_touch() {
        assert_eq!(decide_candidate(Some(true)), CandidateDecision::Emit);
        assert_eq!(
            decide_candidate(Some(false)),
            CandidateDecision::SettleWithoutTouch,
            "a shell at its own ❯ prompt is not an agent waiting on the operator"
        );
        assert_eq!(
            decide_candidate(None),
            CandidateDecision::Undecided,
            "could-not-look is never recorded as a touch, nor settled"
        );
    }

    #[test]
    fn idle_shaped_notification_messages_are_recognized() {
        assert!(message_is_idle_shaped(
            &serde_json::json!({"message": "Claude is waiting for your input"})
        ));
        assert!(message_is_idle_shaped(
            &serde_json::json!({"message": "Still waiting for input on this one"})
        ));
    }

    #[test]
    fn permission_and_question_shaped_messages_are_not_idle_shaped() {
        assert!(!message_is_idle_shaped(
            &serde_json::json!({"message": "Claude needs your permission to use Bash"})
        ));
        assert!(!message_is_idle_shaped(&serde_json::json!({})));
        assert!(!message_is_idle_shaped(&serde_json::Value::Null));
    }

    #[test]
    fn message_matching_is_case_insensitive() {
        assert!(message_is_idle_shaped(
            &serde_json::json!({"message": "WAITING FOR YOUR INPUT"})
        ));
    }
}
